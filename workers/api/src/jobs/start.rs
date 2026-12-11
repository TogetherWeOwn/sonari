//! An alarm has a queue consumer's time budget, unlike work left running after a response.

use std::time::Duration;

use serde_json::json;
use worker::{console_log, Env, Request, Response, Storage};

use super::consumer::{self, Task};
use super::ledger;
use crate::cost;

pub(super) const PATH: &str = "/start";
const KEY: &str = "start";
const MAX_TASKS: usize = 8;

pub(super) async fn new_job(env: &Env, live: bool, tasks: Vec<Task>) -> Vec<Task> {
    if live {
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

async fn from_alarm(env: &Env, tasks: &[Task]) -> bool {
    let started: Result<serde_json::Value, _> = ledger::call_new(env, PATH, &tasks).await;
    started.is_ok()
}

pub(super) async fn serve(storage: &Storage, mut req: Request) -> worker::Result<Response> {
    let tasks: Vec<Task> = req.json().await?;
    storage.put(KEY, &tasks).await?;
    storage.set_alarm(Duration::ZERO).await?;
    Response::from_json(&json!({}))
}

/// A failed requeue fails the alarm, which the platform retries.
pub(super) async fn run(env: &Env, storage: &Storage) -> worker::Result<bool> {
    let Some(tasks) = storage.get::<Vec<Task>>(KEY).await? else {
        return Ok(false);
    };
    console_log!("{}", json!({"event": "job_start_alarm", "tasks": &tasks}));
    let (retries, activity) = cost::measure(consumer::run_now(env, tasks)).await;
    activity.log("queue");
    for (task, delay) in retries {
        super::send_after(env, task, delay).await?;
    }
    storage.delete(KEY).await?;
    Ok(true)
}
