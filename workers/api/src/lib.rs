mod credentials;
mod download;
mod matching;
mod meta;
mod routes;
mod session;
mod track_file;

use std::fmt::Write as _;

use catalog_core::{catalog::Resource, resolve::Kind, session::SessionError};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use worker::wasm_bindgen::JsCast;
use worker::*;

use crate::routes::{Call, Route};

#[derive(Clone)]
struct ApiError {
    status: u16,
    code: &'static str,
    restriction: Option<String>,
}

impl ApiError {
    const INTERNAL: Self = Self::new(500, "internal_error");
    const NOT_FOUND: Self = Self::new(404, "not_found");
    const CREDENTIALS: Self = Self::new(503, "upstream_credentials_unavailable");
    const UPSTREAM: Self = Self::new(502, "upstream_error");

    const fn new(status: u16, code: &'static str) -> Self {
        Self {
            status,
            code,
            restriction: None,
        }
    }

    const fn bad(code: &'static str) -> Self {
        Self::new(400, code)
    }

    fn body(&self, request_id: &str) -> Value {
        let mut body = json!({"error": self.code, "request_id": request_id});
        if let Some(reason) = &self.restriction {
            body["restriction"] = json!(reason);
        }
        body
    }

    fn response(&self, request_id: &str) -> Result<Response> {
        let mut response = Response::from_json(&self.body(request_id))?.with_status(self.status);
        match self.status {
            401 => response.headers_mut().set("WWW-Authenticate", "Bearer")?,
            405 => response.headers_mut().set("Allow", "GET")?,
            429 => response.headers_mut().set("Retry-After", "60")?,
            _ => {}
        }
        Ok(response)
    }
}

#[derive(Default)]
struct RequestLog {
    upstream_ms: u64,
    cache_hit: bool,
}

impl RequestLog {
    fn entry(
        &self,
        route: Route<'_>,
        status: u16,
        request_id: &str,
        error: Option<&'static str>,
    ) -> Value {
        json!({
            "route": route.name(),
            "status": status,
            "upstream_ms": self.upstream_ms,
            "cache_hit": self.cache_hit,
            "request_id": request_id,
            "error": error,
        })
    }
}

#[event(fetch)]
async fn fetch(req: Request, env: Env, ctx: Context) -> Result<Response> {
    let path = req.path();
    let route = Route::from_path(&path);
    let request_id = request_id(&req)?;
    let mut log = RequestLog::default();
    let result = handle(&req, &env, &ctx, route, &mut log).await;
    let (mut response, error) = match result {
        Ok(response) => (response, None),
        Err(error) => (error.response(&request_id)?, Some(error.code)),
    };
    response
        .headers_mut()
        .set("Cache-Control", "private, no-store")?;
    response.headers_mut().set("X-Request-Id", &request_id)?;
    console_log!(
        "{}",
        log.entry(route, response.status_code(), &request_id, error)
    );
    Ok(response)
}

#[event(scheduled)]
async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    session::hourly(&env).await;
    credentials::hourly(&env).await;
}

async fn handle(
    req: &Request,
    env: &Env,
    ctx: &Context,
    route: Route<'_>,
    log: &mut RequestLog,
) -> std::result::Result<Response, ApiError> {
    // Only /health answers without a key, so unknown paths and methods reveal
    // nothing about the API surface to anonymous callers.
    let rate_key = if matches!(route, Route::Health) {
        None
    } else {
        Some(authenticate(req, env, route.requires_owner())?)
    };
    if matches!(route, Route::Unknown) {
        return Err(ApiError::NOT_FOUND);
    }
    if req.method() != Method::Get {
        return Err(ApiError::new(405, "method_not_allowed"));
    }
    // Only routed GETs spend the key's request budget.
    if let Some(rate_key) = rate_key {
        rate_limit(env, rate_key).await?;
    }
    if matches!(route, Route::Health) {
        let configured = env.var("APP_NAME").ok().map(|value| value.to_string());
        return Response::from_json(&json!({
            "ok": true,
            "name": catalog_core::app_name(configured.as_deref()),
            "commit": env.var("DEPLOY_COMMIT").ok().map(|value| value.to_string()),
        }))
        .map_err(|_| ApiError::INTERNAL);
    }

    if matches!(route, Route::SessionStatus) {
        let started = now_ms();
        let status = session::status(env).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return status;
    }
    let url = req
        .url()
        .map_err(|_| ApiError::bad("invalid_request_url"))?;
    if let Route::TrackDownload(id) = route {
        return download::route(env, id, &url, log).await;
    }
    if let Route::TrackFile(id) = route {
        let started = now_ms();
        let result = track_file::route(env, id, &url).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return result;
    }
    if matches!(route, Route::Match) {
        let started = now_ms();
        let result = matching::find(env, &url).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return Response::from_json(&result?).map_err(|_| ApiError::INTERNAL);
    }
    let (call, resolved) = route.call(&url)?;
    if route.requires_owner() {
        // Owner account data never enters the shared cache.
        let started = now_ms();
        let result = owner_catalog(env, &call).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return Response::from_json(&result?).map_err(|_| ApiError::INTERNAL);
    }
    let cache = Cache::default();
    let key = call.cache_key(&url);
    let cached = match cache.get(&key, false).await {
        Ok(Some(mut response)) => response.json::<Value>().await.ok(),
        _ => None,
    };
    let value = match cached {
        Some(value) => {
            log.cache_hit = true;
            value
        }
        None => {
            let started = now_ms();
            let result = catalog(env, &call).await;
            log.upstream_ms = now_ms().saturating_sub(started);
            let value = result?;
            if let Ok(mut response) = Response::from_json(&value) {
                if response
                    .headers_mut()
                    .set("Cache-Control", &format!("public, max-age={}", call.ttl))
                    .is_ok()
                {
                    ctx.wait_until(async move {
                        let _ = cache.put(&key, response).await;
                    });
                }
            }
            value
        }
    };
    let value = match resolved {
        Some(reference) => json!({ "type": reference.kind, "id": reference.id, "object": value }),
        None => value,
    };
    Response::from_json(&value).map_err(|_| ApiError::INTERNAL)
}

fn authenticate(
    req: &Request,
    env: &Env,
    owner_only: bool,
) -> std::result::Result<String, ApiError> {
    let header = req.headers().get("Authorization").ok().flatten();
    let owner = env
        .secret("OWNER_API_KEY")
        .map_err(|_| ApiError::INTERNAL)?
        .to_string();
    let readers = if owner_only {
        String::new()
    } else {
        env.secret("API_KEYS")
            .ok()
            .map(|value| value.to_string())
            .unwrap_or_default()
    };
    authorize(header.as_deref(), &owner, &readers, owner_only)
}

/// Checks an `Authorization` header against the owner key and, unless `owner_only`, the
/// read-only `readers` list (JSON array or comma/newline separated). Returns the key's
/// hex SHA-256, used as its rate-limit key.
fn authorize(
    header: Option<&str>,
    owner: &str,
    readers: &str,
    owner_only: bool,
) -> std::result::Result<String, ApiError> {
    let unauthorized = if owner_only {
        ApiError::new(403, "forbidden")
    } else {
        ApiError::new(401, "unauthorized")
    };
    let header = header.ok_or_else(|| unauthorized.clone())?;
    let mut parts = header.split_ascii_whitespace();
    let (Some(scheme), Some(key), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(unauthorized);
    };
    if !scheme.eq_ignore_ascii_case("bearer") || key.len() > 1024 {
        return Err(unauthorized);
    }
    if owner.is_empty() {
        return Err(ApiError::INTERNAL);
    }
    let hash = Sha256::digest(key.as_bytes());
    let mut accepted = hash.ct_eq(&Sha256::digest(owner.as_bytes()));
    if !owner_only {
        let readers = readers.trim();
        let keys: Vec<String> = if readers.starts_with('[') {
            serde_json::from_str(readers).map_err(|_| ApiError::INTERNAL)?
        } else {
            readers
                .split([',', '\n'])
                .map(|key| key.trim().to_owned())
                .collect()
        };
        for key in keys.iter().filter(|key| !key.is_empty()) {
            accepted |= hash.ct_eq(&Sha256::digest(key.as_bytes()));
        }
    }
    if !bool::from(accepted) {
        return Err(unauthorized);
    }
    Ok(hash
        .iter()
        .fold(String::with_capacity(64), |mut encoded, byte| {
            let _ = write!(&mut encoded, "{byte:02x}");
            encoded
        }))
}

async fn rate_limit(env: &Env, rate_key: String) -> std::result::Result<(), ApiError> {
    let outcome = env
        .rate_limiter("REQUEST_LIMIT")
        .map_err(|_| ApiError::INTERNAL)?
        .limit(rate_key)
        .await
        .map_err(|_| ApiError::new(503, "rate_limit_unavailable"))?;
    if !outcome.success {
        return Err(ApiError::new(429, "rate_limit_exceeded"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct UpstreamError {
    message: Option<String>,
}

enum CatalogResponse {
    Success(String),
    RejectedCredentials,
    Failure(ApiError),
}

async fn catalog(env: &Env, call: &Call) -> std::result::Result<Value, ApiError> {
    let body = upstream_body(env, call).await?;
    let normalized = call
        .resource
        .normalize(&body)
        .map_err(|_| ApiError::UPSTREAM)?
        .ok_or(ApiError::UPSTREAM)?;
    if matches!(call.resource, Resource::Entity(Kind::Playlist)) && normalized["is_public"] != true
    {
        return Err(ApiError::NOT_FOUND);
    }
    Ok(normalized)
}

/// Raw upstream JSON for `call`, recovering rejected app credentials once.
async fn upstream_body(env: &Env, call: &Call) -> std::result::Result<String, ApiError> {
    let token = user_token(env);
    let credentials = credentials::read(env).await?;
    let outcome = request_catalog(call, &credentials.app_id, token.as_deref()).await?;
    let outcome = match outcome {
        CatalogResponse::RejectedCredentials => {
            let replacement = credentials::recover(env, &credentials).await?;
            request_catalog(call, &replacement.app_id, token.as_deref()).await?
        }
        outcome => outcome,
    };
    match outcome {
        CatalogResponse::Success(body) => Ok(body),
        CatalogResponse::Failure(error) => Err(error),
        CatalogResponse::RejectedCredentials => Err(ApiError::CREDENTIALS),
    }
}

/// Owner account views use the kept-alive session, replay once on a rejected
/// token and recover rejected app credentials like the shared catalog path.
async fn owner_catalog(env: &Env, call: &Call) -> std::result::Result<Value, ApiError> {
    let outcome = session::with_session(env, async |session, _| {
        let token = Some(session.token.expose());
        let attempt = async {
            let credentials = credentials::read(env).await?;
            match request_catalog(call, &credentials.app_id, token).await? {
                CatalogResponse::RejectedCredentials => {
                    let replacement = credentials::recover(env, &credentials).await?;
                    request_catalog(call, &replacement.app_id, token).await
                }
                outcome => Ok(outcome),
            }
        };
        Ok(match attempt.await {
            Ok(CatalogResponse::Success(body)) => Ok(body),
            Ok(CatalogResponse::Failure(error))
                if error.code == "upstream_authentication_required" =>
            {
                return Err(SessionError::Expired);
            }
            Ok(CatalogResponse::Failure(error)) | Err(error) => Err(error),
            Ok(CatalogResponse::RejectedCredentials) => Err(ApiError::CREDENTIALS),
        })
    })
    .await;
    let body = outcome.map_err(ApiError::from)??;
    call.resource
        .normalize(&body)
        .map_err(|_| ApiError::UPSTREAM)?
        .ok_or(ApiError::UPSTREAM)
}

/// The owner's upstream sign-in; swap for the session accessor once it lands.
fn user_token(env: &Env) -> Option<String> {
    env.secret("UPSTREAM_USER_AUTH_TOKEN")
        .ok()
        .map(|secret| secret.to_string())
}

async fn request_catalog(
    call: &Call,
    app_id: &str,
    token: Option<&str>,
) -> std::result::Result<CatalogResponse, ApiError> {
    let url = call.upstream_url(app_id)?;
    let headers = Headers::new();
    headers
        .set("Accept", "application/json")
        .map_err(|_| ApiError::INTERNAL)?;
    headers
        .set("X-App-Id", app_id)
        .map_err(|_| ApiError::CREDENTIALS)?;
    if let Some(token) = token.filter(|token| !token.is_empty()) {
        headers
            .set("X-User-Auth-Token", token)
            .map_err(|_| ApiError::INTERNAL)?;
    }
    let mut response = fetch_upstream(&url, headers).await?;
    let status = response.status_code();
    match status {
        200 => {
            let body = response.text().await.map_err(|_| ApiError::UPSTREAM)?;
            Ok(CatalogResponse::Success(body))
        }
        400 | 401 => {
            let error = response
                .json::<UpstreamError>()
                .await
                .ok()
                .and_then(|error| error.message)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if error.contains("invalid app id")
                || error.contains("invalid app_id")
                || error.contains("invalid application id")
                || error.contains("signature")
            {
                return Ok(CatalogResponse::RejectedCredentials);
            }
            let error = if status == 401 {
                ApiError::new(502, "upstream_authentication_required")
            } else {
                ApiError::bad("upstream_rejected_query")
            };
            Ok(CatalogResponse::Failure(error))
        }
        404 => Ok(CatalogResponse::Failure(ApiError::NOT_FOUND)),
        429 => Ok(CatalogResponse::Failure(ApiError::new(
            503,
            "upstream_rate_limited",
        ))),
        _ => Ok(CatalogResponse::Failure(ApiError::UPSTREAM)),
    }
}

async fn fetch_upstream(url: &Url, headers: Headers) -> std::result::Result<Response, ApiError> {
    let mut init = RequestInit::new();
    init.with_headers(headers)
        .with_redirect(RequestRedirect::Manual);
    let request = Request::new_with_init(url.as_str(), &init).map_err(|_| ApiError::UPSTREAM)?;
    send_upstream(request).await
}

async fn send_upstream(request: Request) -> std::result::Result<Response, ApiError> {
    let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(10_000));
    Fetch::Request(request)
        .send_with_signal(&signal)
        .await
        .map_err(|_| ApiError::UPSTREAM)
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

fn request_id(req: &Request) -> Result<String> {
    if let Some(ray) = req.headers().get("cf-ray")?.filter(|ray| {
        !ray.is_empty()
            && ray.len() <= 128
            && ray
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }) {
        return Ok(ray);
    }
    let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    let crypto = global.crypto()?;
    Ok(crypto.random_uuid())
}
