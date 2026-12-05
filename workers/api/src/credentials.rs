use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use catalog_core::credentials::{bundle_version, parse_bundle, Credentials};
use worker::{console_error, Delay, Env, Headers, Url};

use crate::{fetch_upstream, now_ms, ApiError};

const LOGIN: &str = "https://play.qobuz.com/login";
const KV_KEY: &str = "upstream-credentials-v1";
const FRESH_MS: u64 = 60_000;
const WAIT_MS: u64 = 25_000;

// KV has no atomic lock across isolates. Each isolate coalesces its own refreshes
// and re-reads KV before fetching a bundle to reuse any newer credentials it can see.
thread_local! {
    static REFRESH: RefCell<RefreshState> = RefCell::new(RefreshState::default());
}

#[derive(Default)]
struct RefreshState {
    cached: Option<(Rc<Credentials>, u64)>,
    busy: bool,
    retry_after: u64,
    recovery_after: u64,
    rejected_at: Option<u64>,
    configured_app_rejected: bool,
}

#[derive(Clone, Copy)]
enum Check {
    Read,
    Rejected(u64),
    Hourly,
}

impl Check {
    fn keeps_version(self, saved: &Credentials, version: &str) -> bool {
        matches!(self, Self::Hourly) && saved.bundle_version == version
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

pub async fn catalog_app_id(env: &Env) -> Result<CatalogAppId, ApiError> {
    // On a fresh isolate, use the deployed app ID without blocking on KV. A
    // rotated bundle takes precedence once observed by this isolate.
    if REFRESH.with_borrow(|state| state.cached.is_none() && !state.configured_app_rejected) {
        if let Some(id) = env
            .secret("QOBUZ_APP_ID")
            .ok()
            .map(|value| value.to_string())
            .filter(|value| !value.is_empty())
        {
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
        CatalogAppId::Configured(id) => {
            REFRESH.with_borrow_mut(|state| state.configured_app_rejected = true);
            let bundle = read(env).await?;
            if bundle.app_id == *id {
                recover(env, &bundle).await
            } else {
                Ok(bundle)
            }
        }
    }
}

pub async fn read(env: &Env) -> Result<Rc<Credentials>, ApiError> {
    access(env, Check::Read).await
}

pub fn rejects_app_id(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("invalid app id")
        || message.contains("invalid app_id")
        || message.contains("invalid or missing app_id")
        || message.contains("invalid application id")
}

pub async fn recover(env: &Env, rejected: &Credentials) -> Result<Rc<Credentials>, ApiError> {
    REFRESH.with_borrow_mut(|state| {
        state.rejected_at = state.rejected_at.max(Some(rejected.fetched_at));
    });
    access(env, Check::Rejected(rejected.fetched_at)).await
}

pub async fn hourly(env: &Env) {
    if let Err(error) = access(env, Check::Hourly).await {
        console_error!(
            "{}",
            serde_json::json!({"event": "credential_version_check", "error": error.code()})
        );
    }
}

fn current(state: &RefreshState, check: Check, now: u64) -> Option<Rc<Credentials>> {
    let (credentials, expires) = state.cached.as_ref()?;
    match check {
        Check::Read
            if state
                .rejected_at
                .is_none_or(|rejected| credentials.fetched_at > rejected)
                && (*expires > now || state.busy || state.retry_after > now) =>
        {
            Some(credentials.clone())
        }
        Check::Rejected(version) if credentials.fetched_at > version => Some(credentials.clone()),
        _ => None,
    }
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        REFRESH.with_borrow_mut(|state| state.busy = false);
    }
}

async fn access(env: &Env, check: Check) -> Result<Rc<Credentials>, ApiError> {
    let started = now_ms();
    loop {
        let now = now_ms();
        if let Some(credentials) = REFRESH.with_borrow(|state| current(state, check, now)) {
            return Ok(credentials);
        }
        let acquired = REFRESH.with_borrow_mut(|state| {
            if now < state.retry_after
                || (matches!(check, Check::Rejected(_)) && now < state.recovery_after)
            {
                return Err(ApiError::CREDENTIALS);
            }
            if state.busy {
                return Ok(false);
            }
            state.busy = true;
            Ok(true)
        })?;
        if acquired {
            let _guard = Guard;
            let result = update(env, check).await.map(Rc::new);
            REFRESH.with_borrow_mut(|state| {
                let now = now_ms();
                match &result {
                    Ok(credentials) => state.cached = Some((credentials.clone(), now + FRESH_MS)),
                    Err(_) => state.retry_after = now + 5_000,
                }
                if matches!(check, Check::Rejected(_)) {
                    state.recovery_after = now + FRESH_MS;
                }
            });
            return result;
        }
        if now.saturating_sub(started) >= WAIT_MS {
            return Err(ApiError::CREDENTIALS);
        }
        // Each waiter uses its own timer, so no request awaits another request's I/O.
        Delay::from(Duration::from_millis(100)).await;
    }
}

async fn update(env: &Env, check: Check) -> Result<Credentials, ApiError> {
    let kv = env.kv("CREDENTIALS").map_err(|_| ApiError::CREDENTIALS)?;
    let saved = kv
        .get(KV_KEY)
        .json::<Credentials>()
        .await
        .map_err(|_| ApiError::CREDENTIALS)?;
    let local = REFRESH.with_borrow(|state| state.cached.as_ref().map(|(value, _)| value.clone()));
    let saved = match (saved, local) {
        (Some(saved), Some(local)) if saved.fetched_at >= local.fetched_at => Some(saved),
        (_, Some(local)) => Some((*local).clone()),
        (saved, None) => saved,
    };
    if let Some(saved) = &saved {
        match check {
            Check::Read => return Ok(saved.clone()),
            Check::Rejected(version) if saved.fetched_at > version => return Ok(saved.clone()),
            _ => {}
        }
    }

    let login = text(LOGIN).await?;
    let version = bundle_version(&login).ok_or(ApiError::CREDENTIALS)?;
    if let Some(saved) = saved.filter(|saved| check.keeps_version(saved, version)) {
        return Ok(saved);
    }

    let bundle = text(&format!(
        "https://play.qobuz.com/resources/{version}/bundle.js"
    ))
    .await?;
    let cached =
        parse_bundle(&bundle, version.to_owned(), now_ms()).ok_or(ApiError::CREDENTIALS)?;
    let json = serde_json::to_string(&cached).map_err(|_| ApiError::CREDENTIALS)?;
    kv.put(KV_KEY, json)
        .map_err(|_| ApiError::CREDENTIALS)?
        .execute()
        .await
        .map_err(|_| ApiError::CREDENTIALS)?;
    Ok(cached)
}

async fn text(url: &str) -> Result<String, ApiError> {
    let url = Url::parse(url).map_err(|_| ApiError::CREDENTIALS)?;
    let mut res = fetch_upstream(&url, Headers::new())
        .await
        .map_err(|_| ApiError::CREDENTIALS)?;
    if res.status_code() != 200 {
        return Err(ApiError::CREDENTIALS);
    }
    res.text().await.map_err(|_| ApiError::CREDENTIALS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(version: &str, fetched_at: u64) -> Credentials {
        Credentials {
            app_id: "123456789".into(),
            secrets: vec!["synthetic".into()],
            bundle_version: version.into(),
            fetched_at,
        }
    }

    #[test]
    fn hourly_keeps_the_same_version_but_rejection_forces_a_refresh() {
        let saved = stored("old", 10);
        let version = |html| bundle_version(html).unwrap();
        let unchanged = version(r#"<script src="/resources/old/bundle.js"></script>"#);
        let changed = version(r#"<script src="/resources/new/bundle.js"></script>"#);

        assert!(Check::Hourly.keeps_version(&saved, unchanged));
        assert!(!Check::Hourly.keeps_version(&saved, changed));
        assert!(!Check::Rejected(saved.fetched_at).keeps_version(&saved, unchanged));
    }

    #[test]
    fn waiters_reuse_the_result_of_a_refresh_even_during_recovery_cooldown() {
        let stale = Rc::new(stored("old", 10));
        let mut state = RefreshState {
            cached: Some((stale.clone(), 100)),
            busy: true,
            rejected_at: Some(stale.fetched_at),
            ..RefreshState::default()
        };
        let check = Check::Rejected(stale.fetched_at);
        assert!(current(&state, Check::Read, 20).is_none());
        assert!(current(&state, check, 20).is_none());

        let fresh = Rc::new(stored("new", 30));
        state.cached = Some((fresh.clone(), 100));
        state.recovery_after = 100;
        state.busy = false;
        for check in [Check::Read, check] {
            assert!(Rc::ptr_eq(&current(&state, check, 31).unwrap(), &fresh));
        }
    }
}
