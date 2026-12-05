use std::cell::RefCell;
use std::rc::Rc;

use catalog_core::credentials::{bundle_version, parse_bundle, Credentials};
use serde::{Deserialize, Serialize};
use worker::{console_error, Env, Headers, Storage, Url};

use crate::refresh::{self, Shared};
use crate::{fetch_upstream, now_ms, ApiError};

const LOGIN: &str = "https://play.qobuz.com/login";
const KV_KEY: &str = "upstream-credentials-v1";
const FRESH_MS: u64 = 60_000;

thread_local! {
    static CACHE: RefCell<Cache> = RefCell::new(Cache::default());
}

#[derive(Default)]
struct Cache {
    bundle: Option<(Rc<Credentials>, u64)>,
    rejected_at: Option<u64>,
    configured_rejected: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
pub(crate) enum Check {
    Read,
    Rejected(u64),
    ConfiguredRejected,
    Hourly,
}

impl Check {
    fn reuses(self, saved: &Record, configured: Option<&str>) -> bool {
        match self {
            Self::Read => true,
            Self::Rejected(rejected) => saved.credentials.fetched_at > rejected,
            Self::ConfiguredRejected => {
                configured != Some(saved.credentials.app_id.as_str()) || saved.recovered_configured
            }
            Self::Hourly => false,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Record {
    // Keep existing KV records readable by both the new and previous Worker.
    #[serde(flatten)]
    credentials: Credentials,
    #[serde(default)]
    recovered_configured: bool,
}

impl refresh::Record for Record {
    const KV_RETENTION_SECONDS: Option<u64> = None;

    fn generation(&self) -> u64 {
        self.credentials.fetched_at
    }
}

pub enum CatalogAppId {
    Configured(String),
    Bundle(Rc<Credentials>),
}

impl CatalogAppId {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Configured(id) => id,
            Self::Bundle(bundle) => &bundle.app_id,
        }
    }
}

fn configured_id(env: &Env) -> Option<String> {
    env.secret("QOBUZ_APP_ID")
        .ok()
        .map(|value| value.to_string())
        .filter(|value| !value.is_empty())
}

pub async fn catalog_app_id(env: &Env) -> Result<CatalogAppId, ApiError> {
    if CACHE.with_borrow(|cache| cache.bundle.is_none() && !cache.configured_rejected) {
        if let Some(id) = configured_id(env) {
            return Ok(CatalogAppId::Configured(id));
        }
    }
    read(env).await.map(CatalogAppId::Bundle)
}

pub async fn recover_catalog(
    env: &Env,
    rejected: &CatalogAppId,
) -> Result<Rc<Credentials>, ApiError> {
    match rejected {
        CatalogAppId::Bundle(bundle) => recover(env, bundle).await,
        CatalogAppId::Configured(_) => {
            CACHE.with_borrow_mut(|cache| cache.configured_rejected = true);
            access(env, Check::ConfiguredRejected).await
        }
    }
}

pub async fn read(env: &Env) -> Result<Rc<Credentials>, ApiError> {
    let now = now_ms();
    let (cached, rejected_at) = CACHE.with_borrow(|cache| {
        let cached = cache.bundle.as_ref().filter(|(saved, expires)| {
            now < *expires && cache.rejected_at.is_none_or(|at| saved.fetched_at > at)
        });
        (cached.map(|(saved, _)| saved.clone()), cache.rejected_at)
    });
    if let Some(cached) = cached {
        return Ok(cached);
    }
    access(env, rejected_at.map_or(Check::Read, Check::Rejected)).await
}

pub fn rejects_app_id(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("invalid app id")
        || message.contains("invalid app_id")
        || message.contains("invalid or missing app_id")
        || message.contains("invalid application id")
}

pub async fn recover(env: &Env, rejected: &Credentials) -> Result<Rc<Credentials>, ApiError> {
    CACHE.with_borrow_mut(|cache| {
        cache.rejected_at = cache.rejected_at.max(Some(rejected.fetched_at))
    });
    read(env).await
}

pub async fn hourly(env: &Env) {
    if let Err(error) = access(env, Check::Hourly).await {
        console_error!(
            "{}",
            serde_json::json!({"event": "credential_version_check", "error": error.code()})
        );
    }
}

async fn access(env: &Env, check: Check) -> Result<Rc<Credentials>, ApiError> {
    let result: Result<Credentials, ()> = refresh::call(
        env,
        refresh::BUNDLE_OBJECT,
        &refresh::Command::Bundle(check),
    )
    .await
    .map_err(|_| ApiError::CREDENTIALS)?;
    let bundle = Rc::new(result.map_err(|_| ApiError::CREDENTIALS)?);
    Ok(CACHE.with_borrow_mut(|cache| {
        if let Some((saved, _)) = &cache.bundle {
            if saved.fetched_at > bundle.fetched_at {
                return saved.clone();
            }
        }
        cache.bundle = Some((bundle.clone(), now_ms() + FRESH_MS));
        bundle
    }))
}

pub(crate) async fn coordinate(
    shared: &mut Shared<Record>,
    storage: &Storage,
    env: &Env,
    check: Check,
) -> Result<Credentials, ()> {
    let kv = env.kv("CREDENTIALS").map_err(|_| ())?;
    let mut checkpoint = shared.load::<()>(storage, &kv, KV_KEY).await?;
    let configured = configured_id(env);
    if let Some(saved) = shared
        .saved
        .as_ref()
        .filter(|saved| check.reuses(saved, configured.as_deref()))
    {
        return Ok(saved.credentials.clone());
    }
    if now_ms() < checkpoint.retry_at {
        return Err(());
    }

    checkpoint.begin(storage).await?;
    let saved = shared.saved.as_ref().map(|record| &record.credentials);
    let reuse_version = match check {
        Check::Hourly => saved.map(|saved| saved.bundle_version.as_str()),
        _ => None,
    };
    let result = fetch_bundle(reuse_version).await;
    checkpoint.retry_at = now_ms()
        + match (&result, check) {
            (Ok(Some(_)), Check::Rejected(_) | Check::ConfiguredRejected) => FRESH_MS,
            (Err(_), _) => refresh::FAILURE_BACKOFF_MS,
            _ => 0,
        };
    match result {
        Ok(Some(mut credentials)) => {
            let rejected = match check {
                Check::Rejected(at) => Some(at),
                _ => None,
            };
            credentials.fetched_at =
                checkpoint.next_generation(saved.map(|saved| saved.fetched_at), rejected);
            let recovered_configured = configured.as_ref().is_some_and(|id| {
                credentials.app_id == *id
                    && (matches!(check, Check::ConfiguredRejected)
                        || saved.is_some_and(|old| {
                            rejected == Some(old.fetched_at) && old.app_id == *id
                        }))
            });
            let record = Record {
                credentials,
                recovered_configured,
            };
            shared
                .publish(storage, &kv, KV_KEY, record, &mut checkpoint)
                .await
                .map(|record| record.credentials)
        }
        Ok(None) => {
            checkpoint.save(storage).await?;
            saved.cloned().ok_or(())
        }
        Err(()) => {
            checkpoint.save(storage).await?;
            Err(())
        }
    }
}

/// Hourly checks reuse a bundle whose URL version is unchanged. A rejected
/// generation can refresh even when the version embedded in the URL is the same.
async fn fetch_bundle(reuse_version: Option<&str>) -> Result<Option<Credentials>, ()> {
    let login = text(LOGIN).await?;
    let version = bundle_version(&login).ok_or(())?;
    if reuse_version == Some(version) {
        return Ok(None);
    }

    let bundle = text(&format!(
        "https://play.qobuz.com/resources/{version}/bundle.js"
    ))
    .await?;
    parse_bundle(&bundle, version.to_owned(), 0)
        .map(Some)
        .ok_or(())
}

async fn text(url: &str) -> Result<String, ()> {
    let url = Url::parse(url).map_err(|_| ())?;
    let mut res = fetch_upstream(&url, Headers::new()).await.map_err(|_| ())?;
    if res.status_code() != 200 {
        return Err(());
    }
    res.text().await.map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_bundle_recovers_a_configured_rejection_once() {
        let legacy = r#"{"app_id":"123456789","secrets":["synthetic"],"bundle_version":"old","fetched_at":10}"#;
        let mut record: Record = serde_json::from_str(legacy).unwrap();

        assert!(!Check::ConfiguredRejected.reuses(&record, Some("123456789")));
        assert!(Check::ConfiguredRejected.reuses(&record, Some("987654321")));
        record.recovered_configured = true;
        assert!(Check::ConfiguredRejected.reuses(&record, Some("123456789")));

        assert!(!Check::Rejected(10).reuses(&record, None));
        assert!(Check::Rejected(9).reuses(&record, None));
        assert!(!Check::Hourly.reuses(&record, None));
    }
}
