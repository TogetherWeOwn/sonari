//! Keep one reusable track per requested quality. Refresh its tags from the retained audio.
//! Each signed link authorizes only the separately named, expiring job copy. The copy is
//! one streamed R2 write, so its bytes never pass through the Worker.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use catalog_core::jobs::{
    object_key, single_part_md5, track_cache_key, Job, R2Usage, StoredFile, UploadCheckpoint,
    SOURCE_ETAG_METADATA,
};
use catalog_core::tagger::{Format, Tags};
use catalog_core::track_file::FORMATS;
use futures_util::future::{select, Either};
use futures_util::StreamExt;
use worker::{Bucket, Delay, Env, FixedLengthStream, HttpMetadata, Object, ResponseBody};

use super::ledger::{self, Checkpointed, Command};
use super::source::{job_query, SourceError, TaggedTrack};
use super::transfer::Transfer;
use super::Task;
use super::{storage, CoverCache};
use crate::cost::{self, Phase};
use crate::{download, now_ms};

const TAG_REPAIR_AGE_MS: u64 = 60_000;
const OPEN_POLL_MS: u64 = 20;
const TAG_REFRESH_AGE_MS: u64 = 86_400_000;
/// A fill hands its copy to the copy queue only if the retained object stays servable as it
/// is for this much longer, so the copy consumer never sends the track back to the transfers.
const HANDOFF_FRESH_MS: u64 = 300_000;

struct CachedTrack {
    object: Object,
    format: Format,
    format_id: u8,
    tags_complete: bool,
    /// Digest of the tags in the stored file. Absent on files stored before it was recorded.
    tags_fingerprint: Option<String>,
    /// When a refresh last confirmed the stored tags without rewriting the object.
    checked_at: Option<u64>,
}

impl CachedTrack {
    fn refresh_due(&self, now: u64) -> bool {
        let uploaded = self.object.uploaded().as_millis();
        refresh_due(
            self.tags_complete,
            last_touch(uploaded, self.checked_at),
            now,
        )
    }

    /// Stream the retained bytes through the Worker for the tagger.
    fn into_tagged(self) -> Result<TaggedTrack, SourceError> {
        let storage_error = || SourceError::retryable("storage_error");
        let size = self.object.size();
        let stream = self
            .object
            .body()
            .ok_or_else(storage_error)?
            .stream()
            .map_err(|_| storage_error())?;
        Ok(TaggedTrack {
            body: FixedLengthStream::wrap(stream, size)
                .map(move |chunk| chunk.map_err(|_| storage_error()))
                .boxed_local(),
            format: self.format,
            format_id: self.format_id,
            tags_complete: self.tags_complete,
            tags_fingerprint: self.tags_fingerprint.unwrap_or_default(),
        })
    }

    /// A complete file already carries exactly these tags, so rewriting it would only
    /// stream the same bytes back through the Worker.
    fn has_tags(&self, fingerprint: &str) -> bool {
        has_tags(
            self.tags_complete,
            self.tags_fingerprint.as_deref(),
            fingerprint,
        )
    }
}

fn has_tags(complete: bool, stored: Option<&str>, fresh: &str) -> bool {
    complete && stored == Some(fresh)
}

/// A skipped refresh leaves the object untouched, so its check time lives in a marker.
fn last_touch(uploaded_at: u64, checked_at: Option<u64>) -> u64 {
    uploaded_at.max(checked_at.unwrap_or(0))
}

fn checked_key(key: &str) -> String {
    format!("{key}.checked")
}

async fn read_checked(bucket: &Bucket, key: &str, usage: &mut R2Usage) -> Option<u64> {
    usage.class_b += 1;
    let marker = bucket.head(checked_key(key)).await.ok()??;
    Some(marker.uploaded().as_millis())
}

/// Record that the stored tags were confirmed current. This is a few bytes, against the
/// full-file rewrite it replaces.
async fn write_checked(bucket: &Bucket, key: &str, usage: &mut R2Usage) {
    usage.class_a += 1;
    let _ = bucket
        .put(checked_key(key), Vec::<u8>::new())
        .execute()
        .await;
}

fn refresh_due(tags_complete: bool, uploaded_at: u64, now: u64) -> bool {
    let age = now.saturating_sub(uploaded_at);
    age >= if tags_complete {
        TAG_REFRESH_AGE_MS
    } else {
        TAG_REPAIR_AGE_MS
    }
}

/// Retained audio that can serve a track as it is: its tags are not due a refresh (an object
/// with incomplete tags passes only while that is recent) and serving it needs no upstream request.
pub(super) struct Retained(CachedTrack);

/// Look for retained audio that a job track can copy without a transfer. A missing, unreadable
/// or stale object is not an error here: the track takes the ordinary transfer path.
pub(super) async fn retained(
    env: &Env,
    job: &Job,
    index: usize,
    usage: &mut R2Usage,
) -> Option<Retained> {
    let task = job.tracks.get(index)?;
    // A recorded upload resumes through the ordinary path, except one a transfer handed on.
    if task.state.terminal() || task.upload.as_ref().is_some_and(|upload| !upload.handoff) {
        return None;
    }
    let bucket = env.bucket("DOWNLOADS").ok()?;
    let key = track_cache_key(&task.track_id, job.quality)?;
    let mut cached = read_track(&bucket, &key, job.quality, usage).await.ok()??;
    if cached.refresh_due(now_ms()) {
        cached.checked_at = read_checked(&bucket, &key, usage).await;
        if cached.refresh_due(now_ms()) {
            return None;
        }
    }
    Some(Retained(cached))
}

/// How a delivery left the track.
pub(super) enum Stored {
    /// The job copy exists. `true` when an earlier delivery had already written it.
    File(StoredFile, bool),
    /// The retained object is stored and its job copy of this many bytes was passed to the copy
    /// queue. The transfer lease is released and the track is still running.
    HandedOff(u64),
}

/// With `retained`, only the job copy is written: no fill and no tag refresh, so no upstream
/// request. Without it, the track is filled and refreshed as needed. A fill passes the job copy
/// on to the copy queue once the retained object is stored, unless that fails. `handed_off`
/// marks the copy delivery that finishes such a copy.
#[allow(
    clippy::too_many_arguments,
    reason = "the delivery state is passed as it is, not bundled for one caller"
)]
pub(super) async fn store_track(
    env: &Env,
    job: &Job,
    index: usize,
    token: u64,
    recover_only: bool,
    handed_off: bool,
    retained: Option<Retained>,
    usage: &mut R2Usage,
) -> Result<Stored, SourceError> {
    let task = &job.tracks[index];
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| SourceError::retryable("storage_unavailable"))?;
    // A handed-off copy is the first write of its object, so there is nothing to recover.
    if let Some(upload) = task.upload.as_ref().filter(|_| !handed_off) {
        usage.class_b += 1;
        let object = bucket
            .head(object_key(job.output_id(), &upload.file.name))
            .await
            .map_err(|_| SourceError::retryable("storage_error"))?;
        if object.is_some_and(|object| {
            let metadata = object.custom_metadata().unwrap_or_default();
            upload.matches_object(
                object.size(),
                &object.etag(),
                metadata.get(SOURCE_ETAG_METADATA).map(String::as_str),
            )
        }) {
            return Ok(Stored::File(upload.file.clone(), true));
        }
    }
    if recover_only {
        return Err(SourceError::fatal("retry_budget_exhausted"));
    }
    let key = track_cache_key(&task.track_id, job.quality)
        .ok_or_else(|| SourceError::fatal("invalid_identifier"))?;
    let copy_only = retained.is_some();
    let mut cached = match retained {
        Some(Retained(cached)) => {
            // A handed-off copy serves a fill that already counted as a miss.
            if !handed_off {
                crate::cost::cache(true);
            }
            cached
        }
        None => {
            get_or_fill(
                usage,
                async |usage| read_track(&bucket, &key, job.quality, usage).await,
                async |usage| {
                    storage::ensure_job_can_write(env, job).await?;
                    // The tag lookup (track and album metadata, cover) and the source transfer
                    // do not depend on each other, so they run together. Their times overlap
                    // in `phase_ms`.
                    let query = job_query()?;
                    let mut tag_usage = R2Usage::default();
                    // Every upstream call waits its turn on one pacing clock, and a live
                    // player waits for the source. The tags are needed only once the
                    // transfer ends, so a live track's first transfer takes its turns first.
                    let opened = Cell::new(!job.is_live() || task.transfer.is_some());
                    let result = overlap(
                        async {
                            while !opened.get() {
                                Delay::from(Duration::from_millis(OPEN_POLL_MS)).await;
                            }
                            cost::timed(
                                Phase::Tags,
                                download::prepare_tags(
                                    env,
                                    &task.track_id,
                                    &query,
                                    Some(&mut CoverCache::new(
                                        env,
                                        &bucket,
                                        &job.id,
                                        Some(index),
                                        &mut tag_usage,
                                    )),
                                ),
                            )
                            .await
                            .map_err(SourceError::from_upstream)
                        },
                        Transfer {
                            env,
                            bucket: &bucket,
                            job,
                            track: index,
                            token,
                            opened: &opened,
                        }
                        .open(usage),
                    )
                    .await;
                    usage.add(tag_usage);
                    let ((_, tags, complete), original) = match result {
                        Ok(both) => both,
                        Err((error, original)) => {
                            // A retryable failure leaves the finished original for the next
                            // delivery.
                            if let Some(key) = original
                                .and_then(|original| original.temporary_key)
                                .filter(|_| !error.retryable)
                            {
                                let _ = cost::timed(Phase::TmpDelete, bucket.delete(key)).await;
                            }
                            return Err(error);
                        }
                    };
                    let stream_error = if original.temporary_key.is_some() {
                        "storage_error"
                    } else {
                        "file_fetch_failed"
                    };
                    let result = async {
                        let track = cost::timed(
                            Phase::TagStart,
                            TaggedTrack::tag(
                                original.body,
                                original.format_id,
                                tags,
                                complete,
                                stream_error,
                            ),
                        )
                        .await?;
                        store_audio(env, job, &bucket, &key, track, usage).await
                    }
                    .await;
                    if let Some(key) = original
                        .temporary_key
                        .filter(|_| result.as_ref().err().is_none_or(|error| !error.retryable))
                    {
                        // Lifecycle also clears it if a delivery stops before this delete.
                        let _ = cost::timed(Phase::TmpDelete, bucket.delete(key)).await;
                    }
                    result
                },
            )
            .await?
        }
    };
    if !copy_only && cached.refresh_due(now_ms()) {
        cached.checked_at = read_checked(&bucket, &key, usage).await;
    }
    if !copy_only && cached.refresh_due(now_ms()) {
        storage::ensure_job_can_write(env, job).await?;
        let tags = cost::timed(
            Phase::Tags,
            download::prepare_tags(
                env,
                &task.track_id,
                &job_query()?,
                Some(&mut CoverCache::new(
                    env,
                    &bucket,
                    &job.id,
                    Some(index),
                    usage,
                )),
            ),
        )
        .await;
        if let Ok((_, tags, true)) = tags {
            let skipped = cached.has_tags(&tags.fingerprint());
            worker::console_log!(
                "{}",
                serde_json::json!({
                    "event": "retag",
                    "outcome": if skipped { "skipped" } else { "rewritten" },
                })
            );
            if skipped {
                write_checked(&bucket, &key, usage).await;
            } else {
                // The tagger reads from R2. The old object survives a failed rewrite, and either
                // version can serve the job. A vanished object is an error, never a new fill here.
                if let Ok(track) = retag(cached.into_tagged()?, tags).await {
                    let _ = store_audio(env, job, &bucket, &key, track, usage).await;
                }
                cached = read_track(&bucket, &key, job.quality, usage)
                    .await?
                    .ok_or_else(|| SourceError::retryable("storage_error"))?;
            }
        }
    }
    let source_etag = cached.object.etag();
    let size = cached.object.size();
    // The delivery that finishes a handed-off copy writes the file its transfer recorded,
    // provided the retained object is still the one that was recorded.
    let recorded = task
        .upload
        .as_ref()
        .filter(|upload| handed_off && upload.matches(size, &source_etag))
        .map(|upload| upload.file.clone());
    let file = match &recorded {
        Some(file) => file.clone(),
        None => {
            // A previous lease's upload can still commit. Its object key must stay distinct.
            let stem = match task.upload {
                Some(_) => format!("{}-{token}", task.stem),
                None => task.stem.clone(),
            };
            StoredFile {
                name: format!("{stem}.{}", cached.format.extension()),
                bytes: size,
                content_type: cached.format.mime().to_owned(),
                format_id: Some(cached.format_id),
            }
        }
    };
    storage::ensure_job_can_write(env, job).await?;
    let hand_off = !copy_only && !cached.refresh_due(now_ms().saturating_add(HANDOFF_FRESH_MS));
    if recorded.is_none() {
        let saved: Checkpointed = cost::timed(
            Phase::Checkpoint,
            ledger::call_idempotent(
                env,
                &Command::Checkpoint {
                    id: job.id.clone(),
                    track: index,
                    token,
                    upload: UploadCheckpoint {
                        file: file.clone(),
                        etag: source_etag.clone(),
                        handoff: hand_off,
                    },
                },
            ),
        )
        .await
        .map_err(|_| SourceError::retryable("job_ledger_unavailable"))?;
        if !saved.saved {
            return Err(SourceError::retryable("transfer_lease_lost"));
        }
    }
    if hand_off && hand_off_copy(env, job, index, token).await? {
        return Ok(Stored::HandedOff(size));
    }
    cost::timed(
        Phase::Copy,
        copy_track(
            &bucket,
            &object_key(job.output_id(), &file.name),
            cached.object,
            &file.content_type,
            source_etag,
            usage,
        ),
    )
    .await?;
    Ok(Stored::File(file, false))
}

/// Queue the job copy on the copy queue, then end this delivery's transfer lease so the next
/// transfer can start. The queue goes first so the copy is never lost. `false` leaves the lease
/// held and the copy to this delivery: the queue refused the message or the ledger is
/// unreachable. A copy message that arrives before the lease ends waits and retries.
async fn hand_off_copy(
    env: &Env,
    job: &Job,
    index: usize,
    token: u64,
) -> Result<bool, SourceError> {
    cost::timed(Phase::Complete, async {
        let task = Task::Copy {
            job: job.id.clone(),
            track: index,
        };
        if super::send_to_copies(env, task).await.is_err() {
            return Ok(false);
        }
        let ended = ledger::call::<Checkpointed>(
            env,
            &Command::Handoff {
                id: job.id.clone(),
                track: index,
                token,
            },
        )
        .await;
        match ended {
            Ok(Checkpointed { saved: true }) => Ok(true),
            Ok(Checkpointed { saved: false }) => Err(SourceError::retryable("transfer_lease_lost")),
            Err(_) => Ok(false),
        }
    })
    .await
}

/// Run the tag lookup and the source transfer together. Whichever fails first ends the fill
/// and drops the other, so a failed lookup does not pay for a whole transfer: a transfer cut
/// off here resumes from its checkpoint on the next delivery. Only a tag failure that arrives
/// after the transfer finished hands the finished original back for cleanup.
async fn overlap<T, O>(
    tags: impl Future<Output = Result<T, SourceError>>,
    original: impl Future<Output = Result<O, SourceError>>,
) -> Result<(T, O), (SourceError, Option<O>)> {
    match select(pin!(tags), pin!(original)).await {
        Either::Left((Err(error), _)) | Either::Right((Err(error), _)) => Err((error, None)),
        Either::Left((Ok(tags), original)) => match original.await {
            Ok(original) => Ok((tags, original)),
            Err(error) => Err((error, None)),
        },
        Either::Right((Ok(original), tags)) => match tags.await {
            Ok(tags) => Ok((tags, original)),
            Err(error) => Err((error, Some(original))),
        },
    }
}

/// Write the job copy in one R2 request. The retained object's body is a known-length
/// stream that the runtime pipes into the new object.
async fn copy_track(
    bucket: &Bucket,
    key: &str,
    source: Object,
    content_type: &str,
    source_etag: String,
    usage: &mut R2Usage,
) -> Result<(), SourceError> {
    let storage_error = || SourceError::retryable("storage_error");
    let bytes = source.size();
    let Ok(ResponseBody::Stream(body)) = source.body().ok_or_else(storage_error)?.response_body()
    else {
        return Err(storage_error());
    };
    // A single-part source's ETag is its content MD5, so R2 can verify those copies.
    let md5 = single_part_md5(&source_etag);
    usage.class_a += 1;
    usage.bytes_written += bytes;
    let mut put = bucket
        .put(key, body)
        .http_metadata(HttpMetadata {
            content_type: Some(content_type.to_owned()),
            ..HttpMetadata::default()
        })
        .custom_metadata(HashMap::from([(
            SOURCE_ETAG_METADATA.to_owned(),
            source_etag,
        )]));
    if let Some(md5) = md5 {
        put = put.md5(md5);
    }
    let copy = put
        .execute()
        .await
        .map_err(|_| storage_error())?
        .ok_or_else(storage_error)?;
    if copy.size() != bytes {
        return Err(SourceError::retryable("storage_checksum_mismatch"));
    }
    Ok(())
}

async fn store_audio(
    env: &Env,
    job: &Job,
    bucket: &Bucket,
    key: &str,
    track: TaggedTrack,
    usage: &mut R2Usage,
) -> Result<(), SourceError> {
    let metadata = HashMap::from([
        ("format-id".to_owned(), track.format_id.to_string()),
        ("tags-complete".to_owned(), track.tags_complete.to_string()),
        ("tags-fingerprint".to_owned(), track.tags_fingerprint),
    ]);
    storage::upload_with_metadata(
        bucket,
        key,
        track.format.mime(),
        metadata,
        storage::job_body(env, job, track.body),
        usage,
    )
    .await?;
    Ok(())
}

async fn retag(track: TaggedTrack, tags: Tags) -> Result<TaggedTrack, SourceError> {
    let updated = TaggedTrack::tag(track.body, track.format_id, tags, true, "storage_error")
        .await
        .map_err(|_| SourceError::retryable("storage_error"))?;
    if updated.format != track.format {
        return Err(SourceError::fatal("invalid_cached_audio"));
    }
    Ok(updated)
}

/// The ledger holds the track/quality lease through this fill. A storage error is retryable,
/// but only a confirmed miss may open another upstream transfer.
async fn get_or_fill<T>(
    usage: &mut R2Usage,
    mut read: impl AsyncFnMut(&mut R2Usage) -> Result<Option<T>, SourceError>,
    fill: impl AsyncFnOnce(&mut R2Usage) -> Result<(), SourceError>,
) -> Result<T, SourceError> {
    let cached = read(usage).await?;
    crate::cost::cache(cached.is_some());
    if let Some(track) = cached {
        return Ok(track);
    }
    fill(usage).await?;
    read(usage)
        .await?
        .ok_or_else(|| SourceError::retryable("storage_error"))
}

async fn read_track(
    bucket: &Bucket,
    key: &str,
    quality: u8,
    usage: &mut R2Usage,
) -> Result<Option<CachedTrack>, SourceError> {
    let storage_error = || SourceError::retryable("storage_error");
    usage.class_b += 1;
    let Some(object) = bucket
        .get(key)
        .execute()
        .await
        .map_err(|_| storage_error())?
    else {
        return Ok(None);
    };
    let metadata = object.custom_metadata().map_err(|_| storage_error())?;
    let format_id = metadata
        .get("format-id")
        .and_then(|id| id.parse().ok())
        .filter(|id| FORMATS.contains(id) && *id <= quality)
        .ok_or_else(|| SourceError::fatal("invalid_cached_audio"))?;
    let format = match object.http_metadata().content_type.as_deref() {
        Some("audio/flac") => Format::Flac,
        Some("audio/mpeg") => Format::Mp3,
        _ => return Err(SourceError::fatal("invalid_cached_audio")),
    };
    Ok(Some(CachedTrack {
        tags_complete: metadata
            .get("tags-complete")
            .is_some_and(|value| value == "true"),
        tags_fingerprint: metadata.get("tags-fingerprint").cloned(),
        checked_at: None,
        object,
        format,
        format_id,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use futures_util::{stream, FutureExt, TryStreamExt};

    use super::*;

    /// Pending on the first poll only.
    async fn pause() {
        let mut paused = false;
        std::future::poll_fn(|_| {
            if std::mem::replace(&mut paused, true) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
    }

    /// Records when it is dropped, so a test can see a future was cancelled.
    struct Dropped<'a>(&'a Cell<bool>);

    impl Drop for Dropped<'_> {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }

    fn drive<F: Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};

        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..10 {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
        panic!("future did not finish");
    }

    #[test]
    fn overlapped_fill_starts_both_waits_before_either_finishes() {
        let started = Cell::new(0);
        let both = drive(overlap(
            async {
                started.set(started.get() + 1);
                pause().await;
                Ok::<_, SourceError>(started.get())
            },
            async {
                started.set(started.get() + 1);
                pause().await;
                Ok::<_, SourceError>(started.get())
            },
        ));
        assert_eq!(both, Ok((2, 2)));
    }

    #[test]
    fn a_tag_failure_cancels_the_transfer_that_is_still_running() {
        let (started, dropped) = (Cell::new(false), Cell::new(false));
        let result = drive(overlap(
            async {
                pause().await;
                Err::<u8, _>(SourceError::fatal("tags"))
            },
            async {
                let _guard = Dropped(&dropped);
                started.set(true);
                std::future::pending::<()>().await;
                Ok::<u8, SourceError>(0)
            },
        ));
        assert_eq!(result, Err((SourceError::fatal("tags"), None)));
        assert!(started.get() && dropped.get());
    }

    #[test]
    fn a_transfer_failure_cancels_the_tag_lookup_that_is_still_running() {
        let (started, dropped) = (Cell::new(false), Cell::new(false));
        let result = drive(overlap(
            async {
                let _guard = Dropped(&dropped);
                started.set(true);
                std::future::pending::<()>().await;
                Ok::<u8, SourceError>(0)
            },
            async {
                pause().await;
                Err::<u8, _>(SourceError::retryable("open"))
            },
        ));
        assert_eq!(result, Err((SourceError::retryable("open"), None)));
        assert!(started.get() && dropped.get());
    }

    #[test]
    fn a_tag_failure_after_the_transfer_finished_returns_the_original() {
        let result = drive(overlap(
            async {
                pause().await;
                pause().await;
                Err::<u8, _>(SourceError::fatal("tags"))
            },
            async { Ok::<u8, SourceError>(7) },
        ));
        assert_eq!(result, Err((SourceError::fatal("tags"), Some(7))));
    }

    #[test]
    fn jobs_reuse_complete_audio_by_track_and_requested_quality() {
        let tracks = RefCell::new(HashMap::new());
        let fills = Cell::new(0);
        for (id, quality, expected) in [("42", 6, 1), ("0042", 6, 1), ("42", 27, 2), ("43", 6, 3)] {
            let key = track_cache_key(id, quality).unwrap();
            let result = get_or_fill(
                &mut R2Usage::default(),
                async |_| Ok(tracks.borrow().get(&key).copied()),
                async |_| {
                    fills.set(fills.get() + 1);
                    tracks.borrow_mut().insert(key.clone(), expected);
                    Ok(())
                },
            )
            .now_or_never()
            .unwrap();
            assert_eq!(result, Ok(expected));
            assert_eq!(fills.get(), expected);
        }
    }

    #[test]
    fn a_storage_read_failure_cannot_trigger_an_upstream_transfer() {
        let error = SourceError::retryable("storage_error");
        let result = get_or_fill::<u8>(
            &mut R2Usage::default(),
            async |_| Err(error.clone()),
            async |_| panic!("a failed read is not a cache miss"),
        )
        .now_or_never()
        .unwrap();
        assert_eq!(result, Err(error));
    }

    #[test]
    fn incomplete_tags_are_due_for_repair_sooner() {
        assert!(!refresh_due(false, 10, 0));
        assert!(!refresh_due(false, 10, 10 + TAG_REPAIR_AGE_MS - 1));
        assert!(refresh_due(false, 10, 10 + TAG_REPAIR_AGE_MS));
        assert!(!refresh_due(true, 10, 10 + TAG_REFRESH_AGE_MS - 1));
        assert!(refresh_due(true, 10, 10 + TAG_REFRESH_AGE_MS));
    }

    #[test]
    fn only_audio_that_stays_servable_is_handed_to_the_copy_queue() {
        // A fresh object with complete tags serves a copy for a day; one with incomplete
        // tags needs a repair within a minute, which the copy queue would send back.
        const { assert!(HANDOFF_FRESH_MS >= TAG_REPAIR_AGE_MS) };
        assert!(!refresh_due(true, 10, 10 + HANDOFF_FRESH_MS));
        assert!(refresh_due(false, 10, 10 + HANDOFF_FRESH_MS));
    }

    #[test]
    fn a_skipped_refresh_is_not_due_again_within_the_refresh_age() {
        let uploaded = 10;
        let checked = uploaded + TAG_REFRESH_AGE_MS + 5;
        assert!(refresh_due(true, last_touch(uploaded, None), checked));
        assert!(!refresh_due(
            true,
            last_touch(uploaded, Some(checked)),
            checked + 1
        ));
        assert!(refresh_due(
            true,
            last_touch(uploaded, Some(checked)),
            checked + TAG_REFRESH_AGE_MS
        ));
        // A rewrite newer than the marker takes over.
        assert_eq!(last_touch(500, Some(100)), 500);
        assert_eq!(checked_key("audio/v1/42/6"), "audio/v1/42/6.checked");
    }

    #[test]
    fn unchanged_complete_tags_are_not_rewritten() {
        let fresh = Tags {
            title: Some("Song".to_owned()),
            ..Tags::default()
        }
        .fingerprint();
        let changed = Tags {
            title: Some("Song (Remaster)".to_owned()),
            ..Tags::default()
        }
        .fingerprint();
        assert!(has_tags(true, Some(&fresh), &fresh));
        assert!(!has_tags(true, Some(&changed), &fresh));
        // Files stored before the fingerprint existed, and incomplete files, are rewritten.
        assert!(!has_tags(true, None, &fresh));
        assert!(!has_tags(false, Some(&fresh), &fresh));
    }

    #[test]
    fn refresh_replaces_tags_using_only_cached_audio() {
        for (format, format_id, bytes) in [
            (
                Format::Flac,
                6,
                include_bytes!("../../../../crates/core/src/tagger/testdata/input.flac").as_slice(),
            ),
            (
                Format::Mp3,
                5,
                include_bytes!("../../../../crates/core/src/tagger/testdata/input.mp3").as_slice(),
            ),
        ] {
            let repair = |bytes: Vec<u8>, title: &str| {
                let cached = TaggedTrack {
                    body: stream::once(async { Ok(bytes) }).boxed_local(),
                    format,
                    format_id,
                    tags_complete: false,
                    tags_fingerprint: String::new(),
                };
                let tags = Tags {
                    title: Some(title.to_owned()),
                    ..Tags::default()
                };
                async move {
                    let repaired = retag(cached, tags).await.unwrap();
                    assert_eq!(repaired.format, format);
                    assert_eq!(repaired.format_id, format_id);
                    assert!(repaired.tags_complete);
                    repaired
                        .body
                        .try_fold(Vec::new(), |mut output, chunk| async {
                            output.extend(chunk);
                            Ok(output)
                        })
                        .await
                        .unwrap()
                }
                .now_or_never()
                .unwrap()
            };
            let previous = repair(bytes.to_vec(), "old title");
            let refreshed = repair(previous, "new title");
            assert_eq!(refreshed, repair(bytes.to_vec(), "new title"));
            assert!(refreshed.windows(9).any(|bytes| bytes == b"new title"));
        }
    }
}
