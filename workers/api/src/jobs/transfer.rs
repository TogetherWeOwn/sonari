//! Checkpoint original CDN bytes before tagging. Rewriting metadata changes the
//! offsets and MP3 tagging carries state through to the last frame.

use catalog_core::jobs::{
    manifest_key, multipart_etag, Job, Manifest, R2Usage, TransferCheckpoint, PART_BYTES,
};
use std::cell::Cell;

use futures_util::{stream, StreamExt};
use serde_json::json;
use worker::{console_log, Bucket, Env, FixedLengthStream, MultipartUpload, Object, UploadedPart};

use super::ledger::{self, Checkpointed, Command};
use super::source::{Chunks, SourceError};
use super::storage::MAX_OBJECT_BYTES;
use super::{live, parts};
use crate::cost::{self, Phase};
use crate::download::{self, JobFile};

pub(super) struct Transfer<'a> {
    pub env: &'a Env,
    pub bucket: &'a Bucket,
    pub job: &'a Job,
    pub track: usize,
    pub token: u64,
    /// Set once the source bytes are open.
    pub opened: &'a Cell<bool>,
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
        if let Some(checkpoint) = &task.transfer {
            let result = if self.live_pieces_cover(checkpoint, usage).await? {
                self.resume_original(track_id, checkpoint, usage).await
            } else {
                Err(SourceError::retryable("source_checkpoint_lost"))
            };
            let error = match result {
                Ok(original) => return Ok(original),
                Err(error) => error,
            };
            let restart = matches!(
                error.code,
                "invalid_source_range"
                    | "source_changed"
                    | "source_checkpoint_lost"
                    | "storage_checksum_mismatch"
            );
            if restart || !error.retryable {
                // Clear under the current lease before touching the retired upload.
                // A new delivery will use its own generation when it reads this track.
                self.save_checkpoint(None).await?;
                let key = self.key(checkpoint.generation);
                if let Ok(upload) = self.resume(&key, checkpoint) {
                    let _ = upload.abort().await;
                }
            }
            if !restart {
                return Err(error);
            }
        }

        let JobFile {
            body,
            version,
            format_id,
            size,
        } = download::open_job_file(self.env, track_id, self.job.quality, 0, None).await?;
        self.opened.set(true);
        let body = self.live_body(body, size, format_id, 0).await;
        let Some(source) = version.filter(|version| version.bytes > PART_BYTES as u64) else {
            // Only confirmed ranges with a strong validator can be spliced safely.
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
        let upload = cost::timed(
            Phase::MultipartCreate,
            self.bucket.create_multipart_upload(&key).execute(),
        )
        .await
        .map_err(|_| storage_error())?;
        let mut checkpoint = TransferCheckpoint {
            generation: self.token,
            upload_id: upload.upload_id().await,
            source,
            parts: Vec::new(),
        };
        if let Err(error) = self
            .write_parts(&upload, &mut checkpoint, body, usage)
            .await
        {
            // A ledger write could have succeeded even if its response was lost.
            if checkpoint.parts.is_empty() {
                let _ = upload.abort().await;
            }
            return Err(error);
        }
        self.finish(key, checkpoint, Some(upload), usage).await
    }

    async fn resume_original(
        &self,
        track_id: u64,
        previous: &TransferCheckpoint,
        usage: &mut R2Usage,
    ) -> Result<OriginalAudio, SourceError> {
        let mut checkpoint = previous.clone();
        let key = self.key(checkpoint.generation);
        let offset = checkpoint.offset();
        if offset == checkpoint.source.bytes {
            return self.finish(key, checkpoint, None, usage).await;
        }
        let upload = self.resume(&key, &checkpoint)?;
        let file = download::open_job_file(
            self.env,
            track_id,
            self.job.quality,
            offset,
            Some(&checkpoint.source),
        )
        .await?;
        console_log!(
            "{}",
            json!({"event": "job_source_resume", "job": self.job.id,
                   "track": self.track, "offset": offset})
        );
        let body = self
            .live_body(file.body, file.size, file.format_id, offset)
            .await;
        self.write_parts(&upload, &mut checkpoint, body, usage)
            .await?;
        self.finish(key, checkpoint, Some(upload), usage).await
    }

    /// A live job's body also becomes pieces for a player reading along.
    async fn live_body(
        &self,
        body: Chunks,
        size: Option<u64>,
        format_id: u8,
        offset: u64,
    ) -> Chunks {
        if !self.job.is_live() {
            return body;
        }
        live::tee(
            self.env,
            self.bucket,
            self.job,
            self.track,
            body,
            size.map(|size| Manifest::new(size, format_id)),
            offset,
        )
        .await
    }

    /// A resumed live transfer continues the pieces its first delivery wrote. A checkpoint that
    /// was taken before the job went live has none, so that transfer starts over.
    async fn live_pieces_cover(
        &self,
        checkpoint: &TransferCheckpoint,
        usage: &mut R2Usage,
    ) -> Result<bool, SourceError> {
        if !self.job.is_live() || checkpoint.offset() == 0 {
            return Ok(true);
        }
        usage.class_b += 1;
        let manifest = self
            .bucket
            .head(manifest_key(&self.job.id, self.track))
            .await
            .map_err(|_| storage_error())?;
        Ok(manifest.is_some())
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
        let total = checkpoint.source.bytes - checkpoint.offset();
        let timed_body = stream::unfold(&mut body, |body| async move {
            cost::timed(Phase::SourceRead, body.next())
                .await
                .map(|chunk| (chunk, body))
        })
        .boxed_local();
        parts::store_parts(timed_body, PART_BYTES, total, async |part| {
            self.write_part(upload, checkpoint, part, usage).await
        })
        .await
    }

    async fn write_part(
        &self,
        upload: &MultipartUpload,
        checkpoint: &mut TransferCheckpoint,
        bytes: Vec<u8>,
        usage: &mut R2Usage,
    ) -> Result<(), SourceError> {
        self.ensure_lease(Phase::PartLease).await?;
        let number = u16::try_from(checkpoint.parts.len() + 1).map_err(|_| storage_error())?;
        usage.class_a += 1;
        usage.bytes_written += bytes.len() as u64;
        let part = cost::timed(Phase::PartWrite, upload.upload_part(number, bytes))
            .await
            .map_err(multipart_error)?;
        checkpoint.parts.push(part.etag());
        self.save_checkpoint(Some(checkpoint.clone())).await
    }

    async fn ensure_lease(&self, phase: Phase) -> Result<(), SourceError> {
        let active = cost::timed(
            phase,
            ledger::call_idempotent(
                self.env,
                &Command::CanWriteTransfer {
                    id: self.job.id.clone(),
                    track: self.track,
                    token: self.token,
                },
            ),
        )
        .await
        .map_err(|_| SourceError::retryable("job_ledger_unavailable"))?;
        if active {
            Ok(())
        } else {
            Err(SourceError::retryable("transfer_lease_lost"))
        }
    }

    async fn save_checkpoint(
        &self,
        transfer: Option<TransferCheckpoint>,
    ) -> Result<(), SourceError> {
        let result: Checkpointed = cost::timed(
            Phase::PartCheckpoint,
            ledger::call_idempotent(
                self.env,
                &Command::CheckpointTransfer {
                    id: self.job.id.clone(),
                    track: self.track,
                    token: self.token,
                    transfer,
                },
            ),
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
            self.ensure_lease(Phase::MultipartComplete).await?;
            usage.class_a += 1;
            cost::timed(Phase::MultipartComplete, upload.complete(parts))
                .await
                .map_err(multipart_error)?;
            usage.class_b += 1;
            object = cost::timed(Phase::MultipartComplete, self.bucket.get(&key).execute())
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

fn multipart_error(error: worker::Error) -> SourceError {
    // R2 bindings append the numeric service code to their JavaScript errors.
    // 10024 is NoSuchUpload and 10025 means a completion part was not found.
    if matches!(error, worker::Error::UnknownJsError { ref message, .. } | worker::Error::JsError(ref message)
        if message.ends_with(" (10024)") || message.ends_with(" (10025)"))
    {
        SourceError::retryable("source_checkpoint_lost")
    } else {
        storage_error()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_upload_or_part_has_a_distinct_recovery_code() {
        for (error, code) in [
            (
                "uploadPart: upload not found (10024)",
                "source_checkpoint_lost",
            ),
            (
                "completeMultipartUpload: part not found (10025)",
                "source_checkpoint_lost",
            ),
            ("uploadPart: internal error (10001)", "storage_error"),
        ] {
            let result = multipart_error(worker::Error::JsError(error.into()));
            assert!(result.retryable);
            assert_eq!(result.code, code);
        }
    }
}
