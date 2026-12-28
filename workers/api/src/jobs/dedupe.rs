use catalog_core::jobs::{hex, object_key, Job, JobKind, JobStatus, R2Usage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use worker::{Env, Error, Request, Result, Storage};

use super::{can_access_kind, ledger, list};
use crate::ApiError;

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
        job.keep_until(expires_at);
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
    #[serde(default)]
    mirrored: bool,
}

impl Record {
    fn active(&self, now: u64) -> bool {
        self.expires_at > now
    }
}

pub(super) async fn replay(
    storage: &Storage,
    key: &ReplayKey,
    key_sha256: &str,
    label: &str,
    now: u64,
) -> Result<Option<ledger::Created>> {
    let record: Option<Record> = storage.get(&key.storage_key).await?;
    let Some(record) = record.filter(|record| record.active(now)) else {
        return Ok(None);
    };
    if record.body_hash != key.body_hash {
        return Ok(Some(ledger::Created::Conflict));
    }
    let job = ledger::load(storage, &record.id)
        .await?
        .filter(|job| job.owned_by(key_sha256) && can_access_kind(label, job.kind()))
        .ok_or_else(|| Error::RustError("job replay record is unavailable".into()))?;
    Ok(Some(ledger::Created::Existing(Box::new(job))))
}

pub(super) async fn equivalent(
    storage: &Storage,
    env: &Env,
    requested: &Job,
    usage: &mut R2Usage,
    mut seen: impl FnMut(&Job),
) -> Result<Option<Job>> {
    if requested.kind() == JobKind::Playlist {
        return Ok(None);
    }
    let mut candidates = Vec::new();
    list::visit_jobs(storage, |job| {
        seen(&job);
        if job.owned_by(&requested.key_sha256) && reusable(&job) && same_media(&job, requested) {
            candidates.push(job);
        }
        Ok(())
    })
    .await?;
    candidates.sort_unstable_by_key(|job| (job.is_terminal(), std::cmp::Reverse(job.created_at)));
    for candidate in candidates {
        let Some(job) = ledger::load(storage, &candidate.id).await?.filter(reusable) else {
            continue;
        };
        if !job.is_terminal() {
            return Ok(Some(job));
        }
        if files_present(env, &job, usage).await? {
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
        JobKind::Album => left.same_album_selection(right),
        JobKind::Playlist => false,
    }
}

fn isrc(job: &Job) -> Option<String> {
    crate::meta::isrc(job.tracks.first()?.isrc.as_deref()?)
}

async fn files_present(env: &Env, job: &Job, usage: &mut R2Usage) -> Result<bool> {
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
    super::list_missing_job_files(&bucket, output_id, &mut keys, usage)
        .await
        .map_err(|_| Error::RustError("job storage list failed".into()))?;
    Ok(keys.is_empty())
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
            plan(kind, &request.id, &metadata, request.track_ids.as_ref()).unwrap(),
            10,
        )
    }

    fn album(id: &str, upc: &str, selected: &[u32]) -> Job {
        planned_job(
            JobKind::Album,
            id,
            6,
            json!({
                "title": "Album", "upc": upc, "tracks": { "items": selected.iter().map(|number| {
                    json!({"id": format!("{id}{number}"), "title": "Track", "disc_number": 1, "track_number": number})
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
    fn replay_records_keep_the_mirrored_field_for_the_previous_release() {
        let key = ReplayKey::parse("test-replay", "credential-one", b"{}")
            .unwrap_or_else(|error| panic!("{}", error.code()));
        let record = key.record(&mut album("10", "0123456789012", &[1]), 10);
        let stored = serde_json::to_value(&record).unwrap();
        assert_eq!(
            stored["mirrored"], false,
            "the previous release cannot read a replay record without `mirrored`"
        );
        let next: Record = serde_json::from_value(json!({
            "id": "job", "body_hash": "hash", "expires_at": 20
        }))
        .unwrap();
        assert!(next.active(19));
    }

    #[test]
    fn job_state_has_no_kv_copy() {
        let jobs = concat!(env!("CARGO_MANIFEST_DIR"), "/src/jobs");
        for entry in std::fs::read_dir(jobs).unwrap() {
            let path = entry.unwrap().path();
            let source = std::fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains(concat!(".kv", "(")),
                "{}: job state and replays live in the ledger; a KV copy has no reader",
                path.display()
            );
        }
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
    fn album_reuse_checks_recordings_at_each_position() {
        let mut original = album("10", "0123456789012", &[1, 2]);
        original.tracks[0].isrc = Some("ZZSYN2603101".into());
        original.tracks[1].isrc = Some("ZZSYN2603102".into());
        for id in ["10", "20"] {
            let mut other = album(id, "123456789012", &[2, 1]);
            other.tracks[0].isrc = Some(" zz-syn-26-03102 ".into());
            other.tracks[1].isrc = Some("ZZSYN2603101".into());
            assert!(same_media(&original, &other));
            for code in ["ZZSYN2603202", " zz-syn-26-03202 "] {
                other.tracks[0].isrc = Some(code.into());
                assert!(!same_media(&original, &other));
                assert!(!same_media(&other, &original));
            }
        }
        let original = album("10", "0123456789012", &[1, 2]);
        let mut swapped = original.clone();
        swapped.tracks[0].number = 2;
        swapped.tracks[1].number = 1;
        assert!(!same_media(&original, &swapped));
        swapped.catalog_id = "20".into();
        assert!(!same_media(&original, &swapped));
    }

    #[test]
    fn a_shared_barcode_reuses_only_the_release_with_the_same_printed_titles() {
        // Every edition here shares its barcode, recording codes and layout.
        let edition = |id: u32, change: &dyn Fn(&mut Value)| {
            let mut album = json!({
                "title": "Harbour Rooms", "version": null, "upc": "0600123000118",
                "tracks": {"items": [
                    {"id": id + 1, "title": "First Light", "isrc": "ZZSYN2604001", "disc_number": 1, "track_number": 1},
                    {"id": id + 2, "title": "Afterglow", "isrc": "ZZSYN2604002", "disc_number": 2, "track_number": 1}
                ]}
            });
            change(&mut album);
            planned_job(JobKind::Album, &id.to_string(), 6, album)
        };
        let original = edition(830_100, &|_| {});
        assert!(same_media(&original, &edition(830_200, &|_| {})));
        for (path, printed) in [
            ("/title", json!("Harbour Rooms (Deluxe)")),
            ("/title", Value::Null),
            ("/version", json!("Deluxe Edition")),
            ("/tracks/items/1/title", json!("Quarry Hymn")),
            ("/tracks/items/1/title", Value::Null),
            ("/tracks/items/1/version", json!("Live")),
        ] {
            let change = |album: &mut Value| {
                let (parent, field) = path.rsplit_once('/').unwrap();
                album.pointer_mut(parent).unwrap()[field] = printed.clone();
            };
            let other = edition(830_200, &change);
            assert!(!same_media(&original, &other), "{path} {printed}");
            assert!(!same_media(&other, &original), "{path} {printed}");
            // One catalog ID stays one release when the store corrects a title.
            let corrected = edition(830_100, &change);
            assert!(same_media(&original, &corrected), "{path} {printed}");
        }

        // A job stored before printed titles were recorded proves only its own catalog ID.
        let mut stored = serde_json::to_value(&original).unwrap();
        stored.as_object_mut().unwrap().remove("printed");
        for track in stored["tracks"].as_array_mut().unwrap() {
            track.as_object_mut().unwrap().remove("printed");
        }
        let stored: Job = serde_json::from_value(stored).unwrap();
        assert!(same_media(&stored, &original));
        assert!(!same_media(&stored, &edition(830_200, &|_| {})));
    }

    #[test]
    fn reuse_checks_codes_across_repeated_occurrences_of_an_id() {
        let mut first = album("10", "0123456789012", &[1, 2]);
        first.tracks[1].track_id = first.tracks[0].track_id.clone();
        let mut second = first.clone();
        first.tracks[0].isrc = Some("ZZSYN2603101".into());
        assert!(same_media(&first, &second));
        assert!(!same_media(&second, &first));
        second.tracks[1].isrc = Some(" zz-syn-26-03101 ".into());
        assert!(same_media(&second, &first));
        second.tracks[1].isrc = Some("ZZSYN2603201".into());
        assert!(!same_media(&first, &second));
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
