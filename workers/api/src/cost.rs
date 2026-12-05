use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;

use catalog_core::jobs::R2Usage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

mod report;

pub(crate) use report::daily;

pub(crate) const CREDENTIAL_REFRESH: &str = "credential_refresh";

#[derive(Clone, Copy, Default)]
pub(crate) struct Activity {
    pub(crate) traffic: Traffic,
    match_kv_reads: u64,
    r2: R2Usage,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Traffic {
    pub upstream_calls: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub r2_bytes_served: u64,
}

impl Traffic {
    pub fn add(&mut self, other: Self) {
        self.upstream_calls += other.upstream_calls;
        self.cache_hits += other.cache_hits;
        self.cache_misses += other.cache_misses;
        self.r2_bytes_served += other.r2_bytes_served;
    }
}

thread_local! {
    static ACTIVE: Cell<Option<Activity>> = const { Cell::new(None) };
}

// Scope the counters to each poll. Other invocations on the same isolate can
// run while this future is suspended, and background futures have their own scope.
pub(crate) async fn measure<F: Future>(future: F) -> (F::Output, Activity) {
    let mut future = pin!(future);
    let mut activity = Activity::default();
    let output = poll_fn(|cx| {
        let previous = ACTIVE.replace(Some(activity));
        let result = future.as_mut().poll(cx);
        activity = ACTIVE.replace(previous).unwrap_or_default();
        result
    })
    .await;
    // Queue deliveries can measure part of their work for attribution while
    // preserving the totals of the enclosing invocation.
    record(|parent| {
        parent.traffic.add(activity.traffic);
        parent.match_kv_reads += activity.match_kv_reads;
        parent.r2.add(activity.r2);
    });
    (output, activity)
}

fn record(update: impl FnOnce(&mut Activity)) {
    if let Some(mut activity) = ACTIVE.get() {
        update(&mut activity);
        ACTIVE.set(Some(activity));
    }
}

pub(crate) fn upstream() {
    upstream_calls(1);
}

pub(crate) fn upstream_calls(calls: u8) {
    record(|activity| activity.traffic.upstream_calls += u64::from(calls));
}

pub(crate) fn cache(hit: bool) {
    record(|activity| {
        activity.traffic.cache_hits += u64::from(hit);
        activity.traffic.cache_misses += u64::from(!hit);
    });
}

pub(crate) fn match_kv_read() {
    record(|activity| activity.match_kv_reads += 1);
}

pub(crate) fn file_bytes(bytes: u64) {
    record(|activity| activity.traffic.r2_bytes_served += bytes);
}

pub(crate) fn r2(usage: R2Usage) {
    record(|activity| activity.r2.add(usage));
}

impl Activity {
    pub(crate) fn fields(self) -> Value {
        json!({
            "upstream_calls": self.traffic.upstream_calls,
            "cache_lookups": self.traffic.cache_hits + self.traffic.cache_misses,
            "cache_hits": self.traffic.cache_hits,
            "match_kv_reads": self.match_kv_reads,
            "r2_class_a_ops": self.r2.class_a,
            "r2_class_b_ops": self.r2.class_b,
            "r2_bytes_written": self.r2.bytes_written,
        })
    }

    pub(crate) fn log(self, route: &str) {
        worker::console_log!(
            "{}",
            json!({"event": "cost_activity", "route": route, "cost": self.fields()})
        );
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use super::*;

    #[test]
    fn nested_activity_adds_to_invocation_totals() {
        let mut invocation = pin!(measure(async {
            cache(false);
            let (_, work) = measure(async {
                cache(true);
                upstream();
                file_bytes(16);
            })
            .await;
            work.traffic
        }));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready((work, invocation)) = invocation.as_mut().poll(&mut cx) else {
            panic!("test future suspended");
        };
        assert_eq!(work.cache_hits, 1);
        assert_eq!(work.cache_misses, 0);
        assert_eq!(invocation.traffic.cache_hits, 1);
        assert_eq!(invocation.traffic.cache_misses, 1);
        assert_eq!(invocation.traffic.upstream_calls, 1);
        assert_eq!(invocation.traffic.r2_bytes_served, 16);
    }

    #[test]
    fn interleaved_invocations_keep_their_own_counters() {
        let mut first_poll = true;
        let mut first = pin!(measure(poll_fn(|cx| {
            upstream();
            if std::mem::take(&mut first_poll) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            cache(true);
            Poll::Ready(())
        })));
        let mut second = pin!(measure(async {
            cache(false);
            match_kv_read();
            upstream_calls(4);
        }));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        upstream(); // Work outside an invocation scope does not enter either counter.
        let Poll::Ready(((), second)) = second.as_mut().poll(&mut cx) else {
            panic!("second invocation suspended");
        };
        let Poll::Ready(((), first)) = first.as_mut().poll(&mut cx) else {
            panic!("first invocation suspended again");
        };
        assert_eq!(first.fields()["upstream_calls"], 2);
        assert_eq!(first.fields()["cache_hits"], 1);
        assert_eq!(first.fields()["match_kv_reads"], 0);
        assert_eq!(second.fields()["upstream_calls"], 4);
        assert_eq!(second.fields()["cache_lookups"], 1);
        assert_eq!(second.fields()["cache_hits"], 0);
        assert_eq!(second.fields()["match_kv_reads"], 1);
    }
}
