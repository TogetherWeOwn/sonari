use std::future::Future;

use catalog_core::jobs::{
    link_signature, valid_job_id, CreateRequest, Job, JobKind, Plan, PlannedTrack, R2Usage,
    StoredFile, TaskState, LINK_TTL_SECONDS,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use worker::{console_error, console_log, Env, Method, Request, RequestInit, Response, Url};

use crate::jobs::{
    self,
    ledger::{Command, ReadAs},
};
use crate::routes::{Access, Route};
use crate::{authenticate, health, normalize_catalog, now_ms, random_id, ApiError, Caller};

pub(super) const CRON: &str = "7,22,37,52 * * * *";
pub(super) const JOB_ID: &str = "smoke-canary";
const FILE: &str = "probe.txt";
const OBJECT: &str = "canary/probe.txt";
const CONTENT: &str = "canary\n";
const KEY: &str = "smoke_canary_key";
const LABEL: &str = "smoke_canary";
const SEARCH_PATH: &str = "/v1/search?q=canary-fixture&type=track&limit=1";
const SEARCH_FIXTURE: &str =
    r#"{"tracks":{"items":[{"id":123,"title":"Canary fixture"}],"total":1}}"#;

#[derive(Serialize)]
struct Check {
    name: &'static str,
    duration_ms: u64,
    ok: bool,
    error: Option<&'static str>,
}

async fn check(name: &'static str, probe: impl Future<Output = Result<(), ApiError>>) -> Check {
    let started = now_ms();
    let error = probe.await.err().map(|error| error.code());
    Check {
        name,
        duration_ms: now_ms().saturating_sub(started),
        ok: error.is_none(),
        error,
    }
}

pub(super) async fn scheduled(env: &Env, scheduled_at_ms: u64) {
    run(env, Some(scheduled_at_ms), load_key(env)).await;
}

pub(super) async fn prepare(env: &Env) -> Result<Response, ApiError> {
    let key = prepare_key(env).await?;
    let report = run(env, None, async { Ok(key) }).await;
    if report["ok"] != true {
        return Err(ApiError::CANARY_RESPONSE_MISMATCH);
    }
    Response::from_json(&report).map_err(|_| ApiError::INTERNAL)
}

async fn record_usage(env: &Env, usage: R2Usage) {
    crate::cost::r2(usage);
    let _: Result<Value, _> = jobs::ledger::call(
        env,
        &Command::Usage {
            usage,
            key_traffic: None,
        },
    )
    .await;
}

async fn prepare_key(env: &Env) -> Result<String, ApiError> {
    let kv = env
        .kv("CREDENTIALS")
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?;
    if let Some(key) = kv
        .get(KEY)
        .text()
        .await
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?
    {
        return Ok(key);
    }
    let key = format!(
        "{}{}",
        random_id().map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?,
        random_id().map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?,
    );
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| ApiError::CANARY_STORAGE_UNAVAILABLE)?;
    let usage = R2Usage {
        class_a: 1,
        bytes_written: CONTENT.len() as u64,
        ..R2Usage::default()
    };
    record_usage(env, usage).await;
    bucket
        .put(OBJECT, CONTENT.to_owned())
        .http_metadata(worker::HttpMetadata {
            content_type: Some("text/plain".into()),
            ..Default::default()
        })
        .execute()
        .await
        .map_err(|_| ApiError::CANARY_STORAGE_UNAVAILABLE)?;
    jobs::ledger::call::<()>(env, &Command::InstallCanary).await?;
    kv.put(KEY, key.as_str())
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?
        .execute()
        .await
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?;
    Ok(key)
}

async fn run(
    env: &Env,
    scheduled_at_ms: Option<u64>,
    key: impl Future<Output = Result<String, ApiError>>,
) -> Value {
    let started = now_ms();
    let version = env.var("DEPLOY_COMMIT").ok().map(|value| value.to_string());
    let mut checks = vec![
        check("health", probe_health(env, version.as_deref())).await,
        check("bad_key", async {
            let bad_key = random_id().map_err(|_| ApiError::INTERNAL)?;
            expect_denied(env, &bad_key, Route::Search.access(), 401).await
        })
        .await,
    ];
    let key_start = now_ms();
    match key.await.and_then(caller) {
        Ok(caller) => {
            checks.push(Check {
                name: "canary_key",
                duration_ms: now_ms().saturating_sub(key_start),
                ok: true,
                error: None,
            });
            checks.push(check("catalog_search", probe_search(&caller, env)).await);
            checks.push(check("job_status", probe_job(env)).await);
            checks.push(check("signed_object_head", probe_object(env, &caller)).await);
        }
        Err(error) => {
            checks.push(Check {
                name: "canary_key",
                duration_ms: now_ms().saturating_sub(key_start),
                ok: false,
                error: Some(error.code()),
            });
        }
    }
    let ok = checks.iter().all(|check| check.ok);
    let report = json!({
        "event": "smoke_canary",
        "scheduled_at_ms": scheduled_at_ms,
        "version": version,
        "duration_ms": now_ms().saturating_sub(started),
        "ok": ok,
        "checks": checks,
    });
    if ok {
        console_log!("{}", report);
    } else {
        console_error!("{}", report);
    }
    report
}

async fn load_key(env: &Env) -> Result<String, ApiError> {
    env.kv("CREDENTIALS")
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?
        .get(KEY)
        .text()
        .await
        .map_err(|_| ApiError::CANARY_KEY_UNAVAILABLE)?
        .ok_or(ApiError::CANARY_KEY_UNAVAILABLE)
}

fn caller(key: String) -> Result<Caller, ApiError> {
    let valid = key
        .split_at_checked(36)
        .is_some_and(|(first, second)| valid_job_id(first) && valid_job_id(second));
    if !valid {
        return Err(ApiError::CANARY_KEY_UNAVAILABLE);
    }
    Ok(Caller {
        label: LABEL.to_owned(),
        hash: Sha256::digest(key.as_bytes()).into(),
        key,
    })
}

async fn probe_health(env: &Env, version: Option<&str>) -> Result<(), ApiError> {
    let mut response = health(env, version)?;
    let body: Value = response
        .json()
        .await
        .map_err(|_| ApiError::CANARY_RESPONSE_MISMATCH)?;
    let route = Route::from_path("/health");
    let valid_sha = version.is_some_and(|sha| {
        sha.len() == 40
            && sha
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            && body["commit"] == sha
    });
    (response.status_code() == 200
        && body["ok"] == true
        && body["name"].as_str().is_some_and(|name| !name.is_empty())
        && matches!(route, Route::Health)
        && route.methods() == ["GET"]
        && valid_sha)
        .then_some(())
        .ok_or(ApiError::CANARY_RESPONSE_MISMATCH)
}

async fn expect_denied(env: &Env, key: &str, access: Access, status: u16) -> Result<(), ApiError> {
    let init = RequestInit::new();
    init.headers
        .set("Authorization", &format!("Bearer {key}"))
        .map_err(|_| ApiError::INTERNAL)?;
    let request =
        Request::new_with_init("https://canary.invalid/", &init).map_err(|_| ApiError::INTERNAL)?;
    match authenticate(&request, env, access).await {
        Err(error) if error.status() == status => Ok(()),
        _ => Err(ApiError::CANARY_RESPONSE_MISMATCH),
    }
}

async fn probe_search(caller: &Caller, env: &Env) -> Result<(), ApiError> {
    expect_denied(env, caller.key(), Access::Catalog, 401).await?;
    expect_denied(env, caller.key(), Access::Download, 403).await?;
    expect_denied(env, caller.key(), Access::Owner, 403).await?;
    fixture_search()
}

fn fixture_search() -> Result<(), ApiError> {
    let url = Url::parse(&format!("https://canary.invalid{SEARCH_PATH}"))
        .map_err(|_| ApiError::INTERNAL)?;
    let (call, reference) = Route::from_path(url.path()).call(&url)?;
    let result = normalize_catalog(&call, SEARCH_FIXTURE)?;
    (reference.is_none()
        && result["total"] == 1
        && result["items"][0]["id"] == "123"
        && result["items"][0]["title"] == "Canary fixture")
        .then_some(())
        .ok_or(ApiError::CANARY_RESPONSE_MISMATCH)
}

async fn probe_job(env: &Env) -> Result<(), ApiError> {
    let job: Option<Job> = jobs::ledger::call(
        env,
        &Command::Get {
            id: JOB_ID.to_owned(),
            key_sha256: ReadAs::Internal,
        },
    )
    .await?;
    let job = job.ok_or(ApiError::CANARY_STORAGE_UNAVAILABLE)?;
    let mut response = jobs::status_response(&job)?;
    let body: Value = response
        .json()
        .await
        .map_err(|_| ApiError::CANARY_RESPONSE_MISMATCH)?;
    (response.status_code() == 200
        && body["id"] == JOB_ID
        && body["status"] == "done"
        && body["progress"]["tracks_done"] == 1
        && body["progress"]["files"] == 1)
        .then_some(())
        .ok_or(ApiError::CANARY_RESPONSE_MISMATCH)
}

async fn probe_object(env: &Env, caller: &Caller) -> Result<(), ApiError> {
    let expires = now_ms() / 1_000 + LINK_TTL_SECONDS;
    let signature = link_signature(caller.key(), JOB_ID, FILE, expires);
    let mut url = Url::parse(&format!(
        "https://canary.invalid/v1/jobs/{JOB_ID}/files/{FILE}"
    ))
    .map_err(|_| ApiError::INTERNAL)?;
    url.query_pairs_mut()
        .append_pair("expires", &expires.to_string())
        .append_pair("signature", &signature);
    let request = Request::new(url.as_str(), Method::Head).map_err(|_| ApiError::INTERNAL)?;
    if request.method() != Method::Head
        || !matches!(
            Route::from_path(&request.path()),
            Route::JobFile(JOB_ID, FILE)
        )
    {
        return Err(ApiError::CANARY_RESPONSE_MISMATCH);
    }
    jobs::verify_file_query(
        &request
            .url()
            .map_err(|_| ApiError::CANARY_RESPONSE_MISMATCH)?,
        JOB_ID,
        FILE,
        caller,
    )?;
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| ApiError::CANARY_STORAGE_UNAVAILABLE)?;
    let usage = R2Usage {
        class_b: 1,
        ..R2Usage::default()
    };
    record_usage(env, usage).await;
    let object = bucket
        .head(OBJECT)
        .await
        .map_err(|_| ApiError::CANARY_STORAGE_UNAVAILABLE)?
        .ok_or(ApiError::CANARY_STORAGE_UNAVAILABLE)?;
    (object.size() == CONTENT.len() as u64
        && object.http_metadata().content_type.as_deref() == Some("text/plain")
        && !object.etag().is_empty())
    .then_some(())
    .ok_or(ApiError::CANARY_RESPONSE_MISMATCH)
}

pub(super) fn fixture_job(now: u64) -> Job {
    let request = CreateRequest {
        priority: catalog_core::jobs::Priority::Normal,
        kind: JobKind::Track,
        id: "123".into(),
        quality: 5,
        callback_url: None,
        max_retries: None,
        track_ids: None,
    };
    let plan = Plan {
        title: Some("Canary fixture".into()),
        printed: None,
        upc: None,
        tracks: vec![PlannedTrack {
            track_id: request.id.clone(),
            disc: 1,
            number: 1,
            title: Some("Canary fixture".into()),
            printed: None,
            isrc: None,
        }],
        assets: vec![],
        album_incomplete: false,
    };
    let mut job = Job::new(JOB_ID.to_owned(), LABEL.to_owned(), &request, plan, now);
    job.finished_at = Some(now);
    job.tracks[0].state = TaskState::Done;
    job.tracks[0].file = Some(StoredFile {
        name: FILE.to_owned(),
        bytes: CONTENT.len() as u64,
        content_type: "text/plain".to_owned(),
        format_id: None,
    });
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_routes_and_normalizes_the_fixed_response() {
        assert!(fixture_search().is_ok());
    }

    #[test]
    fn fixture_job_has_no_public_id_or_pending_work() {
        let job = fixture_job(42);
        assert!(!valid_job_id(&job.id));
        assert!(job.is_terminal());
        assert!(job.callback_url.is_none());
        assert_eq!(job.detail()["status"], "done");
        let file = job.files().next().unwrap();
        assert_eq!(file.name, FILE);
        assert_eq!(file.bytes, CONTENT.len() as u64);
    }

    #[test]
    fn provision_requires_owner_and_post() {
        let route = Route::from_path("/v1/ops/smoke-canary");
        assert_eq!(route.access(), Access::Owner);
        assert_eq!(route.methods(), ["POST"]);
    }
}
