//! `--deadline-secs`: when a run or a message is to stop by itself.
//!
//! It is held as an absolute `CLOCK_MONOTONIC` reading, the one clock every
//! process on the host shares, because a nested command is run by another
//! process than the one that was called: the caller's deadline goes along with
//! the request (`broker::wire::Hello`), so what the call spent getting there
//! counts, and the relayed command does not start a fresh allowance. Like
//! `std::time::Instant`, it does not advance while the host is suspended.
//!
//! What happens at the deadline is `supervisor::install_deadline`'s.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline {
    /// As asked for, to say it back.
    secs: u32,
    at_ns: u64,
}

impl Deadline {
    /// `secs` after `started`, or `relayed`, which is the same deadline as
    /// the nested call this process runs for already reckoned it.
    pub fn new(secs: u32, started: Instant, relayed: Option<u64>) -> Self {
        let at_ns = relayed.unwrap_or_else(|| {
            let left = Duration::from_secs(secs.into()).saturating_sub(started.elapsed());
            monotonic_ns().saturating_add(u64::try_from(left.as_nanos()).unwrap_or(u64::MAX))
        });
        Self { secs, at_ns }
    }

    pub fn at_ns(self) -> u64 {
        self.at_ns
    }

    /// What is left of it now. A monotonic reading means nothing on another
    /// host, so that is what crosses to one (`remote::Hello`).
    pub fn remaining(self) -> Duration {
        Duration::from_nanos(self.at_ns.saturating_sub(monotonic_ns()))
    }

    /// The moment, for this process's timers. Now, once it has passed.
    pub fn at(self) -> tokio::time::Instant {
        let left = Duration::from_nanos(self.at_ns.saturating_sub(monotonic_ns()));
        tokio::time::Instant::now() + left
    }

    pub fn cause(self) -> crate::supervisor::StopCause {
        crate::supervisor::StopCause::Deadline { secs: self.secs }
    }
}

/// Now on `CLOCK_MONOTONIC`, in nanoseconds: the clock a deadline is held on.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime into a live timespec; this clock always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    let secs = u64::try_from(now.tv_sec).unwrap_or_default();
    let nanos = u64::try_from(now.tv_nsec).unwrap_or_default();
    secs.saturating_mul(1_000_000_000).saturating_add(nanos)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relayed_deadline_is_the_callers_and_not_a_fresh_one() {
        let near = |deadline: Deadline, secs: u64| {
            let left = deadline.at() - tokio::time::Instant::now();
            left <= Duration::from_secs(secs)
                && left + Duration::from_secs(5) > Duration::from_secs(secs)
        };
        let asked = Deadline::new(600, Instant::now(), None);
        assert!(near(asked, 600));
        let spent = monotonic_ns() + 20_000_000_000;
        assert!(near(Deadline::new(600, Instant::now(), Some(spent)), 20));
        let passed = Deadline::new(600, Instant::now(), Some(1));
        assert!(near(passed, 0));
        assert!(near(
            Deadline::new(u32::MAX, Instant::now(), None),
            u32::MAX.into()
        ));
    }
}
