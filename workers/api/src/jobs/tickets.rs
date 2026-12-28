use catalog_core::jobs::{
    hex, ticket_id, ticket_time, valid_job_id, Guard, Settled, Ticket, TicketState,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use worker::{js_sys, Env, ListOptions, Response, Result, Storage};

use super::ledger::{self, Command, Created, RETENTION_MS};
use crate::{now_ms, ApiError, Caller};

const PREFIX: &str = "start-ticket:";
const PRUNE_PAGE: usize = 128;
/// With the hourly run, enough for about 98,000 expired tickets a day.
const PRUNE_PAGES: usize = 32;

fn ticket_key(id: &str) -> String {
    format!("{PREFIX}{id}")
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Start {
    ticket: String,
    body_hash: String,
}

impl Start {
    pub(super) fn new(ticket: &str, body: &[u8]) -> Self {
        Self {
            ticket: ticket.to_owned(),
            body_hash: hex(&Sha256::digest(body)),
        }
    }

    /// The open ticket, or the answer that a used, closed or unknown one gets.
    pub(super) async fn claim(
        self,
        storage: &Storage,
        key_sha256: &str,
    ) -> Result<std::result::Result<Claimed, Created>> {
        let Some(ticket) = load(storage, &self.ticket)
            .await?
            .filter(|ticket| ticket.key_sha256 == key_sha256)
        else {
            return Ok(Err(Created::NoTicket));
        };
        Ok(Err(match &ticket.state {
            TicketState::Open => {
                return Ok(Ok(Claimed {
                    start: self,
                    ticket,
                }))
            }
            TicketState::Closed => Created::Closed,
            TicketState::Started { body_hash, .. } if *body_hash != self.body_hash => {
                Created::Conflict
            }
            TicketState::Started { job, .. } => ledger::load(storage, job)
                .await?
                .map_or(Created::NoTicket, |job| Created::Existing(Box::new(job))),
        }))
    }
}

pub(super) struct Claimed {
    start: Start,
    ticket: Ticket,
}

impl Claimed {
    /// Adds the link between ticket and job to the write that saves the job.
    pub(super) fn bind(self, batch: &js_sys::Object, job: &str, now: u64) -> Result<()> {
        let ticket = Ticket {
            touched_at: now,
            state: TicketState::Started {
                job: job.to_owned(),
                body_hash: self.start.body_hash,
            },
            ..self.ticket
        };
        ledger::batch_entry(batch, &ticket_key(&self.start.ticket), &ticket)
    }
}

pub(crate) async fn open(env: &Env, caller: &Caller) -> std::result::Result<Response, ApiError> {
    let now = now_ms();
    let random = crate::random_id().map_err(|_| ApiError::INTERNAL)?;
    let id = ticket_id(now, &random);
    let ticket = Ticket {
        label: caller.label.clone(),
        key_sha256: caller.key_sha256(),
        touched_at: now,
        state: TicketState::Open,
    };
    let command = Command::OpenTicket {
        id: id.clone(),
        ticket,
    };
    ledger::call::<()>(env, &command).await?;
    Response::from_json(&json!({ "id": id }))
        .map(|response| response.with_status(201))
        .map_err(|_| ApiError::INTERNAL)
}

pub(crate) async fn close(
    env: &Env,
    id: &str,
    caller: &Caller,
) -> std::result::Result<Response, ApiError> {
    if !valid_job_id(id) {
        return Err(ApiError::NOT_FOUND);
    }
    let command = Command::CloseTicket {
        id: id.to_owned(),
        label: caller.label.clone(),
    };
    let settled: Option<Settled> = ledger::call(env, &command).await?;
    Response::from_json(&closing(settled.ok_or(ApiError::NOT_FOUND)?))
        .map_err(|_| ApiError::INTERNAL)
}

pub(crate) fn closing(settled: Settled) -> serde_json::Value {
    json!({ "state": settled })
}

async fn load(storage: &Storage, id: &str) -> Result<Option<Ticket>> {
    storage.get(&ticket_key(id)).await
}

pub(super) async fn store(storage: &Storage, id: &str, ticket: &Ticket) -> Result<()> {
    storage.put(&ticket_key(id), ticket).await
}

/// Refuses every later start with this ticket. `None` proves nothing. A missing job row is no proof
/// that the job ended, so it answers `None` too.
///
/// A restore closed every older ticket of the service, and can have forgotten newer ones. What any of
/// them started can still run until the service's wait is over, so none answers `Closed` before.
pub(super) async fn settle(
    storage: &Storage,
    id: &str,
    label: &str,
    guard: &Guard,
) -> Result<Option<Settled>> {
    let now = now_ms();
    let ticket = load(storage, id).await?;
    let forgotten = || ticket_time(id).is_some_and(|at| guard.may_have_forgotten(label, at));
    let known = match &ticket {
        Some(ticket) => ticket.label == label,
        None => forgotten(),
    };
    if !known {
        return Ok(None);
    }
    if guard.wait(label, now).is_some() {
        return Ok(Some(Settled::Running));
    }
    // An unknown ticket needs no row, because it never starts anything.
    let Some(ticket) = ticket.filter(|ticket| ticket.state != TicketState::Closed) else {
        return Ok(Some(Settled::Closed));
    };
    let batch = js_sys::Object::new();
    if let TicketState::Started { job, .. } = &ticket.state {
        let Some(job) = ledger::load(storage, job).await? else {
            return Ok(None);
        };
        if !ledger::meta(storage).await?.at_rest(&job, now) {
            return Ok(Some(Settled::Running));
        }
        ledger::batch_entry(&batch, &ledger::ended_key(&job.id), &true)?;
    }
    let ticket = Ticket {
        state: TicketState::Closed,
        ..ticket
    };
    ledger::batch_entry(&batch, &ticket_key(id), &ticket)?;
    storage.put_multiple_raw(batch).await?;
    Ok(Some(Settled::Closed))
}

/// The tickets of these services that are not closed, up to `limit` of them, oldest first.
async fn unclosed(
    storage: &Storage,
    of: &impl Fn(&str) -> bool,
    limit: usize,
) -> Result<Vec<(String, Ticket)>> {
    let mut found = Vec::new();
    let mut start = PREFIX.to_owned();
    loop {
        let options = ListOptions::new()
            .prefix(PREFIX)
            .start(&start)
            .limit(PRUNE_PAGE);
        let page = storage.list_with_options(options).await?;
        for key in page.keys() {
            let key = key?;
            let ticket: Ticket = serde_wasm_bindgen::from_value(page.get(&key))?;
            let key = key.as_string().unwrap_or_default();
            start = format!("{key}!");
            if of(&ticket.label) && ticket.state != TicketState::Closed {
                found.push((key, ticket));
                if found.len() == limit {
                    return Ok(found);
                }
            }
        }
        if (page.size() as usize) < PRUNE_PAGE {
            return Ok(found);
        }
    }
}

pub(super) async fn any_open(storage: &Storage, of: &impl Fn(&str) -> bool) -> Result<bool> {
    Ok(!unclosed(storage, of, 1).await?.is_empty())
}

/// Closes every ticket of these services, whatever it started. The job of each is over for good.
pub(super) async fn close_all(storage: &Storage, of: &impl Fn(&str) -> bool) -> Result<()> {
    for (key, ticket) in unclosed(storage, of, usize::MAX).await? {
        let batch = js_sys::Object::new();
        if let TicketState::Started { job, .. } = &ticket.state {
            ledger::batch_entry(&batch, &ledger::ended_key(job), &true)?;
        }
        let state = TicketState::Closed;
        ledger::batch_entry(&batch, &key, &Ticket { state, ..ticket })?;
        storage.put_multiple_raw(batch).await?;
    }
    Ok(())
}

/// Deletes expired tickets, oldest first and at most a fixed number, so a backlog cannot hold up the
/// ledger. The next run takes the rest.
pub(super) async fn prune(storage: &Storage, now: u64) -> Result<()> {
    let cutoff = now.saturating_sub(RETENTION_MS);
    let end = ticket_key(&ticket_id(cutoff, "00000000-0000-0000-0000-000000000000"));
    let mut start = PREFIX.to_owned();
    for _ in 0..PRUNE_PAGES {
        let page = storage
            .list_with_options(
                ListOptions::new()
                    .prefix(PREFIX)
                    .start(&start)
                    .end(&end)
                    .limit(PRUNE_PAGE),
            )
            .await?;
        for key in page.keys() {
            let key = key?;
            let ticket: Option<Ticket> = serde_wasm_bindgen::from_value(page.get(&key)).ok();
            let Some(key) = key.as_string() else {
                continue;
            };
            if ticket.is_none_or(|ticket| ticket.touched_at < cutoff) {
                storage.delete(&key).await?;
            }
            // start is inclusive, so a trailing byte moves past this key.
            start = format!("{key}!");
        }
        if (page.size() as usize) < PRUNE_PAGE {
            break;
        }
    }
    Ok(())
}
