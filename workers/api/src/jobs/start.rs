//! A new job's work started from an alarm instead of a queue, whose delivery took up to 10 s.
//! Each start gets a ledger object of its own, which stores the tasks and sets an alarm for now.
//! An alarm has a queue consumer's time budget, unlike work left running after a response.

use std::time::Duration;

use serde_json::json;
use worker::{console_log, Env, Request, Response, Storage};

use super::consumer::{self, Task};
use super::ledger;
use crate::cost;

/// Path on a start's own ledger object.
pub(super) const PATH: &str = "/start";
const KEY: &str = "start";
/// The largest background job that starts from one alarm: one copy batch. A larger job spreads
/// over the copy queue's consumers instead.
const MAX_TASKS: usize = 8;

/// Start what can start without a queue and return the tasks still to be queued.
pub(super) async fn new_job(env: &Env, live: bool, tasks: Vec<Task>) -> Vec<Task> {
    if live {
        // Each live track gets its own alarm, so one never waits for another.
        let mut queued = Vec::new();
        for task in tasks {
            let started = matches!(task, Task::Live { .. })
                && from_alarm(env, std::slice::from_ref(&task)).await;
            if !started {
                queued.push(task);
            }
        }
        return queued;
    }
    if tasks.len() > MAX_TASKS {
        return tasks;
    }
    let copies: Vec<Task> = tasks.iter().cloned().map(Task::for_copy_queue).collect();
    if from_alarm(env, &copies).await {
        Vec::new()
    } else {
        tasks
    }
}

/// False when the object refused, so nothing was started.
async fn from_alarm(env: &Env, tasks: &[Task]) -> bool {
    let started: Result<serde_json::Value, _> = ledger::call_new(env, PATH, &tasks).await;
    started.is_ok()
}

/// The ledger object's side of a start.
pub(super) async fn serve(storage: &Storage, mut req: Request) -> worker::Result<Response> {
    let tasks: Vec<Task> = req.json().await?;
    storage.put(KEY, &tasks).await?;
    storage.set_alarm(Duration::ZERO).await?;
    Response::from_json(&json!({}))
}

/// Run the tasks this object was started with. False when it holds none. A task that must wait
/// goes to its queue, which owns retries. A failed requeue fails the alarm, which the platform
/// retries.
pub(super) async fn run(env: &Env, storage: &Storage) -> worker::Result<bool> {
    let Some(tasks) = storage.get::<Vec<Task>>(KEY).await? else {
        return Ok(false);
    };
    console_log!("{}", json!({"event": "job_start_alarm", "tasks": &tasks}));
    let (retries, activity) = cost::measure(consumer::run_now(env, tasks)).await;
    // Counted as the queue work it replaces; the daily report knows no other route for it.
    activity.log("queue");
    for (task, delay) in retries {
        super::send_after(env, task, delay).await?;
    }
    storage.delete(KEY).await?;
    Ok(true)
}
