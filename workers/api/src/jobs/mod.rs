mod audio;
mod consumer;
mod cover;
mod dedupe;
mod file_range;
mod guard;
pub(crate) mod ledger;
pub(crate) mod list;
mod live;
mod parts;
mod playlist;
mod source;
mod start;
mod storage;
pub(crate) mod tickets;
mod transfer;

use catalog_core::jobs::{
    link_signature, object_key, plan, valid_file_name, valid_job_id, verify_link, CreateRequest,
    Job, JobKind, Policies, Priority, R2Inventory, R2Usage, StoredFile, LINK_TTL_SECONDS, OWNER,
};
use catalog_core::resolve::Kind;
use futures_channel::oneshot;
use futures_util::future::{select, Either};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::pin::pin;
use std::rc::Rc;
use worker::js_sys::Promise;
use worker::wasm_bindgen_futures::JsFuture;
use worker::{
    console_log, AbortSignal, BatchMessageBuilder, Bucket, Conditional, Context, Delay, Env,
    MessageBatch, MessageBuilder, Object, Range, Request, Response, ResponseBody, Url,
};

pub(crate) use consumer::Task;
pub(crate) use cover::CoverCache;
pub(crate) use live::serve as live;
pub(crate) use source::{Chunks, SourceError};

use crate::download::{attachment_disposition, safe_file_stem};
use crate::routes::{Query, Route};
use crate::{now_ms, ApiError, Caller};
use file_range::{modified_time, FileRange, FileResponse};
use ledger::{Cancelled, Command, Created, Notify, Placed, Retried};

const MAX_BODY_BYTES: usize = 8 * 1024;

fn job_credential_id(key_sha256: &str) -> Option<String> {
    catalog_core::jobs::unhex32(key_sha256).map(|hash| crate::keys::registry::key_id(&hash))
}

fn can_access_kind(label: &str, kind: JobKind) -> bool {
    kind != JobKind::Playlist || label == OWNER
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
    #[cfg(feature = "load-fixtures")]
    let parse = Policies::parse_load_fixtures;
    #[cfg(not(feature = "load-fixtures"))]
    let parse = Policies::parse;
    parse(raw.as_deref()).map_err(|_| ApiError::INTERNAL)
}

fn declared_length(header: Option<&str>, max_bytes: usize) -> Result<(), ApiError> {
    let length = header
        .and_then(|value| value.trim().parse::<usize>().ok())
        .ok_or(ApiError::LENGTH_REQUIRED)?;
    if length > max_bytes {
        return Err(ApiError::BODY_TOO_LARGE);
    }
    Ok(())
}

pub(crate) async fn bounded_body(req: &Request, max_bytes: usize) -> Result<Vec<u8>, ApiError> {
    let header = req.headers().get("Content-Length").ok().flatten();
    declared_length(header.as_deref(), max_bytes)?;
    let body = req
        .clone()
        .map_err(|_| ApiError::INTERNAL)?
        .bytes()
        .await
        .map_err(|_| ApiError::INVALID_JSON)?;
    if body.len() > max_bytes {
        return Err(ApiError::BODY_TOO_LARGE);
    }
    Ok(body)
}

pub(crate) async fn create(
    req: &Request,
    env: &Env,
    caller: &Caller,
    log: &mut crate::RequestLog,
    ticket: Option<&str>,
) -> Result<Response, ApiError> {
    if !ticket.is_none_or(valid_job_id) {
        return Err(ApiError::NOT_FOUND);
    }
    let body = bounded_body(req, MAX_BODY_BYTES).await?;
    let key_sha256 = caller.key_sha256();
    let start = ticket.map(|ticket| tickets::Start::new(ticket, &body));
    let replay = match start {
        Some(_) => None,
        None => dedupe::ReplayKey::from_request(req, &key_sha256, &body)?,
    };
    if let Some(key) = &replay {
        let existing: Option<Created> = ledger::call(
            env,
            &Command::Replay {
                key: key.clone(),
                key_sha256: key_sha256.clone(),
                label: caller.label.clone(),
            },
        )
        .await?;
        if let Some(existing) = existing {
            return existing_creation(existing, log, false);
        }
    }
    let request = CreateRequest::parse(&body)?;
    if !can_access_kind(&caller.label, request.kind) {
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
        let result = playlist::load(env, call, &request.id, &log.request_id).await;
        log.upstream_ms = now_ms().saturating_sub(started);
        result?
    } else {
        let metadata = crate::catalog(env, &call).await?;
        plan(
            request.kind,
            &request.id,
            &metadata,
            request.track_ids.as_ref(),
        )?
    };
    // Nothing is saved yet, so a caller that hung up gets no job. This needs the
    // `enable_request_signal` flag.
    if req.signal().aborted() {
        return Err(ApiError::QUEUE_UNAVAILABLE);
    }
    let id = crate::random_id().map_err(|_| ApiError::INTERNAL)?;
    let mut job = Job::new(id.clone(), caller.label.clone(), &request, plan, now_ms());
    job.key_sha256 = key_sha256;
    let tracks = job.tracks.len();
    let has_assets = !job.assets.is_empty();
    let keyed = replay.is_some() || start.is_some();
    let live = request.priority == Priority::Live;
    let job = Box::new(job);
    let max_jobs_in_flight = policy.max_jobs_in_flight;
    let command = match start {
        Some(start) => Command::CreateWithTicket {
            job,
            max_jobs_in_flight,
            start,
        },
        None => Command::Create {
            job,
            max_jobs_in_flight,
            replay,
        },
    };
    let created = ledger::call(env, &command).await?;
    if let Created::Promoted(promoted) = created {
        let tasks: Vec<Task> = (0..promoted.tracks.len())
            .filter(|&track| !promoted.tracks[track].state.terminal())
            .map(|track| Task::track(true, &promoted.id, track))
            .collect();
        if send(env, &tasks).await.is_err() {
            console_log!(
                "{}",
                json!({"event": "job_promote_enqueue_failed", "job": promoted.id})
            );
        }
        return existing_creation(Created::Existing(promoted), log, live);
    }
    if !matches!(created, Created::New) {
        return existing_creation(created, log, live);
    }
    log.job = Some(id.clone());
    let mut tasks: Vec<Task> = (0..tracks)
        .map(|track| Task::track(live, &id, track))
        .collect();
    if has_assets {
        tasks.push(Task::Assets { job: id.clone() });
    }
    let queued = start::new_job(env, live, tasks).await;
    if send(env, &queued).await.is_err() {
        if !keyed {
            let _: Result<Notify, _> = ledger::call(
                env,
                &Command::Abandon {
                    id,
                    error: "queue_unavailable".into(),
                },
            )
            .await;
        }
        return Err(ApiError::QUEUE_UNAVAILABLE);
    }
    let job = read(env, &id, caller).await?;
    console_log!(
        "{}",
        json!({
            "event": "job_created",
            "request_id": log.request_id,
            "key": caller.label,
            "credential_id": log.credential_id,
            "job": id,
            "type": request.kind,
            "tracks": tracks,
        })
    );
    accepted(&job)
}

fn existing_creation(
    created: Created,
    log: &mut crate::RequestLog,
    live: bool,
) -> Result<Response, ApiError> {
    match created {
        Created::Existing(job) => {
            log.job = Some(job.id.clone());
            accepted(&job)
        }
        Created::Conflict => Err(ApiError::IDEMPOTENCY_CONFLICT),
        Created::Closed => Err(ApiError::START_CLOSED),
        Created::NoTicket => Err(ApiError::NOT_FOUND),
        Created::StartRequired => Err(ApiError::START_REQUIRED),
        Created::Busy if live => Err(ApiError::LIVE_JOBS_IN_FLIGHT_LIMIT),
        Created::Busy => Err(ApiError::JOBS_IN_FLIGHT_LIMIT),
        Created::New | Created::Promoted(_) => Err(ApiError::INTERNAL),
    }
}

fn accepted(job: &Job) -> Result<Response, ApiError> {
    Response::from_json(&job.detail())
        .map(|response| response.with_status(202))
        .map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn send(env: &Env, tasks: &[Task]) -> worker::Result<()> {
    let mut lanes = BTreeMap::new();
    for task in tasks {
        if let Task::Live { job, .. } = task {
            if !lanes.contains_key(job) {
                let lane: Result<u8, _> =
                    ledger::call(env, &Command::Lane { id: job.clone() }).await;
                lanes.insert(job.clone(), lane.unwrap_or(0));
            }
        }
    }
    send_in(env, tasks, &lanes).await
}

pub(crate) async fn send_after(env: &Env, task: Task, delay: u32) -> worker::Result<()> {
    let first = match &task {
        Task::Live { job, .. } => {
            let lane: u8 = ledger::call(env, &Command::Lane { id: job.clone() })
                .await
                .unwrap_or(0);
            LIVE_QUEUES[usize::from(lane).min(LIVE_QUEUES.len() - 1)]
        }
        _ => COPY_QUEUE,
    };
    for binding in [first, QUEUE] {
        let message = MessageBuilder::new(task.clone())
            .delay_seconds(delay)
            .build();
        if let Ok(queue) = env.queue(binding) {
            if queue.send(message).await.is_ok() {
                return Ok(());
            }
        }
    }
    Err(worker::Error::RustError("job_queue_unavailable".to_owned()))
}

pub(crate) async fn send_in(
    env: &Env,
    tasks: &[Task],
    lanes: &BTreeMap<String, u8>,
) -> worker::Result<()> {
    let (live, rest): (Vec<Task>, Vec<Task>) = tasks
        .iter()
        .cloned()
        .partition(|task| matches!(task, Task::Live { .. }));
    let mut by_lane = vec![Vec::new(); LIVE_QUEUES.len()];
    for task in live {
        let lane = match &task {
            Task::Live { job, .. } => lanes.get(job).copied().unwrap_or(0),
            _ => 0,
        };
        by_lane[usize::from(lane).min(LIVE_QUEUES.len() - 1)].push(task);
    }
    let mut unsent = Vec::new();
    for (binding, tasks) in LIVE_QUEUES.iter().zip(by_lane) {
        let (Ok(sent) | Err(sent)) = send_to(env, binding, &tasks).await;
        unsent.extend(tasks.into_iter().skip(sent));
    }
    let (light, mut main): (Vec<Task>, Vec<Task>) = rest
        .into_iter()
        .partition(|task| matches!(task, Task::Track { .. } | Task::Assets { .. }));
    main.extend(unsent);
    let routed: Vec<Task> = light.iter().cloned().map(Task::for_copy_queue).collect();
    let (Ok(accepted) | Err(accepted)) = send_to(env, COPY_QUEUE, &routed).await;
    main.extend(light.into_iter().skip(accepted));
    send_to_main(env, &main).await
}

async fn send_to_main(env: &Env, tasks: &[Task]) -> worker::Result<()> {
    send_to(env, QUEUE, tasks)
        .await
        .map(|_| ())
        .map_err(|_| worker::Error::RustError("job_queue_unavailable".to_owned()))
}

pub(crate) async fn send_to_transfers(env: &Env, task: Task) -> worker::Result<()> {
    send_to_main(env, &[task]).await
}

pub(crate) async fn send_to_copies(env: &Env, task: Task) -> worker::Result<()> {
    send_to(env, COPY_QUEUE, &[task])
        .await
        .map(|_| ())
        .map_err(|_| worker::Error::RustError("job_queue_unavailable".to_owned()))
}

const QUEUE: &str = "JOBS";
const COPY_QUEUE: &str = "JOBS_COPY";
const LIVE_QUEUES: [&str; 2] = ["JOBS_LIVE", "JOBS_LIVE_2"];
const MAX_SEND_BATCH: usize = 100;

async fn send_to(env: &Env, binding: &str, tasks: &[Task]) -> Result<usize, usize> {
    if tasks.is_empty() {
        return Ok(0);
    }
    let Ok(queue) = env.queue(binding) else {
        return Err(0);
    };
    let mut sent = 0;
    for chunk in tasks.chunks(MAX_SEND_BATCH) {
        let mut batch = BatchMessageBuilder::new();
        for task in chunk {
            batch = batch.message(task.clone());
        }
        if queue.send_batch(batch.build()).await.is_err() {
            return Err(sent);
        }
        sent += chunk.len();
    }
    Ok(sent)
}

async fn find_owned(env: &Env, id: &str, caller: &Caller) -> Result<Option<Job>, ApiError> {
    if !valid_job_id(id) {
        return Ok(None);
    }
    let job: Option<Job> = ledger::call(
        env,
        &Command::Get {
            id: id.to_owned(),
            key_sha256: ledger::ReadAs::Key(caller.key_sha256()),
        },
    )
    .await?;
    Ok(job.filter(|job| can_access_kind(&caller.label, job.kind())))
}

async fn read(env: &Env, id: &str, caller: &Caller) -> Result<Job, ApiError> {
    find_owned(env, id, caller)
        .await?
        .ok_or(ApiError::NOT_FOUND)
}

pub(crate) async fn status(env: &Env, id: &str, caller: &Caller) -> Result<Response, ApiError> {
    if !valid_job_id(id) {
        return Err(ApiError::NOT_FOUND);
    }
    let placed: Option<Placed> = ledger::call(
        env,
        &Command::Status {
            id: id.to_owned(),
            key_sha256: caller.key_sha256(),
        },
    )
    .await?;
    let placed = placed
        .filter(|placed| can_access_kind(&caller.label, placed.job.kind()))
        .ok_or(ApiError::NOT_FOUND)?;
    Response::from_json(&placed.job.status_detail(placed.tracks_ahead))
        .map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn cancel(
    env: &Env,
    ctx: &Context,
    id: &str,
    caller: &Caller,
) -> Result<Response, ApiError> {
    if !valid_job_id(id) {
        return Err(ApiError::NOT_FOUND);
    }
    let response: Option<Cancelled> = ledger::call(
        env,
        &Command::Cancel {
            id: id.to_owned(),
            key_sha256: caller.key_sha256(),
            label: caller.label.clone(),
        },
    )
    .await?;
    let Cancelled {
        job,
        changed,
        notify,
    } = response.ok_or(ApiError::NOT_FOUND)?;
    if !job.cancelled {
        return Err(ApiError::JOB_NOT_CANCELLABLE);
    }
    if changed {
        let env = env.clone();
        let id = id.to_owned();
        let output_id = job.output_id().to_owned();
        ctx.wait_until(async move {
            let mut tasks = vec![Task::Cleanup { job: output_id }];
            if notify {
                tasks.push(Task::Callback { job: id.clone() });
            }
            if send(&env, &tasks).await.is_err() {
                console_log!(
                    "{}",
                    json!({"event": "job_cancel_enqueue_failed", "job": id})
                );
            }
        });
    }
    status_response(&job)
}

pub(super) fn status_response(job: &Job) -> Result<Response, ApiError> {
    Response::from_json(&job.detail()).map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn retry(env: &Env, id: &str, caller: &Caller) -> Result<Response, ApiError> {
    use catalog_core::jobs::Retry;

    if !valid_job_id(id) {
        return Err(ApiError::NOT_FOUND);
    }
    let response: Option<Retried> = ledger::call(
        env,
        &Command::Retry {
            id: id.to_owned(),
            key_sha256: caller.key_sha256(),
            label: caller.label.clone(),
            max_jobs_in_flight: policies(env)?.policy(&caller.label).max_jobs_in_flight,
        },
    )
    .await?;
    let Retried { job, result } = response.ok_or(ApiError::NOT_FOUND)?;
    match result {
        Retry::Started(tracks) => {
            let mut tasks: Vec<_> = tracks
                .into_iter()
                .map(|track| Task::track(job.is_live(), id, track))
                .collect();
            if job.assets.iter().any(|asset| !asset.state.terminal()) {
                tasks.push(Task::Assets { job: id.to_owned() });
            }
            if send(env, &tasks).await.is_err() {
                console_log!(
                    "{}",
                    json!({"event": "job_retry_enqueue_failed", "job": id})
                );
            }
        }
        Retry::InProgress => {}
        Retry::Busy if job.is_live() => return Err(ApiError::LIVE_JOBS_IN_FLIGHT_LIMIT),
        Retry::Busy => return Err(ApiError::JOBS_IN_FLIGHT_LIMIT),
        Retry::NotRetryable => return Err(ApiError::JOB_NOT_RETRYABLE),
    }
    Ok(status_response(&job)?.with_status(202))
}

pub(crate) async fn redeliver(env: &Env, id: &str, caller: &Caller) -> Result<Response, ApiError> {
    let job = find_owned(env, id, caller)
        .await?
        .ok_or(ApiError::FORBIDDEN)?;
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
    if !accepted.ok_or(ApiError::FORBIDDEN)? {
        return Err(ApiError::CALLBACK_NOT_REDELIVERABLE);
    }
    consumer::enqueue_callback(env, id).await;
    Response::empty().map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn files(
    req: &Request,
    env: &Env,
    ctx: &Context,
    id: &str,
    caller: &Caller,
) -> Result<Response, ApiError> {
    let job = read(env, id, caller).await?;
    let output_id = job.output_id();
    let mut keys: HashSet<_> = job
        .files()
        .map(|file| object_key(output_id, &file.name))
        .collect();
    if !keys.is_empty() {
        let expected = keys.len();
        let bucket = env
            .bucket("DOWNLOADS")
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        let mut usage = R2Usage::default();
        let result = list_missing_job_files(&bucket, output_id, &mut keys, &mut usage).await;
        crate::cost::r2(usage);
        record_usage(env, ctx, usage);
        result?;
        if !keys.is_empty() && (job.retry_started_at.is_none() || keys.len() == expected) {
            return Err(ApiError::FILES_EXPIRED);
        }
    }
    let url = req.url().map_err(|_| ApiError::INTERNAL)?;
    let expires = now_ms() / 1_000 + LINK_TTL_SECONDS;
    let body = file_links(
        &job,
        &url,
        expires,
        |file| !keys.contains(&object_key(output_id, &file.name)),
        |file| link_signature(caller.key(), &job.id, &file.name, expires),
    );
    Response::from_json(&body).map_err(|_| ApiError::INTERNAL)
}

pub(crate) fn file_links(
    job: &Job,
    url: &Url,
    expires: u64,
    present: impl Fn(&StoredFile) -> bool,
    sign: impl Fn(&StoredFile) -> String,
) -> Value {
    let files: Vec<Value> = job
        .files()
        .filter(|file| present(file))
        .map(|file| {
            let mut link = url.clone();
            link.set_path(&format!("/v1/jobs/{}/files/{}", job.id, file.name));
            link.query_pairs_mut()
                .clear()
                .append_pair("expires", &expires.to_string())
                .append_pair("signature", &sign(file));
            json!({
                "name": file.name,
                "bytes": file.bytes,
                "content_type": file.content_type,
                "url": link.as_str(),
            })
        })
        .collect();
    json!({
        "job": job.id,
        "status": job.status(),
        "expires_at": expires,
        "files": files,
    })
}

pub(super) async fn list_missing_job_files(
    bucket: &Bucket,
    output_id: &str,
    keys: &mut HashSet<String>,
    usage: &mut R2Usage,
) -> Result<(), ApiError> {
    let prefix = format!("jobs/{output_id}/");
    find_missing_job_files(keys, async |cursor| {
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
    .await
}

async fn find_missing_job_files(
    keys: &mut HashSet<String>,
    mut list_page: impl AsyncFnMut(Option<&str>) -> Result<(Vec<String>, Option<String>), ApiError>,
) -> Result<(), ApiError> {
    let mut cursor = None;
    loop {
        let (found, next) = list_page(cursor.as_deref()).await?;
        for key in found {
            keys.remove(&key);
        }
        if keys.is_empty() || next.is_none() {
            return Ok(());
        }
        cursor = next;
    }
}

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
    let job = read(env, id, caller).await?;
    serve_job_file(req, env, ctx, &job, name).await
}

async fn serve_job_file(
    req: &Request,
    env: &Env,
    ctx: &Context,
    job: &Job,
    name: &str,
) -> Result<Response, ApiError> {
    let (file, key) = job.stored_file(name).ok_or(ApiError::NOT_FOUND)?;
    let title = job.tracks.iter().find_map(|track| {
        track.file.as_ref().filter(|file| file.name == name)?;
        track.title.as_deref()
    });
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
    let head = req.inner().method() == "HEAD";
    let header = |name| req.headers().get(name).map_err(|_| ApiError::INTERNAL);
    let if_none_match = header("If-None-Match")?;
    let range = if head {
        None
    } else {
        header("Range")?.as_deref().and_then(FileRange::parse)
    };
    let mut usage = R2Usage::default();
    let result = async {
        let mut get = bucket.get(&key);
        let mut selection = FileResponse::Full;
        if head || range.is_some() || if_none_match.is_some() {
            usage.class_b += 1;
            let metadata = bucket
                .head(&key)
                .await
                .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
            let metadata = metadata.ok_or(ApiError::FILES_EXPIRED)?;
            let if_range = header("If-Range")?;
            selection = file_range::select(
                head,
                range,
                if_none_match.as_deref(),
                if_range.as_deref(),
                &metadata.http_etag(),
                modified_time(metadata.uploaded().as_millis()),
                metadata.size(),
            );
            match &selection {
                FileResponse::Head | FileResponse::NotModified | FileResponse::Unsatisfiable => {
                    return stored_file_response(
                        metadata,
                        selection,
                        name,
                        title,
                        &file.content_type,
                    );
                }
                FileResponse::Partial(bytes) => {
                    get = get.range(Range::OffsetWithLength {
                        offset: bytes.start,
                        length: bytes.end - bytes.start,
                    });
                }
                FileResponse::Full => {}
            }
            get = get.only_if(Conditional {
                etag_matches: Some(metadata.etag()),
                ..Conditional::default()
            });
        }
        usage.class_b += 1;
        let object = get
            .execute()
            .await
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        stored_file_response(
            object.ok_or(ApiError::FILES_EXPIRED)?,
            selection,
            name,
            title,
            &file.content_type,
        )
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
    object: Object,
    selection: FileResponse,
    name: &str,
    title: Option<&str>,
    recorded_type: &str,
) -> Result<Response, ApiError> {
    let etag = object.http_etag();
    let last_modified = httpdate::fmt_http_date(modified_time(object.uploaded().as_millis()));
    let size = object.size();
    let (status, length) = match &selection {
        FileResponse::NotModified => (304, 0),
        FileResponse::Unsatisfiable => {
            return Err(ApiError::range_not_satisfiable(size, etag, last_modified));
        }
        FileResponse::Head | FileResponse::Full => (200, size),
        FileResponse::Partial(bytes) => (206, bytes.end - bytes.start),
    };
    let body = match selection {
        FileResponse::Full | FileResponse::Partial(_) => {
            // A failed R2 precondition returns only metadata.
            object
                .body()
                .ok_or(ApiError::STORAGE_UNAVAILABLE)?
                .response_body()
                .map_err(|_| ApiError::INTERNAL)?
        }
        _ => ResponseBody::Empty,
    };
    let mut response = Response::builder().with_status(status).body(body);
    let headers = response.headers_mut();
    let set = |header, value: &str| headers.set(header, value).map_err(|_| ApiError::INTERNAL);
    for (header, value) in [
        ("Accept-Ranges", "bytes".into()),
        ("ETag", etag),
        ("Last-Modified", last_modified),
    ] {
        set(header, &value)?;
    }
    if status == 304 {
        return Ok(response);
    }
    if let FileResponse::Partial(bytes) = &selection {
        set(
            "Content-Range",
            &format!("bytes {}-{}/{size}", bytes.start, bytes.end - 1),
        )?;
    }
    let metadata = object.http_metadata();
    set(
        "Content-Type",
        metadata.content_type.as_deref().unwrap_or(recorded_type),
    )?;
    set("Content-Length", &length.to_string())?;
    set("Content-Disposition", &stored_disposition(name, title))?;
    if matches!(selection, FileResponse::Full | FileResponse::Partial(_)) {
        crate::cost::file_bytes(length);
    }
    Ok(response)
}

fn stored_disposition(name: &str, title: Option<&str>) -> String {
    if let Some(((stem, extension), title)) = name.rsplit_once('.').zip(title) {
        let title = safe_file_stem(title.trim());
        if !title.trim().is_empty() {
            return attachment_disposition(name, &format!("{stem} - {}.{extension}", title.trim()));
        }
    }
    attachment_disposition(name, name)
}

#[cfg(test)]
#[test]
fn stored_download_uses_a_safe_ascii_fallback_and_utf8_title() {
    assert_eq!(
        stored_disposition("01-02.flac", Some(" Séñal / \"Live\"\r\n ")),
        "attachment; filename=\"01-02.flac\"; filename*=UTF-8''01-02%20-%20S%C3%A9%C3%B1al%20_%20_Live_.flac"
    );
    assert_eq!(
        stored_disposition("cover.jpg", None),
        "attachment; filename=\"cover.jpg\"; filename*=UTF-8''cover.jpg"
    );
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

pub(crate) async fn daily_r2_report(
    env: &Env,
    day: &str,
    previous_day: &str,
) -> (Option<R2Inventory>, Option<R2Usage>, Option<u64>) {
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
    let previous = match &inventory {
        Some(inventory) => ledger::call::<Option<u64>>(
            env,
            &Command::RetainedSnapshot {
                day: day.to_owned(),
                previous_day: previous_day.to_owned(),
                bytes: inventory.retained_bytes(),
            },
        )
        .await
        .ok()
        .flatten(),
        None => None,
    };
    (inventory, usage, previous)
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

pub(crate) struct TransferSlot {
    env: Env,
    token: Rc<Cell<Option<u64>>>,
    /// Closes when the slot is dropped.
    _held: oneshot::Sender<()>,
}

#[derive(Deserialize)]
struct SlotReply {
    token: Option<u64>,
    retry_after: Option<u64>,
}

impl TransferSlot {
    /// The caller can hang up at any point, also while the ledger's grant is on its way. The
    /// runtime can then discard a finished reply without dropping the slot inside its body. A task
    /// that outlives the request frees the slot, or its lease would refuse every other transfer
    /// for 20 minutes.
    pub(crate) async fn acquire(req: &Request, env: &Env, ctx: &Context) -> Result<Self, ApiError> {
        let (held, dropped) = oneshot::channel();
        let slot = Self {
            env: env.clone(),
            token: Rc::default(),
            _held: held,
        };
        let (ledger, token, signal) = (env.clone(), slot.token.clone(), req.signal());
        ctx.wait_until(async move {
            if let Either::Right((_, dropped)) = select(dropped, pin!(hang_up(&signal))).await {
                if token.get().is_none() {
                    let _ = dropped.await;
                }
            }
            free(&ledger, &token).await;
        });
        let command = Command::Slot {
            max_concurrency: crate::upstream::max_concurrency(env),
        };
        let mut retry_after = None;
        for attempt in 0..DIRECT_SLOT_TRIES {
            if attempt > 0 {
                Delay::from(std::time::Duration::from_millis(DIRECT_SLOT_WAIT_MS)).await;
            }
            let reply: SlotReply = ledger::call(env, &command).await?;
            if reply.token.is_some() {
                slot.token.set(reply.token);
                if req.signal().aborted() {
                    return Err(ApiError::UPSTREAM);
                }
                return Ok(slot);
            }
            retry_after = reply.retry_after;
        }
        Err(retry_after.map_or(ApiError::TRANSFERS_BUSY, |seconds| {
            ApiError::TRANSFERS_BUSY.with_retry_after(seconds)
        }))
    }

    pub(crate) async fn release(self) {
        free(&self.env, &self.token).await;
    }
}

async fn free(env: &Env, token: &Cell<Option<u64>>) {
    if let Some(token) = token.take() {
        let _: Result<Value, _> = ledger::call(env, &Command::Release { token }).await;
    }
}

/// Ends when the caller hangs up. The signal needs the `enable_request_signal` flag.
async fn hang_up(signal: &AbortSignal) {
    let aborted = Promise::new(&mut |resolve, _| signal.set_onabort(Some(&resolve)));
    if !signal.aborted() {
        let _ = JsFuture::from(aborted).await;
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
    fn bodies_need_a_content_length_within_the_limit_before_buffering() {
        let declared =
            |header| declared_length(header, MAX_BODY_BYTES).map_err(|error| error.code());
        assert_eq!(declared(Some("8192")), Ok(()));
        assert_eq!(declared(Some(" 2 ")), Ok(()));
        for (header, code) in [
            (None, "length_required"),
            (Some("chunked"), "length_required"),
            (Some("-1"), "length_required"),
            (Some("8193"), "body_too_large"),
        ] {
            assert_eq!(declared(header), Err(code), "{header:?}");
        }
    }

    #[test]
    fn job_audit_uses_registry_id_from_stored_hash() {
        let hash = [0xab; 32];
        let stored_hash = hex(&hash);
        let id = job_credential_id(&stored_hash).unwrap();
        assert_eq!(id, crate::keys::registry::key_id(&hash));
        assert_ne!(id, stored_hash);
        assert!(job_credential_id("").is_none());
        assert!(job_credential_id("invalid-hash").is_none());
    }

    #[test]
    fn file_listing_tracks_missing_objects_across_pages() {
        let track = "jobs/test/track.flac".to_owned();
        let booklet = "jobs/test/booklet.pdf".to_owned();
        let found = |last_page: Vec<String>| {
            let mut keys = HashSet::from([track.clone(), booklet.clone()]);
            let mut pages = [
                (None, (vec![track.clone()], Some("second-page".into()))),
                (Some("second-page"), (last_page, None)),
            ]
            .into_iter();
            let result = find_missing_job_files(&mut keys, async |cursor| {
                let (expected, page) = pages.next().unwrap();
                assert_eq!(cursor, expected);
                Ok(page)
            })
            .now_or_never()
            .unwrap();
            assert!(result.is_ok());
            keys
        };
        assert!(found(vec![booklet.clone()]).is_empty());
        assert_eq!(
            found(vec!["jobs/test/another.pdf".into()]),
            HashSet::from([booklet])
        );
    }

    #[test]
    fn live_job_refusals_keep_their_own_error_codes() {
        let parsed = CreateRequest::parse(br#"{"type":"album","id":"1","priority":"live"}"#);
        let busy = |live| {
            existing_creation(Created::Busy, &mut crate::RequestLog::default(), live).unwrap_err()
        };
        for (error, status, code) in [
            (ApiError::from(parsed.unwrap_err()), 422, "live_track_only"),
            (busy(true), 429, "live_jobs_in_flight_limit"),
            (busy(false), 429, "jobs_in_flight_limit"),
        ] {
            assert_eq!((error.status(), error.code()), (status, code));
        }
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
        assert!(can_access_kind(&owner.label, JobKind::Playlist));
        let service = authenticate(Some("Bearer service-key")).ok().unwrap();
        assert!(!can_access_kind(&service.label, JobKind::Playlist));
        assert!(can_access_kind(&service.label, JobKind::Album));
        assert!(can_access_kind(&service.label, JobKind::Track));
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
                catalog_core::jobs::daily_usage_entry("2026-12-03", inventory, Some(usage), None),
                json!({
                    "event": "r2_daily_usage",
                    "day": "2026-12-03",
                    "inventory_complete": false,
                    "objects": null,
                    "stored_bytes": null,
                    "prefixes": null,
                    "retained_bytes": null,
                    "retained_growth_bytes": null,
                    "days_to_8gb": null,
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
        let entry = catalog_core::jobs::daily_usage_entry("2026-12-03", inventory, None, None);
        assert_eq!(entry["inventory_complete"], true);
        assert_eq!(entry["objects"], 3);
        assert_eq!(entry["stored_bytes"], 109);
        assert_eq!(entry["prefixes"]["tmp/"]["stored_bytes"], 12);
        assert_eq!(entry["retained_bytes"], 0);
        assert_eq!(entry["retained_growth_bytes"], Value::Null);
        assert_eq!(entry["class_a_ops"], Value::Null);
        assert_eq!(entry["class_b_ops"], Value::Null);
        assert_eq!(entry["bytes_written"], Value::Null);
    }
}
