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

/// The daily log line Finance reads.
pub fn daily_usage_entry(
    day: &str,
    inventory: Option<R2Inventory>,
    usage: Option<R2Usage>,
) -> Value {
    let totals = inventory.as_ref().map(R2Inventory::totals);
    json!({
        "event": "r2_daily_usage",
        "day": day,
        "inventory_complete": inventory.is_some(),
        "objects": totals.map(|(objects, _)| objects),
        "stored_bytes": totals.map(|(_, stored_bytes)| stored_bytes),
        "prefixes": inventory,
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
        let entry = daily_usage_entry("2026-12-02", Some(inventory), Some(usage));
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
    }
}
