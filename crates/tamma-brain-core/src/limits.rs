//! O(1) per-seat rate limiting and anti-scraping anomaly detection.
//!
//! Both structures are sharded (`DashMap`): a request touches exactly one
//! shard lock for a few nanoseconds, so there is no global contention.

use dashmap::DashMap;

/// How far a request's time may lie behind the latest one a bucket saw and
/// still be a request that arrived late, not a clock stepped back. Requests
/// read the clock before they reach the bucket, so concurrent ones can
/// arrive a little out of order; a request slower than this is rare, and
/// costs at most this much refill.
pub const CLOCK_STEP_BACK_MS: u64 = 5_000;

/// Classic token bucket per key.
pub struct RateLimiter {
    buckets: DashMap<String, Bucket>,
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
            buckets: DashMap::new(),
            capacity: cfg.burst.max(1) as f64,
            refill_per_ms: cfg.per_second.max(0.001) / 1000.0,
        }
    }

    /// Consume one token or return the milliseconds until one is available.
    pub fn check(&self, key: &str, now_ms: u64) -> Result<(), u64> {
        let mut b = self.buckets.entry(key.to_owned()).or_insert(Bucket {
            tokens: self.capacity,
            last_ms: now_ms,
        });
        let elapsed = now_ms.saturating_sub(b.last_ms) as f64;
        b.tokens = (b.tokens + elapsed * self.refill_per_ms).min(self.capacity);
        // Requests of one seat can arrive a little out of order (each read
        // the clock before it got here): the later time is kept, so no
        // interval is credited twice. A clock stepped back further than
        // that refills nothing, and the bucket refills from the new time on:
        // kept at the old (later) time, it would not refill at all until the
        // clock caught up with it, hours or days later.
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
        if let Some(mut b) = self.buckets.get_mut(key) {
            b.tokens = (b.tokens + 1.0).min(self.capacity);
        }
    }

    /// Forget a key's bucket (seat erasure).
    pub fn forget(&self, key: &str) {
        self.buckets.remove(key);
    }

    /// Drop buckets that are full again (idle keys).
    pub fn purge_idle(&self, now_ms: u64) {
        let cap = self.capacity;
        let rate = self.refill_per_ms;
        self.buckets
            .retain(|_, b| b.tokens + now_ms.saturating_sub(b.last_ms) as f64 * rate < cap);
    }

    pub fn len(&self) -> usize {
        self.buckets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty()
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

#[derive(Clone, Default)]
struct SeatWindow {
    window_start: u64,
    prev: [u32; SIGNALS],
    curr: [u32; SIGNALS],
    /// The runs counted by [`AnomalyDetector::record_run`] in the two.
    prev_runs: Vec<String>,
    curr_runs: Vec<String>,
    blocked_until: u64,
}

/// Sliding-window (two-bucket interpolation) counters per seat.
pub struct AnomalyDetector {
    cfg: AnomalyConfig,
    seats: DashMap<String, SeatWindow>,
}

impl AnomalyDetector {
    pub fn new(cfg: AnomalyConfig) -> Self {
        Self {
            cfg,
            seats: DashMap::new(),
        }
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
            w.prev_runs.clear();
            w.curr_runs.clear();
            w.window_start = now;
        }
        let elapsed = now.saturating_sub(w.window_start);
        if elapsed >= 2 * window {
            w.prev = [0; SIGNALS];
            w.curr = [0; SIGNALS];
            w.prev_runs.clear();
            w.curr_runs.clear();
            w.window_start = now;
        } else if elapsed >= window {
            w.prev = w.curr;
            w.curr = [0; SIGNALS];
            w.prev_runs = std::mem::take(&mut w.curr_runs);
            w.window_start += window;
        }
    }

    /// Fails with retry-after if the seat is currently blocked.
    pub fn check(&self, seat: &str, now_ms: u64) -> Result<(), u64> {
        match self.seats.get_mut(seat) {
            Some(mut w) if w.blocked_until > now_ms => Err(Self::clamp_block(
                &mut w,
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
    /// the configured maximum.
    pub fn record(&self, seat: &str, signal: Signal, now_ms: u64) -> Result<(), u64> {
        self.count(seat, signal, None, now_ms)
    }

    /// [`Signal::RunStarted`] for the run `run_id`, which counts at most once
    /// in the window, however many requests began it at the same time.
    pub fn record_run(&self, seat: &str, run_id: &str, now_ms: u64) -> Result<(), u64> {
        self.count(seat, Signal::RunStarted, Some(run_id), now_ms)
    }

    fn count(
        &self,
        seat: &str,
        signal: Signal,
        run_id: Option<&str>,
        now_ms: u64,
    ) -> Result<(), u64> {
        let window = self.cfg.window_ms.max(1);
        let mut w = self.seats.entry(seat.to_owned()).or_insert(SeatWindow {
            window_start: now_ms,
            ..Default::default()
        });
        if w.blocked_until > now_ms {
            return Err(Self::clamp_block(&mut w, now_ms, self.cfg.block_ms, window));
        }
        Self::roll(&mut w, window, now_ms);
        if let Some(id) = run_id {
            if w.prev_runs.iter().chain(&w.curr_runs).any(|r| r == id) {
                return Ok(());
            }
            w.curr_runs.push(id.to_owned());
        }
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
        self.seats.remove(seat);
    }

    pub fn purge_idle(&self, now_ms: u64) {
        let window = self.cfg.window_ms;
        self.seats.retain(|_, w| {
            w.blocked_until > now_ms || now_ms.saturating_sub(w.window_start) < 2 * window
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_counts_once_in_the_window() {
        let ad = AnomalyDetector::new(AnomalyConfig {
            window_ms: 1_000,
            max_run_starts: 1,
            ..AnomalyConfig::default()
        });
        for at in [0, 0, 500, 1_100, 1_900] {
            assert!(ad.record_run("s", "a", at).is_ok(), "{at}");
        }
        assert!(ad.record_run("t", "a", 0).is_ok(), "another seat");
        assert!(ad.record_run("t", "b", 0).is_err(), "another run");
        assert!(ad.record_run("t", "a", 0).is_err(), "blocked");
        // Forgotten after the window, as every count is.
        ad.forget("t");
        assert!(ad.record_run("t", "a", 0).is_ok());
        assert!(ad.record_run("t", "a", 5_000).is_ok());
        assert!(ad.record_run("t", "b", 5_000).is_err(), "counted anew");
        // It adds to the starts of the other kind.
        assert!(ad.record("u", Signal::RunStarted, 0).is_ok());
        assert!(ad.record_run("u", "a", 0).is_err());
    }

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
