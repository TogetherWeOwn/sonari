mod canary;
mod catalog_cache;
mod cost;
mod credentials;
mod download;
mod error;
mod jobs;
mod keys;
mod live_catalog;
mod match_batch;
mod matching;
mod meta;
mod openapi;
mod outbound;
mod refresh;
mod release_types;
mod routes;
mod session;
mod session_rejection;
mod track_file;
mod upstream;

use std::fmt::Write as _;

use catalog_core::jobs::{valid_job_id, Policies};
use catalog_core::{catalog::Resource, resolve::Kind, session::SessionError};
use futures_channel::oneshot;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use worker::wasm_bindgen::JsCast;
use worker::*;

use crate::error::ApiError;
use crate::routes::{Access, Call, CatalogRequest, Route};

pub(crate) struct Caller {
    pub label: String,
    hash: [u8; 32],
    key: String,
}

impl Caller {
    fn rate_key(&self) -> String {
        self.hash
            .iter()
            .fold(String::with_capacity(64), |mut encoded, byte| {
                let _ = write!(&mut encoded, "{byte:02x}");
                encoded
            })
    }

    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    pub(crate) fn key_sha256(&self) -> String {
        self.rate_key()
    }
}

#[derive(Default)]
struct RequestLog {
    request_id: String,
    version: Option<String>,
    duration_ms: u64,
    upstream_ms: u64,
    cache_hit: bool,
    cache_stale: bool,
    key: Option<String>,
    credential_id: Option<String>,
    usage_hash: Option<String>,
    job: Option<String>,
}

impl RequestLog {
    fn record_caller(&mut self, caller: &Caller, route: Route<'_>) {
        self.key = Some(caller.label.clone());
        self.credential_id = Some(keys::registry::caller_id(caller));
        match route {
            Route::Job(id)
            | Route::JobRedeliver(id)
            | Route::JobRetry(id)
            | Route::JobFiles(id)
            | Route::JobFile(id, _)
            | Route::JobLive(id)
                if valid_job_id(id) =>
            {
                self.job = Some(id.to_owned());
            }
            _ => {}
        }
    }

    fn entry(&self, route: Route<'_>, status: u16, error: Option<&'static str>) -> Value {
        json!({
            "route": route.name(),
            "status": status,
            "version": self.version,
            "duration_ms": self.duration_ms,
            "upstream_ms": self.upstream_ms,
            "cache_hit": self.cache_hit,
            "cache_stale": self.cache_stale,
            "request_id": self.request_id,
            "error": error,
            "key": self.key,
            "credential_id": self.credential_id,
            "job": self.job,
        })
    }
}

#[event(fetch)]
async fn fetch(mut req: Request, env: Env, ctx: Context) -> Result<Response> {
    let started = now_ms();
    let path = req.path();
    let route = Route::from_path(&path);
    let mut log = RequestLog {
        request_id: request_id(&req),
        version: env.var("DEPLOY_COMMIT").ok().map(|value| value.to_string()),
        ..RequestLog::default()
    };
    let (result, activity) = cost::measure(handle(&mut req, &env, &ctx, route, &mut log)).await;
    if matches!(route, Route::MatchBatch) {
        log.cache_hit = activity.traffic.cache_hits > 0 && activity.traffic.cache_misses == 0;
    }
    if let Some(hash) = log.usage_hash.take() {
        let traffic = if matches!(route, Route::TlsTrace) {
            cost::Traffic::default()
        } else {
            activity.traffic
        };
        keys::record_request(&env, &ctx, hash, started, traffic, &log);
    }
    let cache_control = if matches!(route, Route::JobFile(..) | Route::JobLive(_)) {
        "private, no-store, no-transform"
    } else {
        "private, no-store"
    };
    let head = req.inner().method() == "HEAD";
    let decorate = |mut response: Response| -> Result<Response> {
        response.headers_mut().set("Cache-Control", cache_control)?;
        response
            .headers_mut()
            .set("X-Request-Id", &log.request_id)?;
        Ok(response)
    };
    let render_error = |error: ApiError| {
        let response = error.response(&log.request_id, head, route.methods())?;
        decorate(response).map(|response| (response, Some(error.code())))
    };
    let (response, error) = match result {
        Ok(response) if (400..600).contains(&response.status_code()) => {
            render_error(ApiError::INTERNAL)
        }
        Ok(response) => decorate(response).map(|response| (response, None)),
        Err(error) => render_error(error),
    }
    .or_else(|_| render_error(ApiError::INTERNAL))?;
    log.duration_ms = now_ms().saturating_sub(started);
    let mut entry = log.entry(route, response.status_code(), error);
    entry["cost"] = activity.fields();
    console_log!("{}", entry);
    Ok(response)
}

#[event(scheduled)]
async fn scheduled(event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    match event.cron().as_str() {
        canary::CRON => {
            canary::scheduled(&env, event.schedule() as u64).await;
            return;
        }
        "0 * * * *" => {}
        _ => return,
    }
    let ((), activity) = cost::measure(async {
        jobs::sweep(&env).await;
        session::hourly(&env).await;
        credentials::hourly(&env).await;
    })
    .await;
    activity.log("scheduled");
    cost::daily(&env, event.schedule() as u64).await;
}

#[event(queue)]
async fn queue(batch: MessageBatch<jobs::Task>, env: Env, _ctx: Context) -> Result<()> {
    let ((), activity) = cost::measure(jobs::queue(batch, &env)).await;
    activity.log("queue");
    Ok(())
}

async fn handle(
    req: &mut Request,
    env: &Env,
    ctx: &Context,
    route: Route<'_>,
    log: &mut RequestLog,
) -> std::result::Result<Response, ApiError> {
    let caller = if route.access() == Access::Public {
        None
    } else {
        let caller = authenticate(req, env, route.access()).await?;
        log.record_caller(&caller, route);
        Some(caller)
    };
    if matches!(route, Route::Unknown) {
        return Err(ApiError::NOT_FOUND);
    }
    // The raw method: workers-rs reads unknown extension methods as GET.
    if !route.methods().contains(&req.inner().method().as_str()) {
        return Err(ApiError::METHOD_NOT_ALLOWED);
    }
    if let Some(caller) = &caller {
        rate_limit(env, caller.rate_key()).await?;
        match route {
            Route::KeySelf => return keys::self_usage(env, caller).await,
            Route::KeyUsage => return keys::summary(env, caller).await,
            _ => {}
        }
        log.usage_hash = Some(caller.key_sha256());
    }
    if matches!(route, Route::Health) {
        return health(env, log.version.as_deref());
    }

    // These save a job before they queue its work, so they also finish when the caller hangs up.
    let (_unfinished, finished) = oneshot::channel::<()>();
    if matches!(route, Route::Jobs | Route::JobRetry(_) | Route::Start(_)) {
        ctx.wait_until(async move {
            let _ = finished.await;
        });
    }

    if let Some(caller) = &caller {
        match route {
            Route::Canary => return canary::prepare(env).await,
            Route::KeyList | Route::KeyRotate | Route::KeyRevoke(_) | Route::CallbackRotate => {
                return keys::admin(req, env, caller, route).await;
            }
            Route::Usage => return keys::history(req, env, caller).await,
            Route::Jobs if req.method() == Method::Get => {
                return jobs::list::handle(req, env, caller).await;
            }
            Route::Jobs => return jobs::create(req, env, caller, log, None).await,
            Route::Starts => return jobs::tickets::open(env, caller).await,
            Route::Start(id) if req.inner().method() == "DELETE" => {
                return jobs::tickets::close(env, id, caller).await;
            }
            Route::Start(id) => return jobs::create(req, env, caller, log, Some(id)).await,
            Route::Job(id) if req.inner().method() == "DELETE" => {
                return jobs::cancel(env, ctx, id, caller).await;
            }
            Route::Job(id) => return jobs::status(env, id, caller).await,
            Route::JobRetry(id) => return jobs::retry(env, id, caller).await,
            Route::JobRedeliver(id) => return jobs::redeliver(env, id, caller).await,
            Route::JobFiles(id) => return jobs::files(req, env, ctx, id, caller).await,
            Route::JobFile(id, name) => return jobs::file(req, env, ctx, id, name, caller).await,
            Route::JobLive(id) => return jobs::live(req, env, ctx, id, caller).await,
            _ => {}
        }
    }
    if matches!(route, Route::SessionStatus) {
        let started = now_ms();
        let status = session::status(env, &log.request_id).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return status;
    }
    if matches!(route, Route::TlsTrace) {
        let started = now_ms();
        let result = tls_trace().await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return Response::from_json(&result?).map_err(|_| ApiError::INTERNAL);
    }
    if matches!(route, Route::OpenApi) {
        let configured = env.var("APP_NAME").ok().map(|value| value.to_string());
        return openapi::response(catalog_core::app_name(configured.as_deref()));
    }
    let url = req.url().map_err(|_| ApiError::INVALID_REQUEST_URL)?;
    if matches!(route, Route::MatchBatch) {
        let caller = caller.ok_or(ApiError::INTERNAL)?;
        return match_batch::respond(req, env, ctx, &url, &caller.hash, log).await;
    }
    if let Route::TrackDownload(id) = route {
        let slot = jobs::TransferSlot::acquire(req, env, ctx).await?;
        return download::route(env, id, &url, log, slot).await;
    }
    if let Route::TrackFile(id) = route {
        let slot = jobs::TransferSlot::acquire(req, env, ctx).await?;
        let started = now_ms();
        let result = track_file::route(env, id, &url, &log.request_id, &slot).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        slot.release().await;
        return result;
    }
    let mut request = route.catalog_request(&url)?;
    if let (Route::ArtistReleases(id), CatalogRequest::Upstream(call, _)) = (route, &mut request) {
        if let Some(value) = call.args.get("release_type").cloned() {
            let kind = release_types::resolve(env, ctx, &url, id, &value).await?;
            call.arg("release_type", kind);
        }
    }
    if route.access() == Access::Owner {
        let CatalogRequest::Upstream(call, _) = request else {
            return Err(ApiError::INTERNAL);
        };
        let started = now_ms();
        let result = owner_catalog(env, &call, &log.request_id).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        return Response::from_json(&result?).map_err(|_| ApiError::INTERNAL);
    }

    let caller = caller.ok_or(ApiError::INTERNAL)?;
    let (key, ttl) = request
        .cache_entry(&url, &caller.hash)
        .ok_or(ApiError::INTERNAL)?;
    catalog_cache::respond(ctx, log, env, route.name(), request, key, ttl).await
}

fn health(env: &Env, version: Option<&str>) -> std::result::Result<Response, ApiError> {
    let configured = env.var("APP_NAME").ok().map(|value| value.to_string());
    let body = health_body(catalog_core::app_name(configured.as_deref()), version);
    Response::from_json(&body).map_err(|_| ApiError::INTERNAL)
}

pub(crate) fn health_body(name: &str, version: Option<&str>) -> Value {
    let mut body = json!({
        "ok": true,
        "name": name,
        "commit": version,
    });
    if cfg!(feature = "load-fixtures") {
        body["upstream"] = json!("load-fixtures");
    }
    body
}

async fn authenticate(
    req: &Request,
    env: &Env,
    access: Access,
) -> std::result::Result<Caller, ApiError> {
    use keys::registry::{self, Role};

    let header = req.headers().get("Authorization").ok().flatten();
    let key = bearer(header.as_deref(), access)?;
    let hash: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let configured = configured_grant(env, &hash, access)?;
    if configured.is_none() {
        if !registry::is_minted_owner(key) {
            return Err(denial(access));
        }
        let ip = req
            .headers()
            .get("CF-Connecting-IP")
            .ok()
            .flatten()
            .unwrap_or_default();
        rate_limit(env, format!("credential-probe:{ip}")).await?;
    }
    let role = configured.as_ref().map(|label| {
        if label == catalog_core::jobs::OWNER {
            Role::Owner
        } else {
            Role::Scoped
        }
    });
    let label = match registry::check(env, &hash, role, true).await? {
        Some(Role::Owner) => catalog_core::jobs::OWNER.to_owned(),
        Some(Role::Scoped) => configured.ok_or(ApiError::INTERNAL)?,
        None => return Err(denial(access)),
    };
    Ok(Caller {
        label,
        hash,
        key: key.to_owned(),
    })
}

fn owner_secret(env: &Env) -> std::result::Result<String, ApiError> {
    let owner = env
        .secret("OWNER_API_KEY")
        .map_err(|_| ApiError::INTERNAL)?
        .to_string();
    if owner.is_empty() {
        return Err(ApiError::INTERNAL);
    }
    Ok(owner)
}

fn configured_grant(
    env: &Env,
    hash: &[u8; 32],
    access: Access,
) -> std::result::Result<Option<String>, ApiError> {
    let owner = owner_secret(env)?;
    let readers = reader_keys(env);
    match grant(hash, &owner, &readers, &jobs::policies(env)?, access) {
        Ok(label) => Ok(Some(label)),
        Err(error) if error.status() == 500 => Err(error),
        Err(_) => Ok(None),
    }
}

fn denial(access: Access) -> ApiError {
    match access {
        Access::Public | Access::AnyKey | Access::Catalog => ApiError::UNAUTHORIZED,
        Access::Owner | Access::Download => ApiError::FORBIDDEN,
    }
}

fn bearer(header: Option<&str>, access: Access) -> std::result::Result<&str, ApiError> {
    let header = header.ok_or_else(|| denial(access))?;
    let mut parts = header.split_ascii_whitespace();
    let (Some(scheme), Some(key), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(denial(access));
    };
    if !scheme.eq_ignore_ascii_case("bearer") || key.len() > 1024 {
        return Err(denial(access));
    }
    Ok(key)
}

#[cfg(test)]
fn authorize(
    header: Option<&str>,
    owner: &str,
    readers: &str,
    policies: &Policies,
    access: Access,
) -> std::result::Result<Caller, ApiError> {
    let key = bearer(header, access)?;
    if owner.is_empty() {
        return Err(ApiError::INTERNAL);
    }
    let hash: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let label = grant(&hash, owner, readers, policies, access).map_err(|error| {
        if error.status() == 500 {
            error
        } else {
            denial(access)
        }
    })?;
    Ok(Caller {
        label,
        hash,
        key: key.to_owned(),
    })
}

fn grant(
    hash: &[u8; 32],
    owner: &str,
    readers: &str,
    policies: &Policies,
    access: Access,
) -> std::result::Result<String, ApiError> {
    let owner: [u8; 32] = Sha256::digest(owner.as_bytes()).into();
    let identity = policies.identify(hash, &owner, &reader_hashes(readers)?);
    policies
        .authorize(identity, access)
        .map_err(|status| match status {
            401 => ApiError::UNAUTHORIZED,
            _ => ApiError::FORBIDDEN,
        })
}

fn reader_keys(env: &Env) -> String {
    env.secret("API_KEYS")
        .ok()
        .map(|value| value.to_string())
        .unwrap_or_default()
}

fn reader_hashes(readers: &str) -> std::result::Result<Vec<[u8; 32]>, ApiError> {
    let readers = readers.trim();
    let readers: Vec<String> = if readers.starts_with('[') {
        serde_json::from_str(readers).map_err(|_| ApiError::INTERNAL)?
    } else {
        readers
            .split([',', '\n'])
            .map(|key| key.trim().to_owned())
            .collect()
    };
    Ok(readers
        .iter()
        .filter(|key| !key.is_empty())
        .map(|key| Sha256::digest(key.as_bytes()).into())
        .collect())
}

pub(crate) async fn credential_active(
    env: &Env,
    label: &str,
    key_sha256: &str,
) -> std::result::Result<bool, ApiError> {
    use keys::registry::{self, Role};

    let Some(hash) = catalog_core::jobs::unhex32(key_sha256) else {
        return Ok(false);
    };
    let owner = label == catalog_core::jobs::OWNER;
    let configured = configured_grant(env, &hash, Access::Download)?;
    let role = match configured.as_deref() {
        Some(held) if held == label && owner => Some(Role::Owner),
        Some(held) if held == label => Some(Role::Scoped),
        _ if owner => None,
        _ => return Ok(false),
    };
    let needed = if owner { Role::Owner } else { Role::Scoped };
    Ok(registry::check(env, &hash, role, false).await? == Some(needed))
}

async fn rate_limit(env: &Env, rate_key: String) -> std::result::Result<(), ApiError> {
    let outcome = env
        .rate_limiter("REQUEST_LIMIT")
        .map_err(|_| ApiError::INTERNAL)?
        .limit(rate_key)
        .await
        .map_err(|_| ApiError::RATE_LIMIT_UNAVAILABLE)?;
    if !outcome.success {
        return Err(ApiError::RATE_LIMIT_EXCEEDED);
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

impl CatalogResponse {
    fn body(self) -> std::result::Result<String, ApiError> {
        match self {
            Self::Success(body) => Ok(body),
            Self::Failure(error) => Err(error),
            Self::RejectedCredentials => Err(ApiError::CREDENTIALS),
        }
    }
}

pub(crate) async fn catalog(env: &Env, call: &Call) -> std::result::Result<Value, ApiError> {
    let body = upstream_body(env, call).await?;
    normalize_catalog(call, &body)
}

fn normalize_catalog(call: &Call, body: &str) -> std::result::Result<Value, ApiError> {
    let normalized = call
        .resource
        .normalize(body)
        .map_err(|_| ApiError::UPSTREAM)?
        .ok_or(ApiError::UPSTREAM)?;
    if matches!(call.resource, Resource::Entity(Kind::Playlist)) && normalized["is_public"] != true
    {
        return Err(ApiError::NOT_FOUND);
    }
    Ok(normalized)
}

async fn upstream_body(env: &Env, call: &Call) -> std::result::Result<String, ApiError> {
    let token = env
        .secret("UPSTREAM_USER_AUTH_TOKEN")
        .ok()
        .map(|secret| secret.to_string());
    catalog_with_app(env, call, token.as_deref(), false)
        .await?
        .body()
}

async fn catalog_with_app(
    env: &Env,
    call: &Call,
    token: Option<&str>,
    live: bool,
) -> std::result::Result<CatalogResponse, ApiError> {
    let app_id = credentials::catalog_app_id(env).await?;
    match request_catalog(env, call, app_id.as_str(), token, live).await? {
        CatalogResponse::RejectedCredentials => {
            let replacement = credentials::recover_catalog(env, &app_id).await?;
            request_catalog(env, call, &replacement.app_id, token, live).await
        }
        outcome => Ok(outcome),
    }
}

async fn owner_catalog(
    env: &Env,
    call: &Call,
    request_id: &str,
) -> std::result::Result<Value, ApiError> {
    let outcome = session::with_session(env, Some(request_id), async |session, _| {
        let token = Some(session.token.expose());
        let attempt = async {
            let credentials = credentials::read(env).await?;
            match request_catalog(env, call, &credentials.app_id, token, false).await? {
                CatalogResponse::RejectedCredentials => {
                    let replacement = credentials::recover(env, &credentials).await?;
                    request_catalog(env, call, &replacement.app_id, token, false).await
                }
                outcome => Ok(outcome),
            }
        };
        Ok(match attempt.await {
            Ok(CatalogResponse::Success(body)) => Ok(body),
            Ok(CatalogResponse::Failure(error))
                if error.code() == "upstream_authentication_required" =>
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

async fn request_catalog(
    env: &Env,
    call: &Call,
    app_id: &str,
    token: Option<&str>,
    live: bool,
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
    if live {
        return live_catalog::send(env, || upstream_request(&url, headers.clone())).await;
    }
    classify_catalog(upstream::get(env, &url, headers).await?)
        .await
        .map_err(|_| ApiError::UPSTREAM)
}

async fn classify_catalog(mut response: Response) -> Result<CatalogResponse> {
    let status = response.status_code();
    match status {
        200 => {
            let body = response.text().await?;
            Ok(CatalogResponse::Success(body))
        }
        400 | 401 => {
            let error = serde_json::from_str::<UpstreamError>(&response.text().await?)
                .ok()
                .and_then(|error| error.message)
                .unwrap_or_default();
            if credentials::rejects_app_id(&error)
                || error.to_ascii_lowercase().contains("signature")
            {
                return Ok(CatalogResponse::RejectedCredentials);
            }
            let error = if status == 401 {
                ApiError::UPSTREAM_AUTHENTICATION_REQUIRED
            } else {
                ApiError::UPSTREAM_REJECTED_QUERY
            };
            Ok(CatalogResponse::Failure(error))
        }
        404 => Ok(CatalogResponse::Failure(ApiError::NOT_FOUND)),
        _ => Ok(CatalogResponse::Failure(ApiError::UPSTREAM)),
    }
}

async fn fetch_upstream(url: &Url, headers: Headers) -> std::result::Result<Response, ApiError> {
    send_upstream(upstream_request(url, headers)?).await
}

fn upstream_request(url: &Url, headers: Headers) -> std::result::Result<Request, ApiError> {
    let mut init = RequestInit::new();
    init.with_headers(headers)
        .with_redirect(RequestRedirect::Manual);
    Request::new_with_init(url.as_str(), &init).map_err(|_| ApiError::UPSTREAM)
}

async fn send_upstream(request: Request) -> std::result::Result<Response, ApiError> {
    let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(10_000));
    cost::upstream();
    outbound::send(request, &signal)
        .await
        .map_err(|_| ApiError::UPSTREAM)
}

async fn tls_trace() -> std::result::Result<catalog_core::tls_trace::TlsTrace, ApiError> {
    use futures_util::StreamExt;
    const MAX_TRACE_BYTES: usize = 4096;
    let url = Url::parse(catalog_core::tls_trace::TRACE_URL).map_err(|_| ApiError::INTERNAL)?;
    let mut response = fetch_upstream(&url, Headers::new()).await?;
    if response.status_code() != 200 {
        return Err(ApiError::UPSTREAM);
    }
    let mut body = Vec::new();
    let mut chunks = response.stream().map_err(|_| ApiError::UPSTREAM)?;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| ApiError::UPSTREAM)?;
        if body.len() + chunk.len() > MAX_TRACE_BYTES {
            return Err(ApiError::UPSTREAM);
        }
        body.extend(chunk);
    }
    let body = String::from_utf8(body).map_err(|_| ApiError::UPSTREAM)?;
    Ok(catalog_core::tls_trace::parse(&body))
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

pub(crate) fn random_id() -> Result<String> {
    let global: web_sys::WorkerGlobalScope = js_sys::global().unchecked_into();
    Ok(global.crypto()?.random_uuid())
}

fn request_id(req: &Request) -> String {
    if let Some(ray) = req.headers().get("cf-ray").ok().flatten().filter(|ray| {
        !ray.is_empty()
            && ray.len() <= 128
            && ray
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    }) {
        return ray;
    }
    random_id().unwrap_or_else(|_| format!("{:x}-{:x}", now_ms(), js_sys::Math::random().to_bits()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_body_and_request_log_share_the_reference() {
        let log = RequestLog {
            request_id: "abc123".into(),
            version: Some("example-commit".into()),
            duration_ms: 12,
            ..RequestLog::default()
        };
        let error = ApiError::UNAUTHORIZED;
        let entry = log.entry(Route::Unknown, error.status(), Some(error.code()));
        assert_eq!(error.body(&log.request_id)["error"]["request_id"], "abc123");
        assert_eq!(entry["request_id"], "abc123");
        assert_eq!(entry["version"], "example-commit");
        assert_eq!(entry["duration_ms"], 12);
        assert_eq!(entry["error"], "unauthorized");
        assert!(entry["key"].is_null());
        assert!(entry["credential_id"].is_null());
        assert!(entry["job"].is_null());
    }

    #[test]
    fn overlapping_owner_requests_log_distinct_registry_ids() {
        let policies = Policies::parse(None).unwrap();
        let [old_id, new_id] =
            [("before", "old-owner-key"), ("after", "new-owner-key")].map(|(request_id, key)| {
                let caller = authorize(
                    Some(&format!("Bearer {key}")),
                    key,
                    "",
                    &policies,
                    Access::Download,
                )
                .unwrap_or_else(|_| panic!("expected an authenticated owner"));
                let mut log = RequestLog {
                    request_id: request_id.into(),
                    ..RequestLog::default()
                };
                log.record_caller(&caller, Route::Jobs);
                let entry = log.entry(Route::Jobs, 200, None);
                assert_eq!(entry["request_id"], request_id);
                assert_eq!(entry["key"], "owner");
                let id = keys::registry::caller_id(&caller);
                assert_eq!(entry["credential_id"], id);
                let serialized = entry.to_string();
                assert!(!serialized.contains(key));
                assert!(!serialized.contains(&caller.key_sha256()));
                id
            });
        assert_ne!(old_id, new_id);
    }

    #[test]
    fn authenticated_rejection_log_uses_credential_id_and_validated_job_id() {
        let id = "0b7d4c6e-1f7a-4a59-9d1e-2c3b4a5d6e7f";
        let invalid = format!("{id}private-suffix");
        let file_name = "private-file.flac";
        let cases = [
            (Route::Search, "/v1/search", None),
            (Route::Job(id), "/v1/jobs/:id", Some(id)),
            (Route::JobRetry(id), "/v1/jobs/:id/retry", Some(id)),
            (
                Route::JobRedeliver(id),
                "/v1/jobs/:id/callback/redeliver",
                Some(id),
            ),
            (Route::JobFiles(id), "/v1/jobs/:id/files", Some(id)),
            (Route::JobLive(id), "/v1/jobs/:id/live", Some(id)),
            (
                Route::JobFile(id, file_name),
                "/v1/jobs/:id/files/:name",
                Some(id),
            ),
            (Route::Job(&invalid), "/v1/jobs/:id", None),
            (Route::JobFiles(&invalid), "/v1/jobs/:id/files", None),
            (
                Route::JobFile(&invalid, file_name),
                "/v1/jobs/:id/files/:name",
                None,
            ),
        ];
        let active = policies(false);
        for (route, route_name, expected_job) in cases {
            let caller = authorize(
                Some("Bearer service-key"),
                "owner-key",
                "",
                &active,
                route.access(),
            )
            .unwrap_or_else(|_| panic!("{route_name} refused the service key"));
            let mut log = RequestLog {
                request_id: "rejection-reference".into(),
                ..RequestLog::default()
            };
            log.record_caller(&caller, route);

            for (status, error) in [(405, "method_not_allowed"), (429, "rate_limit_exceeded")] {
                let entry = log.entry(route, status, Some(error));
                assert_eq!(entry["request_id"], "rejection-reference");
                assert_eq!(entry["status"], status);
                assert_eq!(entry["error"], error);
                assert_eq!(entry["key"], "service-a");
                assert_eq!(entry["credential_id"], keys::registry::caller_id(&caller));
                assert_eq!(entry["route"], route_name);
                assert_eq!(entry["job"], json!(expected_job));
                let serialized = entry.to_string();
                for private in [
                    "service-key",
                    caller.key_sha256().as_str(),
                    &invalid,
                    file_name,
                ] {
                    assert!(!serialized.contains(private));
                }
            }
        }
    }

    #[test]
    fn request_path_rules_hold_in_source() {
        let lib = include_str!("lib.rs");
        let (jobs, session) = (include_str!("jobs/mod.rs"), include_str!("session.rs"));
        let playlist = include_str!("jobs/playlist.rs");
        let rules = [
            (
                lib,
                "async fn fetch(",
                &[
                    "Ok(response) if (400..600).contains(&response.status_code())",
                    "render_error(ApiError::INTERNAL)",
                ][..],
                "only ApiError carries public failure codes",
            ),
            (
                lib,
                "async fn handle(",
                &[
                    "let caller = if route.access() == Access::Public {",
                    "authenticate(req, env, route.access())",
                    "ApiError::NOT_FOUND",
                    "ApiError::METHOD_NOT_ALLOWED",
                ][..],
                "only /health answers without a key, so unknown paths and methods reveal nothing",
            ),
            (
                lib,
                "async fn handle(",
                &[
                    "ApiError::METHOD_NOT_ALLOWED",
                    "rate_limit(env, caller.rate_key())",
                ][..],
                "only routed requests spend the key's request budget",
            ),
            (
                lib,
                "async fn handle(",
                &["release_types::resolve(", "catalog_cache::respond("][..],
                "an unknown release category is rejected before the paced upstream release call",
            ),
            (
                lib,
                "async fn authenticate(",
                &[
                    "registry::is_minted_owner(key)",
                    "rate_limit(env, format!(\"credential-probe:{ip}\"))",
                    "registry::check(",
                ][..],
                "bound lookups for keys that could have been minted by the registry",
            ),
            (
                lib,
                "fn upstream_request(",
                &["RequestRedirect::Manual"][..],
                "manual redirects: a 3xx is a failure, never another host's trace",
            ),
            (
                jobs,
                "pub(crate) async fn bounded_body(",
                &["declared_length(", ".bytes()"][..],
                "refuse oversized or unsized bodies before buffering anything",
            ),
            (
                playlist,
                "pub(super) async fn load(",
                &["owner_catalog(env, &call, request_id)"][..],
                "the owner session can read private playlists without using the catalog cache",
            ),
            (
                session,
                "pub(crate) async fn coordinate(",
                &[
                    "source.kv_key != request.key",
                    "SessionError::Unavailable",
                    ".kv(\"CREDENTIALS\")",
                ][..],
                "a caller from a previous deployment may be using the old secret",
            ),
        ];
        for (source, function, markers, rule) in rules {
            let mut rest = source
                .split(&format!("\n{function}"))
                .nth(1)
                .and_then(|rest| rest.split("\n}\n").next())
                .unwrap_or_else(|| panic!("{function} not found"));
            for marker in markers {
                let at = rest
                    .find(marker)
                    .unwrap_or_else(|| panic!("{rule}: {function} lost or reordered {marker}"));
                rest = &rest[at + marker.len()..];
            }
        }
    }

    fn hex_sha(key: &str) -> String {
        catalog_core::jobs::hex(&Sha256::digest(key.as_bytes()))
    }

    fn policies(revoked: bool) -> Policies {
        let raw = format!(
            r#"{{"service-a": {{"key_sha256": "{}", "scopes": ["catalog", "download"], "revoked": {revoked}}}}}"#,
            hex_sha("service-key")
        );
        Policies::parse(Some(&raw)).unwrap()
    }

    #[test]
    fn openapi_accepts_any_active_key() {
        let access = Route::from_path("/v1/openapi.json").access();
        let active = Policies::parse(Some(&format!(
            r#"{{"service-a": {{"key_sha256": "{}", "scopes": []}}}}"#,
            hex_sha("service-key")
        )))
        .unwrap();
        assert_eq!(
            authorize(Some("Bearer service-key"), "owner-key", "", &active, access)
                .map(|caller| caller.label)
                .ok()
                .as_deref(),
            Some("service-a")
        );

        let revoked = policies(true);
        for (header, expected) in [
            (Some("Bearer owner-key"), Ok(())),
            (Some("Bearer read-key"), Ok(())),
            (Some("Bearer service-key"), Err(401)),
            (Some("Bearer unknown-key"), Err(401)),
            (None, Err(401)),
        ] {
            let result = authorize(header, "owner-key", "read-key", &revoked, access)
                .map(|_| ())
                .map_err(|error| error.status());
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn key_self_authenticates_before_usage_reads() {
        let route = Route::from_path("/v1/keys/self");
        assert_eq!(route.name(), "/v1/keys/self");
        assert_eq!(route.methods(), ["GET"]);
        let key = Some("Bearer service-key");
        let revoked = policies(true);
        let Err(error) = authorize(key, "owner-key", "service-key", &revoked, route.access())
        else {
            panic!("revoked credential passed the self-usage auth gate");
        };
        assert_eq!(error.status(), 401);
        assert_eq!(error.code(), "unauthorized");

        let raw = format!(
            r#"{{"service-a": {{"key_sha256": "{}", "scopes": []}}}}"#,
            hex_sha("service-key")
        );
        let active = Policies::parse(Some(&raw)).unwrap();
        for (header, expected) in [
            ("Bearer owner-key", "owner".to_owned()),
            ("Bearer service-key", "service-a".to_owned()),
            (
                "Bearer reader-key",
                catalog_core::jobs::reader_label(&Sha256::digest(b"reader-key")),
            ),
        ] {
            let result = authorize(
                Some(header),
                "owner-key",
                r#"["reader-key"]"#,
                &active,
                route.access(),
            )
            .map(|caller| caller.label)
            .ok();
            assert_eq!(result, Some(expected));
        }
        let summary = Route::from_path("/v1/keys/usage");
        assert_eq!(summary.name(), "/v1/keys/usage");
        assert_eq!(summary.methods(), ["GET"]);
        assert_eq!(
            authorize(key, "owner-key", "", &active, summary.access())
                .err()
                .map(|error| error.status()),
            Some(403)
        );
    }

    #[test]
    fn service_key_is_revocable_without_touching_the_owner_key() {
        let job_routes = ["/v1/jobs", "/v1/jobs/abc", "/v1/jobs/abc/files"];
        let active = policies(false);
        for path in job_routes {
            let access = Route::from_path(path).access();
            let caller = authorize(Some("Bearer service-key"), "owner-key", "", &active, access)
                .unwrap_or_else(|_| panic!("{path} refused the service key"));
            assert_eq!(caller.label, "service-a");
            assert_eq!(caller.key_sha256(), hex_sha("service-key"));
        }
        let revoked = policies(true);
        for path in job_routes.into_iter().chain(["/v1/tracks/123"]) {
            let access = Route::from_path(path).access();
            let Err(error) = authorize(
                Some("Bearer service-key"),
                "owner-key",
                "",
                &revoked,
                access,
            ) else {
                panic!("{path} accepted a revoked key")
            };
            assert!(matches!(error.status(), 401 | 403), "{path}");
            let owner = authorize(Some("Bearer owner-key"), "owner-key", "", &revoked, access);
            assert_eq!(
                owner.map(|caller| caller.label).ok().as_deref(),
                Some("owner")
            );
        }
    }

    #[test]
    fn job_credentials_lapse_when_revoked_or_rotated() {
        let hash: [u8; 32] = Sha256::digest(b"service-key").into();
        let download = |policies: &Policies| {
            grant(&hash, "owner-key", "", policies, Access::Download)
                .map_err(|error| error.status())
        };
        assert_eq!(download(&policies(false)).as_deref(), Ok("service-a"));
        assert_eq!(download(&policies(true)), Err(403));
        assert_eq!(download(&Policies::parse(None).unwrap()), Err(403));
        let owner: [u8; 32] = Sha256::digest(b"owner-key").into();
        assert_eq!(
            grant(&owner, "owner-key", "", &policies(true), Access::Download)
                .ok()
                .as_deref(),
            Some("owner")
        );
    }
}
