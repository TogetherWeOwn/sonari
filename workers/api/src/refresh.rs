//! The existing ledger binding serializes upstream refreshes in dedicated objects.
//! KV holds credential records. Object storage holds only publication and retry metadata.

use std::time::Duration;

use futures_util::lock::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use worker::{console_error, kv::KvStore, Delay, Env, Method, Request, Response, Storage};

use crate::{credentials, jobs::ledger, now_ms, session};

pub(crate) const PATH: &str = "/refresh";
pub(crate) const BUNDLE_OBJECT: &str = "upstream-bundle-refresh";
const CHECKPOINT: &str = "refresh-checkpoint";
const RECOVERY_MS: u64 = 90_000;
pub(crate) const FAILURE_BACKOFF_MS: u64 = 5_000;

#[derive(Deserialize, Serialize)]
pub(crate) enum Command {
    Bundle(credentials::Check),
    Session(session::Refresh),
}

pub(crate) async fn call<T: DeserializeOwned>(
    env: &Env,
    object: &str,
    command: &Command,
) -> Result<T, ()> {
    ledger::call_at(env, object, PATH, command)
        .await
        .map_err(|_| ())
}

#[derive(Default)]
pub(crate) struct Coordinator {
    bundle: Mutex<Shared<credentials::Record>>,
    session: Mutex<Shared<session::Record>>,
}

impl Coordinator {
    pub(crate) async fn serve(
        &self,
        storage: &Storage,
        env: &Env,
        mut req: Request,
    ) -> worker::Result<Response> {
        if req.method() != Method::Post {
            return Response::empty().map(|response| response.with_status(405));
        }
        let Ok(command) = req.json::<Command>().await else {
            return Response::empty().map(|response| response.with_status(400));
        };
        match command {
            Command::Bundle(check) => {
                let mut shared = self.bundle.lock().await;
                Response::from_json(
                    &credentials::coordinate(&mut shared, storage, env, check).await,
                )
            }
            Command::Session(request) => {
                let mut shared = self.session.lock().await;
                Response::from_json(&session::coordinate(&mut shared, storage, env, request).await)
            }
        }
        // Response serialization errors may contain credential values.
        .or_else(|_| Response::empty().map(|response| response.with_status(500)))
    }
}

pub(crate) trait Record: Clone + DeserializeOwned + Serialize {
    const KV_RETENTION_SECONDS: Option<u64>;

    fn generation(&self) -> u64;
}

pub(crate) struct Shared<T> {
    pub(crate) saved: Option<T>,
    publication_retry_at: Option<u64>,
}

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Self {
            saved: None,
            publication_retry_at: None,
        }
    }
}

impl<T: Record> Shared<T> {
    pub(crate) async fn load<E: DeserializeOwned>(
        &mut self,
        storage: &Storage,
        kv: &KvStore,
        key: &str,
    ) -> Result<Checkpoint<E>, ()> {
        let checkpoint = storage
            .get::<Checkpoint<E>>(CHECKPOINT)
            .await
            .map_err(|_| ())?
            .unwrap_or_default();
        if self.saved.is_none() {
            self.saved = kv
                .get(key)
                .cache_ttl(30)
                .json::<T>()
                .await
                .map_err(|_| ())?
                .filter(|saved| saved.generation() >= checkpoint.published_at);
            // After a restart a KV replica can still return the previous record
            // (or a cached miss). Give it time to catch up before rebuilding.
            if self.saved.is_none() && checkpoint.publication_pending(now_ms()) {
                return Err(());
            }
        }
        if self.publication_retry_at.is_some_and(|at| now_ms() >= at) {
            self.write_saved(kv, key).await;
        }
        Ok(checkpoint)
    }

    pub(crate) async fn publish<E: Serialize>(
        &mut self,
        storage: &Storage,
        kv: &KvStore,
        key: &str,
        record: T,
        checkpoint: &mut Checkpoint<E>,
    ) -> Result<T, ()> {
        // Record the generation first so a restart can detect stale KV even
        // if publication fails or the object resets during the write.
        checkpoint.published_at = record.generation();
        checkpoint.save(storage).await?;
        self.saved = Some(record.clone());
        self.write_saved(kv, key).await;
        if self.publication_retry_at.is_some() {
            // KV permits one write per second to a key. Retry publication of
            // this result without repeating the upstream request.
            Delay::from(Duration::from_secs(1)).await;
            self.write_saved(kv, key).await;
            if self.publication_retry_at.is_some() {
                console_error!("{}", r#"{"event":"credential_refresh_kv_write_failed"}"#);
            }
        }
        Ok(record)
    }

    async fn write_saved(&mut self, kv: &KvStore, key: &str) {
        let Some(record) = &self.saved else {
            return;
        };
        let result = async {
            let json = serde_json::to_string(record).map_err(|_| ())?;
            let put = kv.put(key, &json).map_err(|_| ())?;
            let put = match T::KV_RETENTION_SECONDS {
                Some(seconds) => put.expiration_ttl(seconds),
                None => put,
            };
            put.execute().await.map_err(|_| ())
        }
        .await;
        self.publication_retry_at = result.err().map(|()| now_ms() + FAILURE_BACKOFF_MS);
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Checkpoint<E> {
    published_at: u64,
    pub(crate) retry_at: u64,
    pub(crate) failure: Option<E>,
}

impl<E> Default for Checkpoint<E> {
    fn default() -> Self {
        Self {
            published_at: 0,
            retry_at: 0,
            failure: None,
        }
    }
}

impl<E> Checkpoint<E> {
    fn publication_pending(&self, now: u64) -> bool {
        self.published_at > 0 && now < self.published_at.saturating_add(RECOVERY_MS)
    }

    pub(crate) fn next_generation(&self, saved: Option<u64>, rejected: Option<u64>) -> u64 {
        now_ms().max(
            self.published_at
                .max(saved.unwrap_or_default())
                .max(rejected.unwrap_or_default())
                .saturating_add(1),
        )
    }
}

impl<E: Serialize> Checkpoint<E> {
    pub(crate) async fn begin(&mut self, storage: &Storage) -> Result<(), ()> {
        // If the object is reset mid-flight, briefly defer retries whose
        // upstream outcome is unknown. A live object holds its mutex throughout.
        self.retry_at = now_ms() + RECOVERY_MS;
        self.failure = None;
        self.save(storage).await
    }

    pub(crate) async fn save(&self, storage: &Storage) -> Result<(), ()> {
        storage.put(CHECKPOINT, self).await.map_err(|_| ())
    }
}
