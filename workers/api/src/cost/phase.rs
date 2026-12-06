//! Wall-clock phases of one queue track delivery. Each phase is a leaf wait, so the
//! phase times add up to (almost) the delivery wall time. The Workers clock only moves
//! at I/O, so pure CPU work shows up in whichever phase's await ends next. The tag lookup
//! runs alongside the source transfer, so `tags` overlaps the source phases. The next source
//! part is also read while the previous one is stored, so `source_read` overlaps
//! `part_lease`, `part_write` and `part_checkpoint`. The sum can exceed the wall time by
//! the length of those overlaps.

use serde_json::{json, Map, Value};

macro_rules! phases {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum Phase { $($variant),+ }

        /// Order is the Analytics Engine double order. Append only, or bump the blob 3 layout tag.
        pub(crate) const ALL: [Phase; [$(Phase::$variant),+].len()] = [$(Phase::$variant),+];

        impl Phase {
            pub(crate) const fn name(self) -> &'static str {
                match self { $(Phase::$variant => $name),+ }
            }
        }
    };
}

phases! {
    // Ledger lease at the start of the delivery.
    Acquire => "acquire",
    // Upstream track metadata, cover and tag assembly.
    Tags => "tags",
    // Upstream signed file URL call, including its upstream pacing wait and any session or
    // credential retry. Together with `source_connect` it replaces the old `source_open`.
    FileUrl => "file_url",
    // Temporary multipart upload creation in R2.
    MultipartCreate => "mp_create",
    // Waiting for the next upstream body chunk.
    SourceRead => "source_read",
    // Per-part ledger lease check.
    PartLease => "part_lease",
    // Per-part R2 upload.
    PartWrite => "part_write",
    // Per-part ledger checkpoint.
    PartCheckpoint => "part_checkpoint",
    // Completing the temporary upload and opening it for reading.
    MultipartComplete => "mp_complete",
    // Starting the tagger on the original bytes.
    TagStart => "tag_start",
    // Waiting for the next tagged chunk: the R2 read and the tagging.
    TagRead => "tag_read",
    // Writing the tagged audio to R2.
    TagWrite => "tag_write",
    // Ledger cancellation checks.
    JobCheck => "job_check",
    // Ledger checkpoint before the job copy.
    Checkpoint => "checkpoint",
    // Copying the retained audio into the job.
    Copy => "copy",
    // Deleting the temporary original.
    TmpDelete => "tmp_delete",
    // Ledger completion at the end of the delivery, or the handoff that ends a fill's transfer
    // lease and queues its job copy.
    Complete => "complete",
    // The file request on the signed URL, from its pacing wait up to the response headers.
    SourceConnect => "source_connect",
}

// Wall time and bytes plus one column per phase must fit one Analytics Engine data point.
const _: () = assert!(ALL.len() + 2 <= 20);

#[derive(Clone, Copy, Default)]
pub(crate) struct Phases {
    ms: [u64; ALL.len()],
    count: [u32; ALL.len()],
}

impl Phases {
    pub(crate) fn add(&mut self, phase: Phase, ms: u64) {
        let slot = phase as usize;
        self.ms[slot] += ms;
        self.count[slot] += 1;
    }

    pub(crate) fn add_all(&mut self, other: Self) {
        for slot in 0..ALL.len() {
            self.ms[slot] += other.ms[slot];
            self.count[slot] += other.count[slot];
        }
    }

    #[cfg(test)]
    pub(crate) fn ms(&self, phase: Phase) -> u64 {
        self.ms[phase as usize]
    }

    #[cfg(test)]
    pub(crate) fn total_ms(&self) -> u64 {
        self.ms.iter().sum()
    }

    /// Phase times in `ALL` order, for fixed-position metric columns.
    pub(crate) fn all_ms(&self) -> [u64; ALL.len()] {
        self.ms
    }

    /// Only phases that ran appear. `n` is how many waits the time covers.
    pub(crate) fn fields(&self) -> Value {
        let mut fields = Map::new();
        for phase in ALL {
            let slot = phase as usize;
            if self.count[slot] > 0 {
                fields.insert(
                    phase.name().to_owned(),
                    json!({"ms": self.ms[slot], "n": self.count[slot]}),
                );
            }
        }
        Value::Object(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_slots_follow_declaration_order() {
        for (slot, phase) in ALL.into_iter().enumerate() {
            assert_eq!(phase as usize, slot);
        }
        assert_eq!(ALL.len(), 18);
    }

    #[test]
    fn source_open_is_split_into_the_signed_url_call_and_the_file_request() {
        assert_eq!(Phase::FileUrl.name(), "file_url");
        assert_eq!(Phase::SourceConnect.name(), "source_connect");
        assert!(ALL.iter().all(|phase| phase.name() != "source_open"));
        assert_eq!(ALL[ALL.len() - 1], Phase::SourceConnect);
    }

    #[test]
    fn analytics_columns_fit_one_data_point() {
        // Two leading columns (wall time, bytes) plus one per phase.
        assert!(ALL.len() + 2 <= 20);
    }

    #[test]
    fn phases_accumulate_and_report_only_those_that_ran() {
        let mut phases = Phases::default();
        phases.add(Phase::PartWrite, 40);
        phases.add(Phase::PartWrite, 60);
        phases.add(Phase::Copy, 7);
        let mut other = Phases::default();
        other.add(Phase::Copy, 3);
        phases.add_all(other);
        assert_eq!(phases.ms(Phase::PartWrite), 100);
        assert_eq!(phases.ms(Phase::Copy), 10);
        assert_eq!(phases.total_ms(), 110);
        assert_eq!(
            phases.fields(),
            json!({"part_write": {"ms": 100, "n": 2}, "copy": {"ms": 10, "n": 2}})
        );
    }
}
