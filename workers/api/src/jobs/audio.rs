//! A complete tagged track is stored once for each requested quality. Job copies keep their
//! own names and retention, and each signed link continues to authorize only its job's object.

use catalog_core::jobs::{object_key, track_cache_key, Job, R2Usage, StoredFile, TrackTask};
use catalog_core::tagger::Format;
use catalog_core::track_file::FORMATS;
use futures_util::StreamExt;
use worker::{Bucket, Env, FixedLengthStream};

use super::source::{SourceError, TaggedTrack, TrackRequest, TrackSource};
use super::{storage, CoverCache};

pub(super) async fn store_track(
    env: &Env,
    source: &impl TrackSource,
    job: &Job,
    task: &TrackTask,
    index: usize,
    usage: &mut R2Usage,
) -> Result<StoredFile, SourceError> {
    let key = track_cache_key(&task.track_id, job.quality)
        .ok_or_else(|| SourceError::fatal("invalid_identifier"))?;
    let bucket = env
        .bucket("DOWNLOADS")
        .map_err(|_| SourceError::retryable("storage_unavailable"))?;
    let track = get_or_fill(
        usage,
        async |usage| read_track(&bucket, &key, job.quality, usage).await,
        async |usage| {
            let track = source
                .open(
                    env,
                    TrackRequest {
                        track_id: &task.track_id,
                        quality: job.quality,
                    },
                    &mut CoverCache::new(env, &bucket, &job.id, Some(index), usage),
                )
                .await?;
            storage::upload_with_format(
                &bucket,
                &key,
                track.format.mime(),
                Some(track.format_id),
                track.body,
                usage,
            )
            .await?;
            Ok(())
        },
    )
    .await?;
    let name = format!("{}.{}", task.stem, track.format.extension());
    let content_type = track.format.mime();
    let bytes = storage::upload(
        &bucket,
        &object_key(&job.id, &name),
        content_type,
        track.body,
        usage,
    )
    .await?;
    Ok(StoredFile {
        name,
        bytes,
        content_type: content_type.to_owned(),
        format_id: Some(track.format_id),
    })
}

/// The ledger holds the track/quality lease through this fill. A storage error is retryable,
/// but only a confirmed miss may open another upstream transfer.
async fn get_or_fill<T>(
    usage: &mut R2Usage,
    mut read: impl AsyncFnMut(&mut R2Usage) -> Result<Option<T>, SourceError>,
    fill: impl AsyncFnOnce(&mut R2Usage) -> Result<(), SourceError>,
) -> Result<T, SourceError> {
    if let Some(track) = read(usage).await? {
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
) -> Result<Option<TaggedTrack>, SourceError> {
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
    let format_id = object
        .custom_metadata()
        .map_err(|_| storage_error())?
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
    Ok(Some(TaggedTrack {
        body,
        format,
        format_id,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    use futures_util::FutureExt;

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
}
