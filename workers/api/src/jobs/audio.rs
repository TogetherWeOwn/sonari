use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use catalog_core::jobs::{
    object_key, single_part_md5, DeliveryTags, Job, R2Usage, StoredFile, UploadCheckpoint,
    SOURCE_ETAG_METADATA,
};
use catalog_core::tagger::Format;
use catalog_core::track_file::FORMATS;
use futures_util::future::{select, Either};
use futures_util::StreamExt;
use worker::{Bucket, Delay, Env, FixedLengthStream, HttpMetadata, Object, ResponseBody};

use super::ledger::{self, Checkpointed, Command, Idempotent};
use super::source::{job_query, SourceError, TaggedTrack};
use super::transfer::Transfer;
use super::Task;
use super::{storage, CoverCache};
use crate::cost::{self, Phase};
use crate::{download, now_ms};

const TAG_REPAIR_AGE_MS: u64 = 60_000;
const OPEN_POLL_MS: u64 = 20;
const TAG_REFRESH_AGE_MS: u64 = 86_400_000;
const HANDOFF_FRESH_MS: u64 = 300_000;
const SOURCE_KEY_METADATA: &str = "source-key";

struct CachedTrack {
    object: Object,
    format: Format,
    format_id: u8,
    tags_complete: bool,
    tags_fingerprint: Option<String>,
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

pub(super) struct Retained(CachedTrack);

pub(super) use lease::{Lease, TransferToken};

mod lease {
    use catalog_core::jobs::LEASE_MS;

    use super::Retained;

    /// How far the clocks of this invocation and the ledger may disagree.
    const CLOCK_MARGIN_MS: u64 = 60_000;

    pub(in crate::jobs) enum Lease {
        Copy(u64, Retained),
        Transfer(TransferToken),
    }

    impl Lease {
        /// `asked_at` is a time before the ledger granted the lease.
        pub(in crate::jobs) fn new(token: u64, asked_at: u64, retained: Option<Retained>) -> Self {
            match retained {
                Some(retained) => Self::Copy(token, retained),
                None => Self::Transfer(TransferToken {
                    token,
                    audio_until: asked_at + LEASE_MS - CLOCK_MARGIN_MS,
                }),
            }
        }

        pub(in crate::jobs) fn token(&self) -> u64 {
            match self {
                Self::Copy(token, _) | Self::Transfer(TransferToken { token, .. }) => *token,
            }
        }
    }

    #[derive(Clone, Copy)]
    pub(in crate::jobs) struct TransferToken {
        token: u64,
        audio_until: u64,
    }

    impl TransferToken {
        pub(in crate::jobs) fn get(self) -> u64 {
            self.token
        }

        /// The ledger calls the track idle once the lease expires, so its audio stops before that.
        pub(in crate::jobs) fn audio_until(self) -> u64 {
            self.audio_until
        }
    }
}

pub(super) async fn retained(
    env: &Env,
    job: &Job,
    index: usize,
    usage: &mut R2Usage,
) -> Option<Retained> {
    let task = job.tracks.get(index)?;
    if task.state.terminal() || task.upload.as_ref().is_some_and(|upload| !upload.handoff) {
        return None;
    }
    let bucket = env.bucket("DOWNLOADS").ok()?;
    let key = job.audio_key(index)?;
    let mut cached = read_track(&bucket, &key, job.quality, usage).await.ok()??;
    if cached.refresh_due(now_ms()) {
        cached.checked_at = read_checked(&bucket, &key, usage).await;
        if cached.refresh_due(now_ms()) {
            return None;
        }
    }
    Some(Retained(cached))
}

pub(super) enum Stored {
    File(StoredFile, bool),
    HandedOff(u64),
}

pub(super) async fn store_track(
    env: &Env,
    job: &Job,
    index: usize,
    lease: Lease,
    recover_only: bool,
    handed_off: bool,
    usage: &mut R2Usage,
) -> Result<Stored, SourceError> {
    let task = &job.tracks[index];
    let token = lease.token();
    let key = job
        .audio_key(index)
        .ok_or_else(|| SourceError::fatal("invalid_identifier"))?;
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| SourceError::retryable("storage_unavailable"))?;
    if let Some(upload) = task.upload.as_ref().filter(|_| !handed_off) {
        usage.class_b += 1;
        let object = bucket
            .head(object_key(job.output_id(), &upload.file.name))
            .await
            .map_err(|_| SourceError::retryable("storage_error"))?;
        if object.is_some_and(|object| {
            let metadata = object.custom_metadata().unwrap_or_default();
            metadata.get(SOURCE_KEY_METADATA) == Some(&key)
                && upload.matches_object(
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
    let copy_only = matches!(lease, Lease::Copy(..));
    let mut cached = match lease {
        Lease::Copy(_, Retained(cached)) => {
            if cached.object.key() != key {
                return Err(SourceError::retryable("source_changed"));
            }
            if !handed_off {
                crate::cost::cache(true);
            }
            cached
        }
        Lease::Transfer(token) => {
            get_or_fill(
                usage,
                async |usage| read_track(&bucket, &key, job.quality, usage).await,
                async |usage| {
                    storage::ensure_job_can_write(env, job).await?;
                    let query = job_query()?;
                    let mut tag_usage = R2Usage::default();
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
                    let ((source, tags, complete), original) = match result {
                        Ok(both) => both,
                        Err((error, original)) => {
                            if let Some(key) = original
                                .and_then(|original| original.temporary_key)
                                .filter(|_| discards_original(Some(&error)))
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
                        let tags = job
                            .delivery_tags(index, &source, tags)
                            .ok_or_else(|| SourceError::fatal("source_changed"))?;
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
                        .filter(|_| discards_original(result.as_ref().err()))
                    {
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
        if let Ok((source, tags, true)) = tags {
            let tags = job
                .delivery_tags(index, &source, tags)
                .ok_or_else(|| SourceError::fatal("source_changed"))?;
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
    let recorded = task
        .upload
        .as_ref()
        .filter(|upload| handed_off && upload.matches(size, &source_etag))
        .map(|upload| upload.file.clone());
    let file = match &recorded {
        Some(file) => file.clone(),
        None => StoredFile {
            name: format!("{}.{}", task.file_stem(token), cached.format.extension()),
            bytes: size,
            content_type: cached.format.mime().to_owned(),
            format_id: Some(cached.format_id),
        },
    };
    storage::ensure_job_can_write(env, job).await?;
    let hand_off = !copy_only && !cached.refresh_due(now_ms().saturating_add(HANDOFF_FRESH_MS));
    if recorded.is_none() {
        let saved: Checkpointed = cost::timed(
            Phase::Checkpoint,
            ledger::call_idempotent(
                env,
                &Idempotent::checkpoint(
                    job.id.clone(),
                    index,
                    token,
                    UploadCheckpoint {
                        file: file.clone(),
                        etag: source_etag.clone(),
                        handoff: hand_off,
                    },
                ),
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

fn discards_original(failure: Option<&SourceError>) -> bool {
    failure.is_none_or(|error| !error.retryable)
}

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

/// The retained object's body is a known-length stream that the runtime pipes into the new object.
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
    let source_key = source.key();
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
        .custom_metadata(HashMap::from([
            (SOURCE_ETAG_METADATA.to_owned(), source_etag),
            (SOURCE_KEY_METADATA.to_owned(), source_key),
        ]));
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

async fn retag(track: TaggedTrack, tags: DeliveryTags) -> Result<TaggedTrack, SourceError> {
    let updated = TaggedTrack::tag(track.body, track.format_id, tags, true, "storage_error")
        .await
        .map_err(|_| SourceError::retryable("storage_error"))?;
    if updated.format != track.format {
        return Err(SourceError::fatal("invalid_cached_audio"));
    }
    Ok(updated)
}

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
#[path = "audio_edition.rs"]
mod album_edition;

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use catalog_core::tagger::Tags;
    use futures_util::{stream, FutureExt, TryStreamExt};

    use super::*;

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
    fn a_tag_failure_returns_the_original_and_only_a_retryable_one_keeps_it() {
        let result = drive(overlap(
            async {
                pause().await;
                pause().await;
                Err::<u8, _>(SourceError::fatal("tags"))
            },
            async { Ok::<u8, SourceError>(7) },
        ));
        assert_eq!(result, Err((SourceError::fatal("tags"), Some(7))));
        assert!(discards_original(Some(&SourceError::fatal("tags"))));
        assert!(!discards_original(Some(&SourceError::retryable("tags"))));
        assert!(discards_original(None));
    }

    fn album_job(job_id: &str, id: &str, quality: u8, code: Option<&str>) -> Job {
        use catalog_core::jobs::{plan, CreateRequest};
        use serde_json::json;

        let mut request = CreateRequest::parse(br#"{"type":"album","id":"10"}"#).unwrap();
        request.quality = quality;
        let album = json!({"tracks":{"items":[{"id":id,"track_number":1,"isrc":code}]}});
        let plan = plan(request.kind, &request.id, &album, None).unwrap();
        Job::new(job_id.into(), "owner".into(), &request, plan, 0)
    }

    #[test]
    fn jobs_reuse_complete_audio_by_track_and_requested_quality() {
        let tracks = RefCell::new(HashMap::new());
        let fills = Cell::new(0);
        for (id, quality, expected) in [("42", 6, 1), ("0042", 6, 1), ("42", 27, 2), ("43", 6, 3)] {
            let key = album_job("test", id, quality, Some("ZZSYN2600001"))
                .audio_key(0)
                .unwrap();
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

    pub(super) fn retained_store<'a>() -> impl Fn(&Job, &'a [u8]) -> &'a [u8] {
        let tracks = RefCell::new(HashMap::from([(
            "audio/v1/42/6".to_owned(),
            b"legacy".as_slice(),
        )]));
        move |job, source| {
            let key = job.audio_key(0).unwrap();
            let bytes = drive(get_or_fill(
                &mut R2Usage::default(),
                async |_| Ok(tracks.borrow().get(&key).copied()),
                async |_| {
                    tracks.borrow_mut().insert(key.clone(), source);
                    Ok(())
                },
            ))
            .unwrap();
            assert_eq!(tracks.borrow()["audio/v1/42/6"], b"legacy");
            bytes
        }
    }

    #[test]
    fn retained_bytes_follow_the_recording_across_jobs_and_retries() {
        let store = retained_store();
        let fetch = |id: &str, code: Option<&str>, source: &'static [u8]| {
            store(&album_job(id, "42", 6, code), source)
        };
        assert_eq!(fetch("a", Some("ZZSYN2600001"), b"original"), b"original");
        assert_eq!(
            fetch("b", Some(" zz-syn-26-00001 "), b"unused"),
            b"original"
        );
        assert_eq!(fetch("c", Some("ZZSYN2600002"), b"remaster"), b"remaster");
        assert_eq!(fetch("d", None, b"unknown"), b"unknown");
        assert_eq!(fetch("d", None, b"retry"), b"unknown");
        assert_eq!(fetch("e", Some("invalid"), b"fresh"), b"fresh");
        assert_eq!(fetch("f", Some("ZZSYN2600001"), b"unused"), b"original");

        let track_job = |id: &str| {
            use catalog_core::jobs::{plan, CreateRequest};

            let request = CreateRequest::parse(br#"{"type":"track","id":"42"}"#).unwrap();
            let track = serde_json::json!({"id": 42});
            let plan = plan(request.kind, &request.id, &track, None).unwrap();
            Job::new(id.into(), "owner".into(), &request, plan, 0)
        };
        assert_eq!(store(&track_job("g"), b"no code"), b"no code");
        assert_eq!(store(&track_job("g"), b"retry"), b"no code");
        assert_eq!(store(&track_job("h"), b"another job"), b"another job");
    }

    #[test]
    fn retained_album_bytes_belong_to_one_release_and_position() {
        let mut job = album_job("first", "42", 6, Some("ZZSYN2600001"));
        job.upc = Some("0000007100024".into());
        let fetch = retained_store();
        assert_eq!(fetch(&job, b"original"), b"original");
        let mut next = job.clone();
        next.id = "second".into();
        next.catalog_id = "alias".into();
        next.upc = Some(" 7100024 ".into());
        assert_eq!(fetch(&next, b"unused"), b"original");
        next.tracks[0].disc = 2;
        assert_eq!(fetch(&next, b"disc two"), b"disc two");
        next.tracks[0].number = 2;
        assert_eq!(fetch(&next, b"track two"), b"track two");
        next.upc = Some("0000007100031".into());
        assert_eq!(fetch(&next, b"other edition"), b"other edition");
        assert_eq!(fetch(&job, b"unused"), b"original");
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
                let source =
                    serde_json::from_value(serde_json::json!({"id": 42, "title": title})).unwrap();
                let tags = Tags {
                    title: Some(title.to_owned()),
                    ..Tags::default()
                };
                let tags = album_job("test", "42", 6, None)
                    .delivery_tags(0, &source, tags)
                    .unwrap();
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
