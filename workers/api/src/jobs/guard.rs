//! `STARTS_ONLY` names the service whose jobs need a start. `LEDGER_RESTORE` gets its first value
//! together with it and a new one for each restore of the ledger. Both are deployed and no stored
//! row, so a restore cannot undo them, and the first value announces a restore to before itself.
//! The ledger reads them and not the Worker, so they also reach what was accepted before.

use catalog_core::jobs::{Guard, OWNER};
use worker::{Env, Result, Storage};

use super::{ledger, list, tickets};

const GUARD: &str = "guard";
const STARTS_ONLY: &str = "STARTS_ONLY";
const LEDGER_RESTORE: &str = "LEDGER_RESTORE";

fn setting(env: &Env, name: &str) -> Option<String> {
    let value = env.var(name).ok()?.to_string();
    (!value.is_empty()).then_some(value)
}

/// Every command and the sweep read this first, so nothing uses a row that a restore brought back
/// before the service's rows are over.
pub(super) async fn read(storage: &Storage, env: &Env, now: u64) -> Result<Guard> {
    let stored: Guard = storage.get(GUARD).await?.unwrap_or_default();
    let mut guard = stored.clone();
    let restore = setting(env, LEDGER_RESTORE).unwrap_or_default();
    if guard.follow(setting(env, STARTS_ONLY), restore, now) {
        end_all(storage, |label| guard.ends(&stored, label), now).await?;
    }
    if guard != stored {
        // Saved last, so a run that stops halfway starts again.
        storage.put(GUARD, &guard).await?;
    }
    Ok(guard)
}

/// Closes every start of the service and ends every job of it, as rows that this release and older
/// ones leave alone. A restore can have undone that a caller was told so, and nothing in the ledger
/// tells which. What is still wanted needs a new start.
async fn end_all(storage: &Storage, ends: impl Fn(&str) -> bool, now: u64) -> Result<()> {
    tickets::close_all(storage, &ends).await?;
    let mut meta = ledger::meta(storage).await?;
    let mut changed = Vec::new();
    list::visit_jobs(storage, |mut job| {
        if ends(&job.key) && meta.retire(&mut job, now) {
            changed.push(job);
        }
        Ok(())
    })
    .await?;
    for job in &changed {
        ledger::save_ended(storage, job).await?;
    }
    ledger::save_meta(storage, &meta).await
}

/// Once the setting is gone, ends the protection after every start is closed, every job is over and
/// one more lease has passed.
pub(super) async fn lift(
    storage: &Storage,
    env: &Env,
    mut guard: Guard,
    now: u64,
) -> Result<Guard> {
    if guard.is_on() && setting(env, STARTS_ONLY).is_none() {
        let meta = ledger::meta(storage).await?;
        let covered = |label: &str| guard.covers(label);
        let open = tickets::any_open(storage, &covered).await?;
        let mut rests_since = (!open).then_some(0);
        list::visit_jobs(storage, |job| {
            if covered(&job.key) {
                let since = meta.rests_since(&job, now);
                rests_since = rests_since.zip(since).map(|(a, b)| a.max(b));
            }
            Ok(())
        })
        .await?;
        guard.lift(rests_since, now);
        storage.put(GUARD, &guard).await?;
    }
    Ok(guard)
}

/// The job limit of a service when its job is saved, and `None` once it may not download. A request
/// can wait after its key was checked, so the limit and the right that it came with can be old. That
/// also goes for an earlier label of the service. Without the settings, the limit stays as it came.
pub(super) fn cap_now(env: &Env, guard: &Guard, label: &str, asked: u32) -> Option<u32> {
    if label == OWNER || !guard.is_known() {
        return Some(asked);
    }
    let limit = super::policies(env).ok()?.job_limit(label)?;
    Some(limit.min(asked))
}
