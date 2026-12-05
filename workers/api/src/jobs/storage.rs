//! Streams bytes of unknown length into the private bucket: one `put` for small files,
//! equal-size multipart parts otherwise. Counts every billable R2 operation it makes.

use std::collections::HashMap;

use catalog_core::jobs::{multipart_etag, object_checksum, Job, PartBuffer, R2Usage, PART_BYTES};
use futures_util::{stream, stream::LocalBoxStream, StreamExt};
use worker::{Bucket, Env, Error, HttpMetadata};

use super::ledger::{self, Command};
use super::source::{Chunks, SourceError};
use crate::cost::{self, Phase};

/// Largest object a job may store (a 24/192 album track is a few hundred MB).
pub(super) const MAX_OBJECT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Completed objects use larger parts to reduce Class A requests. Keep this
/// independent of the source transfer part size and cancellation interval.
const OUTPUT_PART_BYTES: usize = 12 * 1024 * 1024;
const CANCELLATION_CHECK_BYTES: usize = 4 * PART_BYTES;

pub(super) async fn ensure_job_can_write(env: &Env, job: &Job) -> Result<(), SourceError> {
    let active = cost::timed(
        Phase::JobCheck,
        ledger::call_idempotent::<bool>(
            env,
            &Command::CanWrite {
                id: job.id.clone(),
                retry_started_at: job.retry_started_at,
            },
        ),
    )
    .await
    .map_err(|_| SourceError::retryable("job_ledger_unavailable"))?;
    if active {
        Ok(())
    } else {
        Err(SourceError::fatal("job_cancelled"))
    }
}

/// Check cancellation during uploads so a stopped job drops its upstream stream and aborts
/// multipart uploads through the normal upload error path.
pub(super) fn job_body<'a>(
    env: &'a Env,
    job: &'a Job,
    body: Chunks,
) -> LocalBoxStream<'a, Result<Vec<u8>, SourceError>> {
    stream::try_unfold((body, 0), move |(mut body, remaining)| async move {
        let remaining = if remaining == 0 {
            ensure_job_can_write(env, job).await?;
            CANCELLATION_CHECK_BYTES
        } else {
            remaining
        };
        Ok(cost::timed(Phase::TagRead, body.next())
            .await
            .transpose()?
            .map(|chunk| {
                let remaining = remaining.saturating_sub(chunk.len());
                (chunk, (body, remaining))
            }))
    })
    .boxed_local()
}

pub(super) async fn upload_asset(
    env: &Env,
    job: &Job,
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    body: Chunks,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    upload_with_checkpoint(
        bucket,
        key,
        content_type,
        HashMap::new(),
        job_body(env, job, body),
        usage,
        async |_, _| ensure_job_can_write(env, job).await,
    )
    .await
}

pub(super) async fn delete_job_objects(
    bucket: &Bucket,
    id: &str,
    usage: &mut R2Usage,
) -> worker::Result<()> {
    let prefix = format!("jobs/{id}/");
    let mut cursor = None;
    loop {
        let mut list = bucket.list().prefix(&prefix).limit(1_000);
        if let Some(cursor) = &cursor {
            list = list.cursor(cursor);
        }
        usage.class_a += 1;
        let page = list.execute().await?;
        let next = super::next_cursor(page.truncated(), page.cursor(), cursor.as_deref())
            .map_err(|_| Error::RustError("invalid cleanup cursor".into()))?;
        let keys: Vec<_> = page
            .objects()
            .into_iter()
            .map(|object| object.key())
            .collect();
        if !keys.is_empty() {
            bucket.delete_multiple(keys).await?;
        }
        cursor = next;
        if cursor.is_none() {
            return Ok(());
        }
    }
}

pub(super) async fn upload_with_metadata(
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    custom: HashMap<String, String>,
    body: LocalBoxStream<'_, Result<Vec<u8>, SourceError>>,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    upload_with_checkpoint(
        bucket,
        key,
        content_type,
        custom,
        body,
        usage,
        async |_, _| Ok(()),
    )
    .await
}

pub(super) async fn upload_with_checkpoint(
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    custom: HashMap<String, String>,
    mut body: LocalBoxStream<'_, Result<Vec<u8>, SourceError>>,
    usage: &mut R2Usage,
    checkpoint: impl AsyncFnOnce(u64, String) -> Result<(), SourceError>,
) -> Result<u64, SourceError> {
    let metadata = || HttpMetadata {
        content_type: Some(content_type.to_owned()),
        ..HttpMetadata::default()
    };
    let storage = || SourceError::retryable("storage_error");
    let mut buffer = PartBuffer::new(OUTPUT_PART_BYTES);
    let mut upload = None;
    let mut parts = Vec::new();
    let mut total = 0u64;
    let result: Result<(), SourceError> = async {
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            if total > MAX_OBJECT_BYTES {
                return Err(SourceError::fatal("file_too_large"));
            }
            for part in buffer.push(&chunk) {
                if upload.is_none() {
                    usage.class_a += 1;
                    upload = Some(
                        cost::timed(
                            Phase::TagWrite,
                            bucket
                                .create_multipart_upload(key)
                                .http_metadata(metadata())
                                .custom_metadata(custom.clone())
                                .execute(),
                        )
                        .await
                        .map_err(|_| storage())?,
                    );
                }
                let multipart = upload.as_ref().ok_or_else(storage)?;
                let number = u16::try_from(parts.len() + 1).map_err(|_| storage())?;
                usage.class_a += 1;
                usage.bytes_written += part.len() as u64;
                parts.push(
                    cost::timed(Phase::TagWrite, multipart.upload_part(number, part))
                        .await
                        .map_err(|_| storage())?,
                );
            }
        }
        Ok(())
    }
    .await;
    if let Err(error) = result {
        if let Some(multipart) = upload {
            // Aborting is free; lifecycle rules also clear abandoned uploads.
            let _ = multipart.abort().await;
        }
        return Err(error);
    }
    let tail = buffer.finish();
    let (object, expected) = match upload {
        None => {
            if total == 0 {
                return Err(SourceError::retryable("empty_file"));
            }
            let checksum = object_checksum(&tail);
            let etag: String = checksum.iter().map(|byte| format!("{byte:02x}")).collect();
            checkpoint(total, etag.clone()).await?;
            usage.class_a += 1;
            usage.bytes_written += total;
            let object = cost::timed(
                Phase::TagWrite,
                bucket
                    .put(key, tail)
                    .http_metadata(metadata())
                    .custom_metadata(custom)
                    .md5(checksum)
                    .execute(),
            )
            .await
            .map_err(|_| storage())?
            .ok_or_else(storage)?;
            (object, etag)
        }
        Some(multipart) => {
            if !tail.is_empty() {
                let number = u16::try_from(parts.len() + 1).map_err(|_| storage())?;
                usage.class_a += 1;
                usage.bytes_written += tail.len() as u64;
                match cost::timed(Phase::TagWrite, multipart.upload_part(number, tail)).await {
                    Ok(part) => parts.push(part),
                    Err(_) => {
                        let _ = multipart.abort().await;
                        return Err(storage());
                    }
                }
            }
            let etag = multipart_etag(parts.iter().map(|part| part.etag())).ok_or_else(storage);
            let ready = async {
                let etag = etag?;
                checkpoint(total, etag.clone()).await?;
                Ok::<_, SourceError>(etag)
            }
            .await;
            let etag = match ready {
                Ok(etag) => etag,
                Err(error) => {
                    let _ = multipart.abort().await;
                    return Err(error);
                }
            };
            let upload_id = multipart.upload_id().await;
            usage.class_a += 1;
            match cost::timed(Phase::TagWrite, multipart.complete(parts)).await {
                Ok(object) => (object, etag),
                Err(_) => {
                    // `complete` consumes the handle; reopen it to release the stored parts.
                    if let Ok(open) = bucket.resume_multipart_upload(key, upload_id) {
                        let _ = open.abort().await;
                    }
                    return Err(storage());
                }
            }
        }
    };
    if object.size() != total || object.etag() != expected {
        return Err(SourceError::retryable("storage_checksum_mismatch"));
    }
    Ok(total)
}
