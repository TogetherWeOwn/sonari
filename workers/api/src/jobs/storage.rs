//! Streams bytes of unknown length into the private bucket: one `put` for small files,
//! equal-size multipart parts otherwise. Counts every billable R2 operation it makes.

use std::collections::HashMap;

use catalog_core::jobs::{PartBuffer, R2Usage, PART_BYTES};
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
    upload_with_format(bucket, key, content_type, None, body, usage).await
}

pub(super) async fn upload_with_format(
    bucket: &Bucket,
    key: &str,
    content_type: &str,
    format_id: Option<u8>,
    mut body: Chunks,
    usage: &mut R2Usage,
) -> Result<u64, SourceError> {
    let metadata = || HttpMetadata {
        content_type: Some(content_type.to_owned()),
        ..HttpMetadata::default()
    };
    let custom = || {
        format_id
            .map(|id| HashMap::from([("format-id".to_owned(), id.to_string())]))
            .unwrap_or_default()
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
                            .custom_metadata(custom())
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
    usage.class_a += 1;
    usage.bytes_written += tail.len() as u64;
    match upload {
        None => {
            if total == 0 {
                return Err(SourceError::retryable("empty_file"));
            }
            bucket
                .put(key, tail)
                .http_metadata(metadata())
                .custom_metadata(custom())
                .execute()
                .await
                .map_err(|_| storage())?;
        }
        Some(multipart) => {
            if !tail.is_empty() {
                let number = u16::try_from(parts.len() + 1).map_err(|_| storage())?;
                usage.class_a += 1;
                match multipart.upload_part(number, tail).await {
                    Ok(part) => parts.push(part),
                    Err(_) => {
                        let _ = multipart.abort().await;
                        return Err(storage());
                    }
                }
            }
            let upload_id = multipart.upload_id().await;
            if multipart.complete(parts).await.is_err() {
                // `complete` consumes the handle; reopen it to release the stored parts.
                if let Ok(open) = bucket.resume_multipart_upload(key, upload_id) {
                    let _ = open.abort().await;
                }
                return Err(storage());
            }
        }
    }
    Ok(total)
}
