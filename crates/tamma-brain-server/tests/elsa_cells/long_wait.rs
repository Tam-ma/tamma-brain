//! A client step that lasts days: engine 18's `tracker_action
//! forge.pr.checks.wait` (Tamma #853) runs on the computer for hours or
//! days, much longer than the step's run token (one hour). Desktop then
//! asks for a fresh token for the same step (`respond` with only
//! `resume_state`) and sends the step's receipt with it (`next-step`).
//!
//! These tests hold the gateway to that plan, with every expiry on the path
//! passed: the token's own, the gateway's maintenance sweep, the Redis
//! TTLs, a skewed client clock and a gateway clock that jumps. The cell
//! here is the stand-in; whether a real cell still has the run after that
//! long is the cell's own rule (Tamma's parked-run sweep), not the
//! gateway's, and is not modelled.

use tamma_brain_core::{
    auth::client::dpop_proof,
    limits::{AnomalyConfig, RateConfig},
    token::RunClaims,
};

use super::*;

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// The step token's lifetime (`ElsaCellSettings::step_ttl_ms`).
const STEP_TTL_MS: u64 = HOUR_MS;

fn claims_of(h: &Harness, token: &Value) -> RunClaims {
    h.state
        .engine
        .tokens()
        .open_unchecked_expiry(token.as_str().expect("token"))
        .expect("token")
}

/// A run at its second client step (`implement`), one receipt in, so the
/// gateway has a high-water mark and a kept position for it.
async fn at_a_client_step(owner: &Client<'_>) -> Cursor {
    let s = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let mut cur = Cursor::from_start(&s);
    let (kind, r) = cur.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(cur.stage, "implement");
    cur
}

fn resume(cur: &Cursor) -> Value {
    json!({"run_token": cur.run_token, "resume_state": "suspended"})
}

/// The resume answered `resumed`: the same step, with a fresh token that
/// lives a step from `now`, on the same chain.
fn assert_same_step_fresh_token(h: &Harness, before: &Cursor, resumed: &Resp) {
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
    assert_eq!(
        resumed.body["decision"]["kind"], "execute",
        "{}",
        resumed.body
    );
    let step = &resumed.body["decision"]["body"];
    assert_eq!(step["stage_id"], before.stage.as_str());
    assert_eq!(step["step_seq"], before.step_seq);
    let old = claims_of(h, &before.run_token);
    let new = claims_of(h, &resumed.body["run_token"]);
    let now = h.now();
    assert_eq!(new.run_id, old.run_id);
    assert_eq!(new.step_seq, old.step_seq);
    assert_eq!(new.prev_receipt_hash, old.prev_receipt_hash);
    assert_eq!(new.total_steps, old.total_steps);
    assert_eq!(new.run_started_ms, old.run_started_ms);
    assert_eq!(new.cell, old.cell, "same instance and bookmark");
    assert_eq!(new.issued_at_ms, now);
    assert_eq!(new.expires_at_ms, now + STEP_TTL_MS);
}

/// Parked at a client step for 1 and for 3 days, with the gateway's
/// maintenance sweep running meanwhile: the old token's receipt is
/// `run_token_expired` (and never reaches the cell), a resume gives the
/// same step with a fresh token, and the receipt on it completes the step.
#[tokio::test]
async fn a_client_step_resumed_days_later_gets_a_fresh_token_and_its_receipt_completes() {
    for days in [1, 3] {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-lw", "seat-lw", CellPool::Desktop)
                .await;
        let cur = at_a_client_step(&owner).await;
        assert_eq!(
            claims_of(&t.h, &cur.run_token).expires_at_ms,
            t.h.now() + STEP_TTL_MS
        );

        // The gateway's own sweep runs at the later time: it forgets the
        // seat's rate bucket (full again by then), so it has run.
        assert!(!t.h.state.limiter.is_empty(), "the seat has a bucket");
        t.h.advance(days * DAY_MS);
        let sweep = t.h.state.spawn_maintenance(Duration::from_millis(5));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !t.h.state.limiter.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the sweep never ran"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        sweep.abort();
        // The client refreshes its bearer (it lives at most an hour).
        let owner = owner.refreshed();

        let sent = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
        let late = owner
            .next(
                &cur.run_token,
                cur.step_seq,
                &cur.stage,
                receipt(&["patch"]),
            )
            .await;
        assert_eq!(
            late.status,
            StatusCode::UNAUTHORIZED,
            "{days}d: {}",
            late.body
        );
        assert_eq!(late.body["code"], "run_token_expired", "{days}d");
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), sent);

        let resumed = owner.respond(resume(&cur)).await;
        assert_same_step_fresh_token(&t.h, &cur, &resumed);
        let asked = t.desktop[0].hits_on(PATH_RESPOND);
        let asked = &asked.last().expect("respond reached the cell").body;
        assert_eq!(asked["resume_state"], "suspended");
        // `expired` is left out when false.
        assert_ne!(
            asked["expired"], true,
            "{days}d: never expired by the gateway"
        );

        let mut cur = cur;
        assert_eq!(cur.apply(&resumed), "execute");
        let (kind, done) = cur.step(&owner, receipt(&["patch"])).await;
        assert_eq!(kind, "complete", "{days}d: {}", done.body);
        assert_eq!(done.body["decision"]["body"]["outcome"], "succeeded");
    }
}

/// Over Redis: the run's routing state has no TTL (the tenant's cell pin,
/// the cell count, the cell registry, the run's kept position), and only
/// the short-lived records do (DPoP proof ids, cached answers, the 48 h
/// high-water mark). With every one of those expired, 3 days on, the
/// resume and the receipt still work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_parked_for_days_keeps_its_route_in_redis() {
    use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
    let m = MockRedis::start().expect("mock redis");
    let cfg = RedisConfig::new(m.url())
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    let stores = RedisStores::connect(&cfg, StoreSettings::default()).expect("redis");
    let cells = Arc::new(CellDirectory::with_registry(
        stores.pins.clone(),
        stores.cells.clone(),
    ));
    let t = topology_on(&["desktop-cell-1"], &[], None, cells, Some(stores)).await;
    let owner =
        t.h.client_on("tenant-rd", "seat-rd", CellPool::Desktop)
            .await;
    let cur = at_a_client_step(&owner).await;
    let run = claims_of(&t.h, &cur.run_token).run_id;
    let scope = hex::encode(run.as_bytes());

    let mut lasting = Vec::new();
    let mut expiring = Vec::new();
    for k in m.key_names() {
        match m.pttl(&k) {
            None => lasting.push(k),
            Some(ms) => expiring.push((k, ms)),
        }
    }
    let has = |keys: &[String], part: &str| keys.iter().any(|k| k.contains(part));
    for part in [
        ":pin:{desktop}:tenant-rd",
        ":cell_cnt:{desktop}",
        ":cells:{cells}:map",
        &format!(":pos:{{{scope}}}"),
        ":dev:{tenant-rd/seat-rd}:active",
    ] {
        assert!(has(&lasting, part), "{part} must have no TTL: {lasting:?}");
    }
    for (k, ms) in &expiring {
        let short = [":dpop:", ":idem:", ":hwm:"].iter().any(|p| k.contains(p));
        assert!(short, "only replay records expire, not {k}");
        if k.contains(":hwm:") {
            assert!(*ms > 47 * HOUR_MS && *ms <= 48 * HOUR_MS, "{k}: {ms}");
        } else if k.contains(":idem:") {
            assert!(*ms <= 15 * 60_000, "{k}: {ms}");
        } else {
            assert!(*ms <= 2 * 60_000, "{k}: {ms}");
        }
    }
    assert!(has(
        &expiring.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
        &format!(":hwm:{{{scope}}}")
    ));

    // Three days on: every record with a TTL is gone.
    t.h.advance(3 * DAY_MS);
    for (k, _) in &expiring {
        m.expire_now(k);
    }
    let owner = owner.refreshed();
    let resumed = owner.respond(resume(&cur)).await;
    assert_same_step_fresh_token(&t.h, &cur, &resumed);
    let mut cur = cur;
    cur.apply(&resumed);
    let (kind, done) = cur.step(&owner, receipt(&["patch"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    // The tenant's pin is still where it was.
    assert!(m
        .key_names()
        .iter()
        .any(|k| k.contains(":pin:{desktop}:tenant-rd")));
}

/// `post` with a proof made at `iat_ms` (the client's own clock).
async fn post_at(c: &Client<'_>, path: &str, body: Value, iat_ms: u64) -> Resp {
    let proof = dpop_proof(&c.device, &c.device_id, "POST", path, &c.bearer, iat_ms);
    c.raw_post(path, body, Some(proof)).await
}

/// A client whose clock is off by up to the DPoP window (60 s) resumes and
/// answers a step parked for days; one off by more is refused like any
/// other request, and recovers once its proof is on time. The run token's
/// times are the gateway's alone, so the client's clock never touches them.
#[tokio::test]
async fn a_skewed_client_clock_only_meets_the_dpop_window() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let owner =
        t.h.client_on("tenant-sk", "seat-sk", CellPool::Desktop)
            .await;
    let mut cur = at_a_client_step(&owner).await;
    t.h.advance(2 * DAY_MS);
    let owner = owner.refreshed();
    let now = t.h.now();

    let ahead = post_at(&owner, "/v1/workflows/respond", resume(&cur), now + 59_000).await;
    assert_same_step_fresh_token(&t.h, &cur, &ahead);
    let behind = post_at(&owner, "/v1/workflows/respond", resume(&cur), now - 59_000).await;
    assert_same_step_fresh_token(&t.h, &cur, &behind);
    cur.apply(&behind);

    let next = |iat: u64| {
        post_at(
            &owner,
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["patch"])}),
            iat,
        )
    };
    let sent = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for off in [now - 61_000, now + 61_000] {
        let r = next(off).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
        assert_eq!(r.body["code"], "unauthorized", "{}", r.body);
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), sent);
    let done = next(now - 59_000).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "complete", "{}", done.body);
}

/// The gateway's clock jumps: ahead past the step token (the receipt is
/// `run_token_expired`, the resume mends it), then back by a day (a token
/// sealed at the later time still answers its step, and the bearer and the
/// proofs of the corrected time pass).
#[tokio::test]
async fn a_gateway_clock_jump_is_mended_by_a_resume() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let owner =
        t.h.client_on("tenant-gj", "seat-gj", CellPool::Desktop)
            .await;
    let mut cur = at_a_client_step(&owner).await;

    t.h.advance(2 * HOUR_MS);
    let owner = owner.refreshed();
    let late = owner
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(late.status, StatusCode::UNAUTHORIZED, "{}", late.body);
    assert_eq!(late.body["code"], "run_token_expired");
    let resumed = owner.respond(resume(&cur)).await;
    assert_same_step_fresh_token(&t.h, &cur, &resumed);
    cur.apply(&resumed);

    // Corrected back past where it started: the fresh token was sealed
    // "in the future" and still lives a step from then.
    t.h.set_back(DAY_MS);
    let again = owner.respond(resume(&cur)).await;
    assert_same_step_fresh_token(&t.h, &cur, &again);
    let (kind, done) = cur.step(&owner, receipt(&["patch"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
}

/// The per-seat rate limit after the gateway's clock jumped a day ahead and was
/// set back: the token bucket refills from the corrected time (it used to
/// refill only once the clock caught up a day later, so the seat was
/// rate-limited all day).
#[tokio::test]
async fn a_gateway_clock_set_back_never_freezes_a_seat() {
    let t = topology_opts(
        &["desktop-cell-1"],
        &[],
        None,
        true,
        Options {
            rate: RateConfig {
                burst: 4,
                per_second: 1.0,
            },
            anomaly: AnomalyConfig::default(),
            ..Options::default()
        },
    )
    .await;
    let owner =
        t.h.client_on("tenant-rl", "seat-rl", CellPool::Desktop)
            .await;
    t.h.advance(10_000);
    let mut cur = at_a_client_step(&owner).await;

    t.h.advance(DAY_MS);
    let owner = owner.refreshed();
    let mut limited = false;
    for _ in 0..10 {
        let r = owner.respond(resume(&cur)).await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = true;
            break;
        }
        assert_same_step_fresh_token(&t.h, &cur, &r);
    }
    assert!(limited, "the bucket ran dry");

    // Set back: the step back refills nothing, so the next request waits
    // its second, and the one after that second is served.
    t.h.set_back(DAY_MS);
    let r = owner.respond(resume(&cur)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    assert_eq!(
        r.headers.get("retry-after").and_then(|v| v.to_str().ok()),
        Some("1")
    );
    t.h.advance(1_500);
    let r = owner.respond(resume(&cur)).await;
    assert_same_step_fresh_token(&t.h, &cur, &r);
    cur.apply(&r);
    t.h.advance(2_000);
    let (kind, done) = cur.step(&owner, receipt(&["patch"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
}

/// The gateway has no limit on a seat's active runs: with more runs parked
/// for days than `/v1/workflows/active` lists (50), at the anomaly
/// detector's real start rate, a new run starts, and the oldest parked run
/// resumes and finishes.
#[tokio::test]
async fn runs_parked_for_days_never_block_a_start_or_a_resume() {
    let t = topology_opts(
        &["desktop-cell-1"],
        &[],
        None,
        true,
        Options {
            anomaly: AnomalyConfig::default(),
            ..Options::default()
        },
    )
    .await;
    let mut owner =
        t.h.client_on("tenant-ar", "seat-ar", CellPool::Desktop)
            .await;
    let mut parked = Vec::new();
    for _ in 0..55 {
        // 20 starts a minute: under the detector's 30.
        t.h.advance(3_000);
        owner = owner.refreshed();
        parked.push(at_a_client_step(&owner).await);
    }
    assert!(
        t.desktop[0].instances_of("tenant-ar", "seat-ar") >= 55,
        "every run parked in the cell"
    );

    t.h.advance(3 * DAY_MS);
    let owner = owner.refreshed();
    let fresh = owner.start("single-issue-cycle").await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", fresh.body);

    let mut oldest = parked.swap_remove(0);
    let resumed = owner.respond(resume(&oldest)).await;
    assert_same_step_fresh_token(&t.h, &oldest, &resumed);
    oldest.apply(&resumed);
    let (kind, done) = oldest.step(&owner, receipt(&["patch"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
}
