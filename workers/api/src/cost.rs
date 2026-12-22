use std::cell::Cell;
use std::future::{poll_fn, Future};
use std::pin::pin;

use catalog_core::jobs::R2Usage;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

mod phase;
mod report;

pub(crate) use phase::{Phase, Phases};
pub(crate) use report::daily;

pub(crate) const CREDENTIAL_REFRESH: &str = "credential_refresh";

#[derive(Clone, Copy, Default)]
pub(crate) struct Activity {
    pub(crate) traffic: Traffic,
    match_kv_reads: u64,
    r2: R2Usage,
    pub(crate) phases: Phases,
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

// Other invocations on the same isolate can run while this future is suspended, and background
// futures have their own scope.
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
    record(|parent| {
        parent.traffic.add(activity.traffic);
        parent.match_kv_reads += activity.match_kv_reads;
        parent.r2.add(activity.r2);
        parent.phases.add_all(activity.phases);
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

pub(crate) async fn timed<F: Future>(phase: Phase, future: F) -> F::Output {
    let started = crate::now_ms();
    let output = future.await;
    let elapsed = crate::now_ms().saturating_sub(started);
    record(|activity| activity.phases.add(phase, elapsed));
    output
}

const TRACK_PHASES_POINT: &str = "job_phases";

pub(crate) fn write_track_phases(
    env: &worker::Env,
    outcome: &str,
    wall_ms: u64,
    bytes: u64,
    phases: &Phases,
) {
    let Ok(dataset) = env.analytics_engine(report::DATASET_BINDING) else {
        return;
    };
    let doubles: Vec<f64> = [wall_ms, bytes]
        .into_iter()
        .chain(phases.all_ms())
        .map(|value| value as f64)
        .collect();
    let written = worker::AnalyticsEngineDataPointBuilder::new()
        .indexes([TRACK_PHASES_POINT])
        .blobs([TRACK_PHASES_POINT, outcome, "v2"])
        .doubles(doubles)
        .write_to(&dataset);
    if written.is_err() {
        worker::console_log!("{}", json!({"event": "job_phases_write_failed"}));
    }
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
    fn every_r2_list_and_head_counts_its_operation() {
        let is_fn = |line: &str| {
            let mut rest = line.trim_start();
            for prefix in ["pub(crate) ", "pub(super) ", "pub ", "async "] {
                rest = rest.strip_prefix(prefix).unwrap_or(rest);
            }
            rest.starts_with("fn ")
        };
        let mut dirs = vec![std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src"
        ))];
        let calls = [
            (concat!(".list", "()"), "class_a"),
            (concat!(".head", "("), "class_b"),
        ];
        let mut found = [0; 2];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                    continue;
                }
                let source = std::fs::read_to_string(&path).unwrap();
                for ((call, class), found) in calls.iter().zip(&mut found) {
                    for (at, _) in source.match_indices(call) {
                        *found += 1;
                        let start = source[..at]
                            .match_indices('\n')
                            .map(|(line, _)| line + 1)
                            .rev()
                            .find(|&line| is_fn(&source[line..]))
                            .unwrap_or_else(|| {
                                panic!("{}: `{call}` outside a function", path.display())
                            });
                        let header = source[start..].lines().next().unwrap_or_default();
                        let indent = &header[..header.len() - header.trim_start().len()];
                        let end = source[start..]
                            .find(&format!("\n{indent}}}"))
                            .map_or(source.len(), |end| start + end);
                        assert!(
                            source[start..end].contains(class),
                            "{}: `{}` calls `{call}` on R2 without counting it as {class}, so the daily cost report misses it",
                            path.display(),
                            header.trim()
                        );
                    }
                }
            }
        }
        assert!(
            found[0] >= 3 && found[1] >= 3,
            "found {found:?} R2 lists and heads; the scan is broken"
        );
    }

    #[test]
    fn phase_points_never_match_a_daily_readback_day() {
        assert!(TRACK_PHASES_POINT > "9999-12-31");
    }

    #[test]
    fn nested_activity_adds_phases_to_invocation_totals() {
        let mut invocation = pin!(measure(async {
            let (_, work) = measure(async {
                record(|activity| activity.phases.add(Phase::Copy, 5));
            })
            .await;
            record(|activity| activity.phases.add(Phase::Copy, 2));
            work.phases.ms(Phase::Copy)
        }));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready((inner, invocation)) = invocation.as_mut().poll(&mut cx) else {
            panic!("test future suspended");
        };
        assert_eq!(inner, 5);
        assert_eq!(invocation.phases.ms(Phase::Copy), 7);
    }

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
        upstream();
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
