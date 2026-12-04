use std::cell::RefCell;
use std::rc::Rc;

use catalog_core::credentials::Credentials;
use catalog_core::session::{Secret, SessionError};
use catalog_core::track_file::{signature, Redacted, FORMATS, INTENT};
use serde_json::{json, Value};
use worker::{Env, Headers, Response, Url};

use crate::{credentials, fetch_upstream, now_ms, routes::Query, session, ApiError, Upstream};

thread_local! {
    static VALIDATED_APP: RefCell<Option<ValidatedApp>> = const { RefCell::new(None) };
}

#[derive(Clone, PartialEq, Eq)]
struct SigningApp {
    id: Redacted,
    secret: Redacted,
}

#[derive(Clone)]
struct ValidatedApp {
    app: SigningApp,
    bundle: Rc<Credentials>,
}

pub(crate) struct TrackFile {
    pub(crate) url: Redacted,
    pub(crate) format_id: u8,
    pub(crate) bit_depth: Option<u64>,
    pub(crate) sampling_rate: Option<f64>,
    restrictions: Vec<String>,
}

enum Reply {
    File(TrackFile),
    FormatRestricted(String),
    Restricted(String),
    RejectedApp,
}

pub(crate) async fn route(
    env: &Env,
    id: &str,
    url: &Url,
    request_id: &str,
) -> Result<Response, ApiError> {
    let track_id = id
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| id.parse::<u64>().ok())
        .flatten()
        .filter(|&id| id > 0)
        .ok_or_else(|| ApiError::bad("invalid_identifier"))?;
    let query = Query::parse(url)?;
    let quality = match query.get("quality") {
        None | Some("27") => 27,
        Some("7") => 7,
        Some("6") => 6,
        Some("5") => 5,
        _ => return Err(ApiError::bad("invalid_quality")),
    };
    let file = resolve(env, track_id, quality, Some(request_id)).await?;
    Response::from_json(&json!({
        "url": file.url.expose(),
        "format_id": file.format_id,
        "bit_depth": file.bit_depth,
        "sampling_rate": file.sampling_rate,
        "restrictions": file.restrictions,
    }))
    .map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn resolve(
    env: &Env,
    track_id: u64,
    quality: u8,
    request_id: Option<&str>,
) -> Result<TrackFile, ApiError> {
    session::with_session(env, request_id, async |active, _| {
        let request = FileRequest {
            env,
            track_id,
            token: &active.token,
        };
        match resolve_quality(quality, async |format| request.signed(format).await).await {
            Err(error) if error.code == SessionError::Expired.code() => Err(SessionError::Expired),
            result => Ok(result),
        }
    })
    .await?
}

async fn resolve_quality(
    quality: u8,
    mut send: impl AsyncFnMut(u8) -> Result<Reply, ApiError>,
) -> Result<TrackFile, ApiError> {
    let start = FORMATS
        .iter()
        .position(|&format| format == quality)
        .ok_or_else(|| ApiError::bad("invalid_quality"))?;
    let mut error = ApiError::UPSTREAM;
    for &format in &FORMATS[start..] {
        match send(format).await? {
            Reply::File(file) => return Ok(file),
            Reply::FormatRestricted(reason) => error = restricted(reason),
            Reply::Restricted(reason) => return Err(restricted(reason)),
            Reply::RejectedApp => return Err(ApiError::CREDENTIALS),
        }
    }
    Err(error)
}

fn restricted(reason: String) -> ApiError {
    ApiError {
        restriction: Some(reason),
        ..ApiError::new(403, "track_restricted")
    }
}

fn secret(env: &Env, name: &str) -> Option<Redacted> {
    let value = env.secret(name).ok()?.to_string();
    (!value.is_empty()).then(|| Redacted::new(value))
}

struct FileRequest<'a> {
    env: &'a Env,
    track_id: u64,
    token: &'a Secret,
}

impl FileRequest<'_> {
    async fn signed(&self, format: u8) -> Result<Reply, ApiError> {
        let cached = VALIDATED_APP.with_borrow(Clone::clone);
        let primary = match &cached {
            Some(cached) => cached.app.clone(),
            None => SigningApp {
                id: secret(self.env, "QOBUZ_APP_ID").ok_or(ApiError::CREDENTIALS)?,
                secret: secret(self.env, "QOBUZ_APP_SECRET").ok_or(ApiError::CREDENTIALS)?,
            },
        };
        match self.send(format, &primary).await? {
            Reply::RejectedApp => {}
            reply => return Ok(reply),
        }

        let bundle = match cached {
            Some(cached) => cached.bundle,
            None => credentials::read(self.env).await?,
        };
        let mut rejected = vec![primary];
        if let Some(reply) = self.try_bundle(format, &bundle, &mut rejected).await? {
            return Ok(reply);
        }
        let fresh = credentials::recover(self.env, &bundle).await?;
        self.try_bundle(format, &fresh, &mut rejected)
            .await?
            .ok_or(ApiError::CREDENTIALS)
    }

    async fn try_bundle(
        &self,
        format: u8,
        bundle: &Rc<Credentials>,
        rejected: &mut Vec<SigningApp>,
    ) -> Result<Option<Reply>, ApiError> {
        let id = Redacted::new(bundle.app_id.clone());
        for secret in &bundle.secrets {
            let app = SigningApp {
                id: id.clone(),
                secret: Redacted::new(secret.clone()),
            };
            if rejected.contains(&app) {
                continue;
            }
            match self.send(format, &app).await? {
                Reply::RejectedApp => rejected.push(app),
                reply => {
                    VALIDATED_APP.with_borrow_mut(|current| {
                        if current
                            .as_ref()
                            .is_none_or(|current| current.bundle.fetched_at <= bundle.fetched_at)
                        {
                            *current = Some(ValidatedApp {
                                app,
                                bundle: bundle.clone(),
                            });
                        }
                    });
                    return Ok(Some(reply));
                }
            }
        }
        Ok(None)
    }

    async fn send(&self, format_id: u8, app: &SigningApp) -> Result<Reply, ApiError> {
        let timestamp = now_ms() / 1000;
        let sig = signature(self.track_id, format_id, timestamp, &app.secret);
        let mut url = Url::parse("https://www.qobuz.com/api.json/0.2/track/getFileUrl")
            .map_err(|_| ApiError::INTERNAL)?;
        url.query_pairs_mut()
            .append_pair("format_id", &format_id.to_string())
            .append_pair("intent", INTENT)
            .append_pair("track_id", &self.track_id.to_string())
            .append_pair("request_ts", &timestamp.to_string())
            .append_pair("request_sig", sig.expose());
        let headers = Headers::new();
        headers
            .set("Accept", "application/json")
            .map_err(|_| ApiError::INTERNAL)?;
        headers
            .set("X-App-Id", app.id.expose())
            .map_err(|_| ApiError::CREDENTIALS)?;
        headers
            .set("X-User-Auth-Token", self.token.expose())
            .map_err(|_| ApiError::UPSTREAM)?;
        let mut response = fetch_upstream(&url, headers, Upstream::Signing).await?;
        let status = response.status_code();
        let body = if matches!(status, 200 | 400 | 401 | 403 | 404) {
            response.json::<Value>().await.unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        interpret(
            status,
            &body,
            format_id,
            &[
                app.id.expose(),
                app.secret.expose(),
                self.token.expose(),
                sig.expose(),
            ],
        )
    }
}

fn interpret(
    status: u16,
    body: &Value,
    requested: u8,
    sensitive: &[&str],
) -> Result<Reply, ApiError> {
    let message = body["message"].as_str().unwrap_or_default();
    if matches!(status, 400 | 401 | 403)
        && (rejects_app(message) || body["code"].as_str().is_some_and(rejects_app))
    {
        return Ok(Reply::RejectedApp);
    }
    if status == 401 {
        return Err(SessionError::Expired.into());
    }
    if status == 429 {
        return Err(ApiError::new(503, "upstream_rate_limited"));
    }
    if !matches!(status, 200 | 400 | 403 | 404) {
        return Err(ApiError::UPSTREAM);
    }

    let restrictions = restriction_codes(body, sensitive);
    if let Some(reason) = restrictions
        .iter()
        .find(|code| !is_format_restriction(code))
    {
        return Ok(Reply::Restricted(reason.clone()));
    }
    if status == 200 && body["sample"] == true {
        return Ok(Reply::Restricted("TrackNotStreamable".into()));
    }
    if status == 200 {
        let format = body["format_id"]
            .as_u64()
            .and_then(|id| u8::try_from(id).ok());
        let url = body["url"].as_str().filter(|url| is_https_file(url));
        if let (Some(format_id), Some(url)) = (format, url) {
            if !FORMATS.contains(&format_id) || format_id > requested {
                return Err(ApiError::UPSTREAM);
            }
            return Ok(Reply::File(TrackFile {
                url: Redacted::new(url.to_owned()),
                format_id,
                bit_depth: body["bit_depth"].as_u64(),
                sampling_rate: body["sampling_rate"].as_f64(),
                restrictions,
            }));
        }
    }
    if let Some(reason) = restrictions.into_iter().next() {
        return Ok(Reply::FormatRestricted(reason));
    }
    if status == 404 {
        return Err(ApiError::NOT_FOUND);
    }
    Err(ApiError::UPSTREAM)
}

fn rejects_app(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("invalid app id")
        || message.contains("invalid app_id")
        || message.contains("invalid or missing app_id")
        || message.contains("invalid application id")
        || message.contains("invalid request signature")
        || message.contains("invalid signature")
        || message.contains("request signature is invalid")
        || message == "invalidrequestsignature"
}

fn restriction_codes(body: &Value, sensitive: &[&str]) -> Vec<String> {
    let mut codes = Vec::new();
    let restrictions = body["restrictions"].as_array().into_iter().flatten();
    for candidate in restrictions.chain([&body["code"], &body["message"]]) {
        let Some(raw) = candidate.as_str().or_else(|| candidate["code"].as_str()) else {
            continue;
        };
        let code = match raw {
            "Track is not streamable" | "Track is not available for streaming" => {
                "TrackNotStreamable"
            }
            _ => raw,
        };
        // Only a symbolic store reason can cross the response boundary. Upstream
        // descriptions and arbitrary strings may echo sensitive request data.
        let is_store_code = code
            .strip_prefix("TrackRestrictedBy")
            .is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix.len() <= 48
                    && suffix.bytes().all(|byte| byte.is_ascii_alphabetic())
            })
            || code == "TrackNotStreamable";
        if is_store_code
            && !sensitive.iter().any(|value| code.contains(value))
            && !codes.iter().any(|known| known == code)
        {
            codes.push(code.to_owned());
        }
    }
    codes
}

fn is_format_restriction(code: &str) -> bool {
    matches!(
        code,
        "TrackRestrictedByFormat" | "TrackRestrictedByUnavailableFormat"
    )
}

fn is_https_file(raw: &str) -> bool {
    Url::parse(raw).is_ok_and(|url| {
        url.scheme() == "https"
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::routes::Access;
    use crate::{RequestLog, Route};

    const FILE_URL: &str = "https://cdn.example.test/audio?lease=fake-signed-url";

    fn ready<T>(future: impl Future<Output = T>) -> T {
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("expected a synchronous fake response"),
        }
    }

    #[test]
    fn retries_format_restrictions_and_accepts_upstreams_lower_format() {
        let mut requested = Vec::new();
        let result = ready(resolve_quality(27, async |format| {
            requested.push(format);
            let body = if format == 27 {
                json!({"restrictions": [{"code": "TrackRestrictedByFormat"}]})
            } else {
                json!({
                    "url": FILE_URL, "format_id": 6, "bit_depth": 16, "sampling_rate": 44.1,
                    "restrictions": [{"code": "TrackRestrictedByFormat"}],
                })
            };
            interpret(200, &body, format, &[])
        }));
        assert_eq!(requested, [27, 7]);
        let Ok(file) = result else {
            panic!("expected a resolved file")
        };
        assert_eq!(file.format_id, 6);
        assert_eq!(file.restrictions, ["TrackRestrictedByFormat"]);
    }

    #[test]
    fn exhausts_each_tier_only_for_format_restrictions() {
        let mut requested = Vec::new();
        let result = ready(resolve_quality(27, async |format| {
            requested.push(format);
            interpret(
                400,
                &json!({"message": "TrackRestrictedByFormat"}),
                format,
                &[],
            )
        }));
        assert_eq!(requested, [27, 7, 6, 5]);
        let Err(error) = result else {
            panic!("expected a format restriction")
        };
        assert_eq!(
            error.restriction.as_deref(),
            Some("TrackRestrictedByFormat")
        );
    }

    #[test]
    fn refuses_territory_restrictions_even_when_upstream_returns_a_url() {
        let mut requested = Vec::new();
        let result = ready(resolve_quality(27, async |format| {
            requested.push(format);
            interpret(
                200,
                &json!({"url": FILE_URL, "format_id": 5, "restrictions": [
                    {"code": "TrackRestrictedByTerritory"}, {"code": "TrackRestrictedByFormat"}
                ]}),
                format,
                &[],
            )
        }));
        assert_eq!(requested, [27]);
        let Err(error) = result else {
            panic!("expected a territory restriction")
        };
        assert_eq!(error.status, 403);
        assert_eq!(
            error.restriction.as_deref(),
            Some("TrackRestrictedByTerritory")
        );
    }

    #[test]
    fn file_route_requires_owner_authentication() {
        let route = Route::from_path("/v1/tracks/123/file");
        assert!(matches!(route, Route::TrackFile("123")));
        assert_eq!(route.access(), Access::Download);
        assert_eq!(Route::from_path("/v1/tracks/123").access(), Access::Catalog);
    }

    #[test]
    fn signed_file_errors_and_logs_exclude_upstream_secrets_and_urls() {
        let values = [
            "123456789",
            "FakeSigningSecret",
            "FakeUserToken",
            "FakeRequestSignature",
            FILE_URL,
        ];
        let wrapped = values.map(|value| Redacted::new(value.into()));
        let sensitive = &values[..4];
        let diagnostic = values.join(" ");
        let route = Route::from_path("/v1/tracks/123/file");
        for (status, message, expected) in [
            (401, "Expired login", "session_expired"),
            (
                400,
                "Invalid request signature",
                "upstream_credentials_unavailable",
            ),
            (
                400,
                "Invalid or missing app_id",
                "upstream_credentials_unavailable",
            ),
            (403, "TrackRestrictedByTerritory", "track_restricted"),
            (429, "Retry later", "upstream_rate_limited"),
            (500, "Internal service error", "upstream_error"),
        ] {
            let mut body = json!({
                "message": format!("{message} {diagnostic}"),
                "url": FILE_URL,
                "restrictions": [
                    {"code": "TrackRestrictedByFakeSigningSecret", "description": diagnostic},
                    {"code": "TrackRestrictedByTerritory", "description": diagnostic},
                    {"code": format!("TrackRestrictedByTerritory {diagnostic}")},
                ],
            });
            if status != 403 {
                body["restrictions"] = json!([]);
            }
            let result = ready(resolve_quality(27, async |format| {
                interpret(status, &body, format, sensitive)
            }));
            let Err(error) = result else {
                panic!("expected a redacted error")
            };
            assert_eq!(error.code, expected);
            let response = error.body("test-request-id");
            let log = RequestLog::default().entry(route, error.status, Some(error.code));
            let output = format!("{response} {log} {wrapped:?} {}", wrapped[1]);
            assert!(
                values.iter().all(|secret| !output.contains(secret)),
                "sensitive data leaked"
            );
        }
        let log = RequestLog::default().entry(route, 200, None);
        assert!(
            values
                .iter()
                .all(|secret| !log.to_string().contains(secret)),
            "sensitive data leaked"
        );
    }
}
