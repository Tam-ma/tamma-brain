//! Prometheus-style metrics. Labels are route templates and status classes
//! only — never tenant, seat, device or run identifiers.

use std::{
    fmt::Write as _,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

use axum::{
    extract::{MatchedPath, Request, State},
    middleware::Next,
    response::Response,
};

use tamma_brain_protocol::admin::{AnalyticsTotals, RouteMetricsSnapshot};

use crate::state::AppState;

pub const ROUTES: [&str; 26] = [
    "/healthz",
    "/readyz",
    "/version",
    "/v1/metrics",
    "/v1/devices/register",
    "/v1/devices/revoke",
    "/v1/seats/erase",
    "/v1/workflows/start",
    "/v1/workflows/catalog",
    "/v1/workflows/next-step",
    "/v1/workflows/respond",
    "/v1/workflows/events",
    "/v1/workflows/evaluate",
    "/v1/orc/decide",
    "/v1/admin/analytics",
    "/v1/admin/packs",
    "/v1/admin/cells",
    "/v1/admin/cells/register",
    "/v1/admin/cells/drain",
    "/v1/admin/cells/offline",
    "/v2/github/webhook",
    "/v2/github/install",
    "/v2/github/callback",
    "/v2/github/installations",
    "/v2/github/bindings",
    "/v2/events",
];
const OTHER: usize = ROUTES.len();
/// Histogram bucket upper bounds in microseconds.
const BUCKETS_US: [u64; 11] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 15_000, 25_000, 50_000, 100_000,
];

/// Fixed-label outcome for `tamma_brain_client_version_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientVersionOutcome {
    Refused,
    NoVersion,
    Unreadable,
}

#[derive(Default)]
struct RouteStats {
    status: [AtomicU64; 3], // 2xx (and 1xx/3xx), 4xx, 5xx
    buckets: [AtomicU64; BUCKETS_US.len()],
    count: AtomicU64,
    sum_us: AtomicU64,
}

pub struct Metrics {
    started: Instant,
    routes: Vec<RouteStats>,
    rate_limited: AtomicU64,
    anomaly_blocked: AtomicU64,
    auth_failures: AtomicU64,
    entitlement_denied: AtomicU64,
    idempotent_replays: AtomicU64,
    runs_started: AtomicU64,
    children_spawned: AtomicU64,
    devices_revoked: AtomicU64,
    seats_erased: AtomicU64,
    seat_erases_failed: AtomicU64,
    cell_failures: AtomicU64,
    active_runs_dropped: AtomicU64,
    test_seat_runs_started: AtomicU64,
    test_seat_children_spawned: AtomicU64,
    test_seat_rate_limited: AtomicU64,
    client_version: [AtomicU64; 3], // refused, no_version, unreadable
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            routes: (0..=OTHER).map(|_| RouteStats::default()).collect(),
            rate_limited: AtomicU64::new(0),
            anomaly_blocked: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            entitlement_denied: AtomicU64::new(0),
            idempotent_replays: AtomicU64::new(0),
            runs_started: AtomicU64::new(0),
            children_spawned: AtomicU64::new(0),
            devices_revoked: AtomicU64::new(0),
            seats_erased: AtomicU64::new(0),
            seat_erases_failed: AtomicU64::new(0),
            cell_failures: AtomicU64::new(0),
            active_runs_dropped: AtomicU64::new(0),
            test_seat_runs_started: AtomicU64::new(0),
            test_seat_children_spawned: AtomicU64::new(0),
            test_seat_rate_limited: AtomicU64::new(0),
            client_version: [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    pub fn rate_limited(&self) {
        self.rate_limited.fetch_add(1, Relaxed);
    }
    pub fn anomaly_blocked(&self) {
        self.anomaly_blocked.fetch_add(1, Relaxed);
    }
    pub fn auth_failure(&self) {
        self.auth_failures.fetch_add(1, Relaxed);
    }
    pub fn entitlement_denied(&self) {
        self.entitlement_denied.fetch_add(1, Relaxed);
    }
    pub fn idempotent_replay(&self) {
        self.idempotent_replays.fetch_add(1, Relaxed);
    }
    /// A run started. A test seat's run is counted apart from customers'.
    pub fn run_started(&self, test_seat: bool) {
        if test_seat {
            self.test_seat_runs_started.fetch_add(1, Relaxed);
        } else {
            self.runs_started.fetch_add(1, Relaxed);
        }
    }
    /// Children spawned. A test seat's are counted apart from customers'.
    pub fn children_spawned(&self, n: u64, test_seat: bool) {
        if test_seat {
            self.test_seat_children_spawned.fetch_add(n, Relaxed);
        } else {
            self.children_spawned.fetch_add(n, Relaxed);
        }
    }
    /// A test seat hit the stricter test-seat rate limit.
    pub fn test_seat_rate_limited(&self) {
        self.test_seat_rate_limited.fetch_add(1, Relaxed);
    }

    pub fn client_version(&self, outcome: ClientVersionOutcome) {
        let idx = match outcome {
            ClientVersionOutcome::Refused => 0,
            ClientVersionOutcome::NoVersion => 1,
            ClientVersionOutcome::Unreadable => 2,
        };
        self.client_version[idx].fetch_add(1, Relaxed);
    }

    pub fn device_revoked(&self) {
        self.devices_revoked.fetch_add(1, Relaxed);
    }
    pub fn seat_erased(&self) {
        self.seats_erased.fetch_add(1, Relaxed);
    }
    /// A seat erase answered 503 because a workflow cell did not confirm.
    pub fn seat_erase_failed(&self) {
        self.seat_erases_failed.fetch_add(1, Relaxed);
    }
    pub fn cell_failure(&self) {
        self.cell_failures.fetch_add(1, Relaxed);
    }
    /// Run or child entries of a cell's active list left out of
    /// `/v1/workflows/active`: they did not decode, or broke the bounds.
    pub fn active_runs_dropped(&self, n: u64) {
        self.active_runs_dropped.fetch_add(n, Relaxed);
    }

    pub fn runs_started_total(&self) -> u64 {
        self.runs_started.load(Relaxed)
    }

    fn observe(&self, route: &str, status: u16, micros: u64) {
        let idx = ROUTES.iter().position(|r| *r == route).unwrap_or(OTHER);
        let r = &self.routes[idx];
        let class = match status {
            400..=499 => 1,
            500..=599 => 2,
            _ => 0,
        };
        r.status[class].fetch_add(1, Relaxed);
        r.count.fetch_add(1, Relaxed);
        r.sum_us.fetch_add(micros, Relaxed);
        if let Some(b) = BUCKETS_US.iter().position(|ub| micros <= *ub) {
            r.buckets[b].fetch_add(1, Relaxed);
        }
    }

    pub fn render(&self, audit_written: u64, audit_dropped: u64) -> String {
        let mut o = String::with_capacity(8 * 1024);
        let _ = writeln!(
            o,
            "# HELP tamma_brain_requests_total HTTP requests by route and status class."
        );
        let _ = writeln!(o, "# TYPE tamma_brain_requests_total counter");
        for (i, r) in self.routes.iter().enumerate() {
            let name = ROUTES.get(i).copied().unwrap_or("other");
            for (c, label) in ["2xx", "4xx", "5xx"].iter().enumerate() {
                let _ = writeln!(
                    o,
                    "tamma_brain_requests_total{{route=\"{name}\",class=\"{label}\"}} {}",
                    r.status[c].load(Relaxed)
                );
            }
        }
        let _ = writeln!(
            o,
            "# HELP tamma_brain_request_duration_seconds Request latency."
        );
        let _ = writeln!(o, "# TYPE tamma_brain_request_duration_seconds histogram");
        for (i, r) in self.routes.iter().enumerate() {
            let name = ROUTES.get(i).copied().unwrap_or("other");
            let mut cumulative = 0;
            for (b, ub) in BUCKETS_US.iter().enumerate() {
                cumulative += r.buckets[b].load(Relaxed);
                let _ = writeln!(
                    o,
                    "tamma_brain_request_duration_seconds_bucket{{route=\"{name}\",le=\"{}\"}} {cumulative}",
                    *ub as f64 / 1e6
                );
            }
            let count = r.count.load(Relaxed);
            let _ = writeln!(o, "tamma_brain_request_duration_seconds_bucket{{route=\"{name}\",le=\"+Inf\"}} {count}");
            let _ = writeln!(
                o,
                "tamma_brain_request_duration_seconds_sum{{route=\"{name}\"}} {}",
                r.sum_us.load(Relaxed) as f64 / 1e6
            );
            let _ = writeln!(
                o,
                "tamma_brain_request_duration_seconds_count{{route=\"{name}\"}} {count}"
            );
        }
        let counters = [
            (
                "tamma_brain_rate_limited_total",
                &self.rate_limited,
                "Requests rejected by the per-seat rate limiter.",
            ),
            (
                "tamma_brain_anomaly_blocked_total",
                &self.anomaly_blocked,
                "Requests rejected by the anomaly detector.",
            ),
            (
                "tamma_brain_auth_failures_total",
                &self.auth_failures,
                "Authentication failures.",
            ),
            (
                "tamma_brain_entitlement_denied_total",
                &self.entitlement_denied,
                "Seats rejected for missing Tamma AI entitlement.",
            ),
            (
                "tamma_brain_idempotent_replays_total",
                &self.idempotent_replays,
                "Responses served from the idempotency cache.",
            ),
            (
                "tamma_brain_runs_started_total",
                &self.runs_started,
                "Runs started.",
            ),
            (
                "tamma_brain_children_spawned_total",
                &self.children_spawned,
                "Child sub-workflows spawned.",
            ),
            (
                "tamma_brain_devices_revoked_total",
                &self.devices_revoked,
                "Devices revoked.",
            ),
            (
                "tamma_brain_seats_erased_total",
                &self.seats_erased,
                "Seats erased by the admin (account deletion).",
            ),
            (
                "tamma_brain_seat_erases_failed_total",
                &self.seat_erases_failed,
                "Seat erases refused (503) because a workflow cell did not confirm.",
            ),
            (
                "tamma_brain_cell_failures_total",
                &self.cell_failures,
                "Elsa cell requests that failed (unavailable or upstream error).",
            ),
            (
                "tamma_brain_active_runs_dropped_total",
                &self.active_runs_dropped,
                "Entries of a cell's active list left out (did not decode, or broke the bounds).",
            ),
            (
                "tamma_brain_test_seat_runs_started_total",
                &self.test_seat_runs_started,
                "Runs started by owner-made test seats (not in runs_started).",
            ),
            (
                "tamma_brain_test_seat_children_spawned_total",
                &self.test_seat_children_spawned,
                "Child sub-workflows spawned by test seats (not in children_spawned).",
            ),
            (
                "tamma_brain_test_seat_rate_limited_total",
                &self.test_seat_rate_limited,
                "Test-seat requests refused by the test-seat rate limit.",
            ),
        ];
        for (name, v, help) in counters {
            let _ = writeln!(
                o,
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}",
                v.load(Relaxed)
            );
        }
        let _ = writeln!(
            o,
            "# HELP tamma_brain_client_version_total Client version gate outcomes."
        );
        let _ = writeln!(o, "# TYPE tamma_brain_client_version_total counter");
        for (i, label) in ["refused", "no_version", "unreadable"].iter().enumerate() {
            let _ = writeln!(
                o,
                "tamma_brain_client_version_total{{outcome=\"{label}\"}} {}",
                self.client_version[i].load(Relaxed)
            );
        }
        let _ = writeln!(o, "# TYPE tamma_brain_audit_events_written_total counter\ntamma_brain_audit_events_written_total {audit_written}");
        let _ = writeln!(o, "# TYPE tamma_brain_audit_events_dropped_total counter\ntamma_brain_audit_events_dropped_total {audit_dropped}");
        let _ = writeln!(
            o,
            "# TYPE tamma_brain_uptime_seconds gauge\ntamma_brain_uptime_seconds {}",
            self.started.elapsed().as_secs()
        );
        o
    }

    /// Structured JSON snapshot of live counters and per-route latency stats
    /// for `GET /v1/admin/analytics`. Contains no tenant, seat, device or run IDs.
    pub fn snapshot(
        &self,
        audit_written: u64,
        audit_dropped: u64,
    ) -> (u64, AnalyticsTotals, Vec<RouteMetricsSnapshot>) {
        let mut requests_total = 0u64;
        let mut status_2xx = 0u64;
        let mut status_4xx = 0u64;
        let mut status_5xx = 0u64;
        let mut routes = Vec::with_capacity(self.routes.len());

        for (i, r) in self.routes.iter().enumerate() {
            let s2 = r.status[0].load(Relaxed);
            let s4 = r.status[1].load(Relaxed);
            let s5 = r.status[2].load(Relaxed);
            let total = r.count.load(Relaxed).max(s2 + s4 + s5);
            requests_total += total;
            status_2xx += s2;
            status_4xx += s4;
            status_5xx += s5;

            let name = ROUTES.get(i).copied().unwrap_or("other");
            if i == OTHER && total == 0 {
                continue;
            }
            let sum_us = r.sum_us.load(Relaxed);
            let mut buckets = [0u64; BUCKETS_US.len()];
            for (slot, b) in buckets.iter_mut().zip(r.buckets.iter()) {
                *slot = b.load(Relaxed);
            }
            let avg_ms = if total == 0 {
                0.0
            } else {
                round2((sum_us as f64 / total as f64) / 1000.0)
            };
            let p50_ms = quantile_ms(&buckets, total, sum_us, 0.50);
            let p95_ms = quantile_ms(&buckets, total, sum_us, 0.95).max(p50_ms);
            let p99_ms = quantile_ms(&buckets, total, sum_us, 0.99).max(p95_ms);

            routes.push(RouteMetricsSnapshot {
                route: name.to_string(),
                total,
                status_2xx: s2,
                status_4xx: s4,
                status_5xx: s5,
                avg_ms,
                p50_ms,
                p95_ms,
                p99_ms,
            });
        }

        let totals = AnalyticsTotals {
            requests_total,
            status_2xx,
            status_4xx,
            status_5xx,
            runs_started: self.runs_started.load(Relaxed),
            children_spawned: self.children_spawned.load(Relaxed),
            idempotent_replays: self.idempotent_replays.load(Relaxed),
            auth_failures: self.auth_failures.load(Relaxed),
            entitlement_denied: self.entitlement_denied.load(Relaxed),
            rate_limited: self.rate_limited.load(Relaxed),
            anomaly_blocked: self.anomaly_blocked.load(Relaxed),
            devices_revoked: self.devices_revoked.load(Relaxed),
            cell_failures: self.cell_failures.load(Relaxed),
            audit_written,
            audit_dropped,
            test_seat_runs_started: self.test_seat_runs_started.load(Relaxed),
            test_seat_children_spawned: self.test_seat_children_spawned.load(Relaxed),
            test_seat_rate_limited: self.test_seat_rate_limited.load(Relaxed),
        };

        (self.started.elapsed().as_secs(), totals, routes)
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn quantile_ms(buckets: &[u64; BUCKETS_US.len()], total: u64, sum_us: u64, q: f64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let target = (total as f64 * q).ceil().max(1.0);
    let mut cum = 0u64;
    let mut prev_bound = 0.0f64;
    for (i, &b) in buckets.iter().enumerate() {
        let next_cum = cum.saturating_add(b);
        if b > 0 && (next_cum as f64) >= target {
            let frac = ((target - cum as f64) / b as f64).clamp(0.0, 1.0);
            let us = prev_bound + (BUCKETS_US[i] as f64 - prev_bound) * frac;
            return round2(us / 1000.0);
        }
        cum = next_cum;
        prev_bound = BUCKETS_US[i] as f64;
    }
    let avg_us = sum_us as f64 / total as f64;
    round2(avg_us.max(BUCKETS_US[BUCKETS_US.len() - 1] as f64) / 1000.0)
}

/// Middleware recording per-route latency and status.
pub async fn track(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_default();
    let start = Instant::now();
    let resp = next.run(req).await;
    st.metrics.observe(
        &route,
        resp.status().as_u16(),
        start.elapsed().as_micros() as u64,
    );
    resp
}
