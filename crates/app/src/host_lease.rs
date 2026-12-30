//! Host lease timing, kept free of I/O so every rule can be tested with injected times.
//!
//! Two clocks answer two different questions:
//! - Awake time (excludes sleep) decides when this host gives up on its own. Peers may take over
//!   once the card is `STALE_SECS` old, so renewal that keeps failing for that long while the
//!   machine runs must end the session. A laptop that just woke up has not failed yet and gets the
//!   same window to reconnect.
//! - Elapsed time (includes sleep) decides whether peers could already have taken over. Once it
//!   passes `STALE_SECS`, any live foreign host is the legitimate successor and wins at once; even
//!   if no live foreign card is currently visible (e.g. a successor saved and exited/crashed, or an
//!   external editor saved to disk), the waking host must self-fence so `HostResume` re-verifies
//!   the on-disk file digest under `.elect` before hosting again.
use std::time::Duration;

/// Monotonic time that does not advance while the machine sleeps.
pub(crate) fn awake_now() -> Duration {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn QueryUnbiasedInterruptTime(time: *mut u64) -> i32;
        }
        let mut ticks = 0u64;
        if unsafe { QueryUnbiasedInterruptTime(&mut ticks) } != 0 {
            return Duration::from_nanos(ticks.saturating_mul(100));
        }
    }
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed()
}

/// A timed wait may run a little late. Anything beyond this means the process was suspended
/// (modern standby does not always stop the awake clock).
const WAIT_SLACK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub(crate) struct LeaseClock {
    timeout: Duration,
    last_ok: Duration,
    /// Start of the renewal now in progress.
    beat_since: Option<Duration>,
    initial_access: bool,
}

impl LeaseClock {
    pub(crate) fn new(timeout: Duration, now: Duration) -> Self {
        Self { timeout, last_ok: now, beat_since: None, initial_access: false }
    }

    /// The initial file guard runs before the first scheduled renewal and
    /// can itself block on a share. Its completion must not clear a later beat.
    pub(crate) fn start_with_file_access(timeout: Duration, now: Duration) -> Self {
        let mut clock = Self::new(timeout, now);
        clock.beat_since = Some(now);
        clock.initial_access = true;
        clock
    }

    pub(crate) fn finish_file_access(&mut self) {
        if self.initial_access {
            self.end_beat();
        }
    }

    /// Begin a renewal after waiting `waited` for a planned `planned`.
    pub(crate) fn begin_beat(&mut self, now: Duration, waited: Duration, planned: Duration) {
        let late = waited.saturating_sub(planned);
        if late > WAIT_SLACK {
            self.last_ok = (self.last_ok + late).min(now);
        }
        self.initial_access = false;
        self.beat_since = Some(now);
    }

    pub(crate) fn renewed(&mut self, now: Duration) {
        self.last_ok = now;
    }

    pub(crate) fn end_beat(&mut self) {
        self.initial_access = false;
        self.beat_since = None;
    }

    /// Heartbeat thread: a renewal just failed. Has the lease run out?
    pub(crate) fn expired(&self, now: Duration) -> bool {
        now.saturating_sub(self.last_ok) >= self.timeout
    }

    /// UI thread: the renewal itself is stuck in a network call and cannot report. Waiting for half
    /// the timeout keeps a beat that only just started after a resume from being blamed.
    pub(crate) fn stuck(&self, now: Duration) -> bool {
        self.expired(now)
            && self.beat_since.is_some_and(|t| now.saturating_sub(t) >= self.timeout / 2)
    }

    /// When the UI thread should look again. An idle window gets no other frame while a beat hangs.
    pub(crate) fn next_check(&self, now: Duration) -> Duration {
        (self.last_ok + self.timeout).saturating_sub(now).max(Duration::from_secs(1))
    }
}

/// Peers may have taken over while no renewal succeeded for `since_ok` of real time.
pub(crate) fn may_have_successor(since_ok: Duration) -> bool {
    since_ok >= Duration::from_secs(crate::session_lock::STALE_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn short_outage_and_sleep_do_not_expire_the_lease() {
        let mut lease = LeaseClock::new(S(20), S(100));
        lease.begin_beat(S(105), S(5), S(5));
        assert!(!lease.expired(S(119)), "a 19 second outage must be survived");
        // Standby that the awake clock did count: the wait returned an hour late.
        let mut standby = LeaseClock::new(S(20), S(100));
        standby.begin_beat(S(3705), S(3605), S(5));
        assert!(!standby.expired(S(3706)), "the first failure after a resume must be retried");
        assert!(!standby.stuck(S(3706)));
        assert!(standby.expired(S(3726)), "but a share that stays away still ends the lease");
    }

    #[test]
    fn sustained_failure_and_stuck_renewal_expire_the_lease() {
        let mut lease = LeaseClock::new(S(20), S(0));
        lease.begin_beat(S(5), S(5), S(5));
        assert!(!lease.stuck(S(19)));
        assert!(lease.stuck(S(20)));
        lease.end_beat();
        assert!(!lease.stuck(S(30)), "between beats the heartbeat thread reports by itself");
        assert!(lease.expired(S(30)));
        lease.renewed(S(31));
        assert!(!lease.expired(S(50)));
        assert_eq!(lease.next_check(S(32)), S(19));
    }

    #[test]
    fn successor_is_possible_only_after_the_card_went_stale() {
        assert!(!may_have_successor(S(19)));
        assert!(may_have_successor(S(20)));
    }
}
