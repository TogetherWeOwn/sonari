use catalog_core::{
    catalog::matching::same_upc,
    jobs::{hex, object_key, Job, JobKind, JobStatus},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use worker::{Env, Error, Request, Result, Storage};

use super::{can_access_kind, ledger, list};
use crate::{now_ms, ApiError};

const DAY_MS: u64 = 86_400_000;
pub(super) const PREFIX: &str = "job-replay:";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct ReplayKey {
    pub(super) storage_key: String,
    body_hash: String,
}

impl ReplayKey {
    pub(super) fn from_request(
        req: &Request,
        key_sha256: &str,
        body: &[u8],
    ) -> std::result::Result<Option<Self>, ApiError> {
        let Some(header) = req
            .headers()
            .get("Idempotency-Key")
            .map_err(|_| ApiError::INVALID_JOB_IDEMPOTENCY_KEY)?
        else {
            return Ok(None);
        };
        Self::parse(&header, key_sha256, body).map(Some)
    }

    fn parse(header: &str, key_sha256: &str, body: &[u8]) -> std::result::Result<Self, ApiError> {
        if !(1..=128).contains(&header.len())
            || !header
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b',')
        {
            return Err(ApiError::INVALID_JOB_IDEMPOTENCY_KEY);
        }
        let digest = hex(&Sha256::digest(header.as_bytes()));
        Ok(Self {
            storage_key: format!("{PREFIX}{key_sha256}:{digest}"),
            body_hash: hex(&Sha256::digest(body)),
        })
    }

    pub(super) fn record(&self, job: &mut Job, now: u64) -> Record {
        let expires_at = now + DAY_MS;
        job.replay_until = Some(expires_at);
        Record {
            id: job.id.clone(),
            body_hash: self.body_hash.clone(),
            expires_at,
            mirrored: false,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Record {
    id: String,
    body_hash: String,
    pub(super) expires_at: u64,
    mirrored: bool,
}

impl Record {
    fn active(&self, now: u64) -> bool {
        self.expires_at > now
    }

    /// The ledger record is committed first. Eventual KV visibility cannot permit a second
    /// job, and a retry can repair an interrupted KV write without admitting new work.
    pub(super) async fn mirror(
        &mut self,
        storage: &Storage,
        env: &Env,
        key: &ReplayKey,
        repair: bool,
    ) -> Result<()> {
        if self.mirrored {
            return Ok(());
        }
        let expiration = self.expires_at.div_ceil(1_000);
        // KV rejects TTLs below 60 seconds. The authoritative record still expires on time.
        if expiration.saturating_sub(now_ms().div_ceil(1_000)) < 60 {
            return Ok(());
        }
        let kv = env.kv("CREDENTIALS")?;
        // A reset can interrupt the ledger acknowledgement after KV accepted the write.
        // Confirm that exact record before trying to write the same KV key again.
        let already_written = repair
            && kv
                .get(&key.storage_key)
                .json::<Record>()
                .await?
                .is_some_and(|saved| {
                    saved.id == self.id
                        && saved.body_hash == self.body_hash
                        && saved.expires_at == self.expires_at
                });
        if !already_written {
            let value = serde_json::to_string(self)?;
            kv.put(&key.storage_key, value)?
                .expiration(expiration)
                .execute()
                .await
                .map_err(|_| Error::RustError("job replay KV write failed".into()))?;
        }
        self.mirrored = true;
        storage.put(&key.storage_key, self).await
    }
}

pub(super) async fn replay(
    storage: &Storage,
    env: &Env,
    key: &ReplayKey,
    key_sha256: &str,
    label: &str,
    now: u64,
) -> Result<Option<ledger::Created>> {
    let record: Option<Record> = storage.get(&key.storage_key).await?;
    let Some(mut record) = record.filter(|record| record.active(now)) else {
        return Ok(None);
    };
    if record.body_hash != key.body_hash {
        return Ok(Some(ledger::Created::Conflict));
    }
    let job = ledger::load(storage, &record.id)
        .await?
        .filter(|job| job.owned_by(key_sha256) && can_access_kind(label, job.kind()))
        .ok_or_else(|| Error::RustError("job replay record is unavailable".into()))?;
    record.mirror(storage, env, key, true).await?;
    Ok(Some(ledger::Created::Existing(Box::new(job))))
}

pub(super) async fn equivalent(
    storage: &Storage,
    env: &Env,
    requested: &Job,
) -> Result<Option<Job>> {
    if requested.kind() == JobKind::Playlist {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    list::visit_jobs(storage, |job| {
        if job.owned_by(&requested.key_sha256) && reusable(&job) && same_media(&job, requested) {
            candidates.push(job);
        }
        Ok(())
    })
    .await?;
    candidates.sort_unstable_by_key(|job| (job.is_terminal(), std::cmp::Reverse(job.created_at)));
    for candidate in candidates {
        // Refresh the scan result because a consumer or cancellation may have updated it.
        let Some(job) = ledger::load(storage, &candidate.id).await?.filter(reusable) else {
            continue;
        };
        if !job.is_terminal() {
            return Ok(Some(job));
        }
        if files_present(env, &job).await? {
            if let Some(current) = ledger::load(storage, &job.id).await?.filter(reusable) {
                return Ok(Some(current));
            }
        }
    }
    Ok(None)
}

fn reusable(job: &Job) -> bool {
    !job.cancelled && (!job.is_terminal() || job.status() == JobStatus::Done)
}

fn same_media(left: &Job, right: &Job) -> bool {
    if left.quality != right.quality || left.kind() != right.kind() {
        return false;
    }
    let same_id = left.catalog_id == right.catalog_id;
    match left.kind() {
        JobKind::Track => same_id || isrc(left).zip(isrc(right)).is_some_and(|(a, b)| a == b),
        JobKind::Album if same_id => {
            let selected: HashSet<_> = left.tracks.iter().map(|track| &track.track_id).collect();
            selected == right.tracks.iter().map(|track| &track.track_id).collect()
        }
        JobKind::Album => {
            let same_code = left
                .upc
                .as_deref()
                .zip(right.upc.as_deref())
                .is_some_and(|(a, b)| a.bytes().any(|byte| byte != b'0') && same_upc(a, b));
            let positions = |job: &Job| {
                job.tracks
                    .iter()
                    .map(|track| (track.disc, track.number))
                    .collect::<HashSet<_>>()
            };
            if !same_code || left.tracks.len() != right.tracks.len() {
                return false;
            }
            let selected = positions(left);
            selected.len() == left.tracks.len() && selected == positions(right)
        }
        JobKind::Playlist => false,
    }
}

fn isrc(job: &Job) -> Option<String> {
    crate::meta::isrc(job.tracks.first()?.isrc.as_deref()?)
}

async fn files_present(env: &Env, job: &Job) -> Result<bool> {
    if job.tracks.iter().any(|track| track.file.is_none()) {
        return Ok(false);
    }
    let output_id = job.output_id();
    let mut keys: HashSet<_> = job
        .files()
        .map(|file| object_key(output_id, &file.name))
        .collect();
    if keys.is_empty() {
        return Ok(false);
    }
    let bucket = env.bucket("DOWNLOADS")?;
    let prefix = format!("jobs/{output_id}/");
    let mut cursor = None;
    loop {
        let mut list = bucket.list().prefix(&prefix).limit(1_000);
        if let Some(value) = cursor.as_deref() {
            list = list.cursor(value);
        }
        let page = list.execute().await?;
        for object in page.objects() {
            keys.remove(&object.key());
        }
        if keys.is_empty() {
            return Ok(true);
        }
        cursor = super::next_cursor(page.truncated(), page.cursor(), cursor.as_deref())
            .map_err(|_| Error::RustError("invalid job storage cursor".into()))?;
        if cursor.is_none() {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use catalog_core::jobs::{plan, CreateRequest, TaskState};
    use serde_json::{json, Value};

    use super::*;

    fn planned_job(kind: JobKind, catalog_id: &str, quality: u8, metadata: Value) -> Job {
        let request = CreateRequest {
            priority: catalog_core::jobs::Priority::Normal,
            kind,
            id: catalog_id.into(),
            quality,
            callback_url: None,
            max_retries: None,
            track_ids: None,
        };
        Job::new(
            "job".into(),
            "owner".into(),
            &request,
            plan(kind, &metadata, request.track_ids.as_ref()).unwrap(),
            10,
        )
    }

    fn album(id: &str, upc: &str, selected: &[u32]) -> Job {
        planned_job(
            JobKind::Album,
            id,
            6,
            json!({
                "upc": upc, "tracks": { "items": selected.iter().map(|number| {
                    json!({"id": format!("{id}{number}"), "disc_number": 1, "track_number": number})
                }).collect::<Vec<_>>() }
            }),
        )
    }

    #[test]
    fn replay_expires_after_one_day_and_hashes_exact_body_bytes_per_credential() {
        let parse = |credential, body: &[u8]| {
            ReplayKey::parse("test-replay", credential, body)
                .unwrap_or_else(|error| panic!("{}", error.code()))
        };
        let key = parse("credential-one", b"{}");
        let changed = parse("credential-one", b"{ }");
        let other = parse("credential-two", b"{}");
        assert_eq!(key.storage_key, changed.storage_key);
        assert_ne!(key.body_hash, changed.body_hash);
        assert_ne!(key.storage_key, other.storage_key);
        assert!(!key.storage_key.contains("test-replay"));
        assert!(ReplayKey::parse("bad,key", "credential-one", b"{}").is_err());
        let mut job = album("10", "0123456789012", &[1]);
        let record = key.record(&mut job, 10);
        assert_eq!(job.replay_until, Some(10 + DAY_MS));
        assert!(record.active(10 + DAY_MS - 1));
        assert!(!record.active(10 + DAY_MS));
    }

    #[test]
    fn matches_normalized_isrc_and_requested_quality() {
        let track = |id, isrc, quality| {
            planned_job(
                JobKind::Track,
                id,
                quality,
                json!({"id": id, "isrc": isrc, "upc": "0123456789012"}),
            )
        };
        let original = track("10", "US-SM1-99-00543", 6);
        assert!(same_media(&original, &track("20", "ussm19900543", 6)));
        assert!(!same_media(&original, &track("20", "USSM19900543", 7)));
        assert!(!same_media(&original, &track("20", "USSM19900544", 6)));
        assert!(!same_media(&track("30", "0", 6), &track("40", "0", 6)));
    }

    #[test]
    fn album_dedupe_requires_the_same_track_set_for_upc_aliases_and_catalog_ids() {
        let original = album("10", "0123456789012", &[1, 2]);
        assert!(same_media(&original, &album("20", "123456789012", &[2, 1])));
        assert!(same_media(
            &original,
            &album("10", "0123456789012", &[2, 1])
        ));
        assert!(!same_media(
            &original,
            &album("20", "123456789012", &[1, 3])
        ));
        assert!(!same_media(
            &original,
            &album("10", "0123456789012", &[1, 3])
        ));
        assert!(!same_media(&original, &album("10", "0123456789012", &[1])));
    }

    #[test]
    fn partial_failed_and_cancelled_jobs_do_not_block_equivalent_creation() {
        let mut job = album("10", "0123456789012", &[1, 2]);
        assert!(reusable(&job));
        job.tracks[0].state = TaskState::Done;
        job.tracks[1].state = TaskState::Failed;
        assert!(!reusable(&job));
        job.tracks[0].state = TaskState::Failed;
        assert!(!reusable(&job));
        job.tracks[0].state = TaskState::Done;
        job.tracks[1].state = TaskState::Done;
        assert!(reusable(&job));
        job.cancelled = true;
        assert!(!reusable(&job));
    }
}
