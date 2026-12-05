//! Queue consumer: one message per track, one for the cover/booklets, one per callback delivery.

use catalog_core::jobs::{
    callback_signature, object_key, AssetKind, Outcome, Policies, R2Usage, StoredFile,
    UploadCheckpoint,
};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{
    console_log, AbortSignal, Bucket, Env, Fetch, Headers, Message, MessageBatch, MessageExt,
    Method, QueueRetryOptionsBuilder, Request, RequestInit, RequestRedirect, Url,
};

use super::ledger::{self, Acquired, CallbackReply, Checkpointed, Claimed, Command, Notify};
use super::source::{Chunks, SourceError, TaggedSource, TrackRequest, TrackSource};
use super::{storage, CoverCache};
use crate::now_ms;

const ASSET_ATTEMPTS: u32 = 3;
const PDF: &str = "application/pdf";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Task {
    Track { job: String, track: usize },
    Assets { job: String },
    Callback { job: String },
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
    for message in messages {
        match handle(&message, env).await {
            Next::Ack => message.ack(),
            Next::Retry(delay) => message.retry_with_options(
                &QueueRetryOptionsBuilder::new()
                    .with_delay_seconds(delay)
                    .build(),
            ),
        }
    }
}

async fn handle(message: &Message<Task>, env: &Env) -> Next {
    let attempts = message.attempts();
    match message.body() {
        Task::Track { job, track } => run_track(env, &TaggedSource, job, *track, attempts).await,
        Task::Assets { job } => run_assets(env, job, attempts).await,
        Task::Callback { job } => deliver_callback(env, job).await,
    }
}

pub(crate) fn max_concurrency(env: &Env) -> u32 {
    env.var("QOBUZ_MAX_CONCURRENCY")
        .ok()
        .and_then(|value| value.to_string().trim().parse().ok())
        .unwrap_or(4u32)
        .clamp(1, 16)
}

async fn run_track(
    env: &Env,
    source: &impl TrackSource,
    id: &str,
    index: usize,
    attempts: u32,
) -> Next {
    let acquired: Acquired = match ledger::call(
        env,
        &Command::Acquire {
            id: id.to_owned(),
            track: index,
            max_concurrency: max_concurrency(env),
        },
    )
    .await
    {
        Ok(acquired) => acquired,
        Err(_) => return Next::Retry(30),
    };
    if acquired.skip {
        return Next::Ack;
    }
    if let Some(delay) = acquired.retry_after {
        return Next::Retry(delay);
    }
    let (Some(token), Some(job)) = (acquired.token, acquired.job) else {
        // Wait for a slot, backing off as the wait grows.
        return Next::Retry(attempts.saturating_mul(10).clamp(10, 300));
    };
    let Some(task) = job.tracks.get(index) else {
        return Next::Ack;
    };
    let started = now_ms();
    let mut usage = R2Usage::default();
    let mut resumed = false;
    let result = async {
        let bucket = env
            .bucket("DOWNLOADS")
            .map_err(|_| SourceError::retryable("storage_unavailable"))?;
        if let Some(upload) = &task.upload {
            usage.class_b += 1;
            let object = bucket
                .head(object_key(&job.id, &upload.file.name))
                .await
                .map_err(|_| SourceError::retryable("storage_error"))?;
            if object.is_some_and(|object| upload.matches(object.size(), &object.etag())) {
                resumed = true;
                return Ok(upload.file.clone());
            }
        }
        let track = source
            .open(
                env,
                TrackRequest {
                    track_id: &task.track_id,
                    quality: job.quality,
                },
                &mut CoverCache::new(env, &bucket, &job.id, Some(index), &mut usage),
            )
            .await?;
        // A previous upload may still complete after losing its lease. A replacement gets
        // a different key, so late completion cannot overwrite the replacement's bytes.
        let stem = match task.upload {
            Some(_) => format!("{}-{token}", task.stem),
            None => task.stem.clone(),
        };
        let name = format!("{stem}.{}", track.format.extension());
        let content_type = track.format.mime();
        let mut file = StoredFile {
            name,
            bytes: 0,
            content_type: content_type.to_owned(),
            format_id: Some(track.format_id),
        };
        let key = object_key(&job.id, &file.name);
        file.bytes = storage::upload_with_checkpoint(
            &bucket,
            &key,
            content_type,
            track.body,
            &mut usage,
            async |bytes, etag| {
                let mut file = file.clone();
                file.bytes = bytes;
                let result = ledger::call::<Checkpointed>(
                    env,
                    &Command::Checkpoint {
                        id: id.to_owned(),
                        track: index,
                        token,
                        upload: UploadCheckpoint { file, etag },
                    },
                )
                .await
                .map_err(|_| SourceError::retryable("job_ledger_unavailable"))?;
                if !result.saved {
                    return Err(SourceError::retryable("transfer_lease_lost"));
                }
                Ok(())
            },
        )
        .await?;
        Ok::<_, SourceError>(file)
    }
    .await;
    crate::cost::r2(usage);
    let (outcome, bytes, error) = match result {
        Ok(file) => {
            let bytes = file.bytes;
            (Outcome::Stored(file), bytes, None)
        }
        Err(error) => (
            Outcome::Failed {
                error: error.code.to_owned(),
                retryable: error.retryable,
            },
            0,
            Some(error.code),
        ),
    };
    console_log!(
        "{}",
        json!({
            "event": "job_track",
            "key": job.key,
            "job": job.id,
            "track": index,
            "ms": now_ms().saturating_sub(started),
            "bytes": bytes,
            "error": error,
            "resumed": resumed,
        })
    );
    finish_track(env, id, index, token, outcome, usage).await
}

async fn finish_track(
    env: &Env,
    id: &str,
    index: usize,
    token: u64,
    outcome: Outcome,
    usage: R2Usage,
) -> Next {
    let completion: catalog_core::jobs::Completion = match ledger::call(
        env,
        &Command::Complete {
            id: id.to_owned(),
            track: index,
            token,
            outcome,
            usage,
        },
    )
    .await
    {
        Ok(completion) => completion,
        // The lease expires and the redelivered message runs the track again.
        Err(_) => return Next::Retry(60),
    };
    if completion.notify {
        enqueue_callback(env, id).await;
    }
    completion.retry_after.map_or(Next::Ack, Next::Retry)
}

async fn enqueue_callback(env: &Env, id: &str) {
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
    let mut results = Vec::with_capacity(job.assets.len());
    let mut retry = false;
    for asset in &job.assets {
        if asset.state.terminal() {
            results.push(Err("already_recorded".to_owned()));
            continue;
        }
        let key = object_key(&job.id, &asset.name);
        let (result, content_type) = match asset.kind {
            AssetKind::Cover => {
                let content_type = "image/jpeg";
                let body = fetch_job_cover(
                    &asset.source,
                    &mut CoverCache::new(env, &bucket, id, None, &mut usage),
                    id,
                )
                .await;
                let result = match body {
                    Ok(body) => {
                        storage::upload(&bucket, &key, content_type, body, &mut usage).await
                    }
                    Err(error) => Err(error),
                };
                (result, content_type)
            }
            AssetKind::Booklet => (
                store_booklet(&bucket, &key, &asset.source, &mut usage).await,
                PDF,
            ),
        };
        retry |= matches!(&result, Err(error) if error.retryable);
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
    crate::cost::r2(usage);
    if retry && attempts < ASSET_ATTEMPTS {
        // Stored objects are overwritten on the next attempt; nothing is recorded yet.
        let _ = ledger::call::<serde_json::Value>(env, &Command::Usage { usage }).await;
        return Next::Retry(30);
    }
    match ledger::call::<Notify>(
        env,
        &Command::Assets {
            id: id.to_owned(),
            results,
            usage,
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
    bucket: &Bucket,
    job_key: &str,
    url: &str,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    let cache_key = format!("cache/booklets/v1/{:x}", Sha256::digest(url.as_bytes()));
    if let Some(body) = read_booklet(bucket, &cache_key, usage).await {
        return storage::upload(bucket, job_key, PDF, body, usage).await;
    }

    let bytes = storage::upload(bucket, job_key, PDF, fetch_public(url).await?, usage).await?;
    // Keep the downloadable job output at its original key. A cache copy is best effort.
    if let Some(body) = read_booklet(bucket, job_key, usage).await {
        let _ = storage::upload(bucket, &cache_key, PDF, body, usage).await;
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
    fetch_public(raw).await
}

/// Stream a public cover or booklet from the store's image CDN.
async fn fetch_public(url: &str) -> Result<super::source::Chunks, SourceError> {
    if !url.starts_with("https://") {
        return Err(SourceError::fatal("asset_url_invalid"));
    }
    let mut init = RequestInit::new();
    init.with_redirect(RequestRedirect::Follow);
    let request =
        Request::new_with_init(url, &init).map_err(|_| SourceError::fatal("asset_url_invalid"))?;
    let signal = AbortSignal::from(web_sys::AbortSignal::timeout_with_u32(120_000));
    crate::cost::upstream();
    let response = Fetch::Request(request)
        .send_with_signal(&signal)
        .await
        .map_err(|_| SourceError::retryable("asset_fetch_failed"))?;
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
    let sent_at = now_ms() / 1_000;
    // Allowlist, signing key and the creating credential are re-checked at send time, so
    // removing a URL, or revoking or replacing the key, stops its callbacks.
    let active = crate::credential_active(env, &job.key, &job.key_sha256);
    let status = match policy
        .as_ref()
        .ok()
        .filter(|_| active)
        .and_then(|policy| policy.callback_key(&url))
    {
        None => Some(403),
        Some(signing_key) => {
            let body = json!({
                "event": "job.finished",
                "job": job.summary(),
                "sent_at": sent_at,
                "attempt": job.callback.attempts + 1,
            })
            .to_string();
            post_callback(&url, signing_key, &body, sent_at).await
        }
    };
    console_log!(
        "{}",
        json!({"event": "job_callback", "key": job.key, "job": job.id, "status": status, "attempt": job.callback.attempts + 1})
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

async fn post_callback(url: &str, signing_key: &str, body: &str, sent_at: u64) -> Option<u16> {
    let headers = Headers::new();
    headers.set("Content-Type", "application/json").ok()?;
    headers
        .set(
            "X-Signature",
            &callback_signature(signing_key, body.as_bytes()),
        )
        .ok()?;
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
    let response = Fetch::Request(request)
        .send_with_signal(&signal)
        .await
        .ok()?;
    Some(response.status_code())
}

#[cfg(test)]
mod tests {
    use super::Task;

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
