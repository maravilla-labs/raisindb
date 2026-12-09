//! How long a caller that waits for a job sleeps between looks at it.
//!
//! A flat 100 ms made every wait cost up to 100 ms more than the job itself: a function that answers in 10 ms took
//! 100 ms to come back. Short at first, longer as the job proves slow, so a quick job is noticed quickly and a slow one
//! is not hammered.

use std::time::Duration;

/// The sleep after the `attempt`-th look (0 for the first), in milliseconds: 2, 3, 5, 8, 13, 21, 34, 55, then 100.
pub fn poll_delay(attempt: u32) -> Duration {
    const STEPS_MS: [u64; 8] = [2, 3, 5, 8, 13, 21, 34, 55];
    Duration::from_millis(STEPS_MS.get(attempt as usize).copied().unwrap_or(100))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_short_and_settles_at_the_old_interval() {
        assert_eq!(poll_delay(0), Duration::from_millis(2));
        assert!(poll_delay(3) < poll_delay(5));
        assert_eq!(poll_delay(8), Duration::from_millis(100));
        assert_eq!(poll_delay(u32::MAX), Duration::from_millis(100));
        // the first second holds a dozen looks or more, not ten
        let mut elapsed = Duration::ZERO;
        let mut looks = 0;
        while elapsed < Duration::from_secs(1) {
            elapsed += poll_delay(looks);
            looks += 1;
        }
        assert!(looks >= 12, "{looks} looks");
    }
}
