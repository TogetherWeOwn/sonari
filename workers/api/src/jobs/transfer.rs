//! Checkpoint original CDN bytes before tagging. Rewriting metadata changes the
//! offsets and MP3 tagging carries state through to the last frame.

use catalog_core::jobs::{
    multipart_etag, Job, PartBuffer, R2Usage, TransferCheckpoint, PART_BYTES,
};
use futures_util::StreamExt;
use serde_json::json;
use worker::{console_log, Bucket, Env, FixedLengthStream, MultipartUpload, Object, UploadedPart};

use super::ledger::{self, Checkpointed, Command};
use super::source::{Chunks, SourceError};
use super::storage::{ensure_job_can_write, MAX_OBJECT_BYTES};
use crate::download::{self, JobFile};

pub(super) struct Transfer<'a> {
    pub env: &'a Env,
    pub bucket: &'a Bucket,
    pub job: &'a Job,
    pub track: usize,
    pub token: u64,
}

pub(super) struct OriginalAudio {
    pub body: Chunks,
    pub format_id: u8,
    pub temporary_key: Option<String>,
}

impl Transfer<'_> {
    pub async fn open(&self, usage: &mut R2Usage) -> Result<OriginalAudio, SourceError> {
        let task = &self.job.tracks[self.track];
        let track_id = task
            .track_id
            .parse()
            .map_err(|_| SourceError::fatal("invalid_identifier"))?;
        let (key, mut checkpoint, upload, body) = if let Some(checkpoint) = task.transfer.clone() {
            let key = self.key(checkpoint.generation);
            let offset = checkpoint.offset();
            if offset == checkpoint.source.bytes {
                return self.finish(key, checkpoint, None, usage).await;
            }
            let upload = self.resume(&key, &checkpoint)?;
            let file = match download::open_job_file(
                self.env,
                track_id,
                self.job.quality,
                offset,
                Some(&checkpoint.source),
            )
            .await
            {
                Ok(file) => file,
                Err(error) => {
                    if !error.retryable {
                        let _ = upload.abort().await;
                    }
                    return Err(error);
                }
            };
            console_log!(
                "{}",
                json!({"event": "job_source_resume", "job": self.job.id,
                       "track": self.track, "offset": offset})
            );
            (key, checkpoint, upload, file.body)
        } else {
            let JobFile {
                body,
                version,
                format_id,
            } = download::open_job_file(self.env, track_id, self.job.quality, 0, None).await?;
            let Some(source) = version.filter(|version| version.bytes > PART_BYTES as u64) else {
                // A source without a strong validator can still stream. Its bytes
                // cannot be spliced safely, and small files need no part checkpoint.
                return Ok(OriginalAudio {
                    body,
                    format_id,
                    temporary_key: None,
                });
            };
            if source.bytes > MAX_OBJECT_BYTES {
                return Err(SourceError::fatal("file_too_large"));
            }
            let key = self.key(self.token);
            usage.class_a += 1;
            let upload = self
                .bucket
                .create_multipart_upload(&key)
                .execute()
                .await
                .map_err(|_| storage_error())?;
            let checkpoint = TransferCheckpoint {
                generation: self.token,
                upload_id: upload.upload_id().await,
                source,
                parts: Vec::new(),
            };
            (key, checkpoint, upload, body)
        };
        if let Err(error) = self
            .write_parts(&upload, &mut checkpoint, body, usage)
            .await
        {
            // A ledger write could have succeeded even if its response was lost.
            if !error.retryable || checkpoint.parts.is_empty() {
                let _ = upload.abort().await;
            }
            return Err(error);
        }
        self.finish(key, checkpoint, Some(upload), usage).await
    }

    fn key(&self, generation: u64) -> String {
        format!("tmp/source/{}/{}/{generation}", self.job.id, self.track)
    }

    fn resume(
        &self,
        key: &str,
        checkpoint: &TransferCheckpoint,
    ) -> Result<MultipartUpload, SourceError> {
        self.bucket
            .resume_multipart_upload(key, &checkpoint.upload_id)
            .map_err(|_| storage_error())
    }

    async fn write_parts(
        &self,
        upload: &MultipartUpload,
        checkpoint: &mut TransferCheckpoint,
        mut body: Chunks,
        usage: &mut R2Usage,
    ) -> Result<(), SourceError> {
        let mut buffer = PartBuffer::new(PART_BYTES);
        let mut last_full_part = None;
        while let Some(chunk) = body.next().await {
            for part in buffer.push(&chunk?) {
                if checkpoint.source.bytes - checkpoint.offset() == PART_BYTES as u64 {
                    // Await a clean EOF before checkpointing the final part, even
                    // when it is full-sized.
                    last_full_part = Some(part);
                } else {
                    self.write_part(upload, checkpoint, part, usage).await?;
                }
            }
        }
        let tail = last_full_part.unwrap_or_else(|| buffer.finish());
        if tail.is_empty() || tail.len() as u64 != checkpoint.source.bytes - checkpoint.offset() {
            return Err(SourceError::retryable("file_fetch_failed"));
        }
        self.write_part(upload, checkpoint, tail, usage).await
    }

    async fn write_part(
        &self,
        upload: &MultipartUpload,
        checkpoint: &mut TransferCheckpoint,
        bytes: Vec<u8>,
        usage: &mut R2Usage,
    ) -> Result<(), SourceError> {
        ensure_job_can_write(self.env, self.job).await?;
        let number = u16::try_from(checkpoint.parts.len() + 1).map_err(|_| storage_error())?;
        usage.class_a += 1;
        usage.bytes_written += bytes.len() as u64;
        let part = upload
            .upload_part(number, bytes)
            .await
            .map_err(|_| storage_error())?;
        checkpoint.parts.push(part.etag());
        let result: Checkpointed = ledger::call(
            self.env,
            &Command::CheckpointTransfer {
                id: self.job.id.clone(),
                track: self.track,
                token: self.token,
                transfer: checkpoint.clone(),
            },
        )
        .await
        .map_err(|_| SourceError::retryable("job_ledger_unavailable"))?;
        if !result.saved {
            return Err(SourceError::retryable("transfer_lease_lost"));
        }
        Ok(())
    }

    async fn finish(
        &self,
        key: String,
        checkpoint: TransferCheckpoint,
        upload: Option<MultipartUpload>,
        usage: &mut R2Usage,
    ) -> Result<OriginalAudio, SourceError> {
        ensure_job_can_write(self.env, self.job).await?;
        let bytes = checkpoint.source.bytes;
        let etag = multipart_etag(checkpoint.parts.iter().cloned()).ok_or_else(storage_error)?;
        let matches = |object: &Object| object.size() == bytes && object.etag() == etag;
        let mut object = None;
        if upload.is_none() {
            // Read back a possible commit from the preceding delivery.
            usage.class_b += 1;
            object = self
                .bucket
                .get(&key)
                .execute()
                .await
                .map_err(|_| storage_error())?;
        }
        if object.is_none() {
            let upload = match upload {
                Some(upload) => upload,
                None => self.resume(&key, &checkpoint)?,
            };
            let parts: Vec<_> = checkpoint
                .parts
                .into_iter()
                .enumerate()
                .map(|(index, etag)| UploadedPart::new((index + 1) as u16, etag))
                .collect();
            usage.class_a += 1;
            upload.complete(parts).await.map_err(|_| storage_error())?;
            usage.class_b += 1;
            object = self
                .bucket
                .get(&key)
                .execute()
                .await
                .map_err(|_| storage_error())?;
        }
        let object = object
            .filter(matches)
            .ok_or_else(|| SourceError::retryable("storage_checksum_mismatch"))?;
        let body = object
            .body()
            .ok_or_else(storage_error)?
            .stream()
            .map_err(|_| storage_error())?;
        Ok(OriginalAudio {
            body: FixedLengthStream::wrap(body, bytes)
                .map(|chunk| chunk.map_err(|_| storage_error()))
                .boxed_local(),
            format_id: checkpoint.source.format_id,
            temporary_key: Some(key),
        })
    }
}

fn storage_error() -> SourceError {
    SourceError::retryable("storage_error")
}
