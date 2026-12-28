//! A start whose outcome a caller can still settle after the reply was lost.

use serde::{Deserialize, Serialize};

use super::{Job, Meta, LEASE_MS, OWNER};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Ticket {
    pub label: String,
    pub key_sha256: String,
    /// When it was opened, then when it started its job. Retention counts from here.
    pub touched_at: u64,
    pub state: TicketState,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketState {
    Open,
    Started {
        job: String,
        body_hash: String,
    },
    /// Final. The ticket starts nothing, and nothing it started runs again.
    Closed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Settled {
    Running,
    Closed,
}

/// A version 7 UUID made from a random one. These IDs sort by time, so cleanup reads old ones only.
pub fn ticket_id(now: u64, random: &str) -> String {
    let time = format!("{now:012x}");
    format!("{}-{}-7{}", &time[..8], &time[8..], &random[15..])
}

/// When a ticket with this ID was opened. Other IDs have no time.
pub fn ticket_time(id: &str) -> Option<u64> {
    let time = [id.get(..8)?, id.get(9..13)?].concat();
    let made_here = id.as_bytes().get(14) == Some(&b'7');
    u64::from_str_radix(&time, 16).ok().filter(|_| made_here)
}

impl Job {
    pub fn keep_until(&mut self, until: u64) {
        self.replay_until = self.replay_until.max(Some(until));
    }
}

impl Meta {
    /// Whether nothing of this job can still run. A stopped run can leave work behind for up to one
    /// lease. Artwork is part of that work and has no lease, so a retry does not end the wait.
    pub fn at_rest(&self, job: &Job, now: u64) -> bool {
        self.rests_since(job, now).is_some()
    }

    /// Since when nothing of this job can run, or `None` while something can.
    pub fn rests_since(&self, job: &Job, now: u64) -> Option<u64> {
        let finished_at = job.finished_at?;
        let stopped_at = job.failure_reason.as_ref().and(job.finished_at);
        let left_behind = job.retry_started_at.max(stopped_at);
        let leases = self.leases.iter().filter(|lease| lease.job == job.id);
        let over = leases
            .map(|lease| lease.until)
            .chain(left_behind.map(|at| at + LEASE_MS))
            .max();
        over.is_none_or(|at| at <= now)
            .then(|| finished_at.max(over.unwrap_or_default()))
    }

    /// Whether a service's job can still run, also a live, cancelled or old one. One service at a
    /// time may download, so a job of another label is what an earlier one left behind. The owner's
    /// jobs are apart.
    pub fn occupies(&self, job: &Job, now: u64) -> bool {
        job.key != OWNER && !self.at_rest(job, now)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{
        valid_job_id, Acquire, Admission, CreateRequest, JobKind, Outcome, Plan, PlannedTrack,
        Priority, Retry,
    };
    use super::*;

    const RANDOM: &str = "0b7d4c6e-1f7a-4a59-9d1e-2c3b4a5d6e7f";

    fn started() -> (Meta, Job, u64) {
        let request = CreateRequest {
            kind: JobKind::Track,
            priority: Priority::Normal,
            id: "1".into(),
            quality: 6,
            callback_url: None,
            max_retries: Some(0),
            track_ids: None,
        };
        let track = PlannedTrack {
            track_id: "1".into(),
            disc: 1,
            number: 1,
            title: None,
            printed: None,
            isrc: None,
        };
        let plan = Plan {
            title: None,
            printed: None,
            upc: None,
            tracks: vec![track],
            assets: Vec::new(),
            album_incomplete: false,
        };
        let mut job = Job::new("job".into(), "service".into(), &request, plan, 0);
        let mut meta = Meta::default();
        assert_eq!(meta.admit(&job, 1, 0), Admission::Admitted);
        let token = go(&mut meta, &mut job, 10);
        (meta, job, token)
    }

    fn go(meta: &mut Meta, job: &mut Job, now: u64) -> u64 {
        let Acquire::Go { token } = meta.acquire(job, 0, 2, now) else {
            panic!("no lease");
        };
        token
    }

    fn failed() -> Outcome {
        Outcome::Failed {
            error: "file_unavailable".into(),
            retryable: false,
            retry_delay: 0,
            restriction: None,
        }
    }

    #[test]
    fn a_job_rests_once_its_transfer_reported_back() {
        let (mut meta, mut job, token) = started();
        assert!(!meta.at_rest(&job, 20));
        assert!(!Meta::default().at_rest(&job, 20));
        let still_leased = meta.clone();
        meta.complete(&mut job, 0, token, failed(), 30);
        assert!(meta.at_rest(&job, 30));
        assert!(!still_leased.at_rest(&job, 30));
    }

    #[test]
    fn a_stopped_job_rests_only_after_the_last_lease_it_could_hold() {
        let (mut meta, mut job, token) = started();
        meta.cancel(&mut job, 30);
        meta.complete(&mut job, 0, token, failed(), 40);
        assert!(job.is_terminal());
        assert!(!meta.at_rest(&job, 30 + LEASE_MS - 1));
        assert!(meta.at_rest(&job, 30 + LEASE_MS));
        assert!(meta.occupies(&job, 30 + LEASE_MS - 1));
        assert!(!meta.occupies(&job, 30 + LEASE_MS));
        job.key = OWNER.into();
        assert!(!meta.occupies(&job, 30));
    }

    #[test]
    fn a_retry_does_not_hide_what_the_cancelled_run_left_behind() {
        let (mut meta, mut job, token) = started();
        meta.cancel(&mut job, 30);
        meta.complete(&mut job, 0, token, failed(), 40);
        let retried_at = 5_000;
        let retry = meta.retry(&mut job, false, 1, "output".into(), retried_at);
        assert!(matches!(retry, Retry::Started(_)));
        let token = go(&mut meta, &mut job, retried_at);
        meta.complete(&mut job, 0, token, failed(), retried_at + 1);
        assert!(job.finished_at.is_some() && job.failure_reason.is_none());
        assert!(!meta.at_rest(&job, retried_at + LEASE_MS - 1));
        assert!(meta.at_rest(&job, retried_at + LEASE_MS));
    }

    #[test]
    fn ticket_ids_are_job_shaped_and_sort_by_time() {
        let at = |now| ticket_id(now, RANDOM);
        assert_eq!(at(0x0192_ab34_cd56), "0192ab34-cd56-7a59-9d1e-2c3b4a5d6e7f");
        assert!(valid_job_id(&at(1_798_000_000_000)));
        assert!(at(1_798_000_000_000) < at(1_798_000_000_001));
        assert!(at(0xffff) < at(0x1_0000));
        assert_eq!(ticket_time(&at(0x0192_ab34_cd56)), Some(0x0192_ab34_cd56));
        for other in [RANDOM, "", "0192ab34"] {
            assert_eq!(ticket_time(other), None);
        }
    }

    #[test]
    fn stored_tickets_keep_their_shape() {
        let ticket = Ticket {
            label: "service".into(),
            key_sha256: "hash".into(),
            touched_at: 5,
            state: TicketState::Open,
        };
        let open =
            json!({"label": "service", "key_sha256": "hash", "touched_at": 5, "state": "open"});
        assert_eq!(serde_json::to_value(&ticket).unwrap(), open);
        let started = json!({"started": {"job": "job", "body_hash": "body"}});
        let state: TicketState = serde_json::from_value(started).unwrap();
        assert!(matches!(state, TicketState::Started { .. }));
        assert_eq!(serde_json::to_value(TicketState::Closed).unwrap(), "closed");
    }
}
