use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// R2 operations made by this Worker in one UTC day. The Worker is the bucket's only client
/// (no public access), so its own counts are the bucket's billable class A/B operations.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct R2Usage {
    pub class_a: u64,
    pub class_b: u64,
    pub bytes_written: u64,
}

impl R2Usage {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn add(&mut self, other: Self) {
        self.class_a += other.class_a;
        self.class_b += other.class_b;
        self.bytes_written += other.bytes_written;
    }
}

/// `YYYY-MM-DD` for a Unix time in milliseconds (UTC).
pub fn utc_day(ms: u64) -> String {
    let days = (ms / 86_400_000) as i64;
    // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[derive(Default, Serialize)]
struct ObjectTotals {
    objects: u64,
    stored_bytes: u64,
}

/// Object counts and bytes grouped by storage prefix.
#[derive(Default, Serialize)]
pub struct R2Inventory {
    #[serde(rename = "tmp/")]
    tmp: ObjectTotals,
    #[serde(rename = "cache/")]
    cache: ObjectTotals,
    #[serde(rename = "jobs/")]
    jobs: ObjectTotals,
    #[serde(rename = "audio/")]
    audio: ObjectTotals,
    other: ObjectTotals,
}

impl R2Inventory {
    pub fn record(&mut self, key: &str, bytes: u64) {
        let totals = match key.split_once('/').map(|(prefix, _)| prefix) {
            Some("tmp") => &mut self.tmp,
            Some("cache") => &mut self.cache,
            Some("jobs") => &mut self.jobs,
            Some("audio") => &mut self.audio,
            _ => &mut self.other,
        };
        totals.objects += 1;
        totals.stored_bytes += bytes;
    }

    /// Return the object count and stored bytes across all prefixes.
    pub fn totals(&self) -> (u64, u64) {
        let (mut objects, mut stored_bytes) = (0, 0);
        for prefix in [&self.tmp, &self.cache, &self.jobs, &self.audio, &self.other] {
            objects += prefix.objects;
            stored_bytes += prefix.stored_bytes;
        }
        (objects, stored_bytes)
    }
}

/// Retained audio (`audio/`) is kept indefinitely. The R2 free tier is 10 GB (decimal); the
/// watch line counts the days left until this part of it.
pub const RETAINED_WATCH_BYTES: u64 = 8_000_000_000;

/// How the retained audio (`audio/`) changed since the previous day's snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct RetainedWatch {
    pub retained_bytes: u64,
    /// Signed: refreshing tags can rewrite an object smaller. Absent without a previous snapshot.
    pub retained_growth_bytes: Option<i64>,
    /// Days until `RETAINED_WATCH_BYTES` at the day's growth, to one decimal. Absent when the
    /// growth is unknown or not positive. Zero once the bound is reached.
    pub days_to_8gb: Option<f64>,
}

impl RetainedWatch {
    pub fn new(retained_bytes: u64, previous: Option<u64>) -> Self {
        let growth = previous.map(|previous| retained_bytes as i64 - previous as i64);
        let days_to_8gb = match growth {
            _ if retained_bytes >= RETAINED_WATCH_BYTES => Some(0.0),
            Some(growth) if growth > 0 => {
                let days = (RETAINED_WATCH_BYTES - retained_bytes) as f64 / growth as f64;
                Some((days * 10.0).round() / 10.0)
            }
            _ => None,
        };
        Self {
            retained_bytes,
            retained_growth_bytes: growth,
            days_to_8gb,
        }
    }
}

impl R2Inventory {
    /// Bytes under the retained-audio prefix.
    pub fn retained_bytes(&self) -> u64 {
        self.audio.stored_bytes
    }
}

/// The daily log line Finance reads. `previous_retained` is the retained-audio byte count the
/// previous day's report saw, if any.
pub fn daily_usage_entry(
    day: &str,
    inventory: Option<R2Inventory>,
    usage: Option<R2Usage>,
    previous_retained: Option<u64>,
) -> Value {
    let totals = inventory.as_ref().map(R2Inventory::totals);
    let watch = inventory
        .as_ref()
        .map(|inventory| RetainedWatch::new(inventory.retained_bytes(), previous_retained));
    json!({
        "event": "r2_daily_usage",
        "day": day,
        "inventory_complete": inventory.is_some(),
        "objects": totals.map(|(objects, _)| objects),
        "stored_bytes": totals.map(|(_, stored_bytes)| stored_bytes),
        "prefixes": inventory,
        "retained_bytes": watch.map(|watch| watch.retained_bytes),
        "retained_growth_bytes": watch.and_then(|watch| watch.retained_growth_bytes),
        "days_to_8gb": watch.and_then(|watch| watch.days_to_8gb),
        "class_a_ops": usage.map(|usage| usage.class_a),
        "class_b_ops": usage.map(|usage| usage.class_b),
        "bytes_written": usage.map(|usage| usage.bytes_written),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_days_format_correctly() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(951_782_400_000), "2000-02-29");
        assert_eq!(utc_day(1_796_256_000_000 - 1), "2026-12-02");
        assert_eq!(utc_day(1_796_256_000_000), "2026-12-03");
    }

    #[test]
    fn usage_adds_and_logs() {
        let mut usage = R2Usage::default();
        assert!(usage.is_empty());
        usage.add(R2Usage {
            class_a: 3,
            class_b: 1,
            bytes_written: 10,
        });
        usage.add(R2Usage {
            class_a: 1,
            class_b: 0,
            bytes_written: 5,
        });
        let mut inventory = R2Inventory::default();
        for (key, bytes) in [
            ("jobs/track", 70),
            ("cache/covers/art", 20),
            ("audio/v1/42/6", 70),
            ("cache", 9),
        ] {
            inventory.record(key, bytes);
        }
        let entry = daily_usage_entry("2026-12-02", Some(inventory), Some(usage), Some(20));
        assert_eq!(entry["inventory_complete"], true);
        assert_eq!(entry["objects"], 4);
        assert_eq!(entry["stored_bytes"], 169);
        assert_eq!(
            entry["prefixes"]["jobs/"],
            json!({"objects": 1, "stored_bytes": 70})
        );
        assert_eq!(
            entry["prefixes"]["cache/"],
            json!({"objects": 1, "stored_bytes": 20})
        );
        assert_eq!(
            entry["prefixes"]["audio/"],
            json!({"objects": 1, "stored_bytes": 70})
        );
        assert_eq!(
            entry["prefixes"]["tmp/"],
            json!({"objects": 0, "stored_bytes": 0})
        );
        assert_eq!(
            entry["prefixes"]["other"],
            json!({"objects": 1, "stored_bytes": 9})
        );
        assert_eq!(entry["class_a_ops"], 4);
        assert_eq!(entry["bytes_written"], 15);
        assert_eq!(entry["event"], "r2_daily_usage");
        assert_eq!(entry["retained_bytes"], 70);
        assert_eq!(entry["retained_growth_bytes"], 50);
        assert_eq!(entry["days_to_8gb"], 8_000_000_000_f64 / 50.0 - 70.0 / 50.0);
    }

    #[test]
    fn retained_watch_projects_days_to_the_bound() {
        let gb = 1_000_000_000;
        // The 12-05 figures: 0.25 GB to 1.37 GB is about 1.12 GB a day.
        let watch = RetainedWatch::new(1_372_715_007, Some(250_000_000));
        assert_eq!(watch.retained_growth_bytes, Some(1_122_715_007));
        assert_eq!(watch.days_to_8gb, Some(5.9));
        assert_eq!(RetainedWatch::new(gb, None).days_to_8gb, None);
        assert_eq!(RetainedWatch::new(gb, None).retained_growth_bytes, None);
        assert_eq!(RetainedWatch::new(gb, Some(gb)).days_to_8gb, None);
        let shrunk = RetainedWatch::new(gb, Some(gb + 5));
        assert_eq!(shrunk.retained_growth_bytes, Some(-5));
        assert_eq!(shrunk.days_to_8gb, None);
        assert_eq!(RetainedWatch::new(8 * gb, Some(0)).days_to_8gb, Some(0.0));
        assert_eq!(RetainedWatch::new(9 * gb, None).days_to_8gb, Some(0.0));
    }

    #[test]
    fn retained_bytes_match_the_audio_prefix_only() {
        let mut inventory = R2Inventory::default();
        for (key, bytes) in [
            ("audio/v1/1/6", 5),
            ("audio/v1/1/6.checked", 1),
            ("jobs/j/t", 99),
        ] {
            inventory.record(key, bytes);
        }
        assert_eq!(inventory.retained_bytes(), 6);
        let entry = daily_usage_entry("2026-12-06", None, None, Some(1));
        assert!(entry["retained_bytes"].is_null());
        assert!(entry["days_to_8gb"].is_null());
    }
}
