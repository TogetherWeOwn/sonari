use std::cell::RefCell;
use std::rc::Rc;

use catalog_core::credentials::Credentials;
use catalog_core::session::{Secret, SessionError};
use catalog_core::track_file::{signature, Redacted, FORMATS, INTENT};
use serde_json::{json, Value};
use worker::{Env, Headers, Response, Url};

use crate::session_rejection::SessionRejection;
use crate::{credentials, now_ms, routes::Query, session, upstream, ApiError};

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
    restrictions: Vec<StoreCode>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(transparent)]
pub(crate) struct StoreCode(String);

impl StoreCode {
    pub(crate) fn parse(raw: &str, sensitive: &[&str]) -> Option<Self> {
        let code = match raw {
            "Track is not streamable" | "Track is not available for streaming" => {
                "TrackNotStreamable"
            }
            _ => raw,
        };
        // Upstream descriptions and arbitrary strings may echo sensitive request data.
        let is_store_code = code
            .strip_prefix("TrackRestrictedBy")
            .is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix.len() <= 48
                    && suffix.bytes().all(|byte| byte.is_ascii_alphabetic())
            })
            || code == "TrackNotStreamable";
        (is_store_code && !sensitive.iter().any(|value| code.contains(value)))
            .then(|| Self(code.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl PartialEq<&str> for StoreCode {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

enum Reply {
    File(TrackFile),
    FormatRestricted(StoreCode),
    Restricted(Option<StoreCode>),
    RejectedApp,
}

pub(crate) async fn route(
    env: &Env,
    id: &str,
    url: &Url,
    request_id: &str,
    _slot: &crate::jobs::TransferSlot,
) -> Result<Response, ApiError> {
    let track_id = id
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| id.parse::<u64>().ok())
        .flatten()
        .filter(|&id| id > 0)
        .ok_or(ApiError::INVALID_IDENTIFIER)?;
    let query = Query::parse(url)?;
    let quality = match query.get("quality") {
        None | Some("27") => 27,
        Some("7") => 7,
        Some("6") => 6,
        Some("5") => 5,
        _ => return Err(ApiError::INVALID_QUALITY),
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
            Err(error) if error.code() == SessionError::Expired.code() => {
                Err(SessionError::Expired)
            }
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
        .ok_or(ApiError::INVALID_QUALITY)?;
    let mut restriction = None;
    for &format in &FORMATS[start..] {
        match send(format).await? {
            Reply::File(file) => return Ok(file),
            Reply::FormatRestricted(code) => restriction = Some(code),
            Reply::Restricted(code) => return Err(ApiError::track_restricted(code.as_ref())),
            Reply::RejectedApp => return Err(ApiError::CREDENTIALS),
        }
    }
    Err(ApiError::track_restricted(restriction.as_ref()))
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
        retry_signed(
            primary,
            cached.map(|cached| cached.bundle),
            async |app| self.send(format, app).await,
            async || credentials::read(self.env).await,
            async |rejected| credentials::recover(self.env, rejected).await,
        )
        .await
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
        let mut response = upstream::get(self.env, &url, headers).await?;
        let status = response.status_code();
        let body = if matches!(status, 200 | 400 | 401 | 403 | 404 | 409) {
            response.json::<Value>().await.unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let result = interpret(
            status,
            &body,
            self.track_id,
            format_id,
            &[
                app.id.expose(),
                app.secret.expose(),
                self.token.expose(),
                sig.expose(),
            ],
        );
        match result {
            Err(error) if error.code() == ApiError::SESSION_CONFLICT.code() => {
                Err(SessionRejection::retry_later(response.headers()))
            }
            result => result,
        }
    }
}

async fn retry_signed(
    primary: SigningApp,
    cached: Option<Rc<Credentials>>,
    mut send: impl AsyncFnMut(&SigningApp) -> Result<Reply, ApiError>,
    read: impl AsyncFnOnce() -> Result<Rc<Credentials>, ApiError>,
    recover: impl AsyncFnOnce(&Credentials) -> Result<Rc<Credentials>, ApiError>,
) -> Result<Reply, ApiError> {
    match send(&primary).await? {
        Reply::RejectedApp => {}
        reply => return Ok(reply),
    }

    let bundle = match cached {
        Some(bundle) => bundle,
        None => read().await?,
    };
    let mut rejected = vec![primary];
    if let Some(reply) = try_bundle(&bundle, &mut rejected, &mut send).await? {
        return Ok(reply);
    }
    let fresh = recover(&bundle).await?;
    try_bundle(&fresh, &mut rejected, &mut send)
        .await?
        .ok_or(ApiError::CREDENTIALS)
}

async fn try_bundle(
    bundle: &Rc<Credentials>,
    rejected: &mut Vec<SigningApp>,
    send: &mut impl AsyncFnMut(&SigningApp) -> Result<Reply, ApiError>,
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
        match send(&app).await? {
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

fn interpret(
    status: u16,
    body: &Value,
    track_id: u64,
    requested: u8,
    sensitive: &[&str],
) -> Result<Reply, ApiError> {
    if matches!(status, 200 | 400 | 401 | 403 | 409) {
        match SessionRejection::from_json(body) {
            Some(SessionRejection::Conflict) => return Err(ApiError::SESSION_CONFLICT),
            Some(SessionRejection::Revoked) => return Err(ApiError::SESSION_EXPIRED),
            None => {}
        }
    }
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
        return Err(ApiError::UPSTREAM_RATE_LIMITED);
    }
    if !matches!(status, 200 | 400 | 403 | 404) {
        return Err(ApiError::UPSTREAM);
    }

    let restrictions = restriction_codes(body, sensitive);
    let refusal = restrictions
        .iter()
        .find(|code| !is_format_restriction(code.as_str()));
    if refusal.is_some() || (status == 200 && body["sample"] == true) {
        return Ok(Reply::Restricted(refusal.cloned()));
    }
    if status == 200 {
        let format = body["format_id"]
            .as_u64()
            .and_then(|id| u8::try_from(id).ok());
        let url = body["url"].as_str().filter(|url| is_https_file(url));
        if let (Some(format_id), Some(url)) = (format, url) {
            let served = &body["track_id"];
            let other_track = !served.is_null()
                && served.as_u64().or_else(|| served.as_str()?.parse().ok()) != Some(track_id);
            if !FORMATS.contains(&format_id) || format_id > requested || other_track {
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
    if let Some(code) = restrictions.into_iter().next() {
        return Ok(Reply::FormatRestricted(code));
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

fn restriction_codes(body: &Value, sensitive: &[&str]) -> Vec<StoreCode> {
    let mut codes = Vec::new();
    let restrictions = body["restrictions"].as_array().into_iter().flatten();
    for candidate in restrictions.chain([&body["code"], &body["message"]]) {
        let code = candidate.as_str().or_else(|| candidate["code"].as_str());
        let Some(code) = code.and_then(|raw| StoreCode::parse(raw, sensitive)) else {
            continue;
        };
        if !codes.contains(&code) {
            codes.push(code);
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

    const TRACK: u64 = 71022;
    const FILE_URL: &str = "https://cdn.example.test/audio?lease=fake-signed-url";

    fn ready<T>(future: impl Future<Output = T>) -> T {
        match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("expected a synchronous fake response"),
        }
    }

    #[test]
    fn recovers_rejected_signing_credentials_and_reuses_the_validated_candidate() {
        const OLD_APP_ID: &str = "111222333";
        const NEW_APP_ID: &str = "444555666";
        for (replacement_id, rejection, initially_validated) in [
            (OLD_APP_ID, "Invalid request signature", true),
            (NEW_APP_ID, "Invalid or missing app_id", false),
        ] {
            VALIDATED_APP.with_borrow_mut(|current| *current = None);
            let primary = SigningApp {
                id: Redacted::new(OLD_APP_ID.into()),
                secret: Redacted::new("stale".into()),
            };
            let cached = Rc::new(Credentials {
                app_id: OLD_APP_ID.into(),
                secrets: vec!["stale".into()],
                bundle_version: "old".into(),
                fetched_at: 1,
            });
            let fixture = format!(
                r#"production:{{api:{{appId:"{replacement_id}"}}}}
                   a.initialSeed("ZG",window.utimezone.decoy)
                   a.initialSeed("cm",window.utimezone.current)
                   name:"Region/Decoy",info:"Vjb3",extras:"k={padding}"
                   name:"Region/Current",info:"90YX",extras:"RlZA=={padding}""#,
                padding = "x".repeat(44),
            );
            let fresh = Rc::new(
                catalog_core::credentials::parse_bundle(&fixture, "rotated".into(), 2).unwrap(),
            );
            let steps = RefCell::new(Vec::new());
            let result = ready(retry_signed(
                primary,
                initially_validated.then(|| cached.clone()),
                async |app: &SigningApp| {
                    let (step, status, body) = match (app.id.expose(), app.secret.expose()) {
                        (OLD_APP_ID, "stale") => ("primary", 400, json!({"message": rejection})),
                        (id, "decoy") if id == replacement_id => {
                            ("decoy", 401, json!({"code": "InvalidRequestSignature"}))
                        }
                        (id, "rotated") if id == replacement_id => {
                            ("replacement", 200, json!({"url": FILE_URL, "format_id": 6}))
                        }
                        _ => panic!("unexpected signing candidate"),
                    };
                    steps.borrow_mut().push(step);
                    interpret(status, &body, TRACK, 6, &[])
                },
                async || {
                    steps.borrow_mut().push("read");
                    Ok(cached.clone())
                },
                async |rejected| {
                    assert_eq!(rejected.fetched_at, cached.fetched_at);
                    steps.borrow_mut().push("recover");
                    Ok(fresh.clone())
                },
            ));
            assert!(matches!(result, Ok(Reply::File(_))));
            let expected: &[_] = if initially_validated {
                &["primary", "recover", "decoy", "replacement"]
            } else {
                &["primary", "read", "recover", "decoy", "replacement"]
            };
            assert_eq!(steps.into_inner(), expected);

            let cached = VALIDATED_APP.with_borrow(Clone::clone).unwrap();
            assert!(Rc::ptr_eq(&cached.bundle, &fresh));
            let result = ready(retry_signed(
                cached.app,
                Some(cached.bundle),
                async |app: &SigningApp| {
                    assert!(app.id.expose() == replacement_id && app.secret.expose() == "rotated");
                    interpret(
                        200,
                        &json!({"url": FILE_URL, "format_id": 6}),
                        TRACK,
                        6,
                        &[],
                    )
                },
                async || panic!("validated candidate must avoid another read"),
                async |_| panic!("validated candidate must avoid another refresh"),
            ));
            assert!(matches!(result, Ok(Reply::File(_))));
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
            interpret(200, &body, TRACK, format, &[])
        }));
        assert_eq!(requested, [27, 7]);
        let Ok(file) = result else {
            panic!("expected a resolved file")
        };
        assert_eq!(file.format_id, 6);
        assert_eq!(file.restrictions, ["TrackRestrictedByFormat"]);
    }

    #[test]
    fn refuses_a_file_the_store_serves_for_another_track() {
        let file = |served: Value| {
            let body = json!({"url": FILE_URL, "format_id": 6, "track_id": served});
            interpret(200, &body, TRACK, 6, &[])
        };
        assert!(matches!(file(json!(TRACK)), Ok(Reply::File(_))));
        assert!(matches!(file(json!(TRACK.to_string())), Ok(Reply::File(_))));
        for other in [json!(71025), json!("71012"), json!("")] {
            let Err(error) = file(other.clone()) else {
                panic!("accepted a file for track {other}")
            };
            assert_eq!(error.code(), "upstream_error", "{other}");
        }
    }

    #[test]
    fn exhausts_each_tier_only_for_format_restrictions() {
        let mut requested = Vec::new();
        let result = ready(resolve_quality(27, async |format| {
            requested.push(format);
            interpret(
                400,
                &json!({"message": "TrackRestrictedByFormat"}),
                TRACK,
                format,
                &[],
            )
        }));
        assert_eq!(requested, [27, 7, 6, 5]);
        let Err(error) = result else {
            panic!("expected a format restriction")
        };
        assert_eq!(error.code(), "track_restricted");
        assert_eq!(error.restriction(), Some("TrackRestrictedByFormat"));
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
                TRACK,
                format,
                &[],
            )
        }));
        assert_eq!(requested, [27]);
        let Err(error) = result else {
            panic!("expected a territory restriction")
        };
        assert_eq!(error.status(), 403);
        assert_eq!(error.code(), "track_restricted");
        assert_eq!(
            error.body("contract-request"),
            json!({"error": {
                "code": "track_restricted",
                "message": ApiError::TRACK_RESTRICTED.body("")["error"]["message"],
                "retryable": false,
                "request_id": "contract-request",
                "restriction": "TrackRestrictedByTerritory",
            }})
        );
    }

    #[test]
    fn keeps_each_recognized_store_reason_on_a_rejected_track() {
        for (status, body, expected) in [
            (
                403,
                json!({"code": "TrackRestrictedByPurchaseCredentials"}),
                Some("TrackRestrictedByPurchaseCredentials"),
            ),
            (
                400,
                json!({"message": "Track is not available for streaming"}),
                Some("TrackNotStreamable"),
            ),
            (
                200,
                json!({"url": FILE_URL, "format_id": 5, "sample": true}),
                None,
            ),
            (
                200,
                json!({"url": FILE_URL, "format_id": 5, "sample": true,
                    "restrictions": [{"code": "TrackRestrictedByFormat"}, {"code": "TrackRestrictedByRightHolders"}]}),
                Some("TrackRestrictedByRightHolders"),
            ),
        ] {
            let result = ready(resolve_quality(27, async |format| {
                interpret(status, &body, TRACK, format, &[])
            }));
            let Err(error) = result else {
                panic!("expected a restriction for {body}")
            };
            assert_eq!(error.code(), "track_restricted", "{body}");
            assert_eq!(error.status(), 403, "{body}");
            assert_eq!(error.restriction(), expected, "{body}");
            let response = error.body("contract-request");
            match expected {
                Some(code) => assert_eq!(response["error"]["restriction"], code),
                None => assert!(response["error"].get("restriction").is_none()),
            }
        }
    }

    #[test]
    fn file_route_requires_owner_authentication() {
        let route = Route::from_path("/v1/tracks/123/file");
        assert!(matches!(route, Route::TrackFile("123")));
        assert_eq!(route.access(), Access::Download);
        assert_eq!(Route::from_path("/v1/tracks/123").access(), Access::Catalog);
    }

    #[test]
    fn signing_conflicts_stop_format_and_credential_fallbacks() {
        let mut requested = Vec::new();
        let result = ready(resolve_quality(27, async |format| {
            requested.push(format);
            interpret(
                401,
                &json!({"code": "SessionConflict", "message": "Invalid request signature"}),
                TRACK,
                format,
                &[],
            )
        }));
        assert_eq!(requested, [27]);
        assert_eq!(result.err().unwrap().code(), "session_conflict");
    }

    #[test]
    fn signing_token_revocation_uses_the_existing_session_recovery_path() {
        let result = interpret(403, &json!({"code": "SessionRevoked"}), TRACK, 6, &[]);
        assert_eq!(result.err().unwrap().code(), "session_expired");
        let result = interpret(
            403,
            &json!({"code": "TrackRestrictedByTerritory"}),
            TRACK,
            6,
            &[],
        );
        assert!(matches!(
            result,
            Ok(Reply::Restricted(Some(code))) if code == "TrackRestrictedByTerritory"
        ));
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
            (409, "Concurrent playback", "session_conflict"),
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
            if status == 409 {
                body["error"] = json!({"code": "SessionConflict", "detail": diagnostic});
            }
            let result = ready(resolve_quality(27, async |format| {
                interpret(status, &body, TRACK, format, sensitive)
            }));
            let Err(error) = result else {
                panic!("expected a redacted error")
            };
            assert_eq!(error.code(), expected);
            if status == 403 {
                assert_eq!(error.restriction(), Some("TrackRestrictedByTerritory"));
            }
            let response = error.body("test-request-id");
            let log = RequestLog::default().entry(route, error.status(), Some(error.code()));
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
