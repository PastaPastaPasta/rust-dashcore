//! The masternode list diffs a peer may ask for: one allowance for `getmnlistd` and `getqrinfo`.

/// `MAX_MNLIST_REQUEST_RATE_PER_SECOND`.
// Core: v24.1.0-rc.3 src/net_processing.cpp:221-225
pub const MAX_MNLIST_REQUEST_RATE_PER_SECOND: f64 = 0.1;
/// `MAX_MNLIST_REQUEST_TOKEN_BUCKET`: what a peer starts with and the most it can hold.
// Core: v24.1.0-rc.3 src/net_processing.cpp:226-228
pub const MAX_MNLIST_REQUEST_TOKEN_BUCKET: f64 = 100.0;

/// `m_mnlist_request_token_bucket`, counted in list diffs, and when it was last refilled. A large
/// `getqrinfo` may leave it below zero; the peer then waits until it holds a whole diff again.
// Core: v24.1.0-rc.3 src/net_processing.cpp:431-435
#[derive(Clone, Copy, Debug)]
pub struct MnListAllowance {
    diffs: f64,
    refilled_us: i64,
}

impl MnListAllowance {
    /// A full allowance for a peer created at `now_us`.
    pub fn new(now_us: i64) -> Self {
        Self {
            diffs: MAX_MNLIST_REQUEST_TOKEN_BUCKET,
            refilled_us: now_us,
        }
    }

    /// `ConsumeMNListRequestToken` for a peer without `noban`: refills up to `now_us`, then takes
    /// one diff. False, taking nothing, when less than one is left.
    // Core: v24.1.0-rc.3 src/net_processing.cpp:6566-6579
    pub fn take_one(&mut self, now_us: i64) -> bool {
        let elapsed_us = now_us.saturating_sub(self.refilled_us).max(0);
        let refill = elapsed_us as f64 / 1_000_000.0 * MAX_MNLIST_REQUEST_RATE_PER_SECOND;
        self.diffs = (self.diffs + refill).min(MAX_MNLIST_REQUEST_TOKEN_BUCKET);
        self.refilled_us = now_us;
        if self.diffs < 1.0 {
            return false;
        }
        self.diffs -= 1.0;
        true
    }

    /// Takes `diffs` more, below zero if need be.
    pub fn charge(&mut self, diffs: usize) {
        self.diffs -= diffs as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i64 = 1_000_000;

    fn taken(allowance: &mut MnListAllowance, now_us: i64) -> usize {
        std::iter::repeat_with(|| allowance.take_one(now_us)).take_while(|took| *took).count()
    }

    #[test]
    fn a_hundred_at_the_start_then_one_every_ten_seconds() {
        let start = 1_700_000_000 * SECOND;
        let mut allowance = MnListAllowance::new(start);
        assert_eq!(taken(&mut allowance, start), 100);
        assert_eq!(taken(&mut allowance, start + 9 * SECOND), 0);
        assert_eq!(taken(&mut allowance, start + 11 * SECOND), 1, "a refused request keeps it");
        assert_eq!(taken(&mut allowance, start + 100_000 * SECOND), 100, "never above the cap");
    }

    #[test]
    fn a_clock_that_goes_back_refills_nothing() {
        let start = 1_700_000_000 * SECOND;
        let mut allowance = MnListAllowance::new(start);
        assert_eq!(taken(&mut allowance, start), 100);
        assert_eq!(taken(&mut allowance, start - 500 * SECOND), 0);
        assert_eq!(taken(&mut allowance, start - 479 * SECOND), 2, "counted from the last request");
    }

    #[test]
    fn a_charge_may_overdraw_and_is_paid_back_first() {
        let mut allowance = MnListAllowance::new(0);
        assert_eq!(taken(&mut allowance, 0), 100);
        allowance.charge(6);
        assert_eq!(taken(&mut allowance, 69 * SECOND), 0);
        assert_eq!(taken(&mut allowance, 71 * SECOND), 1);
    }
}
