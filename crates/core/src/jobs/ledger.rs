use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{CreateRequest, JobKind, Plan, Printed, Priority, LIVE_JOBS_IN_FLIGHT_LIMIT};
use crate::catalog::matching::release_code;

pub const LEASE_MS: u64 = 20 * 60 * 1_000;
pub const MAX_ATTEMPTS: u32 = 3;
pub const MAX_JOB_RETRIES: u32 = 6;
const TRANSFER_INTERVAL_MS: u64 = 2_000;
const LIVE_HOLD_MS: u64 = 3_000;
const LIVE_TRANSFERS: usize = 2;
/// Live queues, one transfer consumer each: the platform adds a second consumer to one queue
/// too slowly for a live track to wait on it.
pub const LIVE_LANES: u8 = LIVE_TRANSFERS as u8;
pub const MAX_RETRY_AFTER_SECONDS: u32 = 300;
pub const SESSION_CONFLICT_CODE: &str = "session_conflict";
pub const LEDGER_UNAVAILABLE_CODE: &str = "job_ledger_unavailable";
pub const MAX_LEDGER_RETRIES: u32 = 8;
/// Callers read it: the job is over, and what it was for is still to be done.
const LEDGER_RESTORED: &str = "ledger_restored";

pub fn track_retry_delay(attempt: u32, jitter: f64, retry_after: u32) -> u32 {
    let base = 8 << attempt.saturating_sub(1).min(5);
    let delay = base + (f64::from(base) * jitter.clamp(0.0, 1.0) / 2.0) as u32;
    delay.max(retry_after).min(MAX_RETRY_AFTER_SECONDS)
}

// Keep the serialized lock shared with older workers. It never authorizes a cache read.
fn transfer_lock(id: &str, quality: u8) -> Option<String> {
    let id = id.parse::<u64>().ok().filter(|&id| id > 0)?;
    Some(format!("audio/v1/{id}/{quality}"))
}
pub const CALLBACK_ATTEMPTS: u32 = 8;
pub const STALE_JOB_MS: u64 = 12 * 60 * 60 * 1_000;
pub const REDISPATCH_MS: u64 = 30 * 60 * 1_000;
pub const CALLBACK_CLAIM_MS: u64 = 60 * 1_000;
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

pub const SOURCE_ETAG_METADATA: &str = "source-etag";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UploadCheckpoint {
    pub file: StoredFile,
    pub etag: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handoff: bool,
}

impl UploadCheckpoint {
    pub fn matches(&self, size: u64, etag: &str) -> bool {
        self.file.bytes == size && self.etag == etag
    }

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    printed: Option<Printed>,
    pub isrc: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restriction: Option<String>,
    #[serde(default)]
    pub upload: Option<UploadCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<TransferCheckpoint>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub ledger_retries: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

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
    fn recording_code(&self) -> Option<String> {
        self.isrc.as_deref().and_then(super::album_isrc)
    }

    pub fn matches_source(&self, id: &str, isrc: Option<&str>) -> bool {
        super::recording_key(&self.track_id) == super::recording_key(id)
            && self
                .recording_code()
                .is_none_or(|expected| isrc.and_then(super::album_isrc).as_ref() == Some(&expected))
    }

    pub fn file_stem(&self, token: u64) -> String {
        match self.upload {
            Some(_) => format!("{}-{token}", self.stem),
            None => self.stem.clone(),
        }
    }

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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct SourceVersion {
    pub bytes: u64,
    pub etag: String,
    pub format_id: u8,
}

/// Part numbers are implicit and start at one.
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

    pub fn next_part(&self) -> Option<u16> {
        u16::try_from(self.parts.len() + 1).ok()
    }

    pub fn numbered_parts(&self) -> impl Iterator<Item = (u16, &str)> {
        self.parts
            .iter()
            .zip(1..)
            .map(|(etag, number)| (number, etag.as_str()))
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
    pub next_at: Option<u64>,
    pub claimed_until: Option<u64>,
    pub claim_token: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Job {
    pub id: String,
    pub key: String,
    #[serde(default)]
    pub key_sha256: String,
    kind: JobKind,
    #[serde(default)]
    pub priority: Priority,
    #[serde(default)]
    playlist: bool,
    pub catalog_id: String,
    pub quality: u8,
    pub title: Option<String>,
    // Absent on older jobs, which then prove only their own catalog ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    printed: Option<Printed>,
    pub upc: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    album_incomplete: bool,
    // Older jobs could have the right plan but copy files tagged for a different position.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    position_scoped_audio: bool,
    pub created_at: u64,
    #[serde(default)]
    pub retry_started_at: Option<u64>,
    #[serde(default)]
    pub output_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_until: Option<u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    /// A start created or joined this job, so its caller can settle it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_start: bool,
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

/// Tags checked against the job's recording, release and position. Only [`Job::delivery_tags`]
/// makes them, so retained audio cannot take the tags of an unchecked catalog lookup.
#[derive(Debug)]
pub struct DeliveryTags(crate::tagger::Tags);

impl DeliveryTags {
    pub fn fingerprint(&self) -> String {
        self.0.fingerprint()
    }

    pub fn into_tags(self) -> crate::tagger::Tags {
        self.0
    }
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
                    printed: track.printed,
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
            printed: plan.printed,
            upc: plan.upc,
            album_incomplete: plan.album_incomplete,
            position_scoped_audio: request.kind == JobKind::Album,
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
            has_start: false,
        }
    }

    pub fn kind(&self) -> JobKind {
        if self.playlist {
            JobKind::Playlist
        } else {
            self.kind
        }
    }

    fn edition_title(&self) -> Option<&str> {
        let printed = self.printed.as_ref()?.title.as_str();
        (Some(printed) != self.title.as_deref()).then_some(printed)
    }

    pub fn audio_key(&self, index: usize) -> Option<String> {
        let task = self.tracks.get(index)?;
        let id = task.track_id.parse::<u64>().ok().filter(|&id| id > 0)?;
        let quality = self.quality;
        // A copy delivers the tagged object verbatim, including the album and slot.
        if self.kind() == JobKind::Album {
            let mut release = match release_code(self.upc.as_deref()) {
                Some(upc) => format!("upc-{upc}"),
                None => format!("album-{}", self.catalog_id),
            };
            if let Some(title) = self.edition_title() {
                release.push('/');
                release.push_str(&super::hex(&Sha256::digest(title)));
            }
            let slot = format!("{release}/{}/{}", task.disc, task.number);
            return Some(match task.recording_code() {
                Some(code) => format!("audio/v3/{id}/{quality}/{code}/{slot}"),
                None => format!(
                    "tmp/audio/v3/{}/{index}/{id}/{quality}/{slot}",
                    self.output_id()
                ),
            });
        }
        Some(match task.recording_code() {
            Some(code) => format!("audio/v2/{id}/{quality}/{code}"),
            // Without a recording code only this job's own copy and retry can use the bytes.
            None => format!("tmp/audio/{}/{index}/{id}/{quality}", self.output_id()),
        })
    }

    /// The track lookup can describe another occurrence of a repeated recording.
    /// Use the album plan for placement on both the initial write and later tag repairs.
    pub fn delivery_tags(
        &self,
        index: usize,
        source: &crate::catalog::upstream::Track,
        mut tags: crate::tagger::Tags,
    ) -> Option<DeliveryTags> {
        let task = self.tracks.get(index)?;
        if !task.matches_source(&source.id.to_string(), source.isrc.as_deref()) {
            return None;
        }
        if self.kind() != JobKind::Album {
            return Some(DeliveryTags(tags));
        }

        let album = source.album.as_deref();
        let upc = album.and_then(|a| a.upc.as_ref()).map(ToString::to_string);
        let embedded = release_code(upc.as_deref());
        let tagged = release_code(tags.upc.as_deref());
        let planned = release_code(self.upc.as_deref());
        // The embedded album and supplemental tag lookup must agree with the plan.
        let release = planned.or(embedded).or(tagged);
        if [embedded, tagged]
            .into_iter()
            .flatten()
            .any(|code| Some(code) != release)
        {
            return None;
        }
        if album.is_some_and(|a| a.id.to_string() != self.catalog_id)
            && (planned.is_none() || planned != embedded.or(tagged))
        {
            return None;
        }
        if planned.is_some() {
            tags.upc = self.upc.as_deref().map(|s| s.trim().to_owned());
        } else if tagged.is_none() {
            tags.upc = upc;
        }
        if tags.album.is_none() || (!tags.album_has_version && tags.album == self.title) {
            tags.album = self
                .edition_title()
                .or(self.title.as_deref())
                .map(str::to_owned);
        }
        if tags.disc_number.unwrap_or(1) != task.disc {
            tags.track_total = None;
        }
        tags.disc_total = tags.disc_total.filter(|&total| total >= task.disc);
        tags.track_total = tags.track_total.filter(|&total| total >= task.number);
        tags.disc_number = Some(task.disc);
        tags.track_number = Some(task.number);
        Some(DeliveryTags(tags))
    }

    /// Can this candidate satisfy the requested selection and its known recording codes?
    pub fn same_album_selection(&self, other: &Self) -> bool {
        use super::{recording_key, AlbumRecordings};

        if !self.position_scoped_audio
            || !other.position_scoped_audio
            || self.album_incomplete != other.album_incomplete
            || self.tracks.len() != other.tracks.len()
        {
            return false;
        }
        let same_id = self.catalog_id == other.catalog_id;
        let same_release = match release_code(other.upc.as_deref()) {
            Some(expected) => release_code(self.upc.as_deref()) == Some(expected),
            None => same_id,
        };
        // Editions can share a barcode. Another catalog ID must also print the same titles.
        let same_print =
            |a: &Option<Printed>, b: &Option<Printed>| same_id || (a.is_some() && a == b);
        if !same_release || !same_print(&self.printed, &other.printed) {
            return false;
        }

        // A repeated ID may have a code on only one row. Keep the two jobs' evidence separate.
        fn recordings(job: &Job) -> AlbumRecordings {
            let mut recordings = AlbumRecordings::default();
            for track in &job.tracks {
                recordings.observe(&track.track_id, track.isrc.as_deref());
            }
            recordings
        }
        let candidate = recordings(self);
        let requested = recordings(other);
        if !candidate.conflicts.is_empty() || !requested.conflicts.is_empty() {
            return false;
        }

        // A UPC alias can introduce new IDs, but a shared ID cannot move to another position.
        let mut positions = BTreeMap::new();
        let mut ids = std::collections::BTreeSet::new();
        for track in &self.tracks {
            if positions
                .insert((track.disc, track.number), track)
                .is_some()
            {
                return false;
            }
            if !same_id {
                ids.insert(recording_key(&track.track_id));
            }
        }
        other.tracks.iter().all(|track| {
            let Some(prior) = positions.remove(&(track.disc, track.number)) else {
                return false;
            };
            let left = recording_key(&prior.track_id);
            let right = recording_key(&track.track_id);
            if (same_id && prior.track_id != track.track_id)
                || (left != right && ids.contains(right))
                || !same_print(&prior.printed, &track.printed)
            {
                return false;
            }
            requested
                .codes
                .get(right)
                .is_none_or(|code| candidate.codes.get(left) == Some(code))
        })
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

    pub fn open_tracks(&self) -> usize {
        if self.cancelled || self.finished_at.is_some() {
            return 0;
        }
        self.count(TaskState::Queued) + self.count(TaskState::Running)
    }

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

    pub fn stored_file(&self, name: &str) -> Option<(&StoredFile, String)> {
        let file = self.files().find(|file| file.name == name)?;
        Some((file, super::object_key(self.output_id(), &file.name)))
    }

    pub fn summary(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.kind(),
            "catalog_id": self.catalog_id,
            "quality": self.quality,
            "priority": self.priority,
            "status": self.status(),
            "album_incomplete": self.album_incomplete,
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

    pub fn prunable(&self, cutoff: u64, now: u64) -> bool {
        self.started_at() < cutoff && self.replay_until.is_none_or(|until| until <= now)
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

pub fn callback_delay(attempts: u32) -> u32 {
    30u32.saturating_mul(1 << attempts.min(7)).min(3_600)
}

const DIRECT: &str = "";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Lease {
    pub job: String,
    pub track: usize,
    pub until: u64,
    pub token: u64,
    #[serde(default)]
    pub audio_key: Option<String>,
    #[serde(default)]
    recover_only: bool,
    #[serde(default)]
    discarded: bool,
    #[serde(default)]
    copy: bool,
    #[serde(default)]
    uncharged: bool,
    #[serde(default)]
    live: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ActiveJob {
    pub id: String,
    pub since: u64,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub lane: u8,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Meta {
    pub active: BTreeMap<String, Vec<ActiveJob>>,
    pub leases: Vec<Lease>,
    pub next_token: u64,
    pub callbacks: Vec<String>,
    #[serde(default)]
    pub next_transfer_at: u64,
    #[serde(default)]
    pub live_waiting_until: u64,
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
    Go { token: u64 },
    Wait,
    Later(u32),
    Recover { token: u64 },
    Exhausted,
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
    pub retry: bool,
    pub notify: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Claim {
    Go { token: u64 },
    Later(u32),
    Drop,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Reconcile {
    pub tracks: Vec<usize>,
    pub assets: bool,
    pub callback: bool,
}

impl Meta {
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

    /// Ends a job that a restore of the ledger brought back, and says whether its row changed. Its
    /// caller may know it as over, so nothing of it runs, joins, repeats or reports again. Its files
    /// stay, because it may have finished in the time that the ledger lost.
    pub fn retire(&mut self, job: &mut Job, now: u64) -> bool {
        let open = job.finished_at.is_none();
        if open {
            job.cancelled = true;
            self.abandon(job, LEDGER_RESTORED, now);
        }
        let reports = job.callback.state == CallbackState::Pending;
        if reports {
            job.callback = Callback::default();
        }
        self.callbacks.retain(|id| id != &job.id);
        for active in self.active.values_mut() {
            active.retain(|open| open.id != job.id);
        }
        open || reports
    }

    pub fn finish_cleanup(&mut self, id: &str, started_at: u64) -> bool {
        if self.cleanup.get(id).is_some_and(|&due| started_at >= due) {
            self.cleanup.remove(id);
            return true;
        }
        false
    }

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

    pub fn lane(&self, id: &str) -> u8 {
        self.active
            .values()
            .flatten()
            .find(|open| open.id == id)
            .map_or(0, |open| open.lane)
    }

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

    pub fn jobs_ahead(&self, job: &Job, now: u64) -> Vec<String> {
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

    pub fn retry(
        &mut self,
        job: &mut Job,
        ended_for_good: bool,
        max_jobs_in_flight: u32,
        output_id: String,
        now: u64,
    ) -> Retry {
        if ended_for_good {
            return Retry::NotRetryable;
        }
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
        let audio_key = transfer_lock(&task.track_id, job.quality).filter(|_| !copy);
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

    pub fn transfer_retry_after(&self, now: u64, live: bool) -> Option<u32> {
        let due = if live {
            self.next_transfer_at
        } else {
            self.next_transfer_at.max(self.live_waiting_until)
        };
        (due > now).then(|| seconds_until(due, now))
    }

    pub fn release_direct(&mut self, token: u64) {
        self.leases
            .retain(|lease| !(lease.job == DIRECT && lease.token == token));
    }

    pub fn complete(
        &mut self,
        job: &mut Job,
        index: usize,
        token: u64,
        outcome: Outcome,
        now: u64,
    ) -> Completion {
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

    pub fn claim_callback(&mut self, job: &mut Job, now: u64) -> Claim {
        let callback = &mut job.callback;
        if callback.state != CallbackState::Pending {
            return Claim::Drop;
        }
        if let Some(until) = callback.claimed_until.filter(|&until| until > now) {
            return Claim::Later(seconds_until(until, now));
        }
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

    pub fn record_callback(
        &mut self,
        job: &mut Job,
        token: u64,
        status: Option<u16>,
        now: u64,
    ) -> CallbackNext {
        let callback = &mut job.callback;
        if callback.state != CallbackState::Pending || callback.claim_token != Some(token) {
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
            callback.next_at = None;
            self.callbacks.retain(|id| id != &job.id);
        }
        next
    }

    pub fn redeliver_callback(&mut self, job: &mut Job, now: u64) -> bool {
        if job.callback.state != CallbackState::Failed || job.callback_url.is_none() {
            return false;
        }
        self.arm_callback(job, now);
        true
    }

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
mod bug_d746dd32;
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
            meta.retry(&mut job, false, 1, "unused".into(), now),
            Retry::Started(vec![0])
        );
        assert!(job.detail()["tracks"][0]["restriction"].is_null());
    }

    #[test]
    fn retry_reopens_only_failed_tracks_and_uses_one_key_slot() {
        let mut job = job("partial", 2, true);
        job.tracks[1].isrc = Some("ZZSYN2600002".into());
        let release = job.audio_key(1);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        assert_eq!(
            meta.retry(&mut job, false, 1, "unused".into(), 1),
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
        assert_eq!(
            meta.retry(&mut job, false, 1, "unused".into(), 2_002),
            Retry::Busy
        );
        assert_eq!(job, before);
        let now = STALE_JOB_MS + 2_002;
        assert_eq!(
            meta.retry(&mut job, false, 1, "unused".into(), now),
            Retry::Started(vec![1])
        );
        assert_eq!(
            meta.retry(&mut job, false, 1, "unused".into(), now),
            Retry::InProgress
        );
        assert_eq!(meta.jobs_in_flight(&job.key, now), 1);
        assert_eq!(job.tracks[0], before.tracks[0]);
        assert_eq!(job.assets, before.assets);
        assert_eq!(job.audio_key(1), release);
        assert_eq!(job.tracks[1].attempts, 0);
        assert_eq!(job.tracks[1].error, None);
        assert_eq!(job.failure_reason, None);
        assert_eq!(job.finished_at, None);
        assert_eq!((job.created_at, job.started_at()), (before.created_at, now));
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
            meta.retry(&mut job, false, 1, "unused".into(), now + 2),
            Retry::NotRetryable
        );
    }

    #[test]
    fn a_job_that_ended_for_good_is_never_reopened() {
        let mut failed = job("failed", 1, false);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&failed, 2, 0), Admission::Admitted);
        let token = go(&mut meta, &mut failed, 0, 0);
        meta.complete(&mut failed, 0, token, failure(false), 1);
        meta.complete_assets(&mut failed, cover(), 1);
        let mut cancelled = job("cancelled", 1, true);
        assert_eq!(meta.admit(&cancelled, 2, 1), Admission::Admitted);
        meta.cancel(&mut cancelled, 2);

        for mut job in [failed, cancelled] {
            let before = (meta.clone(), job.clone());
            assert_eq!(
                meta.retry(&mut job, true, 2, "unused".into(), 3),
                Retry::NotRetryable
            );
            assert_eq!((meta.clone(), job.clone()), before);
            assert!(matches!(
                meta.retry(&mut job, false, 2, "fresh".into(), 3),
                Retry::Started(_)
            ));
            let reopened = (meta.clone(), job.clone());
            assert_eq!(
                meta.retry(&mut job, true, 2, "unused".into(), 4),
                Retry::NotRetryable
            );
            assert_eq!((meta.clone(), job.clone()), reopened);
        }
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
            meta.retry(&mut job, false, 1, "fresh".into(), 2_002),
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

        assert!(!meta.cancel(&mut job, 2_002));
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
    fn a_job_that_a_restore_brought_back_does_nothing_more() {
        let mut job = job("restored", 2, true);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        let token = go(&mut meta, &mut job, 0, 0);
        meta.complete(&mut job, 0, token, stored("1.flac"), 1);
        let token = go(&mut meta, &mut job, 1, 2_000);

        assert!(meta.retire(&mut job, 2_001));
        assert_eq!(job.status(), JobStatus::Cancelled);
        assert_eq!(job.detail()["failure_reason"], LEDGER_RESTORED);
        assert!(meta.watched().is_empty() && meta.cleanup.is_empty());
        assert_eq!(meta.jobs_in_flight(&job.key, 2_001), 0);
        assert!(!meta.at_rest(&job, 2_000 + LEASE_MS));
        assert!(meta.at_rest(&job, 2_001 + LEASE_MS));

        let after = job.clone();
        assert!(!meta.can_checkpoint_track(&job, 1, token, 2_002));
        assert!(!meta.handoff(&mut job, 1, token, 2_002));
        let late = meta.complete(&mut job, 1, token, stored("2.flac"), 2_002);
        assert_eq!(late, Completion::default());
        for index in 0..2 {
            assert_eq!(meta.acquire(&mut job, index, 9, 9_000), Acquire::Skip);
            assert_eq!(meta.acquire_copy(&mut job, index, 9_000), Acquire::Skip);
        }
        let Outcome::Stored(cover) = stored("cover.jpg") else {
            unreachable!()
        };
        assert!(!meta.complete_assets(&mut job, vec![Ok(cover)], 9_000));
        assert_eq!(meta.claim_callback(&mut job, 9_000), Claim::Drop);
        assert!(!meta.redeliver_callback(&mut job, 9_000));
        assert_eq!(meta.reconcile(&mut job, STALE_JOB_MS), Reconcile::default());
        assert!(!meta.retire(&mut job, 9_000));
        assert_eq!(job, after);
        assert_eq!(job.files().count(), 1, "it may have finished before");
    }

    #[test]
    fn a_restored_notice_is_not_sent_again() {
        let mut job = job("reported", 1, true);
        let mut meta = Meta::default();
        meta.abandon(&mut job, "job_stalled", 1);
        assert_eq!(meta.watched(), ["reported"]);
        assert!(meta.retire(&mut job, 2));
        assert_eq!(meta.claim_callback(&mut job, 3), Claim::Drop);
        assert!(meta.watched().is_empty());
        assert_eq!((job.cancelled, job.finished_at), (false, Some(1)));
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
            printed: Some(Printed {
                title: "Synthetic".into(),
                hidden: None,
            }),
            upc: Some("0035100000000".into()),
            tracks: (1..=tracks)
                .map(|number| PlannedTrack {
                    track_id: format!("{number}"),
                    disc: 1,
                    number,
                    title: None,
                    printed: Some(Printed {
                        title: "Track".into(),
                        hidden: None,
                    }),
                    isrc: None,
                })
                .collect(),
            assets: vec![(AssetKind::Cover, "https://images.example/c.jpg".into())],
            album_incomplete: false,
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
        let third = job("j3", 1, false);
        assert_eq!(meta.admit(&third, 1, 0), Admission::Busy { in_flight: 1 });
        assert_eq!(meta.admit(&third, 1, STALE_JOB_MS), Admission::Admitted);
    }

    #[test]
    fn direct_downloads_share_the_account_cap_with_job_transfers() {
        let mut meta = Meta::default();
        let mut job = job("a", 2, false);
        let transfer = go(&mut meta, &mut job, 0, 0);
        assert_eq!(meta.acquire_direct(1, TRANSFER_INTERVAL_MS), None);
        let direct = meta
            .acquire_direct(2, TRANSFER_INTERVAL_MS)
            .expect("one slot left");
        assert_eq!(meta.acquire_direct(2, TRANSFER_INTERVAL_MS), None);
        assert_eq!(
            meta.acquire(&mut job, 1, 2, TRANSFER_INTERVAL_MS),
            Acquire::Wait
        );
        meta.release_direct(transfer);
        meta.release_direct(direct + 100);
        assert_eq!(meta.in_flight(), 2);
        meta.release_direct(direct);
        assert!(matches!(
            meta.acquire(&mut job, 1, 2, 2 * TRANSFER_INTERVAL_MS),
            Acquire::Go { .. }
        ));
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
        let transfer = go(&mut meta, &mut album, 0, 0);
        assert_eq!(meta.acquire(&mut album, 1, 1, 100), Acquire::Wait);
        let first = copy_go(&mut meta, &mut album, 1, 100);
        let second = copy_go(&mut meta, &mut album, 2, 101);
        assert_eq!(meta.in_flight(), 3);
        assert_eq!(meta.transfers_in_flight(), 1);
        assert_eq!(meta.acquire_copy(&mut album, 1, 102), Acquire::Wait);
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
        let transfer = go(&mut meta, &mut album, 1, 1);
        meta.complete(&mut album, 0, copy, stored("01-01.flac"), 5);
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
    fn a_lease_after_a_recorded_upload_writes_under_its_own_name() {
        let mut album = job("j1", 1, false);
        let track = &mut album.tracks[0];
        assert_eq!(track.file_stem(7), track.stem);
        track.upload = Some(handed_off_upload(false));
        let recorded = track.upload.as_ref().map(|upload| upload.file.name.clone());
        assert_ne!(Some(format!("{}.flac", track.file_stem(7))), recorded);
        assert_ne!(track.file_stem(7), track.file_stem(8));
    }

    #[test]
    fn a_handoff_frees_the_transfer_slot_and_the_copy_finishes_the_track_once() {
        let mut meta = Meta::default();
        let mut album = job("album", 2, false);
        meta.admit(&album, 1, 0);
        let transfer = go(&mut meta, &mut album, 0, 0);
        album.tracks[0].attempts = MAX_ATTEMPTS;
        album.retries_used = MAX_JOB_RETRIES;
        let upload = handed_off_upload(true);
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, upload.clone(), 5));
        assert_eq!(meta.acquire(&mut album, 1, 1, 6), Acquire::Wait);

        assert!(meta.handoff(&mut album, 0, transfer, 10));
        assert_eq!(album.tracks[0].state, TaskState::Running);
        assert_eq!(meta.in_flight(), 0);
        assert_eq!(album.status(), JobStatus::Running);
        go(&mut meta, &mut album, 1, TRANSFER_INTERVAL_MS);
        assert!(!meta.handoff(&mut album, 0, transfer, 11));
        assert_eq!(
            meta.complete(&mut album, 0, transfer, failure(true), 12),
            Completion::default()
        );

        let copy = copy_go(&mut meta, &mut album, 0, 20);
        assert_eq!(album.tracks[0].attempts, MAX_ATTEMPTS);
        assert_eq!(album.retries_used, MAX_JOB_RETRIES);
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
        assert!(!meta.handoff(&mut album, 0, transfer, 1));
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(false), 2));
        assert!(!meta.handoff(&mut album, 0, transfer, 3));
        assert!(meta.checkpoint_upload(&mut album, 0, transfer, handed_off_upload(true), 4));
        assert!(!meta.handoff(&mut album, 0, transfer + 1, 5));
        assert!(!meta.handoff(&mut album, 0, transfer, LEASE_MS));
        assert_eq!(meta.in_flight(), 1);
        for lease in &mut meta.leases {
            lease.discarded = true;
        }
        assert!(!meta.handoff(&mut album, 0, transfer, 6));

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
    fn album_reuse_checks_padded_upcs_in_either_direction() {
        let first = job("first", 1, false);
        for (code, expected) in [(" 035100000000 ", true), (" 0035100000001 ", false)] {
            let mut other = job("other", 1, false);
            other.upc = Some(code.into());
            assert_eq!(first.same_album_selection(&other), expected);
            assert_eq!(other.same_album_selection(&first), expected);
            other.catalog_id = "alias".into();
            assert_eq!(first.same_album_selection(&other), expected);
            assert_eq!(other.same_album_selection(&first), expected);
        }
    }

    #[test]
    fn a_fresh_source_must_confirm_the_planned_recording() {
        let mut album = job("album", 1, false);
        let track = &mut album.tracks[0];
        assert!(track.matches_source("1", None));
        track.isrc = Some("ZZSYN2600001".into());
        assert!(track.matches_source("001", Some(" zz-syn-26-00001 ")));
        assert!(!track.matches_source("2", Some("ZZSYN2600001")));
        assert!(!track.matches_source("1", Some("ZZSYN2600002")));
        assert!(!track.matches_source("1", None));
    }

    #[test]
    fn album_tags_use_the_planned_occurrence_and_reject_conflicting_editions() {
        use crate::catalog::{tags::track_tags, upstream::Track};

        let mut album = job("album", 1, false);
        album.tracks[0].disc = 2;
        album.tracks[0].number = 3;
        let mut source: Track = serde_json::from_value(json!({
            "id": 1, "title": "Repeat", "media_number": 1, "track_number": 1,
            "album": {"id": "alias", "title": "Synthetic", "upc": "35100000000",
                      "tracks_count": 4, "media_count": 1}
        }))
        .unwrap();
        let tags = album
            .delivery_tags(0, &source, track_tags(&source, None))
            .unwrap()
            .into_tags();
        assert_eq!((tags.disc_number, tags.track_number), (Some(2), Some(3)));
        assert_eq!((tags.disc_total, tags.track_total), (None, None));
        assert_eq!(tags.upc, album.upc);
        let mut conflict = track_tags(&source, None);
        conflict.upc = Some("35100000001".into());
        assert!(album.delivery_tags(0, &source, conflict).is_none());
        source.album.as_mut().unwrap().upc = None;
        assert!(album
            .delivery_tags(0, &source, track_tags(&source, None))
            .is_none());
    }

    #[test]
    fn a_barcode_alias_needs_the_same_delivered_titles_and_versions() {
        use crate::catalog::{tags::track_tags, upstream::Track};

        // Editions share a barcode and recording and differ only in the album's or track's
        // title and version. Returns the job and the title its delivered file shows.
        let edition = |id: u32, album: bool, title: Option<&str>, version: Option<&str>| {
            let mut release =
                json!({"id": id.to_string(), "title": "Album", "upc": "0600123000118"});
            let mut track =
                json!({"id": id + 1, "title": "Song", "isrc": "ZZSYN2604001", "track_number": 1});
            let named = if album { &mut release } else { &mut track };
            named["title"] = json!(title);
            named["version"] = json!(version);
            track["album"] = release.clone();
            release["tracks"] = json!({"items": [track]});
            let request = CreateRequest {
                kind: JobKind::Album,
                priority: Priority::Normal,
                id: id.to_string(),
                quality: 6,
                callback_url: None,
                max_retries: None,
                track_ids: None,
            };
            let plan = super::super::plan(request.kind, &request.id, &release, None).unwrap();
            let job = Job::new(id.to_string(), "owner".into(), &request, plan, 0);
            let shown = serde_json::from_value::<Track>(track)
                .ok()
                .and_then(|source| {
                    let tags = job
                        .delivery_tags(0, &source, track_tags(&source, None))?
                        .into_tags();
                    if album {
                        tags.album
                    } else {
                        tags.title
                    }
                });
            (job, shown)
        };

        let live = Some("Live");
        let song = Some("Song");
        let aliases = [
            ((song, None), (song, None)),
            ((song, live), (Some("Song (Live)"), None)),
            ((song, Some(" Live ")), (Some("Song (Live)"), None)),
            ((song, Some(" ")), (song, None)),
        ];
        let different_tags = [
            ((song, None), (Some("Other"), None)),
            ((Some("Alive"), live), (Some("Alive (Live)"), None)),
            (
                (Some("Live Forever"), live),
                (Some("Live Forever (Live)"), None),
            ),
            ((song, live), (song, Some("LIVE"))),
            ((Some("song"), None), (song, None)),
            ((Some("Song "), None), (song, None)),
        ];
        // The title already names the version, so the tags hide which edition this is.
        let hidden_version = [
            ((Some("Alive"), live), (Some("Alive"), None)),
            ((Some("Song (Live)"), live), (Some("Song (Live)"), None)),
        ];
        for album in [true, false] {
            for (pairs, same_tags, reuse) in [
                (&aliases[..], true, true),
                (&different_tags[..], false, false),
                (&hidden_version[..], true, false),
            ] {
                for &(left, right) in pairs {
                    let case = format!("album={album} {left:?} {right:?}");
                    let (first, shown) = edition(830_100, album, left.0, left.1);
                    let (second, other) = edition(830_200, album, right.0, right.1);
                    assert!(shown.is_some(), "{case}");
                    assert_eq!(shown == other, same_tags, "{case}");
                    assert_eq!(first.same_album_selection(&second), reuse, "{case}");
                    assert_eq!(second.same_album_selection(&first), reuse, "{case}");
                    assert!(second.same_album_selection(&second), "{case}");
                }
            }
            for title in [None, Some(" ")] {
                let (first, _) = edition(830_100, album, title, None);
                let (second, _) = edition(830_200, album, title, None);
                assert!(
                    !first.same_album_selection(&second),
                    "album={album} {title:?}"
                );
                assert!(
                    second.same_album_selection(&second),
                    "album={album} {title:?}"
                );
            }
        }
    }

    #[test]
    fn older_album_jobs_remain_readable_without_becoming_new_delivery_candidates() {
        let current = job("current", 1, false);
        let mut stored = serde_json::to_value(&current).unwrap();
        stored
            .as_object_mut()
            .unwrap()
            .remove("position_scoped_audio");
        stored["recording_scoped_audio"] = json!(true);
        let prior: Job = serde_json::from_value(stored).unwrap();
        assert_eq!(prior.summary(), current.summary());
        assert!(!prior.same_album_selection(&current));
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
        let second = go(&mut meta, &mut album, 0, LEASE_MS);
        for outcome in [failure(false), stored("stale.flac")] {
            let ignored = meta.complete(&mut album, 0, first, outcome, LEASE_MS + 2);
            assert_eq!(ignored, Completion::default());
        }
        assert_eq!(album.tracks[0].state, TaskState::Running);
        assert_eq!(meta.in_flight(), 1);
        meta.complete(&mut album, 0, second, stored("01-01.flac"), LEASE_MS + 3);
        assert_eq!(album.tracks[0].state, TaskState::Done);
        assert_eq!(meta.in_flight(), 0);
    }

    #[test]
    fn a_late_delivery_finishes_a_track_nobody_else_holds_exactly_once() {
        let mut meta = Meta::default();
        let mut album = job("j1", 1, true);
        meta.admit(&album, 1, 0);
        meta.complete_assets(&mut album, cover(), 0);
        let token = go(&mut meta, &mut album, 0, 0);
        // A refusal would still acknowledge the queue message and leave the track to the sweep.
        let late = meta.complete(&mut album, 0, token, stored("01-01.flac"), LEASE_MS);
        assert!(late.notify);
        assert_eq!(album.status(), JobStatus::Done);
        let finished = (album.clone(), meta.clone());
        let repeat = meta.complete(&mut album, 0, token, stored("again.flac"), LEASE_MS + 1);
        assert_eq!(repeat, Completion::default());
        assert_eq!((album, meta), finished);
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
        assert!(
            !meta
                .complete(&mut album, 1, token, stored("01-02.flac"), 20_000)
                .notify
        );
        assert!(!meta.complete_assets(&mut album, vec![Err("cover_unavailable".into())], 20_000));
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
        assert_eq!(checkpoint.next_part(), Some(2));
        assert!(!job.detail().to_string().contains("multipart-id"));
        assert!(!meta.checkpoint_transfer(&mut job, 0, first, None, now));
        assert_eq!(job.tracks[0].transfer.as_ref(), Some(&checkpoint));
        assert!(meta.checkpoint_transfer(&mut job, 0, next, None, now));
        assert!(job.tracks[0].transfer.is_none());
        checkpoint.parts.push("part-two".into());
        assert_eq!(checkpoint.offset(), part_bytes + 32);
        assert_eq!(
            checkpoint.numbered_parts().collect::<Vec<_>>(),
            [(1, "part-one"), (2, "part-two")]
        );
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
    fn a_job_serves_only_a_file_it_recorded_under_its_output_prefix() {
        let mut job = job("j1", 1, false);
        job.output_id = Some("first-run".into());
        job.tracks[0].file = Some(StoredFile {
            name: "01-01-7.flac".into(),
            bytes: 10,
            content_type: "audio/flac".into(),
            format_id: Some(27),
        });
        assert!(job.stored_file("01-01.flac").is_none());
        let (file, key) = job.stored_file("01-01-7.flac").unwrap();
        assert_eq!(file.content_type, "audio/flac");
        assert_eq!(key, "jobs/first-run/01-01-7.flac");
    }

    #[test]
    fn a_job_is_kept_until_retention_and_its_newest_replay_record_expire() {
        let mut job = job("j1", 1, false);
        let cutoff = job.started_at() + 1;
        assert!(!job.prunable(job.started_at(), cutoff));
        assert!(job.prunable(cutoff, cutoff));
        job.replay_until = Some(cutoff + 5);
        assert!(!job.prunable(cutoff, cutoff + 4));
        assert!(job.prunable(cutoff, cutoff + 5));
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
        assert!(meta.redeliver_callback(&mut album, 12_000));
        let again = claim(&mut meta, &mut album, 12_000);
        assert_eq!(
            meta.record_callback(&mut album, again, Some(503), 12_000),
            CallbackNext::Stop
        );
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
        assert_eq!(meta.in_flight(), 1);
        assert!(meta.active.is_empty());
    }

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

        let token = go(&mut meta, &mut first, 0, 5_000);
        let snapshot = jobs(&first, &second, &third);
        let refs: Vec<&Job> = snapshot.iter().collect();
        assert_eq!(first.open_tracks(), 3);
        assert_eq!(ahead(&meta, &refs, &second, 5_000), 3);
        meta.complete(&mut first, 0, token, stored("01-01.flac"), 5_500);
        let snapshot = jobs(&first, &second, &third);
        let refs: Vec<&Job> = snapshot.iter().collect();
        assert_eq!(ahead(&meta, &refs, &second, 6_000), 2);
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
        assert!(!meta.cancel(&mut first, 3));
        assert!(first.cancelled);
        assert_eq!(first.open_tracks(), 0);
        assert_eq!(meta.jobs_ahead(&third, 4), ["j2"]);
        assert!(meta.jobs_ahead(&third, STALE_JOB_MS + 1).is_empty());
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
    fn manual_retry_completion_survives_restart_and_a_late_success() {
        let mut meta = Meta::default();
        let mut album = job("manual", 1, true);
        assert_eq!(meta.admit(&album, 1, 0), Admission::Admitted);
        let first = go(&mut meta, &mut album, 0, 0);
        meta.complete_assets(&mut album, cover(), 1);
        assert!(
            meta.complete(&mut album, 0, first, failure(false), 2)
                .notify
        );
        let stale = claim(&mut meta, &mut album, 3);

        assert_eq!(
            meta.retry(&mut album, false, 1, "unused".into(), 4),
            Retry::Started(vec![0])
        );
        let retry = go(&mut meta, &mut album, 0, 2_000);
        assert!(
            meta.complete(&mut album, 0, retry, stored("new"), 2_001)
                .notify
        );

        // Restart with the replacement callback queued but not yet claimed.
        let saved = serde_json::to_vec(&(meta, album)).unwrap();
        let (mut meta, mut album): (Meta, Job) = serde_json::from_slice(&saved).unwrap();
        assert_eq!(album.status(), JobStatus::Done);
        assert_eq!(album.tracks[0].file.as_ref().unwrap().name, "new");
        assert_eq!(album.callback.state, CallbackState::Pending);
        assert_eq!(album.callback.attempts, 0);
        assert_eq!(meta.callbacks, ["manual"]);
        let current = claim(&mut meta, &mut album, 2_002);
        assert_ne!(current, stale);
        let pending = album.clone();
        assert_eq!(
            meta.record_callback(&mut album, stale, Some(200), 2_003),
            CallbackNext::Stop
        );
        assert_eq!(album, pending);
        assert!(matches!(
            meta.claim_callback(&mut album, 2_003),
            Claim::Later(_)
        ));
        assert_eq!(meta.callbacks, ["manual"]);
        assert_eq!(
            meta.complete(&mut album, 0, retry, stored("duplicate"), 2_004),
            Completion::default()
        );
        assert_eq!(album, pending);

        assert_eq!(
            meta.record_callback(&mut album, current, Some(204), 2_005),
            CallbackNext::Stop
        );
        assert_eq!(album.callback.state, CallbackState::Delivered);
        assert_eq!(album.callback.attempts, 1);
        assert_eq!(album.callback.last_status, Some(204));
        assert_eq!(album.tracks, pending.tracks);
        let delivered = album.clone();
        for token in [stale, current] {
            assert_eq!(
                meta.record_callback(&mut album, token, Some(200), 2_006),
                CallbackNext::Stop
            );
            assert_eq!(album, delivered);
        }
        assert!(meta.callbacks.is_empty());
        assert_eq!(meta.claim_callback(&mut album, 2_007), Claim::Drop);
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
        assert_eq!(meta.reconcile(&mut album, 10), Reconcile::default());
        assert_eq!(
            meta.reconcile(&mut album, LEASE_MS - 1),
            Reconcile::default()
        );
        let plan = meta.reconcile(&mut album, LEASE_MS + REDISPATCH_MS);
        assert_eq!(plan.tracks, vec![1, 2]);
        assert!(plan.assets);
        assert_eq!(album.touched_at, LEASE_MS + REDISPATCH_MS);
        let plan = meta.reconcile(&mut album, STALE_JOB_MS);
        assert!(plan.callback && plan.tracks.is_empty());
        assert_eq!(album.status(), JobStatus::Partial);
        assert_eq!(album.detail()["failure_reason"], "job_stalled");
        assert_eq!(
            album.detail()["tracks"][1]["last_error_code"],
            "job_stalled"
        );
        assert!(meta.active.is_empty());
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
            printed: None,
            isrc: None,
        };
        let plan = Plan {
            title: None,
            printed: None,
            upc: None,
            tracks: vec![track(1), track(1), track(0)],
            assets: vec![
                (AssetKind::Booklet, "https://x/1.pdf".into()),
                (AssetKind::Booklet, "https://x/2.pdf".into()),
            ],
            album_incomplete: false,
        };
        let job = Job::new("j".into(), "owner".into(), &request, plan, 0);
        let stems: Vec<_> = job.tracks.iter().map(|track| track.stem.as_str()).collect();
        assert_eq!(stems, ["01-01", "track-002", "track-003"]);
        assert_eq!(job.assets[1].name, "booklet-2.pdf");
        assert_eq!(job.status(), JobStatus::Queued);
        assert_eq!(job.detail()["callback"], Value::Null);
    }
}
