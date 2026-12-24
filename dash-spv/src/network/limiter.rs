//! Sizes the bytes in flight from throughput, per peer and over the link.

use std::collections::VecDeque;
use std::time::Duration;

use crate::network::limits::MIN_CAP_BYTES;

/// How often the flow controller re-measures rates and re-sizes the byte caps.
pub(super) const FLOW_TICK: Duration = Duration::from_millis(250);

/// Weight of a new tick in the rate and in-flight averages (~1 s horizon).
const FLOW_EMA_ALPHA: f64 = 0.25;

/// Ticks of round-trip samples the base round trip is the minimum of (30 s).
const BASE_RTT_TICKS: u64 = 120;

/// Shortest period between adjustments, in ticks; otherwise two round trips.
const MIN_PERIOD_TICKS: u32 = 4;

/// Linear probe per second, per peer: linear in time, not per adjustment, so a far
/// peer (adjusted once per two long round trips) ramps as fast as a near one.
pub(super) const CAP_STEP_BYTES_PER_SEC: f64 = 512.0 * 1024.0;

/// Added in-flight must buy at least this share of a proportional rate gain, or the
/// path is full and the addition only queued.
const MIN_ELASTICITY: f64 = 0.3;

/// In-flight growth below this is noise, not an experiment to judge.
const MIN_GROWTH: f64 = 0.05;

/// Queue at the bottleneck, as a fraction of the bandwidth-delay product, above which
/// the cap is cut by the excess (TCP Vegas' beta) whatever the rate did.
const QUEUE_HIGH: f64 = 1.0;

/// Queue floor in bytes: responses are lumpy (a filter batch can be 1 MB), so a small
/// bandwidth-delay product must still absorb a couple.
const QUEUE_FLOOR_BYTES: f64 = 1024.0 * 1024.0;

/// Ticks a peer must have been bandwidth bound before its rate is compared, and the
/// span its serving rate is averaged over, so a momentary dip never condemns it.
pub(super) const SERVING_SAMPLE_TICKS: u32 = 120;

/// A peer serving below this fraction of the best connected peer's rate is slow.
pub(super) const SLOW_RATE_FRACTION: f64 = 0.25;

/// Unblocked ticks after a wait before the limiter's rate is sampled again: the smallest n
/// with (1 - [`FLOW_EMA_ALPHA`])^n below 5%, so the waited ticks no longer weigh on it.
const REFILL_TICKS: u32 = 11;

/// Sizes a byte cap from throughput alone. Grows it linearly while each addition of
/// in-flight bytes still buys proportionally more bytes/s; once the rate stops
/// following, scales it back by how much of the addition did not pay. As a guard,
/// by Little's law the round trip is `in_flight / rate` and its 30 s minimum the
/// path's base, so `in_flight - rate · base_rtt` is what sits queued (TCP Vegas):
/// more than a bandwidth-delay product of it cuts the cap by the excess.
pub(super) struct ByteLimiter {
    pub(super) cap: f64,
    pub(super) min_cap: f64,
    /// Bytes/s and bytes in flight, averaged over ticks.
    pub(super) rate: f64,
    in_flight: f64,
    last_bytes: u64,
    /// Monotonic window of (tick, round trip) giving the minimum over the last
    /// [`BASE_RTT_TICKS`].
    rtts: VecDeque<(u64, f64)>,
    ticks: u64,
    pub(super) base_rtt: f64,
    /// Rate and in-flight at the last adjustment, to judge what it bought.
    prev_rate: f64,
    prev_in_flight: f64,
    since_adjust: u32,
    /// Whether the cap was ever cut: until then it is still ramping, and the rate it
    /// allows says nothing about the peer.
    found_ceiling: bool,
}

impl ByteLimiter {
    pub(super) fn new(cap: u64, last_bytes: u64) -> Self {
        Self {
            cap: cap as f64,
            min_cap: cap as f64,
            rate: 0.0,
            in_flight: 0.0,
            last_bytes,
            rtts: VecDeque::new(),
            ticks: 0,
            base_rtt: 0.0,
            prev_rate: 0.0,
            prev_in_flight: 0.0,
            since_adjust: 0,
            found_ceiling: false,
        }
    }

    pub(super) fn rtt(&self) -> f64 {
        self.in_flight / self.rate.max(1.0)
    }

    /// One tick with the cumulative bytes received and the bytes in flight now;
    /// `step` is the linear growth per second.
    pub(super) fn tick(&mut self, bytes: u64, in_flight: u64, step: f64) -> u64 {
        let tick_s = FLOW_TICK.as_secs_f64();
        let got = bytes.saturating_sub(self.last_bytes) as f64;
        self.last_bytes = bytes;
        self.rate += FLOW_EMA_ALPHA * (got / tick_s - self.rate);
        self.in_flight += FLOW_EMA_ALPHA * (in_flight as f64 - self.in_flight);
        self.ticks += 1;

        // Nothing asked or nothing arriving says nothing about the path.
        if in_flight == 0 || self.rate < 1.0 || self.in_flight < 1.0 {
            return self.cap as u64;
        }
        let rtt = self.rtt();
        while self.rtts.back().is_some_and(|&(_, r)| r >= rtt) {
            self.rtts.pop_back();
        }
        self.rtts.push_back((self.ticks, rtt));
        while self.rtts.front().is_some_and(|&(t, _)| t + BASE_RTT_TICKS < self.ticks) {
            self.rtts.pop_front();
        }
        self.base_rtt = self.rtts.front().map_or(rtt, |&(_, r)| r);

        // One adjustment per two round trips, so each judges the last one's effect.
        self.since_adjust += 1;
        let period = ((2.0 * rtt / tick_s).ceil() as u32).max(MIN_PERIOD_TICKS);
        if self.since_adjust < period {
            return self.cap as u64;
        }
        let step = step * self.since_adjust as f64 * tick_s;
        self.since_adjust = 0;
        let (prev_rate, prev_in_flight) = (self.prev_rate, self.prev_in_flight);
        self.prev_rate = self.rate;
        self.prev_in_flight = self.in_flight;

        let bdp = self.rate * self.base_rtt;
        let queued = self.in_flight - bdp;
        let high = (bdp * QUEUE_HIGH).max(QUEUE_FLOOR_BYTES);
        let growth = if prev_in_flight > 0.0 {
            self.in_flight / prev_in_flight - 1.0
        } else {
            0.0
        };
        let gain = if prev_rate > 0.0 {
            self.rate / prev_rate - 1.0
        } else {
            0.0
        };
        // Growth needs the cap to be what limits us; an under-used cap proves nothing.
        let limited = in_flight as f64 + step >= self.cap;
        if queued > high {
            self.cap -= queued - high;
            self.found_ceiling = true;
        } else if growth > MIN_GROWTH && gain < growth * MIN_ELASTICITY {
            self.cap *= (1.0 + gain.max(0.0)) / (1.0 + growth);
            self.found_ceiling = true;
        } else if limited {
            self.cap += step;
        }
        self.cap = self.cap.max(self.min_cap);
        self.cap as u64
    }
}

/// A peer's limiter plus how fast it serves while bandwidth bound, for eviction.
pub(super) struct PeerFlow {
    pub(super) limiter: ByteLimiter,
    serving_rate: f64,
    pub(super) serving_ticks: u32,
    /// Unblocked ticks since the reader last waited, saturated at [`REFILL_TICKS`].
    unblocked: u32,
}

impl PeerFlow {
    pub(super) fn new(bytes: u64) -> Self {
        Self {
            limiter: ByteLimiter::new(MIN_CAP_BYTES, bytes),
            serving_rate: 0.0,
            serving_ticks: 0,
            unblocked: REFILL_TICKS,
        }
    }

    /// One tick with the peer's cumulative bytes received, its bytes in flight now,
    /// whether the client's own cap holds back work and whether the peer's reader waited
    /// for queue space. Returns its new cap.
    pub(super) fn tick(
        &mut self,
        bytes: u64,
        in_flight: u64,
        link_full: bool,
        blocked: bool,
    ) -> u64 {
        // The router sends a peer work until it reaches its cap or the link cap binds.
        // Short of both, its rate shows how much it was asked for, not its bandwidth.
        // PLAN-r3 §2.5.6: blocked time is excluded from the measured rate, including the
        // limiter's average over it until it refills (DEC-2237).
        self.unblocked = if blocked {
            0
        } else {
            (self.unblocked + 1).min(REFILL_TICKS)
        };
        let bound = self.unblocked >= REFILL_TICKS
            && in_flight > 0
            && (in_flight >= self.limiter.cap as u64 || link_full);
        let cap = self.limiter.tick(bytes, in_flight, CAP_STEP_BYTES_PER_SEC);
        if bound {
            self.serving_ticks += 1;
            let alpha = 1.0 / self.serving_ticks.min(SERVING_SAMPLE_TICKS) as f64;
            self.serving_rate += alpha * (self.limiter.rate - self.serving_rate);
        }
        cap
    }

    /// Returns the peer's serving rate in bytes/s, 0 until measured.
    pub(super) fn serving_rate(&self) -> u64 {
        let measured = self.limiter.found_ceiling && self.serving_ticks >= SERVING_SAMPLE_TICKS;
        if measured {
            self.serving_rate as u64
        } else {
            0
        }
    }
}
