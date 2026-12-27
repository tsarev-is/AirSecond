//! Lowers the bitrate while the network cannot carry it.

use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(2);
/// After a change, the effect has to show before the next one.
const SETTLE: Duration = Duration::from_secs(5);
const CLEAN: Duration = Duration::from_secs(15);
/// Sending normally takes much less than this.
const BLOCKED: Duration = Duration::from_millis(10);
/// How long after a wait skipped pictures still turn up, behind those that were
/// queued already. Others are due to a slow encoder, which fewer bits do not help.
const AFTERMATH: Duration = Duration::from_millis(300);
/// Percent of skipped pictures that counts as trouble. Single stalls pass.
const TROUBLE: u64 = 5;
const MEGABIT: u32 = 1_000_000;

pub struct Governor {
    limit: u32,
    current: u32,
    window: Instant,
    shown: u64,
    missing: u64,
    bad: u32,
    changed: Instant,
    blocked: Option<Instant>,
    /// Start of the time without any skipped picture.
    clean: Instant,
}

impl Governor {
    pub fn new(limit: u32, now: Instant) -> Self {
        Self {
            limit,
            current: limit,
            window: now,
            shown: 0,
            missing: 0,
            bad: 0,
            changed: now,
            blocked: None,
            clean: now,
        }
    }

    #[cfg(test)]
    fn current(&self) -> u32 {
        self.current
    }

    /// Below this, pictures look worse than skipped ones do.
    fn floor(&self) -> u32 {
        self.limit * 2 / 5
    }

    /// Counts a picture, the ones skipped before it and the time it took to send.
    /// Returns the new bitrate if it changes.
    pub fn count(&mut self, missing: u32, sending: Duration, now: Instant) -> Option<u32> {
        let recent = self.blocked.is_some_and(|last| now.duration_since(last) < AFTERMATH + sending);
        let missing = if recent { missing } else { 0 };
        if sending >= BLOCKED {
            self.blocked = Some(now);
        }
        self.shown += 1;
        self.missing += u64::from(missing);
        if missing > 0 {
            self.clean = now;
        }
        if now.duration_since(self.window) < WINDOW {
            return None;
        }
        let trouble = self.missing * 100 > (self.shown + self.missing) * TROUBLE;
        self.bad = if trouble { self.bad + 1 } else { 0 };
        (self.window, self.shown, self.missing) = (now, 0, 0);

        let settled = now.duration_since(self.changed) >= SETTLE;
        let next = if self.bad >= 2 && settled {
            (self.current / 5 * 4).max(self.floor())
        } else if now.duration_since(self.clean) >= CLEAN && now.duration_since(self.changed) >= CLEAN {
            (self.current + MEGABIT).min(self.limit)
        } else {
            return None;
        };
        if next == self.current {
            return None;
        }
        (self.current, self.changed, self.bad) = (next, now, 0);
        Some(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds seconds of 60 pictures, of which some are skipped after a wait.
    fn feed(governor: &mut Governor, now: &mut Instant, seconds: u32, missing: u32) {
        feed_with(governor, now, seconds, missing, Duration::from_millis(200));
    }

    fn feed_with(governor: &mut Governor, now: &mut Instant, seconds: u32, missing: u32, wait: Duration) {
        for _ in 0..seconds {
            for picture in 0..60 - missing {
                *now += Duration::from_secs(1) / (60 - missing);
                let sending = if picture == 0 && missing > 0 { wait } else { Duration::ZERO };
                governor.count(if picture == 5 { missing } else { 0 }, sending, *now);
            }
        }
    }

    #[test]
    fn a_slow_encoder_is_not_the_networks_fault() {
        let mut now = Instant::now();
        let mut governor = Governor::new(25_000_000, now);
        feed_with(&mut governor, &mut now, 60, 15, Duration::ZERO);
        assert_eq!(governor.current(), 25_000_000);
    }

    #[test]
    fn lasting_trouble_lowers_the_bitrate_to_a_floor() {
        let mut now = Instant::now();
        let mut governor = Governor::new(25_000_000, now);
        feed(&mut governor, &mut now, 7, 15);
        assert_eq!(governor.current(), 20_000_000);
        feed(&mut governor, &mut now, 120, 15);
        assert_eq!(governor.current(), 10_000_000);
    }

    #[test]
    fn a_single_stall_changes_nothing() {
        let mut now = Instant::now();
        let mut governor = Governor::new(25_000_000, now);
        feed(&mut governor, &mut now, 10, 0);
        feed(&mut governor, &mut now, 1, 30);
        feed(&mut governor, &mut now, 20, 0);
        assert_eq!(governor.current(), 25_000_000);
    }

    #[test]
    fn it_recovers_slowly_up_to_the_limit() {
        let mut now = Instant::now();
        let mut governor = Governor::new(25_000_000, now);
        feed(&mut governor, &mut now, 7, 15);
        feed(&mut governor, &mut now, 14, 0);
        assert_eq!(governor.current(), 20_000_000);
        feed(&mut governor, &mut now, 6, 0);
        assert_eq!(governor.current(), 21_000_000);
        feed(&mut governor, &mut now, 200, 0);
        assert_eq!(governor.current(), 25_000_000);
    }
}
