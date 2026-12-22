use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use futures_util::future::{select, Either};
use worker::{Cache, Delay, Response};

use crate::{now_ms, ApiError};

const ANSWERED_AT: &str = "X-Catalog-Answered-At";
const CLAIM_MS: u64 = 1_500;
const RENEW: Duration = Duration::from_millis(500);
/// Longer than a call takes with all its retries, so that a stuck one cannot hold the others.
const MAX_RENEWAL_MS: u64 = 12_000;
const POLL: Duration = Duration::from_millis(25);

thread_local! {
    static ASKING: RefCell<HashMap<String, Rc<Question>>> = RefCell::new(HashMap::new());
}

struct Question {
    renewed: Cell<u64>,
    finished: OnceCell<Option<ApiError>>,
}

impl Question {
    // A canceled request never drops its claim, but it stops renewing it.
    fn over(&self, now: u64) -> bool {
        self.finished.get().is_some() || now >= self.renewed.get() + CLAIM_MS
    }
}

/// Requests on one isolate that need the same store answer share one call. The first one asks.
pub(crate) struct Asking {
    key: String,
    question: Rc<Question>,
}

impl Asking {
    /// Returns nothing after another request has finished asking, and its error if it failed.
    pub(crate) async fn claim(key: &str) -> Result<Option<Self>, ApiError> {
        let other = match Self::start(key, now_ms()) {
            Ok(asking) => return Ok(Some(asking)),
            Err(other) => other,
        };
        while !other.over(now_ms()) {
            Delay::from(POLL).await;
        }
        match other.finished.get() {
            Some(Some(error)) => Err(error.clone()),
            _ => Ok(None),
        }
    }

    fn start(key: &str, now: u64) -> Result<Self, Rc<Question>> {
        ASKING.with_borrow_mut(|asking| {
            asking.retain(|_, question| !question.over(now));
            if let Some(question) = asking.get(key) {
                return Err(question.clone());
            }
            let question = Rc::new(Question {
                renewed: Cell::new(now),
                finished: OnceCell::new(),
            });
            asking.insert(key.to_owned(), question.clone());
            Ok(Self {
                key: key.to_owned(),
                question,
            })
        })
    }

    pub(crate) async fn run<T>(
        &self,
        call: impl Future<Output = Result<T, ApiError>>,
    ) -> Result<T, ApiError> {
        let last = now_ms() + MAX_RENEWAL_MS;
        let mut call = pin!(call);
        let result = loop {
            match select(call.as_mut(), Delay::from(RENEW)).await {
                Either::Left((result, _)) => break result,
                Either::Right(_) => self.question.renewed.set(now_ms().min(last)),
            }
        };
        if let Err(error) = &result {
            self.failed(error);
        }
        result
    }

    fn failed(&self, error: &ApiError) {
        let _ = self.question.finished.set(Some(error.clone()));
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let _ = self.question.finished.set(None);
        ASKING.with_borrow_mut(|asking| {
            if asking
                .get(&self.key)
                .is_some_and(|question| Rc::ptr_eq(question, &self.question))
            {
                asking.remove(&self.key);
            }
        });
    }
}

pub(crate) async fn read(key: &str, ttl: u32) -> Option<(String, u64)> {
    let mut entry = Cache::default().get(key, false).await.ok()??;
    let answered_at = entry.headers().get(ANSWERED_AT).ok()??.parse().ok()?;
    if now_ms() >= fresh_until(answered_at, ttl) {
        return None;
    }
    Some((entry.text().await.ok()?, answered_at))
}

pub(crate) async fn keep(
    asking: Option<Asking>,
    key: String,
    body: String,
    answered_at: u64,
    ttl: u32,
) {
    if let Some(entry) = entry(body, answered_at, ttl) {
        let _ = Cache::default().put(&key, entry).await;
    }
    drop(asking);
}

fn entry(body: String, answered_at: u64, ttl: u32) -> Option<Response> {
    let mut entry = Response::ok(body).ok()?;
    let headers = entry.headers_mut();
    headers
        .set("Cache-Control", &format!("public, max-age={ttl}"))
        .ok()?;
    headers.set(ANSWERED_AT, &answered_at.to_string()).ok()?;
    Some(entry)
}

pub(crate) fn fresh_until(answered_at: u64, ttl: u32) -> u64 {
    answered_at.saturating_add(u64::from(ttl) * 1_000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_request_asks_until_it_finishes_or_its_claim_runs_out() {
        let first = Asking::start("search", 0).ok().unwrap();
        let _other_key = Asking::start("album", 0).ok().unwrap();
        let waiting = Asking::start("search", CLAIM_MS - 1).err().unwrap();
        assert!(!waiting.over(CLAIM_MS - 1));
        assert!(waiting.over(CLAIM_MS));
        first.question.renewed.set(1);
        assert!(!waiting.over(CLAIM_MS));

        let now = CLAIM_MS + 1;
        let second = Asking::start("search", now).ok().unwrap();
        drop(first);
        let waiting = Asking::start("search", now).err().unwrap();
        assert!(!waiting.over(now));
        drop(second);
        assert!(waiting.over(now));
        assert!(matches!(waiting.finished.get(), Some(None)));
        assert!(Asking::start("search", now).is_ok());
    }

    #[test]
    fn waiting_requests_get_the_error_of_the_one_that_asked() {
        let asking = Asking::start("search", 0).ok().unwrap();
        let waiting = Asking::start("search", 1).err().unwrap();
        asking.failed(&ApiError::UPSTREAM_RATE_LIMITED.with_retry_after(7));
        drop(asking);
        assert!(waiting.over(1));
        let error = waiting.finished.get().unwrap().as_ref().unwrap();
        assert_eq!(error.code(), "upstream_rate_limited");
        assert_eq!(error.retry_after(), Some(7));
        assert!(Asking::start("search", 1).is_ok());
    }
}
