use std::collections::{BTreeMap, BTreeSet};

use catalog_core::jobs::{callback_signature, hex, reader_label, unhex32, OWNER};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use worker::{
    js_sys, wasm_bindgen::JsCast, Env, Error, Method, Request, RequestInit, Response, Storage,
};

use crate::{jobs, now_ms, owner_secret, reader_hashes, reader_keys, ApiError, Caller};

pub(crate) const PATH: &str = "/credentials";
const STATE: &str = "key-registry";
const PREFIX: &str = "owner_";
const LAST_USED_INTERVAL_MS: u64 = 60_000;
const UNAVAILABLE: ApiError = ApiError::KEY_REGISTRY_UNAVAILABLE;

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
pub(crate) enum Role {
    Owner,
    Scoped,
}

#[derive(Default, Deserialize, Serialize)]
struct Registry {
    primary: Option<String>,
    previous: Option<String>,
    retired: BTreeMap<String, Retired>,
    revoked: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
struct Retired {
    expires_at_ms: u64,
    retry: Option<RotationRetry>,
}

#[derive(Deserialize, Serialize)]
struct RotationRetry {
    token_digest: SecretDigest,
    seed: String,
    overlap_seconds: u32,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CallbackKeys {
    configured_digest: SecretDigest,
    service_key_hash: Option<String>,
    current: String,
    previous: Option<PreviousCallbackKey>,
    retry_digest: SecretDigest,
    overlap_seconds: u32,
}

#[derive(Deserialize, Serialize)]
struct PreviousCallbackKey {
    key: String,
    expires_at_ms: u64,
}

impl CallbackKeys {
    pub(crate) fn matches_policy(&self, configured: &str, service_hash: Option<&str>) -> bool {
        self.configured_digest == digest(configured)
            && self.service_key_hash.as_deref() == service_hash
    }

    pub(crate) fn signatures(&self, body: &[u8], now: u64) -> (String, Option<String>) {
        let current = callback_signature(&self.current, body);
        match self.previous.as_ref().filter(|key| now < key.expires_at_ms) {
            Some(previous) => (callback_signature(&previous.key, body), Some(current)),
            None => (current, None),
        }
    }

    fn overlap_ends_at_ms(&self) -> Option<u64> {
        self.previous.as_ref().map(|key| key.expires_at_ms)
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct KeyInfo {
    id: String,
    label: String,
    status: KeyStatus,
    expires_at_ms: Option<u64>,
    last_used_at_ms: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum KeyStatus {
    Current,
    Retiring,
    Active,
    Expired,
    Revoked,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct RotatedKey {
    id: String,
    api_key: String,
    previous_id: String,
    previous_expires_at_ms: u64,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct RotatedCallback {
    label: String,
    callback_secret: String,
    previous_expires_at_ms: Option<u64>,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Command {
    Check {
        id: String,
        configured: Option<Role>,
        record_use: bool,
    },
    List {
        actor: String,
    },
    RotateOwner {
        actor: String,
        token: String,
        overlap_seconds: u32,
    },
    Revoke {
        actor: String,
        id: String,
    },
    RotateCallback {
        actor: String,
        label: String,
        token: String,
        overlap_seconds: u32,
    },
    CallbackKeys {
        label: String,
    },
    Revocations,
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Reply {
    Role(Option<Role>),
    Listed(Vec<KeyInfo>),
    OwnerRotated(RotatedKey),
    Revoked,
    CallbackRotated(RotatedCallback),
    CallbackKeys(Option<CallbackKeys>),
    Revocations(BTreeSet<String>),
    Rejected(Rejection),
}

#[derive(Deserialize, Serialize)]
pub(crate) enum Rejection {
    Forbidden,
    KeyNotFound,
    CannotRevokeCurrentOwner,
    RotationInProgress,
    IdempotencyConflict,
    CallbackNotConfigured,
}

impl Rejection {
    pub(crate) fn error(self) -> ApiError {
        match self {
            Self::Forbidden => ApiError::FORBIDDEN,
            Self::KeyNotFound => ApiError::KEY_NOT_FOUND,
            Self::CannotRevokeCurrentOwner => ApiError::CANNOT_REVOKE_CURRENT_OWNER,
            Self::RotationInProgress => ApiError::KEY_ROTATION_IN_PROGRESS,
            Self::IdempotencyConflict => ApiError::IDEMPOTENCY_CONFLICT,
            Self::CallbackNotConfigured => ApiError::CALLBACK_SECRET_NOT_CONFIGURED,
        }
    }
}

pub(crate) fn valid_id(id: &str) -> bool {
    id.bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && unhex32(id).is_some()
}

pub(crate) fn is_minted_owner(key: &str) -> bool {
    key.strip_prefix(PREFIX).is_some_and(valid_id)
}

pub(crate) fn key_id(hash: &[u8; 32]) -> String {
    hex(&Sha256::digest(hash))
}

pub(crate) fn caller_id(caller: &Caller) -> String {
    key_id(&caller.hash)
}

mod secret_digest {
    use catalog_core::jobs::hex;
    use serde::{Deserialize, Serialize};
    use sha2::{Digest, Sha256};

    #[derive(PartialEq, Deserialize, Serialize)]
    #[serde(transparent)]
    pub(super) struct SecretDigest(String);

    pub(super) fn digest(secret: &str) -> SecretDigest {
        SecretDigest(hex(&Sha256::digest(secret.as_bytes())))
    }
}

use secret_digest::{digest, SecretDigest};

fn secret() -> worker::Result<String> {
    let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    let mut random = [0; 32];
    global
        .crypto()?
        .get_random_values_with_u8_array(&mut random)?;
    Ok(hex(&random))
}

impl Registry {
    fn current<'a>(&'a self, bootstrap: &'a str) -> &'a str {
        self.primary.as_deref().unwrap_or(bootstrap)
    }

    fn role(&self, id: &str, configured: Option<Role>, now: u64) -> Option<Role> {
        if self.revoked.contains(id) {
            return None;
        }
        if self.primary.as_deref() == Some(id) {
            return Some(Role::Owner);
        }
        if let Some(retired) = self.retired.get(id) {
            return (now < retired.expires_at_ms).then_some(Role::Owner);
        }
        match configured {
            Some(Role::Owner) if self.primary.is_some() => None,
            role => role,
        }
    }

    fn rotate(
        &mut self,
        actor: String,
        seed: String,
        token: &str,
        overlap_seconds: u32,
        now: u64,
    ) -> RotatedKey {
        let (id, api_key) = minted_owner(&seed, token);
        let expires_at_ms = expiry(now, overlap_seconds);
        self.primary = Some(id.clone());
        self.previous = Some(actor.clone());
        self.retired.insert(
            actor.clone(),
            Retired {
                expires_at_ms,
                retry: Some(RotationRetry {
                    token_digest: digest(token),
                    seed,
                    overlap_seconds,
                }),
            },
        );
        RotatedKey {
            id,
            api_key,
            previous_id: actor,
            previous_expires_at_ms: expires_at_ms,
        }
    }

    fn rotation_retry(&self, actor: &str, now: u64) -> Option<(&Retired, &RotationRetry)> {
        if self.previous.as_deref() != Some(actor) || self.revoked.contains(actor) {
            return None;
        }
        let retired = self
            .retired
            .get(actor)
            .filter(|key| now < key.expires_at_ms)?;
        Some((retired, retired.retry.as_ref()?))
    }

    fn inventory(
        &self,
        configured: BTreeMap<String, (String, bool)>,
        bootstrap: &str,
        now: u64,
    ) -> Vec<KeyInfo> {
        let mut keys = configured;
        for id in self.retired.keys().chain(self.primary.iter()) {
            keys.insert(id.clone(), (OWNER.to_owned(), false));
        }
        keys.into_iter()
            .filter(|(id, (label, _))| {
                label != OWNER || id == self.current(bootstrap) || self.retired.contains_key(id)
            })
            .map(|(id, (label, configured_revoked))| {
                let expires_at_ms = self.retired.get(&id).map(|key| key.expires_at_ms);
                let status = if configured_revoked || self.revoked.contains(&id) {
                    KeyStatus::Revoked
                } else if id == self.current(bootstrap) {
                    KeyStatus::Current
                } else if let Some(expiry) = expires_at_ms {
                    if now < expiry {
                        KeyStatus::Retiring
                    } else {
                        KeyStatus::Expired
                    }
                } else {
                    KeyStatus::Active
                };
                KeyInfo {
                    id,
                    label,
                    status,
                    expires_at_ms,
                    last_used_at_ms: None,
                }
            })
            .collect()
    }
}

fn configured_keys(
    env: &Env,
    bootstrap: &str,
) -> Result<BTreeMap<String, (String, bool)>, ApiError> {
    let policies = jobs::policies(env)?;
    let readers = reader_hashes(&reader_keys(env))?;
    let mut keys = BTreeMap::from([(bootstrap.to_owned(), (OWNER.to_owned(), false))]);
    for (label, hash, revoked) in policies.service_keys() {
        keys.entry(key_id(&hash))
            .or_insert_with(|| (label.to_owned(), revoked));
    }
    for hash in readers {
        keys.entry(key_id(&hash))
            .or_insert_with(|| (reader_label(&hash), false));
    }
    Ok(keys)
}

fn last_used_key(id: &str) -> String {
    format!("last-used:{id}")
}

fn callback_slot(label: &str) -> String {
    format!("callback-key:{label}")
}

fn expiry(now: u64, overlap_seconds: u32) -> u64 {
    now + u64::from(overlap_seconds) * 1_000
}

fn minted_owner(seed: &str, token: &str) -> (String, String) {
    let signature = callback_signature(seed, token.as_bytes());
    let api_key = format!("{PREFIX}{}", signature.trim_start_matches("sha256="));
    let id = key_id(&Sha256::digest(api_key.as_bytes()).into());
    (id, api_key)
}

async fn rotate_owner(
    storage: &Storage,
    mut registry: Registry,
    bootstrap: &str,
    actor: String,
    token: &str,
    overlap_seconds: u32,
    now: u64,
) -> worker::Result<Reply> {
    if actor != registry.current(bootstrap) {
        let Some((retired, retry)) = registry
            .rotation_retry(&actor, now)
            .filter(|(_, retry)| retry.token_digest == digest(token))
        else {
            return Ok(Reply::Rejected(Rejection::Forbidden));
        };
        if retry.overlap_seconds != overlap_seconds {
            return Ok(Reply::Rejected(Rejection::IdempotencyConflict));
        }
        let (id, api_key) = minted_owner(&retry.seed, token);
        return Ok(Reply::OwnerRotated(RotatedKey {
            id,
            api_key,
            previous_id: actor,
            previous_expires_at_ms: retired.expires_at_ms,
        }));
    }

    if let Some(previous) = &registry.previous {
        if registry.role(previous, None, now).is_some() {
            return Ok(Reply::Rejected(Rejection::RotationInProgress));
        }
        if let Some(retired) = registry.retired.get_mut(previous) {
            retired.retry = None;
        }
    }
    let rotated = registry.rotate(actor, secret()?, token, overlap_seconds, now);
    storage.put(STATE, &registry).await?;
    Ok(Reply::OwnerRotated(rotated))
}

async fn rotate_callback(
    storage: &Storage,
    env: &Env,
    registry: &Registry,
    label: String,
    token: &str,
    overlap_seconds: u32,
    now: u64,
) -> worker::Result<Reply> {
    let policies =
        jobs::policies(env).map_err(|_| Error::RustError("invalid_key_policies".into()))?;
    let service_key_hash = if label == OWNER {
        None
    } else {
        let Some((_, hash, _)) = policies.service_keys().find(|(name, hash, revoked)| {
            label == *name && !revoked && !registry.revoked.contains(&key_id(hash))
        }) else {
            return Ok(Reply::Rejected(Rejection::KeyNotFound));
        };
        Some(hex(&hash))
    };
    let policy = policies.policy(&label);
    let Some(configured) = policy.configured_callback_secret() else {
        return Ok(Reply::Rejected(Rejection::CallbackNotConfigured));
    };
    let slot = callback_slot(&label);
    let prior = storage
        .get::<CallbackKeys>(&slot)
        .await?
        .filter(|keys| keys.matches_policy(configured, service_key_hash.as_deref()));
    let retry_digest = digest(token);
    if let Some(prior) = &prior {
        if prior.retry_digest == retry_digest {
            if prior.overlap_seconds != overlap_seconds {
                return Ok(Reply::Rejected(Rejection::IdempotencyConflict));
            }
            return Ok(Reply::CallbackRotated(RotatedCallback {
                label,
                callback_secret: prior.current.clone(),
                previous_expires_at_ms: prior.overlap_ends_at_ms(),
            }));
        }
        if prior.overlap_ends_at_ms().is_some_and(|end| now < end) && overlap_seconds != 0 {
            return Ok(Reply::Rejected(Rejection::RotationInProgress));
        }
    }
    let previous = (overlap_seconds > 0).then(|| PreviousCallbackKey {
        key: prior.map_or_else(|| configured.to_owned(), |keys| keys.current),
        expires_at_ms: expiry(now, overlap_seconds),
    });
    let signing = CallbackKeys {
        configured_digest: digest(configured),
        service_key_hash,
        current: secret()?,
        previous,
        retry_digest,
        overlap_seconds,
    };
    let reply = RotatedCallback {
        label,
        callback_secret: signing.current.clone(),
        previous_expires_at_ms: signing.overlap_ends_at_ms(),
    };
    storage.put(&slot, &signing).await?;
    Ok(Reply::CallbackRotated(reply))
}

pub(crate) async fn serve(
    storage: &Storage,
    env: &Env,
    mut request: Request,
) -> worker::Result<Response> {
    let command = request
        .json::<Command>()
        .await
        .map_err(|_| Error::RustError("invalid_registry_command".into()))?;
    let reply = execute(storage, env, command).await?;
    Response::from_json(&reply)
}

async fn execute(storage: &Storage, env: &Env, command: Command) -> worker::Result<Reply> {
    let now = now_ms();
    if let Command::CallbackKeys { label } = command {
        return Ok(Reply::CallbackKeys(
            storage.get(&callback_slot(&label)).await?,
        ));
    }
    let mut registry = storage.get::<Registry>(STATE).await?.unwrap_or_default();
    if matches!(command, Command::Revocations) {
        return Ok(Reply::Revocations(registry.revoked));
    }
    if let Command::Check {
        id,
        configured,
        record_use,
    } = command
    {
        let role = registry.role(&id, configured, now);
        if role.is_some() && record_use {
            let key = last_used_key(&id);
            let last_used = storage.get::<u64>(&key).await?;
            if last_used.is_none_or(|last| now.saturating_sub(last) >= LAST_USED_INTERVAL_MS) {
                storage.put(&key, now).await?;
            }
        }
        return Ok(Reply::Role(role));
    }
    let owner = owner_secret(env).map_err(|_| Error::RustError("missing_owner_key".into()))?;
    let bootstrap = key_id(&Sha256::digest(owner.as_bytes()).into());
    let current = registry.current(&bootstrap);
    match command {
        Command::List { actor } if actor == current => {
            let configured = configured_keys(env, &bootstrap)
                .map_err(|_| Error::RustError("invalid_key_configuration".into()))?;
            let mut keys = registry.inventory(configured, &bootstrap, now);
            for key in &mut keys {
                key.last_used_at_ms = storage.get(&last_used_key(&key.id)).await?;
            }
            Ok(Reply::Listed(keys))
        }
        Command::RotateOwner {
            actor,
            token,
            overlap_seconds,
        } => {
            rotate_owner(
                storage,
                registry,
                &bootstrap,
                actor,
                &token,
                overlap_seconds,
                now,
            )
            .await
        }
        Command::Revoke { actor, id } if actor == current => {
            if id == current {
                return Ok(Reply::Rejected(Rejection::CannotRevokeCurrentOwner));
            }
            let configured = configured_keys(env, &bootstrap)
                .map_err(|_| Error::RustError("invalid_key_configuration".into()))?;
            if !registry.retired.contains_key(&id)
                && !registry.revoked.contains(&id)
                && !configured.contains_key(&id)
            {
                return Ok(Reply::Rejected(Rejection::KeyNotFound));
            }
            if registry.revoked.insert(id.clone()) {
                if let Some(retired) = registry.retired.get_mut(&id) {
                    retired.retry = None;
                }
                storage.put(STATE, &registry).await?;
            }
            Ok(Reply::Revoked)
        }
        Command::RotateCallback {
            actor,
            label,
            token,
            overlap_seconds,
        } if actor == current => {
            rotate_callback(storage, env, &registry, label, &token, overlap_seconds, now).await
        }
        _ => Ok(Reply::Rejected(Rejection::Forbidden)),
    }
}

pub(crate) async fn request(env: &Env, command: Command) -> Result<Reply, ApiError> {
    let stub = env
        .durable_object("JOB_LEDGER")
        .and_then(|namespace| namespace.id_from_name("credential-registry")?.get_stub())
        .map_err(|_| UNAVAILABLE)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(
        serde_json::to_string(&command)
            .map_err(|_| ApiError::INTERNAL)?
            .into(),
    ));
    let request = Request::new_with_init(&format!("https://ledger.internal{PATH}"), &init)
        .map_err(|_| ApiError::INTERNAL)?;
    let mut response = stub
        .fetch_with_request(request)
        .await
        .map_err(|_| UNAVAILABLE)?;
    if response.status_code() != 200 {
        return Err(UNAVAILABLE);
    }
    match response.json().await.map_err(|_| UNAVAILABLE)? {
        Reply::Rejected(error) => Err(error.error()),
        reply => Ok(reply),
    }
}

pub(crate) async fn check(
    env: &Env,
    hash: &[u8; 32],
    configured: Option<Role>,
    record_use: bool,
) -> Result<Option<Role>, ApiError> {
    match request(
        env,
        Command::Check {
            id: key_id(hash),
            configured,
            record_use,
        },
    )
    .await?
    {
        Reply::Role(role) => Ok(role),
        _ => Err(UNAVAILABLE),
    }
}

pub(crate) async fn callback_keys(
    env: &Env,
    label: &str,
) -> Result<Option<CallbackKeys>, ApiError> {
    match request(
        env,
        Command::CallbackKeys {
            label: label.to_owned(),
        },
    )
    .await?
    {
        Reply::CallbackKeys(keys) => Ok(keys),
        _ => Err(UNAVAILABLE),
    }
}

pub(crate) async fn revocations(env: &Env) -> Result<BTreeSet<String>, ApiError> {
    match request(env, Command::Revocations).await? {
        Reply::Revocations(ids) => Ok(ids),
        _ => Err(UNAVAILABLE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rotated() -> Registry {
        Registry {
            primary: Some("new".into()),
            previous: Some("old".into()),
            retired: BTreeMap::from([(
                "old".into(),
                Retired {
                    expires_at_ms: 10,
                    retry: Some(RotationRetry {
                        seed: "test-seed".into(),
                        token_digest: digest("test-token"),
                        overlap_seconds: 900,
                    }),
                },
            )]),
            revoked: BTreeSet::new(),
        }
    }

    #[test]
    fn rotation_preserves_owner_access_until_expiry_or_revocation() {
        assert!(Registry::default().role("bootstrap", Some(Role::Owner), 0) == Some(Role::Owner));
        let mut registry = rotated();
        assert!(registry.role("new", None, 10) == Some(Role::Owner));
        assert!(registry.role("old", None, 9) == Some(Role::Owner));
        assert!(registry.role("old", Some(Role::Owner), 10).is_none());
        assert!(registry.role("unexpected", Some(Role::Owner), 9).is_none());
        assert!(registry.role("service", Some(Role::Scoped), 9) == Some(Role::Scoped));
        registry
            .revoked
            .extend(["old".to_owned(), "service".to_owned()]);
        assert!(registry.role("old", Some(Role::Owner), 9).is_none());
        assert!(registry.role("service", Some(Role::Scoped), 9).is_none());
    }

    #[test]
    fn retry_reproduces_the_replacement_while_the_previous_credential_is_valid() {
        let mut registry = Registry::default();
        let RotatedKey { id, api_key, .. } =
            registry.rotate("old".into(), "test-seed".into(), "test-token", 9, 1_000);
        let stored = serde_json::to_string(&registry).unwrap();
        for secret in ["test-token", &api_key, api_key.trim_start_matches(PREFIX)] {
            assert!(!stored.contains(secret), "stored {secret}");
        }
        let (_, retry) = registry.rotation_retry("old", 9_999).unwrap();
        assert_eq!(
            minted_owner(&retry.seed, "test-token"),
            (id.clone(), api_key.clone())
        );
        assert!(valid_id(&id));
        assert!(is_minted_owner(&api_key));
        assert!(!is_minted_owner(&id));
        assert!(!is_minted_owner("owner_other"));
        assert_ne!(minted_owner(&retry.seed, "another-token").1, api_key);
        assert!(registry.rotation_retry(&id, 9_999).is_none());
        assert!(registry.rotation_retry("old", 10_000).is_none());
        registry.revoked.insert("old".into());
        assert!(registry.rotation_retry("old", 9_999).is_none());
    }

    #[test]
    fn inventory_has_a_current_credential_and_never_serializes_retry_data() {
        let mut registry = rotated();
        registry.revoked.insert("reader".into());
        let configured = BTreeMap::from([
            ("old".into(), (OWNER.into(), false)),
            ("reader".into(), ("reader".into(), false)),
        ]);
        let value = serde_json::to_value(registry.inventory(configured.clone(), "old", 9)).unwrap();
        assert_eq!(value[0]["status"], "current");
        assert_eq!(value[1]["status"], "retiring");
        assert_eq!(value[1]["expires_at_ms"], 10);
        assert_eq!(value[2]["status"], "revoked");
        assert!(value[2]["last_used_at_ms"].is_null());
        assert!(!value.to_string().contains("test-seed"));
        let expired = serde_json::to_value(registry.inventory(configured, "old", 10)).unwrap();
        assert_eq!(expired[1]["status"], "expired");
    }

    #[test]
    fn callbacks_preserve_the_old_header_until_the_overlap_ends() {
        let signing = CallbackKeys {
            configured_digest: digest("configured"),
            service_key_hash: Some("service-hash".into()),
            current: "current".into(),
            previous: Some(PreviousCallbackKey {
                key: "previous".into(),
                expires_at_ms: 10,
            }),
            retry_digest: digest("retry-token"),
            overlap_seconds: 60,
        };
        let body = b"example body";
        assert!(signing.matches_policy("configured", Some("service-hash")));
        assert!(!signing.matches_policy("new-configuration", Some("service-hash")));
        assert!(!signing.matches_policy("configured", Some("replacement-service-hash")));
        let current = callback_signature("current", body);
        let previous = callback_signature("previous", body);
        assert_eq!(
            signing.signatures(body, 9),
            (previous, Some(current.clone()))
        );
        assert_eq!(signing.signatures(body, 10), (current, None));
    }
}
