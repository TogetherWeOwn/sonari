//! One pacing clock for upstream catalog and file requests across the Worker's keys and isolates.

use std::time::Duration;

use catalog_core::jobs::MAX_RETRY_AFTER_SECONDS;
use worker::{Delay, Env, Headers, Response, Url};

use crate::jobs::ledger::{self, Command};
use crate::{now_ms, ApiError};

const INTERVAL_MS: u64 = 350;
const MAX_INLINE_WAIT_MS: u64 = 2_000;

pub(crate) fn max_concurrency(env: &Env) -> u32 {
    let value = env
        .var("QOBUZ_MAX_CONCURRENCY")
        .ok()
        .map(|value| value.to_string());
    concurrency(value.as_deref())
}

fn concurrency(value: Option<&str>) -> u32 {
    value
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 2)
}

/// Update the ledger's persisted pacing clock. A rejected permit leaves the clock unchanged.
pub(crate) fn pace(next: &mut u64, now: u64, cooldown: Option<u32>) -> u64 {
    if let Some(seconds) = cooldown {
        *next = (*next).max(now + u64::from(seconds.min(MAX_RETRY_AFTER_SECONDS)) * 1_000);
        return 0;
    }
    if *next > now {
        return *next - now;
    }
    *next = now + INTERVAL_MS;
    0
}

pub(crate) async fn permit(env: &Env) -> Result<(), ApiError> {
    // No upstream service to protect in the fixture Worker. Keep job transfer
    // pacing active so consumer backpressure is still exercised.
    if cfg!(feature = "load-fixtures") {
        return Ok(());
    }
    let deadline = now_ms() + MAX_INLINE_WAIT_MS;
    loop {
        let wait: u64 = ledger::call(env, &Command::UpstreamPace { cooldown: None }).await?;
        if wait == 0 {
            return Ok(());
        }
        if now_ms().saturating_add(wait) > deadline {
            return Err(ApiError::UPSTREAM_RATE_LIMITED.with_retry_after(wait.div_ceil(1_000)));
        }
        Delay::from(Duration::from_millis(wait)).await;
    }
}

/// Share a cooldown as soon as the upstream response headers arrive. Callers own their retries.
pub(crate) async fn observe(env: &Env, response: &Response) -> Result<(), ApiError> {
    let error = match response.status_code() {
        429 => ApiError::UPSTREAM_RATE_LIMITED,
        500..=599 => ApiError::UPSTREAM,
        _ => return Ok(()),
    };
    let seconds = record_cooldown(env, response.headers()).await?;
    Err(error.with_retry_after(seconds))
}

pub(crate) async fn record_cooldown(env: &Env, headers: &Headers) -> Result<u64, ApiError> {
    let seconds = retry_hint(headers)
        .unwrap_or(5)
        .clamp(1, MAX_RETRY_AFTER_SECONDS);
    ledger::call::<u64>(
        env,
        &Command::UpstreamPace {
            cooldown: Some(seconds),
        },
    )
    .await?;
    Ok(u64::from(seconds))
}

pub(crate) fn retry_hint(headers: &Headers) -> Option<u32> {
    let value = headers.get("Retry-After").ok().flatten()?;
    retry_after(&value, now_ms(), worker::js_sys::Date::parse)
}

pub(crate) async fn get(env: &Env, url: &Url, headers: Headers) -> Result<Response, ApiError> {
    permit(env).await?;
    let response = crate::fetch_upstream(url, headers).await?;
    observe(env, &response).await?;
    Ok(response)
}

fn retry_after(value: &str, now: u64, parse_date: impl FnOnce(&str) -> f64) -> Option<u32> {
    let value = value.trim();
    let seconds = if let Ok(seconds) = value.parse::<u64>() {
        seconds
    } else {
        let timestamp = parse_date(value);
        if !timestamp.is_finite() {
            return None;
        }
        (timestamp as u64).saturating_sub(now).div_ceil(1_000)
    };
    Some(seconds.min(u64::from(MAX_RETRY_AFTER_SECONDS)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_concurrency_defaults_to_one_and_is_clamped_to_two() {
        assert_eq!(concurrency(None), 1);
        assert_eq!(concurrency(Some("invalid")), 1);
        assert_eq!(concurrency(Some("0")), 1);
        assert_eq!(concurrency(Some("1")), 1);
        assert_eq!(concurrency(Some(" 2 ")), 2);
        assert_eq!(concurrency(Some("16")), 2);
    }

    #[test]
    fn shared_pacer_never_grants_a_burst_or_shortens_a_cooldown() {
        let mut next = 0;
        assert_eq!(pace(&mut next, 10, None), 0);
        assert_eq!(pace(&mut next, 10, None), 350);
        assert_eq!(pace(&mut next, 359, None), 1);
        assert_eq!(pace(&mut next, 360, None), 0);
        pace(&mut next, 400, Some(10));
        pace(&mut next, 500, Some(5));
        assert_eq!(pace(&mut next, 500, None), 9_900);
        assert_eq!(pace(&mut next, 10_400, None), 0);
    }

    #[test]
    fn accepts_retry_after_seconds_and_http_dates_with_a_cap() {
        assert_eq!(retry_after(" 45 ", 0, |_| unreachable!()), Some(45));
        assert_eq!(retry_after("3600", 0, |_| unreachable!()), Some(300));
        let date = "Fri, 04 Dec 2026 23:24:00 GMT";
        assert_eq!(
            retry_after(date, 1_000, |value| {
                assert_eq!(value, date);
                2_001.0
            }),
            Some(2)
        );
        assert_eq!(retry_after("invalid", 0, |_| f64::NAN), None);
    }
}
