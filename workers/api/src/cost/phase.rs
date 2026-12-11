//! The Workers clock only moves at I/O, so pure CPU work shows up in whichever phase's await ends
//! next.

use serde_json::{json, Map, Value};

macro_rules! phases {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub(crate) enum Phase { $($variant),+ }

        pub(crate) const ALL: [Phase; [$(Phase::$variant),+].len()] = [$(Phase::$variant),+];

        impl Phase {
            pub(crate) const fn name(self) -> &'static str {
                match self { $(Phase::$variant => $name),+ }
            }
        }
    };
}

phases! {
    Acquire => "acquire",
    Tags => "tags",
    FileUrl => "file_url",
    MultipartCreate => "mp_create",
    SourceRead => "source_read",
    PartLease => "part_lease",
    PartWrite => "part_write",
    PartCheckpoint => "part_checkpoint",
    MultipartComplete => "mp_complete",
    TagStart => "tag_start",
    TagRead => "tag_read",
    TagWrite => "tag_write",
    JobCheck => "job_check",
    Checkpoint => "checkpoint",
    Copy => "copy",
    TmpDelete => "tmp_delete",
    Complete => "complete",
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

    pub(crate) fn all_ms(&self) -> [u64; ALL.len()] {
        self.ms
    }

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
    }

    #[test]
    fn stored_phase_order_only_grows_at_the_end() {
        let v2 = [
            "acquire",
            "tags",
            "file_url",
            "mp_create",
            "source_read",
            "part_lease",
            "part_write",
            "part_checkpoint",
            "mp_complete",
            "tag_start",
            "tag_read",
            "tag_write",
            "job_check",
            "checkpoint",
            "copy",
            "tmp_delete",
            "complete",
            "source_connect",
        ];
        let names: Vec<_> = ALL.iter().map(|phase| phase.name()).collect();
        assert!(
            names.starts_with(&v2),
            "Phase order is the stored job_phases double order of layout v2. Append a new phase at the end, or bump the layout tag in cost::write_track_phases and re-pin this list. Now: {names:?}"
        );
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
