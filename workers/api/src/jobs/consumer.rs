//! Queue consumer: one message per track, one for the cover/booklets, one per callback delivery.
//! A small new job's first run of these comes from an alarm instead (`start`).
//!
//! The main queue runs one message at a time, so a transfer holds everything behind it. Tracks
//! first go to a second queue (`Copy`) that runs several messages at once: a track whose audio
//! is already retained is copied there and never touches the transfer slot, and any other track
//! is handed on to the main queue. A transfer that stored a track's audio hands the job copy
//! back to the second queue and frees its slot. Cover and booklet downloads use the second
//! queue too.

use catalog_core::jobs::{
    callback_signature, hex, object_key, track_retry_delay, AssetKind, Job, Outcome, Policies,
    R2Usage, StoredFile,
};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::Duration;
use worker::{
    console_log, AbortSignal, Bucket, Delay, Env, Headers, MessageBatch, MessageExt, Method,
    QueueRetryOptionsBuilder, Request, RequestInit, RequestRedirect, Url,
};

use super::audio::{self, Stored};
use super::ledger::{self, Acquired, CallbackReply, Claimed, Command, KeyTraffic, Notify};
use super::source::{Chunks, SourceError};
use super::{storage, CoverCache};
use crate::cost::{self, Phase};
use crate::{now_ms, upstream};

const ASSET_ATTEMPTS: u32 = 3;
/// How many copy or asset messages of one batch run together. Workers lets an invocation wait on
/// six connections at once. A copy's retained read stops counting when its headers arrive, so
/// each copy holds one, its write.
const COPY_BATCH_CONCURRENCY: usize = 6;
const PDF: &str = "application/pdf";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Task {
    Track {
        job: String,
        track: usize,
    },
    /// A track to serve from retained audio when it can be, otherwise to pass to the transfer
    /// queue. A transfer also sends one after it stored the audio, to write the job copy
    /// without holding the transfer slot.
    Copy {
        job: String,
        track: usize,
    },
    /// A live job's track: retained audio is checked first, and otherwise the transfer starts
    /// here, in the slot reserved for live tracks.
    Live {
        job: String,
        track: usize,
    },
    Assets {
        job: String,
    },
    Callback {
        job: String,
    },
    Cleanup {
        job: String,
    },
}

impl Task {
    /// The message that starts a track. Live jobs have their own queue.
    pub(super) fn track(live: bool, job: &str, track: usize) -> Self {
        let job = job.to_owned();
        if live {
            Self::Live { job, track }
        } else {
            Self::Track { job, track }
        }
    }

    /// How the copy queue takes a new job's task: a track is tried against retained audio first.
    pub(super) fn for_copy_queue(self) -> Self {
        match self {
            Self::Track { job, track } => Self::Copy { job, track },
            other => other,
        }
    }
}

enum Next {
    Ack,
    Retry(u32),
}

pub(crate) async fn consume(batch: MessageBatch<Task>, env: &Env) {
    let messages = match batch.messages() {
        Ok(messages) => messages,
        Err(_) => {
            console_log!("{}", json!({"event": "job_message_invalid"}));
            // Let the queue's delivery limit route unreadable messages to the DLQ.
            batch.retry_all_with_options(
                &QueueRetryOptionsBuilder::new()
                    .with_delay_seconds(30)
                    .build(),
            );
            return;
        }
    };
    let concurrency = batch_concurrency(messages.iter().map(|message| message.body()));
    // The copy queue's batches are not transfer batches; the load test counts only the latter.
    #[cfg(feature = "load-fixtures")]
    if concurrency == 1 {
        console_log!(
            "{}",
            json!({"event": "load_queue_batch", "batch_size": messages.len()})
        );
    }
    stream::iter(messages)
        .for_each_concurrent(concurrency, |message| async move {
            match handle(env, message.body(), message.attempts()).await {
                Next::Ack => message.ack(),
                Next::Retry(delay) => message.retry_with_options(
                    &QueueRetryOptionsBuilder::new()
                        .with_delay_seconds(delay)
                        .build(),
                ),
            }
        })
        .await;
}

/// How many messages of one batch run at once. A batch made only of copy and asset messages
/// moves bytes inside R2 or hands a track on, so its messages overlap instead of waiting for
/// each other: the platform starts extra consumers slowly, which left a job of retained tracks
/// copying one track at a time. Any other batch, including every transfer batch, runs its
/// messages one by one.
fn batch_concurrency<'a>(tasks: impl IntoIterator<Item = &'a Task>) -> usize {
    let mut tasks = tasks.into_iter().peekable();
    let light = tasks.peek().is_some()
        && tasks.all(|task| matches!(task, Task::Copy { .. } | Task::Assets { .. }));
    if light {
        COPY_BATCH_CONCURRENCY
    } else {
        1
    }
}

async fn handle(env: &Env, task: &Task, attempts: u32) -> Next {
    match task {
        Task::Track { job, track } => {
            run_track(env, job, *track, attempts, None, R2Usage::default(), false).await
        }
        Task::Copy { job, track } => run_copy(env, job, *track, attempts, false).await,
        Task::Live { job, track } => run_copy(env, job, *track, attempts, true).await,
        Task::Assets { job } => run_assets(env, job, attempts).await,
        Task::Callback { job } => deliver_callback(env, job).await,
        Task::Cleanup { job } => cleanup(env, job).await,
    }
}

/// Serve a track from retained audio without waiting for a transfer, or pass it on. A live
/// track is transferred right here instead.
async fn run_copy(env: &Env, id: &str, index: usize, attempts: u32, live: bool) -> Next {
    let job: Option<Job> = match ledger::call(
        env,
        &Command::Get {
            id: id.to_owned(),
            key_sha256: None,
        },
    )
    .await
    {
        Ok(job) => job,
        Err(_) => return Next::Retry(30),
    };
    let Some(job) = job else {
        return Next::Ack;
    };
    // A finished or missing track needs no queue hop; the transfer queue never has to see it.
    match job.tracks.get(index) {
        Some(task) if !task.state.terminal() => {}
        _ => return Next::Ack,
    }
    let mut usage = R2Usage::default();
    let retained = audio::retained(env, &job, index, &mut usage).await;
    if retained.is_some() {
        // The read that found the audio counts toward the job's daily operations.
        return run_track(env, id, index, attempts, retained, usage, live).await;
    }
    if live {
        return run_track(env, id, index, attempts, None, usage, true).await;
    }
    crate::cost::r2(usage);
    // The transfer queue also decides what to do with a finished or cancelled job's track.
    let task = Task::Track {
        job: id.to_owned(),
        track: index,
    };
    match super::send_to_transfers(env, task).await {
        Ok(()) => Next::Ack,
        Err(_) => Next::Retry(10),
    }
}

/// Run tasks outside a queue, each as its first delivery, as many at once as a queue batch of
/// them would. Returns those a queue should retry and after how many seconds.
pub(super) async fn run_now(env: &Env, tasks: Vec<Task>) -> Vec<(Task, u32)> {
    let concurrency = batch_concurrency(&tasks);
    stream::iter(tasks)
        .map(|task| async move {
            match handle(env, &task, 1).await {
                Next::Ack => None,
                Next::Retry(delay) => Some((task, delay)),
            }
        })
        .buffer_unordered(concurrency)
        .filter_map(|retry| async move { retry })
        .collect()
        .await
}

/// A live track polls for its lease every second this many times, then backs off like any other.
const LIVE_FAST_RETRIES: u32 = 30;
/// A live track told to wait this many seconds or fewer for the start interval polls the ledger
/// in place, every `LIVE_START_POLL_MS`, for up to `LIVE_START_WAIT_MS` before it goes back
/// through the queue.
const LIVE_START_WAIT_MAX_S: u32 = 2;
const LIVE_START_POLL_MS: u64 = 250;
const LIVE_START_WAIT_MS: u64 = 2_500;

async fn run_track(
    env: &Env,
    id: &str,
    index: usize,
    attempts: u32,
    retained: Option<audio::Retained>,
    mut usage: R2Usage,
    live: bool,
) -> Next {
    let delivery_started = now_ms();
    let copy = retained.is_some();
    let acquire = || async {
        let acquired: Result<Acquired, _> = ledger::call(
            env,
            &Command::Acquire {
                id: id.to_owned(),
                track: index,
                max_concurrency: upstream::max_concurrency(env),
                copy,
            },
        )
        .await;
        acquired
    };
    let Ok(mut acquired) = acquire().await else {
        return Next::Retry(30);
    };
    // Going back through the queue turns a short wait for the start interval into a few
    // seconds, so a live track waits for it here instead.
    if live && !copy {
        let deadline = delivery_started + LIVE_START_WAIT_MS;
        while !acquired.skip
            && acquired
                .retry_after
                .is_some_and(|seconds| seconds <= LIVE_START_WAIT_MAX_S)
            && now_ms() < deadline
        {
            Delay::from(Duration::from_millis(LIVE_START_POLL_MS)).await;
            let Ok(next) = acquire().await else {
                return Next::Retry(30);
            };
            acquired = next;
        }
    }
    if acquired.notify {
        enqueue_callback(env, id).await;
    }
    if acquired.skip {
        return Next::Ack;
    }
    if let Some(delay) = acquired.retry_after {
        #[cfg(feature = "load-fixtures")]
        console_log!(
            "{}",
            json!({"event": "load_queue_backpressure", "retry_after_s": delay})
        );
        return Next::Retry(delay);
    }
    let (Some(token), Some(job)) = (acquired.token, acquired.job) else {
        // Queue redelivery exhaustion is handled by the transport DLQ and the job sweep.
        let backoff = if live && attempts <= LIVE_FAST_RETRIES {
            1
        } else {
            attempts.saturating_mul(2).clamp(2, 60)
        };
        return Next::Retry(backoff);
    };
    let Some(task) = job.tracks.get(index) else {
        return Next::Ack;
    };
    let started = now_ms();
    let acquire_ms = started.saturating_sub(delivery_started);
    let (result, activity) = cost::measure(audio::store_track(
        env,
        &job,
        index,
        token,
        acquired.recover_only,
        acquired.handed_off,
        retained,
        &mut usage,
    ))
    .await;
    let key_traffic = KeyTraffic::from_job(&job, started, activity.traffic);
    crate::cost::r2(usage);
    let (outcome, bytes, error, resumed) = match result {
        Ok(Stored::File(file, resumed)) => {
            let bytes = file.bytes;
            (Some(Outcome::Stored(file)), bytes, None, resumed)
        }
        // The copy queue completes the track; this delivery only records what it used.
        Ok(Stored::HandedOff(bytes)) => (None, bytes, None, false),
        Err(error) => (
            Some(Outcome::Failed {
                error: error.code.to_owned(),
                retryable: error.retryable,
                // Back off further through a longer ledger outage.
                retry_delay: track_retry_delay(
                    task.attempts + task.ledger_retries,
                    worker::js_sys::Math::random(),
                    error.retry_after,
                ),
                restriction: error.restriction,
            }),
            0,
            Some(error.code),
            false,
        ),
    };
    let stored_ms = now_ms().saturating_sub(started);
    let mut phases = activity.phases;
    phases.add(Phase::Acquire, acquire_ms);
    let handed_on = outcome.is_none();
    let (next, complete_ms) = match outcome {
        Some(outcome) => finish_track(env, id, index, token, outcome, usage, key_traffic).await,
        None => (record_usage(env, usage, key_traffic).await, 0),
    };
    if !handed_on {
        phases.add(Phase::Complete, complete_ms);
    }
    let wall_ms = now_ms().saturating_sub(delivery_started);
    console_log!(
        "{}",
        json!({
            "event": "job_track",
            "key": job.key,
            "credential_id": super::job_credential_id(&job.key_sha256),
            "job": job.id,
            "track": index,
            "ms": stored_ms,
            "wall_ms": wall_ms,
            "phase_ms": phases.fields(),
            "bytes": bytes,
            "error": error,
            "resumed": resumed,
            "cache_copy": copy,
            "queue": if copy { "copy" } else { "transfer" },
            // A fill passed its job copy to the copy queue, or this is that copy.
            "handed_off": handed_on || acquired.handed_off,
        })
    );
    let outcome = match (error, handed_on) {
        (Some(error), _) => error,
        (None, true) => "handed_off",
        (None, false) => "stored",
    };
    cost::write_track_phases(env, outcome, wall_ms, bytes, &phases);
    next
}

/// Record a delivery's R2 operations and key traffic when another delivery completes its
/// track. Losing them only understates a counter, so a failure never repeats the delivery.
async fn record_usage(env: &Env, usage: R2Usage, key_traffic: Option<KeyTraffic>) -> Next {
    let recorded: Result<serde_json::Value, _> =
        ledger::call(env, &Command::Usage { usage, key_traffic }).await;
    if recorded.is_err() {
        console_log!("{}", json!({"event": "job_usage_record_failed"}));
    }
    Next::Ack
}

async fn finish_track(
    env: &Env,
    id: &str,
    index: usize,
    token: u64,
    outcome: Outcome,
    usage: R2Usage,
    key_traffic: Option<KeyTraffic>,
) -> (Next, u64) {
    let retry_delay = match &outcome {
        Outcome::Failed { retry_delay, .. } => *retry_delay,
        Outcome::Stored(_) => 0,
    };
    let started = now_ms();
    let completion: Result<catalog_core::jobs::Completion, _> = ledger::call(
        env,
        &Command::Complete {
            id: id.to_owned(),
            track: index,
            token,
            outcome,
            usage,
            key_traffic,
        },
    )
    .await;
    let complete_ms = now_ms().saturating_sub(started);
    let completion = match completion {
        Ok(completion) => completion,
        // The lease expires and the redelivered message runs the track again.
        Err(_) => return (Next::Retry(60), complete_ms),
    };
    if completion.notify {
        enqueue_callback(env, id).await;
    }
    let next = if completion.retry {
        Next::Retry(retry_delay)
    } else {
        Next::Ack
    };
    (next, complete_ms)
}

pub(super) async fn enqueue_callback(env: &Env, id: &str) {
    let sent = match env.queue("JOBS") {
        Ok(queue) => queue
            .send(Task::Callback { job: id.to_owned() })
            .await
            .is_ok(),
        Err(_) => false,
    };
    if !sent {
        console_log!(
            "{}",
            json!({"event": "job_callback_enqueue_failed", "job": id})
        );
    }
}

async fn cleanup(env: &Env, id: &str) -> Next {
    if !catalog_core::jobs::valid_job_id(id) {
        return Next::Ack;
    }
    let pending = Command::CleanupPending { id: id.to_owned() };
    match ledger::call::<bool>(env, &pending).await {
        Ok(false) => return Next::Ack,
        Err(_) => return Next::Retry(60),
        Ok(true) => {}
    }
    let Ok(bucket) = env.bucket("DOWNLOADS") else {
        return Next::Retry(60);
    };
    let started_at = now_ms();
    let mut usage = R2Usage::default();
    let result = storage::delete_job_objects(&bucket, id, &mut usage).await;
    cost::r2(usage);
    let _ = ledger::call::<serde_json::Value>(
        env,
        &Command::Usage {
            usage,
            key_traffic: None,
        },
    )
    .await;
    let complete = Command::CleanupComplete {
        id: id.to_owned(),
        started_at,
    };
    if result.is_err() || ledger::call::<()>(env, &complete).await.is_err() {
        return Next::Retry(60);
    }
    Next::Ack
}

async fn run_assets(env: &Env, id: &str, attempts: u32) -> Next {
    let job: Option<catalog_core::jobs::Job> = match ledger::call(
        env,
        &Command::Get {
            id: id.to_owned(),
            key_sha256: None,
        },
    )
    .await
    {
        Ok(job) => job,
        Err(_) => return Next::Retry(30),
    };
    let Some(job) = job else {
        return Next::Ack;
    };
    if job.assets.iter().all(|asset| asset.state.terminal()) {
        return Next::Ack;
    }
    let Ok(bucket) = env.bucket("DOWNLOADS") else {
        return Next::Retry(60);
    };
    let mut usage = R2Usage::default();
    let started = now_ms();
    let ((results, retry), activity) = cost::measure(async {
        let mut results = Vec::with_capacity(job.assets.len());
        let mut retry = None;
        for asset in &job.assets {
            if asset.state.terminal() {
                results.push(Err("already_recorded".to_owned()));
                continue;
            }
            let key = object_key(job.output_id(), &asset.name);
            let content_type = match asset.kind {
                AssetKind::Cover => "image/jpeg",
                AssetKind::Booklet => PDF,
            };
            let result = match (storage::ensure_job_can_write(env, &job).await, asset.kind) {
                (Err(error), _) => Err(error),
                (Ok(()), AssetKind::Cover) => {
                    let body = fetch_job_cover(
                        env,
                        &asset.source,
                        &mut CoverCache::new(env, &bucket, id, None, &mut usage),
                        id,
                    )
                    .await;
                    match body {
                        Ok(body) => {
                            storage::upload_asset(
                                env,
                                &job,
                                &bucket,
                                &key,
                                content_type,
                                body,
                                &mut usage,
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    }
                }
                (Ok(()), AssetKind::Booklet) => {
                    store_booklet(env, &job, &bucket, &key, &asset.source, &mut usage).await
                }
            };
            if let Err(error) = &result {
                if error.code == "job_cancelled" {
                    break;
                }
                if error.retryable {
                    retry = Some(retry.unwrap_or(0u32).max(error.retry_after));
                }
            }
            results.push(
                result
                    .map(|bytes| StoredFile {
                        name: asset.name.clone(),
                        bytes,
                        content_type: content_type.to_owned(),
                        format_id: None,
                    })
                    .map_err(|error| error.code.to_owned()),
            );
        }
        (results, retry)
    })
    .await;
    let key_traffic = KeyTraffic::from_job(&job, started, activity.traffic);
    crate::cost::r2(usage);
    if let Some(retry_after) =
        retry.filter(|_| job.max_retries.is_none() && attempts < ASSET_ATTEMPTS)
    {
        // Stored objects are overwritten on the next attempt; nothing is recorded yet.
        let _ =
            ledger::call::<serde_json::Value>(env, &Command::Usage { usage, key_traffic }).await;
        return Next::Retry(track_retry_delay(
            attempts,
            worker::js_sys::Math::random(),
            retry_after,
        ));
    }
    match ledger::call::<Notify>(
        env,
        &Command::Assets {
            id: id.to_owned(),
            retry_started_at: job.retry_started_at,
            results,
            usage,
            key_traffic,
        },
    )
    .await
    {
        Ok(Notify { notify }) => {
            if notify {
                enqueue_callback(env, id).await;
            }
            Next::Ack
        }
        Err(_) => Next::Retry(30),
    }
}

async fn store_booklet(
    env: &Env,
    job: &Job,
    bucket: &Bucket,
    job_key: &str,
    url: &str,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    let cache_key = format!("cache/booklets/v1/{}", hex(&Sha256::digest(url.as_bytes())));
    if let Some(body) = read_booklet(bucket, &cache_key, usage).await {
        cost::cache(true);
        return storage::upload_asset(env, job, bucket, job_key, PDF, body, usage).await;
    }

    cost::cache(false);
    let bytes = storage::upload_asset(
        env,
        job,
        bucket,
        job_key,
        PDF,
        fetch_public(env, url).await?,
        usage,
    )
    .await?;
    // Keep the downloadable job output at its original key. A cache copy is best effort.
    if let Some(body) = read_booklet(bucket, job_key, usage).await {
        let _ = storage::upload_asset(env, job, bucket, &cache_key, PDF, body, usage).await;
    }
    Ok(bytes)
}

async fn read_booklet(bucket: &Bucket, key: &str, usage: &mut R2Usage) -> Option<Chunks> {
    usage.class_b += 1;
    let object = bucket.get(key).execute().await.ok()??;
    let body = object.body()?.stream().ok()?;
    Some(
        body.map(|chunk| chunk.map_err(|_| SourceError::retryable("storage_error")))
            .boxed_local(),
    )
}

async fn fetch_job_cover(
    env: &Env,
    raw: &str,
    cache: &mut CoverCache<'_>,
    job: &str,
) -> Result<super::source::Chunks, SourceError> {
    if let Ok(url) = Url::parse(raw) {
        if url.scheme() == "https" {
            if let Some(picture) = cache.picture(&url).await {
                return Ok(stream::once(async { Ok(picture.data) }).boxed_local());
            }
            console_log!(
                "{}",
                json!({
                    "event": "job_cover", "job": job, "track": null,
                    "outcome": "asset_fallback", "cdn_fetches": 1,
                })
            );
        }
    }
    fetch_public(env, raw).await
}

/// Stream a public cover or booklet from the store's image CDN.
async fn fetch_public(env: &Env, url: &str) -> Result<super::source::Chunks, SourceError> {
    if !url.starts_with("https://") {
        return Err(SourceError::fatal("asset_url_invalid"));
    }
    let mut init = RequestInit::new();
    init.with_redirect(RequestRedirect::Follow);
    let request =
        Request::new_with_init(url, &init).map_err(|_| SourceError::fatal("asset_url_invalid"))?;
    let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(120_000));
    upstream::permit(env)
        .await
        .map_err(SourceError::from_upstream)?;
    crate::cost::upstream();
    let response = crate::outbound::send(request, &signal)
        .await
        .map_err(|_| SourceError::retryable("asset_fetch_failed"))?;
    upstream::observe(env, &response)
        .await
        .map_err(SourceError::from_upstream)?;
    match response.status_code() {
        200 => {}
        404 | 410 => return Err(SourceError::fatal("asset_not_found")),
        _ => return Err(SourceError::retryable("asset_fetch_failed")),
    }
    // An aborted read must fail the upload, never commit a truncated object.
    let stream = crate::download::whole_body(&response)
        .ok_or_else(|| SourceError::retryable("asset_fetch_failed"))?;
    Ok(stream
        .map(|chunk| chunk.map_err(|_| SourceError::retryable("asset_fetch_failed")))
        .boxed_local())
}

async fn deliver_callback(env: &Env, id: &str) -> Next {
    // Claim the attempt first so duplicate deliveries never both send.
    let claimed: Claimed =
        match ledger::call(env, &Command::ClaimCallback { id: id.to_owned() }).await {
            Ok(claimed) => claimed,
            Err(_) => return Next::Retry(60),
        };
    let (Some(job), Some(token)) = (claimed.job, claimed.token) else {
        return match claimed.retry_after {
            Some(delay) => Next::Retry(delay),
            None => Next::Ack,
        };
    };
    let policies = env
        .secret("KEY_POLICIES")
        .ok()
        .map(|value| value.to_string());
    let policy = Policies::parse(policies.as_deref()).map(|policies| policies.policy(&job.key));
    let url = job.callback_url.clone().unwrap_or_default();
    // Allowlist, signing key and the creating credential are re-checked at send time, so
    // removing a URL, or revoking or replacing the key, stops its callbacks.
    let active = match crate::credential_active(env, &job.key, &job.key_sha256).await {
        Ok(active) => active,
        Err(_) => return Next::Retry(60),
    };
    let status = match policy
        .as_ref()
        .ok()
        .filter(|_| active)
        .and_then(|policy| policy.callback_key(&url))
    {
        None => Some(403),
        Some(signing_key) => {
            let rotated = match crate::keys::registry::callback_keys(env, &job.key).await {
                Ok(keys) => keys,
                Err(_) => return Next::Retry(60),
            };
            let now = now_ms();
            let sent_at = now / 1_000;
            let body = json!({
                "event": "job.finished",
                "job": job.summary(),
                "sent_at": sent_at,
                "attempt": job.callback.attempts + 1,
            })
            .to_string();
            let service_hash =
                (job.key != catalog_core::jobs::OWNER).then_some(job.key_sha256.as_str());
            let signatures =
                match rotated.filter(|keys| keys.matches_policy(signing_key, service_hash)) {
                    Some(keys) => keys.signatures(body.as_bytes(), now),
                    None => (callback_signature(signing_key, body.as_bytes()), None),
                };
            post_callback(&url, signatures, &body, sent_at).await
        }
    };
    console_log!(
        "{}",
        json!({
            "event": "job_callback",
            "key": job.key,
            "credential_id": super::job_credential_id(&job.key_sha256),
            "job": job.id,
            "status": status,
            "attempt": job.callback.attempts + 1,
        })
    );
    match ledger::call::<CallbackReply>(
        env,
        &Command::Callback {
            id: id.to_owned(),
            token,
            status,
        },
    )
    .await
    {
        Ok(CallbackReply {
            retry_after: Some(delay),
        }) => Next::Retry(delay),
        Ok(_) => Next::Ack,
        Err(_) => Next::Retry(60),
    }
}

async fn post_callback(
    url: &str,
    (signature, next_signature): (String, Option<String>),
    body: &str,
    sent_at: u64,
) -> Option<u16> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/json").ok()?;
    headers.set("X-Signature", &signature).ok()?;
    if let Some(signature) = next_signature {
        headers.set("X-Signature-Next", &signature).ok()?;
    }
    headers
        .set("X-Signature-Timestamp", &sent_at.to_string())
        .ok()?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(body.into()))
        .with_redirect(RequestRedirect::Manual);
    let request = Request::new_with_init(url, &init).ok()?;
    let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(15_000));
    let response = crate::outbound::send(request, &signal).await.ok()?;
    Some(response.status_code())
}

#[cfg(test)]
mod tests {
    use super::{batch_concurrency, Task, COPY_BATCH_CONCURRENCY};

    fn copy(track: usize) -> Task {
        Task::Copy {
            job: "j".into(),
            track,
        }
    }

    #[test]
    fn copy_and_asset_batches_overlap_their_messages() {
        let batch = [copy(0), copy(1), Task::Assets { job: "j".into() }];
        assert_eq!(batch_concurrency(&batch), COPY_BATCH_CONCURRENCY);
    }

    #[test]
    fn a_batch_with_any_transfer_or_callback_message_runs_one_at_a_time() {
        let track = Task::Track {
            job: "j".into(),
            track: 0,
        };
        let callback = Task::Callback { job: "j".into() };
        assert_eq!(batch_concurrency(std::slice::from_ref(&track)), 1);
        assert_eq!(batch_concurrency(&[copy(0), track]), 1);
        assert_eq!(batch_concurrency(&[callback, copy(1)]), 1);
        assert_eq!(batch_concurrency(&[]), 1);
    }

    #[test]
    fn queue_messages_have_a_stable_shape() {
        let track = Task::Track {
            job: "j".into(),
            track: 3,
        };
        let encoded = serde_json::to_value(&track).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"kind": "track", "job": "j", "track": 3})
        );
        assert_eq!(serde_json::from_value::<Task>(encoded).unwrap(), track);
    }
}
