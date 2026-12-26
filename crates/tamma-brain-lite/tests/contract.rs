//! The Lite contract, in-process (always) and against a deployment (when
//! `LITE_CONTRACT_URL` is set).

mod common;

use common::*;
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};
use tamma_brain_core::sample;
use tamma_brain_core::util::b64d;
use tamma_brain_protocol::SeatTier;

#[test]
fn contract_in_process_single_instance() {
    let t = InProcess::new(Fixture::new(), 1);
    let checks = run_contract(&t, &t.fixture.keys);
    assert!(checks.len() >= 12, "{checks:?}");
}

/// A made-up flow with no merge after a denied push: the contract's denied
/// delivery ends not_delivered on the push alone.
#[test]
fn contract_in_process_when_a_denied_push_ends_the_run() {
    let mut fixture = Fixture::new();
    // Must start on the variant, not fall back to the sample with a merge.
    fixture.keys.expected_pack = "sample@1.1.5".into();
    let mut pack: serde_json::Value =
        serde_json::from_str(tamma_brain_core::sample::V1_1_0).expect("sample");
    pack["version"] = "1.1.5".into();
    let send = pack["workflows"]
        .as_array_mut()
        .expect("workflows")
        .iter_mut()
        .find(|w| w["workflow_id"] == "sample-main")
        .expect("sample-main")["stages"]
        .as_array_mut()
        .expect("stages")
        .iter_mut()
        .find(|s| s["stage_id"] == "send")
        .expect("send");
    send["on_denied"] = "complete".into();
    fixture.publish(
        2,
        &[
            ("sample@1.1.0", tamma_brain_core::sample::V1_1_0.to_string()),
            ("sample@1.1.5", pack.to_string()),
        ],
    );
    let t = InProcess::new(fixture, 1);
    let checks = run_contract(&t, &t.fixture.keys);
    assert!(
        checks.contains(&"denied actions → not_delivered"),
        "{checks:?}"
    );
}

#[test]
fn contract_in_process_across_many_instances() {
    // Every request lands on a different instance: nothing may depend on
    // per-instance memory.
    let t = InProcess::new(Fixture::new(), 5);
    run_contract(&t, &t.fixture.keys);
}

/// A run faster than the seat's rate limit waits as told and goes on.
#[test]
fn contract_waits_out_the_rate_limit() {
    let f = Fixture::with(|v| {
        v.insert("RATE_BURST".into(), "4".into());
        v.insert("RATE_PER_SECOND".into(), "2".into());
    });
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 1;
    run_contract(&t, &t.fixture.keys);
}

/// The deploy runs this contract against whatever the flow store makes
/// active, so it must pass on the newest pack too.
#[test]
fn contract_passes_on_the_newest_pack() {
    let mut f = Fixture::new();
    f.publish(
        1,
        &[
            ("sample@1.1.1", sample::V1_1_1.to_string()),
            ("sample@1.1.0", sample::V1_1_0.to_string()),
        ],
    );
    f.keys.expected_pack = "sample@1.1.1".into();
    let t = InProcess::new(f, 2);
    run_contract(&t, &t.fixture.keys);
}

#[test]
fn lite_cancel_long_pause_and_long_event_log_work_end_to_end() {
    use serde_json::json;
    use tamma_brain_lite::SeatStorage;
    use tamma_brain_protocol::limits::MAX_RUN_EVENTS;

    let t = InProcess::new(Fixture::new(), 2);
    let k = &t.fixture.keys;
    let mut s = Seat::new(&t, k, "tenant-wud", "seat-1");
    assert_eq!(s.register().status, 201);

    // 1. Explicit `/v1/workflows/cancel` stops an active in-flight Lite run
    //    outside any human wait, replays idempotently, and blocks pre-cancel tokens.
    let start = s.start_v2("sample-main");
    let run = Cursor::from_start(&start);
    let c1 = s.post("/v1/workflows/cancel", json!({"run_token": run.run_token}));
    assert_eq!(c1.status, 200, "{}", c1.body);
    assert_eq!(c1.body["decision"]["kind"], "halt");
    assert_eq!(c1.body["decision"]["body"]["code"], "cancelled");
    let c2 = s.post("/v1/workflows/cancel", json!({"run_token": run.run_token}));
    assert_eq!(c2.status, 200);
    assert!(c2.replay);
    let stale = s.next(&run, receipt(&["plan"]));
    assert_eq!(stale.status, 409, "{}", stale.body);
    let ev = s.events(&c1.body["run_token"].to_value(), 0);
    assert_eq!(ev.status, 200, "{}", ev.body);
    assert_eq!(
        event_kinds(&ev.body).last().map(String::as_str),
        Some("run.finished")
    );

    // 2. Suspended run resumes past the old 1h step TTL and 24h run TTL
    //    (within the 48h HWM retention window), and pre-cancel tokens NEVER
    //    revive a cancelled run even after the 48h HWM record is evicted.
    let start2 = s.start_v2("sample-quick");
    let mut run2 = Cursor::from_start(&start2);
    t.advance(36 * 3_600_000);
    s.refresh(k);
    let resumed = s.respond(json!({
        "run_token": run2.run_token,
        "resume_state": "suspended",
    }));
    assert_eq!(resumed.status, 200, "{}", resumed.body);
    assert_eq!(run2.apply(&resumed), "execute");
    assert_eq!(run2.stage, "mend");

    // Advance past 48h HWM retention and fire retention alarms so HWM is
    // evicted; submitting the pre-cancel token from `run` (cancelled above)
    // must be rejected as expired, NEVER reviving a zombie run!
    t.advance(49 * 3_600_000);
    t.fire_alarms();
    s.refresh(k);
    let zombie = s.respond(json!({
        "run_token": run.run_token,
        "resume_state": "suspended",
    }));
    assert_eq!(zombie.status, 401, "{}", zombie.body);
    assert_eq!(zombie.body["code"], "run_token_expired", "{}", zombie.body);

    // 3. Event storage retains earliest + latest events past MAX_RUN_EVENTS
    //    AND keeps monotonic sequence across retention purges so existing
    //    `after_seq` cursors still see `run.finished`.
    let st = t.storage("tenant-wud/seat-1");
    let long_id = "run-long-events";
    let mk_ev = |kind: &str| -> tamma_brain_protocol::RunEvent {
        serde_json::from_value(json!({"seq": 0, "at_ms": 0, "kind": kind})).expect("ev")
    };
    assert_eq!(st.event_append(long_id, &mk_ev("run.started"), 1), Some(1));
    for i in 2..=300u32 {
        let kind = if i == 300 {
            "run.finished"
        } else {
            "stage.changed"
        };
        assert_eq!(
            st.event_append(long_id, &mk_ev(kind), u64::from(i)),
            Some(i)
        );
    }
    let all = st.events_after(long_id, 0);
    assert_eq!(all.len(), MAX_RUN_EVENTS);
    assert_eq!(all.first().expect("first").seq, 1);
    assert_eq!(all.first().expect("first").kind, "run.started");
    assert_eq!(all.last().expect("last").seq, 300);
    assert_eq!(all.last().expect("last").kind, "run.finished");
    let tail: Vec<u32> = st
        .events_after(long_id, 297)
        .into_iter()
        .map(|e| e.seq)
        .collect();
    assert_eq!(tail, vec![298, 299, 300]);

    // After retention purge deletes the old event rows, a later `run.finished`
    // continues monotonically at seq 301 so a client holding `after_seq = 300`
    // still observes it.
    assert!(st.purge(
        300 + tamma_brain_lite::retention::RETENTION.run_idle_ms + 1,
        &tamma_brain_lite::retention::RETENTION
    ));
    assert!(st.events_after(long_id, 0).is_empty());
    let post_purge_seq = st.event_append(
        long_id,
        &mk_ev("run.finished"),
        300 + tamma_brain_lite::retention::RETENTION.run_idle_ms + 10,
    );
    assert_eq!(post_purge_seq, Some(301));
    let seen = st.events_after(long_id, 300);
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].seq, 301);
    assert_eq!(seen[0].kind, "run.finished");

    // 4. Atomic Lite `(hwm, idem)` claim: a competing op on an already-claimed
    //    step fails atomically and leaves no cached entry behind.
    let idem = tamma_brain_lite::adapters::SeatIdempotency::new(st.clone(), 60_000);
    use tamma_brain_core::store::{IdemKey, IdemOutcome, IdempotencyStore, Op};
    let scope = [0x42; 16];
    let k_cancel = IdemKey {
        scope,
        step_seq: 3,
        op: Op::Cancel,
    };
    let k_respond = IdemKey {
        scope,
        step_seq: 3,
        op: Op::Respond,
    };
    assert_eq!(
        idem.store(k_cancel, [1; 32], std::sync::Arc::from(&b"cancel"[..]), 100),
        IdemOutcome::Miss
    );
    assert_eq!(
        idem.store(k_respond, [2; 32], std::sync::Arc::from(&b"resp"[..]), 101),
        IdemOutcome::Conflict
    );
    assert_eq!(idem.lookup(&k_respond, &[2; 32], 101), IdemOutcome::Miss);
    assert_eq!(idem.high_water(&scope, 0), Ok(Some(u32::MAX)));
}

/// Run the contract against a deployed Lite Worker.
///
/// ```text
/// LITE_CONTRACT_URL=https://...           base URL
/// LITE_CONTRACT_SEAT_KEY=<b64url seed>    test seat issuer key (32 bytes)
/// LITE_CONTRACT_SEAT_KID=<kid>            its key id
/// LITE_CONTRACT_ADMIN_TOKEN=<token>       optional
/// LITE_CONTRACT_PACK=reference@1.1.0      new runs start on this version, or on a
///                                         newer one published meanwhile
/// LITE_CONTRACT_FLOWS=<id>,<id>           its flows to run: one that ends in a
///                                         push, and any other one
/// ```
fn http_keys() -> ClientKeys {
    // The live flows, not the sample: only their ids are known here.
    let flows =
        std::env::var("LITE_CONTRACT_FLOWS").unwrap_or_else(|_| "issue-to-pr,bugfix-fast".into());
    let (main_flow, other_flow) = flows.split_once(',').expect("LITE_CONTRACT_FLOWS: two ids");
    let seed: [u8; 32] = std::env::var("LITE_CONTRACT_SEAT_KEY")
        .ok()
        .and_then(|s| b64d(s.trim()))
        .and_then(|b| b.try_into().ok())
        .expect("LITE_CONTRACT_SEAT_KEY: base64url 32-byte seed");
    ClientKeys {
        seat_signer: SigningKey::from_bytes(&seed),
        seat_kid: std::env::var("LITE_CONTRACT_SEAT_KID").expect("LITE_CONTRACT_SEAT_KID"),
        issuer: std::env::var("LITE_CONTRACT_ISSUER").unwrap_or_else(|_| ISSUER.into()),
        audience: std::env::var("LITE_CONTRACT_AUDIENCE").unwrap_or_else(|_| AUDIENCE.into()),
        admin_token: std::env::var("LITE_CONTRACT_ADMIN_TOKEN").ok(),
        expected_pack: std::env::var("LITE_CONTRACT_PACK")
            .unwrap_or_else(|_| "reference@1.1.0".into()),
        main_flow: main_flow.into(),
        other_flow: other_flow.into(),
    }
}

#[test]
fn contract_over_http() {
    let Ok(url) = std::env::var("LITE_CONTRACT_URL") else {
        eprintln!("LITE_CONTRACT_URL not set; skipping");
        return;
    };
    let keys = http_keys();
    let t = Http::new(&url);
    for check in run_contract(&t, &keys) {
        println!("PASS {check}");
    }
}

/// Wait until Lite, reached through the router (`LITE_ROUTER_WARMUP_URL`),
/// accepts the contract seat key. A redeploy replaces a live Lite version, and
/// the edge can keep serving the previous one (without the per-run key) for a
/// short while, so Lite (or Hetzner, if Lite errors and the router falls back)
/// refuses the seat. Requires `WARM_STREAK` registrations in a row to succeed,
/// polling for up to `LITE_ROUTER_WARMUP_SECS` (default 180).
#[test]
fn router_warmup() {
    let Ok(url) = std::env::var("LITE_ROUTER_WARMUP_URL") else {
        eprintln!("LITE_ROUTER_WARMUP_URL not set; skipping");
        return;
    };
    let secs: u64 = std::env::var("LITE_ROUTER_WARMUP_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(180);
    let keys = http_keys();
    let t = Http::new(&url);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    const WARM_STREAK: u32 = 3;
    let mut tries = 0u32;
    let mut streak = 0u32;
    loop {
        tries += 1;
        let tenant = unique("warm");
        let r = Seat::new(&t, &keys, &tenant, "seat-warm").register();
        if r.status == 201 {
            streak += 1;
            if streak >= WARM_STREAK {
                println!(
                    "Lite accepts the contract key ({WARM_STREAK} in a row, {tries} attempts)"
                );
                return;
            }
        } else {
            streak = 0;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Lite still refuses the contract key after {secs}s ({tries} attempts); last: {} {}",
            r.status,
            r.body
        );
        std::thread::sleep(std::time::Duration::from_secs(3));
    }
}

/// The router (`LITE_ROUTER_URL`) in front of Lite and Hetzner: the Lite
/// contract passes through it, and anything not positively Lite reaches
/// Hetzner, which does not trust the staging test seat key.
#[test]
fn router_over_http() {
    let Ok(url) = std::env::var("LITE_ROUTER_URL") else {
        eprintln!("LITE_ROUTER_URL not set; skipping");
        return;
    };
    let mut keys = http_keys();
    // Admin revoke through the router is checked separately below: the
    // shared contract revokes a seat Hetzner does not know.
    let admin = keys.admin_token.take();
    let t = Http::new(&url);
    for check in run_contract(&t, &keys) {
        println!("PASS via router: {check}");
    }
    if let Some(admin) = admin {
        let tenant = unique("ra");
        let c = Seat::new(&t, &keys, &tenant, "seat-c");
        assert_eq!(c.register().status, 201);
        let r = common::to_resp(t.send(tamma_brain_lite::LiteRequest {
            method: "POST".into(),
            path: "/v1/devices/revoke".into(),
            headers: vec![
                ("authorization".into(), format!("Bearer {admin}")),
                ("content-type".into(), "application/json".into()),
            ],
            body: serde_json::to_vec(
                &serde_json::json!({"device_id": c.device_id, "tenant_id": tenant, "seat_id": "seat-c"}),
            )
            .expect("json"),
        }));
        // The device is on Lite, so Lite's revoke is the answer, whether or
        // not Hetzner accepts this admin token.
        assert_eq!(r.status, 200, "admin revoke via router: {}", r.body);
        assert_eq!(r.body["revoked"], true, "{}", r.body);
        assert_eq!(c.start_v2(&keys.main_flow).status, 401);
        println!("PASS via router: admin revoke");

        // Account deletion through the router: both engines must erase (Hetzner
        // never saw this seat, so its erase is a no-op that still answers 200).
        let e = Seat::new(&t, &keys, &tenant, "seat-e");
        assert_eq!(e.register().status, 201);
        let erase = |bearer: &str| {
            common::to_resp(
                t.send(tamma_brain_lite::LiteRequest {
                    method: "POST".into(),
                    path: "/v1/seats/erase".into(),
                    headers: vec![
                        ("authorization".into(), format!("Bearer {bearer}")),
                        ("content-type".into(), "application/json".into()),
                    ],
                    body: serde_json::to_vec(
                        &serde_json::json!({"tenant_id": tenant, "seat_id": "seat-e"}),
                    )
                    .expect("json"),
                }),
            )
        };
        let r = erase(&e.bearer);
        assert_eq!(
            r.status, 401,
            "seat bearer erased its seat via router: {}",
            r.body
        );
        // A 503 CELL.UNAVAILABLE means an Elsa cell did not confirm, e.g. while
        // deploy-hetzner restarts the cells. The answer says "retry", so the
        // contract retries as a client would, for up to about 3 minutes.
        let mut r = erase(&admin);
        for _ in 0..36 {
            if !(r.status == 503 && r.body["code"] == "CELL.UNAVAILABLE") {
                break;
            }
            let wait_ms = r.body["retry_after_ms"]
                .as_u64()
                .unwrap_or(5000)
                .min(10_000);
            println!("admin erase via router: 503, retrying in {wait_ms} ms");
            std::thread::sleep(std::time::Duration::from_millis(wait_ms));
            r = erase(&admin);
        }
        assert_eq!(r.status, 200, "admin erase via router: {}", r.body);
        assert_eq!(r.body["erased"], true, "{}", r.body);
        // Only the router says the erase is in the erasure log.
        assert_eq!(r.body["logged"], true, "{}", r.body);
        assert_eq!(e.start_v2(&keys.main_flow).status, 401);
        assert_eq!(e.other_device(&keys, "dev-e2").register().status, 403);
        println!("PASS via router: admin erases a seat on both engines");
        // deploy-lite.yml checks that the router logged this erase (synthetic
        // ids only) in the seat-erasure log.
        println!("ERASURE_LOG_PROBE {tenant}/seat-e");
    }

    // A paid seat goes to Hetzner (which rejects the test key) — Lite would
    // have registered it.
    let tenant = unique("rt");
    let paid = Seat::with_tier(&t, &keys, &tenant, "seat-pro", SeatTier::Pro, true);
    let r = paid.register();
    assert_eq!(r.status, 401, "paid seat should reach Hetzner: {}", r.body);
    println!("PASS via router: paid seat → Hetzner");

    // The same paid seat that chooses Lite by path reaches Lite (which trusts
    // the contract key), and its run stays on Lite by its run token.
    let r = paid.post(
        tamma_brain_protocol::LITE_REGISTER_DEVICE_PATH,
        serde_json::json!({"device_id": paid.device_id,
            "public_key": tamma_brain_core::util::b64e(paid.device.verifying_key().as_bytes())}),
    );
    assert_eq!(
        r.status, 201,
        "paid seat choosing Lite (register): {}",
        r.body
    );
    let r = paid.post(
        tamma_brain_protocol::LITE_START_PATH,
        serde_json::json!({"workflow_id": keys.main_flow, "issue": common::issue(), "protocol_version": "v2"}),
    );
    assert_eq!(r.status, 200, "paid seat choosing Lite (start): {}", r.body);
    let mut run = common::Cursor::from_start(&r);
    let (kind, r) = run.step(&paid, common::receipt(&["plan"]));
    assert_eq!(
        kind, "execute",
        "paid seat's Lite run (next-step): {}",
        r.body
    );
    println!("PASS via router: paid seat that chooses Lite → Lite");

    // A Hetzner run token (key id 1) goes to Hetzner.
    let free = Seat::new(&t, &keys, &tenant, "seat-free");
    assert_eq!(free.register().status, 201);
    let mut raw = vec![1u8];
    raw.extend_from_slice(&[0u8; 64]);
    let hetzner_token = format!("v1.{}", tamma_brain_core::util::b64e(&raw));
    let r = free.events(&serde_json::Value::String(hetzner_token), 0);
    assert_eq!(
        r.status, 401,
        "kid 1 token should reach Hetzner: {}",
        r.body
    );
    println!("PASS via router: Hetzner token → Hetzner");

    // Plain pass-through.
    let r = t.send(tamma_brain_lite::LiteRequest {
        method: "GET".into(),
        path: "/healthz".into(),
        ..Default::default()
    });
    assert_eq!(r.status, 200);
    assert_healthz_ok(&r);
    println!("PASS via router: GET /healthz → Hetzner");
}

#[test]
fn a_failed_check_prints_no_value_of_the_answer() {
    let shown = |v: Value| {
        let b = Body::from(v);
        assert_eq!(format!("{b}"), format!("{b:?}"));
        b.to_string()
    };
    let step = shown(json!({"run_token": "tok-1", "decision": {"body": "text"}}));
    assert_eq!(step, r#"a body with ["decision", "run_token"]"#);
    assert_eq!(
        shown(json!({"code": "rate_limited", "message": "m"})),
        "code rate_limited"
    );
    assert!(!shown(json!({"code": "two words"})).contains("words"));
    assert!(!shown(json!("text")).contains("text"));
    let edge: Value = serde_json::from_str(EDGE_LAG).expect("json");
    assert_eq!(shown(edge), EDGE_LAG);

    let panic_text = |f: fn()| -> String {
        let err = std::panic::catch_unwind(f).expect_err("expected panic");
        if let Some(s) = err.downcast_ref::<String>() {
            s.clone()
        } else if let Some(s) = err.downcast_ref::<&str>() {
            (*s).to_string()
        } else {
            String::new()
        }
    };

    // 1. Indexing Body must not yield an unredacted value in panic output (events list).
    let ev_panic = panic_text(|| {
        let b = Body::from(json!({
            "events": [{"seq": 1, "kind": "stage.changed", "summary": "SECRET_EVENT_TEXT_123"}]
        }));
        assert_eq!(b["events"], json!([]));
    });
    assert!(
        !ev_panic.contains("SECRET_EVENT_TEXT_123"),
        "events list leaked into panic: {ev_panic}"
    );

    // 2. Indexing Body for run ids must not leak them into panic output.
    let id_panic = panic_text(|| {
        let b1 = Body::from(json!({"run_id": "SECRET_RUN_ID_ALPHA"}));
        let b2 = Body::from(json!({"run_id": "SECRET_RUN_ID_BETA"}));
        assert_eq!(b1["run_id"], b2["run_id"]);
    });
    assert!(
        !id_panic.contains("SECRET_RUN_ID_ALPHA") && !id_panic.contains("SECRET_RUN_ID_BETA"),
        "run ids leaked into panic: {id_panic}"
    );

    // 3. Real assertion helpers used by contract & router checks (events, run ids, health body).
    let ev_helper_panic = panic_text(|| {
        let tail = Resp {
            status: 200,
            body: Body::from(json!({"events": [{"summary": "SECRET_TAIL_EVENT_456"}]})),
            replay: false,
        };
        assert_empty_events(&tail);
    });
    assert!(
        !ev_helper_panic.contains("SECRET_TAIL_EVENT_456"),
        "events helper leaked value into panic: {ev_helper_panic}"
    );

    let id_helper_panic = panic_text(|| {
        let s1 = Resp {
            status: 200,
            body: Body::from(json!({"run_id": "SECRET_ID_ONE"})),
            replay: false,
        };
        let s2 = Resp {
            status: 200,
            body: Body::from(json!({"run_id": "SECRET_ID_TWO"})),
            replay: false,
        };
        assert_same_run_id(&s1, &s2);
    });
    assert!(
        !id_helper_panic.contains("SECRET_ID_ONE") && !id_helper_panic.contains("SECRET_ID_TWO"),
        "run id helper leaked value into panic: {id_helper_panic}"
    );

    let health_panic = panic_text(|| {
        let r = tamma_brain_lite::LiteResponse {
            status: 200,
            headers: vec![],
            body: b"SECRET_HEALTH_BODY_789".to_vec(),
        };
        assert_healthz_ok(&r);
    });
    assert!(
        !health_panic.contains("SECRET_HEALTH_BODY_789") && !health_panic.contains("83, 69, 67"),
        "health body leaked value into panic: {health_panic}"
    );
}
