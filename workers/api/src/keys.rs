//! Private usage readouts for active credentials and for the owner.

use std::collections::BTreeSet;

use catalog_core::jobs::{hex, reader_label, Policies, Scope, OWNER};
use serde::Serialize;
use serde_json::json;
use worker::{console_log, Context, Env, Response};

use crate::jobs::{
    ledger::{self, Command, UsageKey, UsageReport, UsageSnapshot},
    policies,
};
use crate::{now_ms, reader_hashes, reader_keys, ApiError, Caller};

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
            // The owner always has both permissions, even if configured scopes differ.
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
) -> Result<UsageReport, ApiError> {
    ledger::call(env, &Command::KeyRequest { hash, at_ms, read }).await
}

pub(crate) fn record_request(env: &Env, ctx: &Context, caller: &Caller, request_id: &str) {
    let env = env.clone();
    let hash = caller.key_sha256();
    let label = caller.label.clone();
    let request_id = request_id.to_owned();
    let at_ms = now_ms();
    ctx.wait_until(async move {
        if let Err(error) = count_request(&env, hash, at_ms, Vec::new()).await {
            console_log!(
                "{}",
                json!({"event": "key_usage_failed", "request_id": request_id,
                       "key": label, "error": error.code()})
            );
        }
    });
}

pub(crate) async fn self_usage(env: &Env, caller: &Caller) -> Result<Response, ApiError> {
    let policies = policies(env)?;
    let read = vec![UsageKey {
        label: caller.label.clone(),
        hash: caller.key_sha256(),
    }];
    let UsageReport { day, mut snapshots } =
        count_request(env, caller.key_sha256(), now_ms(), read).await?;
    let usage = snapshots.pop().ok_or(ApiError::INTERNAL)?;
    let key = KeyUsage::new(&policies, caller.label.clone(), false, usage);
    Response::from_json(&SelfUsage { day, key }).map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn summary(env: &Env, caller: &Caller) -> Result<Response, ApiError> {
    let policies = policies(env)?;
    let mut seen = BTreeSet::new();
    // Follow authentication precedence when the same credential appears in multiple secrets.
    let configured: Vec<_> = std::iter::once((OWNER.to_owned(), caller.hash, false))
        .chain(
            policies
                .service_keys()
                .map(|(label, hash, revoked)| (label.to_owned(), hash, revoked)),
        )
        .chain(
            reader_hashes(&reader_keys(env))?
                .into_iter()
                .map(|hash| (reader_label(&hash), hash, false)),
        )
        .filter(|(_, hash, _)| seen.insert(*hash))
        .collect();
    let read = configured
        .iter()
        .map(|(label, hash, _)| UsageKey {
            label: label.clone(),
            hash: hex(hash),
        })
        .collect();
    let UsageReport { day, snapshots } =
        count_request(env, caller.key_sha256(), now_ms(), read).await?;
    if snapshots.len() != configured.len() {
        return Err(ApiError::INTERNAL);
    }
    let keys = configured
        .into_iter()
        .zip(snapshots)
        .map(|((label, _, revoked), usage)| KeyUsage::new(&policies, label, revoked, usage))
        .collect();
    Response::from_json(&Summary { day, keys }).map_err(|_| ApiError::INTERNAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, to_value};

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
                "max_jobs_in_flight": 1,
                "revoked": true,
                "jobs_in_flight": 1,
                "requests_today": 7,
                "jobs_today": 2
            })
        );
    }
}
