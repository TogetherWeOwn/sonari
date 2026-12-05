//! Owner download jobs: `POST /v1/jobs`, `GET /v1/jobs/:id`, `GET /v1/jobs/:id/files` and the
//! signed file links they hand out. Every route needs a key with the `download` scope.

mod audio;
mod consumer;
mod cover;
mod file_range;
pub(crate) mod ledger;
mod playlist;
mod source;
mod storage;

use catalog_core::jobs::{
    link_signature, object_key, plan, valid_file_name, valid_job_id, verify_link, CreateRequest,
    Job, JobKind, Policies, R2Inventory, R2Usage, LINK_TTL_SECONDS, OWNER,
};
use catalog_core::resolve::Kind;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use worker::{
    console_log, BatchMessageBuilder, Conditional, Context, Delay, Env, MessageBatch, Range,
    Request, Response, Url,
};

pub(crate) use consumer::Task;
pub(crate) use cover::CoverCache;

use crate::routes::{Query, Route};
use crate::{now_ms, ApiError, Caller};
use file_range::FileRange;
use ledger::{Command, Created, Notify};

const MAX_BODY_BYTES: usize = 4 * 1024;

fn can_access_kind(caller: &Caller, kind: JobKind) -> bool {
    kind != JobKind::Playlist || caller.label == OWNER
}

pub(crate) async fn queue(batch: MessageBatch<Task>, env: &Env) {
    consumer::consume(batch, env).await;
}

pub(crate) async fn sweep(env: &Env) {
    if let Err(error) = ledger::call::<serde_json::Value>(env, &Command::Sweep).await {
        console_log!(
            "{}",
            json!({"event": "job_sweep_failed", "error": error.code()})
        );
    }
}

pub(crate) fn policies(env: &Env) -> Result<Policies, ApiError> {
    let raw = env
        .secret("KEY_POLICIES")
        .ok()
        .map(|value| value.to_string());
    Policies::parse(raw.as_deref()).map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn create(
    req: &Request,
    env: &Env,
    caller: &Caller,
    log: &mut crate::RequestLog,
) -> Result<Response, ApiError> {
    // Refuse oversized or unsized bodies before buffering anything.
    let length = req
        .headers()
        .get("Content-Length")
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .ok_or(ApiError::LENGTH_REQUIRED)?;
    if length > MAX_BODY_BYTES {
        return Err(ApiError::BODY_TOO_LARGE);
    }
    let body = req
        .clone()
        .map_err(|_| ApiError::INTERNAL)?
        .bytes()
        .await
        .map_err(|_| ApiError::INVALID_JSON)?;
    if body.len() > MAX_BODY_BYTES {
        return Err(ApiError::BODY_TOO_LARGE);
    }
    let request = CreateRequest::parse(&body)?;
    if !can_access_kind(caller, request.kind) {
        return Err(ApiError::FORBIDDEN);
    }
    let policy = policies(env)?.policy(&caller.label);
    if let Some(url) = &request.callback_url {
        if policy.callback_key(url).is_none() {
            return Err(ApiError::CALLBACK_URL_NOT_ALLOWED);
        }
    }
    let kind = match request.kind {
        JobKind::Album => Kind::Album,
        JobKind::Track => Kind::Track,
        JobKind::Playlist => Kind::Playlist,
    };
    let lookup = Url::parse("https://jobs.internal/").map_err(|_| ApiError::INTERNAL)?;
    let (call, _) = Route::Entity(kind, &request.id).call(&lookup)?;
    let plan = if request.kind == JobKind::Playlist {
        let started = now_ms();
        let result = playlist::load(env, call, &log.request_id).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        result?
    } else {
        let metadata = crate::catalog(env, &call).await?;
        plan(request.kind, &metadata).map_err(ApiError::from)?
    };
    let id = crate::random_id().map_err(|_| ApiError::INTERNAL)?;
    log.job = Some(id.clone());
    let mut job = Job::new(id.clone(), caller.label.clone(), &request, plan, now_ms());
    job.key_sha256 = caller.key_sha256();
    let tracks = job.tracks.len();
    let has_assets = !job.assets.is_empty();
    let created: Created = ledger::call(
        env,
        &Command::Create {
            job: Box::new(job),
            max_jobs_in_flight: policy.max_jobs_in_flight,
        },
    )
    .await?;
    if !created.admitted {
        return Err(ApiError::JOBS_IN_FLIGHT_LIMIT);
    }
    let mut tasks: Vec<Task> = (0..tracks)
        .map(|track| Task::Track {
            job: id.clone(),
            track,
        })
        .collect();
    if has_assets {
        tasks.push(Task::Assets { job: id.clone() });
    }
    if send(env, &tasks).await.is_err() {
        let _: Result<Notify, _> = ledger::call(
            env,
            &Command::Abandon {
                id,
                error: "queue_unavailable".into(),
            },
        )
        .await;
        return Err(ApiError::QUEUE_UNAVAILABLE);
    }
    let job = read(env, &id, caller).await?;
    console_log!(
        "{}",
        json!({"event": "job_created", "request_id": log.request_id, "key": caller.label, "job": id, "type": request.kind, "tracks": tracks})
    );
    Response::from_json(&job.detail())
        .map(|response| response.with_status(202))
        .map_err(|_| ApiError::INTERNAL)
}

/// Send queue messages in batches of at most 100.
pub(crate) async fn send(env: &Env, tasks: &[Task]) -> worker::Result<()> {
    let queue = env.queue("JOBS")?;
    for chunk in tasks.chunks(100) {
        let mut batch = BatchMessageBuilder::new();
        for task in chunk {
            batch = batch.message(task.clone());
        }
        queue.send_batch(batch.build()).await?;
    }
    Ok(())
}

async fn read(env: &Env, id: &str, caller: &Caller) -> Result<Job, ApiError> {
    if !valid_job_id(id) {
        return Err(ApiError::NOT_FOUND);
    }
    let job: Option<Job> = ledger::call(
        env,
        &Command::Get {
            id: id.to_owned(),
            key_sha256: Some(caller.key_sha256()),
        },
    )
    .await?;
    job.filter(|job| can_access_kind(caller, job.kind()))
        .ok_or(ApiError::NOT_FOUND)
}

pub(crate) async fn status(env: &Env, id: &str, caller: &Caller) -> Result<Response, ApiError> {
    let job = read(env, id, caller).await?;
    status_response(&job)
}

pub(super) fn status_response(job: &Job) -> Result<Response, ApiError> {
    Response::from_json(&job.detail()).map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn redeliver(env: &Env, id: &str, caller: &Caller) -> Result<Response, ApiError> {
    let job = read(env, id, caller).await?;
    let url = job
        .callback_url
        .as_deref()
        .ok_or(ApiError::CALLBACK_NOT_REDELIVERABLE)?;
    if policies(env)?
        .policy(&caller.label)
        .callback_key(url)
        .is_none()
    {
        return Err(ApiError::CALLBACK_REDELIVERY_FORBIDDEN);
    }
    let accepted: Option<bool> = ledger::call(
        env,
        &Command::RedeliverCallback {
            id: id.to_owned(),
            key_sha256: caller.key_sha256(),
        },
    )
    .await?;
    if !accepted.ok_or(ApiError::NOT_FOUND)? {
        return Err(ApiError::CALLBACK_NOT_REDELIVERABLE);
    }
    // The ledger has already armed reconciliation if the immediate queue send fails.
    consumer::enqueue_callback(env, id).await;
    Response::empty()
        .map(|response| response.with_status(202))
        .map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn files(
    req: &Request,
    env: &Env,
    ctx: &Context,
    id: &str,
    caller: &Caller,
) -> Result<Response, ApiError> {
    let job = read(env, id, caller).await?;
    let mut keys: HashSet<_> = job.files().map(|file| object_key(id, &file.name)).collect();
    if !keys.is_empty() {
        let bucket = env
            .bucket("DOWNLOADS")
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        let prefix = format!("jobs/{id}/");
        let mut usage = R2Usage::default();
        let result = check_job_files(&mut keys, async |cursor| {
            let mut list = bucket.list().prefix(&prefix).limit(1_000);
            if let Some(cursor) = cursor {
                list = list.cursor(cursor);
            }
            usage.class_a += 1;
            let page = list
                .execute()
                .await
                .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
            Ok((
                page.objects()
                    .into_iter()
                    .map(|object| object.key())
                    .collect(),
                next_cursor(page.truncated(), page.cursor(), cursor)?,
            ))
        })
        .await;
        crate::cost::r2(usage);
        record_usage(env, ctx, usage);
        result?;
    }
    let url = req.url().map_err(|_| ApiError::INTERNAL)?;
    let expires = now_ms() / 1_000 + LINK_TTL_SECONDS;
    let files: Vec<Value> = job
        .files()
        .map(|file| {
            let signature = link_signature(caller.key(), &job.id, &file.name, expires);
            let mut link = url.clone();
            link.set_path(&format!("/v1/jobs/{}/files/{}", job.id, file.name));
            link.query_pairs_mut()
                .clear()
                .append_pair("expires", &expires.to_string())
                .append_pair("signature", &signature);
            json!({
                "name": file.name,
                "bytes": file.bytes,
                "content_type": file.content_type,
                "url": link.as_str(),
            })
        })
        .collect();
    Response::from_json(&json!({
        "job": job.id,
        "status": job.status(),
        "expires_at": expires,
        "files": files,
    }))
    .map_err(|_| ApiError::INTERNAL)
}

// One prefix listing checks a typical album without issuing a HEAD per track.
async fn check_job_files(
    keys: &mut HashSet<String>,
    mut list_page: impl AsyncFnMut(Option<&str>) -> Result<(Vec<String>, Option<String>), ApiError>,
) -> Result<(), ApiError> {
    let mut cursor = None;
    loop {
        let (found, next) = list_page(cursor.as_deref()).await?;
        for key in found {
            keys.remove(&key);
        }
        if keys.is_empty() {
            return Ok(());
        }
        cursor = Some(next.ok_or(ApiError::FILES_EXPIRED)?);
    }
}

/// Stream one stored file. The link must be signed for this key, job and name, and unexpired.
pub(crate) async fn file(
    req: &Request,
    env: &Env,
    ctx: &Context,
    id: &str,
    name: &str,
    caller: &Caller,
) -> Result<Response, ApiError> {
    if !valid_job_id(id) || !valid_file_name(name) {
        return Err(ApiError::NOT_FOUND);
    }
    let url = req.url().map_err(|_| ApiError::INTERNAL)?;
    verify_file_query(&url, id, name, caller)?;
    // The caller's key must own the job, and the file must be one the job recorded.
    let job = read(env, id, caller).await?;
    if !job.files().any(|file| file.name == name) {
        return Err(ApiError::NOT_FOUND);
    }
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
    let key = object_key(id, name);
    let range = req.headers().get("Range").map_err(|_| ApiError::INTERNAL)?;
    let mut get = bucket.get(&key);
    let mut partial = None;
    let mut usage = R2Usage::default();
    let result = async {
        if let Some(range) = range.as_deref().and_then(FileRange::parse) {
            let metadata = bucket
                .head(&key)
                .await
                .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
            usage.class_b += 1;
            let metadata = metadata.ok_or(ApiError::FILES_EXPIRED)?;
            let if_range = req
                .headers()
                .get("If-Range")
                .map_err(|_| ApiError::INTERNAL)?;
            // ETag is the only validator this route sends. A mismatch calls for a full GET.
            if if_range.is_none_or(|value| value == metadata.http_etag()) {
                let Ok(bytes) = range.resolve(metadata.size()) else {
                    let mut response = Response::builder().with_status(416).empty();
                    let headers = response.headers_mut();
                    headers
                        .set("Accept-Ranges", "bytes")
                        .and_then(|_| {
                            headers.set("Content-Range", &format!("bytes */{}", metadata.size()))
                        })
                        .map_err(|_| ApiError::INTERNAL)?;
                    return Ok(response);
                };
                get = get
                    .range(Range::OffsetWithLength {
                        offset: bytes.start,
                        length: bytes.end - bytes.start,
                    })
                    .only_if(Conditional {
                        etag_matches: Some(metadata.etag()),
                        ..Conditional::default()
                    });
                partial = Some(bytes);
            }
        }
        let object = get
            .execute()
            .await
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        usage.class_b += 1;
        stored_file_response(object.ok_or(ApiError::FILES_EXPIRED)?, name, partial)
    }
    .await;
    crate::cost::r2(usage);
    if usage.class_b > 0 {
        record_usage(env, ctx, usage);
    }
    result
}

pub(super) fn verify_file_query(
    url: &Url,
    id: &str,
    name: &str,
    caller: &Caller,
) -> Result<(), ApiError> {
    let denied = || ApiError::LINK_INVALID_OR_EXPIRED;
    let query = Query::parse(url)?;
    let expires = query
        .get("expires")
        .and_then(|value| value.parse().ok())
        .ok_or_else(denied)?;
    let signature = query.get("signature").ok_or_else(denied)?;
    verify_link(caller.key(), id, name, expires, signature, now_ms() / 1_000)
        .then_some(())
        .ok_or_else(denied)
}

fn stored_file_response(
    object: worker::Object,
    name: &str,
    partial: Option<std::ops::Range<u64>>,
) -> Result<Response, ApiError> {
    let size = object.size();
    let content_type = object
        .http_metadata()
        .content_type
        .unwrap_or_else(|| "application/octet-stream".into());
    // R2 returns metadata alone if the object changed between the HEAD and ranged GET.
    let body = object
        .body()
        .ok_or(ApiError::STORAGE_UNAVAILABLE)?
        .response_body()
        .map_err(|_| ApiError::INTERNAL)?;
    let mut response = Response::from_body(body).map_err(|_| ApiError::INTERNAL)?;
    let length = if let Some(bytes) = partial {
        response = response.with_status(206);
        response
            .headers_mut()
            .set(
                "Content-Range",
                &format!("bytes {}-{}/{size}", bytes.start, bytes.end - 1),
            )
            .map_err(|_| ApiError::INTERNAL)?;
        bytes.end - bytes.start
    } else {
        size
    };
    let headers = response.headers_mut();
    for (header, value) in [
        ("Accept-Ranges", "bytes".into()),
        ("ETag", object.http_etag()),
        ("Content-Type", content_type),
        ("Content-Length", length.to_string()),
        (
            "Content-Disposition",
            format!("attachment; filename=\"{name}\""),
        ),
    ] {
        headers
            .set(header, &value)
            .map_err(|_| ApiError::INTERNAL)?;
    }
    crate::cost::file_bytes(length);
    Ok(response)
}

fn record_usage(env: &Env, ctx: &Context, usage: R2Usage) {
    let env = env.clone();
    ctx.wait_until(async move {
        let _: Result<Value, _> = ledger::call(
            &env,
            &Command::Usage {
                usage,
                key_traffic: None,
            },
        )
        .await;
    });
}

/// Read the previous day's operation totals and scan the current inventory.
pub(crate) async fn daily_r2_report(
    env: &Env,
    day: &str,
) -> (Option<R2Inventory>, Option<R2Usage>) {
    let usage = ledger::call(
        env,
        &Command::Report {
            day: day.to_owned(),
        },
    )
    .await
    .ok();
    let (inventory, lists) = match env.bucket("DOWNLOADS") {
        Ok(bucket) => {
            scan_inventory(async |cursor| {
                let mut list = bucket.list().limit(1_000);
                if let Some(cursor) = cursor {
                    list = list.cursor(cursor);
                }
                let page = list.execute().await.ok()?;
                Some(InventoryPage {
                    objects: page
                        .objects()
                        .into_iter()
                        .map(|object| (object.key(), object.size()))
                        .collect(),
                    truncated: page.truncated(),
                    cursor: page.cursor(),
                })
            })
            .await
        }
        Err(_) => (None, 0),
    };
    if lists > 0 {
        let _: Result<Value, _> = ledger::call(
            env,
            &Command::Usage {
                key_traffic: None,
                usage: R2Usage {
                    class_a: lists,
                    ..R2Usage::default()
                },
            },
        )
        .await;
    }
    (inventory, usage)
}

struct InventoryPage {
    objects: Vec<(String, u64)>,
    truncated: bool,
    cursor: Option<String>,
}

async fn scan_inventory(
    mut list_page: impl AsyncFnMut(Option<&str>) -> Option<InventoryPage>,
) -> (Option<R2Inventory>, u64) {
    let mut totals = R2Inventory::default();
    let mut cursor = None;
    let mut lists = 0;
    let inventory = loop {
        lists += 1;
        let Some(page) = list_page(cursor.as_deref()).await else {
            break None;
        };
        for (key, bytes) in page.objects {
            totals.record(&key, bytes);
        }
        match next_cursor(page.truncated, page.cursor, cursor.as_deref()) {
            Ok(Some(next)) => cursor = Some(next),
            Ok(None) => break Some(totals),
            Err(_) => break None,
        }
    };
    (inventory, lists)
}

fn next_cursor(
    truncated: bool,
    next: Option<String>,
    current: Option<&str>,
) -> Result<Option<String>, ApiError> {
    if !truncated {
        return Ok(None);
    }
    next.filter(|next| !next.is_empty() && Some(next.as_str()) != current)
        .map(Some)
        .ok_or(ApiError::STORAGE_UNAVAILABLE)
}

/// An account-wide transfer slot held by a direct download. Release it when the transfer
/// ends; dropping it releases in the background, and an unreleased slot expires with its lease.
pub(crate) struct TransferSlot {
    env: Env,
    token: Option<u64>,
}

#[derive(Deserialize)]
struct SlotReply {
    token: Option<u64>,
}

impl TransferSlot {
    /// Wait briefly for a free slot under the account-wide cap shared with job transfers.
    pub(crate) async fn acquire(env: &Env) -> Result<Self, ApiError> {
        let command = Command::Slot {
            max_concurrency: consumer::max_concurrency(env),
        };
        for attempt in 0..DIRECT_SLOT_TRIES {
            if attempt > 0 {
                Delay::from(std::time::Duration::from_millis(DIRECT_SLOT_WAIT_MS)).await;
            }
            let reply: SlotReply = ledger::call(env, &command).await?;
            if let Some(token) = reply.token {
                return Ok(Self {
                    env: env.clone(),
                    token: Some(token),
                });
            }
        }
        Err(ApiError::TRANSFERS_BUSY)
    }

    pub(crate) async fn release(mut self) {
        if let Some(token) = self.token.take() {
            let _ = ledger::call::<serde_json::Value>(&self.env, &Command::Release { token }).await;
        }
    }
}

impl Drop for TransferSlot {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            let env = self.env.clone();
            worker::wasm_bindgen_futures::spawn_local(async move {
                let _ = ledger::call::<serde_json::Value>(&env, &Command::Release { token }).await;
            });
        }
    }
}

const DIRECT_SLOT_TRIES: u32 = 5;
const DIRECT_SLOT_WAIT_MS: u64 = 1_000;

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_core::jobs::{hex, Access};
    use futures_util::FutureExt;
    use sha2::{Digest, Sha256};

    #[test]
    fn job_records_with_expired_objects_return_gone() {
        let track = "jobs/test/track.flac".to_owned();
        let booklet = "jobs/test/booklet.pdf".to_owned();
        let found = |last_page: Vec<String>| {
            let mut keys = HashSet::from([track.clone(), booklet.clone()]);
            let mut pages = [
                (None, (vec![track.clone()], Some("second-page".into()))),
                (Some("second-page"), (last_page, None)),
            ]
            .into_iter();
            check_job_files(&mut keys, async |cursor| {
                let (expected, page) = pages.next().unwrap();
                assert_eq!(cursor, expected);
                Ok(page)
            })
            .now_or_never()
            .unwrap()
        };
        assert!(found(vec![booklet.clone()]).is_ok());
        let expired = found(vec!["jobs/test/another.pdf".into()]).err().unwrap();
        assert_eq!(expired.status(), 410);
        assert_eq!(expired.body("test-request")["error"], "files_expired");
    }

    #[test]
    fn playlist_jobs_require_the_owner_key_even_among_download_callers() {
        let service_hash = hex(&Sha256::digest(b"service-key"));
        let config = json!({"service": {"key_sha256": service_hash, "scopes": ["download"]}});
        let policies = Policies::parse(Some(&config.to_string())).unwrap();
        let authenticate = |header| {
            crate::authorize(
                header,
                "owner-key",
                "reader-key",
                &policies,
                Access::Download,
            )
        };
        let owner = authenticate(Some("Bearer owner-key")).ok().unwrap();
        assert!(can_access_kind(&owner, JobKind::Playlist));
        let service = authenticate(Some("Bearer service-key")).ok().unwrap();
        assert!(!can_access_kind(&service, JobKind::Playlist));
        assert!(can_access_kind(&service, JobKind::Album));
        assert!(can_access_kind(&service, JobKind::Track));
        for header in [None, Some("Bearer reader-key")] {
            assert_eq!(authenticate(header).err().unwrap().status(), 403);
        }
    }
}

#[cfg(test)]
mod inventory_tests {
    use super::*;
    use futures_util::FutureExt;

    fn scan_two_pages(second: Option<InventoryPage>) -> (Option<R2Inventory>, u64) {
        let first = InventoryPage {
            objects: vec![
                ("jobs/job/track.flac".into(), 90),
                ("cache/covers/art".into(), 7),
            ],
            truncated: true,
            cursor: Some("next-page".into()),
        };
        let mut pages = [(None, Some(first)), (Some("next-page"), second)].into_iter();
        scan_inventory(async |cursor| {
            let (expected, page) = pages.next().expect("unexpected list request");
            assert_eq!(cursor, expected);
            page
        })
        .now_or_never()
        .expect("fake list requests complete immediately")
    }

    #[test]
    fn interrupted_inventory_reports_usage_without_partial_totals() {
        let usage = R2Usage {
            class_a: 12,
            class_b: 3,
            bytes_written: 52,
        };
        for second in [
            None,
            Some(InventoryPage {
                objects: Vec::new(),
                truncated: true,
                cursor: None,
            }),
            Some(InventoryPage {
                objects: Vec::new(),
                truncated: true,
                cursor: Some("next-page".into()),
            }),
        ] {
            let (inventory, lists) = scan_two_pages(second);
            assert_eq!(lists, 2);
            assert_eq!(
                catalog_core::jobs::daily_usage_entry("2026-12-03", inventory, Some(usage)),
                json!({
                    "event": "r2_daily_usage",
                    "day": "2026-12-03",
                    "inventory_complete": false,
                    "objects": null,
                    "stored_bytes": null,
                    "prefixes": null,
                    "class_a_ops": 12,
                    "class_b_ops": 3,
                    "bytes_written": 52,
                })
            );
        }
    }

    #[test]
    fn complete_inventory_aggregates_all_pages() {
        let (inventory, lists) = scan_two_pages(Some(InventoryPage {
            objects: vec![("tmp/scratch".into(), 12)],
            truncated: false,
            cursor: None,
        }));
        assert_eq!(lists, 2);
        let entry = catalog_core::jobs::daily_usage_entry("2026-12-03", inventory, None);
        assert_eq!(entry["inventory_complete"], true);
        assert_eq!(entry["objects"], 3);
        assert_eq!(entry["stored_bytes"], 109);
        assert_eq!(entry["prefixes"]["tmp/"]["stored_bytes"], 12);
        assert_eq!(entry["class_a_ops"], Value::Null);
        assert_eq!(entry["class_b_ops"], Value::Null);
        assert_eq!(entry["bytes_written"], Value::Null);
    }
}
