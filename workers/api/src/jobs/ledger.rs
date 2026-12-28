use catalog_core::jobs::{
    utc_day, Acquire, Admission, CallbackNext, Claim, Completion, Guard, Job, JobStatus, Meta,
    Outcome, Promotion, R2Usage, Retry, StoredFile, TaskState, Ticket, TransferCheckpoint,
    UploadCheckpoint,
};
use std::{collections::HashSet, time::Duration};

use futures_util::lock::Mutex;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::json;
use worker::{
    console_log, durable_object, js_sys, wasm_bindgen::JsValue, DurableObject, Env, ListOptions,
    Method, Request, RequestInit, Response, Result, State, Storage, Stub,
};

use super::{consumer::Task, cover, dedupe, guard, list, start, tickets};
use crate::{cost, cost::Traffic, keys::registry, now_ms, refresh, ApiError};

const META: &str = "meta";
pub(super) const JOB_PREFIX: &str = "job:";
const UPSTREAM_NEXT: &str = "upstream-next";
const OBJECT: &str = "ledger";
pub(crate) const RETENTION_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const ALARM_MS: u64 = 10 * 60 * 1_000;

#[derive(Deserialize, Serialize)]
pub(crate) struct UsageKey {
    pub label: String,
    pub hash: String,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(default)]
struct KeyCounts {
    requests_today: u64,
    jobs_today: u64,
    jobs_succeeded: u64,
    jobs_failed: u64,
    traffic: Traffic,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct KeyTraffic {
    hash: String,
    at_ms: u64,
    traffic: Traffic,
}

impl KeyTraffic {
    pub fn from_job(job: &Job, at_ms: u64, traffic: Traffic) -> Option<Self> {
        (!job.key_sha256.is_empty() && traffic != Traffic::default()).then(|| Self {
            hash: job.key_sha256.clone(),
            at_ms,
            traffic,
        })
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct DailyUsage {
    day: String,
    jobs_started: u64,
    jobs_succeeded: u64,
    jobs_failed: u64,
    #[serde(flatten)]
    traffic: Traffic,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct UsageSnapshot {
    pub jobs_in_flight: usize,
    requests_today: u64,
    jobs_today: u64,
    /// Whether this service can only create a job with a start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    starts_required: bool,
    /// Services' jobs without a start that can still run. Only there while the ledger refuses new
    /// ones and is not waiting after a restore, so 0 stays 0 until the next restore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    jobs_without_start: Option<usize>,
    /// Whether this ledger saw that protection end. Without both, it does not know of any, and then
    /// an older release is not safe either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    starts_ended: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct UsageReport {
    pub day: String,
    pub snapshots: Vec<UsageSnapshot>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(from = "Option<String>", into = "Option<String>")]
pub(crate) enum ReadAs {
    Key(String),
    Internal,
}

impl From<Option<String>> for ReadAs {
    fn from(key: Option<String>) -> Self {
        key.map_or(Self::Internal, Self::Key)
    }
}

impl From<ReadAs> for Option<String> {
    fn from(read: ReadAs) -> Self {
        match read {
            ReadAs::Key(key) => Some(key),
            ReadAs::Internal => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(crate) enum Command {
    Create {
        job: Box<Job>,
        max_jobs_in_flight: u32,
        replay: Option<dedupe::ReplayKey>,
    },
    OpenTicket {
        id: String,
        ticket: Ticket,
    },
    /// Not a field of `Create`: a ledger of an older release would ignore the field and accept a
    /// start that was closed.
    CreateWithTicket {
        job: Box<Job>,
        max_jobs_in_flight: u32,
        start: tickets::Start,
    },
    CloseTicket {
        id: String,
        label: String,
    },
    Replay {
        key: dedupe::ReplayKey,
        key_sha256: String,
        label: String,
    },
    Get {
        id: String,
        key_sha256: ReadAs,
    },
    Lane {
        id: String,
    },
    Status {
        id: String,
        key_sha256: String,
    },
    List {
        key_sha256: String,
        label: String,
        options: list::Options,
    },
    Cancel {
        id: String,
        key_sha256: String,
        label: String,
    },
    Retry {
        id: String,
        key_sha256: String,
        label: String,
        max_jobs_in_flight: u32,
    },
    CanWrite {
        id: String,
        #[serde(default)]
        retry_started_at: Option<u64>,
    },
    CanWriteTransfer {
        id: String,
        track: usize,
        token: u64,
    },
    CleanupPending {
        id: String,
    },
    CleanupComplete {
        id: String,
        started_at: u64,
    },
    InstallCanary,
    Acquire {
        id: String,
        track: usize,
        max_concurrency: u32,
        #[serde(default)]
        copy: bool,
    },
    Checkpoint {
        id: String,
        track: usize,
        token: u64,
        upload: UploadCheckpoint,
    },
    Handoff {
        id: String,
        track: usize,
        token: u64,
    },
    CheckpointTransfer {
        id: String,
        track: usize,
        token: u64,
        transfer: Option<TransferCheckpoint>,
    },
    UpstreamPace {
        cooldown: Option<u32>,
    },
    Complete {
        id: String,
        track: usize,
        token: u64,
        outcome: Outcome,
        usage: R2Usage,
        #[serde(default)]
        key_traffic: Option<KeyTraffic>,
    },
    Assets {
        id: String,
        #[serde(default)]
        retry_started_at: Option<u64>,
        results: Vec<std::result::Result<StoredFile, String>>,
        usage: R2Usage,
        #[serde(default)]
        key_traffic: Option<KeyTraffic>,
    },
    Abandon {
        id: String,
        error: String,
    },
    ClaimCallback {
        id: String,
    },
    Callback {
        id: String,
        token: u64,
        status: Option<u16>,
    },
    RedeliverCallback {
        id: String,
        key_sha256: String,
    },
    Usage {
        usage: R2Usage,
        #[serde(default)]
        key_traffic: Option<KeyTraffic>,
    },
    KeyRequest {
        hash: String,
        at_ms: u64,
        read: Vec<UsageKey>,
        #[serde(default)]
        traffic: Traffic,
    },
    KeyHistory {
        keys: Vec<UsageKey>,
        days: Vec<String>,
    },
    Slot {
        max_concurrency: u32,
    },
    Release {
        token: u64,
    },
    Report {
        day: String,
    },
    RetainedSnapshot {
        day: String,
        previous_day: String,
        bytes: u64,
    },
    Sweep,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub(super) enum Created {
    New,
    Existing(Box<Job>),
    Promoted(Box<Job>),
    Busy,
    Conflict,
    Closed,
    NoTicket,
    StartRequired,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Placed {
    pub job: Job,
    pub tracks_ahead: usize,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Cancelled {
    pub job: Job,
    pub changed: bool,
    pub notify: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Retried {
    pub job: Job,
    pub result: Retry,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Acquired {
    pub token: Option<u64>,
    pub skip: bool,
    #[serde(default)]
    pub recover_only: bool,
    #[serde(default)]
    pub handed_off: bool,
    pub job: Option<Job>,
    pub retry_after: Option<u32>,
    pub notify: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Notify {
    pub notify: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Checkpointed {
    pub saved: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Claimed {
    pub job: Option<Job>,
    pub token: Option<u64>,
    pub retry_after: Option<u32>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CallbackReply {
    pub retry_after: Option<u32>,
}

pub(crate) async fn call<T: DeserializeOwned>(
    env: &Env,
    command: &Command,
) -> std::result::Result<T, ApiError> {
    call_at(env, OBJECT, "/command", command).await
}

pub(crate) struct Idempotent(Command);

impl Idempotent {
    pub(crate) fn can_write(job: &Job) -> Self {
        Self(Command::CanWrite {
            id: job.id.clone(),
            retry_started_at: job.retry_started_at,
        })
    }

    pub(crate) fn can_write_transfer(id: String, track: usize, token: u64) -> Self {
        Self(Command::CanWriteTransfer { id, track, token })
    }

    pub(crate) fn checkpoint(
        id: String,
        track: usize,
        token: u64,
        upload: UploadCheckpoint,
    ) -> Self {
        Self(Command::Checkpoint {
            id,
            track,
            token,
            upload,
        })
    }

    pub(crate) fn checkpoint_transfer(
        id: String,
        track: usize,
        token: u64,
        transfer: Option<TransferCheckpoint>,
    ) -> Self {
        Self(Command::CheckpointTransfer {
            id,
            track,
            token,
            transfer,
        })
    }
}

const RESEND_DELAYS_MS: [u64; 2] = [250, 1_000];

pub(crate) async fn call_idempotent<T: DeserializeOwned>(
    env: &Env,
    Idempotent(command): &Idempotent,
) -> std::result::Result<T, ApiError> {
    let mut delays = RESEND_DELAYS_MS.iter();
    loop {
        match call(env, command).await {
            Err(error) if error.code() == ApiError::JOB_LEDGER_UNAVAILABLE.code() => {
                let Some(&delay) = delays.next() else {
                    return Err(error);
                };
                worker::Delay::from(Duration::from_millis(delay)).await;
            }
            result => return result,
        }
    }
}

pub(crate) async fn call_at<T: DeserializeOwned>(
    env: &Env,
    object: &str,
    path: &str,
    command: &impl Serialize,
) -> std::result::Result<T, ApiError> {
    let stub = env
        .durable_object("JOB_LEDGER")
        .and_then(|namespace| namespace.id_from_name(object)?.get_stub());
    call_stub(stub, path, command).await
}

/// A new name costs a global uniqueness check of up to a few hundred milliseconds; a unique id
/// needs none.
pub(crate) async fn call_new<T: DeserializeOwned>(
    env: &Env,
    path: &str,
    command: &impl Serialize,
) -> std::result::Result<T, ApiError> {
    let stub = env
        .durable_object("JOB_LEDGER")
        .and_then(|namespace| namespace.unique_id()?.get_stub());
    call_stub(stub, path, command).await
}

async fn call_stub<T: DeserializeOwned>(
    stub: Result<Stub>,
    path: &str,
    command: &impl Serialize,
) -> std::result::Result<T, ApiError> {
    let unavailable = || ApiError::JOB_LEDGER_UNAVAILABLE;
    let stub = stub.map_err(|_| unavailable())?;
    let body = serde_json::to_string(command).map_err(|_| ApiError::INTERNAL)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_body(Some(body.into()));
    let request = Request::new_with_init(&format!("https://ledger.internal{path}"), &init)
        .map_err(|_| ApiError::INTERNAL)?;
    let mut response = stub
        .fetch_with_request(request)
        .await
        .map_err(|_| unavailable())?;
    if response.status_code() != 200 {
        return Err(unavailable());
    }
    response.json().await.map_err(|_| unavailable())
}

#[durable_object]
pub struct JobLedger {
    state: State,
    env: Env,
    cover_fill: Mutex<()>,
    credentials: Mutex<()>,
    creating: Mutex<()>,
    refresh: refresh::Coordinator,
}

impl DurableObject for JobLedger {
    fn new(state: State, env: Env) -> Self {
        Self {
            state,
            env,
            cover_fill: Mutex::new(()),
            credentials: Mutex::new(()),
            creating: Mutex::new(()),
            refresh: refresh::Coordinator::default(),
        }
    }

    async fn fetch(&self, mut req: Request) -> Result<Response> {
        if req.path() == refresh::PATH {
            let storage = self.state.storage();
            let (response, activity) =
                cost::measure(self.refresh.serve(&storage, &self.env, req)).await;
            if activity.traffic.upstream_calls > 0 {
                activity.log(cost::CREDENTIAL_REFRESH);
            }
            return response;
        }
        if req.path() == cover::FILL_PATH {
            return cover::serve_fill(&self.env, &self.cover_fill, req).await;
        }
        if req.path() == start::PATH {
            return start::serve(&self.state.storage(), req).await;
        }
        if req.path() == registry::PATH {
            let _guard = self.credentials.lock().await;
            return registry::serve(&self.state.storage(), &self.env, req).await;
        }
        let command: Command = req.json().await?;
        let storage = self.state.storage();
        let now = now_ms();
        let guard = guard::read(&storage, &self.env, now).await?;
        match command {
            Command::Create {
                job,
                max_jobs_in_flight,
                replay,
            } => {
                let _creating = self.creating.lock().await;
                let created = self
                    .create_job(&storage, &guard, *job, max_jobs_in_flight, replay, None)
                    .await?;
                Response::from_json(&created)
            }
            Command::OpenTicket { id, ticket } => {
                tickets::store(&storage, &id, &ticket).await?;
                Response::from_json(&())
            }
            Command::CreateWithTicket {
                job,
                max_jobs_in_flight,
                start,
            } => {
                let _creating = self.creating.lock().await;
                let start = Some(start);
                let created = self
                    .create_job(&storage, &guard, *job, max_jobs_in_flight, None, start)
                    .await?;
                Response::from_json(&created)
            }
            Command::CloseTicket { id, label } => {
                let _creating = self.creating.lock().await;
                Response::from_json(&tickets::settle(&storage, &id, &label, &guard).await?)
            }
            Command::Replay {
                key,
                key_sha256,
                label,
            } => {
                let _creating = self.creating.lock().await;
                Response::from_json(
                    &dedupe::replay(&storage, &key, &key_sha256, &label, now_ms()).await?,
                )
            }
            Command::Get { id, key_sha256 } => {
                let job = load(&storage, &id).await?.filter(|job| match &key_sha256 {
                    ReadAs::Key(key) => job.owned_by(key),
                    ReadAs::Internal => true,
                });
                Response::from_json(&job)
            }
            Command::Lane { id } => Response::from_json(&meta(&storage).await?.lane(&id)),
            Command::Status { id, key_sha256 } => {
                let placed = match load(&storage, &id)
                    .await?
                    .filter(|job| job.owned_by(&key_sha256))
                {
                    Some(job) => Some(Placed {
                        tracks_ahead: tracks_ahead(&storage, &job, now).await?,
                        job,
                    }),
                    None => None,
                };
                Response::from_json(&placed)
            }
            Command::List {
                key_sha256,
                label,
                options,
            } => {
                let page = list::read(&storage, &key_sha256, &label, options).await?;
                Response::from_json(&page)
            }
            Command::Cancel {
                id,
                key_sha256,
                label,
            } => {
                let job = load(&storage, &id).await?.filter(|job| {
                    job.owned_by(&key_sha256) && super::can_access_kind(&label, job.kind())
                });
                let Some(mut job) = job else {
                    return Response::from_json(&Option::<Cancelled>::None);
                };
                let changed = !job.is_terminal();
                let mut notify = false;
                if changed {
                    let mut meta = meta(&storage).await?;
                    notify = meta.cancel(&mut job, now);
                    arm(&storage, now).await?;
                    save(&storage, &job, &meta, None).await?;
                }
                Response::from_json(&Some(Cancelled {
                    job,
                    changed,
                    notify,
                }))
            }
            Command::Retry {
                id,
                key_sha256,
                label,
                max_jobs_in_flight,
            } => {
                let _creating = self.creating.lock().await;
                let covered = guard.covers(&label);
                let mut running = 0;
                if covered {
                    let before = meta(&storage).await?;
                    list::visit_jobs(&storage, |other| {
                        running += u32::from(other.id != id && before.occupies(&other, now));
                        Ok(())
                    })
                    .await?;
                }
                let job = load(&storage, &id).await?.filter(|job| {
                    job.owned_by(&key_sha256) && super::can_access_kind(&label, job.kind())
                });
                let Some(mut job) = job else {
                    return Response::from_json(&Option::<Retried>::None);
                };
                let ended = ended_for_good(&storage, &id).await? || (covered && !job.has_start);
                let waits = guard.wait(&label, now).is_some();
                let cap = guard::cap_now(&self.env, &guard, &label, max_jobs_in_flight);
                let full = cap.is_none_or(|cap| covered && (waits || running >= cap));
                let cap = cap.unwrap_or_default();
                let mut meta = meta(&storage).await?;
                let output_id = crate::random_id()?;
                let result = match meta.retry(&mut job, ended, cap, output_id, now) {
                    Retry::Started(_) if full => Retry::Busy,
                    result => result,
                };
                if matches!(result, Retry::Started(_)) {
                    arm(&storage, now).await?;
                    let key = key_usage_key(&utc_day(now), &job.key_sha256);
                    let mut counts = key_counts(&storage, &key).await?;
                    counts.jobs_today += 1;
                    save(&storage, &job, &meta, Some((key, counts))).await?;
                }
                Response::from_json(&Some(Retried { job, result }))
            }
            Command::CanWrite {
                id,
                retry_started_at,
            } => {
                let can_write = load(&storage, &id)
                    .await?
                    .is_some_and(|job| !job.cancelled && job.retry_started_at == retry_started_at);
                Response::from_json(&can_write)
            }
            Command::CanWriteTransfer { id, track, token } => {
                let can_write = match load(&storage, &id).await? {
                    Some(job) => meta(&storage)
                        .await?
                        .can_checkpoint_track(&job, track, token, now),
                    None => false,
                };
                Response::from_json(&can_write)
            }
            Command::CleanupPending { id } => {
                Response::from_json(&meta(&storage).await?.cleanup.contains_key(&id))
            }
            Command::CleanupComplete { id, started_at } => {
                let mut meta = meta(&storage).await?;
                if meta.finish_cleanup(&id, started_at) {
                    storage.put(META, &meta).await?;
                }
                Response::from_json(&())
            }
            Command::UpstreamPace { cooldown } => {
                let mut next = storage.get(UPSTREAM_NEXT).await?.unwrap_or_default();
                let wait = crate::upstream::pace(&mut next, now_ms(), cooldown);
                if wait == 0 {
                    storage.put(UPSTREAM_NEXT, next).await?;
                }
                Response::from_json(&wait)
            }
            Command::InstallCanary => {
                let job = crate::canary::fixture_job(now);
                storage.put(&job_key(&job.id), &job).await?;
                Response::from_json(&())
            }
            Command::Acquire {
                id,
                track,
                max_concurrency,
                copy,
            } => {
                let Some(mut job) = load(&storage, &id).await? else {
                    return Response::from_json(&Acquired {
                        token: None,
                        skip: true,
                        recover_only: false,
                        handed_off: false,
                        job: None,
                        retry_after: None,
                        notify: false,
                    });
                };
                let mut meta = meta(&storage).await?;
                let already_finished = job.finished_at.is_some();
                let handed_off = copy
                    && job
                        .tracks
                        .get(track)
                        .and_then(|task| task.upload.as_ref())
                        .is_some_and(|upload| upload.handoff);
                let acquired = if copy {
                    meta.acquire_copy(&mut job, track, now)
                } else {
                    meta.acquire(&mut job, track, max_concurrency, now)
                };
                let mut notify = false;
                let token = match acquired {
                    Acquire::Go { token } | Acquire::Recover { token } => {
                        save(&storage, &job, &meta, None).await?;
                        Some(token)
                    }
                    Acquire::Exhausted => {
                        notify = meta.exhaust_track(&mut job, track, now);
                        save_transition(&storage, &job, &meta, already_finished).await?;
                        None
                    }
                    Acquire::Later(_) if job.is_live() => {
                        storage.put(META, &meta).await?;
                        None
                    }
                    Acquire::Wait | Acquire::Later(_) | Acquire::Skip => None,
                };
                Response::from_json(&Acquired {
                    token,
                    skip: matches!(acquired, Acquire::Skip | Acquire::Exhausted),
                    recover_only: matches!(acquired, Acquire::Recover { .. }),
                    handed_off: handed_off && token.is_some(),
                    job: token.map(|_| job),
                    retry_after: match acquired {
                        Acquire::Later(seconds) => Some(seconds),
                        _ => None,
                    },
                    notify,
                })
            }
            Command::Checkpoint {
                id,
                track,
                token,
                upload,
            } => {
                #[cfg(feature = "load-fixtures")]
                if load(&storage, &id).await?.is_some_and(|job| {
                    crate::outbound::fixtures::ledger_fault(&job.catalog_id)
                        && job
                            .tracks
                            .get(track)
                            .is_some_and(|task| task.ledger_retries == 0)
                }) {
                    return Response::error("Fixture ledger fault", 503);
                }
                let saved = update(&storage, &id, false, |meta, job| {
                    meta.checkpoint_upload(job, track, token, upload, now)
                })
                .await?;
                Response::from_json(&Checkpointed { saved })
            }
            Command::Handoff { id, track, token } => {
                let saved = update(&storage, &id, false, |meta, job| {
                    meta.handoff(job, track, token, now)
                })
                .await?;
                Response::from_json(&Checkpointed { saved })
            }
            Command::CheckpointTransfer {
                id,
                track,
                token,
                transfer,
            } => {
                let saved = if let Some(mut job) = load(&storage, &id).await? {
                    let saved = meta(&storage)
                        .await?
                        .checkpoint_transfer(&mut job, track, token, transfer, now);
                    if saved {
                        storage.put(&job_key(&id), &job).await?;
                    }
                    saved
                } else {
                    false
                };
                Response::from_json(&Checkpointed { saved })
            }
            Command::Complete {
                id,
                track,
                token,
                outcome,
                usage,
                key_traffic,
            } => {
                add_usage(&storage, usage, key_traffic, now).await?;
                let completion = update(&storage, &id, Completion::default(), |meta, job| {
                    meta.complete(job, track, token, outcome, now)
                })
                .await?;
                Response::from_json(&completion)
            }
            Command::Assets {
                id,
                retry_started_at,
                results,
                usage,
                key_traffic,
            } => {
                add_usage(&storage, usage, key_traffic, now).await?;
                let notify = update(&storage, &id, false, |meta, job| {
                    job.retry_started_at == retry_started_at
                        && meta.complete_assets(job, results, now)
                })
                .await?;
                Response::from_json(&Notify { notify })
            }
            Command::Abandon { id, error } => {
                let notify = update(&storage, &id, false, |meta, job| {
                    meta.abandon(job, &error, now)
                })
                .await?;
                Response::from_json(&Notify { notify })
            }
            Command::ClaimCallback { id } => {
                let nothing = Claimed {
                    job: None,
                    token: None,
                    retry_after: None,
                };
                let claimed = update(&storage, &id, nothing, |meta, job| {
                    match meta.claim_callback(job, now) {
                        Claim::Go { token } => Claimed {
                            job: Some(job.clone()),
                            token: Some(token),
                            retry_after: None,
                        },
                        Claim::Later(seconds) => Claimed {
                            job: None,
                            token: None,
                            retry_after: Some(seconds),
                        },
                        Claim::Drop => Claimed {
                            job: None,
                            token: None,
                            retry_after: None,
                        },
                    }
                })
                .await?;
                Response::from_json(&claimed)
            }
            Command::Callback { id, token, status } => {
                let next = update(&storage, &id, CallbackNext::Stop, |meta, job| {
                    meta.record_callback(job, token, status, now)
                })
                .await?;
                Response::from_json(&CallbackReply {
                    retry_after: match next {
                        CallbackNext::Retry { delay_seconds } => Some(delay_seconds),
                        CallbackNext::Stop => None,
                    },
                })
            }
            Command::RedeliverCallback { id, key_sha256 } => {
                let accepted = update(&storage, &id, None, |meta, job| {
                    job.owned_by(&key_sha256)
                        .then(|| meta.redeliver_callback(job, now))
                })
                .await?;
                Response::from_json(&accepted)
            }
            Command::Slot { max_concurrency } => {
                let mut meta = meta(&storage).await?;
                let token = meta.acquire_direct(max_concurrency, now);
                let retry_after = if token.is_some() {
                    storage.put(META, &meta).await?;
                    None
                } else {
                    meta.transfer_retry_after(now, false)
                };
                Response::from_json(&json!({ "token": token, "retry_after": retry_after }))
            }
            Command::Release { token } => {
                let mut meta = meta(&storage).await?;
                meta.release_direct(token);
                storage.put(META, &meta).await?;
                Response::from_json(&json!({}))
            }
            Command::Usage { usage, key_traffic } => {
                add_usage(&storage, usage, key_traffic, now).await?;
                Response::from_json(&json!({}))
            }
            Command::KeyRequest {
                hash,
                at_ms,
                read,
                traffic,
            } => {
                let day = utc_day(at_ms);
                let key = key_usage_key(&day, &hash);
                let mut counts = key_counts(&storage, &key).await?;
                counts.requests_today += 1;
                counts.traffic.add(traffic);
                storage.put(&key, counts).await?;
                let mut snapshots = Vec::with_capacity(read.len());
                if !read.is_empty() {
                    let guard = guard::lift(&storage, &self.env, guard, now).await?;
                    let meta = meta(&storage).await?;
                    let mut without_start = 0;
                    if read.iter().any(|target| guard.covers(&target.label)) {
                        list::visit_jobs(&storage, |job| {
                            let counts = !job.has_start && meta.occupies(&job, now);
                            without_start += usize::from(counts);
                            Ok(())
                        })
                        .await?;
                    }
                    for target in read {
                        let counts = if target.hash == hash {
                            counts
                        } else {
                            key_counts(&storage, &key_usage_key(&day, &target.hash)).await?
                        };
                        let starts_required = guard.covers(&target.label);
                        let known = starts_required && guard.wait(&target.label, now).is_none();
                        snapshots.push(UsageSnapshot {
                            jobs_in_flight: meta.jobs_in_flight(&target.label, now),
                            requests_today: counts.requests_today,
                            jobs_today: counts.jobs_today,
                            starts_required,
                            jobs_without_start: known.then_some(without_start),
                            starts_ended: guard.ended(&target.label),
                        });
                    }
                }
                Response::from_json(&UsageReport { day, snapshots })
            }
            Command::KeyHistory { keys, days } => {
                let mut history = Vec::with_capacity(keys.len());
                for key in keys {
                    let names: Vec<_> = days
                        .iter()
                        .map(|day| key_usage_key(day, &key.hash))
                        .collect();
                    let stored = storage
                        .get_multiple(names.iter().map(String::as_str).collect())
                        .await?;
                    let daily = days
                        .iter()
                        .zip(names)
                        .map(|(day, name)| {
                            let value = stored.get(&JsValue::from_str(&name));
                            let counts: KeyCounts = if value.is_undefined() {
                                KeyCounts::default()
                            } else {
                                serde_wasm_bindgen::from_value(value)?
                            };
                            Ok(DailyUsage {
                                day: day.clone(),
                                jobs_started: counts.jobs_today,
                                jobs_succeeded: counts.jobs_succeeded,
                                jobs_failed: counts.jobs_failed,
                                traffic: counts.traffic,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    history.push(daily);
                }
                Response::from_json(&history)
            }
            Command::Report { day } => {
                let usage: R2Usage = storage.get(&usage_key(&day)).await?.unwrap_or_default();
                let _creating = self.creating.lock().await;
                prune(&storage, now).await?;
                Response::from_json(&usage)
            }
            Command::RetainedSnapshot {
                day,
                previous_day,
                bytes,
            } => {
                let previous: Option<u64> = storage.get(&retained_key(&previous_day)).await?;
                storage.put(&retained_key(&day), bytes).await?;
                Response::from_json(&previous)
            }
            Command::Sweep => {
                self.sweep(&storage, now).await?;
                tickets::prune(&storage, now).await?;
                guard::lift(&storage, &self.env, guard, now).await?;
                Response::from_json(&json!({}))
            }
        }
    }

    async fn alarm(&self) -> Result<Response> {
        let storage = self.state.storage();
        if !start::run(&self.env, &storage).await? {
            self.sweep(&storage, now_ms()).await?;
        }
        Response::empty()
    }
}

impl JobLedger {
    async fn create_job(
        &self,
        storage: &Storage,
        guard: &Guard,
        mut job: Job,
        cap: u32,
        replay: Option<dedupe::ReplayKey>,
        start: Option<tickets::Start>,
    ) -> Result<Created> {
        let covered = guard.covers(&job.key);
        let mut claimed = None;
        if let Some(start) = start {
            match start.claim(storage, &job.key_sha256).await? {
                Ok(claim) => claimed = Some(claim),
                Err(answer) => return Ok(answer),
            }
        }
        if let Some(key) = &replay {
            if let Some(existing) =
                dedupe::replay(storage, key, &job.key_sha256, &job.key, now_ms()).await?
            {
                return Ok(existing);
            }
        }
        if covered && claimed.is_none() {
            return Ok(Created::StartRequired);
        }
        let mut usage = R2Usage::default();
        let (now, before) = (now_ms(), meta(storage).await?);
        let mut running = 0;
        let count = |other: &Job| running += u32::from(before.occupies(other, now));
        let existing = dedupe::equivalent(storage, &self.env, &job, &mut usage, count).await;
        let now = now_ms();
        add_usage(storage, usage, None, now).await?;
        let existing = existing?;
        if let Some(mut existing) = existing {
            let promote = job.is_live() && !existing.is_live() && !existing.is_terminal();
            let mut promoted_meta = None;
            if promote {
                let mut meta = meta(storage).await?;
                if meta.promote(&mut existing, now) == Promotion::Busy {
                    return Ok(Created::Busy);
                }
                promoted_meta = Some(meta);
            }
            let record = replay.as_ref().map(|key| key.record(&mut existing, now));
            if promote || record.is_some() || claimed.is_some() {
                if claimed.is_some() {
                    existing.keep_until(now + RETENTION_MS);
                    existing.has_start = true;
                }
                let batch = job_batch(&existing)?;
                if let Some(claimed) = claimed {
                    claimed.bind(&batch, &existing.id, now)?;
                }
                if let Some(meta) = &promoted_meta {
                    batch_entry(&batch, META, meta)?;
                }
                if let Some((key, record)) = replay.as_ref().zip(record.as_ref()) {
                    batch_entry(&batch, &key.storage_key, record)?;
                }
                storage.put_multiple_raw(batch).await?;
            }
            return Ok(if promote {
                Created::Promoted(Box::new(existing))
            } else {
                Created::Existing(Box::new(existing))
            });
        }
        let Some(cap) = guard::cap_now(&self.env, guard, &job.key, cap) else {
            return Ok(Created::Busy);
        };
        if covered && (running >= cap || guard.wait(&job.key, now).is_some()) {
            return Ok(Created::Busy);
        }
        let mut meta = meta(storage).await?;
        if let Admission::Busy { .. } = meta.admit(&job, cap, now) {
            storage.put(META, &meta).await?;
            return Ok(Created::Busy);
        }
        arm(storage, now).await?;
        let usage_key = key_usage_key(&utc_day(now), &job.key_sha256);
        let mut counts = key_counts(storage, &usage_key).await?;
        counts.jobs_today += 1;
        let record = replay.as_ref().map(|key| key.record(&mut job, now));
        job.has_start = claimed.is_some();
        let batch = job_batch(&job)?;
        batch_entry(&batch, META, &meta)?;
        batch_entry(&batch, &usage_key, &counts)?;
        if let Some(claimed) = claimed {
            claimed.bind(&batch, &job.id, now)?;
        }
        if let Some((key, record)) = replay.as_ref().zip(record.as_ref()) {
            batch_entry(&batch, &key.storage_key, record)?;
        }
        storage.put_multiple_raw(batch).await?;
        Ok(Created::New)
    }

    async fn sweep(&self, storage: &Storage, now: u64) -> Result<()> {
        let before = meta(storage).await?;
        if before.watched().is_empty() && before.cleanup.is_empty() {
            return Ok(());
        }
        // An alarm comes without a command, and a restore can bring one back.
        guard::read(storage, &self.env, now).await?;
        let mut meta = meta(storage).await?;
        let watched = meta.watched();
        let mut tasks: Vec<_> = meta
            .cleanup
            .iter()
            .filter(|&(_, &due)| due <= now)
            .map(|(id, _)| Task::Cleanup { job: id.clone() })
            .collect();
        for id in watched {
            let Some(mut job) = load(storage, &id).await? else {
                meta.callbacks.retain(|pending| pending != &id);
                for open in meta.active.values_mut() {
                    open.retain(|open| open.id != id);
                }
                continue;
            };
            let already_finished = job.finished_at.is_some();
            let plan = meta.reconcile(&mut job, now);
            let just_finished = !already_finished && job.finished_at.is_some();
            if !plan.tracks.is_empty() || plan.assets || plan.callback || just_finished {
                save_transition(storage, &job, &meta, already_finished).await?;
            }
            tasks.extend(
                plan.tracks
                    .into_iter()
                    .map(|track| Task::track(job.is_live(), &id, track)),
            );
            if plan.assets {
                tasks.push(Task::Assets { job: id.clone() });
            }
            if plan.callback {
                tasks.push(Task::Callback { job: id.clone() });
            }
        }
        meta.active.retain(|_, open| !open.is_empty());
        storage.put(META, &meta).await?;
        if !meta.watched().is_empty() || !meta.cleanup.is_empty() {
            arm(storage, now).await?;
        }
        if !tasks.is_empty() {
            let lanes = tasks
                .iter()
                .filter_map(|task| match task {
                    Task::Live { job, .. } => Some((job.clone(), meta.lane(job))),
                    _ => None,
                })
                .collect();
            let sent = super::send_in(&self.env, &tasks, &lanes).await.is_ok();
            console_log!(
                "{}",
                json!({"event": "job_reconcile", "messages": tasks.len(), "sent": sent})
            );
        }
        Ok(())
    }
}

async fn update<T>(
    storage: &Storage,
    id: &str,
    missing: T,
    change: impl FnOnce(&mut Meta, &mut Job) -> T,
) -> Result<T> {
    let Some(mut job) = load(storage, id).await? else {
        return Ok(missing);
    };
    let mut meta = meta(storage).await?;
    let already_finished = job.finished_at.is_some();
    let result = change(&mut meta, &mut job);
    if !meta.watched().is_empty() {
        arm(storage, now_ms()).await?;
    }
    save_transition(storage, &job, &meta, already_finished).await?;
    Ok(result)
}

pub(super) async fn meta(storage: &Storage) -> Result<Meta> {
    Ok(storage.get(META).await?.unwrap_or_default())
}

async fn tracks_ahead(storage: &Storage, job: &Job, now: u64) -> Result<usize> {
    if job.open_tracks() == 0 || job.count(TaskState::Running) > 0 {
        return Ok(0);
    }
    let mut total = 0;
    for id in meta(storage).await?.jobs_ahead(job, now) {
        if let Some(earlier) = load(storage, &id).await? {
            total += earlier.open_tracks();
        }
    }
    Ok(total)
}

pub(super) async fn load(storage: &Storage, id: &str) -> Result<Option<Job>> {
    storage.get(&job_key(id)).await
}

/// Whether a caller was told that this job never runs again. Any value but null says so.
async fn ended_for_good(storage: &Storage, id: &str) -> Result<bool> {
    let mark: Option<IgnoredAny> = storage.get(&ended_key(id)).await?;
    Ok(mark.is_some())
}

async fn save_transition(
    storage: &Storage,
    job: &Job,
    meta: &Meta,
    already_finished: bool,
) -> Result<()> {
    let count = match job.finished_at {
        Some(at) if !already_finished && !job.key_sha256.is_empty() => {
            let key = key_usage_key(&utc_day(at), &job.key_sha256);
            let mut counts = key_counts(storage, &key).await?;
            match job.status() {
                JobStatus::Done => counts.jobs_succeeded += 1,
                JobStatus::Partial | JobStatus::Failed => counts.jobs_failed += 1,
                JobStatus::Running | JobStatus::Queued | JobStatus::Cancelled => {
                    unreachable!("finished job has open work")
                }
            }
            Some((key, counts))
        }
        _ => None,
    };
    save(storage, job, meta, count).await
}

async fn save(
    storage: &Storage,
    job: &Job,
    meta: &Meta,
    count: Option<(String, KeyCounts)>,
) -> Result<()> {
    let batch = job_batch(job)?;
    batch_entry(&batch, META, meta)?;
    if let Some((key, counts)) = count {
        batch_entry(&batch, &key, &counts)?;
    }
    storage.put_multiple_raw(batch).await
}

/// Saves a job that never runs again.
pub(super) async fn save_ended(storage: &Storage, job: &Job) -> Result<()> {
    let batch = job_batch(job)?;
    batch_entry(&batch, &ended_key(&job.id), &true)?;
    storage.put_multiple_raw(batch).await
}

pub(super) async fn save_meta(storage: &Storage, meta: &Meta) -> Result<()> {
    storage.put(META, meta).await
}

fn job_batch(job: &Job) -> Result<js_sys::Object> {
    let batch = js_sys::Object::new();
    batch_entry(&batch, &job_key(&job.id), job)?;
    Ok(batch)
}

pub(super) fn batch_entry(batch: &js_sys::Object, key: &str, value: &impl Serialize) -> Result<()> {
    js_sys::Reflect::set(
        batch,
        &JsValue::from_str(key),
        &serde_wasm_bindgen::to_value(value)?,
    )?;
    Ok(())
}

async fn arm(storage: &Storage, now: u64) -> Result<()> {
    let due = storage.get_alarm().await?;
    if needs_alarm(due, now) {
        storage.set_alarm(ALARM_DELAY).await?;
    }
    Ok(())
}

/// `set_alarm` treats numbers and durations as offsets from now, so the cadence is a duration.
const ALARM_DELAY: Duration = Duration::from_millis(ALARM_MS);

fn needs_alarm(due_ms: Option<i64>, now: u64) -> bool {
    let latest = i64::try_from(now.saturating_add(ALARM_MS)).unwrap_or(i64::MAX);
    due_ms.is_none_or(|due| due > latest)
}

async fn add_usage(
    storage: &Storage,
    usage: R2Usage,
    key_traffic: Option<KeyTraffic>,
    now: u64,
) -> Result<()> {
    if !usage.is_empty() {
        let key = usage_key(&utc_day(now));
        let mut total: R2Usage = storage.get(&key).await?.unwrap_or_default();
        total.add(usage);
        storage.put(&key, total).await?;
    }
    if let Some(KeyTraffic {
        hash,
        at_ms,
        traffic,
    }) = key_traffic
    {
        let key = key_usage_key(&utc_day(at_ms), &hash);
        let mut counts = key_counts(storage, &key).await?;
        counts.traffic.add(traffic);
        storage.put(&key, counts).await?;
    }
    Ok(())
}

async fn prune(storage: &Storage, now: u64) -> Result<()> {
    let cutoff = now.saturating_sub(RETENTION_MS);
    // Listed before the jobs, so the mark of a job that is created meanwhile stays.
    let ended = keys(storage, ENDED_PREFIX).await?;
    let mut kept = HashSet::new();
    for key in keys(storage, JOB_PREFIX).await? {
        let job: Option<Job> = storage.get(&key).await?;
        if job.is_none_or(|job| job.prunable(cutoff, now)) {
            storage.delete(&key).await?;
        } else {
            kept.insert(key);
        }
    }
    for key in ended {
        if !kept.contains(&job_key(&key[ENDED_PREFIX.len()..])) {
            storage.delete(&key).await?;
        }
    }
    for key in keys(storage, dedupe::PREFIX).await? {
        let record: Option<dedupe::Record> = storage.get(&key).await?;
        if record.is_none_or(|record| record.expires_at <= now) {
            storage.delete(&key).await?;
        }
    }
    let oldest_day = utc_day(cutoff);
    for prefix in ["usage:", "key-usage:", RETAINED_PREFIX] {
        let oldest = format!("{prefix}{oldest_day}");
        for key in keys(storage, prefix).await? {
            if key < oldest {
                storage.delete(&key).await?;
            }
        }
    }
    Ok(())
}

async fn keys(storage: &Storage, prefix: &str) -> Result<Vec<String>> {
    let map = storage
        .list_with_options(ListOptions::new().prefix(prefix))
        .await?;
    Ok(map
        .keys()
        .into_iter()
        .filter_map(|key| key.ok()?.as_string())
        .collect())
}

fn job_key(id: &str) -> String {
    if id == crate::canary::JOB_ID {
        return "smoke_canary_job".to_owned();
    }
    format!("{JOB_PREFIX}{id}")
}

/// Not a field of the job: a release that does not know the field drops it when it saves the job.
const ENDED_PREFIX: &str = "job-ended:";

pub(super) fn ended_key(id: &str) -> String {
    format!("{ENDED_PREFIX}{id}")
}

const RETAINED_PREFIX: &str = "retained:";

fn retained_key(day: &str) -> String {
    format!("{RETAINED_PREFIX}{day}")
}

fn usage_key(day: &str) -> String {
    format!("usage:{day}")
}

fn key_usage_key(day: &str, hash: &str) -> String {
    format!("key-usage:{day}:{hash}")
}

async fn key_counts(storage: &Storage, key: &str) -> Result<KeyCounts> {
    Ok(storage.get(key).await?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preexisting_daily_counts_keep_job_starts() {
        let counts: KeyCounts =
            serde_json::from_value(json!({"requests_today": 7, "jobs_today": 2})).unwrap();
        assert_eq!(counts.requests_today, 7);
        assert_eq!(counts.jobs_today, 2);
        assert_eq!(counts.jobs_succeeded, 0);
        assert_eq!(counts.jobs_failed, 0);
        assert!(counts.traffic == Traffic::default());
    }

    #[test]
    fn alarms_are_rearmed_when_missing_or_beyond_one_cadence() {
        let now = 1_000_000;
        assert!(needs_alarm(None, now));
        assert!(!needs_alarm(Some(1_000_000 + 60_000), now));
        assert!(!needs_alarm(Some(1_000_000 + ALARM_MS as i64), now));
        assert!(needs_alarm(Some(2 * 1_000_000 + ALARM_MS as i64), now));
        assert_eq!(ALARM_DELAY.as_millis(), u128::from(ALARM_MS));
    }

    #[test]
    fn the_final_mark_keeps_the_key_that_later_releases_write() {
        assert_eq!(
            ended_key("job"),
            "job-ended:job",
            "a rollback to this release would reopen jobs that a caller was told are over"
        );
    }

    #[test]
    fn job_reads_keep_the_wire_shape_of_the_previous_release() {
        let read = |key_sha256| {
            serde_json::to_value(Command::Get {
                id: "job".into(),
                key_sha256,
            })
            .unwrap()
        };
        let by_key = json!({"op": "get", "id": "job", "key_sha256": "hash"});
        let internal = json!({"op": "get", "id": "job", "key_sha256": null});
        let mixed = "the other release parses this read during a deploy or rollback";
        assert_eq!(read(ReadAs::Key("hash".into())), by_key, "{mixed}");
        assert_eq!(read(ReadAs::Internal), internal, "{mixed}");
        let parsed = |value| match serde_json::from_value(value) {
            Ok(Command::Get { key_sha256, .. }) => Option::<String>::from(key_sha256),
            _ => panic!("{mixed}"),
        };
        assert_eq!(parsed(by_key), Some("hash".into()));
        assert_eq!(parsed(internal), None);
    }

    #[test]
    fn only_queue_work_and_the_canary_read_a_job_without_a_key() {
        let mut dirs = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let allowed = ["jobs/consumer.rs", "jobs/ledger.rs", "canary.rs"]
                    .iter()
                    .any(|file| path.ends_with(file));
                let source = std::fs::read_to_string(&path).unwrap();
                assert!(
                    allowed || !source.contains(concat!("ReadAs::", "Internal")),
                    "{}: a read for a caller must name the caller's key, so the ledger checks it owns the job",
                    path.display()
                );
            }
        }
    }

    fn body<'a>(source: &'a str, header: &str) -> &'a str {
        let start = source
            .find(header)
            .unwrap_or_else(|| panic!("no `{header}`"));
        let line = source[..start].rfind('\n').map_or(0, |at| at + 1);
        let close = format!("\n{}}}", &source[line..start]);
        let end = source[start..]
            .find(&close)
            .unwrap_or_else(|| panic!("no end to `{header}`"));
        &source[start..start + end]
    }

    #[test]
    fn each_durable_step_runs_before_the_step_that_relies_on_it() {
        let rules = [
            (
                "the upload checkpoint commits before the track object becomes visible in R2",
                include_str!("audio.rs"),
                "pub(super) async fn store_track(",
                "Idempotent::checkpoint(",
                "copy_track(",
            ),
            (
                "the copy is queued before the transfer lease ends",
                include_str!("audio.rs"),
                "async fn hand_off_copy(",
                "send_to_copies(",
                "Command::Handoff",
            ),
            (
                "recovery is armed before a new job or its replay record commits",
                include_str!("ledger.rs"),
                "async fn create_job(",
                "arm(storage, now)",
                "job_batch(&job)",
            ),
            (
                "the check for an existing job's files reaches the daily R2 totals",
                include_str!("ledger.rs"),
                "async fn create_job(",
                "dedupe::equivalent(",
                "add_usage(storage, usage",
            ),
            (
                "a retired upload's checkpoint is cleared under the current lease before the abort",
                include_str!("transfer.rs"),
                "pub async fn open(",
                "self.save_checkpoint(None)",
                "upload.abort()",
            ),
            (
                "a lost checkpoint reply never aborts parts: each ETag is kept before it is sent",
                include_str!("transfer.rs"),
                "async fn write_part(",
                "checkpoint.parts.push(",
                "self.save_checkpoint(",
            ),
            (
                "a resumed finish reads back a possible commit before completing the upload",
                include_str!("transfer.rs"),
                "async fn finish(",
                ".get(&key)",
                ".complete(",
            ),
            (
                "the generation is recorded before KV publication",
                include_str!("../refresh.rs"),
                "pub(crate) async fn publish<",
                "checkpoint.save(storage)",
                "self.write_saved(",
            ),
            (
                "a refresh stores its recovery deferral",
                include_str!("../refresh.rs"),
                "pub(crate) async fn begin(",
                "RECOVERY_MS",
                "self.save(storage)",
            ),
            (
                "the bundle refresh stores its deferral before its upstream outcome is unknown",
                include_str!("../credentials.rs"),
                "pub(crate) async fn coordinate(",
                ".begin(storage)",
                "fetch_bundle(",
            ),
            (
                "the session refresh stores its deferral before its upstream outcome is unknown",
                include_str!("../session.rs"),
                "pub(crate) async fn coordinate(",
                ".begin(storage)",
                "login(",
            ),
            (
                "an unreadable batch is retried, never acked",
                include_str!("consumer.rs"),
                "pub(crate) async fn consume(",
                "batch.retry_all",
                "return;",
            ),
        ];
        for (rule, source, function, first, then) in rules {
            let body = body(source, function);
            let at = |step| {
                body.find(step)
                    .unwrap_or_else(|| panic!("{rule}: `{step}` is gone from `{function}`"))
            };
            assert!(
                at(first) < at(then),
                "{rule}: `{first}` must come before `{then}`"
            );
        }
    }

    #[test]
    fn every_command_that_names_a_credential_checks_it_owns_the_job() {
        let handler = body(include_str!("ledger.rs"), "async fn fetch(");
        let arms: Vec<_> = handler
            .split("\n            Command::")
            .filter(|arm| {
                arm.split("=>")
                    .next()
                    .is_some_and(|pattern| pattern.contains("key_sha256"))
            })
            .collect();
        assert!(arms.len() >= 7, "the command arms moved: {}", arms.len());
        for arm in arms {
            let checked = ["owned_by(", "list::read(", "dedupe::replay("]
                .iter()
                .any(|check| arm.contains(check));
            assert!(
                checked,
                "Command::{} reads a job without checking its credential",
                &arm[..arm.find(' ').unwrap_or(arm.len())]
            );
        }
    }
}
