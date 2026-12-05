//! Streams bytes of unknown length into the private bucket: one `put` for small files,
//! equal-size multipart parts otherwise. Counts every billable R2 operation it makes.

use std::collections::HashMap;

use catalog_core::jobs::{multipart_etag, object_checksum, PartBuffer, R2Usage, PART_BYTES};
use futures_util::StreamExt;
use worker::{Bucket, HttpMetadata};

use super::source::{Chunks, SourceError};

/// Largest object a job may store (a 24/192 album track is a few hundred MB).
const MAX_OBJECT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

pub(crate) async fn upload(
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    body: Chunks,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    upload_with_metadata(bucket, key, content_type, HashMap::new(), body, usage).await
}

pub(super) async fn upload_with_metadata(
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    custom: HashMap<String, String>,
    body: Chunks,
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
    mut body: Chunks,
    usage: &mut R2Usage,
    checkpoint: impl AsyncFnOnce(u64, String) -> Result<(), SourceError>,
) -> Result<u64, SourceError> {
    let metadata = || HttpMetadata {
        content_type: Some(content_type.to_owned()),
        ..HttpMetadata::default()
    };
    let storage = || SourceError::retryable("storage_error");
    let mut buffer = PartBuffer::new(PART_BYTES);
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
                        bucket
                            .create_multipart_upload(key)
                            .http_metadata(metadata())
                            .custom_metadata(custom.clone())
                            .execute()
                            .await
                            .map_err(|_| storage())?,
                    );
                }
                let multipart = upload.as_ref().ok_or_else(storage)?;
                let number = u16::try_from(parts.len() + 1).map_err(|_| storage())?;
                usage.class_a += 1;
                usage.bytes_written += part.len() as u64;
                parts.push(
                    multipart
                        .upload_part(number, part)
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
            let object = bucket
                .put(key, tail)
                .http_metadata(metadata())
                .custom_metadata(custom)
                .md5(checksum)
                .execute()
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
                match multipart.upload_part(number, tail).await {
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
            match multipart.complete(parts).await {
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
