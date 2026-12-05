//! Keep one reusable track per requested quality. Refresh its tags from the retained audio.
//! Each signed link authorizes only the separately named, expiring job copy.

use std::collections::HashMap;

use catalog_core::jobs::{object_key, track_cache_key, Job, R2Usage, StoredFile, UploadCheckpoint};
use catalog_core::tagger::{Format, Tags};
use catalog_core::track_file::FORMATS;
use futures_util::StreamExt;
use worker::{Bucket, Env, FixedLengthStream};

use super::ledger::{self, Checkpointed, Command};
use super::source::{job_query, SourceError, TaggedTrack};
use super::transfer::Transfer;
use super::{storage, CoverCache};
use crate::{download, now_ms};

const TAG_REPAIR_AGE_MS: u64 = 60_000;
const TAG_REFRESH_AGE_MS: u64 = 86_400_000;

struct CachedTrack {
    audio: TaggedTrack,
    uploaded_at: u64,
}

impl CachedTrack {
    fn refresh_due(&self, now: u64) -> bool {
        let age = now.saturating_sub(self.uploaded_at);
        age >= if self.audio.tags_complete {
            TAG_REFRESH_AGE_MS
        } else {
            TAG_REPAIR_AGE_MS
        }
    }
}

pub(super) async fn store_track(
    env: &Env,
    job: &Job,
    index: usize,
    token: u64,
    recover_only: bool,
    usage: &mut R2Usage,
) -> Result<(StoredFile, bool), SourceError> {
    let task = &job.tracks[index];
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| SourceError::retryable("storage_unavailable"))?;
    if let Some(upload) = &task.upload {
        usage.class_b += 1;
        let object = bucket
            .head(object_key(job.output_id(), &upload.file.name))
            .await
            .map_err(|_| SourceError::retryable("storage_error"))?;
        if object.is_some_and(|object| upload.matches(object.size(), &object.etag())) {
            return Ok((upload.file.clone(), true));
        }
    }
    if recover_only {
        return Err(SourceError::fatal("retry_budget_exhausted"));
    }
    let key = track_cache_key(&task.track_id, job.quality)
        .ok_or_else(|| SourceError::fatal("invalid_identifier"))?;
    let mut cached = get_or_fill(
        usage,
        async |usage| read_track(&bucket, &key, job.quality, usage).await,
        async |usage| {
            storage::ensure_job_can_write(env, job).await?;
            let (_, tags, complete) = download::prepare_tags(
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
            )
            .await
            .map_err(SourceError::from_upstream)?;
            let original = Transfer {
                env,
                bucket: &bucket,
                job,
                track: index,
                token,
            }
            .open(usage)
            .await?;
            let stream_error = if original.temporary_key.is_some() {
                "storage_error"
            } else {
                "file_fetch_failed"
            };
            let result = async {
                let track = TaggedTrack::tag(
                    original.body,
                    original.format_id,
                    tags,
                    complete,
                    stream_error,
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
                let _ = bucket.delete(key).await;
            }
            result
        },
    )
    .await?;
    if cached.refresh_due(now_ms()) {
        storage::ensure_job_can_write(env, job).await?;
        let tags = download::prepare_tags(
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
        )
        .await;
        if let Ok((_, tags, true)) = tags {
            // The tagger reads from R2. The old object survives a failed rewrite, and either
            // version can serve the job. A vanished object is an error, never a new fill here.
            if let Ok(track) = retag(cached.audio, tags).await {
                let _ = store_audio(env, job, &bucket, &key, track, usage).await;
            }
            cached = read_track(&bucket, &key, job.quality, usage)
                .await?
                .ok_or_else(|| SourceError::retryable("storage_error"))?;
        }
    }
    let track = cached.audio;
    // A previous lease's upload can still commit. Its object key must stay distinct.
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
    let key = object_key(job.output_id(), &file.name);
    file.bytes = storage::upload_with_checkpoint(
        &bucket,
        &key,
        content_type,
        HashMap::new(),
        storage::job_body(env, job, track.body),
        usage,
        async |bytes, etag| {
            let mut file = file.clone();
            file.bytes = bytes;
            let result: Checkpointed = ledger::call_idempotent(
                env,
                &Command::Checkpoint {
                    id: job.id.clone(),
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
    Ok((file, false))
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
    let stream = object
        .body()
        .ok_or_else(storage_error)?
        .stream()
        .map_err(|_| storage_error())?;
    let body = FixedLengthStream::wrap(stream, object.size())
        .map(move |chunk| chunk.map_err(|_| storage_error()))
        .boxed_local();
    Ok(Some(CachedTrack {
        audio: TaggedTrack {
            body,
            format,
            format_id,
            tags_complete: metadata
                .get("tags-complete")
                .is_some_and(|value| value == "true"),
        },
        uploaded_at: object.uploaded().as_millis(),
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use futures_util::{stream, FutureExt, TryStreamExt};

    use super::*;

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
        let mut cached = CachedTrack {
            audio: TaggedTrack {
                body: stream::empty().boxed_local(),
                format: Format::Flac,
                format_id: 6,
                tags_complete: false,
            },
            uploaded_at: 10,
        };
        assert!(!cached.refresh_due(0));
        assert!(!cached.refresh_due(10 + TAG_REPAIR_AGE_MS - 1));
        assert!(cached.refresh_due(10 + TAG_REPAIR_AGE_MS));
        cached.audio.tags_complete = true;
        assert!(!cached.refresh_due(10 + TAG_REFRESH_AGE_MS - 1));
        assert!(cached.refresh_due(10 + TAG_REFRESH_AGE_MS));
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
