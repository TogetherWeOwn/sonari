//! The service whose jobs need a start, and how long the ledger waits after a restore.

use serde::{Deserialize, Serialize};

use super::{LEASE_MS, OWNER};

/// What the ledger made of its two deployed settings. A restore can undo this row, but not the
/// settings, so the ledger notices a restore that a setting announces.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Guard {
    /// It outlives its setting. `None` after a restore protects every service.
    label: Option<String>,
    /// The setting is gone, and so is everything of the service that needed it.
    lifted: bool,
    /// The last announced restore, and when this ledger first read it.
    restore: String,
    restored_at: u64,
    /// Since when nothing of the service was left, once the setting is gone.
    idle_since: Option<u64>,
}

impl Guard {
    /// Takes the settings over, and says whether they announce a restore that it did not know.
    pub fn follow(&mut self, label: Option<String>, restore: String, now: u64) -> bool {
        if label.is_some() {
            self.label = label;
            self.lifted = false;
            self.idle_since = None;
        }
        let restored = self.restore != restore;
        if restored {
            self.restore = restore;
            self.restored_at = now;
            self.lifted = false;
            self.idle_since = None;
        }
        restored
    }

    /// Whether this ledger ever read one of the settings.
    pub fn is_known(&self) -> bool {
        self.label.is_some() || self.restored_at > 0
    }

    /// Whether it protects anyone.
    pub fn is_on(&self) -> bool {
        !self.lifted && self.is_known()
    }

    pub fn covers(&self, label: &str) -> bool {
        !self.lifted && self.names(label)
    }

    /// Only the owner and one service may download. So when a restore went back to before the label
    /// was known, and no setting names it, the service is whoever is not the owner.
    fn names(&self, label: &str) -> bool {
        let named = self.label.as_ref();
        label != OWNER && named.map_or(self.restored_at > 0, |named| named == label)
    }

    /// Whether the restore that made `former` into this ends what `label` had. The label can have
    /// changed since the point that the ledger went back to, or not have been known there.
    pub fn ends(&self, former: &Self, label: &str) -> bool {
        label != OWNER && (former.label.is_none() || former.names(label) || self.names(label))
    }

    /// Whether this ledger saw the protection of `label` end. A ledger that never had it, or lost
    /// it in a restore, says no.
    pub fn ended(&self, label: &str) -> bool {
        self.lifted && self.names(label)
    }

    /// The seconds that the service still waits. Until then, audio can come in for a job that the
    /// restored ledger does not know.
    pub fn wait(&self, label: &str, now: u64) -> Option<u32> {
        let left = (self.restored_at + LEASE_MS).saturating_sub(now);
        (self.covers(label) && left > 0)
            .then(|| u32::try_from(left.div_ceil(1_000)).unwrap_or(u32::MAX))
    }

    /// Whether what the service made at `at` is older than the last restore, so that the ledger may
    /// have forgotten it. That stays so after the protection ends.
    pub fn may_have_forgotten(&self, label: &str, at: u64) -> bool {
        self.names(label) && at < self.restored_at
    }

    /// Lifts the protection after one lease with nothing left. Only for when the setting is gone.
    /// `rests_since` is when the last work ended, or `None` while there is some. Work can come and go
    /// between two calls.
    pub fn lift(&mut self, rests_since: Option<u64>, now: u64) {
        self.idle_since = rests_since.map(|at| self.idle_since.map_or(now, |idle| idle.max(at)));
        if self.idle_since.is_some_and(|idle| idle + LEASE_MS <= now) {
            self.lifted = true;
            self.idle_since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_798_000_000_000;

    fn guard(label: Option<&str>, restore: &str, now: u64) -> Guard {
        let mut guard = Guard::default();
        guard.follow(label.map(str::to_owned), restore.into(), now);
        guard
    }

    #[test]
    fn only_the_named_service_needs_starts() {
        let named = guard(Some("service"), "", NOW);
        assert!(named.covers("service") && !named.covers("other"));
        assert!(!guard(Some(OWNER), "", NOW).covers(OWNER));
        assert_eq!(guard(None, "", NOW), Guard::default());
        assert!(!Guard::default().is_known() && named.is_known());
    }

    #[test]
    fn an_announced_restore_makes_the_service_wait_one_lease() {
        let mut restored = guard(Some("service"), "", NOW);
        assert_eq!(restored.wait("service", NOW), None);
        assert!(!restored.follow(Some("service".into()), String::new(), NOW));
        assert!(restored.follow(Some("service".into()), "first".into(), NOW));
        assert!(!restored.follow(Some("service".into()), "first".into(), NOW + 5));
        assert_eq!(restored.wait("service", NOW), Some(1_200));
        assert_eq!(restored.wait("service", NOW + LEASE_MS - 1), Some(1));
        assert_eq!(restored.wait("service", NOW + LEASE_MS), None);
        assert_eq!(restored.wait("other", NOW), None);
        // A restore brings the older row back, and the setting still says that there was one.
        let mut back = guard(Some("service"), "", NOW - 9);
        assert!(back.follow(Some("service".into()), "first".into(), NOW + 9));
        assert_eq!(back.wait("service", NOW + LEASE_MS), Some(1));
        // Clearing the setting counts as a restore too.
        assert!(back.follow(Some("service".into()), String::new(), NOW + LEASE_MS));
        assert_eq!(back.wait("service", NOW + LEASE_MS), Some(1_200));
    }

    #[test]
    fn only_what_is_older_than_the_restore_may_be_forgotten() {
        let restored = guard(Some("service"), "first", NOW);
        assert!(restored.may_have_forgotten("service", NOW - 1));
        assert!(!restored.may_have_forgotten("service", NOW));
        assert!(!restored.may_have_forgotten("other", NOW - 1));
        assert!(!guard(Some("service"), "", NOW).may_have_forgotten("service", 1));
    }

    #[test]
    fn protection_ends_one_lease_after_the_last_work() {
        let mut lifting = guard(Some("service"), "", NOW);
        lifting.follow(None, String::new(), NOW);
        lifting.lift(None, NOW);
        lifting.lift(Some(0), NOW + 1);
        lifting.lift(Some(0), NOW + LEASE_MS);
        assert!(lifting.covers("service"));
        lifting.lift(None, NOW + LEASE_MS + 1);
        lifting.lift(Some(0), NOW + LEASE_MS + 2);
        assert!(lifting.covers("service"), "new work starts the wait again");
        lifting.lift(Some(NOW + LEASE_MS + 9), NOW + 2 * LEASE_MS + 8);
        assert!(lifting.covers("service"), "also work that nobody saw run");
        assert!(!lifting.ended("service"));
        lifting.lift(Some(NOW + LEASE_MS + 9), NOW + 2 * LEASE_MS + 9);
        assert!(!lifting.covers("service") && lifting.ended("service"));
        assert!(!Guard::default().ended("service"));
    }

    #[test]
    fn a_restore_to_before_the_label_was_known_protects_every_service() {
        let before = Guard::default();
        let mut back = before.clone();
        assert!(back.follow(None, "first".into(), NOW));
        assert!(back.covers("service") && !back.covers(OWNER));
        assert_eq!(back.wait("service", NOW), Some(1_200));
        assert!(back.may_have_forgotten("service", NOW - 1));
        assert!(back.ends(&before, "service") && !back.ends(&before, OWNER));
        let known = guard(Some("old"), "", NOW - 9);
        let renamed = guard(Some("service"), "first", NOW);
        assert!(renamed.ends(&known, "old") && renamed.ends(&known, "service"));
        assert!(!renamed.ends(&known, "other"));
        assert!(renamed.ends(&before, "old"), "nothing says who had it then");
    }

    #[test]
    fn a_service_without_protection_is_still_known_to_a_restore() {
        let mut lifted = guard(Some("service"), "first", NOW);
        lifted.follow(None, "first".into(), NOW);
        lifted.lift(Some(0), NOW + LEASE_MS);
        lifted.lift(Some(0), NOW + 2 * LEASE_MS);
        assert!(!lifted.is_on() && lifted.is_known());
        assert!(!lifted.covers("service") && lifted.may_have_forgotten("service", NOW - 1));
        assert!(lifted.follow(None, "second".into(), NOW + 3 * LEASE_MS));
        assert!(lifted.covers("service"));
        assert_eq!(lifted.wait("service", NOW + 3 * LEASE_MS), Some(1_200));
    }

    #[test]
    fn the_setting_ends_a_wait_for_the_lift() {
        let mut lifting = guard(Some("service"), "", NOW);
        lifting.lift(Some(0), NOW);
        lifting.follow(Some("service".into()), String::new(), NOW + LEASE_MS);
        lifting.lift(Some(0), NOW + LEASE_MS);
        assert!(lifting.covers("service"));
    }
}
