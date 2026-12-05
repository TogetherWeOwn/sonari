use std::cell::RefCell;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::Duration;

use catalog_core::session::{login, retry_unauthorized, Login, Secret, Session, SessionError};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{
    console_error, wasm_bindgen::JsValue, Delay, Env, Headers, Method, Request, RequestInit,
    RequestRedirect, Response,
};

use crate::{credentials, now_ms, send_upstream, upstream, ApiError, UpstreamError};

const API: &str = "https://www.qobuz.com/api.json/0.2/";
// Leave room for cron and upstream latency between hourly keep-alives.
const FRESH_MS: u64 = 55 * 60 * 1_000;
pub(crate) const EXPIRED_BACKOFF_SECONDS: u64 = 60;
const EXPIRED_BACKOFF_MS: u64 = EXPIRED_BACKOFF_SECONDS * 1_000;
const FAILURE_BACKOFF_MS: u64 = 5_000;
const WAIT_MS: u64 = 35_000;
const RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;

thread_local! {
    // KV can be stale across isolates. Each isolate runs one refresh and
    // checks KV before starting a login to reuse newer results it can see.
    static FLIGHT: RefCell<Flight> = RefCell::new(Flight::default());
    static REJECTED_CONFIGURED_APP_ID: RefCell<Option<Secret>> = const { RefCell::new(None) };
}

#[derive(Default)]
struct Flight {
    saved: Option<Rc<Record>>,
    busy: bool,
    rejected_at: Option<u64>,
    failure: Option<(SessionError, u64)>,
    catalog_rejection: Option<(u64, u64)>,
}

impl Flight {
    fn reusable(&self, now: u64) -> Option<&Rc<Record>> {
        self.saved
            .as_ref()
            .filter(|record| record.reusable(self.rejected_at, now))
    }

    fn catalog_token(&self, configured: Secret, now: u64) -> Result<(Secret, u64), SessionError> {
        let Some(record) = self.reusable(now) else {
            return Ok((configured, now));
        };
        let session = record.session.as_ref().ok_or(SessionError::Expired)?;
        if self
            .catalog_rejection
            .is_some_and(|(generation, until)| generation == record.refreshed_at && now < until)
        {
            return Err(SessionError::Unavailable);
        }
        Ok((session.token.clone(), record.refreshed_at))
    }

    fn next(&mut self, now: u64) -> Result<Access, SessionError> {
        if let Some(record) = self.reusable(now) {
            return Ok(Access::Cached(record.clone()));
        }
        if let Some((error, _)) = self.failure.filter(|(_, until)| *until > now) {
            return Err(error);
        }
        if self.busy {
            return Ok(Access::Wait);
        }
        self.busy = true;
        Ok(Access::Refresh)
    }
}

enum Access {
    Cached(Rc<Record>),
    Refresh,
    Wait,
}

#[derive(Deserialize, Serialize)]
struct Record {
    refreshed_at: u64,
    // None marks a token login rejected by the upstream.
    session: Option<Session>,
}

impl Record {
    fn reusable(&self, rejected_at: Option<u64>, now: u64) -> bool {
        let age = now.saturating_sub(self.refreshed_at);
        if self.session.is_none() {
            // A rejected read can invalidate a token generation. A failed login
            // has no token and keeps its cooldown even after later rejections.
            return age < EXPIRED_BACKOFF_MS;
        }
        rejected_at.is_none_or(|rejected| self.refreshed_at > rejected) && age < FRESH_MS
    }

    fn active(self: Rc<Self>) -> Result<Rc<Self>, SessionError> {
        if self.session.is_some() {
            Ok(self)
        } else {
            Err(SessionError::Expired)
        }
    }
}

struct Source {
    token: Option<Secret>,
    fallback: Option<(Secret, Secret)>,
    kv_key: String,
}

impl Source {
    fn read(env: &Env, catalog_token: Option<&Secret>) -> Result<Self, SessionError> {
        let token = secret(env, "QOBUZ_USER_AUTH_TOKEN").or_else(|| catalog_token.cloned());
        if token.as_ref().is_some_and(|token| !token.is_header_token()) {
            return Err(SessionError::Unavailable);
        }
        let fallback = secret(env, "QOBUZ_EMAIL").zip(secret(env, "QOBUZ_PASSWORD"));
        let mut hash = Sha256::new();
        if let Some(token) = &token {
            hash.update(b"token\0");
            hash.update(token.expose());
        } else if let Some((email, password)) = &fallback {
            let owner_key = secret(env, "OWNER_API_KEY").ok_or(SessionError::Unavailable)?;
            hash.update(b"password\0");
            hash.update(email.expose().len().to_be_bytes());
            hash.update(email.expose());
            hash.update(password.expose().len().to_be_bytes());
            hash.update(password.expose());
            hash.update(owner_key.expose());
        } else {
            return Err(SessionError::Unconfigured);
        }
        // Updating the Worker secret bypasses any record from the old sign-in.
        let mut kv_key = String::from("owner-session-v1-");
        for byte in hash.finalize() {
            let _ = write!(&mut kv_key, "{byte:02x}");
        }
        Ok(Self {
            token,
            fallback,
            kv_key,
        })
    }
}

struct RefreshGuard;

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        FLIGHT.with_borrow_mut(|flight| flight.busy = false);
    }
}

pub async fn hourly(env: &Env) {
    if let Err(error) = access(env, None, None).await {
        if error != SessionError::Unconfigured {
            log_error("session_keep_alive", error, None);
        }
    }
}

pub async fn status(env: &Env, request_id: &str) -> Result<Response, ApiError> {
    let refreshed_at = with_session(env, Some(request_id), async |session, refreshed_at| {
        request(env, "user/get", Some(&session.token), None).await?;
        Ok(refreshed_at)
    })
    .await?;
    Response::from_json(&json!({"active": true, "refreshed_at_ms": refreshed_at}))
        .map_err(|_| ApiError::INTERNAL)
}

/// Keep the deployed catalog token as the bootstrap credential. Once this
/// isolate has a maintained session, catalog reads can reuse it without KV I/O.
pub(crate) fn catalog_token(env: &Env) -> Result<(Option<Secret>, u64), SessionError> {
    let now = now_ms();
    let Some(configured) = secret(env, "UPSTREAM_USER_AUTH_TOKEN") else {
        return Ok((None, now));
    };
    let (token, generation) = FLIGHT.with_borrow(|flight| flight.catalog_token(configured, now))?;
    Ok((Some(token), generation))
}

pub(crate) async fn refresh_catalog_token(
    env: &Env,
    rejected_at: u64,
    request_id: &str,
) -> Result<(Secret, u64), SessionError> {
    let configured = secret(env, "UPSTREAM_USER_AUTH_TOKEN");
    let source = Source::read(env, configured.as_ref())?;
    let record = access_source(env, &source, Some(rejected_at), Some(request_id)).await?;
    let token = record
        .session
        .as_ref()
        .ok_or(SessionError::Expired)?
        .token
        .clone();
    Ok((token, record.refreshed_at))
}

pub(crate) fn reject_catalog_token(generation: u64) {
    FLIGHT.with_borrow_mut(|flight| {
        if flight
            .saved
            .as_ref()
            .is_some_and(|record| record.refreshed_at == generation)
        {
            // A rejected catalog replay does not establish that the owner
            // session failed to log in. Cool down only the catalog path.
            flight.catalog_rejection = Some((generation, now_ms() + FAILURE_BACKOFF_MS));
        }
    });
}

/// Run an owner-scoped upstream call and replay it once if its user token is rejected.
pub async fn with_session<T>(
    env: &Env,
    request_id: Option<&str>,
    attempt: impl AsyncFn(&Session, u64) -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    let record = access(env, None, request_id).await?;
    retry_unauthorized(
        record,
        async |record| {
            let session = record.session.as_ref().ok_or(SessionError::Expired)?;
            attempt(session, record.refreshed_at).await
        },
        async |rejected| access(env, Some(rejected.refreshed_at), request_id).await,
    )
    .await
}

async fn access(
    env: &Env,
    rejected_at: Option<u64>,
    request_id: Option<&str>,
) -> Result<Rc<Record>, SessionError> {
    let source = Source::read(env, None)?;
    access_source(env, &source, rejected_at, request_id).await
}

async fn access_source(
    env: &Env,
    source: &Source,
    rejected_at: Option<u64>,
    request_id: Option<&str>,
) -> Result<Rc<Record>, SessionError> {
    let started = now_ms();
    FLIGHT.with_borrow_mut(|flight| flight.rejected_at = flight.rejected_at.max(rejected_at));
    loop {
        let now = now_ms();
        let access = FLIGHT.with_borrow_mut(|flight| flight.next(now))?;
        match access {
            Access::Cached(record) => return record.active(),
            Access::Refresh => {
                let _guard = RefreshGuard;
                let result = update(env, source, request_id).await.map(Rc::new);
                return FLIGHT.with_borrow_mut(|flight| match result {
                    Ok(record) => {
                        flight.saved = Some(record.clone());
                        flight.failure = None;
                        record.active()
                    }
                    Err(error) => {
                        flight.failure = Some((error, now_ms() + FAILURE_BACKOFF_MS));
                        Err(error)
                    }
                });
            }
            Access::Wait => {}
        }
        if now.saturating_sub(started) >= WAIT_MS {
            return Err(SessionError::Unavailable);
        }
        // Each Worker request owns its own I/O context.
        Delay::from(Duration::from_millis(100)).await;
    }
}

async fn update(
    env: &Env,
    source: &Source,
    request_id: Option<&str>,
) -> Result<Record, SessionError> {
    let kv = env
        .kv("CREDENTIALS")
        .map_err(|_| SessionError::Unavailable)?;
    let saved = kv
        .get(&source.kv_key)
        .json::<Record>()
        .await
        .map_err(|_| SessionError::Unavailable)?;
    let (local, rejected_at) =
        FLIGHT.with_borrow(|flight| (flight.saved.clone(), flight.rejected_at));
    let saved = saved
        .map(Rc::new)
        .into_iter()
        .chain(local)
        .max_by_key(|record| record.refreshed_at);
    if let Some(record) = saved
        .as_ref()
        .filter(|record| record.reusable(rejected_at, now_ms()))
    {
        return Ok(Record {
            refreshed_at: record.refreshed_at,
            session: record.session.clone(),
        });
    }

    let token = saved
        .as_ref()
        .and_then(|record| record.session.as_ref())
        .map(|session| &session.token)
        .or(source.token.as_ref());
    let fallback = source
        .fallback
        .as_ref()
        .map(|(email, password)| (email, password));
    let session = match login(token, fallback, async |login| {
        request_login(env, login).await
    })
    .await
    {
        Ok(session) => Some(session),
        Err(SessionError::Expired) => None,
        Err(error) => return Err(error),
    };
    let latest = saved
        .as_ref()
        .map(|record| record.refreshed_at)
        .max(rejected_at);
    let refreshed_at = latest.map_or(now_ms(), |at| now_ms().max(at.saturating_add(1)));
    let record = Record {
        refreshed_at,
        session,
    };
    let serialized = serde_json::to_string(&record).map_err(|_| SessionError::Unavailable)?;
    let written = kv
        .put(&source.kv_key, serialized)
        .map_err(|_| SessionError::Unavailable)?
        .expiration_ttl(RETENTION_SECONDS)
        .execute()
        .await;
    if written.is_err() {
        // KV permits only one write per second to a key. Keep the current
        // isolate's result usable if another instance wrote at the same time.
        log_error("session_cache_write", SessionError::Unavailable, request_id);
    }
    Ok(record)
}

async fn request_login(env: &Env, login: Login<'_>) -> Result<Session, SessionError> {
    let token = match &login {
        Login::Token(token) => Some(*token),
        Login::Password { .. } => None,
    };
    let form = login.form();
    let mut response = request(env, "user/login", token, Some(&form)).await?;
    let body = response.text().await.map_err(|_| SessionError::Upstream)?;
    Session::from_login_body(&body)
}

async fn request(
    env: &Env,
    path: &str,
    token: Option<&Secret>,
    form: Option<&Secret>,
) -> Result<Response, SessionError> {
    retry_rejected_app(
        app_id(env).await?,
        async |app_id| {
            let mut response = send_request(path, app_id, token, form).await?;
            let status = response.status_code();
            let retry_after = if status == 429 {
                upstream::retry_hint(response.headers())
            } else {
                None
            };
            let error = if matches!(status, 400 | 401) {
                response.json::<UpstreamError>().await.ok()
            } else {
                None
            };
            check_status(
                status,
                error.and_then(|error| error.message).as_deref(),
                retry_after,
            )?;
            Ok(response)
        },
        async |rejected| recover_app_id(env, rejected).await,
    )
    .await
}

enum RequestError {
    RejectedApp,
    Session(SessionError),
}

impl From<SessionError> for RequestError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

fn check_status(
    status: u16,
    message: Option<&str>,
    retry_after: Option<u32>,
) -> Result<(), RequestError> {
    match status {
        200 => Ok(()),
        400 | 401 if message.is_some_and(credentials::rejects_app_id) => {
            Err(RequestError::RejectedApp)
        }
        _ => Err(SessionError::from_upstream_status(status, retry_after).into()),
    }
}

async fn retry_rejected_app<T>(
    app_id: Secret,
    attempt: impl AsyncFn(&Secret) -> Result<T, RequestError>,
    recover: impl AsyncFnOnce(&Secret) -> Result<Secret, SessionError>,
) -> Result<T, SessionError> {
    let result = match attempt(&app_id).await {
        Err(RequestError::RejectedApp) => attempt(&recover(&app_id).await?).await,
        result => result,
    };
    result.map_err(|error| match error {
        RequestError::RejectedApp => SessionError::Unavailable,
        RequestError::Session(error) => error,
    })
}

async fn send_request(
    path: &str,
    app_id: &Secret,
    token: Option<&Secret>,
    form: Option<&Secret>,
) -> Result<Response, SessionError> {
    let headers = Headers::new();
    headers
        .set("Accept", "application/json")
        .map_err(|_| SessionError::Upstream)?;
    headers
        .set("X-App-Id", app_id.expose())
        .map_err(|_| SessionError::Unavailable)?;
    if let Some(token) = token {
        headers
            .set("X-User-Auth-Token", token.expose())
            .map_err(|_| SessionError::Unavailable)?;
    }
    let mut init = RequestInit::new();
    init.with_redirect(RequestRedirect::Manual);
    if let Some(form) = form {
        headers
            .set("Content-Type", "application/x-www-form-urlencoded")
            .map_err(|_| SessionError::Upstream)?;
        init.with_method(Method::Post)
            .with_body(Some(JsValue::from_str(form.expose())));
    }
    init.with_headers(headers);
    let request = Request::new_with_init(&format!("{API}{path}"), &init)
        .map_err(|_| SessionError::Upstream)?;
    send_upstream(request)
        .await
        .map_err(|_| SessionError::Upstream)
}

async fn app_id(env: &Env) -> Result<Secret, SessionError> {
    if let Some(app_id) = secret(env, "QOBUZ_APP_ID") {
        let rejected = REJECTED_CONFIGURED_APP_ID.with_borrow(|rejected| {
            rejected
                .as_ref()
                .is_some_and(|id| id.expose() == app_id.expose())
        });
        if !rejected {
            return Ok(app_id);
        }
    }
    let app_id = credentials::read(env)
        .await
        .map_err(|_| SessionError::Unavailable)?;
    Secret::new(app_id.app_id.clone()).ok_or(SessionError::Unavailable)
}

async fn recover_app_id(env: &Env, rejected: &Secret) -> Result<Secret, SessionError> {
    let cached = credentials::read(env)
        .await
        .map_err(|_| SessionError::Unavailable)?;
    // The catalog or cron may already have discovered the replacement.
    let replacement = if cached.app_id == rejected.expose() {
        credentials::recover(env, &cached)
            .await
            .map_err(|_| SessionError::Unavailable)?
    } else {
        cached
    };
    let replacement = Secret::new(replacement.app_id.clone()).ok_or(SessionError::Unavailable)?;
    if replacement.expose() != rejected.expose()
        && secret(env, "QOBUZ_APP_ID").is_some_and(|id| id.expose() == rejected.expose())
    {
        REJECTED_CONFIGURED_APP_ID.with_borrow_mut(|id| *id = Some(rejected.clone()));
    }
    Ok(replacement)
}

fn secret(env: &Env, name: &str) -> Option<Secret> {
    Secret::new(env.secret(name).ok()?.to_string())
}

fn log_error(event: &'static str, error: SessionError, request_id: Option<&str>) {
    console_error!("{}", error_entry(event, error, request_id));
}

fn error_entry(
    event: &'static str,
    error: SessionError,
    request_id: Option<&str>,
) -> serde_json::Value {
    json!({ "event": event, "error": error.code(), "request_id": request_id })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::{RequestLog, Route};

    fn ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        match future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the fake upstream must resolve synchronously"),
        }
    }

    #[test]
    fn concurrent_token_rejections_share_the_replacement() {
        let record = |refreshed_at| {
            Rc::new(Record {
                refreshed_at,
                session: Some(
                    Session::from_login_body(r#"{"user_auth_token":"fake-token"}"#).unwrap(),
                ),
            })
        };
        let mut flight = Flight {
            saved: Some(record(1)),
            rejected_at: Some(1),
            ..Flight::default()
        };
        assert!(matches!(flight.next(2), Ok(Access::Refresh)));
        assert!(matches!(flight.next(2), Ok(Access::Wait)));
        assert!(flight.reusable(2).is_none());
        flight.saved = Some(record(3));
        flight.busy = false;
        assert!(matches!(flight.next(3), Ok(Access::Cached(record)) if record.refreshed_at == 3));
        assert!(matches!(flight.next(3), Ok(Access::Cached(record)) if record.refreshed_at == 3));
    }

    #[test]
    fn expired_login_suppresses_catalog_reads_and_later_refreshes_until_cooldown_ends() {
        let configured = Secret::new("fake-configured-token".into()).unwrap();
        let mut flight = Flight {
            saved: Some(Rc::new(Record {
                refreshed_at: 10,
                session: None,
            })),
            rejected_at: Some(11),
            ..Flight::default()
        };
        let cool = 10 + EXPIRED_BACKOFF_MS;
        for now in [11, cool - 1] {
            assert!(matches!(
                flight.catalog_token(configured.clone(), now),
                Err(SessionError::Expired)
            ));
            let Ok(Access::Cached(record)) = flight.next(now) else {
                panic!("a later rejection must not start another login");
            };
            assert!(matches!(record.active(), Err(SessionError::Expired)));
        }
        assert!(flight.catalog_token(configured, cool).is_ok());
        assert!(matches!(flight.next(cool), Ok(Access::Refresh)));
    }

    #[test]
    fn rejected_catalog_replay_does_not_pause_owner_session_access() {
        let configured = Secret::new("fake-configured-token".into()).unwrap();
        let mut flight = Flight {
            saved: Some(Rc::new(Record {
                refreshed_at: 10,
                session: Some(
                    Session::from_login_body(r#"{"user_auth_token":"fake-token"}"#).unwrap(),
                ),
            })),
            catalog_rejection: Some((10, 11 + FAILURE_BACKOFF_MS)),
            ..Flight::default()
        };
        assert!(matches!(
            flight.catalog_token(configured.clone(), 11),
            Err(SessionError::Unavailable)
        ));
        assert!(matches!(flight.next(11), Ok(Access::Cached(record)) if record.session.is_some()));
        assert!(flight
            .catalog_token(configured, 11 + FAILURE_BACKOFF_MS)
            .is_ok());
    }

    #[test]
    fn rejected_app_id_retries_the_same_token_once() {
        let token = Secret::new("fake-owner-token".into()).unwrap();
        let stale = Secret::new("fake-stale-app".into()).unwrap();
        let fresh = Secret::new("fake-fresh-app".into()).unwrap();
        let login_body = json!({"user_auth_token": token.expose()}).to_string();

        for (status, message, retry_status, retry_message, expected, recoveries) in [
            (400, "Invalid or missing app_id", 200, "", Ok(()), 1),
            (401, "Invalid Application ID", 200, "", Ok(()), 1),
            (401, "Invalid token", 200, "", Err(SessionError::Expired), 0),
            (
                401,
                "Invalid app id",
                401,
                "Invalid token",
                Err(SessionError::Expired),
                1,
            ),
            (
                401,
                "Invalid app id",
                401,
                "Invalid app id",
                Err(SessionError::Unavailable),
                1,
            ),
        ] {
            let recovered = Cell::new(0);
            let calls = RefCell::new(Vec::new());
            let result = ready(login(Some(&token), None, async |login| {
                let Login::Token(presented) = login else {
                    panic!("expected token sign-in");
                };
                retry_rejected_app(
                    stale.clone(),
                    async |app_id| {
                        assert_eq!(presented.expose(), token.expose());
                        calls.borrow_mut().push(app_id.expose().to_owned());
                        if app_id.expose() == stale.expose() {
                            check_status(status, Some(message), None)?;
                        } else {
                            check_status(retry_status, Some(retry_message), None)?;
                        }
                        Session::from_login_body(&login_body).map_err(Into::into)
                    },
                    async |rejected| {
                        assert_eq!(rejected.expose(), stale.expose());
                        recovered.set(recovered.get() + 1);
                        Ok(fresh.clone())
                    },
                )
                .await
            }));
            assert_eq!(
                result.map(|session| assert_eq!(session.token.expose(), token.expose())),
                expected
            );
            assert_eq!(recovered.get(), recoveries);
            let expected_ids = [stale.expose(), fresh.expose()];
            assert_eq!(calls.into_inner(), expected_ids[..=recoveries]);
        }
    }

    #[test]
    fn rate_limited_session_preserves_upstream_retry_delay() {
        for (hint, delay) in [(None, 5), (Some(0), 1), (Some(47), 47)] {
            let Err(RequestError::Session(error)) = check_status(429, None, hint) else {
                panic!("expected a rate-limited session");
            };
            let error = ApiError::from(error);
            assert_eq!(error.status(), 503);
            assert_eq!(error.code(), "session_upstream_rate_limited");
            assert!(error.retryable());
            assert_eq!(error.retry_after_header(), Some(delay));
        }
        let expired = ApiError::from(SessionError::Expired);
        assert!(!expired.retryable());
        assert_eq!(expired.retry_after_header(), Some(EXPIRED_BACKOFF_SECONDS));
    }

    #[test]
    fn session_failure_logs_and_response_bodies_omit_credentials() {
        let examples = [
            "fake-owner-token",
            "fake-owner@example.test",
            "fake-owner-password",
            "fake-app-id",
            "fake-app-secret",
            "https://example.test/stream?key=fake",
        ];
        let [token, email, password, ..] = examples;
        let token = Secret::new(token.to_owned()).unwrap();
        let email = Secret::new(email.to_owned()).unwrap();
        let password = Secret::new(password.to_owned()).unwrap();
        let upstream_echo = examples.join(" ");
        let captured = RefCell::new(Vec::new());

        assert_eq!(Login::Token(&token).form().expose(), "extra=partner");
        let app_id = Secret::new(examples[3].into()).unwrap();
        for (status, rejection, expected, login_calls) in [
            (401, "Invalid token", SessionError::Expired, 2),
            (401, "Invalid app ID", SessionError::Unavailable, 1),
            (400, "Invalid request", SessionError::Upstream, 1),
            (403, "Forbidden", SessionError::Upstream, 1),
            (
                429,
                "Rate limited",
                SessionError::RateLimited { retry_after: None },
                1,
            ),
            (500, "Internal error", SessionError::Upstream, 1),
            (200, "", SessionError::Upstream, 1),
        ] {
            let calls = Cell::new(0);
            let message = format!("{rejection} {upstream_echo}");
            let result = ready(retry_unauthorized(
                (),
                async |_| Err::<(), _>(SessionError::Expired),
                async |_| {
                    login(Some(&token), Some((&email, &password)), async |attempt| {
                        calls.set(calls.get() + 1);
                        captured
                            .borrow_mut()
                            .push(format!("{attempt:?} {:?}", attempt.form()));
                        retry_rejected_app(
                            app_id.clone(),
                            async |_| {
                                check_status(status, Some(&message), None)?;
                                Session::from_login_body(&upstream_echo).map_err(Into::into)
                            },
                            async |_| Ok(Secret::new("fake-replacement".into()).unwrap()),
                        )
                        .await
                    })
                    .await
                    .map(|_| ())
                },
            ));
            assert_eq!(result, Err(expected));
            assert_eq!(calls.get(), login_calls);
            let api = ApiError::from(expected);
            captured
                .borrow_mut()
                .push(api.body("fake-request-id").to_string());
            captured.borrow_mut().push(
                RequestLog::default()
                    .entry(Route::SessionStatus, api.status(), Some(api.code()))
                    .to_string(),
            );
            captured
                .borrow_mut()
                .push(error_entry("session_keep_alive", expected, None).to_string());
        }
        let captured = captured.into_inner();
        assert!(captured
            .iter()
            .any(|entry| entry.contains("session_expired")));
        assert!(captured
            .iter()
            .all(|entry| examples.iter().all(|secret| !entry.contains(secret))));
    }

    #[test]
    fn refresh_replays_an_owner_call_once_with_the_new_token() {
        let calls = Cell::new(0);
        let result = ready(retry_unauthorized(
            "old",
            async |token| {
                calls.set(calls.get() + 1);
                match *token {
                    "old" => Err(SessionError::Expired),
                    _ => Ok("authenticated"),
                }
            },
            async |rejected| {
                assert_eq!(rejected, "old");
                Ok("new")
            },
        ));
        assert_eq!(result, Ok("authenticated"));
        assert_eq!(calls.get(), 2);
    }
}
