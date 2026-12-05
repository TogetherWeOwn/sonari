use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use url::Url;

/// Label of the key held in `OWNER_API_KEY`.
pub const OWNER: &str = "owner";
const MAX_JOBS_CAP: u32 = 16;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    /// SHA-256 (hex) of a service key. Only the hash lives in configuration.
    key_sha256: Option<String>,
    /// A revoked service key is refused everywhere; other keys are unaffected.
    #[serde(default)]
    revoked: bool,
    scopes: Option<Vec<Scope>>,
    max_jobs_in_flight: Option<u32>,
    #[serde(default)]
    callback_urls: Vec<String>,
    callback_signing_key: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Catalog,
    Download,
}

/// Who may call a route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Any active credential, regardless of its scopes; failures answer 401.
    AnyKey,
    /// Keys with the `catalog` scope; failures answer 401.
    Catalog,
    /// Only `OWNER_API_KEY`; failures answer 403.
    Owner,
    /// Keys with the `download` scope; failures answer 403.
    Download,
}

/// Which configured key a presented key matched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Identity {
    Owner,
    /// A named service key from `KEY_POLICIES` (`key_sha256`).
    Service(String),
    /// An `API_KEYS` entry, labelled by [`reader_label`].
    Reader(String),
    Revoked(String),
    Unknown,
}

/// What one API key may do. Built from the optional `KEY_POLICIES` secret, a JSON object keyed
/// by key label: `owner`, `key-<16 hex>` for an `API_KEYS` entry (see [`reader_label`]), or a
/// service key name whose entry carries `key_sha256` (and `revoked: true` to cut it off without
/// touching any other key). Example:
/// `{"svc": {"key_sha256": "<64 hex>", "scopes": ["catalog", "download"], "max_jobs_in_flight": 1}}`
pub struct KeyPolicy {
    pub label: String,
    scopes: Vec<Scope>,
    pub max_jobs_in_flight: u32,
    callback_urls: Vec<Url>,
    callback_signing_key: Option<String>,
}

impl fmt::Debug for KeyPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeyPolicy")
            .field("label", &self.label)
            .field("scopes", &self.scopes)
            .field("max_jobs_in_flight", &self.max_jobs_in_flight)
            .field("callback_urls", &self.callback_urls.len())
            .field("callback_signing_key", &"[redacted]")
            .finish()
    }
}

impl KeyPolicy {
    pub fn scopes(&self) -> &[Scope] {
        &self.scopes
    }

    pub fn allows(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// The signing key for a callback URL, when the URL is on this key's allowlist.
    pub fn callback_key(&self, raw: &str) -> Option<&str> {
        let url = callback_url(raw)?;
        let key = self.configured_callback_secret()?;
        self.callback_urls.contains(&url).then_some(key)
    }

    pub fn configured_callback_secret(&self) -> Option<&str> {
        self.callback_signing_key
            .as_deref()
            .filter(|_| !self.callback_urls.is_empty())
    }
}

/// Parsed `KEY_POLICIES`; a missing or empty secret means defaults for every key.
pub struct Policies {
    entries: BTreeMap<String, RawPolicy>,
    download_service_limit: usize,
}

impl Policies {
    pub fn parse(raw: Option<&str>) -> Result<Self, &'static str> {
        match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
            None => Ok(Self {
                entries: BTreeMap::new(),
                download_service_limit: 1,
            }),
            Some(raw) => {
                let policies: BTreeMap<String, RawPolicy> =
                    serde_json::from_str(raw).map_err(|_| "invalid_key_policies")?;
                for (label, policy) in &policies {
                    let Some(hash) = &policy.key_sha256 else {
                        continue;
                    };
                    // Service labels must not shadow the owner or reader labels.
                    if label == OWNER
                        || label.starts_with("key-")
                        || label.is_empty()
                        || label.len() > 64
                        || unhex32(hash).is_none()
                    {
                        return Err("invalid_key_policies");
                    }
                }
                Ok(Self {
                    entries: policies,
                    download_service_limit: 1,
                })
            }
        }
    }

    /// Fixture Worker only. Exercise independent quotas for two synthetic service keys.
    #[cfg(feature = "load-fixtures")]
    pub fn parse_load_fixtures(raw: Option<&str>) -> Result<Self, &'static str> {
        let mut policies = Self::parse(raw)?;
        policies.download_service_limit = 2;
        Ok(policies)
    }

    /// Active (not revoked) service keys that ask for `download`.
    fn download_services(&self) -> usize {
        self.entries
            .values()
            .filter(|raw| {
                raw.key_sha256.is_some()
                    && !raw.revoked
                    && raw
                        .scopes
                        .as_ref()
                        .is_some_and(|scopes| scopes.contains(&Scope::Download))
            })
            .count()
    }

    /// Match a presented key (by its SHA-256) against the owner key, service keys and
    /// `API_KEYS`. Every candidate is compared in constant time.
    pub fn identify(
        &self,
        key_sha256: &[u8; 32],
        owner_sha256: &[u8; 32],
        reader_sha256s: &[[u8; 32]],
    ) -> Identity {
        let mut found = Identity::Unknown;
        if ct_eq(key_sha256, owner_sha256) {
            found = Identity::Owner;
        }
        for (label, policy) in &self.entries {
            let Some(hash) = policy.key_sha256.as_deref().and_then(unhex32) else {
                continue;
            };
            if ct_eq(key_sha256, &hash) && found == Identity::Unknown {
                found = if policy.revoked {
                    Identity::Revoked(label.clone())
                } else {
                    Identity::Service(label.clone())
                };
            }
        }
        for reader in reader_sha256s {
            if ct_eq(key_sha256, reader) && found == Identity::Unknown {
                found = Identity::Reader(reader_label(key_sha256));
            }
        }
        found
    }

    /// Decide whether an identified key may use a route; returns its audit label or the
    /// HTTP status to answer with.
    pub fn authorize(&self, identity: Identity, access: Access) -> Result<String, u16> {
        let denied = match access {
            Access::AnyKey | Access::Catalog => 401,
            Access::Owner | Access::Download => 403,
        };
        let label = match identity {
            Identity::Owner => return Ok(OWNER.to_owned()),
            Identity::Service(label) | Identity::Reader(label) => label,
            Identity::Revoked(_) | Identity::Unknown => return Err(denied),
        };
        let allowed = match access {
            Access::AnyKey => true,
            Access::Owner => false,
            Access::Catalog => self.policy(&label).allows(Scope::Catalog),
            Access::Download => self.policy(&label).allows(Scope::Download),
        };
        if allowed {
            Ok(label)
        } else {
            Err(denied)
        }
    }

    pub fn service_keys(&self) -> impl Iterator<Item = (&str, [u8; 32], bool)> + '_ {
        self.entries.iter().filter_map(|(label, raw)| {
            let hash = unhex32(raw.key_sha256.as_deref()?)?;
            Some((label.as_str(), hash, raw.revoked))
        })
    }

    /// Defaults: the owner key holds `catalog` + `download`, other keys only `catalog`;
    /// one job in flight unless configured (at most 16); no callback URLs.
    pub fn policy(&self, label: &str) -> KeyPolicy {
        let raw = self.entries.get(label);
        let service = raw.is_some_and(|raw| raw.key_sha256.is_some());
        let mut scopes = raw.and_then(|raw| raw.scopes.clone()).unwrap_or_else(|| {
            if label == OWNER {
                vec![Scope::Catalog, Scope::Download]
            } else {
                vec![Scope::Catalog]
            }
        });
        // G2: readers never get download access. If the service limit is exceeded, none of
        // the services gets it. The owner key is unaffected.
        if label != OWNER && (!service || self.download_services() > self.download_service_limit) {
            scopes.retain(|scope| *scope != Scope::Download);
        }
        KeyPolicy {
            label: label.to_owned(),
            scopes,
            max_jobs_in_flight: raw
                .and_then(|raw| raw.max_jobs_in_flight)
                .unwrap_or(1)
                .min(MAX_JOBS_CAP),
            callback_urls: raw
                .map(|raw| {
                    raw.callback_urls
                        .iter()
                        .filter_map(|url| callback_url(url))
                        .collect()
                })
                .unwrap_or_default(),
            callback_signing_key: raw
                .and_then(|raw| raw.callback_signing_key.clone())
                .filter(|key| key.len() >= 32),
        }
    }
}

fn ct_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

/// Parse a 64-character hex SHA-256.
pub fn unhex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn callback_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (raw.len() <= 2048
        && url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some()
        && url.fragment().is_none())
    .then_some(url)
}

/// Stable, non-secret label for an `API_KEYS` entry: `key-` + the first 8 bytes of SHA-256(key).
pub fn reader_label(key_sha256: &[u8]) -> String {
    let mut label = String::from("key-");
    for byte in key_sha256.iter().take(8) {
        label.push_str(&format!("{byte:02x}"));
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNING: &str = "fake-callback-signing-key-0123456789abcdef";

    #[test]
    fn defaults_give_download_only_to_the_owner() {
        let policies = Policies::parse(None).unwrap();
        let owner = policies.policy(OWNER);
        assert!(owner.allows(Scope::Download) && owner.allows(Scope::Catalog));
        assert_eq!(owner.max_jobs_in_flight, 1);
        let reader = policies.policy("key-0011223344556677");
        assert!(reader.allows(Scope::Catalog));
        assert!(!reader.allows(Scope::Download));
        assert_eq!(owner.callback_key("https://hooks.example/done"), None);
    }

    #[test]
    fn callback_urls_must_match_the_key_allowlist_exactly() {
        let raw = format!(
            r#"{{"owner": {{"max_jobs_in_flight": 2, "callback_urls": ["https://hooks.example/done", "http://plain.example/x"],
                "callback_signing_key": "{SIGNING}"}},
               "key-0011223344556677": {{"scopes": ["catalog", "download"]}}}}"#
        );
        let policies = Policies::parse(Some(&raw)).unwrap();
        let owner = policies.policy(OWNER);
        assert_eq!(owner.max_jobs_in_flight, 2);
        assert_eq!(
            owner.callback_key("https://hooks.example/done"),
            Some(SIGNING)
        );
        assert_eq!(
            owner.callback_key("https://HOOKS.example/done"),
            Some(SIGNING)
        );
        for denied in [
            "https://hooks.example/done/other",
            "https://hooks.example/done?x=1",
            "https://user@hooks.example/done",
            "http://plain.example/x",
            "https://evil.example/done",
        ] {
            assert_eq!(owner.callback_key(denied), None, "{denied}");
        }
        assert!(!format!("{owner:?}").contains(SIGNING));
        // Readers never get `download`, even when configuration asks for it.
        assert!(!policies
            .policy("key-0011223344556677")
            .allows(Scope::Download));
        assert!(Policies::parse(Some(r#"{"owner": {"scope": []}}"#)).is_err());
    }

    #[test]
    fn short_signing_keys_disable_callbacks() {
        let raw = r#"{"owner": {"callback_urls": ["https://hooks.example/done"], "callback_signing_key": "short"}}"#;
        let policies = Policies::parse(Some(raw)).unwrap();
        assert_eq!(
            policies
                .policy(OWNER)
                .callback_key("https://hooks.example/done"),
            None
        );
    }

    fn sha(seed: u8) -> [u8; 32] {
        [seed; 32]
    }

    fn service_policies(revoked: bool) -> Policies {
        let hash = super::super::hex(&sha(7));
        Policies::parse(Some(&format!(
            r#"{{"service-a": {{"key_sha256": "{hash}", "revoked": {revoked},
                "scopes": ["catalog", "download"], "max_jobs_in_flight": 8}}}}"#
        )))
        .unwrap()
    }

    #[test]
    fn service_key_gets_catalog_and_download() {
        let policies = service_policies(false);
        let identity = policies.identify(&sha(7), &sha(1), &[sha(9)]);
        assert_eq!(identity, Identity::Service("service-a".into()));
        assert_eq!(
            policies.authorize(identity.clone(), Access::Download),
            Ok("service-a".into())
        );
        assert_eq!(
            policies.authorize(identity.clone(), Access::Catalog),
            Ok("service-a".into())
        );
        assert_eq!(policies.authorize(identity, Access::Owner), Err(403));
        assert_eq!(policies.policy("service-a").max_jobs_in_flight, 8);
    }

    #[test]
    fn revoked_service_key_is_refused_and_owner_is_unaffected() {
        let policies = service_policies(true);
        let revoked = policies.identify(&sha(7), &sha(1), &[]);
        assert_eq!(revoked, Identity::Revoked("service-a".into()));
        assert_eq!(
            policies.authorize(revoked.clone(), Access::Catalog),
            Err(401)
        );
        assert_eq!(policies.authorize(revoked, Access::Download), Err(403));
        let owner = policies.identify(&sha(1), &sha(1), &[]);
        assert_eq!(
            policies.authorize(owner.clone(), Access::Download),
            Ok(OWNER.into())
        );
        assert_eq!(policies.authorize(owner, Access::Owner), Ok(OWNER.into()));
    }

    #[test]
    fn keys_without_download_scope_are_refused_on_download_routes() {
        let policies = service_policies(false);
        let reader = policies.identify(&sha(9), &sha(1), &[sha(9)]);
        assert_eq!(reader, Identity::Reader(reader_label(&sha(9))));
        assert_eq!(
            policies.authorize(reader.clone(), Access::Download),
            Err(403)
        );
        assert!(policies.authorize(reader, Access::Catalog).is_ok());
        let unknown = policies.identify(&sha(3), &sha(1), &[sha(9)]);
        assert_eq!(
            policies.authorize(unknown.clone(), Access::Catalog),
            Err(401)
        );
        assert_eq!(policies.authorize(unknown, Access::Download), Err(403));
    }

    #[test]
    fn only_one_download_service_key_and_its_configured_cap() {
        let (a, b) = (super::super::hex(&sha(7)), super::super::hex(&sha(8)));
        let raw = |b_revoked: bool| {
            format!(
                r#"{{"svc-a": {{"key_sha256": "{a}", "scopes": ["catalog", "download"], "max_jobs_in_flight": 5}},
                    "svc-b": {{"key_sha256": "{b}", "scopes": ["catalog", "download"], "revoked": {b_revoked},
                    "max_jobs_in_flight": 100}}}}"#
            )
        };
        let two = Policies::parse(Some(&raw(false))).unwrap();
        assert!(!two.policy("svc-a").allows(Scope::Download));
        assert!(!two.policy("svc-b").allows(Scope::Download));
        assert!(two.policy("svc-a").allows(Scope::Catalog));
        assert!(two.policy(OWNER).allows(Scope::Download));
        #[cfg(feature = "load-fixtures")]
        {
            let fixtures = Policies::parse_load_fixtures(Some(&raw(false))).unwrap();
            for (label, cap) in [("svc-a", 5), ("svc-b", 16)] {
                assert!(fixtures.policy(label).allows(Scope::Download));
                assert_eq!(fixtures.policy(label).max_jobs_in_flight, cap);
            }
        }
        let one = Policies::parse(Some(&raw(true))).unwrap();
        assert!(one.policy("svc-a").allows(Scope::Download));
        assert_eq!(one.policy("svc-a").max_jobs_in_flight, 5);
        assert_eq!(one.policy("svc-b").max_jobs_in_flight, 16);
    }

    #[test]
    fn service_entries_cannot_shadow_owner_or_reader_labels() {
        let hash = super::super::hex(&sha(7));
        for label in [OWNER, "key-0011223344556677"] {
            let raw = format!(r#"{{"{label}": {{"key_sha256": "{hash}"}}}}"#);
            assert!(Policies::parse(Some(&raw)).is_err(), "{label}");
        }
        assert!(Policies::parse(Some(r#"{"svc": {"key_sha256": "zz"}}"#)).is_err());
    }

    #[test]
    fn reader_labels_use_the_hash_prefix() {
        assert_eq!(reader_label(&[0xab; 32]), "key-abababababababab");
    }
}
