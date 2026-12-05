use catalog_core::{
    catalog::matching::same_upc,
    jobs::{hex, object_key, Job, JobKind},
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
        if !(1..=128).contains(&header.len())
            || !header
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b',')
        {
            return Err(ApiError::INVALID_JOB_IDEMPOTENCY_KEY);
        }
        let digest = hex(&Sha256::digest(header.as_bytes()));
        Ok(Some(Self {
            storage_key: format!("{PREFIX}{key_sha256}:{digest}"),
            body_hash: hex(&Sha256::digest(body)),
        }))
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
    /// The ledger record is committed first. Eventual KV visibility cannot permit a second
    /// job, and a retry can repair an interrupted KV write without admitting new work.
    pub(super) async fn mirror(
        &mut self,
        storage: &Storage,
        env: &Env,
        key: &ReplayKey,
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
        let value = serde_json::to_string(self)?;
        kv.put(&key.storage_key, value)?
            .expiration(expiration)
            .execute()
            .await
            .map_err(|_| Error::RustError("job replay KV write failed".into()))?;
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
    let Some(mut record) = record.filter(|record| record.expires_at > now) else {
        return Ok(None);
    };
    if record.body_hash != key.body_hash {
        return Ok(Some(ledger::Created::Conflict));
    }
    let job = ledger::load(storage, &record.id)
        .await?
        .filter(|job| job.owned_by(key_sha256) && can_access_kind(label, job.kind()))
        .ok_or_else(|| Error::RustError("job replay record is unavailable".into()))?;
    record.mirror(storage, env, key).await?;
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
        if job.owned_by(&requested.key_sha256) && !job.cancelled && same_media(&job, requested) {
            candidates.push(job);
        }
        Ok(())
    })
    .await?;
    candidates.sort_unstable_by_key(|job| (job.is_terminal(), std::cmp::Reverse(job.created_at)));
    for candidate in candidates {
        // Refresh the scan result because a consumer or cancellation may have updated it.
        let Some(job) = ledger::load(storage, &candidate.id)
            .await?
            .filter(|job| !job.cancelled)
        else {
            continue;
        };
        if !job.is_terminal() {
            return Ok(Some(job));
        }
        if has_audio(env, &job).await? {
            if let Some(current) = ledger::load(storage, &job.id)
                .await?
                .filter(|job| !job.cancelled)
            {
                return Ok(Some(current));
            }
        }
    }
    Ok(None)
}

fn same_media(left: &Job, right: &Job) -> bool {
    if left.quality != right.quality || left.kind() != right.kind() {
        return false;
    }
    if left.catalog_id == right.catalog_id {
        return true;
    }
    match left.kind() {
        JobKind::Track => isrc(left)
            .zip(isrc(right))
            .is_some_and(|(a, b)| !a.is_empty() && a.eq_ignore_ascii_case(b)),
        JobKind::Album => left
            .upc
            .as_deref()
            .zip(right.upc.as_deref())
            .is_some_and(|(a, b)| same_upc(a, b)),
        JobKind::Playlist => false,
    }
}

fn isrc(job: &Job) -> Option<&str> {
    job.tracks.first()?.isrc.as_deref()
}

async fn has_audio(env: &Env, job: &Job) -> Result<bool> {
    let keys: HashSet<_> = job
        .tracks
        .iter()
        .filter_map(|track| {
            track
                .file
                .as_ref()
                .map(|file| object_key(&job.id, &file.name))
        })
        .collect();
    if keys.is_empty() {
        return Ok(false);
    }
    let bucket = env.bucket("DOWNLOADS")?;
    let prefix = format!("jobs/{}/", job.id);
    let mut cursor = None;
    loop {
        let mut list = bucket.list().prefix(&prefix).limit(1_000);
        if let Some(value) = cursor.as_deref() {
            list = list.cursor(value);
        }
        let page = list.execute().await?;
        if page
            .objects()
            .iter()
            .any(|object| keys.contains(&object.key()))
        {
            return Ok(true);
        }
        cursor = super::next_cursor(page.truncated(), page.cursor(), cursor.as_deref())
            .map_err(|_| Error::RustError("invalid job storage cursor".into()))?;
        if cursor.is_none() {
            return Ok(false);
        }
    }
}
