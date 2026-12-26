//! O(1) per-seat rate limiting and anti-scraping anomaly detection.
//!
//! Both structures are sharded (`DashMap`): a request touches exactly one
//! shard lock for a few nanoseconds, so there is no global contention.

use std::{collections::HashMap, sync::Mutex};

/// How far a request's time may lie behind the latest one a bucket saw and
/// still be a request that arrived late, not a clock stepped back. Requests
/// read the clock before they reach the bucket, so concurrent ones can
/// arrive a little out of order; a request slower than this is rare, and
/// costs at most this much refill.
pub const CLOCK_STEP_BACK_MS: u64 = 5_000;

#[derive(Default)]
struct RateState {
    buckets: HashMap<String, Bucket>,
    erased: HashMap<String, u64>,
}

/// Classic token bucket per key.
pub struct RateLimiter {
    state: Mutex<RateState>,
    capacity: f64,
    refill_per_ms: f64,
}

#[derive(Clone, Copy)]
struct Bucket {
    tokens: f64,
    last_ms: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct RateConfig {
    pub burst: u32,
    pub per_second: f64,
}

impl Default for RateConfig {
    fn default() -> Self {
        Self {
            burst: 60,
            per_second: 20.0,
        }
    }
}

impl RateConfig {
    /// The default budget of an owner-made test seat (`test_seat` claim, used
    /// by benchmarks): much smaller than a customer's. A test seat must pass
    /// this bucket as well as the normal one.
    pub const TEST_SEAT: RateConfig = RateConfig {
        burst: 30,
        per_second: 5.0,
    };

    /// `POST /v1/workflows/continue`, per seat. A computer that starts again
    /// goes on with each of its runs once: twenty at once, then one every ten
    /// seconds.
    pub const CONTINUE: RateConfig = RateConfig {
        burst: 20,
        per_second: 0.1,
    };
}

impl RateLimiter {
    pub fn new(cfg: RateConfig) -> Self {
        Self {
            state: Mutex::new(RateState::default()),
            capacity: cfg.burst.max(1) as f64,
            refill_per_ms: cfg.per_second.max(0.001) / 1000.0,
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, RateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Consume one token or return the milliseconds until one is available.
    /// Does not insert a bucket for an erased seat during its grace window.
    pub fn check(&self, key: &str, now_ms: u64) -> Result<(), u64> {
        let mut st = self.lock_state();
        if let Some(&until_ms) = st.erased.get(key) {
            if now_ms < until_ms {
                return Ok(());
            }
            st.erased.remove(key);
        }
        let b = st.buckets.entry(key.to_owned()).or_insert(Bucket {
            tokens: self.capacity,
            last_ms: now_ms,
        });
        let elapsed = now_ms.saturating_sub(b.last_ms) as f64;
        b.tokens = (b.tokens + elapsed * self.refill_per_ms).min(self.capacity);
        if b.last_ms.saturating_sub(now_ms) > CLOCK_STEP_BACK_MS {
            b.last_ms = now_ms;
        } else {
            b.last_ms = b.last_ms.max(now_ms);
        }
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            let wait = ((1.0 - b.tokens) / self.refill_per_ms).ceil() as u64;
            Err(wait.max(1))
        }
    }

    /// Give back the token a request took (never above the capacity).
    pub fn refund(&self, key: &str) {
        let mut st = self.lock_state();
        if let Some(b) = st.buckets.get_mut(key) {
            b.tokens = (b.tokens + 1.0).min(self.capacity);
        }
    }

    /// Forget a key's bucket (seat erasure).
    pub fn forget(&self, key: &str) {
        self.lock_state().buckets.remove(key);
    }

    /// Forget a key's bucket and block repopulation until `until_ms`.
    pub fn forget_until(&self, key: &str, until_ms: u64) {
        let mut st = self.lock_state();
        st.buckets.remove(key);
        st.erased.insert(key.to_owned(), until_ms);
    }

    /// Drop buckets that are full again (idle keys).
    pub fn purge_idle(&self, now_ms: u64) {
        let cap = self.capacity;
        let rate = self.refill_per_ms;
        let mut st = self.lock_state();
        st.buckets
            .retain(|_, b| b.tokens + now_ms.saturating_sub(b.last_ms) as f64 * rate < cap);
        st.erased.retain(|_, until| *until > now_ms);
    }

    pub fn len(&self) -> usize {
        self.lock_state().buckets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock_state().buckets.is_empty()
    }

    pub fn erased_len(&self) -> usize {
        self.lock_state().erased.len()
    }
}

/// Behaviour signals that indicate scraping or probing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// A new run was started (dummy-run harvesting of stage-one briefs).
    RunStarted,
    /// A run token failed to authenticate (forgery / fuzzing).
    InvalidToken,
    /// Stale, out-of-order or conflicting receipts (graph probing).
    OutOfOrder,
    /// Seat authenticated but device proof failed.
    AuthFailure,
}

const SIGNALS: usize = 4;

impl Signal {
    fn idx(self) -> usize {
        match self {
            Signal::RunStarted => 0,
            Signal::InvalidToken => 1,
            Signal::OutOfOrder => 2,
            Signal::AuthFailure => 3,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct AnomalyConfig {
    pub window_ms: u64,
    pub max_run_starts: u32,
    pub max_invalid_tokens: u32,
    pub max_out_of_order: u32,
    pub max_auth_failures: u32,
    pub block_ms: u64,
}

impl Default for AnomalyConfig {
    fn default() -> Self {
        Self {
            window_ms: 60_000,
            max_run_starts: 30,
            max_invalid_tokens: 10,
            max_out_of_order: 15,
            max_auth_failures: 10,
            block_ms: 120_000,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SeatWindow {
    window_start: u64,
    prev: [u32; SIGNALS],
    curr: [u32; SIGNALS],
    blocked_until: u64,
}

#[derive(Default)]
struct AnomalyState {
    seats: HashMap<String, SeatWindow>,
    erased: HashMap<String, u64>,
}

/// Sliding-window (two-bucket interpolation) counters per seat.
pub struct AnomalyDetector {
    cfg: AnomalyConfig,
    state: Mutex<AnomalyState>,
}

impl AnomalyDetector {
    pub fn new(cfg: AnomalyConfig) -> Self {
        Self {
            cfg,
            state: Mutex::new(AnomalyState::default()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, AnomalyState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn limit(&self, s: Signal) -> u32 {
        match s {
            Signal::RunStarted => self.cfg.max_run_starts,
            Signal::InvalidToken => self.cfg.max_invalid_tokens,
            Signal::OutOfOrder => self.cfg.max_out_of_order,
            Signal::AuthFailure => self.cfg.max_auth_failures,
        }
    }

    fn roll(w: &mut SeatWindow, window: u64, now: u64) {
        // A clock stepped back by more than a window starts the history
        // again: a window kept in the future would not roll until the clock
        // caught up, and every signal of that time would count against it.
        // A time just before the window began is a request that read the
        // clock early (it may have waited on a cell); it counts in the
        // window as it is, so a stale request never wipes the history.
        if now.saturating_add(window) < w.window_start {
            w.prev = [0; SIGNALS];
            w.curr = [0; SIGNALS];
            w.window_start = now;
        }
        let elapsed = now.saturating_sub(w.window_start);
        if elapsed >= 2 * window {
            w.prev = [0; SIGNALS];
            w.curr = [0; SIGNALS];
            w.window_start = now;
        } else if elapsed >= window {
            w.prev = w.curr;
            w.curr = [0; SIGNALS];
            w.window_start += window;
        }
    }

    /// Fails with retry-after if the seat is currently blocked.
    pub fn check(&self, seat: &str, now_ms: u64) -> Result<(), u64> {
        let mut st = self.lock_state();
        if let Some(&until_ms) = st.erased.get(seat) {
            if now_ms < until_ms {
                return Ok(());
            }
            st.erased.remove(seat);
        }
        match st.seats.get_mut(seat) {
            Some(w) if w.blocked_until > now_ms => Err(Self::clamp_block(
                w,
                now_ms,
                self.cfg.block_ms,
                self.cfg.window_ms.max(1),
            )),
            _ => Ok(()),
        }
    }

    /// The milliseconds left of a block. A clock stepped back by more than a
    /// window would stretch it by the step, so it then lasts one block from
    /// now; a time just before the block began (a request that read the
    /// clock early) meets the block as it is.
    fn clamp_block(w: &mut SeatWindow, now_ms: u64, block_ms: u64, window_ms: u64) -> u64 {
        let began = w.blocked_until.saturating_sub(block_ms);
        if began > now_ms.saturating_add(window_ms) {
            w.blocked_until = now_ms.saturating_add(block_ms);
        }
        w.blocked_until - now_ms
    }

    /// Record a signal; blocks the seat once its sliding-window rate exceeds
    /// the configured maximum. Does nothing for an erased seat during its
    /// grace window.
    pub fn record(&self, seat: &str, signal: Signal, now_ms: u64) -> Result<(), u64> {
        let window = self.cfg.window_ms.max(1);
        let mut st = self.lock_state();
        if let Some(&until_ms) = st.erased.get(seat) {
            if now_ms < until_ms {
                return Ok(());
            }
            st.erased.remove(seat);
        }
        let w = st.seats.entry(seat.to_owned()).or_insert(SeatWindow {
            window_start: now_ms,
            ..Default::default()
        });
        if w.blocked_until > now_ms {
            return Err(Self::clamp_block(w, now_ms, self.cfg.block_ms, window));
        }
        Self::roll(w, window, now_ms);
        let i = signal.idx();
        w.curr[i] = w.curr[i].saturating_add(1);
        let into = now_ms.saturating_sub(w.window_start) as f64 / window as f64;
        let estimate = w.prev[i] as f64 * (1.0 - into).max(0.0) + w.curr[i] as f64;
        if estimate > self.limit(signal) as f64 {
            w.blocked_until = now_ms + self.cfg.block_ms;
            tracing::warn!(signal = ?signal, "anomaly threshold exceeded; seat temporarily blocked");
            return Err(self.cfg.block_ms);
        }
        Ok(())
    }

    /// Forget a seat's counters and block (seat erasure).
    pub fn forget(&self, seat: &str) {
        self.lock_state().seats.remove(seat);
    }

    /// Forget a seat's counters and block repopulation until `until_ms`.
    pub fn forget_until(&self, seat: &str, until_ms: u64) {
        let mut st = self.lock_state();
        st.seats.remove(seat);
        st.erased.insert(seat.to_owned(), until_ms);
    }

    pub fn len(&self) -> usize {
        self.lock_state().seats.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock_state().seats.is_empty()
    }

    pub fn erased_len(&self) -> usize {
        self.lock_state().erased.len()
    }

    pub fn purge_idle(&self, now_ms: u64) {
        let window = self.cfg.window_ms;
        let mut st = self.lock_state();
        st.seats.retain(|_, w| {
            w.blocked_until > now_ms || now_ms.saturating_sub(w.window_start) < 2 * window
        });
        st.erased.retain(|_, until| *until > now_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_allows_burst_then_limits_then_refills() {
        let rl = RateLimiter::new(RateConfig {
            burst: 3,
            per_second: 1.0,
        });
        for _ in 0..3 {
            assert!(rl.check("s", 0).is_ok());
        }
        let wait = rl.check("s", 0).expect_err("limited");
        assert!((1..=1000).contains(&wait));
        assert!(rl.check("other", 0).is_ok(), "keys are independent");
        assert!(rl.check("s", 1000).is_ok(), "refilled");
    }

    #[test]
    fn anomaly_blocks_dummy_run_floods() {
        let ad = AnomalyDetector::new(AnomalyConfig {
            max_run_starts: 5,
            ..Default::default()
        });
        for i in 0..5 {
            assert!(ad.record("s", Signal::RunStarted, i).is_ok());
        }
        assert!(ad.record("s", Signal::RunStarted, 10).is_err());
        assert!(ad.check("s", 11).is_err());
        assert!(ad.check("s", 10 + 120_001).is_ok(), "block expires");
        assert!(ad.check("t", 11).is_ok());
    }

    #[test]
    fn sliding_window_decays() {
        let ad = AnomalyDetector::new(AnomalyConfig {
            max_invalid_tokens: 4,
            ..Default::default()
        });
        for i in 0..4 {
            assert!(ad.record("s", Signal::InvalidToken, i).is_ok());
        }
        // Two windows later the history is gone.
        assert!(ad.record("s", Signal::InvalidToken, 130_000).is_ok());
    }

    const DAY_MS: u64 = 24 * 3_600_000;

    /// The gateway's clock jumps a day ahead and is then set back: the
    /// bucket refills from the corrected time on, not only once the clock
    /// has caught up with the day it saw.
    #[test]
    fn a_clock_set_back_still_refills_the_bucket() {
        let rl = RateLimiter::new(RateConfig {
            burst: 2,
            per_second: 1.0,
        });
        let now = 10 * DAY_MS;
        assert!(rl.check("s", now + DAY_MS).is_ok());
        assert!(rl.check("s", now + DAY_MS).is_ok());
        assert!(rl.check("s", now).is_err(), "no refill for a step back");
        assert!(rl.check("s", now + 1_000).is_ok(), "refilled a second on");
        assert!(rl.check("s", now + 1_000).is_err());
        assert!(rl.check("s", now + 3_000).is_ok());
    }

    /// A block set before the clock is set back lasts one block, and the
    /// window starts again at the corrected time.
    #[test]
    fn a_clock_set_back_never_stretches_a_block_or_freezes_the_window() {
        let cfg = AnomalyConfig {
            max_run_starts: 2,
            ..Default::default()
        };
        let ad = AnomalyDetector::new(cfg);
        let ahead = 11 * DAY_MS;
        for _ in 0..2 {
            assert!(ad.record("s", Signal::RunStarted, ahead).is_ok());
        }
        assert!(ad.record("s", Signal::RunStarted, ahead).is_err());
        let back = ahead - DAY_MS;
        let left = ad.check("s", back).expect_err("still blocked");
        assert!(left <= cfg.block_ms, "{left}");
        assert!(ad.check("s", back + cfg.block_ms).is_ok(), "one block");
        // The history starts again at the corrected time: two more starts
        // are allowed, and a third is not.
        let later = back + cfg.block_ms;
        for _ in 0..2 {
            assert!(ad.record("s", Signal::RunStarted, later).is_ok());
        }
        assert!(ad.record("s", Signal::RunStarted, later).is_err());

        // Without a block: the window rolls from the corrected time, so its
        // signals decay a window on, not a day on.
        let ad = AnomalyDetector::new(cfg);
        let back = ahead - DAY_MS;
        assert!(ad.record("t", Signal::RunStarted, ahead).is_ok());
        assert!(ad.record("t", Signal::RunStarted, back).is_ok());
        assert!(ad.record("t", Signal::RunStarted, back).is_ok());
        let on = back + 2 * cfg.window_ms;
        assert!(ad.record("t", Signal::RunStarted, on).is_ok());
        assert!(ad.record("t", Signal::RunStarted, on).is_ok());
    }

    /// Two requests of one seat can reach the bucket out of order (each read
    /// the clock before it got here): the later time, then the earlier one.
    /// That is no step back, and no interval is credited twice.
    #[test]
    fn requests_out_of_order_never_refill_twice() {
        let rl = RateLimiter::new(RateConfig {
            burst: 1,
            per_second: 1_000.0,
        });
        assert!(rl.check("s", 0).is_ok());
        assert!(rl.check("s", 1_001).is_ok(), "refilled");
        assert!(rl.check("s", 1_000).is_err(), "empty");
        assert!(rl.check("s", 1_001).is_err(), "1000..1001 credited once");
        assert!(rl.check("s", 1_002).is_ok());
        // Out of order by just under the tolerance: still no step back.
        let late = 1_002 + CLOCK_STEP_BACK_MS;
        assert!(rl.check("s", late).is_ok());
        assert!(rl.check("s", late - CLOCK_STEP_BACK_MS + 1).is_err());
        assert!(rl.check("s", late).is_err(), "nothing credited twice");
    }

    /// A signal recorded with a time read a little before the window began
    /// (a slow request that read the clock early) keeps the history, and a
    /// block it meets keeps its full length.
    #[test]
    fn a_slightly_stale_time_keeps_the_history_and_the_block() {
        let cfg = AnomalyConfig {
            max_run_starts: 2,
            ..Default::default()
        };
        let ad = AnomalyDetector::new(cfg);
        let start = 10 * DAY_MS;
        assert!(ad.record("s", Signal::RunStarted, start).is_ok());
        assert!(ad.record("s", Signal::RunStarted, start).is_ok());
        assert!(
            ad.record("s", Signal::RunStarted, start - 5).is_err(),
            "the two starts still count"
        );
        assert_eq!(ad.check("s", start - 5), Err(cfg.block_ms));
        // An even staler read meets the block as it is, unclamped.
        assert_eq!(ad.check("s", start - 15), Err(cfg.block_ms + 10));
        // Across a window boundary: a stale signal never makes the sliding
        // window a fixed one.
        let ad = AnomalyDetector::new(cfg);
        assert!(ad.record("t", Signal::RunStarted, start).is_ok());
        let next = start + cfg.window_ms;
        assert!(ad.record("t", Signal::RunStarted, next).is_ok());
        assert!(
            ad.record("t", Signal::RunStarted, next - 3).is_err(),
            "the starts of the window before still weigh"
        );
    }

    /// `purge_idle` forgets a bucket once it is full again, at the corrected
    /// time too.
    #[test]
    fn a_clock_set_back_still_purges_idle_buckets() {
        let rl = RateLimiter::new(RateConfig {
            burst: 1,
            per_second: 1.0,
        });
        assert!(rl.check("s", 2 * DAY_MS).is_ok());
        assert!(rl.check("s", DAY_MS).is_err());
        rl.purge_idle(DAY_MS + 2_000);
        assert!(rl.is_empty());
    }
}
