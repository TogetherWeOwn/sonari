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

use crate::{credentials, now_ms, send_upstream, ApiError, Upstream};

const API: &str = "https://www.qobuz.com/api.json/0.2/";
// Leave room for cron and upstream latency between hourly keep-alives.
const FRESH_MS: u64 = 55 * 60 * 1_000;
const EXPIRED_BACKOFF_MS: u64 = 60_000;
const FAILURE_BACKOFF_MS: u64 = 5_000;
const WAIT_MS: u64 = 35_000;
const RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;

thread_local! {
    // KV can be stale across isolates. Each isolate runs one refresh and
    // checks KV before starting a login to reuse newer results it can see.
    static FLIGHT: RefCell<Flight> = RefCell::new(Flight::default());
}

#[derive(Default)]
struct Flight {
    saved: Option<Rc<Record>>,
    busy: bool,
    rejected_at: Option<u64>,
    failure: Option<(SessionError, u64)>,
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
        let age_limit = if self.session.is_some() {
            FRESH_MS
        } else {
            EXPIRED_BACKOFF_MS
        };
        rejected_at.is_none_or(|rejected| self.refreshed_at > rejected)
            && now.saturating_sub(self.refreshed_at) < age_limit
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
    fn read(env: &Env) -> Result<Self, SessionError> {
        let token = secret(env, "QOBUZ_USER_AUTH_TOKEN");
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
        let app_id = app_id(env).await?;
        let response = request("user/get", &app_id, Some(&session.token), None).await?;
        match response.status_code() {
            200 => Ok(refreshed_at),
            status => Err(SessionError::from_upstream_status(status)),
        }
    })
    .await?;
    Response::from_json(&json!({"active": true, "refreshed_at_ms": refreshed_at}))
        .map_err(|_| ApiError::INTERNAL)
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
    let source = Source::read(env)?;
    let started = now_ms();
    FLIGHT.with_borrow_mut(|flight| flight.rejected_at = flight.rejected_at.max(rejected_at));
    loop {
        let now = now_ms();
        let access = FLIGHT.with_borrow_mut(|flight| {
            if let Some(record) = flight
                .saved
                .as_ref()
                .filter(|record| record.reusable(flight.rejected_at, now))
            {
                return Ok(Access::Cached(record.clone()));
            }
            if let Some((error, _)) = flight.failure.filter(|(_, until)| *until > now) {
                return Err(error);
            }
            if flight.busy {
                return Ok(Access::Wait);
            }
            flight.busy = true;
            Ok(Access::Refresh)
        })?;
        match access {
            Access::Cached(record) => return record.active(),
            Access::Refresh => {
                let _guard = RefreshGuard;
                let result = update(env, &source, request_id).await.map(Rc::new);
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
    let app_id = app_id(env).await?;
    let session = match login(token, fallback, async |login| {
        request_login(&app_id, login).await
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

async fn request_login(app_id: &Secret, login: Login<'_>) -> Result<Session, SessionError> {
    let token = match &login {
        Login::Token(token) => Some(*token),
        Login::Password { .. } => None,
    };
    let form = login.form();
    let mut response = request("user/login", app_id, token, Some(&form)).await?;
    match response.status_code() {
        200 => {
            let body = response.text().await.map_err(|_| SessionError::Upstream)?;
            Session::from_login_body(&body)
        }
        status => Err(SessionError::from_upstream_status(status)),
    }
}

async fn request(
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
    send_upstream(request, Upstream::Session)
        .await
        .map_err(|_| SessionError::Upstream)
}

async fn app_id(env: &Env) -> Result<Secret, SessionError> {
    if let Some(app_id) = secret(env, "QOBUZ_APP_ID") {
        return Ok(app_id);
    }
    let app_id = credentials::read(env)
        .await
        .map_err(|_| SessionError::Unavailable)?;
    Secret::new(app_id.app_id.clone()).ok_or(SessionError::Unavailable)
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

impl From<SessionError> for ApiError {
    fn from(error: SessionError) -> Self {
        Self::new(error.http_status(), error.code())
    }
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
        for (status, expected, login_calls) in [
            (401, SessionError::Expired, 2),
            (400, SessionError::Upstream, 1),
            (403, SessionError::Upstream, 1),
            (429, SessionError::RateLimited, 1),
            (500, SessionError::Upstream, 1),
            (200, SessionError::Upstream, 1),
        ] {
            let calls = Cell::new(0);
            let result = ready(retry_unauthorized(
                (),
                async |_| Err::<(), _>(SessionError::Expired),
                async |_| {
                    login(Some(&token), Some((&email, &password)), async |attempt| {
                        calls.set(calls.get() + 1);
                        captured
                            .borrow_mut()
                            .push(format!("{attempt:?} {:?}", attempt.form()));
                        if status == 200 {
                            return Session::from_login_body(&upstream_echo);
                        }
                        Err(SessionError::from_upstream_status(status))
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
                    .entry(Route::SessionStatus, api.status, Some(api.code))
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
