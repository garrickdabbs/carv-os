//! Slowing down password guessing: after [`MAX_FAILURES`] wrong passwords in a row, a name is
//! locked for [`LOCK_SECS`] seconds (P7.2).

use alloc::collections::BTreeMap;
use alloc::string::String;

/// Wrong passwords in a row that lock a name.
pub const MAX_FAILURES: u32 = 5;
/// How long a name stays locked. Each further failure after that locks it again at once, until
/// a login succeeds.
pub const LOCK_SECS: i64 = 60;
/// Names without an account that are remembered; the longest unused is forgotten first.
pub const MAX_UNKNOWN: usize = 64;

#[derive(Clone, Copy, Debug)]
struct Record {
    failures: u32,
    last: i64,
    /// Whether an account has this name. Those are never forgotten, so trying many made-up
    /// names does not reset a real one's count.
    account: bool,
}

/// Failed logins by name, on a clock that only counts up (`timed`'s uptime). Names without an
/// account are treated the same, so a lock does not tell which exist.
#[derive(Debug, Default)]
pub struct Lockout {
    names: BTreeMap<String, Record>,
}

impl Lockout {
    /// No failures yet.
    pub const fn new() -> Self {
        Self {
            names: BTreeMap::new(),
        }
    }

    /// Seconds until `name` may try again, or `None` if it may now.
    pub fn locked(&mut self, name: &str, now: i64) -> Option<i64> {
        let r = self.names.get_mut(name)?;
        // The clock starts over if `timed` was restarted: count from now then.
        r.last = r.last.min(now);
        let left = r.last + LOCK_SECS - now;
        (r.failures >= MAX_FAILURES && left > 0).then_some(left)
    }

    /// Records a wrong password for `name`, which has an `account` or not; returns how long it
    /// is locked if it now is.
    pub fn failed(&mut self, name: &str, account: bool, now: i64) -> Option<i64> {
        if !account && !self.names.contains_key(name) {
            self.make_room();
        }
        let r = self.names.entry(String::from(name)).or_insert(Record {
            failures: 0,
            last: now,
            account,
        });
        r.failures = r.failures.saturating_add(1);
        r.last = now;
        r.account = account;
        self.locked(name, now)
    }

    /// Forgets `name`'s failures: it logged in.
    pub fn succeeded(&mut self, name: &str) {
        self.names.remove(name);
    }

    fn make_room(&mut self) {
        let unknown = || self.names.iter().filter(|(_, r)| !r.account);
        if unknown().count() >= MAX_UNKNOWN
            && let Some(oldest) = unknown()
                .min_by_key(|(_, r)| r.last)
                .map(|(n, _)| n.clone())
        {
            self.names.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;

    #[test]
    fn five_failures_in_a_row_lock_a_name_for_a_minute() {
        let mut l = Lockout::new();
        for t in 1..MAX_FAILURES as i64 {
            assert_eq!(l.failed("alice", true, t), None);
        }
        assert_eq!(l.failed("alice", true, 100), Some(LOCK_SECS));
        assert_eq!(l.locked("alice", 130), Some(30));
        assert_eq!(l.locked("bob", 130), None);
        assert_eq!(l.locked("alice", 160), None);
        // One more wrong one after that locks it again.
        assert_eq!(l.failed("alice", true, 161), Some(LOCK_SECS));
        assert_eq!(l.locked("alice", 221), None);
        l.succeeded("alice");
        assert_eq!(l.failed("alice", true, 222), None);
    }

    #[test]
    fn names_without_an_account_lock_the_same_way() {
        let mut l = Lockout::new();
        for _ in 1..MAX_FAILURES {
            assert_eq!(l.failed("nobody", false, 5), None);
        }
        assert_eq!(l.failed("nobody", false, 5), Some(LOCK_SECS));
    }

    #[test]
    fn made_up_names_are_bounded_and_do_not_push_out_accounts() {
        let mut l = Lockout::new();
        for _ in 1..MAX_FAILURES {
            l.failed("alice", true, 0);
        }
        for i in 0..1000 {
            l.failed(&format!("made-up-{i}"), false, 1 + i);
        }
        assert_eq!(l.names.len(), MAX_UNKNOWN + 1);
        assert_eq!(l.failed("alice", true, 2000), Some(LOCK_SECS));
    }

    #[test]
    fn a_clock_that_starts_over_never_locks_longer() {
        let mut l = Lockout::new();
        for _ in 0..MAX_FAILURES {
            l.failed("alice", true, 10_000);
        }
        assert_eq!(l.locked("alice", 3), Some(LOCK_SECS));
        assert_eq!(l.locked("alice", 3 + LOCK_SECS), None);
    }
}
