use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use catalog_core::jobs::{valid_job_id, Job, JobKind, JobStatus, Priority, TaskState};
use chrono::{DateTime, SecondsFormat};
use serde::{Deserialize, Serialize};
use worker::{Env, Error, ListOptions, Request, Response, Storage};

use super::{can_access_kind, ledger};
use crate::{routes::Query, ApiError, Caller};

const BATCH_SIZE: u32 = 32;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Options {
    status: Option<JobStatus>,
    since_ms: u64,
    limit: usize,
    after: Option<Position>,
}

impl Options {
    fn parse(query: &Query) -> Result<Self, ApiError> {
        let status = match query.get("status") {
            None => None,
            Some("queued") => Some(JobStatus::Queued),
            Some("running") => Some(JobStatus::Running),
            Some("done") => Some(JobStatus::Done),
            Some("partial") => Some(JobStatus::Partial),
            Some("failed") => Some(JobStatus::Failed),
            Some("cancelled") => Some(JobStatus::Cancelled),
            Some(_) => return Err(ApiError::INVALID_JOB_STATUS),
        };
        let since_ms = query
            .get("since")
            .map(parse_since)
            .transpose()?
            .unwrap_or(0);
        let limit = query.number("limit", 20)?;
        if !(1..=100).contains(&limit) {
            return Err(ApiError::INVALID_PAGINATION);
        }
        let after = query
            .get("cursor")
            .map(|cursor| Position::decode(cursor).ok_or(ApiError::INVALID_CURSOR))
            .transpose()?;
        Ok(Self {
            status,
            since_ms,
            limit: limit as usize,
            after,
        })
    }
}

fn parse_since(value: &str) -> Result<u64, ApiError> {
    let time = DateTime::parse_from_rfc3339(value).map_err(|_| ApiError::INVALID_SINCE)?;
    // Round up to the first whole millisecond on or after the filter timestamp.
    let round_up = value.split_once('.').is_some_and(|(_, fraction)| {
        fraction
            .bytes()
            .take_while(u8::is_ascii_digit)
            .skip(3)
            .any(|digit| digit != b'0')
    });
    Ok((time.timestamp_millis() + i64::from(round_up)).max(0) as u64)
}

#[derive(Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct Position {
    created_at: u64,
    id: String,
}

impl Position {
    fn decode(encoded: &str) -> Option<Self> {
        if encoded.len() > 80 {
            return None;
        }
        let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
        let (created_at, id) = std::str::from_utf8(&bytes)
            .ok()?
            .strip_prefix("1:")?
            .split_once(':')?;
        let created_at: i64 = created_at.parse().ok()?;
        DateTime::from_timestamp_millis(created_at)?;
        valid_job_id(id).then_some(Self {
            created_at: u64::try_from(created_at).ok()?,
            id: id.to_owned(),
        })
    }

    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(format!("1:{}:{}", self.created_at, self.id))
    }
}

#[derive(Debug, Deserialize, Serialize)]
pub(super) struct Page {
    items: Vec<Item>,
    next_cursor: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Item {
    id: String,
    #[serde(rename = "type")]
    kind: JobKind,
    catalog_id: String,
    quality: u8,
    priority: Priority,
    status: JobStatus,
    tracks_done: usize,
    tracks_failed: usize,
    tracks_total: usize,
    created_at: String,
    updated_at: String,
}

fn timestamp(ms: u64) -> worker::Result<String> {
    i64::try_from(ms)
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .ok_or_else(|| Error::RustError("invalid timestamp in job ledger".to_owned()))
}

struct PageBuilder<'a> {
    key_sha256: &'a str,
    label: &'a str,
    options: Options,
    items: BTreeMap<Position, Item>,
}

impl PageBuilder<'_> {
    fn consider(&mut self, job: Job) -> worker::Result<()> {
        if !job.owned_by(self.key_sha256)
            || !can_access_kind(self.label, job.kind())
            || job.created_at < self.options.since_ms
        {
            return Ok(());
        }
        let status = job.status();
        let matches_status = match self.options.status {
            None => true,
            // Preserve the history returned by the existing failed filter.
            Some(JobStatus::Failed) => matches!(status, JobStatus::Failed | JobStatus::Partial),
            Some(filter) => filter == status,
        };
        if !matches_status {
            return Ok(());
        }
        let position = Position {
            created_at: job.created_at,
            id: job.id.clone(),
        };
        if self
            .options
            .after
            .as_ref()
            .is_some_and(|after| position >= *after)
        {
            return Ok(());
        }

        // Keep only the newest matches and one lookahead for next_cursor.
        if self.items.len() > self.options.limit {
            if self
                .items
                .first_key_value()
                .is_some_and(|(first, _)| position <= *first)
            {
                return Ok(());
            }
            self.items.pop_first();
        }
        let tracks_done = job.count(TaskState::Done);
        let tracks_failed = job.count(TaskState::Failed);
        self.items.insert(
            position,
            Item {
                kind: job.kind(),
                id: job.id,
                catalog_id: job.catalog_id,
                quality: job.quality,
                priority: job.priority,
                status,
                tracks_done,
                tracks_failed,
                tracks_total: job.tracks.len(),
                created_at: timestamp(job.created_at)?,
                updated_at: timestamp(
                    job.touched_at
                        .max(job.finished_at.unwrap_or_default())
                        .max(job.created_at),
                )?,
            },
        );
        Ok(())
    }

    fn finish(mut self) -> Page {
        let next_cursor = if self.items.len() > self.options.limit {
            self.items.pop_first();
            self.items
                .first_key_value()
                .map(|(position, _)| position.encode())
        } else {
            None
        };
        Page {
            items: self.items.into_values().rev().collect(),
            next_cursor,
        }
    }
}

pub(super) async fn read(
    storage: &Storage,
    key_sha256: &str,
    label: &str,
    options: Options,
) -> worker::Result<Page> {
    let mut page = PageBuilder {
        key_sha256,
        label,
        options,
        items: BTreeMap::new(),
    };
    visit_jobs(storage, |job| page.consider(job)).await?;
    Ok(page.finish())
}

pub(super) async fn visit_jobs(
    storage: &Storage,
    mut visit: impl FnMut(Job) -> worker::Result<()>,
) -> worker::Result<()> {
    // Job keys are UUIDs. Scan the retained records in bounded batches so existing jobs
    // appear on their first request and writes stay on the original job records.
    let mut start = ledger::JOB_PREFIX.to_owned();
    loop {
        let records = storage
            .list_with_options(
                ListOptions::new()
                    .prefix(ledger::JOB_PREFIX)
                    .start(&start)
                    .limit(BATCH_SIZE as usize),
            )
            .await?;
        for key in records.keys() {
            let key = key?;
            let job = serde_wasm_bindgen::from_value(records.get(&key))
                .map_err(|_| Error::RustError("invalid job ledger record".to_owned()))?;
            visit(job)?;
            // start is inclusive. Appending a byte advances past this fixed-length key.
            start = format!(
                "{}!",
                key.as_string()
                    .ok_or_else(|| Error::RustError("invalid job ledger key".to_owned()))?
            );
        }
        if records.size() < BATCH_SIZE {
            break;
        }
    }
    Ok(())
}

pub(crate) async fn handle(
    req: &Request,
    env: &Env,
    caller: &Caller,
) -> Result<Response, ApiError> {
    let url = req.url().map_err(|_| ApiError::INVALID_REQUEST_URL)?;
    let page: Page = ledger::call(
        env,
        &ledger::Command::List {
            key_sha256: caller.key_sha256(),
            label: caller.label.clone(),
            options: Options::parse(&Query::parse(&url)?)?,
        },
    )
    .await?;
    Response::from_json(&page).map_err(|_| ApiError::INTERNAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use catalog_core::jobs::{plan, CreateRequest, Meta};
    use serde_json::json;
    use worker::Url;

    fn query(text: &str) -> Query {
        Query::parse(&Url::parse(&format!("https://example.test/v1/jobs?{text}")).unwrap())
            .ok()
            .unwrap()
    }

    fn job(suffix: u8, created_at: u64, hash: &str) -> Job {
        let request = CreateRequest {
            priority: catalog_core::jobs::Priority::Normal,
            kind: JobKind::Album,
            id: "9".to_owned(),
            quality: 6,
            callback_url: Some("https://callback.example/done?key=private".to_owned()),
            max_retries: None,
            track_ids: None,
        };
        let album = json!({"tracks": {"items": [{"id": "1"}, {"id": "2"}]}});
        let mut job = Job::new(
            format!("00000000-0000-4000-8000-0000000000{suffix:02}"),
            "service".to_owned(),
            &request,
            plan(request.kind, &album, None).unwrap(),
            created_at,
        );
        job.key_sha256 = hash.to_owned();
        job
    }

    fn page(jobs: &[Job], query_text: &str) -> Page {
        let mut page = PageBuilder {
            key_sha256: "caller",
            label: "service",
            options: Options::parse(&query(query_text)).ok().unwrap(),
            items: BTreeMap::new(),
        };
        for job in jobs {
            page.consider(job.clone()).unwrap();
        }
        page.finish()
    }

    #[test]
    fn job_list_pages_by_creation_and_id_and_isolates_credentials() {
        let older = job(1, 1000, "caller");
        let first = job(3, 2000, "caller");
        let second = job(2, 2000, "caller");
        let foreign = job(4, 2000, "same-label-different-credential");
        let legacy = job(5, 2000, "");
        let new = job(6, 3000, "caller");
        let result = page(
            &[
                older.clone(),
                second.clone(),
                foreign.clone(),
                legacy.clone(),
                first.clone(),
            ],
            "limit=1",
        );
        assert_eq!(result.items[0].id, first.id);
        let cursor = result.next_cursor.unwrap();
        let remaining = page(
            &[
                new,
                foreign.clone(),
                legacy.clone(),
                first,
                older.clone(),
                second.clone(),
            ],
            &format!("limit=2&cursor={cursor}"),
        );
        assert_eq!(
            remaining
                .items
                .iter()
                .map(|job| &job.id)
                .collect::<Vec<_>>(),
            [&second.id, &older.id]
        );
        assert!(remaining.next_cursor.is_none());
        assert_eq!(
            serde_json::to_value(page(&[foreign, legacy], "")).unwrap(),
            json!({"items": [], "next_cursor": null})
        );
    }

    #[test]
    fn job_list_filters_and_projects_only_public_summary_fields() {
        let mut partial = job(1, 1000, "caller");
        partial.tracks[0].state = TaskState::Done;
        partial.tracks[1].state = TaskState::Failed;
        partial.finished_at = Some(3500);
        let mut cancelled = job(2, 2000, "caller");
        Meta::default().cancel(&mut cancelled, 4000);
        let queued = job(3, 3000, "caller");
        let mut running = job(4, 4000, "caller");
        running.tracks[0].state = TaskState::Running;
        let jobs = [
            partial.clone(),
            cancelled.clone(),
            queued.clone(),
            running.clone(),
        ];
        let result = page(&jobs, "status=partial&since=1970-01-01T01:00:01%2B01:00");
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            json!({
                "items": [{"id": partial.id, "type": "album", "catalog_id": "9", "quality": 6,
                           "priority": "normal", "status": "partial", "tracks_done": 1, "tracks_failed": 1, "tracks_total": 2,
                           "created_at": "1970-01-01T00:00:01.000Z", "updated_at": "1970-01-01T00:00:03.500Z"}],
                "next_cursor": null,
            })
        );
        assert!(
            page(&jobs, "status=partial&since=1970-01-01T00:00:01.000001Z")
                .items
                .is_empty()
        );
        assert!(page(
            &jobs,
            "status=partial&since=1970-01-01T00:00:01.0000000001Z"
        )
        .items
        .is_empty());
        for (status, id) in [
            ("cancelled", cancelled.id),
            ("queued", queued.id),
            ("running", running.id),
        ] {
            let result = page(&jobs, &format!("status={status}"));
            assert_eq!(result.items.len(), 1);
            assert_eq!(result.items[0].id, id);
        }
        assert!(page(&jobs, "limit=2").next_cursor.is_some());
        for query_text in ["", "limit=2", "status=running"] {
            crate::openapi::contract::assert_response(
                "get",
                "/v1/jobs",
                200,
                &serde_json::to_value(page(&jobs, query_text)).unwrap(),
            );
        }
    }

    #[test]
    fn job_list_partial_filter_is_exact_and_failed_filter_includes_partial() {
        let mut partial = job(1, 1000, "caller");
        partial.tracks[0].state = TaskState::Done;
        partial.tracks[1].state = TaskState::Failed;

        let mut failed = job(2, 2000, "caller");
        for track in &mut failed.tracks {
            track.state = TaskState::Failed;
        }

        let mut done = job(3, 3000, "caller");
        for track in &mut done.tracks {
            track.state = TaskState::Done;
        }

        let mut running = job(4, 4000, "caller");
        running.tracks[0].state = TaskState::Failed;

        let jobs = [partial, failed, done, running];
        let all = serde_json::to_value(page(&jobs, "")).unwrap();
        let items = all["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item["status"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["running", "done", "failed", "partial"]
        );
        assert_eq!(
            serde_json::to_value(page(&jobs, "status=partial")).unwrap(),
            json!({"items": [&items[3]], "next_cursor": null})
        );

        let first = serde_json::to_value(page(&jobs, "status=failed&limit=1")).unwrap();
        assert_eq!(first["items"], json!([&items[2]]));
        let cursor = first["next_cursor"].as_str().unwrap();
        let next = page(&jobs, &format!("status=failed&limit=1&cursor={cursor}"));
        assert_eq!(
            serde_json::to_value(next).unwrap(),
            json!({"items": [&items[3]], "next_cursor": null})
        );
    }

    #[test]
    fn job_list_validates_queries() {
        assert_eq!(Options::parse(&query("")).ok().unwrap().limit, 20);
        assert_eq!(Options::parse(&query("limit=100")).ok().unwrap().limit, 100);
        for (query_text, code) in [
            ("status=unknown", "invalid_job_status"),
            ("since=1970-01-01", "invalid_since"),
            ("limit=0", "invalid_pagination"),
            ("limit=101", "invalid_pagination"),
            ("cursor=", "invalid_cursor"),
            ("cursor=invalid", "invalid_cursor"),
        ] {
            assert_eq!(Options::parse(&query(query_text)).unwrap_err().code(), code);
        }
    }
}
