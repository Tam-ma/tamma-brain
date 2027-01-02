//! A client step that lasts hours or days: engine 18's `tracker_action
//! forge.pr.checks.wait` (Tamma #853) or a sleeping computer can keep a step
//! open much longer than `step_ttl_ms` (one hour). For cell runs, the
//! gateway no longer rejects an open step's token on age alone — the receipt
//! is accepted directly, and `respond {resume_state}` still renews it for
//! clients that ask.
//!
//! These tests hold the gateway to that rule across maintenance sweeps,
//! Redis TTLs, skewed client clocks, clock jumps, duplicate/concurrent
//! submissions, and every refusal that must still hold for an old token. The
//! cell here is the stand-in; whether a real cell still has the run after
//! that long is the cell's own rule (Tamma's parked-run sweep), not the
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
/// maintenance sweep running meanwhile: `respond {resume_state}` still works
/// and gives the same step with a fresh token, and the receipt on it
/// completes the step.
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

/// The gateway's clock jumps ahead past `step_ttl_ms`, then back by a day:
/// a cell step token still answers directly without expiring, and `respond`
/// still renews it cleanly across both jumps.
#[tokio::test]
async fn a_gateway_clock_jump_is_mended_by_a_resume() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let owner =
        t.h.client_on("tenant-gj", "seat-gj", CellPool::Desktop)
            .await;
    let mut cur = at_a_client_step(&owner).await;

    t.h.advance(2 * HOUR_MS);
    let owner = owner.refreshed();
    let resumed = owner.respond(resume(&cur)).await;
    assert_same_step_fresh_token(&t.h, &cur, &resumed);
    cur.apply(&resumed);

    // Corrected back past where it started: the fresh token was sealed
    // "in the future" and still works.
    t.h.set_back(DAY_MS);
    let owner = owner.refreshed();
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

/// On a cell run, a step receipt sent after 2 hours, 1 day, or 3 days is
/// accepted directly (without renewing through `respond`), moves the run on
/// once, and a repeat of the same receipt replays from the idempotency cache.
/// `evaluate` and `orc/decide` also accept the old step token.
#[tokio::test]
async fn a_client_step_receipt_after_hours_or_days_advances_once_without_renewing() {
    for delay in [2 * HOUR_MS, DAY_MS, 3 * DAY_MS] {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-age", "seat-age", CellPool::Desktop)
                .await;
        let cur = at_a_client_step(&owner).await;
        // `expires_at_ms` stays on the wire unchanged.
        assert_eq!(
            claims_of(&t.h, &cur.run_token).expires_at_ms,
            t.h.now() + STEP_TTL_MS
        );

        t.h.advance(delay);
        let owner = owner.refreshed();

        // Read-only step-token endpoints also accept the >1h token.
        let eval = owner
            .post(
                "/v1/workflows/evaluate",
                json!({
                    "run_token": cur.run_token,
                    "kind": "gate",
                    "autonomy": "autonomous",
                    "receipt": receipt(&["patch"]),
                }),
            )
            .await;
        assert_eq!(eval.status, StatusCode::OK, "delay={delay}: {}", eval.body);

        let decide = owner
            .post(
                "/v1/orc/decide",
                json!({
                    "run_token": cur.run_token,
                    "providers": [
                        {"provider": "anthropic", "models": [{"model_id": "m-fast", "tier": "fast"}]}
                    ],
                }),
            )
            .await;
        assert_eq!(
            decide.status,
            StatusCode::OK,
            "delay={delay}: {}",
            decide.body
        );

        let before_hits = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
        let first = owner
            .next(
                &cur.run_token,
                cur.step_seq,
                &cur.stage,
                receipt(&["patch"]),
            )
            .await;
        assert_eq!(
            first.status,
            StatusCode::OK,
            "delay={delay}: {}",
            first.body
        );
        assert_eq!(first.body["decision"]["kind"], "complete");
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before_hits + 1);

        // Sending the exact same receipt again replays the stored result without
        // hitting the cell a second time.
        let again = owner
            .next(
                &cur.run_token,
                cur.step_seq,
                &cur.stage,
                receipt(&["patch"]),
            )
            .await;
        assert_eq!(
            again.status,
            StatusCode::OK,
            "delay={delay}: {}",
            again.body
        );
        assert!(
            again
                .headers
                .contains_key(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER),
            "delay={delay}: expected idempotent replay"
        );
        assert_eq!(again.raw, first.raw);
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before_hits + 1);
    }
}

/// Two identical receipts arriving at the same time for an >1h step token
/// advance the cell at most once.
#[tokio::test]
async fn concurrent_late_receipts_advance_a_step_once() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let owner =
        t.h.client_on("tenant-conc", "seat-conc", CellPool::Desktop)
            .await;
    let cur = at_a_client_step(&owner).await;

    t.h.advance(2 * HOUR_MS);
    let owner = owner.refreshed();
    let before_hits = t.desktop[0].hits_on(PATH_NEXT_STEP).len();

    let f1 = owner.next(
        &cur.run_token,
        cur.step_seq,
        &cur.stage,
        receipt(&["patch"]),
    );
    let f2 = owner.next(
        &cur.run_token,
        cur.step_seq,
        &cur.stage,
        receipt(&["patch"]),
    );
    let (r1, r2) = tokio::join!(f1, f2);
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        before_hits + 1,
        "cell must only see the step once (r1={}, r2={})",
        r1.status,
        r2.status
    );
    assert!(
        r1.status == StatusCode::OK || r2.status == StatusCode::OK,
        "at least one concurrent receipt must succeed: r1={} r2={}",
        r1.status,
        r2.status
    );
    for r in [&r1, &r2] {
        assert!(
            r.status == StatusCode::OK || r.status == StatusCode::SERVICE_UNAVAILABLE,
            "unexpected status {}: {}",
            r.status,
            r.body
        );
    }
}

/// Over Redis: an earlier step's token is refused right away AND after 3 days
/// (when the 48-hour `:hwm:` and 15-minute `:idem:` entries are gone) because
/// the kept `:pos:` has no TTL. Once the run ends and another 3 days pass
/// (again with `:hwm:` and `:idem:` expired), the old token returns the
/// recorded ending without touching the cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answered_step_and_ended_run_hold_after_48h_redis_expiry() {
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
        t.h.client_on("tenant-hwm", "seat-hwm", CellPool::Desktop)
            .await;

    // Start run: step 1 (`plan`), keep its token.
    let s = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let step1 = Cursor::from_start(&s);
    let mut step2 = Cursor::from_start(&s);
    let (kind, _) = step2.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    assert_eq!(step2.stage, "implement");

    // 1. Right away: an earlier-step token with a different receipt is 409,
    //    and never reaches the cell.
    let before_hits = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let early_dup = owner
        .next(
            &step1.run_token,
            step1.step_seq,
            &step1.stage,
            receipt(&["summary"]),
        )
        .await;
    assert_eq!(early_dup.status, StatusCode::CONFLICT, "{}", early_dup.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before_hits);

    // 2. 3 days later: expire every key that lives no longer (`:hwm:`, `:idem:`, `:dpop:`).
    t.h.advance(3 * DAY_MS);
    for k in m.key_names() {
        if m.pttl(&k).is_some_and(|ms| ms <= 3 * DAY_MS) {
            m.expire_now(&k);
        }
    }
    let owner = owner.refreshed();

    // Re-sending step 1's old token (same receipt OR different receipt) is
    // still refused with 409 `stale_step` via the kept `:pos:`, never hitting
    // the cell.
    for doc in ["plan", "other"] {
        let stale = owner
            .next(
                &step1.run_token,
                step1.step_seq,
                &step1.stage,
                receipt(&[doc]),
            )
            .await;
        assert_eq!(stale.status, StatusCode::CONFLICT, "{doc}: {}", stale.body);
        assert_eq!(stale.body["code"], "stale_step", "{doc}: {}", stale.body);
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before_hits);

    // 3. Step 2's 3-day-old token is still open, so its receipt completes the run.
    let done = owner
        .next(
            &step2.run_token,
            step2.step_seq,
            &step2.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "complete");
    let after_complete_hits = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    assert_eq!(after_complete_hits, before_hits + 1);

    // 4. Another 3 days later: expire those keys again. The run has ended
    //    (`:pos:` was cleared, `:term:` stays for 7 days).
    //    Re-sending step 2's old token returns the recorded ending without
    //    calling the cell.
    t.h.advance(3 * DAY_MS);
    for k in m.key_names() {
        if m.pttl(&k).is_some_and(|ms| ms <= 3 * DAY_MS) {
            m.expire_now(&k);
        }
    }
    let owner = owner.refreshed();
    let replay_ending = owner
        .next(
            &step2.run_token,
            step2.step_seq,
            &step2.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(
        replay_ending.status,
        StatusCode::OK,
        "{}",
        replay_ending.body
    );
    assert_eq!(replay_ending.raw, done.raw);
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        after_complete_hits,
        "ended run must answer from recorded terminal without calling cell"
    );
}

/// `evaluate` and `orc/decide` refuse the token of a run that has ended,
/// without asking the cell.
async fn assert_reads_refuse(t: &Topology, owner: &Client<'_>, token: &Value) {
    let hits = t.desktop[0].hits().len();
    for (path, body) in [
        (
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "gate", "autonomy": "autonomous", "receipt": receipt(&["patch"])}),
        ),
        (
            "/v1/orc/decide",
            json!({"run_token": token, "providers": [
                {"provider": "anthropic", "models": [{"model_id": "m-fast", "tier": "fast"}]}
            ]}),
        ),
    ] {
        let r = owner.post(path, body).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{path}: {}", r.body);
        assert_eq!(r.body["code"], "stale_step", "{path}: {}", r.body);
    }
    assert_eq!(t.desktop[0].hits().len(), hits, "the cell was asked");
}

/// With tokens older than an hour, every lifecycle refusal still holds:
/// finished run, cancelled run, run deleted on the cell, and a run continued
/// elsewhere (`require_not_replaced`).
#[tokio::test]
async fn an_old_token_still_refuses_ended_cancelled_deleted_and_replaced_runs() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let owner =
        t.h.client_on("tenant-lc", "seat-lc", CellPool::Desktop)
            .await;

    // 1. Finished run: old step token gets the recorded ending; terminal token gets 409.
    let cur_done = at_a_client_step(&owner).await;
    let done = owner
        .next(
            &cur_done.run_token,
            cur_done.step_seq,
            &cur_done.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "complete");
    let term_token = done.body["run_token"].clone();

    t.h.advance(3 * DAY_MS);
    let owner = owner.refreshed();
    let hits_before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let from_old = owner
        .next(
            &cur_done.run_token,
            cur_done.step_seq,
            &cur_done.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(from_old.status, StatusCode::OK, "{}", from_old.body);
    assert_eq!(from_old.raw, done.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits_before);

    let from_term = owner
        .next(
            &term_token,
            cur_done.step_seq + 1,
            "done",
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(from_term.status, StatusCode::CONFLICT, "{}", from_term.body);
    assert_eq!(from_term.body["code"], "conflict", "{}", from_term.body);
    assert_reads_refuse(&t, &owner, &cur_done.run_token).await;
    assert_reads_refuse(&t, &owner, &term_token).await;

    // 2. Cancelled run: 3 days later, old step token gets the recorded cancelled ending.
    let cur_cancel = at_a_client_step(&owner).await;
    let cancelled = owner
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": cur_cancel.run_token}),
        )
        .await;
    assert_eq!(cancelled.status, StatusCode::OK, "{}", cancelled.body);
    assert_eq!(cancelled.body["decision"]["kind"], "halt");

    t.h.advance(3 * DAY_MS);
    let owner = owner.refreshed();
    let hits_before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let after_cancel = owner
        .next(
            &cur_cancel.run_token,
            cur_cancel.step_seq,
            &cur_cancel.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(after_cancel.status, StatusCode::OK, "{}", after_cancel.body);
    assert_eq!(after_cancel.raw, cancelled.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits_before);
    assert_reads_refuse(&t, &owner, &cur_cancel.run_token).await;

    // 3. Run continued elsewhere (`require_not_replaced`): old token gets 409 token_replaced.
    let cur_cont = at_a_client_step(&owner).await;
    let run_id = claims_of(&t.h, &cur_cont.run_token).run_id.to_string();
    let continued = owner
        .post("/v1/workflows/continue", json!({"run_id": run_id}))
        .await;
    assert_eq!(continued.status, StatusCode::OK, "{}", continued.body);

    t.h.advance(2 * HOUR_MS);
    let owner = owner.refreshed();
    let hits_before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let replaced = owner
        .next(
            &cur_cont.run_token,
            cur_cont.step_seq,
            &cur_cont.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(replaced.status, StatusCode::CONFLICT, "{}", replaced.body);
    assert_eq!(replaced.body["code"], "conflict", "{}", replaced.body);
    assert_eq!(
        replaced.body["reason"], "token_replaced",
        "{}",
        replaced.body
    );
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits_before);

    // Once that run has ended, the replaced token hears how, and moves nothing.
    let ended = owner
        .post(
            "/v1/workflows/cancel",
            json!({"run_token": continued.body["next"]["run_token"]}),
        )
        .await;
    assert_eq!(ended.status, StatusCode::OK, "{}", ended.body);
    t.h.advance(3 * DAY_MS);
    let owner = owner.refreshed();
    let hears = owner
        .next(
            &cur_cont.run_token,
            cur_cont.step_seq,
            &cur_cont.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(hears.status, StatusCode::OK, "{}", hears.body);
    assert_eq!(hears.raw, ended.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits_before);
    assert_reads_refuse(&t, &owner, &cur_cont.run_token).await;

    // 4. Run deleted on the cell: 2 hours later, old token gets 404 unknown_instance.
    let cur_del = at_a_client_step(&owner).await;
    t.desktop[0].prune_instances();
    t.h.advance(2 * HOUR_MS);
    let owner = owner.refreshed();
    let gone = owner
        .next(
            &cur_del.run_token,
            cur_del.step_seq,
            &cur_del.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.body);
    assert_eq!(gone.body["code"], "unknown_instance", "{}", gone.body);
}

/// With a token older than an hour, every caller/auth refusal still holds:
/// expired or missing login, another person (tenant or seat), another device,
/// other pool, revoked device, and deleted/erased seat.
#[tokio::test]
async fn an_old_token_still_refuses_bad_auth_revoked_erased_and_wrong_caller() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-auth", "seat-1", CellPool::Desktop)
            .await;
    let cur = at_a_client_step(&owner).await;

    // Register a second device on the same seat (authorized by `owner`),
    // another seat, another tenant, and a SaaS-pool client before advancing time.
    let second_device = second_device(&owner, "dev-seat-1-second").await;
    let other_seat =
        t.h.client_on("tenant-auth", "seat-2", CellPool::Desktop)
            .await;
    let other_tenant =
        t.h.client_on("tenant-other", "seat-1", CellPool::Desktop)
            .await;
    let saas_caller =
        t.h.client_on("tenant-saas", "seat-saas", CellPool::Saas)
            .await;

    // Advance past both the 1-hour step TTL and the bearer TTL.
    t.h.advance(2 * HOUR_MS);
    let hits_before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();

    let next_body = json!({
        "run_token": cur.run_token,
        "step_seq": cur.step_seq,
        "stage_id": cur.stage,
        "receipt": receipt(&["patch"]),
    });

    // 1. Expired login (bearer not refreshed): 401 unauthorized.
    let expired_login = owner
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(
        expired_login.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        expired_login.body
    );
    assert_eq!(expired_login.body["code"], "unauthorized");

    // 2. Missing login: 401 unauthorized.
    let missing_login =
        t.h.send(
            axum::http::Request::builder()
                .method(axum::http::Method::POST)
                .uri("/v1/workflows/next-step")
                .header(axum::http::header::CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from(next_body.to_string()))
                .expect("req"),
        )
        .await;
    assert_eq!(missing_login.status, StatusCode::UNAUTHORIZED);
    assert_eq!(missing_login.body["code"], "unauthorized");

    // 3. Another device of the same seat: 403 forbidden.
    let r = second_device
        .refreshed()
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["code"], "forbidden");

    // 4. Another seat in the same tenant: 403 forbidden.
    let r = other_seat
        .refreshed()
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["code"], "forbidden");

    // 5. Another tenant: 403 forbidden.
    let r = other_tenant
        .refreshed()
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["code"], "forbidden");

    // 6. Other pool (SaaS caller presenting Desktop token): 403 CELL.POOL_MISMATCH.
    let r = saas_caller
        .refreshed()
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.POOL_MISMATCH");

    // 7. Revoked device: 401 unauthorized.
    let owner = owner.refreshed();
    let rev =
        t.h.admin(
            axum::http::Method::POST,
            "/v1/devices/revoke",
            Some(json!({
                "tenant_id": "tenant-auth",
                "seat_id": "seat-1",
                "device_id": owner.device_id,
            })),
        )
        .await;
    assert_eq!(rev.status, StatusCode::OK, "{}", rev.body);
    let r = owner
        .post("/v1/workflows/next-step", next_body.clone())
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    assert_eq!(r.body["code"], "unauthorized");
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits_before);

    // 8. Deleted account / erased seat: 401 unauthorized.
    let victim =
        t.h.client_on("tenant-erase", "seat-erase", CellPool::Desktop)
            .await;
    let cur_erase = at_a_client_step(&victim).await;
    let victim_hits_before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    t.h.advance(2 * HOUR_MS);
    let victim = victim.refreshed();
    let erased =
        t.h.admin(
            axum::http::Method::POST,
            "/v1/seats/erase",
            Some(json!({"tenant_id": "tenant-erase", "seat_id": "seat-erase"})),
        )
        .await;
    assert_eq!(erased.status, StatusCode::OK, "{}", erased.body);
    let r = victim
        .next(
            &cur_erase.run_token,
            cur_erase.step_seq,
            &cur_erase.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    assert_eq!(r.body["code"], "unauthorized");

    // None of the refused calls ever reached the cell.
    assert_eq!(
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        victim_hits_before
    );
}
