//! Live tracks. While a live job's track transfers, `tee` copies the raw upstream bytes into
//! 1 MiB pieces in R2. `serve` (`GET /v1/jobs/:id/live`) streams those pieces to a player that
//! started before the transfer ended. The total size comes from the manifest and never changes,
//! so the tagged file that the job ends with is not used here.

use std::time::Duration;

use catalog_core::jobs::{
    manifest_key, piece_key, piece_spans, Job, JobKind, Manifest, PartBuffer, PieceSpan, R2Usage,
    TaskState, LIVE_STALL_MS, PIECE_BYTES,
};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::json;
use worker::{console_log, Bucket, Context, Delay, Env, Range, Request, Response, Storage};

use super::consumer::{self, Task};
use super::file_range::FileRange;
use super::ledger::{self, Command};
use super::source::Chunks;
use super::{read, record_usage, serve_job_file};
use crate::{now_ms, ApiError, Caller};

const POLL_MS: u64 = 200;
const JOB_CHECK_MS: u64 = 1_000;

/// Path on a live job's own ledger object that starts its track from an alarm.
pub(super) const START_PATH: &str = "/live/start";
const START_KEY: &str = "live_start";

#[derive(Serialize, Deserialize)]
pub(super) struct Start {
    job: String,
    track: usize,
}

/// Start a live track from an alarm on a ledger object of its own instead of the live queue,
/// whose delivery took up to 5 s. False when that object refused, so the caller queues it.
pub(super) async fn start(env: &Env, job: &str, track: usize) -> bool {
    let start = Start {
        job: job.to_owned(),
        track,
    };
    let started: Result<serde_json::Value, _> =
        ledger::call_at(env, &format!("live:{job}"), START_PATH, &start).await;
    started.is_ok()
}

/// The ledger object's side of [`start`]. An alarm has the queue consumer's time budget, unlike
/// work left running after a response.
pub(super) async fn serve_start(storage: &Storage, mut req: Request) -> worker::Result<Response> {
    let start: Start = req.json().await?;
    storage.put(START_KEY, &start).await?;
    storage.set_alarm(Duration::ZERO).await?;
    Response::from_json(&json!({}))
}

/// Run the track this object was started with. False when it holds none. A track that must wait
/// goes to the live queue, which owns retries; the ledger sweep resends one lost here.
pub(super) async fn run_started(env: &Env, storage: &Storage) -> worker::Result<bool> {
    let Some(start) = storage.get::<Start>(START_KEY).await? else {
        return Ok(false);
    };
    if !consumer::run_live(env, &start.job, start.track).await {
        let task = Task::Live {
            job: start.job.clone(),
            track: start.track,
        };
        if super::send(env, &[task]).await.is_err() {
            console_log!(
                "{}",
                json!({"event": "live_start_requeue_failed", "job": start.job})
            );
        }
    }
    storage.delete(START_KEY).await?;
    Ok(true)
}

/// Copy `body` into live pieces as it is read and pass it on unchanged. `offset` is where
/// `body` starts in the file. Writing pieces is best effort: if R2 refuses one, the transfer
/// carries on and the player's read stalls instead.
pub(super) async fn tee(
    env: &Env,
    bucket: &Bucket,
    job: &Job,
    track: usize,
    body: Chunks,
    manifest: Option<Manifest>,
    offset: u64,
) -> Chunks {
    let Some(manifest) = manifest.filter(|manifest| manifest.size > 0) else {
        console_log!("{}", json!({"event": "live_unsized", "job": job.id}));
        return body;
    };
    let mut usage = R2Usage::default();
    let manifest = serde_json::to_vec(&manifest).unwrap_or_default();
    if !put(bucket, &manifest_key(&job.id, track), manifest, &mut usage).await {
        console_log!(
            "{}",
            json!({"event": "live_manifest_failed", "job": job.id})
        );
        crate::cost::r2(usage);
        return body;
    }
    let tee = Tee {
        env: env.clone(),
        bucket: bucket.clone(),
        job: job.id.clone(),
        track,
        body,
        buffer: Some(PartBuffer::new(PIECE_BYTES as usize)),
        index: offset / PIECE_BYTES,
        opened_at: now_ms(),
        usage,
        writing: true,
    };
    stream::unfold(Some(tee), |state| async move {
        let mut tee = state?;
        match tee.body.next().await {
            Some(Ok(chunk)) => {
                tee.push(&chunk).await;
                Some((Ok(chunk), Some(tee)))
            }
            Some(Err(error)) => {
                tee.flush().await;
                Some((Err(error), None))
            }
            None => {
                tee.finish().await;
                None
            }
        }
    })
    .boxed_local()
}

struct Tee {
    env: Env,
    bucket: Bucket,
    job: String,
    track: usize,
    body: Chunks,
    buffer: Option<PartBuffer>,
    index: u64,
    opened_at: u64,
    usage: R2Usage,
    writing: bool,
}

impl Tee {
    async fn push(&mut self, chunk: &[u8]) {
        let Some(buffer) = self.buffer.as_mut().filter(|_| self.writing) else {
            return;
        };
        for piece in buffer.push(chunk) {
            self.write(piece).await;
        }
    }

    /// The body ended cleanly, so what is buffered is the short last piece.
    async fn finish(&mut self) {
        if let Some(tail) = self.buffer.take().map(PartBuffer::finish) {
            if self.writing && !tail.is_empty() {
                self.write(tail).await;
            }
        }
        self.flush().await;
    }

    async fn write(&mut self, piece: Vec<u8>) {
        let key = piece_key(&self.job, self.track, self.index);
        if !put(&self.bucket, &key, piece, &mut self.usage).await {
            self.writing = false;
            console_log!(
                "{}",
                json!({"event": "live_piece_failed", "job": self.job, "piece": self.index})
            );
            return;
        }
        if self.opened_at != 0 {
            console_log!(
                "{}",
                json!({
                    "event": "live_first_piece", "job": self.job, "piece": self.index,
                    "ms": now_ms().saturating_sub(self.opened_at),
                })
            );
            self.opened_at = 0;
        }
        self.index += 1;
    }

    async fn flush(&mut self) {
        let usage = std::mem::take(&mut self.usage);
        crate::cost::r2(usage);
        let _: Result<serde_json::Value, _> = ledger::call(
            &self.env,
            &Command::Usage {
                usage,
                key_traffic: None,
            },
        )
        .await;
    }
}

async fn put(bucket: &Bucket, key: &str, bytes: Vec<u8>, usage: &mut R2Usage) -> bool {
    usage.class_a += 1;
    usage.bytes_written += bytes.len() as u64;
    bucket.put(key, bytes).execute().await.is_ok()
}

/// What a reader can do with the job right now.
enum Progress {
    Open,
    Done,
    Failed,
}

fn progress(job: &Job) -> Progress {
    match job.tracks.first().map(|track| track.state) {
        _ if job.cancelled => Progress::Failed,
        Some(TaskState::Failed) | None => Progress::Failed,
        Some(TaskState::Done) => Progress::Done,
        Some(TaskState::Queued | TaskState::Running) => Progress::Open,
    }
}

struct Reader {
    env: Env,
    bucket: Bucket,
    job: Job,
    key_sha256: String,
    usage: R2Usage,
    checked_at: u64,
}

impl Reader {
    async fn refresh(&mut self) -> Result<(), ApiError> {
        let job: Option<Job> = ledger::call(
            &self.env,
            &Command::Get {
                id: self.job.id.clone(),
                key_sha256: Some(self.key_sha256.clone()),
            },
        )
        .await?;
        self.job = job.ok_or(ApiError::LIVE_FAILED)?;
        self.checked_at = now_ms();
        Ok(())
    }

    async fn manifest(&mut self) -> Result<Option<Manifest>, ApiError> {
        self.usage.class_b += 1;
        let object = self
            .bucket
            .get(manifest_key(&self.job.id, 0))
            .execute()
            .await
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        let Some(body) = object.as_ref().and_then(|object| object.body()) else {
            return Ok(None);
        };
        let bytes = body
            .bytes()
            .await
            .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
        Ok(Manifest::parse(&bytes))
    }

    /// Wait for the manifest. `None` means the track finished without live pieces, for
    /// example because retained audio served it.
    async fn wait_for_manifest(&mut self) -> Result<Option<Manifest>, ApiError> {
        let started = now_ms();
        loop {
            if let Some(manifest) = self.manifest().await? {
                return Ok(Some(manifest));
            }
            match progress(&self.job) {
                Progress::Failed => return Err(ApiError::LIVE_FAILED),
                Progress::Done => return Ok(None),
                Progress::Open => {}
            }
            if now_ms().saturating_sub(started) >= LIVE_STALL_MS {
                return Err(stalled());
            }
            Delay::from(Duration::from_millis(POLL_MS)).await;
            if now_ms().saturating_sub(self.checked_at) >= JOB_CHECK_MS {
                self.refresh().await?;
            }
        }
    }

    /// One piece, or the part of it a range covers. Waits while the transfer is still writing.
    async fn piece(&mut self, span: &PieceSpan, since: &mut u64) -> Result<Vec<u8>, ApiError> {
        let key = piece_key(&self.job.id, 0, span.index);
        loop {
            self.usage.class_b += 1;
            let mut get = self.bucket.get(&key);
            if let Some(within) = &span.within {
                get = get.range(Range::OffsetWithLength {
                    offset: within.start,
                    length: within.end - within.start,
                });
            }
            let object = get
                .execute()
                .await
                .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
            if let Some(body) = object.as_ref().and_then(|object| object.body()) {
                let bytes = body
                    .bytes()
                    .await
                    .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
                *since = now_ms();
                return Ok(bytes);
            }
            match progress(&self.job) {
                // Every piece was written before the track finished, so a gap now is final.
                Progress::Failed | Progress::Done => return Err(ApiError::LIVE_FAILED),
                Progress::Open => {}
            }
            if now_ms().saturating_sub(*since) >= LIVE_STALL_MS {
                return Err(stalled());
            }
            Delay::from(Duration::from_millis(POLL_MS)).await;
            if now_ms().saturating_sub(self.checked_at) >= JOB_CHECK_MS {
                self.refresh().await?;
            }
        }
    }
}

fn stalled() -> ApiError {
    ApiError::LIVE_STALLED.with_retry_after(1)
}

pub(crate) async fn serve(
    req: &Request,
    env: &Env,
    ctx: &Context,
    id: &str,
    caller: &Caller,
) -> Result<Response, ApiError> {
    let job = read(env, id, caller).await?;
    let finished = matches!(progress(&job), Progress::Done);
    if job.tracks.len() != 1 || job.kind() != JobKind::Track || !(job.is_live() || finished) {
        return Err(ApiError::NOT_FOUND);
    }
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| ApiError::STORAGE_UNAVAILABLE)?;
    let mut reader = Reader {
        env: env.clone(),
        bucket,
        job,
        key_sha256: caller.key_sha256(),
        usage: R2Usage::default(),
        checked_at: now_ms(),
    };
    let manifest = match reader.wait_for_manifest().await {
        Ok(Some(manifest)) => manifest,
        Ok(None) => {
            record(env, ctx, &mut reader.usage);
            let name = reader.job.tracks[0]
                .file
                .as_ref()
                .map(|file| file.name.clone());
            let name = name.ok_or(ApiError::LIVE_FAILED)?;
            return serve_job_file(req, env, ctx, &reader.job, &name).await;
        }
        Err(error) => {
            record(env, ctx, &mut reader.usage);
            return Err(error);
        }
    };
    let size = manifest.size;
    let range = req
        .headers()
        .get("Range")
        .ok()
        .flatten()
        .as_deref()
        .and_then(FileRange::parse);
    let partial = range.is_some();
    let bytes = match range.map_or(Ok(0..size), |range| range.resolve(size)) {
        Ok(bytes) => bytes,
        Err(()) => {
            record(env, ctx, &mut reader.usage);
            return Err(ApiError::range_not_satisfiable(
                size,
                format!("\"{}\"", reader.job.id),
                httpdate::fmt_http_date(
                    std::time::UNIX_EPOCH + Duration::from_millis(reader.job.created_at),
                ),
            ));
        }
    };
    let mut spans = piece_spans(bytes.clone(), size)
        .collect::<Vec<_>>()
        .into_iter();
    let mut since = now_ms();
    // The first piece is read before any header is sent, so a track that never starts
    // can still answer 503.
    let first = match spans.next() {
        Some(span) => reader.piece(&span, &mut since).await,
        None => Ok(Vec::new()),
    };
    let first = match first {
        Ok(first) => first,
        Err(error) => {
            record(env, ctx, &mut reader.usage);
            return Err(error);
        }
    };
    record(env, ctx, &mut reader.usage);
    let length = bytes.end - bytes.start;
    let body = stream::unfold(
        Some((reader, spans, Some(first), since)),
        |state| async move {
            let (mut reader, mut spans, first, mut since) = state?;
            let next = match first {
                Some(first) => Ok(first),
                None => match spans.next() {
                    Some(span) => reader.piece(&span, &mut since).await,
                    None => {
                        flush(&mut reader).await;
                        return None;
                    }
                },
            };
            match next {
                Ok(piece) => Some((Ok(piece), Some((reader, spans, None, since)))),
                Err(error) => {
                    flush(&mut reader).await;
                    let error = worker::Error::RustError(error.code().to_owned());
                    Some((Err(error), None))
                }
            }
        },
    );
    let mut response = Response::from_stream(body).map_err(|_| ApiError::INTERNAL)?;
    if partial {
        response = response.with_status(206);
    }
    let headers = response.headers_mut();
    let set = |name, value: &str| headers.set(name, value).map_err(|_| ApiError::INTERNAL);
    set("Accept-Ranges", "bytes")?;
    set("Content-Type", &manifest.content_type)?;
    set("Content-Length", &length.to_string())?;
    if partial {
        set(
            "Content-Range",
            &format!("bytes {}-{}/{size}", bytes.start, bytes.end - 1),
        )?;
    }
    crate::cost::file_bytes(length);
    Ok(response)
}

/// Count what this request read, in the day's totals and in this invocation's activity.
fn record(env: &Env, ctx: &Context, usage: &mut R2Usage) {
    let usage = std::mem::take(usage);
    crate::cost::r2(usage);
    record_usage(env, ctx, usage);
}

async fn flush(reader: &mut Reader) {
    let usage = std::mem::take(&mut reader.usage);
    let _: Result<serde_json::Value, _> = ledger::call(
        &reader.env,
        &Command::Usage {
            usage,
            key_traffic: None,
        },
    )
    .await;
}
