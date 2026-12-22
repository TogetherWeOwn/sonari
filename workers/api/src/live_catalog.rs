use std::cell::{Cell, RefCell};
use std::time::Duration;

use catalog_core::session::SessionError;
use serde_json::Value;
use worker::{AbortSignal, Context, Delay, Env, Request, Url};

use crate::routes::Call;
use crate::store_answers::{self, Asking};
use crate::{cost, now_ms, session, upstream, ApiError, CatalogResponse};

const ATTEMPTS: u32 = 3;
const ATTEMPT_TIMEOUT_MS: u32 = 2_000;
const MAX_INLINE_COOLDOWN_MS: u64 = upstream::DEFAULT_COOLDOWN_SECONDS as u64 * 1_000;
const FAILURES_TO_OPEN: u8 = 3;
const OPEN_MS: u64 = 15_000;

thread_local! {
    static BREAKER: RefCell<Breaker> = RefCell::new(Breaker::default());
}

pub(crate) struct Client<'a> {
    env: &'a Env,
    pub(crate) request_id: &'a str,
    url: &'a Url,
    caller_hash: &'a [u8; 32],
    ctx: Option<&'a Context>,
    degraded: Cell<bool>,
    oldest_answer: Cell<u64>,
}

impl<'a> Client<'a> {
    pub(crate) fn new(
        env: &'a Env,
        request_id: &'a str,
        url: &'a Url,
        caller_hash: &'a [u8; 32],
        ctx: Option<&'a Context>,
    ) -> Self {
        Self {
            env,
            request_id,
            url,
            caller_hash,
            ctx,
            degraded: Cell::new(false),
            oldest_answer: Cell::new(u64::MAX),
        }
    }

    pub(crate) fn cacheable(&self) -> bool {
        !self.degraded.get()
    }

    /// A view is never fresher than the oldest store answer it was built from.
    pub(crate) fn fresh_until(&self, ttl: u32) -> u64 {
        store_answers::fresh_until(self.oldest_answer.get(), ttl)
    }

    fn used(&self, answered_at: u64) {
        self.oldest_answer
            .set(self.oldest_answer.get().min(answered_at));
    }

    pub(crate) async fn get(&self, call: &Call) -> Result<Value, ApiError> {
        let result = self.view(call).await;
        if result.as_ref().is_err_and(|error| error.status() >= 500) {
            self.degraded.set(true);
        }
        result
    }

    async fn view(&self, call: &Call) -> Result<Value, ApiError> {
        let Some(key) = call.answer_key(self.url, self.caller_hash) else {
            let body = self.ask(call).await?;
            self.used(now_ms());
            return crate::normalize_catalog(call, &body);
        };
        let asking = Asking::claim(&key).await?;
        if let Some((body, answered_at)) = store_answers::read(&key, call.ttl).await {
            if let Ok(value) = crate::normalize_catalog(call, &body) {
                self.used(answered_at);
                return Ok(value);
            }
        }
        let body = match &asking {
            Some(asking) => asking.run(self.ask(call)).await?,
            None => self.ask(call).await?,
        };
        let answered_at = now_ms();
        self.used(answered_at);
        let value = crate::normalize_catalog(call, &body)?;
        let keep = store_answers::keep(asking, key, body, answered_at, call.ttl);
        match self.ctx {
            Some(ctx) => ctx.wait_until(keep),
            None => keep.await,
        }
        Ok(value)
    }

    async fn ask(&self, call: &Call) -> Result<String, ApiError> {
        async {
            let (token, generation) = session::catalog_token(self.env).map_err(session_error)?;
            let mut outcome = crate::catalog_with_app(
                self.env,
                call,
                token.as_ref().map(|token| token.expose()),
                true,
            )
            .await?;
            if token.is_some()
                && matches!(&outcome, CatalogResponse::Failure(error)
                if error.code() == "upstream_authentication_required")
            {
                let (token, generation) =
                    session::refresh_catalog_token(self.env, generation, self.request_id)
                        .await
                        .map_err(session_error)?;
                outcome =
                    crate::catalog_with_app(self.env, call, Some(token.expose()), true).await?;
                if matches!(&outcome, CatalogResponse::Failure(error)
                    if error.code() == "upstream_authentication_required")
                {
                    session::reject_catalog_token(self.env, generation);
                    return Err(ApiError::CREDENTIALS);
                }
            }
            outcome.body()
        }
        .await
        .map_err(|error| {
            if error.code() == ApiError::CREDENTIALS.code() {
                error.with_retry_after(5)
            } else {
                error
            }
        })
    }
}

fn session_error(error: SessionError) -> ApiError {
    match error {
        SessionError::Expired | SessionError::RateLimited { .. } => error.into(),
        _ => ApiError::CREDENTIALS,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    RateLimited(u64),
    Unavailable(Option<u64>),
    Timeout,
}

impl Failure {
    fn response(self) -> ApiError {
        match self {
            Self::RateLimited(seconds) => ApiError::UPSTREAM_RATE_LIMITED.with_retry_after(seconds),
            Self::Unavailable(seconds) => ApiError::UPSTREAM_UNAVAILABLE.with_retry_after(
                seconds
                    .unwrap_or(upstream::DEFAULT_COOLDOWN_SECONDS.into())
                    .max(1),
            ),
            Self::Timeout => ApiError::UPSTREAM_CATALOG_TIMEOUT.with_retry_after(5),
        }
    }

    fn retry_delay(self, attempt: u32, jitter: f64) -> Option<u64> {
        let base = 100 << attempt;
        let requested = self.cooldown_ms();
        (attempt + 1 < ATTEMPTS && requested <= MAX_INLINE_COOLDOWN_MS)
            .then_some(base.max(requested) + (base as f64 * jitter) as u64)
    }

    fn cooldown_ms(self) -> u64 {
        match self {
            Self::RateLimited(seconds) | Self::Unavailable(Some(seconds)) => seconds * 1_000,
            _ => 0,
        }
    }
}

async fn attempt(
    env: &Env,
    request: Request,
) -> Result<Result<CatalogResponse, Failure>, ApiError> {
    let signal = AbortSignal::from(worker::web_sys::AbortSignal::timeout_with_u32(
        ATTEMPT_TIMEOUT_MS,
    ));
    let io_failure = |_| {
        if signal.aborted() {
            Failure::Timeout
        } else {
            Failure::Unavailable(None)
        }
    };
    cost::upstream();
    let response = match crate::outbound::send(request, &signal).await {
        Ok(response) => response,
        Err(error) => return Ok(Err(io_failure(error))),
    };
    let outcome = match response.status_code() {
        429 => Err(Failure::RateLimited(
            upstream::record_cooldown(env, response.headers()).await?,
        )),
        500..=599 => Err(Failure::Unavailable(Some(
            upstream::record_cooldown(env, response.headers()).await?,
        ))),
        _ => crate::classify_catalog(response).await.map_err(io_failure),
    };
    Ok(outcome)
}

pub(crate) async fn send(
    env: &Env,
    request: impl Fn() -> Result<Request, ApiError>,
) -> Result<CatalogResponse, ApiError> {
    let permit = BREAKER.with_borrow_mut(|state| state.enter(now_ms()))?;
    let permit = ReleaseProbe(permit);
    for index in 0..ATTEMPTS {
        let request = request()?;
        upstream::permit(env).await?;
        if let Some(error) = BREAKER.with_borrow(|state| state.interrupted(permit.0, now_ms())) {
            return Err(error);
        }
        let outcome = attempt(env, request).await?;
        match outcome {
            Err(failure) if !permit.0.probe => {
                if let Some(wait) = failure.retry_delay(index, worker::js_sys::Math::random()) {
                    Delay::from(Duration::from_millis(wait)).await;
                    continue;
                }
            }
            _ => {}
        }
        return BREAKER.with_borrow_mut(|state| {
            let now = now_ms();
            state.finish(permit.0, outcome.as_ref().err().copied(), now);
            outcome.map_err(|failure| {
                let error = failure.response();
                if let Some(wait) = state.remaining_seconds(now) {
                    let wait = wait.max(error.retry_after().unwrap_or_default());
                    error.with_retry_after(wait)
                } else {
                    error
                }
            })
        });
    }
    unreachable!("the last attempt cannot schedule a retry")
}

#[derive(Clone, Copy)]
struct Permit {
    epoch: u64,
    probe: bool,
}

struct ReleaseProbe(Permit);

impl Drop for ReleaseProbe {
    fn drop(&mut self) {
        if self.0.probe {
            BREAKER.with_borrow_mut(|state| state.release_probe(self.0));
        }
    }
}

#[derive(Default)]
struct Breaker {
    failures: u8,
    epoch: u64,
    open_until: Option<u64>,
    probing: bool,
}

impl Breaker {
    fn remaining_seconds(&self, now: u64) -> Option<u64> {
        Some(self.open_until?.saturating_sub(now).div_ceil(1_000).max(1))
    }

    fn open_error(&self, now: u64) -> ApiError {
        ApiError::UPSTREAM_CIRCUIT_OPEN.with_retry_after(self.remaining_seconds(now).unwrap_or(1))
    }

    fn enter(&mut self, now: u64) -> Result<Permit, ApiError> {
        let probe = if let Some(until) = self.open_until {
            if now < until || self.probing {
                return Err(self.open_error(now));
            }
            self.probing = true;
            true
        } else {
            false
        };
        Ok(Permit {
            epoch: self.epoch,
            probe,
        })
    }

    fn interrupted(&self, permit: Permit, now: u64) -> Option<ApiError> {
        (permit.epoch != self.epoch && self.open_until.is_some()).then(|| self.open_error(now))
    }

    fn release_probe(&mut self, permit: Permit) {
        if permit.epoch == self.epoch {
            self.probing = false;
        }
    }

    fn finish(&mut self, permit: Permit, failure: Option<Failure>, now: u64) {
        if permit.epoch != self.epoch {
            return;
        }
        match failure {
            None => {
                self.failures = 0;
                if permit.probe {
                    self.open_until = None;
                    self.probing = false;
                    self.epoch += 1;
                }
            }
            Some(failure) => {
                self.failures = self.failures.saturating_add(1);
                let cooldown = failure.cooldown_ms();
                if permit.probe
                    || self.failures >= FAILURES_TO_OPEN
                    || cooldown > MAX_INLINE_COOLDOWN_MS
                {
                    self.open_until = Some(now + OPEN_MS.max(cooldown));
                    self.probing = false;
                    self.epoch += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_timeout_has_a_retryable_service_unavailable_error() {
        let error = Failure::Timeout.response();
        assert_eq!(error.status(), 503);
        assert_eq!(error.code(), "upstream_catalog_timeout");
        assert_eq!(error.retry_after(), Some(5));
    }

    #[test]
    fn retries_are_bounded_and_backoff_is_jittered() {
        for failure in [Failure::Unavailable(None), Failure::Timeout] {
            assert_eq!(failure.retry_delay(0, 0.0), Some(100));
            assert_eq!(failure.retry_delay(0, 0.5), Some(150));
            assert_eq!(failure.retry_delay(1, 0.75), Some(350));
            assert_eq!(failure.retry_delay(2, 0.0), None);
        }
        assert_eq!(Failure::RateLimited(5).retry_delay(0, 0.5), Some(5_050));
        assert_eq!(Failure::RateLimited(6).retry_delay(0, 0.0), None);
        assert_eq!(Failure::Unavailable(Some(6)).retry_delay(0, 0.0), None);
    }

    #[test]
    fn breaker_opens_after_three_failures_and_ignores_old_completions() {
        let mut breaker = Breaker::default();
        let old = breaker.enter(0).ok().unwrap();
        for now in 0..3 {
            let permit = breaker.enter(now).ok().unwrap();
            breaker.finish(permit, Some(Failure::Unavailable(None)), now);
        }
        breaker.finish(old, None, 3);
        let error = breaker.enter(3).err().unwrap();
        assert_eq!(error.code(), "upstream_circuit_open");
        assert_eq!(error.retry_after(), Some(15));
        assert!(breaker.interrupted(old, 3).is_some());

        let now = 2 + OPEN_MS;
        let probe = breaker.enter(now).ok().unwrap();
        assert!(probe.probe);
        assert!(breaker.enter(now).is_err());
        breaker.release_probe(probe);
        let probe = breaker.enter(now).ok().unwrap();
        breaker.finish(probe, None, now);
        assert!(!breaker.enter(now).ok().unwrap().probe);
        assert!(breaker.interrupted(old, now).is_none());
    }

    #[test]
    fn long_retry_after_opens_early_and_a_failed_probe_reopens() {
        let mut breaker = Breaker::default();
        let permit = breaker.enter(0).ok().unwrap();
        breaker.finish(permit, Some(Failure::RateLimited(30)), 0);
        assert_eq!(breaker.enter(1).err().unwrap().retry_after(), Some(30));
        let probe = breaker.enter(30_000).ok().unwrap();
        breaker.finish(probe, Some(Failure::Timeout), 30_000);
        assert_eq!(breaker.enter(30_001).err().unwrap().retry_after(), Some(15));
    }

    #[test]
    fn successful_requests_reset_the_failure_count() {
        let mut breaker = Breaker::default();
        for result in [
            Some(Failure::Timeout),
            Some(Failure::Timeout),
            None,
            Some(Failure::Timeout),
        ] {
            let permit = breaker.enter(0).ok().unwrap();
            breaker.finish(permit, result, 0);
        }
        assert!(!breaker.enter(0).ok().unwrap().probe);
        assert_eq!(breaker.failures, 1);
    }
}
