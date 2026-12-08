use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{CreateRequest, JobKind, Plan, Priority, LIVE_JOBS_IN_FLIGHT_LIMIT};

/// A track transfer holds an account slot at most this long; a crashed consumer frees it on expiry.
pub const LEASE_MS: u64 = 20 * 60 * 1_000;
/// Total transfer attempts per track, including lost deliveries that took a lease.
pub const MAX_ATTEMPTS: u32 = 3;
/// Extra track attempts shared by the whole job.
pub const MAX_JOB_RETRIES: u32 = 6;
const TRANSFER_INTERVAL_MS: u64 = 2_000;
/// A live track that is waiting for the start interval keeps background tracks from taking
/// the next start for this long.
const LIVE_HOLD_MS: u64 = 3_000;
/// Transfers live tracks may run at once, in addition to the background cap.
const LIVE_TRANSFERS: usize = 2;
/// Live queues, one transfer consumer each: the platform adds a second consumer to one queue
/// too slowly for a live track to wait on it.
pub const LIVE_LANES: u8 = LIVE_TRANSFERS as u8;
pub const MAX_RETRY_AFTER_SECONDS: u32 = 300;
pub const SESSION_CONFLICT_CODE: &str = "session_conflict";
/// The Worker could not reach this ledger mid-track, for example while a deploy restarts it.
pub const LEDGER_UNAVAILABLE_CODE: &str = "job_ledger_unavailable";
/// Attempts per track that a ledger outage may return to the retry budget.
pub const MAX_LEDGER_RETRIES: u32 = 8;

/// Delay before retrying a failed transfer. A server hint can extend the backoff up to the cap.
pub fn track_retry_delay(attempt: u32, jitter: f64, retry_after: u32) -> u32 {
    let base = 8 << attempt.saturating_sub(1).min(5);
    let delay = base + (f64::from(base) * jitter.clamp(0.0, 1.0) / 2.0) as u32;
    delay.max(retry_after).min(MAX_RETRY_AFTER_SECONDS)
}

/// Identity for both the R2 object and its in-flight lease. IDs are canonical decimal numbers.
pub fn track_cache_key(id: &str, quality: u8) -> Option<String> {
    let id = id.parse::<u64>().ok().filter(|&id| id > 0)?;
    Some(format!("audio/v1/{id}/{quality}"))
}
/// Callback deliveries before giving up.
pub const CALLBACK_ATTEMPTS: u32 = 8;
/// A job still open after this long no longer counts against its key (lost queue messages).
pub const STALE_JOB_MS: u64 = 12 * 60 * 60 * 1_000;
/// An open job with no ledger activity and no live lease for this long gets its messages resent.
pub const REDISPATCH_MS: u64 = 30 * 60 * 1_000;
/// One callback delivery holds its claim this long, so duplicate deliveries do not race.
pub const CALLBACK_CLAIM_MS: u64 = 60 * 1_000;
/// A callback this far past its due time with no attempt gets re-enqueued.
pub const CALLBACK_REDRIVE_MS: u64 = 10 * 60 * 1_000;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    Queued,
    Running,
    Done,
    Failed,
}

impl TaskState {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetKind {
    Cover,
    Booklet,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct StoredFile {
    pub name: String,
    pub bytes: u64,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_id: Option<u8>,
}

/// Custom metadata on a job track copy naming the ETag of the retained object it copies.
pub const SOURCE_ETAG_METADATA: &str = "source-etag";

/// Expected identity persisted before making a complete track object visible in R2.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UploadCheckpoint {
    pub file: StoredFile,
    /// The ETag of the retained object a job copy streams from. Checkpoints written
    /// before job copies became single writes hold the copy's own R2 ETag.
    pub etag: String,
    /// The transfer that stored the retained object passes the copy to the copy queue and
    /// frees its transfer slot. The first copy lease afterwards writes `file` as recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff: bool,
}

impl UploadCheckpoint {
    pub fn matches(&self, size: u64, etag: &str) -> bool {
        self.file.bytes == size && self.etag == etag
    }

    /// Match a stored job object by its own ETag or by its [`SOURCE_ETAG_METADATA`].
    pub fn matches_object(&self, size: u64, etag: &str, source_etag: Option<&str>) -> bool {
        self.matches(size, etag) || source_etag.is_some_and(|source| self.matches(size, source))
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TrackTask {
    pub track_id: String,
    pub disc: u32,
    pub number: u32,
    pub title: Option<String>,
    pub isrc: Option<String>,
    /// File name without extension; the extension follows the format the upstream served.
    pub stem: String,
    pub state: TaskState,
    pub attempts: u32,
    #[serde(default)]
    pub retry_at: u64,
    pub file: Option<StoredFile>,
    pub error: Option<String>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub last_error_code: Option<String>,
    /// The recognized store reason behind the current `track_restricted` error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<String>,
    #[serde(default)]
    pub upload: Option<UploadCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<TransferCheckpoint>,
    /// Attempts returned to the budget because the ledger was unreachable.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ledger_retries: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Where a track is in its transfer, as reported on job status.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrackStage {
    Queued,
    Downloading,
    Tagging,
    Copying,
    Done,
}

impl TrackTask {
    /// The stage and byte counters read from state the ledger already holds. Nothing here
    /// needs a ledger write: a running track's stage follows the checkpoints it saves.
    /// Failed tracks report no stage. `bytes_total` stays unknown until the first part
    /// of a fresh transfer is checkpointed.
    pub fn progress(&self) -> TrackProgress {
        let (stage, bytes_done, bytes_total) = match self.state {
            TaskState::Failed => (None, None, None),
            TaskState::Queued => (Some(TrackStage::Queued), None, None),
            TaskState::Done => {
                let bytes = self.file.as_ref().map(|file| file.bytes);
                (Some(TrackStage::Done), bytes, bytes)
            }
            TaskState::Running => {
                let source = self.transfer.as_ref();
                let complete = source
                    .map(|transfer| transfer.source.bytes)
                    .or_else(|| self.upload.as_ref().map(|upload| upload.file.bytes));
                if self.upload.is_some() {
                    (Some(TrackStage::Copying), complete, complete)
                } else if let Some(transfer) = source {
                    let total = transfer.source.bytes;
                    if transfer.offset() >= total {
                        (Some(TrackStage::Tagging), Some(total), Some(total))
                    } else {
                        (
                            Some(TrackStage::Downloading),
                            Some(transfer.offset()),
                            Some(total),
                        )
                    }
                } else {
                    (Some(TrackStage::Downloading), Some(0), None)
                }
            }
        };
        TrackProgress {
            stage,
            bytes_done,
            bytes_total,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrackProgress {
    pub stage: Option<TrackStage>,
    pub bytes_done: Option<u64>,
    pub bytes_total: Option<u64>,
}

/// Identifies the immutable CDN representation across signed URLs. The URL itself
/// never enters the ledger.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SourceVersion {
    pub bytes: u64,
    pub etag: String,
    pub format_id: u8,
}

/// The temporary R2 upload and contiguous prefix committed by its current or
/// preceding queue delivery. Part numbers are implicit and start at one.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TransferCheckpoint {
    pub generation: u64,
    pub upload_id: String,
    pub source: SourceVersion,
    pub parts: Vec<String>,
}

impl TransferCheckpoint {
    pub fn offset(&self) -> u64 {
        (self.parts.len() as u64 * super::PART_BYTES as u64).min(self.source.bytes)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AssetTask {
    pub kind: AssetKind,
    pub source: String,
    pub name: String,
    pub state: TaskState,
    pub file: Option<StoredFile>,
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CallbackState {
    #[default]
    None,
    Pending,
    Delivered,
    Failed,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Callback {
    pub state: CallbackState,
    pub attempts: u32,
    pub last_status: Option<u16>,
    pub at: Option<u64>,
    /// When the next attempt is due.
    pub next_at: Option<u64>,
    /// A delivery in progress holds the callback until this time.
    pub claimed_until: Option<u64>,
    /// Token of the latest claim; only that delivery may record its result.
    pub claim_token: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Job {
    pub id: String,
    /// Label of the key that created the job (policy and audit trail).
    pub key: String,
    /// SHA-256 (hex) of the exact credential that created the job. Only that credential can
    /// read it, and callbacks stop if it is revoked or replaced.
    #[serde(default)]
    pub key_sha256: String,
    kind: JobKind,
    #[serde(default)]
    pub priority: Priority,
    // Older Workers can still process the job as an album after a rollback.
    #[serde(default)]
    playlist: bool,
    pub catalog_id: String,
    pub quality: u8,
    pub title: Option<String>,
    pub upc: Option<String>,
    pub created_at: u64,
    /// Started time of the current retry. Creation time remains the public job's identity.
    #[serde(default)]
    pub retry_started_at: Option<u64>,
    /// After cancellation, write to a fresh prefix while the old prefix is swept.
    #[serde(default)]
    pub output_id: Option<String>,
    /// Keep a job readable until its newest idempotency record expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_until: Option<u64>,
    /// Last ledger activity; reconciliation resends work for jobs that stall.
    pub touched_at: u64,
    pub finished_at: Option<u64>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub failure_reason: Option<String>,
    pub callback_url: Option<String>,
    pub callback: Callback,
    pub tracks: Vec<TrackTask>,
    pub assets: Vec<AssetTask>,
    #[serde(default)]
    pub retries_used: u32,
    /// Optional shared limit on extra track transfers and automatic callback deliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Queued,
    Running,
    Done,
    Partial,
    Failed,
    Cancelled,
}

impl Job {
    pub fn new(id: String, key: String, request: &CreateRequest, plan: Plan, now: u64) -> Self {
        let mut stems = Vec::with_capacity(plan.tracks.len());
        let tracks = plan
            .tracks
            .into_iter()
            .enumerate()
            .map(|(index, track)| {
                let mut stem = format!("{:02}-{:02}", track.disc, track.number);
                if request.kind == JobKind::Playlist || track.number == 0 || stems.contains(&stem) {
                    stem = format!("track-{:03}", index + 1);
                }
                stems.push(stem.clone());
                TrackTask {
                    track_id: track.track_id,
                    disc: track.disc,
                    number: track.number,
                    title: track.title,
                    isrc: track.isrc,
                    stem,
                    state: TaskState::Queued,
                    attempts: 0,
                    retry_at: 0,
                    file: None,
                    error: None,
                    retry_count: 0,
                    last_error_code: None,
                    restriction: None,
                    upload: None,
                    transfer: None,
                    ledger_retries: 0,
                }
            })
            .collect();
        let mut booklets = 0;
        let assets = plan
            .assets
            .into_iter()
            .map(|(kind, source)| {
                let name = match kind {
                    AssetKind::Cover => "cover.jpg".to_owned(),
                    AssetKind::Booklet => {
                        booklets += 1;
                        format!("booklet-{booklets}.pdf")
                    }
                };
                AssetTask {
                    kind,
                    source,
                    name,
                    state: TaskState::Queued,
                    file: None,
                    error: None,
                }
            })
            .collect();
        Self {
            id,
            key,
            key_sha256: String::new(),
            kind: if request.kind == JobKind::Playlist {
                JobKind::Album
            } else {
                request.kind
            },
            priority: request.priority,
            playlist: request.kind == JobKind::Playlist,
            catalog_id: request.id.clone(),
            quality: request.quality,
            title: plan.title,
            upc: plan.upc,
            created_at: now,
            retry_started_at: None,
            output_id: None,
            replay_until: None,
            touched_at: now,
            finished_at: None,
            cancelled: false,
            failure_reason: None,
            callback_url: request.callback_url.clone(),
            callback: Callback::default(),
            tracks,
            assets,
            retries_used: 0,
            max_retries: request.max_retries,
        }
    }

    pub fn kind(&self) -> JobKind {
        if self.playlist {
            JobKind::Playlist
        } else {
            self.kind
        }
    }

    pub fn is_live(&self) -> bool {
        self.priority == Priority::Live
    }

    pub fn output_id(&self) -> &str {
        self.output_id.as_deref().unwrap_or(&self.id)
    }

    pub fn started_at(&self) -> u64 {
        self.retry_started_at.unwrap_or(self.created_at)
    }

    pub fn is_terminal(&self) -> bool {
        self.tracks.iter().all(|track| track.state.terminal())
            && self.assets.iter().all(|asset| asset.state.terminal())
    }

    pub fn status(&self) -> JobStatus {
        if self.cancelled {
            return JobStatus::Cancelled;
        }
        if !self.is_terminal() {
            let started = self
                .tracks
                .iter()
                .any(|track| track.state != TaskState::Queued || track.attempts > 0);
            return if started {
                JobStatus::Running
            } else {
                JobStatus::Queued
            };
        }
        let done = self.count(TaskState::Done);
        if done == self.tracks.len() {
            JobStatus::Done
        } else if done == 0 {
            JobStatus::Failed
        } else {
            JobStatus::Partial
        }
    }

    pub fn count(&self, state: TaskState) -> usize {
        self.tracks
            .iter()
            .filter(|track| track.state == state)
            .count()
    }

    /// Tracks still waiting for or holding a transfer slot. A cancelled or finished job holds none.
    pub fn open_tracks(&self) -> usize {
        if self.cancelled || self.finished_at.is_some() {
            return 0;
        }
        self.count(TaskState::Queued) + self.count(TaskState::Running)
    }

    /// The job detail plus its place on the account-wide transfer queue.
    pub fn status_detail(&self, tracks_ahead: usize) -> Value {
        let mut value = self.detail();
        value["queue"] = json!({ "tracks_ahead": tracks_ahead });
        value
    }

    pub fn files(&self) -> impl Iterator<Item = &StoredFile> {
        self.tracks
            .iter()
            .filter_map(|track| track.file.as_ref())
            .chain(self.assets.iter().filter_map(|asset| asset.file.as_ref()))
    }

    /// Progress counters shared by the status route and the callback body.
    pub fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind(),
            "catalog_id": self.catalog_id,
            "quality": self.quality,
            "priority": self.priority,
            "status": self.status(),
            "created_at_ms": self.created_at,
            "finished_at_ms": self.finished_at,
            "progress": {
                "tracks_total": self.tracks.len(),
                "tracks_done": self.count(TaskState::Done),
                "tracks_running": self.count(TaskState::Running),
                "tracks_failed": self.count(TaskState::Failed),
                "files": self.files().count(),
                "bytes": self.files().map(|file| file.bytes).sum::<u64>(),
            },
        })
    }

    pub fn detail(&self) -> Value {
        let mut value = self.summary();
        value["title"] = json!(self.title);
        value["upc"] = json!(self.upc);
        value["failure_reason"] = json!(self.failure_reason());
        value["tracks"] = self
            .tracks
            .iter()
            .map(|track| {
                let progress = track.progress();
                json!({
                    "track_id": track.track_id,
                    "disc_number": track.disc,
                    "track_number": track.number,
                    "title": track.title,
                    "isrc": track.isrc,
                    "status": track.state,
                    "stage": progress.stage,
                    "bytes_done": progress.bytes_done,
                    "bytes_total": progress.bytes_total,
                    "attempts": track.attempts,
                    "retry_count": track.retry_count,
                    "last_error_code": track.last_error_code.as_ref().or(track.error.as_ref()),
                    "file": track.file.as_ref().map(|file| &file.name),
                    "bytes": track.file.as_ref().map(|file| file.bytes),
                    "format_id": track.file.as_ref().and_then(|file| file.format_id),
                    "error": track.error,
                    "restriction": track.restriction,
                })
            })
            .collect();
        value["assets"] = self
            .assets
            .iter()
            .map(|asset| {
                json!({
                    "kind": asset.kind,
                    "status": asset.state,
                    "file": asset.file.as_ref().map(|file| &file.name),
                    "error": asset.error,
                })
            })
            .collect();
        value["callback"] = match self.callback.state {
            CallbackState::None if self.callback_url.is_none() => Value::Null,
            _ => json!({
                "status": if self.callback.state == CallbackState::Failed
                    && (self.callback.attempts >= CALLBACK_ATTEMPTS
                        || (!callback_rejected(self.callback.last_status)
                            && self.callback_retry_budget_exhausted()))
                {
                    json!("dead_lettered")
                } else {
                    json!(self.callback.state)
                },
                "attempts": self.callback.attempts,
                "last_status": self.callback.last_status,
                "next_retry_at": self.callback.next_at.filter(|_| {
                    self.callback.state == CallbackState::Pending && self.callback.claim_token.is_none()
                }),
            }),
        };
        value
    }

    fn failure_reason(&self) -> Option<&str> {
        if let Some(reason) = self.failure_reason.as_deref() {
            return Some(reason);
        }
        match self.status() {
            JobStatus::Cancelled => Some("job_cancelled"),
            JobStatus::Failed | JobStatus::Partial => {
                let mut reasons = self
                    .tracks
                    .iter()
                    .filter(|track| track.state == TaskState::Failed)
                    .map(|track| track.error.as_deref().or(track.last_error_code.as_deref()));
                let first = reasons.next().flatten();
                match first {
                    Some(reason) if reasons.all(|other| other == first) => Some(reason),
                    _ => Some("tracks_failed"),
                }
            }
            _ => None,
        }
    }

    fn callback_retry_budget_exhausted(&self) -> bool {
        self.max_retries.is_some_and(|max| {
            self.retries_used
                .saturating_add(self.callback.attempts.saturating_sub(1))
                >= max
        })
    }

    pub fn owned_by(&self, key_sha256: &str) -> bool {
        !self.key_sha256.is_empty() && self.key_sha256 == key_sha256
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallbackNext {
    Stop,
    Retry { delay_seconds: u32 },
}

fn callback_rejected(status: Option<u16>) -> bool {
    // Redirects and 4xx other than 408/429 mean the receiver rejected the request itself.
    status.is_some_and(|status| (300..500).contains(&status) && status != 408 && status != 429)
}

/// Exponential backoff for callback deliveries: 30 s doubling, capped at one hour.
pub fn callback_delay(attempts: u32) -> u32 {
    30u32.saturating_mul(1 << attempts.min(7)).min(3_600)
}

/// Lease owner for direct downloads; job ids are never empty.
const DIRECT: &str = "";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Lease {
    pub job: String,
    pub track: usize,
    pub until: u64,
    /// Identifies the delivery that holds the slot; only it may complete the track.
    pub token: u64,
    #[serde(default)]
    pub audio_key: Option<String>,
    #[serde(default)]
    recover_only: bool,
    #[serde(default)]
    discarded: bool,
    /// Serves a track from retained audio. It makes no upstream request, so it takes no
    /// account transfer slot and does not advance the transfer start interval.
    #[serde(default)]
    copy: bool,
    /// The first copy lease after a handoff spent no transfer attempt, so a ledger outage
    /// has none to return.
    #[serde(default)]
    uncharged: bool,
    /// Holds the transfer slot reserved for live tracks instead of a background one.
    #[serde(default)]
    live: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ActiveJob {
    pub id: String,
    pub since: u64,
    /// Live jobs have their own limit and do not count toward the key's job cap.
    #[serde(default)]
    pub live: bool,
    /// The live queue that carries this job's track. Each lane has its own consumer, so two
    /// live tracks in different lanes transfer at once.
    #[serde(default)]
    pub lane: u8,
}

/// Cross-job state: active jobs per key, account-wide transfer leases and pending callbacks.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Meta {
    pub active: BTreeMap<String, Vec<ActiveJob>>,
    pub leases: Vec<Lease>,
    pub next_token: u64,
    /// Jobs whose completion callback is still pending.
    pub callbacks: Vec<String>,
    #[serde(default)]
    pub next_transfer_at: u64,
    /// While a live track waits for the next transfer start, background tracks wait too.
    #[serde(default)]
    pub live_waiting_until: u64,
    /// Cancelled job prefixes to sweep again after any outstanding writes have ended.
    #[serde(default)]
    pub cleanup: BTreeMap<String, u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Admission {
    Admitted,
    Busy { in_flight: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Promotion {
    Promoted,
    /// The key already holds its maximum of open live jobs.
    Busy,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Retry {
    Started(Vec<usize>),
    InProgress,
    NotRetryable,
    Busy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Acquire {
    /// The caller holds a slot and must call `complete` with this token when done.
    Go { token: u64 },
    /// No slot free, or another delivery of the same message holds it; try again later.
    Wait,
    /// The start interval or the last failed attempt's backoff has yet to elapse.
    Later(u32),
    /// The transfer budget is exhausted. This lease may only verify a committed object.
    Recover { token: u64 },
    /// The track has neither transfer attempts nor a checkpoint left.
    Exhausted,
    /// Nothing to do: the track already finished or the job is gone.
    Skip,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "lowercase")]
pub enum Outcome {
    Stored(StoredFile),
    Failed {
        error: String,
        retryable: bool,
        #[serde(default)]
        retry_delay: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restriction: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Completion {
    /// Re-deliver the track message.
    pub retry: bool,
    /// The job just finished and has a callback to send.
    pub notify: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Claim {
    /// Send now; the caller holds the claim (with this token) until it records the attempt.
    Go { token: u64 },
    /// Not due yet, or another delivery holds the claim; look again after this many seconds.
    Later(u32),
    /// Nothing left to send.
    Drop,
}

/// What reconciliation decided for one job.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Reconcile {
    /// Track messages to resend.
    pub tracks: Vec<usize>,
    /// Resend the cover/booklet message.
    pub assets: bool,
    /// Enqueue a callback delivery.
    pub callback: bool,
}

impl Meta {
    /// Cancel open work, returning whether a completion callback was armed.
    pub fn cancel(&mut self, job: &mut Job, now: u64) -> bool {
        if job.is_terminal() {
            return false;
        }
        job.cancelled = true;
        let notify = self.abandon(job, "job_cancelled", now);
        for track in &mut job.tracks {
            track.file = None;
            track.retry_at = 0;
        }
        for asset in &mut job.assets {
            asset.file = None;
        }
        // A consumer can already be committing an R2 write. Keep a second sweep scheduled
        // beyond the queue invocation's 15-minute wall limit, even if the first sweep succeeds.
        self.cleanup
            .insert(job.output_id().to_owned(), now + LEASE_MS);
        notify
    }

    pub fn finish_cleanup(&mut self, id: &str, started_at: u64) -> bool {
        if self.cleanup.get(id).is_some_and(|&due| started_at >= due) {
            self.cleanup.remove(id);
            return true;
        }
        false
    }

    /// Stale jobs stop counting against the cap while they await reconciliation.
    pub fn jobs_in_flight(&self, label: &str, now: u64) -> usize {
        self.open_jobs(label, now, false)
    }

    fn open_jobs(&self, label: &str, now: u64, live: bool) -> usize {
        self.active
            .get(label)
            .into_iter()
            .flatten()
            .filter(|open| open.live == live && now.saturating_sub(open.since) < STALE_JOB_MS)
            .count()
    }

    pub fn admit(&mut self, job: &Job, max_jobs_in_flight: u32, now: u64) -> Admission {
        let live = job.is_live();
        let in_flight = self.open_jobs(&job.key, now, live);
        let cap = if live {
            LIVE_JOBS_IN_FLIGHT_LIMIT
        } else {
            max_jobs_in_flight as usize
        };
        if in_flight >= cap {
            return Admission::Busy { in_flight };
        }
        let lane = if live { self.free_lane(now) } else { 0 };
        self.active
            .entry(job.key.clone())
            .or_default()
            .push(ActiveJob {
                id: job.id.clone(),
                since: now,
                live,
                lane,
            });
        Admission::Admitted
    }

    /// The live lane with the fewest open live jobs, across every key: queue consumers are
    /// account-wide.
    fn free_lane(&self, now: u64) -> u8 {
        (0..LIVE_LANES)
            .min_by_key(|&lane| {
                self.active
                    .values()
                    .flatten()
                    .filter(|open| {
                        open.live
                            && open.lane == lane
                            && now.saturating_sub(open.since) < STALE_JOB_MS
                    })
                    .count()
            })
            .unwrap_or(0)
    }

    /// The live lane of an open job; 0 for any other.
    pub fn lane(&self, id: &str) -> u8 {
        self.active
            .values()
            .flatten()
            .find(|open| open.id == id)
            .map_or(0, |open| open.lane)
    }

    /// Make an open track job live: it leaves the key's job cap and takes a live place.
    pub fn promote(&mut self, job: &mut Job, now: u64) -> Promotion {
        if job.is_live() {
            return Promotion::Promoted;
        }
        if self.open_jobs(&job.key, now, true) >= LIVE_JOBS_IN_FLIGHT_LIMIT {
            return Promotion::Busy;
        }
        job.priority = Priority::Live;
        job.touched_at = now;
        let lane = self.free_lane(now);
        for open in self.active.values_mut().flatten() {
            if open.id == job.id {
                open.live = true;
                open.lane = lane;
            }
        }
        Promotion::Promoted
    }

    /// Open jobs that were admitted before `job` and so have their track messages ahead of
    /// its own on the queue. Empty while `job` has a transfer running (it holds the slot),
    /// has no open track left, or is not open.
    pub fn jobs_ahead(&self, job: &Job, now: u64) -> Vec<String> {
        // Live tracks have their own slot, so they neither wait for nor delay the others.
        if job.open_tracks() == 0 || job.count(TaskState::Running) > 0 || job.is_live() {
            return Vec::new();
        }
        let live = |open: &&ActiveJob| now.saturating_sub(open.since) < STALE_JOB_MS;
        let Some(own) = self
            .active
            .values()
            .flatten()
            .find(|open| open.id == job.id)
            .filter(|open| live(open))
        else {
            return Vec::new();
        };
        let mut ahead: Vec<_> = self
            .active
            .values()
            .flatten()
            .filter(live)
            .filter(|open| !open.live && (open.since, &open.id) < (own.since, &own.id))
            .map(|open| (open.since, open.id.clone()))
            .collect();
        ahead.sort();
        ahead.into_iter().map(|(_, id)| id).collect()
    }

    /// Reserve the key's slot and reopen work. Cancellation removed every output.
    pub fn retry(
        &mut self,
        job: &mut Job,
        max_jobs_in_flight: u32,
        output_id: String,
        now: u64,
    ) -> Retry {
        if job.finished_at.is_none() {
            return if job.retry_started_at.is_some() {
                Retry::InProgress
            } else {
                Retry::NotRetryable
            };
        }
        let tracks: Vec<_> = job
            .tracks
            .iter()
            .enumerate()
            .filter_map(|(index, track)| {
                (job.cancelled || track.state == TaskState::Failed).then_some(index)
            })
            .collect();
        if tracks.is_empty() {
            return Retry::NotRetryable;
        }
        if self.admit(job, max_jobs_in_flight, now) != Admission::Admitted {
            return Retry::Busy;
        }
        if job.cancelled {
            job.output_id = Some(output_id);
            for asset in &mut job.assets {
                asset.state = TaskState::Queued;
                asset.error = None;
            }
        }
        for &index in &tracks {
            let track = &mut job.tracks[index];
            track.state = TaskState::Queued;
            track.attempts = 0;
            track.retry_at = 0;
            track.retry_count = 0;
            track.last_error_code = None;
            track.error = None;
            track.restriction = None;
            track.upload = None;
            track.transfer = None;
            track.ledger_retries = 0;
        }
        // Old deliveries retain their account slots until they end, but cannot commit a result.
        for lease in self.leases.iter_mut().filter(|lease| lease.job == job.id) {
            lease.discarded = true;
        }
        self.callbacks.retain(|id| id != &job.id);
        job.callback = Callback::default();
        job.finished_at = None;
        job.cancelled = false;
        job.failure_reason = None;
        job.retries_used = 0;
        job.retry_started_at = Some(now);
        job.touched_at = now;
        Retry::Started(tracks)
    }

    pub fn in_flight(&self) -> usize {
        self.leases.len()
    }

    /// Jobs reconciliation should look at.
    pub fn watched(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .active
            .values()
            .flatten()
            .map(|open| open.id.clone())
            .chain(self.callbacks.iter().cloned())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn live_lease(&self, job: &str, track: usize, now: u64) -> Option<&Lease> {
        self.leases
            .iter()
            .find(|lease| lease.job == job && lease.track == track && lease.until > now)
    }

    /// Background transfer slots in use. Copies from retained audio and live tracks do not hold one.
    fn transfers_in_flight(&self) -> usize {
        self.leases
            .iter()
            .filter(|lease| !lease.copy && !lease.live)
            .count()
    }

    fn live_transfers_in_flight(&self) -> usize {
        self.leases.iter().filter(|lease| lease.live).count()
    }

    pub fn acquire(
        &mut self,
        job: &mut Job,
        index: usize,
        max_concurrency: u32,
        now: u64,
    ) -> Acquire {
        self.acquire_as(job, index, max_concurrency, false, now)
    }

    /// Lease a track that the caller serves from retained audio. The lease is per track, so
    /// duplicate deliveries still wait, but it is outside the account transfer cap and the
    /// transfer start interval: the caller must never open an upstream transfer under it.
    pub fn acquire_copy(&mut self, job: &mut Job, index: usize, now: u64) -> Acquire {
        self.acquire_as(job, index, 1, true, now)
    }

    fn acquire_as(
        &mut self,
        job: &mut Job,
        index: usize,
        max_concurrency: u32,
        copy: bool,
        now: u64,
    ) -> Acquire {
        self.leases.retain(|lease| lease.until > now);
        let live = job.is_live() && !copy;
        let Some(task) = job.tracks.get_mut(index) else {
            return Acquire::Skip;
        };
        if task.state.terminal() {
            return Acquire::Skip;
        }
        if task.retry_at > now {
            return Acquire::Later(seconds_until(task.retry_at, now));
        }
        // A copy reads an object that already exists, so it neither waits for nor blocks a
        // fill of the same audio.
        let audio_key = track_cache_key(&task.track_id, job.quality).filter(|_| !copy);
        let held = self.leases.iter().any(|lease| {
            (lease.job == job.id && lease.track == index)
                || (audio_key.is_some() && lease.audio_key == audio_key)
        });
        let full = if live {
            self.live_transfers_in_flight() >= LIVE_TRANSFERS
        } else {
            self.transfers_in_flight() >= max_concurrency.max(1) as usize
        };
        if held || (!copy && full) {
            return Acquire::Wait;
        }
        if !copy {
            if let Some(seconds) = self.transfer_retry_after(now, live) {
                if live {
                    self.live_waiting_until = now + LIVE_HOLD_MS;
                }
                return Acquire::Later(seconds);
            }
        }
        // The transfer that handed this track on already spent its attempt, and the copy
        // is not a retry.
        let handed_off = copy && task.upload.as_ref().is_some_and(|upload| upload.handoff);
        let recover = !handed_off && !can_attempt(task.attempts, job.retries_used, job.max_retries);
        if recover && task.upload.is_none() {
            return Acquire::Exhausted;
        }
        if let Some(upload) = task.upload.as_mut().filter(|_| handed_off) {
            upload.handoff = false;
        } else if !recover {
            let retry = u32::from(task.attempts > 0);
            job.retries_used += retry;
            task.retry_count += retry;
            task.attempts += 1;
        }
        task.state = TaskState::Running;
        job.touched_at = now;
        if !copy {
            self.next_transfer_at = now + TRANSFER_INTERVAL_MS;
        }
        if live {
            self.live_waiting_until = 0;
        }
        self.next_token += 1;
        let token = self.next_token;
        self.leases.push(Lease {
            job: job.id.clone(),
            track: index,
            until: now + LEASE_MS,
            token,
            audio_key,
            recover_only: recover,
            discarded: false,
            copy,
            uncharged: handed_off,
            live,
        });
        if recover {
            Acquire::Recover { token }
        } else {
            Acquire::Go { token }
        }
    }

    pub fn checkpoint_upload(
        &self,
        job: &mut Job,
        index: usize,
        token: u64,
        upload: UploadCheckpoint,
        now: u64,
    ) -> bool {
        if !self.can_checkpoint_track(job, index, token, now) {
            return false;
        }
        job.tracks[index].upload = Some(upload);
        job.touched_at = now;
        true
    }

    pub fn checkpoint_transfer(
        &self,
        job: &mut Job,
        index: usize,
        token: u64,
        transfer: Option<TransferCheckpoint>,
        now: u64,
    ) -> bool {
        if !self.can_checkpoint_track(job, index, token, now) {
            return false;
        }
        job.tracks[index].transfer = transfer;
        job.touched_at = now;
        true
    }

    /// End the transfer lease `token` holds without completing the track: the copy into the
    /// job continues from the copy queue under its own lease. Needs the upload checkpoint
    /// that was recorded with `handoff` set. The track stays running.
    pub fn handoff(&mut self, job: &mut Job, index: usize, token: u64, now: u64) -> bool {
        let Some(position) = self.leases.iter().position(|lease| {
            lease.job == job.id
                && lease.track == index
                && lease.token == token
                && lease.until > now
                && !lease.copy
                && !lease.recover_only
                && !lease.discarded
        }) else {
            return false;
        };
        let Some(task) = job.tracks.get(index) else {
            return false;
        };
        if task.state != TaskState::Running
            || !task.upload.as_ref().is_some_and(|upload| upload.handoff)
        {
            return false;
        }
        self.leases.remove(position);
        job.touched_at = now;
        true
    }

    pub fn can_checkpoint_track(&self, job: &Job, index: usize, token: u64, now: u64) -> bool {
        self.live_lease(&job.id, index, now)
            .is_some_and(|lease| lease.token == token && !lease.recover_only && !lease.discarded)
            && job
                .tracks
                .get(index)
                .is_some_and(|track| !track.state.terminal())
    }

    /// Take an account-wide transfer slot for a direct (non-job) download. Direct slots share
    /// the cap and start interval with job transfers and expire after [`LEASE_MS`] if never released.
    pub fn acquire_direct(&mut self, max_concurrency: u32, now: u64) -> Option<u64> {
        self.leases.retain(|lease| lease.until > now);
        if self.transfer_retry_after(now, false).is_some()
            || self.transfers_in_flight() >= max_concurrency.max(1) as usize
        {
            return None;
        }
        self.next_token += 1;
        let token = self.next_token;
        self.next_transfer_at = now + TRANSFER_INTERVAL_MS;
        self.leases.push(Lease {
            job: DIRECT.to_owned(),
            track: 0,
            until: now + LEASE_MS,
            token,
            audio_key: None,
            recover_only: false,
            discarded: false,
            copy: false,
            uncharged: false,
            live: false,
        });
        Some(token)
    }

    /// Seconds until the next transfer may start. A background transfer also waits for a live
    /// track that is waiting for that start.
    pub fn transfer_retry_after(&self, now: u64, live: bool) -> Option<u32> {
        let due = if live {
            self.next_transfer_at
        } else {
            self.next_transfer_at.max(self.live_waiting_until)
        };
        (due > now).then(|| seconds_until(due, now))
    }

    /// Free the direct slot `token` holds. Unknown or job tokens are ignored.
    pub fn release_direct(&mut self, token: u64) {
        self.leases
            .retain(|lease| !(lease.job == DIRECT && lease.token == token));
    }

    /// Record a track result from the delivery holding `token`. A result from a delivery whose
    /// lease was taken over by another delivery is ignored.
    pub fn complete(
        &mut self,
        job: &mut Job,
        index: usize,
        token: u64,
        outcome: Outcome,
        now: u64,
    ) -> Completion {
        // Only the delivery holding the outstanding lease may record a result; anything else
        // (a stale or duplicate delivery) is ignored so it cannot spend the retry budget.
        let Some(position) = self
            .leases
            .iter()
            .position(|lease| lease.job == job.id && lease.track == index && lease.token == token)
        else {
            return Completion::default();
        };
        let lease = self.leases.remove(position);
        if lease.discarded {
            return Completion::default();
        }
        let Some(task) = job.tracks.get_mut(index) else {
            return Completion::default();
        };
        if task.state.terminal() {
            return Completion::default();
        }
        job.touched_at = now;
        task.retry_at = 0;
        let mut retry = false;
        match outcome {
            Outcome::Stored(file) => {
                task.state = TaskState::Done;
                task.file = Some(file);
                task.error = None;
                task.restriction = None;
                task.upload = None;
                task.transfer = None;
            }
            Outcome::Failed {
                error,
                retryable,
                retry_delay,
                restriction,
            } => {
                let retry_at = now + u64::from(retry_delay.min(MAX_RETRY_AFTER_SECONDS)) * 1_000;
                if error == SESSION_CONFLICT_CODE {
                    // Other tracks and direct downloads use the same upstream account.
                    self.next_transfer_at = self.next_transfer_at.max(retry_at);
                }
                if retryable
                    && error == LEDGER_UNAVAILABLE_CODE
                    && !lease.recover_only
                    && !lease.uncharged
                    && task.ledger_retries < MAX_LEDGER_RETRIES
                {
                    // The outage was ours, not the store's. Return the attempt so a
                    // restart cannot spend the album's shared retry budget.
                    task.ledger_retries += 1;
                    task.attempts = task.attempts.saturating_sub(1);
                    if task.attempts > 0 {
                        job.retries_used = job.retries_used.saturating_sub(1);
                        task.retry_count = task.retry_count.saturating_sub(1);
                    }
                }
                task.last_error_code = Some(error.clone());
                task.error = Some(error);
                task.restriction = restriction;
                let transfer_retry = can_attempt(task.attempts, job.retries_used, job.max_retries);
                retry =
                    retryable && !lease.recover_only && (transfer_retry || task.upload.is_some());
                task.state = if retry {
                    task.retry_at = retry_at;
                    TaskState::Queued
                } else {
                    task.upload = None;
                    task.transfer = None;
                    TaskState::Failed
                };
            }
        }
        Completion {
            retry,
            notify: self.settle(job, now),
        }
    }

    /// Close a track with no transfer attempts or recoverable upload left.
    pub fn exhaust_track(&mut self, job: &mut Job, index: usize, now: u64) -> bool {
        let task = &mut job.tracks[index];
        task.state = TaskState::Failed;
        if task.last_error_code.is_none() {
            task.last_error_code = task.error.take();
        }
        task.error = Some("retry_budget_exhausted".to_owned());
        task.transfer = None;
        job.touched_at = now;
        self.settle(job, now)
    }

    /// Record asset results, given in the job's asset order.
    pub fn complete_assets(
        &mut self,
        job: &mut Job,
        results: Vec<Result<StoredFile, String>>,
        now: u64,
    ) -> bool {
        if job.cancelled {
            return false;
        }
        for (asset, result) in job.assets.iter_mut().zip(results) {
            if asset.state.terminal() {
                continue;
            }
            match result {
                Ok(file) => {
                    asset.state = TaskState::Done;
                    asset.file = Some(file);
                }
                Err(error) => {
                    asset.state = TaskState::Failed;
                    asset.error = Some(error);
                }
            }
        }
        job.touched_at = now;
        self.settle(job, now)
    }

    /// Fail whatever has not finished (for example when the queue refused the messages).
    /// Running transfers keep their leases (and account slots) until they finish or expire.
    pub fn abandon(&mut self, job: &mut Job, error: &str, now: u64) -> bool {
        let error = Some(error.to_owned());
        if !job.is_terminal() {
            job.failure_reason.clone_from(&error);
        }
        for track in job
            .tracks
            .iter_mut()
            .filter(|track| !track.state.terminal())
        {
            track.state = TaskState::Failed;
            track.error.clone_from(&error);
            track.last_error_code.clone_from(&error);
            track.upload = None;
            track.transfer = None;
        }
        for asset in job
            .assets
            .iter_mut()
            .filter(|asset| !asset.state.terminal())
        {
            asset.state = TaskState::Failed;
            asset.error.clone_from(&error);
        }
        self.settle(job, now)
    }

    /// Claim the next callback attempt so concurrent deliveries never both send.
    pub fn claim_callback(&mut self, job: &mut Job, now: u64) -> Claim {
        let callback = &mut job.callback;
        if callback.state != CallbackState::Pending {
            return Claim::Drop;
        }
        if let Some(until) = callback.claimed_until.filter(|&until| until > now) {
            return Claim::Later(seconds_until(until, now));
        }
        // The receiver may have seen the request before the consumer lost its claim.
        // Spend that attempt even if its outcome never reached the ledger.
        if let Some(token) = callback.claim_token {
            return match self.record_callback(job, token, None, now) {
                CallbackNext::Stop => Claim::Drop,
                CallbackNext::Retry { delay_seconds } => Claim::Later(delay_seconds),
            };
        }
        if let Some(due) = callback.next_at.filter(|&due| due > now) {
            return Claim::Later(seconds_until(due, now));
        }
        self.next_token += 1;
        callback.claimed_until = Some(now + CALLBACK_CLAIM_MS);
        callback.claim_token = Some(self.next_token);
        Claim::Go {
            token: self.next_token,
        }
    }

    /// Record a claimed callback attempt and say what to do next.
    pub fn record_callback(
        &mut self,
        job: &mut Job,
        token: u64,
        status: Option<u16>,
        now: u64,
    ) -> CallbackNext {
        let callback = &mut job.callback;
        if callback.state != CallbackState::Pending || callback.claim_token != Some(token) {
            // A delivery whose claim expired and was taken over must not record anything.
            return CallbackNext::Stop;
        }
        callback.claim_token = None;
        callback.attempts += 1;
        callback.last_status = status;
        callback.at = Some(now);
        callback.claimed_until = None;
        let retry_budget_exhausted = job.callback_retry_budget_exhausted();
        let callback = &mut job.callback;
        let next = if status.is_some_and(|status| (200..300).contains(&status)) {
            callback.state = CallbackState::Delivered;
            CallbackNext::Stop
        } else if callback.attempts >= CALLBACK_ATTEMPTS
            || retry_budget_exhausted
            || callback_rejected(status)
        {
            callback.state = CallbackState::Failed;
            CallbackNext::Stop
        } else {
            let delay_seconds = callback_delay(callback.attempts);
            callback.next_at = Some(now + u64::from(delay_seconds) * 1_000);
            CallbackNext::Retry { delay_seconds }
        };
        if next == CallbackNext::Stop {
            // The terminal record is the dead letter when the delivery budget is exhausted.
            // Keep it with the key-owned job for redelivery and remove it from dispatch.
            callback.next_at = None;
            self.callbacks.retain(|id| id != &job.id);
        }
        next
    }

    /// Reopen a failed delivery with a fresh callback attempt count. Any track retries
    /// already charged to the shared budget still count.
    pub fn redeliver_callback(&mut self, job: &mut Job, now: u64) -> bool {
        if job.callback.state != CallbackState::Failed || job.callback_url.is_none() {
            return false;
        }
        self.arm_callback(job, now);
        true
    }

    /// Find work that was lost (queue messages dropped or never sent) and decide what to resend.
    /// Jobs open past [`STALE_JOB_MS`] are failed instead.
    pub fn reconcile(&mut self, job: &mut Job, now: u64) -> Reconcile {
        let mut plan = Reconcile::default();
        if job.finished_at.is_none() {
            if now.saturating_sub(job.started_at()) >= STALE_JOB_MS {
                plan.callback = self.abandon(job, "job_stalled", now);
                return plan;
            }
            let leased = self
                .leases
                .iter()
                .any(|lease| lease.job == job.id && lease.until > now);
            if !leased && now.saturating_sub(job.touched_at) >= REDISPATCH_MS {
                job.touched_at = now;
                plan.tracks = job
                    .tracks
                    .iter()
                    .enumerate()
                    .filter(|(_, track)| !track.state.terminal() && track.retry_at <= now)
                    .map(|(index, _)| index)
                    .collect();
                plan.assets = job.assets.iter().any(|asset| !asset.state.terminal());
            }
        } else if job.callback.state == CallbackState::Pending {
            let claimed = job.callback.claimed_until.is_some_and(|until| until > now);
            let overdue = job
                .callback
                .next_at
                .is_none_or(|due| now >= due + CALLBACK_REDRIVE_MS);
            if !claimed && overdue {
                job.callback.next_at = Some(now);
                plan.callback = true;
            }
        } else {
            self.callbacks.retain(|id| id != &job.id);
        }
        plan
    }

    /// Close a finished job once: free its key slot and arm its callback.
    fn settle(&mut self, job: &mut Job, now: u64) -> bool {
        if job.finished_at.is_some() || !job.is_terminal() {
            return false;
        }
        job.finished_at = Some(now);
        if let Some(active) = self.active.get_mut(&job.key) {
            active.retain(|open| open.id != job.id);
            if active.is_empty() {
                self.active.remove(&job.key);
            }
        }
        if job.callback_url.is_some() {
            self.arm_callback(job, now);
            return true;
        }
        false
    }

    fn arm_callback(&mut self, job: &mut Job, now: u64) {
        job.callback = Callback {
            state: CallbackState::Pending,
            next_at: Some(now),
            ..Callback::default()
        };
        self.callbacks.push(job.id.clone());
    }
}

fn can_attempt(attempts: u32, retries_used: u32, max_retries: Option<u32>) -> bool {
    attempts < MAX_ATTEMPTS
        && (attempts == 0 || retries_used < max_retries.unwrap_or(MAX_JOB_RETRIES))
}

fn seconds_until(time: u64, now: u64) -> u32 {
    u32::try_from(time.saturating_sub(now).div_ceil(1_000))
        .unwrap_or(u32::MAX)
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::super::{CreateRequest, JobKind, Plan, PlannedTrack};
    use super::*;

    #[test]
    fn a_running_track_reports_its_stage_and_bytes_from_its_checkpoints() {
        let part = super::super::PART_BYTES as u64;
        let mut job = job("progress", 2, false);
        let mut meta = Meta::default();
        meta.admit(&job, 1, 0);
        let fields = |job: &Job, index: usize| {
            let track = &job.detail()["tracks"][index];
            (
                track["stage"].clone(),
                track["bytes_done"].clone(),
                track["bytes_total"].clone(),
            )
        };
        assert_eq!(fields(&job, 0), (json!("queued"), Value::Null, Value::Null));
        let token = go(&mut meta, &mut job, 0, 0);
        assert_eq!(
            fields(&job, 0),
            (json!("downloading"), json!(0), Value::Null)
        );
        let mut checkpoint = TransferCheckpoint {
            generation: token,
            upload_id: "multipart-id".into(),
            source: SourceVersion {
                bytes: part * 2 + 5,
                etag: "source-etag".into(),
                format_id: 7,
            },
            parts: vec!["one".into()],
        };
        assert!(meta.checkpoint_transfer(&mut job, 0, token, Some(checkpoint.clone()), 1));
        assert_eq!(
            fields(&job, 0),
            (json!("downloading"), json!(part), json!(part * 2 + 5))
        );
        checkpoint.parts.push("two".into());
        assert!(meta.checkpoint_transfer(&mut job, 0, token, Some(checkpoint.clone()), 2));
        assert_eq!(
            fields(&job, 0),
            (json!("downloading"), json!(part * 2), json!(part * 2 + 5))
        );
        checkpoint.parts.push("three".into());
        assert!(meta.checkpoint_transfer(&mut job, 0, token, Some(checkpoint), 3));
        let total = json!(part * 2 + 5);
        assert_eq!(
            fields(&job, 0),
            (json!("tagging"), total.clone(), total.clone())
        );
        let upload = UploadCheckpoint {
            file: StoredFile {
                name: "01-01.flac".into(),
                bytes: part * 2 + 9,
                content_type: "audio/flac".into(),
                format_id: Some(7),
            },
            etag: "etag".into(),
            handoff: false,
        };
        assert!(meta.checkpoint_upload(&mut job, 0, token, upload.clone(), 4));
        assert_eq!(fields(&job, 0), (json!("copying"), total.clone(), total));
        // A retained track copies without a transfer checkpoint of its own.
        let second = go(&mut meta, &mut job, 1, 10_000);
        assert!(meta.checkpoint_upload(&mut job, 1, second, upload, 10_001));
        let size = json!(part * 2 + 9);
        assert_eq!(fields(&job, 1), (json!("copying"), size.clone(), size));
        meta.complete(&mut job, 1, second, stored("01-02.flac"), 10_002);
        assert_eq!(fields(&job, 1), (json!("done"), json!(10), json!(10)));
        assert!(!job.detail().to_string().contains("multipart-id"));
    }

    #[test]
    fn a_failed_track_reports_no_stage() {
        let mut job = job("failed-progress", 1, false);
        let mut meta = Meta::default();
        meta.admit(&job, 1, 0);
        let token = go(&mut meta, &mut job, 0, 0);
        meta.complete(&mut job, 0, token, failure(false), 1);
        let track = &job.detail()["tracks"][0];
        assert!(track["stage"].is_null());
        assert!(track["bytes_done"].is_null());
        assert!(track["bytes_total"].is_null());
    }

    #[test]
    fn restricted_tracks_keep_the_store_reason_until_retried() {
        let mut job = job("restricted", 1, true);
        let mut meta = Meta::default();
        meta.admit(&job, 1, 0);
        meta.complete_assets(&mut job, cover(), 0);
        assert!(job.detail()["tracks"][0]["restriction"].is_null());
        let token = go(&mut meta, &mut job, 0, 0);
        let restricted = Outcome::Failed {
            error: "track_restricted".into(),
            retryable: false,
            retry_delay: 0,
            restriction: Some("TrackRestrictedByTerritory".into()),
        };
        assert!(!meta.complete(&mut job, 0, token, restricted, 1).retry);
        let detail = job.detail();
        assert_eq!(detail["tracks"][0]["error"], "track_restricted");
        assert_eq!(detail["tracks"][0]["last_error_code"], "track_restricted");
        assert_eq!(
            detail["tracks"][0]["restriction"],
            "TrackRestrictedByTerritory"
        );

        // Ledger records written before the field existed still load.
        let mut stored = serde_json::to_value(&job.tracks[0]).unwrap();
        stored.as_object_mut().unwrap().remove("restriction");
        let legacy: TrackTask = serde_json::from_value(stored).unwrap();
        assert_eq!(legacy.restriction, None);
        let legacy: Outcome = serde_json::from_value(
            json!({"result": "failed", "error": "track_restricted", "retryable": false}),
        )
        .unwrap();
        assert!(matches!(
            legacy,
            Outcome::Failed {
                restriction: None,
                ..
            }
        ));

        let now = STALE_JOB_MS + 2;
        assert_eq!(
            meta.retry(&mut job, 1, "unused".into(), now),
            Retry::Started(vec![0])
        );
        assert!(job.detail()["tracks"][0]["restriction"].is_null());
    }

    #[test]
    fn retry_reopens_only_failed_tracks_and_uses_one_key_slot() {
        let mut job = job("partial", 2, true);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        assert_eq!(
            meta.retry(&mut job, 1, "unused".into(), 1),
            Retry::NotRetryable
        );
        let token = go(&mut meta, &mut job, 0, 0);
        meta.complete(&mut job, 0, token, stored("01-01.flac"), 1);
        meta.complete_assets(&mut job, cover(), 1);
        let token = go(&mut meta, &mut job, 1, 2_000);
        meta.complete(&mut job, 1, token, failure(false), 2_001);
        assert_eq!(job.status(), JobStatus::Partial);
        let Claim::Go { token: callback } = meta.claim_callback(&mut job, 2_001) else {
            panic!("expected completion callback");
        };
        let mut other = job.clone();
        other.id = "other".into();
        assert_eq!(meta.admit(&other, 1, 2_002), Admission::Admitted);
        let before = job.clone();
        assert_eq!(meta.retry(&mut job, 1, "unused".into(), 2_002), Retry::Busy);
        assert_eq!(job, before);
        let now = STALE_JOB_MS + 2_002;
        assert_eq!(
            meta.retry(&mut job, 1, "unused".into(), now),
            Retry::Started(vec![1])
        );
        assert_eq!(
            meta.retry(&mut job, 1, "unused".into(), now),
            Retry::InProgress
        );
        assert_eq!(meta.jobs_in_flight(&job.key, now), 1);
        assert_eq!(job.tracks[0], before.tracks[0]);
        assert_eq!(job.assets, before.assets);
        assert_eq!(job.tracks[1].attempts, 0);
        assert_eq!(job.tracks[1].error, None);
        assert_eq!(job.failure_reason, None);
        assert_eq!(job.finished_at, None);
        assert_eq!(meta.reconcile(&mut job, now + 1), Reconcile::default());
        assert_eq!(
            meta.record_callback(&mut job, callback, Some(204), now),
            CallbackNext::Stop
        );
        let token = go(&mut meta, &mut job, 1, now);
        assert!(
            meta.complete(&mut job, 1, token, stored("01-02.flac"), now + 1)
                .notify
        );
        assert_eq!(job.status(), JobStatus::Done);
        assert_eq!(job.files().count(), 3);
        assert_eq!(
            meta.retry(&mut job, 1, "unused".into(), now + 2),
            Retry::NotRetryable
        );
    }

    #[test]
    fn cancelled_retry_isolated_from_cleanup_and_old_lease() {
        let mut job = job("cancelled", 2, true);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        let done = go(&mut meta, &mut job, 0, 0);
        meta.complete(&mut job, 0, done, stored("01-01.flac"), 1);
        meta.complete_assets(&mut job, cover(), 1);
        assert_eq!(job.files().count(), 2);
        let cancelled = go(&mut meta, &mut job, 1, 2_000);
        meta.cancel(&mut job, 2_001);
        assert_eq!(job.files().count(), 0);

        assert_eq!(
            meta.retry(&mut job, 1, "fresh".into(), 2_002),
            Retry::Started(vec![0, 1])
        );
        assert_eq!(job.output_id(), "fresh");
        assert_eq!(job.count(TaskState::Queued), 2);
        assert_eq!(job.assets[0].state, TaskState::Queued);
        assert!(meta.cleanup.contains_key("cancelled"));
        assert!(!meta.cleanup.contains_key(job.output_id()));
        assert_eq!(meta.acquire(&mut job, 1, 1, 4_000), Acquire::Wait);
        meta.complete(&mut job, 1, cancelled, stored("stale.flac"), 4_001);
        assert_eq!(job.tracks[1].state, TaskState::Queued);
        assert_eq!(job.files().count(), 0);
        let new = go(&mut meta, &mut job, 1, 4_002);
        meta.complete(&mut job, 1, new, stored("01-02.flac"), 4_003);
        let new = go(&mut meta, &mut job, 0, 6_002);
        assert!(
            !meta
                .complete(&mut job, 0, new, stored("01-01.flac"), 6_003)
                .notify
        );
        assert!(meta.complete_assets(&mut job, cover(), 6_004));
        assert_eq!(job.status(), JobStatus::Done);
        assert_eq!(
            job.files()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["01-01.flac", "01-02.flac", "cover.jpg"]
        );
    }

    #[test]
    fn queued_job_cancellation_releases_the_key_cap_once() {
        let mut job = job("queued", 1, true);
        job.kind = JobKind::Track;
        job.assets.clear();
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        assert_eq!(job.status(), JobStatus::Queued);

        assert!(meta.cancel(&mut job, 1));
        assert_eq!(job.finished_at, Some(1));
        assert_eq!(job.status(), JobStatus::Cancelled);
        assert_eq!(job.summary()["status"], "cancelled");
        assert_eq!(meta.jobs_in_flight(&job.key, 1), 0);
        assert_eq!(meta.acquire(&mut job, 0, 1, 1), Acquire::Skip);
        assert_eq!(meta.claim_callback(&mut job, 1), Claim::Go { token: 1 });
        let cancelled = job.clone();
        let index = meta.clone();

        assert!(!meta.cancel(&mut job, 2));
        assert_eq!(job, cancelled);
        assert_eq!(meta, index);
        assert_eq!(
            meta.record_callback(&mut job, 1, Some(204), 2),
            CallbackNext::Stop
        );
        assert!(!meta.cancel(&mut job, 3));
        assert_eq!(meta.claim_callback(&mut job, 3), Claim::Drop);
    }

    #[test]
    fn running_job_cancellation_disowns_outputs_and_fences_late_writes() {
        let mut job = job("running", 2, false);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        assert_eq!(meta.acquire(&mut job, 0, 1, 0), Acquire::Go { token: 1 });
        let file = match stored("01-01.flac") {
            Outcome::Stored(file) => file,
            _ => unreachable!(),
        };
        meta.complete(&mut job, 0, 1, Outcome::Stored(file.clone()), 1);
        assert_eq!(
            meta.acquire(&mut job, 1, 1, 2_000),
            Acquire::Go { token: 2 }
        );
        let checkpoint = UploadCheckpoint {
            file: file.clone(),
            etag: "etag".into(),
            handoff: false,
        };
        assert!(meta.checkpoint_upload(&mut job, 1, 2, checkpoint.clone(), 2_001));

        assert!(!meta.cancel(&mut job, 2_002)); // No callback was configured.
        assert_eq!(job.status(), JobStatus::Cancelled);
        assert_eq!(job.files().count(), 0);
        assert_eq!(meta.jobs_in_flight(&job.key, 2_002), 0);
        assert_eq!(meta.in_flight(), 1);
        assert!(!meta.checkpoint_upload(&mut job, 1, 2, checkpoint, 2_003));
        assert_eq!(
            meta.complete(&mut job, 1, 2, Outcome::Stored(file.clone()), 2_003),
            Completion::default()
        );
        assert!(!meta.complete_assets(&mut job, vec![Ok(file)], 2_004));
        assert_eq!(job.files().count(), 0);
        assert_eq!(meta.in_flight(), 0);
        assert!(!meta.finish_cleanup(&job.id, 2_004));
        assert!(meta.finish_cleanup(&job.id, 2_002 + LEASE_MS));
    }

    #[test]
    fn completed_job_is_unchanged_by_cancellation() {
        let mut job = job("finished", 1, false);
        let mut meta = Meta::default();
        meta.abandon(&mut job, "job_stalled", 1);
        let finished = job.clone();
        assert!(!meta.cancel(&mut job, 2));
        assert_eq!(job, finished);
        assert!(meta.cleanup.is_empty());
    }

    fn job(id: &str, tracks: u32, callback: bool) -> Job {
        let request = CreateRequest {
            kind: JobKind::Album,
            priority: Priority::Normal,
            id: "a1".into(),
            quality: 27,
            callback_url: callback.then(|| "https://hooks.example/done".into()),
            max_retries: None,
            track_ids: None,
        };
        let plan = Plan {
            title: Some("Synthetic".into()),
            upc: Some("0035100000000".into()),
            tracks: (1..=tracks)
                .map(|number| PlannedTrack {
                    track_id: format!("{number}"),
                    disc: 1,
                    number,
                    title: None,
                    isrc: None,
                })
                .collect(),
            assets: vec![(AssetKind::Cover, "https://images.example/c.jpg".into())],
        };
        Job::new(id.into(), "owner".into(), &request, plan, 0)
    }

    fn stored(name: &str) -> Outcome {
        Outcome::Stored(StoredFile {
            name: name.into(),
            bytes: 10,
            content_type: "audio/flac".into(),
            format_id: Some(27),
        })
    }

    fn cover() -> Vec<Result<StoredFile, String>> {
        vec![Ok(StoredFile {
            name: "cover.jpg".into(),
            bytes: 5,
            content_type: "image/jpeg".into(),
            format_id: None,
        })]
    }

    fn go(meta: &mut Meta, job: &mut Job, index: usize, now: u64) -> u64 {
        match meta.acquire(job, index, 4, now) {
            Acquire::Go { token } => token,
            other => panic!("expected a slot, got {other:?}"),
        }
    }

    fn failure(retryable: bool) -> Outcome {
        Outcome::Failed {
            error: "upstream_error".into(),
            retryable,
            retry_delay: 8,
            restriction: None,
        }
    }

    #[test]
    fn status_reports_job_and_track_failure_causes() {
        let mut album = job("album", 2, false);
        let mut meta = Meta::default();
        album.max_retries = Some(1);
        meta.complete_assets(&mut album, cover(), 0);
        let token = go(&mut meta, &mut album, 0, 0);
        assert!(meta.complete(&mut album, 0, token, failure(true), 0).retry);
        assert!(album.detail()["failure_reason"].is_null());

        let now = TRANSFER_INTERVAL_MS;
        let token = go(&mut meta, &mut album, 1, now);
        assert!(
            meta.complete(&mut album, 1, token, failure(true), now)
                .retry
        );
        let now = now + 8_000;
        let token = go(&mut meta, &mut album, 1, now);
        meta.complete(&mut album, 1, token, failure(false), now);
        let now = now + TRANSFER_INTERVAL_MS;
        assert_eq!(meta.acquire(&mut album, 0, 2, now), Acquire::Exhausted);

        // Older records may have a track error and no last_error_code.
        album.tracks[0].last_error_code = None;
        meta.exhaust_track(&mut album, 0, now);
        let detail = album.detail();
        assert_eq!(detail["failure_reason"], "tracks_failed");
        assert_eq!(detail["tracks"][0]["error"], "retry_budget_exhausted");
        assert_eq!(detail["tracks"][0]["last_error_code"], "upstream_error");

        let mut cancelled = job("cancelled", 1, false);
        meta.cancel(&mut cancelled, now);
        cancelled.failure_reason = None;
        assert_eq!(cancelled.detail()["failure_reason"], "job_cancelled");

        let mut abandoned = job("abandoned", 1, false);
        meta.abandon(&mut abandoned, "queue_unavailable", now);
        assert_eq!(abandoned.detail()["failure_reason"], "queue_unavailable");
    }

    #[test]
    fn per_key_cap_admits_one_job_until_it_finishes() {
        let mut meta = Meta::default();
        let mut first = job("j1", 1, false);
        let second = job("j2", 1, false);
        assert_eq!(meta.admit(&first, 1, 0), Admission::Admitted);
        assert_eq!(meta.admit(&second, 1, 0), Admission::Busy { in_flight: 1 });
        let token = go(&mut meta, &mut first, 0, 2_000);
        meta.complete(&mut first, 0, token, stored("01-01.flac"), 3_000);
        assert!(!first.is_terminal());
        meta.complete_assets(&mut first, cover(), 3_500);
        assert_eq!(first.status(), JobStatus::Done);
        assert_eq!(first.finished_at, Some(3_500));
        assert_eq!(meta.admit(&second, 1, 0), Admission::Admitted);
        // A job whose messages were lost stops blocking its key after a while.
        let third = job("j3", 1, false);
        assert_eq!(meta.admit(&third, 1, 0), Admission::Busy { in_flight: 1 });
        assert_eq!(meta.admit(&third, 1, STALE_JOB_MS), Admission::Admitted);
    }

    #[test]
    fn direct_downloads_share_the_account_cap_with_job_transfers() {
        let mut meta = Meta::default();
        let mut job = job("a", 2, false);
        assert!(matches!(
            meta.acquire(&mut job, 0, 1, 0),
            Acquire::Go { .. }
        ));
        assert_eq!(meta.acquire_direct(1, TRANSFER_INTERVAL_MS), None);
        let direct = meta
            .acquire_direct(2, TRANSFER_INTERVAL_MS)
            .expect("one slot left");
        assert_eq!(meta.acquire_direct(2, TRANSFER_INTERVAL_MS), None);
        assert_eq!(
            meta.acquire(&mut job, 1, 2, TRANSFER_INTERVAL_MS),
            Acquire::Wait
        );
        // Releasing a job token as if it were direct frees nothing.
        meta.release_direct(direct + 100);
        assert_eq!(meta.in_flight(), 2);
        meta.release_direct(direct);
        assert!(matches!(
            meta.acquire(&mut job, 1, 2, 2 * TRANSFER_INTERVAL_MS),
            Acquire::Go { .. }
        ));
        // A never-released direct slot expires with its lease.
        let mut meta = Meta::default();
        meta.acquire_direct(1, 0).unwrap();
        assert_eq!(meta.acquire_direct(1, LEASE_MS - 1), None);
        assert!(meta.acquire_direct(1, LEASE_MS).is_some());
    }

    #[test]
    fn account_cap_limits_parallel_transfers_and_expired_leases_free_slots() {
        let mut meta = Meta::default();
        let mut album = job("j1", 6, false);
        meta.admit(&album, 1, 0);
        let first = go(&mut meta, &mut album, 0, 0);
        let second = go(&mut meta, &mut album, 1, TRANSFER_INTERVAL_MS);
        assert_eq!(meta.acquire(&mut album, 2, 2, 4_000), Acquire::Wait);
        assert_eq!(meta.acquire(&mut album, 0, 2, 4_000), Acquire::Wait);
        meta.complete(&mut album, 1, second, stored("01-02.flac"), 4_000);
        assert_eq!(meta.acquire(&mut album, 1, 2, 4_000), Acquire::Skip);
        go(&mut meta, &mut album, 2, 4_000);
        assert_eq!(meta.acquire(&mut album, 3, 2, 6_000), Acquire::Wait);
        assert!(matches!(
            meta.acquire(&mut album, 3, 2, LEASE_MS),
            Acquire::Go { .. }
        ));
        assert_eq!(
            meta.complete(&mut album, 0, first, failure(true), LEASE_MS),
            Completion::default()
        );
        assert_eq!(meta.in_flight(), 2);
        assert_eq!(album.status(), JobStatus::Running);
    }

    fn copy_go(meta: &mut Meta, job: &mut Job, index: usize, now: u64) -> u64 {
        match meta.acquire_copy(job, index, now) {
            Acquire::Go { token } => token,
            other => panic!("expected a copy lease, got {other:?}"),
        }
    }

    #[test]
    fn copies_from_retained_audio_bypass_the_transfer_cap_and_pacing() {
        let mut meta = Meta::default();
        let mut album = job("album", 4, false);
        meta.admit(&album, 1, 0);
        // One transfer holds the only account slot and the start interval.
        let transfer = go(&mut meta, &mut album, 0, 0);
        assert_eq!(meta.acquire(&mut album, 1, 1, 100), Acquire::Wait);
        // Copies need neither: they run beside it and hold no account slot.
        let first = copy_go(&mut meta, &mut album, 1, 100);
        let second = copy_go(&mut meta, &mut album, 2, 101);
        assert_eq!(meta.in_flight(), 3);
        assert_eq!(meta.transfers_in_flight(), 1);
        // A duplicate delivery of a running copy still waits.
        assert_eq!(meta.acquire_copy(&mut album, 1, 102), Acquire::Wait);
        // Direct downloads count only transfers against the account cap.
        assert_eq!(meta.acquire_direct(1, TRANSFER_INTERVAL_MS), None);
        meta.complete(&mut album, 1, first, stored("01-02.flac"), 150);
        meta.complete(&mut album, 2, second, stored("01-03.flac"), 151);
        assert_eq!(meta.in_flight(), 1);
        assert_eq!(album.status(), JobStatus::Running);
        meta.complete(&mut album, 0, transfer, stored("01-01.flac"), 3_000);
        assert_eq!(meta.in_flight(), 0);
    }

    #[test]
    fn copies_do_not_advance_the_transfer_start_interval() {
        let mut meta = Meta::default();
        let mut album = job("album", 3, false);
        meta.admit(&album, 1, 0);
        let copy = copy_go(&mut meta, &mut album, 0, 0);
        // The copy neither holds the slot nor delays the next transfer start.
        let transfer = go(&mut meta, &mut album, 1, 1);
        meta.complete(&mut album, 0, copy, stored("01-01.flac"), 5);
        // A real transfer still paces the next one.
        assert_eq!(meta.acquire(&mut album, 2, 1, 2), Acquire::Wait);
        meta.complete(&mut album, 1, transfer, stored("01-02.flac"), 3);
        assert_eq!(
            meta.acquire(&mut album, 2, 1, 4),
            Acquire::Later(seconds_until(1 + TRANSFER_INTERVAL_MS, 4))
        );
    }

    #[test]
    fn a_copy_lease_does_not_block_a_transfer_of_the_same_audio() {
        let mut meta = Meta::default();
        let mut album = job("album", 1, false);
        let mut other = job("other", 1, false);
        other.key = "service".into();
        meta.admit(&album, 1, 0);
        meta.admit(&other, 1, 0);
        copy_go(&mut meta, &mut album, 0, 0);
        // The other job's identical track is not coalesced onto a copy lease.
        assert!(matches!(
            meta.acquire(&mut other, 0, 1, 1),
            Acquire::Go { .. }
        ));
    }

    fn handed_off_upload(handoff: bool) -> UploadCheckpoint {
        UploadCheckpoint {
            file: StoredFile {
                name: "01-01.flac".into(),
                bytes: 10,
                content_type: "audio/flac".into(),
                format_id: Some(27),
            },
            etag: "retained".into(),
            handoff,
        }
    }

    #[test]
    fn a_handoff_frees_the_transfer_slot_and_the_copy_finishes_the_track_once() {
        let mut meta = Meta::default();
        let mut album = job("album", 2, false);
        meta.admit(&album, 1, 0);
        let transfer = go(&mut meta, &mut album, 0, 0);
        // The last transfer attempt is spent: a copy under the handoff must not count again.
        album.tracks[0].attempts = MAX_ATTEMPTS;
        album.retries_used = MAX_JOB_RETRIES;
        let upload = handed_off_upload(true);
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, upload.clone(), 5));
        assert_eq!(meta.acquire(&mut album, 1, 1, 6), Acquire::Wait);

        assert!(meta.handoff(&mut album, 0, transfer, 10));
        // Running, no lease, no account slot: the next track's transfer starts after the interval.
        assert_eq!(album.tracks[0].state, TaskState::Running);
        assert_eq!(meta.in_flight(), 0);
        assert_eq!(album.status(), JobStatus::Running);
        go(&mut meta, &mut album, 1, TRANSFER_INTERVAL_MS);
        // The old lease can no longer record or hand off anything.
        assert!(!meta.handoff(&mut album, 0, transfer, 11));
        assert_eq!(
            meta.complete(&mut album, 0, transfer, failure(true), 12),
            Completion::default()
        );

        let copy = copy_go(&mut meta, &mut album, 0, 20);
        assert_eq!(album.tracks[0].attempts, MAX_ATTEMPTS);
        assert_eq!(album.retries_used, MAX_JOB_RETRIES);
        // The flag is consumed by the first copy lease, so a duplicate delivery waits.
        assert!(!album.tracks[0].upload.as_ref().unwrap().handoff);
        assert_eq!(meta.acquire_copy(&mut album, 0, 21), Acquire::Wait);
        let finished = meta.complete(&mut album, 0, copy, stored("01-01.flac"), 30);
        assert_eq!(finished, Completion::default());
        assert_eq!(album.tracks[0].state, TaskState::Done);
        assert!(album.tracks[0].upload.is_none());
    }

    #[test]
    fn a_ledger_outage_in_a_handed_off_copy_returns_no_attempt() {
        let mut meta = Meta::default();
        let mut album = job("album", 1, false);
        meta.admit(&album, 1, 0);
        let transfer = go(&mut meta, &mut album, 0, 0);
        album.tracks[0].attempts = 2;
        album.retries_used = 1;
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(true), 1));
        assert!(meta.handoff(&mut album, 0, transfer, 2));
        let copy = copy_go(&mut meta, &mut album, 0, 3);
        let outage = Outcome::Failed {
            error: LEDGER_UNAVAILABLE_CODE.into(),
            retryable: true,
            retry_delay: 0,
            restriction: None,
        };
        let done = meta.complete(&mut album, 0, copy, outage, 4);
        assert!(done.retry);
        // The copy spent nothing, so nothing comes back.
        assert_eq!(album.tracks[0].attempts, 2);
        assert_eq!(album.retries_used, 1);
        assert_eq!(album.tracks[0].ledger_retries, 0);
    }

    #[test]
    fn only_the_live_transfer_lease_with_a_handoff_checkpoint_can_hand_off() {
        let mut meta = Meta::default();
        let mut album = job("album", 3, false);
        meta.admit(&album, 1, 0);
        let transfer = go(&mut meta, &mut album, 0, 0);
        // No checkpoint, or one that does not ask for it.
        assert!(!meta.handoff(&mut album, 0, transfer, 1));
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(false), 2));
        assert!(!meta.handoff(&mut album, 0, transfer, 3));
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(true), 4));
        // A wrong token or an expired lease cannot hand off.
        assert!(!meta.handoff(&mut album, 0, transfer + 1, 5));
        assert!(!meta.handoff(&mut album, 0, transfer, LEASE_MS));
        assert_eq!(meta.in_flight(), 1);
        // A retry discards the delivery's lease.
        for lease in &mut meta.leases {
            lease.discarded = true;
        }
        assert!(!meta.handoff(&mut album, 0, transfer, 6));

        // A copy lease never hands off.
        let mut other = job("other", 1, false);
        meta.admit(&other, 2, 0);
        let copy = copy_go(&mut meta, &mut other, 0, 7);
        other.tracks[0].upload = Some(handed_off_upload(true));
        assert!(!meta.handoff(&mut other, 0, copy, 8));
    }

    #[test]
    fn a_handoff_leaves_other_acquires_to_the_ordinary_budget() {
        let mut meta = Meta::default();
        let mut album = job("album", 1, false);
        meta.admit(&album, 1, 0);
        let transfer = go(&mut meta, &mut album, 0, 0);
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(true), 1));
        assert!(meta.handoff(&mut album, 0, transfer, 2));
        // A redelivered transfer message is an ordinary retry that spends an attempt.
        let retry = go(&mut meta, &mut album, 0, TRANSFER_INTERVAL_MS + 5);
        assert!(retry > transfer);
        assert_eq!(album.tracks[0].attempts, 2);
        assert_eq!(album.retries_used, 1);
    }

    #[test]
    fn account_paces_album_tracks_and_other_keys_even_after_fast_finishes() {
        let mut meta = Meta::default();
        let mut album = job("album", 2, false);
        let mut other = job("other", 1, false);
        other.key = "service".into();
        let first = go(&mut meta, &mut album, 0, 0);
        assert_eq!(meta.acquire(&mut other, 0, 1, 100), Acquire::Wait);
        meta.complete(&mut album, 0, first, stored("01-01.flac"), 100);
        assert_eq!(meta.acquire(&mut album, 1, 1, 100), Acquire::Later(2));
        assert_eq!(meta.acquire(&mut other, 0, 1, 1_999), Acquire::Later(1));
        let second = go(&mut meta, &mut album, 1, 2_000);
        meta.complete(&mut album, 1, second, stored("01-02.flac"), 2_010);
        go(&mut meta, &mut other, 0, 4_000);
    }

    #[test]
    fn leases_coalesce_the_same_track_and_quality_across_jobs_and_keys() {
        let mut meta = Meta::default();
        let mut first = job("first", 1, false);
        let mut other = job("other", 1, false);
        other.key = "service".into();
        other.tracks[0].track_id = "0001".into();
        let token = go(&mut meta, &mut first, 0, 0);
        assert_eq!(meta.acquire(&mut other, 0, 2, 2_000), Acquire::Wait);
        other.quality = 6;
        assert!(matches!(
            meta.acquire(&mut other, 0, 2, 2_000),
            Acquire::Go { .. }
        ));
        meta.complete(&mut first, 0, token, stored("01-01.flac"), 3_000);
    }

    #[test]
    fn a_stale_delivery_cannot_complete_a_track_another_delivery_holds() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, false);
        meta.admit(&album, 1, 0);
        let first = go(&mut meta, &mut album, 0, 0);
        // The first delivery stalls past its lease; a redelivery takes the track over.
        let second = go(&mut meta, &mut album, 0, LEASE_MS + 1);
        let ignored = meta.complete(&mut album, 0, first, failure(false), LEASE_MS + 2);
        assert_eq!(ignored, Completion::default());
        assert_eq!(album.tracks[0].state, TaskState::Running);
        assert_eq!(meta.in_flight(), 1);
        meta.complete(&mut album, 0, second, stored("01-01.flac"), LEASE_MS + 3);
        assert_eq!(album.tracks[0].state, TaskState::Done);
        assert_eq!(meta.in_flight(), 0);
    }

    #[test]
    fn failures_retry_then_fail_and_mixed_results_are_partial() {
        let mut meta = Meta::default();
        let mut album = job("j1", 2, true);
        meta.admit(&album, 1, 0);
        for attempt in 1..MAX_ATTEMPTS {
            let now = u64::from(attempt - 1) * 8_000;
            let token = go(&mut meta, &mut album, 0, now);
            let completion = meta.complete(&mut album, 0, token, failure(true), now);
            assert!(completion.retry, "attempt {attempt}");
            assert_eq!(
                meta.acquire(&mut album, 0, 1, now + 7_999),
                Acquire::Later(1)
            );
        }
        let token = go(&mut meta, &mut album, 0, 16_000);
        assert!(
            !meta
                .complete(&mut album, 0, token, failure(true), 16_000)
                .retry
        );
        assert_eq!(album.tracks[0].state, TaskState::Failed);
        let token = go(&mut meta, &mut album, 1, 18_000);
        meta.complete(&mut album, 1, token, stored("01-02.flac"), 18_000);
        assert!(meta.complete_assets(&mut album, vec![Err("cover_unavailable".into())], 19_000));
        assert_eq!(album.status(), JobStatus::Partial);
        assert_eq!(album.detail()["failure_reason"], "upstream_error");
        assert_eq!(album.callback.state, CallbackState::Pending);
        assert_eq!(meta.callbacks, vec!["j1".to_owned()]);
        // Settling twice never re-arms the callback.
        assert!(
            !meta
                .complete(&mut album, 1, token, stored("01-02.flac"), 20_000)
                .notify
        );
        assert!(meta.active.is_empty());
    }

    #[test]
    fn album_finishes_after_injected_upstream_failures() {
        let mut album = job("j1", 2, false);
        let mut meta = Meta::default();
        meta.admit(&album, 1, 0);
        meta.complete_assets(&mut album, cover(), 0);
        let mut now = 0;
        for (index, errors) in [
            (0, vec!["upstream_error", "upstream_timeout"]),
            (1, vec!["upstream_rate_limited"]),
        ] {
            for (attempt, error) in errors.iter().enumerate() {
                let token = go(&mut meta, &mut album, index, now);
                let delay = track_retry_delay(attempt as u32 + 1, 0.0, 0);
                let result = meta.complete(
                    &mut album,
                    index,
                    token,
                    Outcome::Failed {
                        error: (*error).to_owned(),
                        retryable: true,
                        retry_delay: delay,
                        restriction: None,
                    },
                    now,
                );
                assert!(result.retry);
                now += u64::from(delay) * 1_000;
                assert_eq!(
                    meta.acquire(&mut album, index, 4, now - 1),
                    Acquire::Later(1)
                );
            }
            let token = go(&mut meta, &mut album, index, now);
            meta.complete(&mut album, index, token, stored("track.flac"), now);
            let detail = album.detail();
            assert_eq!(detail["tracks"][index]["retry_count"], errors.len());
            assert_eq!(
                detail["tracks"][index]["last_error_code"],
                *errors.last().unwrap()
            );
            assert!(detail["tracks"][index]["error"].is_null());
            now += TRANSFER_INTERVAL_MS;
        }
        assert_eq!(album.status(), JobStatus::Done);
    }

    /// Two rounds of failures across every track of a 16-track album, as when a
    /// deploy restarts the ledger while the album is in flight.
    fn outage(error: &str) -> Job {
        let mut album = job("restart", 16, false);
        let mut meta = Meta::default();
        meta.admit(&album, 1, 0);
        meta.complete_assets(&mut album, cover(), 0);
        let mut now = 0;
        for round in 0..3 {
            for index in 0..16 {
                let token = match meta.acquire(&mut album, index, 1, now) {
                    Acquire::Go { token } => token,
                    _ => continue,
                };
                let outcome = if round < 2 {
                    Outcome::Failed {
                        error: error.to_owned(),
                        retryable: true,
                        retry_delay: 8,
                        restriction: None,
                    }
                } else {
                    stored(&format!("{index}.flac"))
                };
                meta.complete(&mut album, index, token, outcome, now);
                now += TRANSFER_INTERVAL_MS;
            }
            now += 8_000;
        }
        album
    }

    #[test]
    fn a_ledger_restart_does_not_spend_the_album_retry_budget() {
        let album = outage(LEDGER_UNAVAILABLE_CODE);
        assert_eq!(album.status(), JobStatus::Done);
        assert_eq!(album.retries_used, 0);
        for track in &album.tracks {
            assert_eq!(
                (track.attempts, track.retry_count, track.ledger_retries),
                (1, 0, 2)
            );
            assert_eq!(
                track.last_error_code.as_deref(),
                Some(LEDGER_UNAVAILABLE_CODE)
            );
        }
        // The same failures from the store still exhaust the shared budget.
        let album = outage("upstream_error");
        assert_eq!(album.retries_used, MAX_JOB_RETRIES);
        assert!(album
            .tracks
            .iter()
            .any(|track| track.state == TaskState::Failed));
    }

    #[test]
    fn a_persistent_ledger_fault_falls_back_to_the_retry_budget() {
        let mut album = job("fault", 1, false);
        let mut meta = Meta::default();
        meta.complete_assets(&mut album, cover(), 0);
        let mut now = 0;
        let mut deliveries = 0;
        while let Acquire::Go { token } = meta.acquire(&mut album, 0, 1, now) {
            let outcome = Outcome::Failed {
                error: LEDGER_UNAVAILABLE_CODE.into(),
                retryable: true,
                retry_delay: 8,
                restriction: None,
            };
            meta.complete(&mut album, 0, token, outcome, now);
            deliveries += 1;
            now += 8_000;
        }
        assert_eq!(deliveries, MAX_LEDGER_RETRIES + MAX_ATTEMPTS);
        assert_eq!(album.tracks[0].state, TaskState::Failed);
        assert_eq!(album.status(), JobStatus::Failed);
    }

    #[test]
    fn interrupted_source_upload_keeps_its_parts_across_deliveries() {
        let mut job = job("j1", 1, false);
        let mut meta = Meta::default();
        meta.admit(&job, 1, 0);
        let first = go(&mut meta, &mut job, 0, 0);
        let part_bytes = crate::jobs::PART_BYTES as u64;
        let mut checkpoint = TransferCheckpoint {
            generation: first,
            upload_id: "multipart-id".into(),
            source: SourceVersion {
                bytes: part_bytes + 32,
                etag: "source-etag".into(),
                format_id: 7,
            },
            parts: vec!["part-one".into()],
        };
        assert!(meta.checkpoint_transfer(&mut job, 0, first, Some(checkpoint.clone()), 1));
        assert!(meta.complete(&mut job, 0, first, failure(true), 2).retry);
        let mut job: Job = serde_json::from_slice(&serde_json::to_vec(&job).unwrap()).unwrap();
        let now = job.tracks[0].retry_at.max(TRANSFER_INTERVAL_MS);
        let next = go(&mut meta, &mut job, 0, now);
        assert_eq!(job.tracks[0].transfer.as_ref(), Some(&checkpoint));
        assert_eq!(checkpoint.offset(), part_bytes);
        assert!(!job.detail().to_string().contains("multipart-id"));
        assert!(!meta.checkpoint_transfer(&mut job, 0, first, None, now));
        assert_eq!(job.tracks[0].transfer.as_ref(), Some(&checkpoint));
        assert!(meta.checkpoint_transfer(&mut job, 0, next, None, now));
        assert!(job.tracks[0].transfer.is_none());
        checkpoint.parts.push("part-two".into());
        assert_eq!(checkpoint.offset(), part_bytes + 32);
        assert!(meta.checkpoint_transfer(&mut job, 0, next, Some(checkpoint), now));
        meta.complete(&mut job, 0, next, stored("track.flac"), now);
        assert!(job.tracks[0].transfer.is_none());
    }

    #[test]
    fn a_recovered_upload_checks_size_and_checksum_and_needs_no_new_transfer() {
        let mut album = job("j1", 1, false);
        let mut meta = Meta::default();
        meta.admit(&album, 1, 0);
        for attempt in 0..MAX_ATTEMPTS - 1 {
            go(&mut meta, &mut album, 0, u64::from(attempt) * LEASE_MS);
        }
        let last_attempt = u64::from(MAX_ATTEMPTS - 1) * LEASE_MS;
        let first = go(&mut meta, &mut album, 0, last_attempt);
        let Outcome::Stored(file) = stored("01-01.flac") else {
            unreachable!()
        };
        let checkpoint = UploadCheckpoint {
            file,
            etag: "checksum".into(),
            handoff: false,
        };
        assert!(meta.checkpoint_upload(&mut album, 0, first, checkpoint.clone(), last_attempt + 1));
        // The upload committed, but the consumer died before recording completion.
        let mut album: Job = serde_json::from_slice(&serde_json::to_vec(&album).unwrap()).unwrap();
        let now = last_attempt + LEASE_MS + 2;
        let Acquire::Recover { token: next } = meta.acquire(&mut album, 0, 4, now) else {
            panic!("expected a recovery-only lease");
        };
        assert_eq!(album.tracks[0].attempts, MAX_ATTEMPTS);
        assert!(!meta.checkpoint_upload(&mut album, 0, first, checkpoint, now));
        let checkpoint = album.tracks[0].upload.clone().unwrap();
        assert!(!meta.checkpoint_upload(&mut album, 0, next, checkpoint.clone(), now));
        assert!(!checkpoint.matches(9, "checksum"));
        assert!(!checkpoint.matches(10, "different"));
        assert!(checkpoint.matches(10, "checksum"));
        // A single-write copy has its own ETag and records the source ETag in metadata.
        assert!(checkpoint.matches_object(10, "copy", Some("checksum")));
        assert!(checkpoint.matches_object(10, "checksum", None));
        assert!(!checkpoint.matches_object(10, "copy", None));
        assert!(!checkpoint.matches_object(10, "copy", Some("other")));
        assert!(!checkpoint.matches_object(9, "copy", Some("checksum")));
        let mut missing = album.clone();
        let mut missing_meta = meta.clone();
        assert!(
            !missing_meta
                .complete(&mut missing, 0, next, failure(true), now)
                .retry
        );
        assert_eq!(missing.tracks[0].state, TaskState::Failed);
        assert!(missing.tracks[0].upload.is_none());

        meta.complete(&mut album, 0, next, Outcome::Stored(checkpoint.file), now);
        assert_eq!(album.tracks[0].state, TaskState::Done);
        assert_eq!(album.tracks[0].retry_count, MAX_ATTEMPTS - 1);
        assert!(album.tracks[0].upload.is_none());
        assert_eq!(meta.acquire(&mut album, 0, 4, now), Acquire::Skip);
    }

    #[test]
    fn retry_delay_increases_with_jitter_and_honors_the_bounded_header() {
        assert_eq!(track_retry_delay(1, 0.0, 0), 8);
        assert_eq!(track_retry_delay(1, 0.5, 0), 10);
        assert_eq!(track_retry_delay(2, 0.0, 0), 16);
        assert_eq!(track_retry_delay(2, 1.0, 0), 24);
        assert_eq!(track_retry_delay(2, 1.0, 60), 60);
        assert_eq!(track_retry_delay(2, 1.0, 999), 300);
    }

    #[test]
    fn playback_conflict_pauses_other_transfers_even_when_the_job_cannot_retry() {
        let mut meta = Meta::default();
        let mut track = job("track", 1, false);
        let mut other = job("other", 1, false);
        track.max_retries = Some(0);
        meta.complete_assets(&mut track, cover(), 0);

        let token = go(&mut meta, &mut track, 0, 0);
        let conflict = Outcome::Failed {
            error: SESSION_CONFLICT_CODE.into(),
            retryable: true,
            retry_delay: 25,
            restriction: None,
        };
        assert!(
            !meta
                .complete(&mut track, 0, token, conflict.clone(), 100)
                .retry
        );
        assert_eq!(
            track.tracks[0].error.as_deref(),
            Some(SESSION_CONFLICT_CODE)
        );
        assert_eq!(track.detail()["failure_reason"], SESSION_CONFLICT_CODE);
        assert_eq!(meta.acquire(&mut other, 0, 1, 2_100), Acquire::Later(23));
        assert_eq!(meta.acquire_direct(1, 2_100), None);
        assert_eq!(meta.transfer_retry_after(2_100, false), Some(23));
        assert_eq!(meta.transfer_retry_after(25_099, false), Some(1));
        assert_eq!(meta.transfer_retry_after(25_100, false), None);

        meta.complete(&mut track, 0, token, conflict, 10_000);
        assert_eq!(
            meta.acquire(&mut other, 0, 1, 25_100),
            Acquire::Go { token: token + 1 }
        );
    }

    fn live_job(id: &str) -> Job {
        let mut live = job(id, 1, false);
        live.priority = Priority::Live;
        live.tracks[0].track_id = "99".into();
        live
    }

    #[test]
    fn a_live_track_has_its_own_slot_and_wins_the_next_start() {
        let mut meta = Meta::default();
        let mut background = job("background", 2, false);
        let mut live = live_job("live");
        let first = go(&mut meta, &mut background, 0, 0);
        assert_eq!(meta.acquire(&mut live, 0, 1, 100), Acquire::Later(2));
        assert!(meta
            .complete(&mut background, 0, first, stored("01-01.flac"), 200)
            .retry
            .eq(&false));
        // The start interval has passed, but the live track was first in line for it.
        assert_eq!(
            meta.acquire(&mut background, 1, 1, 2_000),
            Acquire::Later(2)
        );
        assert!(matches!(
            meta.acquire(&mut live, 0, 1, 2_000),
            Acquire::Go { .. }
        ));
        assert!(matches!(
            meta.acquire(&mut background, 1, 1, 4_000),
            Acquire::Go { .. }
        ));
        assert_eq!(meta.in_flight(), 2);
    }

    #[test]
    fn the_live_slot_does_not_open_a_second_background_transfer() {
        let mut meta = Meta::default();
        let mut background = job("background", 2, false);
        let mut live = live_job("live");
        go(&mut meta, &mut background, 0, 0);
        assert!(matches!(
            meta.acquire(&mut live, 0, 1, 2_000),
            Acquire::Go { .. }
        ));
        assert_eq!(meta.acquire(&mut background, 1, 1, 4_000), Acquire::Wait);
        let mut second = live_job("second");
        second.tracks[0].track_id = "98".into();
        assert!(matches!(
            meta.acquire(&mut second, 0, 1, 6_000),
            Acquire::Go { .. }
        ));
        let mut third = live_job("third");
        third.tracks[0].track_id = "97".into();
        assert_eq!(meta.acquire(&mut third, 0, 1, 8_000), Acquire::Wait);
    }

    #[test]
    fn live_jobs_have_their_own_limit_and_do_not_use_the_job_cap() {
        let mut meta = Meta::default();
        for id in ["a", "b", "c", "d"] {
            assert_eq!(meta.admit(&live_job(id), 1, 0), Admission::Admitted);
        }
        assert_eq!(
            meta.admit(&live_job("e"), 1, 0),
            Admission::Busy { in_flight: 4 }
        );
        assert_eq!(meta.admit(&job("n", 1, false), 1, 0), Admission::Admitted);
        assert_eq!(meta.jobs_in_flight("owner", 0), 1);
    }

    #[test]
    fn open_live_jobs_spread_over_the_lanes_and_a_finished_one_frees_its_lane() {
        let mut meta = Meta::default();
        for id in ["a", "b"] {
            meta.admit(&live_job(id), 1, 0);
        }
        assert_eq!((meta.lane("a"), meta.lane("b")), (0, 1));
        meta.active
            .values_mut()
            .for_each(|open| open.retain(|open| open.id != "a"));
        meta.admit(&live_job("c"), 1, 0);
        assert_eq!(meta.lane("c"), 0);
        meta.admit(&job("n", 1, false), 1, 0);
        assert_eq!(meta.lane("n"), 0);
    }

    #[test]
    fn promotion_moves_an_open_job_from_the_job_cap_to_the_live_limit() {
        let mut meta = Meta::default();
        let mut open = job("open", 1, false);
        assert_eq!(meta.admit(&open, 1, 0), Admission::Admitted);
        assert_eq!(meta.promote(&mut open, 5), Promotion::Promoted);
        assert!(open.is_live());
        assert_eq!(meta.jobs_in_flight("owner", 5), 0);
        assert_eq!(
            meta.admit(&job("next", 1, false), 1, 5),
            Admission::Admitted
        );
        for id in ["a", "b", "c", "d"] {
            meta.admit(&live_job(id), 1, 5);
        }
        let mut late = job("late", 1, false);
        assert_eq!(meta.promote(&mut late, 5), Promotion::Busy);
        assert!(!late.is_live());
    }

    #[test]
    fn requested_retry_limit_is_shared_by_tracks_and_callbacks() {
        let mut meta = Meta::default();
        let mut album = job("album", 2, true);
        album.max_retries = Some(1);

        let first = go(&mut meta, &mut album, 0, 0);
        assert!(meta.complete(&mut album, 0, first, failure(true), 0).retry);
        let retry = go(&mut meta, &mut album, 0, 8_000);

        let mut album: Job = serde_json::from_value(serde_json::to_value(album).unwrap()).unwrap();
        assert_eq!(album.retries_used, 1);
        meta.complete(&mut album, 0, retry, stored("01-01.flac"), 8_000);
        let second = go(&mut meta, &mut album, 1, 10_000);
        assert!(
            !meta
                .complete(&mut album, 1, second, failure(true), 10_000)
                .retry
        );
        assert!(meta.complete_assets(&mut album, vec![Err("unavailable".into())], 11_000));

        let delivery = claim(&mut meta, &mut album, 11_000);
        assert_eq!(
            meta.record_callback(&mut album, delivery, Some(503), 11_000),
            CallbackNext::Stop
        );
        assert_eq!(album.detail()["callback"]["status"], "dead_lettered");
    }

    #[test]
    fn zero_retry_limit_covers_lost_transfers_and_callback_claims() {
        let mut meta = Meta::default();
        let mut track = job("track", 1, true);
        track.max_retries = Some(0);

        go(&mut meta, &mut track, 0, 0);
        assert_eq!(meta.acquire(&mut track, 0, 1, LEASE_MS), Acquire::Exhausted);
        meta.exhaust_track(&mut track, 0, LEASE_MS);
        assert!(meta.complete_assets(&mut track, vec![Err("unavailable".into())], LEASE_MS));

        claim(&mut meta, &mut track, LEASE_MS);
        assert_eq!(
            meta.claim_callback(&mut track, LEASE_MS + CALLBACK_CLAIM_MS),
            Claim::Drop
        );
        assert_eq!(track.callback.attempts, 1);
        assert_eq!(track.detail()["callback"]["status"], "dead_lettered");
    }

    #[test]
    fn zero_retry_limit_allows_reading_a_checkpoint_after_an_ambiguous_upload() {
        let mut meta = Meta::default();
        let mut track = job("track", 1, false);
        track.max_retries = Some(0);
        let token = go(&mut meta, &mut track, 0, 0);
        let Outcome::Stored(file) = stored("01-01.flac") else {
            unreachable!()
        };
        let checkpoint = UploadCheckpoint {
            file: file.clone(),
            etag: "checksum".into(),
            handoff: false,
        };
        assert!(meta.checkpoint_upload(&mut track, 0, token, checkpoint, 1));
        let outcome = Outcome::Failed {
            error: "storage_error".into(),
            retryable: true,
            retry_delay: 8,
            restriction: None,
        };
        assert!(meta.complete(&mut track, 0, token, outcome, 2).retry);
        let Acquire::Recover { token } = meta.acquire(&mut track, 0, 1, 8_002) else {
            panic!("expected a recovery-only lease");
        };
        meta.complete(&mut track, 0, token, Outcome::Stored(file), 8_002);
        assert_eq!(track.tracks[0].state, TaskState::Done);
        assert_eq!(track.tracks[0].attempts, 1);
        assert_eq!(track.tracks[0].retry_count, 0);
        assert_eq!(track.retries_used, 0);
    }

    #[test]
    fn crashed_deliveries_consume_the_per_track_and_job_retry_budgets() {
        let mut meta = Meta::default();
        let mut album = job("job", 5, false);
        let mut now = 0;
        for index in 0..3 {
            for _ in 0..MAX_ATTEMPTS {
                go(&mut meta, &mut album, index, now);
                now += LEASE_MS;
            }
            assert_eq!(meta.acquire(&mut album, index, 1, now), Acquire::Exhausted);
        }
        assert_eq!(album.retries_used, MAX_JOB_RETRIES);
        go(&mut meta, &mut album, 3, now);
        now += LEASE_MS;
        assert_eq!(meta.acquire(&mut album, 3, 1, now), Acquire::Exhausted);
        go(&mut meta, &mut album, 4, now);
    }

    #[test]
    fn restricted_tracks_fail_without_retry_and_abandon_fails_the_rest() {
        let mut meta = Meta::default();
        let mut album = job("j1", 3, false);
        meta.admit(&album, 1, 0);
        let token = go(&mut meta, &mut album, 0, 0);
        assert!(!meta.complete(&mut album, 0, token, failure(false), 0).retry);
        go(&mut meta, &mut album, 1, 2_000);
        assert!(!meta.abandon(&mut album, "queue_unavailable", 5));
        assert_eq!(album.status(), JobStatus::Failed);
        // The running transfer keeps its slot until it reports back.
        assert_eq!(meta.in_flight(), 1);
        assert!(meta.active.is_empty());
    }

    /// Tracks ahead of `target` given the full set of jobs behind the ledger.
    fn ahead(meta: &Meta, jobs: &[&Job], target: &Job, now: u64) -> usize {
        meta.jobs_ahead(target, now)
            .iter()
            .map(|id| jobs.iter().find(|job| &job.id == id).unwrap().open_tracks())
            .sum()
    }

    #[test]
    fn queue_position_counts_open_tracks_of_earlier_jobs_until_the_job_starts() {
        let mut meta = Meta::default();
        let mut first = job("j1", 3, false);
        let second = job("j2", 2, false);
        let mut third = job("j3", 4, false);
        meta.admit(&first, 8, 1_000);
        meta.admit(&second, 8, 2_000);
        meta.admit(&third, 8, 3_000);
        let jobs = |a: &Job, b: &Job, c: &Job| vec![a.clone(), b.clone(), c.clone()];
        let snapshot = jobs(&first, &second, &third);
        let refs: Vec<&Job> = snapshot.iter().collect();
        assert_eq!(ahead(&meta, &refs, &first, 4_000), 0);
        assert_eq!(ahead(&meta, &refs, &second, 4_000), 3);
        assert_eq!(ahead(&meta, &refs, &third, 4_000), 5);

        // The first job's running transfer still counts for the jobs behind it.
        let token = go(&mut meta, &mut first, 0, 5_000);
        let snapshot = jobs(&first, &second, &third);
        let refs: Vec<&Job> = snapshot.iter().collect();
        assert_eq!(first.open_tracks(), 3);
        assert_eq!(ahead(&meta, &refs, &second, 5_000), 3);
        // Finishing it leaves two tracks of that job ahead.
        meta.complete(&mut first, 0, token, stored("01-01.flac"), 5_500);
        let snapshot = jobs(&first, &second, &third);
        let refs: Vec<&Job> = snapshot.iter().collect();
        assert_eq!(ahead(&meta, &refs, &second, 6_000), 2);
        // A job with a transfer running is at the front, whatever else is open.
        go(&mut meta, &mut third, 0, 9_000);
        assert!(meta.jobs_ahead(&third, 9_000).is_empty());
    }

    #[test]
    fn queue_position_ignores_finished_cancelled_and_stale_jobs() {
        let mut meta = Meta::default();
        let mut first = job("j1", 2, false);
        let mut second = job("j2", 1, false);
        let third = job("j3", 1, false);
        meta.admit(&first, 8, 0);
        meta.admit(&second, 8, 1);
        meta.admit(&third, 8, 2);
        assert_eq!(meta.jobs_ahead(&third, 3), ["j1", "j2"]);
        // A cancelled job leaves the active list and holds no tracks.
        assert!(!meta.cancel(&mut first, 3));
        assert!(first.cancelled);
        assert_eq!(first.open_tracks(), 0);
        assert_eq!(meta.jobs_ahead(&third, 4), ["j2"]);
        // Open jobs that went stale no longer queue anyone.
        assert!(meta.jobs_ahead(&third, STALE_JOB_MS + 1).is_empty());
        // A finished job is not on the queue at all.
        let token = go(&mut meta, &mut second, 0, 5);
        meta.complete(&mut second, 0, token, stored("01-01.flac"), 5);
        assert_eq!(second.open_tracks(), 0);
        assert_eq!(meta.jobs_ahead(&second, 6), Vec::<String>::new());
    }

    #[test]
    fn status_detail_reports_the_queue_alongside_the_job() {
        let queued = job("j1", 2, false);
        let detail = queued.status_detail(7);
        assert_eq!(detail["queue"], json!({"tracks_ahead": 7}));
        assert_eq!(detail["status"], "queued");
        assert!(queued.detail().get("queue").is_none());
    }

    fn claim(meta: &mut Meta, job: &mut Job, now: u64) -> u64 {
        match meta.claim_callback(job, now) {
            Claim::Go { token } => token,
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    #[test]
    fn callbacks_are_claimed_once_and_retried_with_backoff() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, true);
        meta.admit(&album, 1, 0);
        let token = go(&mut meta, &mut album, 0, 0);
        meta.complete(&mut album, 0, token, stored("01-01.flac"), 0);
        assert!(meta.complete_assets(&mut album, cover(), 0));
        let first = claim(&mut meta, &mut album, 0);
        // A duplicate delivery waits for the claim instead of sending twice.
        assert_eq!(meta.claim_callback(&mut album, 1_000), Claim::Later(59));
        assert_eq!(
            meta.record_callback(&mut album, first, Some(503), 2_000),
            CallbackNext::Retry { delay_seconds: 60 }
        );
        assert_eq!(
            album.detail()["callback"],
            json!({"status": "pending", "attempts": 1, "last_status": 503, "next_retry_at": 62_000})
        );
        assert_eq!(meta.claim_callback(&mut album, 3_000), Claim::Later(59));
        assert_eq!(meta.claim_callback(&mut album, 61_999), Claim::Later(1));
        let second = claim(&mut meta, &mut album, 62_000);
        assert_eq!(
            meta.record_callback(&mut album, second, Some(204), 63_000),
            CallbackNext::Stop
        );
        assert_eq!(album.callback.state, CallbackState::Delivered);
        assert_eq!(album.callback.attempts, 2);
        assert_eq!(album.detail()["callback"]["next_retry_at"], Value::Null);
        assert!(meta.callbacks.is_empty());
        assert_eq!(meta.claim_callback(&mut album, 70_000), Claim::Drop);

        let mut rejected = job("j2", 1, true);
        rejected.callback.state = CallbackState::Pending;
        let token = claim(&mut meta, &mut rejected, 0);
        assert_eq!(
            meta.record_callback(&mut rejected, token, Some(401), 0),
            CallbackNext::Stop
        );
        assert_eq!(rejected.callback.state, CallbackState::Failed);
        assert_eq!(callback_delay(20), 3_600);
    }

    #[test]
    fn a_late_callback_result_cannot_override_the_delivery_that_took_over() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, true);
        album.callback.state = CallbackState::Pending;
        let stale = claim(&mut meta, &mut album, 0);
        // The first claim expires and consumes an attempt. A later delivery succeeds.
        assert_eq!(
            meta.claim_callback(&mut album, CALLBACK_CLAIM_MS),
            Claim::Later(60)
        );
        let next_at = CALLBACK_CLAIM_MS + 60_000;
        let current = claim(&mut meta, &mut album, next_at);
        assert_eq!(
            meta.record_callback(&mut album, stale, Some(500), next_at + 1),
            CallbackNext::Stop
        );
        assert_eq!(album.callback.state, CallbackState::Pending);
        assert_eq!(album.callback.attempts, 1);
        meta.record_callback(&mut album, current, Some(200), next_at + 2);
        assert_eq!(album.callback.state, CallbackState::Delivered);
    }

    #[test]
    fn exhausted_callbacks_stay_dead_lettered_until_redelivery() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, true);
        assert!(!meta.redeliver_callback(&mut album, 0));
        assert!(meta.abandon(&mut album, "source_unavailable", 0));
        let mut now = 0;
        for attempt in 1..=CALLBACK_ATTEMPTS {
            let token = claim(&mut meta, &mut album, now);
            let next = meta.record_callback(&mut album, token, Some(500), now);
            assert_eq!(album.callback.attempts, attempt);
            match next {
                CallbackNext::Retry { delay_seconds } => now += u64::from(delay_seconds) * 1_000,
                CallbackNext::Stop => assert_eq!(attempt, CALLBACK_ATTEMPTS),
            }
        }
        assert_eq!(
            album.detail()["callback"],
            json!({
                "status": "dead_lettered", "attempts": CALLBACK_ATTEMPTS,
                "last_status": 500, "next_retry_at": null,
            })
        );
        assert!(meta.watched().is_empty());
        assert!(
            !meta
                .reconcile(&mut album, now + CALLBACK_REDRIVE_MS)
                .callback
        );
        assert_eq!(meta.claim_callback(&mut album, now), Claim::Drop);

        // The persisted record survives a Worker restart and can be reopened once.
        let mut album: Job = serde_json::from_value(serde_json::to_value(album).unwrap()).unwrap();
        assert!(meta.redeliver_callback(&mut album, now));
        assert!(!meta.redeliver_callback(&mut album, now));
        assert_eq!(meta.watched(), ["j1"]);
        assert_eq!(album.status(), JobStatus::Failed);
        let token = claim(&mut meta, &mut album, now);
        meta.record_callback(&mut album, token, Some(204), now);
        assert_eq!(album.callback.attempts, 1);
        assert!(!meta.redeliver_callback(&mut album, now));
    }

    #[test]
    fn an_expired_final_claim_exhausts_the_budget() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, true);
        assert!(meta.abandon(&mut album, "source_unavailable", 0));
        album.callback.attempts = CALLBACK_ATTEMPTS - 1;
        claim(&mut meta, &mut album, 0);
        assert_eq!(
            meta.claim_callback(&mut album, CALLBACK_CLAIM_MS),
            Claim::Drop
        );
        assert_eq!(album.detail()["callback"]["status"], "dead_lettered");
        assert_eq!(album.callback.attempts, CALLBACK_ATTEMPTS);
        assert_eq!(album.callback.last_status, None);
    }

    #[test]
    fn a_stale_token_cannot_spend_the_retry_budget_after_the_holder_released() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, false);
        meta.admit(&album, 1, 0);
        let stale = go(&mut meta, &mut album, 0, 0);
        let current = go(&mut meta, &mut album, 0, LEASE_MS + 1);
        meta.complete(&mut album, 0, current, failure(true), LEASE_MS + 2);
        assert_eq!(album.tracks[0].attempts, 2);
        // The holder released its lease; the older delivery's result is still ignored.
        let ignored = meta.complete(&mut album, 0, stale, failure(true), LEASE_MS + 3);
        assert_eq!(ignored, Completion::default());
        assert_eq!(album.tracks[0].attempts, 2);
    }

    #[test]
    fn abandoning_keeps_running_transfers_on_the_account_cap() {
        let mut meta = Meta::default();
        let mut album = job("j1", 2, false);
        meta.admit(&album, 1, 0);
        let token = go(&mut meta, &mut album, 0, 0);
        meta.abandon(&mut album, "queue_unavailable", 1);
        assert_eq!(meta.in_flight(), 1);
        let mut other = job("j2", 1, false);
        meta.admit(&other, 1, 2);
        assert_eq!(meta.acquire(&mut other, 0, 1, 2), Acquire::Wait);
        meta.complete(&mut album, 0, token, stored("01-01.flac"), 3);
        assert_eq!(meta.in_flight(), 0);
        assert_eq!(album.tracks[0].state, TaskState::Failed);
    }

    #[test]
    fn admission_keeps_stale_jobs_indexed_for_reconciliation() {
        let mut meta = Meta::default();
        let mut old = job("j1", 1, true);
        meta.admit(&old, 1, 0);
        assert_eq!(meta.jobs_in_flight(&old.key, STALE_JOB_MS - 1), 1);
        assert_eq!(meta.jobs_in_flight(&old.key, STALE_JOB_MS), 0);
        let fresh = job("j2", 1, false);
        assert_eq!(meta.admit(&fresh, 1, STALE_JOB_MS), Admission::Admitted);
        assert!(meta.watched().contains(&"j1".to_owned()));
        let plan = meta.reconcile(&mut old, STALE_JOB_MS + 1);
        assert!(plan.callback);
        assert_eq!(old.status(), JobStatus::Failed);
        assert!(meta.callbacks.contains(&"j1".to_owned()));
    }

    #[test]
    fn reconcile_resends_lost_work_and_fails_stalled_jobs() {
        let mut meta = Meta::default();
        let mut album = job("j1", 3, true);
        meta.admit(&album, 1, 0);
        let token = go(&mut meta, &mut album, 0, 0);
        meta.complete(&mut album, 0, token, stored("01-01.flac"), 0);
        go(&mut meta, &mut album, 1, 2_000);
        // Nothing to resend while there is recent activity or a live lease.
        assert_eq!(meta.reconcile(&mut album, 10), Reconcile::default());
        assert_eq!(
            meta.reconcile(&mut album, LEASE_MS - 1),
            Reconcile::default()
        );
        // Lease expired and no activity: resend every unfinished track and the assets.
        let plan = meta.reconcile(&mut album, LEASE_MS + REDISPATCH_MS);
        assert_eq!(plan.tracks, vec![1, 2]);
        assert!(plan.assets);
        assert_eq!(album.touched_at, LEASE_MS + REDISPATCH_MS);
        // Past the stale limit the job fails and its callback is armed.
        let plan = meta.reconcile(&mut album, STALE_JOB_MS);
        assert!(plan.callback && plan.tracks.is_empty());
        assert_eq!(album.status(), JobStatus::Partial);
        assert_eq!(album.detail()["failure_reason"], "job_stalled");
        assert_eq!(
            album.detail()["tracks"][1]["last_error_code"],
            "job_stalled"
        );
        assert!(meta.active.is_empty());
        // A callback whose message was lost is redriven once it is overdue.
        assert_eq!(
            meta.reconcile(&mut album, STALE_JOB_MS + 1),
            Reconcile::default()
        );
        let plan = meta.reconcile(&mut album, STALE_JOB_MS + CALLBACK_REDRIVE_MS);
        assert!(plan.callback);
        assert_eq!(meta.watched(), vec!["j1".to_owned()]);
    }

    #[test]
    fn duplicate_track_numbers_get_unique_names() {
        let request = CreateRequest {
            kind: JobKind::Album,
            priority: Priority::Normal,
            id: "a1".into(),
            quality: 27,
            callback_url: None,
            max_retries: None,
            track_ids: None,
        };
        let track = |number| PlannedTrack {
            track_id: "1".into(),
            disc: 1,
            number,
            title: None,
            isrc: None,
        };
        let plan = Plan {
            title: None,
            upc: None,
            tracks: vec![track(1), track(1), track(0)],
            assets: vec![
                (AssetKind::Booklet, "https://x/1.pdf".into()),
                (AssetKind::Booklet, "https://x/2.pdf".into()),
            ],
        };
        let job = Job::new("j".into(), "owner".into(), &request, plan, 0);
        let stems: Vec<_> = job.tracks.iter().map(|track| track.stem.as_str()).collect();
        assert_eq!(stems, ["01-01", "track-002", "track-003"]);
        assert_eq!(job.assets[1].name, "booklet-2.pdf");
        assert_eq!(job.status(), JobStatus::Queued);
        assert_eq!(job.detail()["callback"], Value::Null);
    }
}
