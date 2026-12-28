pub(crate) mod registry;

use std::collections::BTreeSet;

use catalog_core::jobs::{hex, utc_day, Identity, Policies, Scope, OWNER};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::json;
use worker::{console_log, Context, Env, Request, Response};

use crate::jobs::{
    ledger::{self, Command, DailyUsage, UsageKey, UsageReport, UsageSnapshot, RETENTION_MS},
    policies,
};
use crate::{
    cost::Traffic,
    now_ms, reader_hashes, reader_keys,
    routes::{Query, Route},
    ApiError, Caller, RequestLog,
};

const MAX_OVERLAP_SECONDS: u32 = 86_400;
const DEFAULT_OVERLAP_SECONDS: u32 = 900;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnerRotation {
    #[serde(default = "default_overlap")]
    overlap_seconds: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallbackRotation {
    label: String,
    #[serde(default = "default_overlap")]
    overlap_seconds: u32,
}

const fn default_overlap() -> u32 {
    DEFAULT_OVERLAP_SECONDS
}

async fn rotation_body<T: DeserializeOwned>(request: &Request) -> Result<(T, String), ApiError> {
    let token = request
        .headers()
        .get("Idempotency-Key")
        .ok()
        .flatten()
        .filter(|value| registry::valid_id(value))
        .ok_or(ApiError::INVALID_IDEMPOTENCY_KEY)?;
    let body = crate::jobs::bounded_body(request, 1024).await?;
    let input = serde_json::from_slice(&body).map_err(|_| ApiError::INVALID_JSON)?;
    Ok((input, token))
}

pub(crate) async fn admin(
    req: &Request,
    env: &Env,
    caller: &Caller,
    route: Route<'_>,
) -> Result<Response, ApiError> {
    use registry::{Command, Reply};

    let actor = registry::caller_id(caller);
    let command = match route {
        Route::KeyList => Command::List { actor },
        Route::KeyRotate => {
            let (input, token) = rotation_body::<OwnerRotation>(req).await?;
            if !(60..=MAX_OVERLAP_SECONDS).contains(&input.overlap_seconds) {
                return Err(ApiError::INVALID_OVERLAP);
            }
            Command::RotateOwner {
                actor,
                token,
                overlap_seconds: input.overlap_seconds,
            }
        }
        Route::KeyRevoke(id) => {
            if !registry::valid_id(id) {
                return Err(ApiError::INVALID_KEY_ID);
            }
            Command::Revoke {
                actor,
                id: id.to_owned(),
            }
        }
        Route::CallbackRotate => {
            let (input, token) = rotation_body::<CallbackRotation>(req).await?;
            if input.overlap_seconds > MAX_OVERLAP_SECONDS {
                return Err(ApiError::INVALID_OVERLAP);
            }
            if input.label.is_empty() || input.label.len() > 64 {
                return Err(ApiError::INVALID_KEY_LABEL);
            }
            Command::RotateCallback {
                actor,
                token,
                label: input.label,
                overlap_seconds: input.overlap_seconds,
            }
        }
        _ => return Err(ApiError::INTERNAL),
    };
    match registry::request(env, command).await? {
        Reply::Listed(keys) => Response::from_json(&json!({"keys": keys})),
        Reply::OwnerRotated(key) => Response::from_json(&key),
        Reply::Revoked => {
            return Ok(Response::empty()
                .map_err(|_| ApiError::INTERNAL)?
                .with_status(204))
        }
        Reply::CallbackRotated(key) => Response::from_json(&key),
        _ => return Err(ApiError::INTERNAL),
    }
    .map_err(|_| ApiError::INTERNAL)
}

#[derive(Serialize)]
struct KeyUsage {
    label: String,
    scopes: Vec<Scope>,
    max_jobs_in_flight: u32,
    revoked: bool,
    #[serde(flatten)]
    usage: UsageSnapshot,
}

impl KeyUsage {
    fn new(policies: &Policies, label: String, revoked: bool, usage: UsageSnapshot) -> Self {
        let policy = policies.policy(&label);
        let scopes = if label == OWNER {
            vec![Scope::Catalog, Scope::Download]
        } else {
            policy.scopes().to_vec()
        };
        let max_jobs_in_flight = if scopes.contains(&Scope::Download) {
            policy.max_jobs_in_flight
        } else {
            0
        };
        Self {
            label,
            scopes,
            max_jobs_in_flight,
            revoked,
            usage,
        }
    }
}

#[derive(Serialize)]
struct SelfUsage {
    day: String,
    #[serde(flatten)]
    key: KeyUsage,
}

#[derive(Serialize)]
struct Summary {
    day: String,
    keys: Vec<KeyUsage>,
}

async fn count_request(
    env: &Env,
    hash: String,
    at_ms: u64,
    read: Vec<UsageKey>,
    traffic: Traffic,
) -> Result<UsageReport, ApiError> {
    ledger::call(
        env,
        &Command::KeyRequest {
            hash,
            at_ms,
            read,
            traffic,
        },
    )
    .await
}

pub(crate) fn record_request(
    env: &Env,
    ctx: &Context,
    hash: String,
    at_ms: u64,
    traffic: Traffic,
    log: &RequestLog,
) {
    let env = env.clone();
    let label = log.key.clone();
    let request_id = log.request_id.clone();
    ctx.wait_until(async move {
        if let Err(error) = count_request(&env, hash, at_ms, Vec::new(), traffic).await {
            console_log!(
                "{}",
                json!({"event": "key_usage_failed", "request_id": request_id,
                       "key": label, "error": error.code()})
            );
        }
    });
}

impl UsageKey {
    fn own(caller: &Caller) -> Self {
        Self {
            label: caller.label.clone(),
            hash: caller.key_sha256(),
        }
    }
}

pub(crate) async fn self_usage(env: &Env, caller: &Caller) -> Result<Response, ApiError> {
    let policies = policies(env)?;
    let read = vec![UsageKey::own(caller)];
    let UsageReport { day, mut snapshots } =
        count_request(env, caller.key_sha256(), now_ms(), read, Traffic::default()).await?;
    let usage = snapshots.pop().ok_or(ApiError::INTERNAL)?;
    let key = KeyUsage::new(&policies, caller.label.clone(), false, usage);
    Response::from_json(&SelfUsage { day, key }).map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn summary(env: &Env, caller: &Caller) -> Result<Response, ApiError> {
    let policies = policies(env)?;
    let revocations = registry::revocations(env).await?;
    let configured = configured_keys(env, caller, &policies)?;
    let read = configured
        .iter()
        .map(|(label, hash, _)| UsageKey {
            label: label.clone(),
            hash: hex(hash),
        })
        .collect();
    let UsageReport { day, snapshots } =
        count_request(env, caller.key_sha256(), now_ms(), read, Traffic::default()).await?;
    if snapshots.len() != configured.len() {
        return Err(ApiError::INTERNAL);
    }
    let keys = configured
        .into_iter()
        .zip(snapshots)
        .map(|((label, hash, revoked), usage)| {
            KeyUsage::new(
                &policies,
                label,
                revoked || revocations.contains(&registry::key_id(&hash)),
                usage,
            )
        })
        .collect();
    Response::from_json(&Summary { day, keys }).map_err(|_| ApiError::INTERNAL)
}

fn configured_keys(
    env: &Env,
    owner: &Caller,
    policies: &Policies,
) -> Result<Vec<(String, [u8; 32], bool)>, ApiError> {
    let readers = reader_hashes(&reader_keys(env))?;
    Ok(configured(owner.hash, policies, &readers))
}

pub(crate) fn configured(
    owner: [u8; 32],
    policies: &Policies,
    readers: &[[u8; 32]],
) -> Vec<(String, [u8; 32], bool)> {
    let mut seen = BTreeSet::new();
    std::iter::once(owner)
        .chain(policies.service_keys().map(|(_, hash, _)| hash))
        .chain(readers.iter().copied())
        .filter(|hash| seen.insert(*hash))
        .filter_map(|hash| match policies.identify(&hash, &owner, readers) {
            Identity::Owner => Some((OWNER.to_owned(), hash, false)),
            Identity::Service(label) | Identity::Reader(label) => Some((label, hash, false)),
            Identity::Revoked(label) => Some((label, hash, true)),
            Identity::Unknown => None,
        })
        .collect()
}

#[derive(Serialize)]
struct KeyHistory {
    label: String,
    days: Vec<DailyUsage>,
}

pub(crate) async fn history(
    req: &Request,
    env: &Env,
    caller: &Caller,
) -> Result<Response, ApiError> {
    let url = req.url().map_err(|_| ApiError::INVALID_REQUEST_URL)?;
    let query = Query::parse(&url)?;
    let key = query.get("key");
    let all = match query.get("all") {
        None | Some("false") => false,
        Some("true") if key.is_none() => true,
        _ => return Err(ApiError::INVALID_USAGE_SELECTOR),
    };
    let target = key.unwrap_or(&caller.label);
    let read = if !all && target == caller.label {
        vec![UsageKey::own(caller)]
    } else {
        if caller.label != OWNER {
            return Err(ApiError::FORBIDDEN);
        }
        let configured = configured_keys(env, caller, &policies(env)?)?;
        let read: Vec<_> = configured
            .into_iter()
            .filter(|(label, _, _)| all || target == label)
            .map(|(label, hash, _)| UsageKey {
                label,
                hash: hex(&hash),
            })
            .collect();
        if read.is_empty() {
            return Err(ApiError::NOT_FOUND);
        }
        read
    };
    let days = usage_days(query.get("from"), query.get("to"), now_ms())?;
    let labels: Vec<_> = read.iter().map(|key| key.label.clone()).collect();
    let daily: Vec<Vec<DailyUsage>> =
        ledger::call(env, &Command::KeyHistory { keys: read, days }).await?;
    if daily.len() != labels.len() {
        return Err(ApiError::INTERNAL);
    }
    let keys: Vec<_> = labels
        .into_iter()
        .zip(daily)
        .map(|(label, days)| KeyHistory { label, days })
        .collect();
    Response::from_json(&json!({"keys": keys})).map_err(|_| ApiError::INTERNAL)
}

fn usage_days(from: Option<&str>, to: Option<&str>, now: u64) -> Result<Vec<String>, ApiError> {
    const DAY_MS: u64 = 86_400_000;
    let days: Vec<_> = (0..=RETENTION_MS / DAY_MS)
        .rev()
        .filter_map(|offset| now.checked_sub(offset * DAY_MS).map(utc_day))
        .collect();
    let today = days.last().ok_or(ApiError::INTERNAL)?;
    let to = to.unwrap_or(today);
    let from = from.unwrap_or(to);
    let first = days.iter().position(|day| day == from);
    let last = days.iter().position(|day| day == to);
    match (first, last) {
        (Some(first), Some(last)) if first <= last => Ok(days[first..=last].to_vec()),
        _ => Err(ApiError::INVALID_USAGE_RANGE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_core::jobs::reader_label;
    use serde_json::{json, to_value};

    #[test]
    fn inventory_labels_a_shared_credential_as_authentication_does() {
        let [owner, service, revoked, reader] = [[1; 32], [2; 32], [3; 32], [4; 32]];
        let raw = json!({
            "service-a": {"key_sha256": hex(&service), "scopes": ["catalog"]},
            "service-b": {"key_sha256": hex(&revoked), "revoked": true},
        });
        let policies = Policies::parse(Some(&raw.to_string())).unwrap();
        let mut keys = configured(owner, &policies, &[reader, service, revoked, owner]);
        keys.sort();
        let mut expected = vec![
            (OWNER.to_owned(), owner, false),
            ("service-a".to_owned(), service, false),
            ("service-b".to_owned(), revoked, true),
            (reader_label(&reader), reader, false),
        ];
        expected.sort();
        assert_eq!(keys, expected);
    }

    #[test]
    fn usage_dates_are_inclusive_canonical_and_bounded_by_retention() {
        let now = 1_796_256_000_000;
        assert_eq!(
            usage_days(None, None, now).unwrap_or_else(|error| panic!("{}", error.code())),
            ["2026-12-03"]
        );
        assert_eq!(
            usage_days(None, Some("2026-12-02"), now)
                .unwrap_or_else(|error| panic!("{}", error.code())),
            ["2026-12-02"]
        );
        assert_eq!(
            usage_days(Some("2026-11-30"), None, now)
                .unwrap_or_else(|error| panic!("{}", error.code())),
            ["2026-11-30", "2026-12-01", "2026-12-02", "2026-12-03"]
        );
        assert_eq!(
            usage_days(Some("2026-11-03"), None, now)
                .unwrap_or_else(|error| panic!("{}", error.code()))
                .len(),
            31
        );
        for (from, to) in [
            ("2026-11-02", "2026-12-03"),
            ("2026-12-01", "2026-12-04"),
            ("2026-12-03", "2026-12-02"),
            ("2026-11-31", "2026-12-01"),
            ("2026-12-2", "2026-12-03"),
        ] {
            assert_eq!(
                usage_days(Some(from), Some(to), now).unwrap_err().code(),
                "invalid_usage_range"
            );
        }
    }

    #[test]
    fn usage_response_exposes_only_policy_limits_and_counts() {
        let hash = "abcd".repeat(16);
        let policies = Policies::parse(Some(
            &json!({
                "service": {
                    "key_sha256": hash,
                    "scopes": ["catalog", "download"],
                    "revoked": true,
                    "callback_signing_key": "test-signing-key".repeat(3),
                    "callback_urls": ["https://example.test/secret"],
                    "max_jobs_in_flight": 10
                }
            })
            .to_string(),
        ))
        .unwrap();
        let usage = serde_json::from_value(json!({
            "jobs_in_flight": 1,
            "requests_today": 7,
            "jobs_today": 2
        }))
        .unwrap();
        let key = KeyUsage::new(&policies, "service".into(), true, usage);
        assert_eq!(
            to_value(key).unwrap(),
            json!({
                "label": "service",
                "scopes": ["catalog", "download"],
                "max_jobs_in_flight": 10,
                "revoked": true,
                "jobs_in_flight": 1,
                "requests_today": 7,
                "jobs_today": 2
            })
        );

        let catalog_only = json!({"owner": {"scopes": ["catalog"]}}).to_string();
        let policies = Policies::parse(Some(&catalog_only)).unwrap();
        let idle = json!({"jobs_in_flight": 0, "requests_today": 0, "jobs_today": 0});
        let usage = serde_json::from_value(idle).unwrap();
        let owner = to_value(KeyUsage::new(&policies, OWNER.into(), false, usage)).unwrap();
        assert_eq!(owner["scopes"], json!(["catalog", "download"]));
    }

    #[test]
    fn a_key_sees_whether_it_needs_starts() {
        let policies = Policies::parse(None).unwrap();
        for state in [
            json!({"starts_required": true}),
            json!({"starts_required": true, "jobs_without_start": 0}),
            json!({"starts_ended": true}),
            json!({}),
        ] {
            let mut counts = json!({"jobs_in_flight": 0, "requests_today": 1, "jobs_today": 0});
            counts
                .as_object_mut()
                .unwrap()
                .extend(state.as_object().unwrap().clone());
            let usage = serde_json::from_value(counts).unwrap();
            let own = to_value(SelfUsage {
                day: "2026-12-23".into(),
                key: KeyUsage::new(&policies, "service".into(), false, usage),
            })
            .unwrap();
            for field in ["starts_required", "jobs_without_start", "starts_ended"] {
                assert_eq!(own.get(field), state.get(field), "{field} in {state}");
            }
            crate::openapi::contract::assert_response("get", "/v1/keys/self", 200, &own);
        }
    }
}
