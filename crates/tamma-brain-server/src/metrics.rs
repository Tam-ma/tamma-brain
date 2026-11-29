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

use crate::state::AppState;

pub const ROUTES: [&str; 17] = [
    "/healthz",
    "/readyz",
    "/v1/metrics",
    "/v1/devices/register",
    "/v1/devices/revoke",
    "/v1/workflows/start",
    "/v1/workflows/next-step",
    "/v1/workflows/evaluate",
    "/v1/orc/decide",
    "/v1/admin/packs",
    "/v1/admin/packs/publish",
    "/v1/admin/packs/activate",
    "/v1/admin/packs/retire",
    "/v1/admin/cells",
    "/v1/admin/cells/register",
    "/v1/admin/cells/drain",
    "/v1/admin/cells/offline",
];
const OTHER: usize = ROUTES.len();
/// Histogram bucket upper bounds in microseconds.
const BUCKETS_US: [u64; 11] = [
    100, 250, 500, 1_000, 2_500, 5_000, 10_000, 15_000, 25_000, 50_000, 100_000,
];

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
    cell_failures: AtomicU64,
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
            cell_failures: AtomicU64::new(0),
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
    pub fn run_started(&self) {
        self.runs_started.fetch_add(1, Relaxed);
    }
    pub fn children_spawned(&self, n: u64) {
        self.children_spawned.fetch_add(n, Relaxed);
    }

    pub fn device_revoked(&self) {
        self.devices_revoked.fetch_add(1, Relaxed);
    }
    pub fn cell_failure(&self) {
        self.cell_failures.fetch_add(1, Relaxed);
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
                "tamma_brain_cell_failures_total",
                &self.cell_failures,
                "Elsa cell requests that failed (unavailable or upstream error).",
            ),
        ];
        for (name, v, help) in counters {
            let _ = writeln!(
                o,
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}",
                v.load(Relaxed)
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
