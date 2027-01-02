//! End-to-end `ElsaCellBackend` tests against real loopback mock Desktop and
//! SaaS Elsa cells (`axum` servers speaking h2c), covering strict pool
//! isolation, HMAC service auth, pin-on-start routing, scale-out, drain,
//! watermarking and Elsa-internal hiding.

mod common;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, StatusCode};
use common::{cell::*, *};
use serde_json::{json, Value};
use tamma_brain_core::cells::{CellDirectory, CellServiceKey, SignedRequest};
use tamma_brain_protocol::{
    admin::AdminRegisterCellRequest,
    internal::{
        InternalCellDecision, HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID, HEADER_TS,
        PATH_CANCEL, PATH_ERASE_SEAT, PATH_EVALUATE, PATH_NEXT_STEP, PATH_RESPOND, PATH_START,
    },
    CellPool, EscalationDirective, HaltCode, HaltReason, SeatTier,
};
use tamma_brain_server::backend::{build_cell_http_client, ElsaCellSettings, EraseRetry};

struct Topology {
    h: Harness,
    desktop: Vec<MockCell>,
    saas: Vec<MockCell>,
    desktop_material: Vec<u8>,
    saas_material: Vec<u8>,
    cells: Arc<CellDirectory>,
}

impl Topology {
    /// Another gateway replica in front of the same cells, with `replica`'s
    /// keys (a run-token key rotation, say).
    fn replica(&self, replica: ReplicaIdentity) -> Harness {
        self.replica_with(replica, None)
    }

    /// [`Topology::replica`], sharing `idempotency` (as Redis is shared).
    fn replica_with(
        &self,
        replica: ReplicaIdentity,
        idempotency: Option<Arc<dyn tamma_brain_core::store::IdempotencyStore>>,
    ) -> Harness {
        let http = build_cell_http_client(Duration::from_secs(1), Duration::from_secs(3), true)
            .expect("http");
        let mut settings = ElsaCellSettings::new(http);
        settings.desktop_key = CellServiceKey::new(&self.desktop_material);
        settings.saas_key = CellServiceKey::new(&self.saas_material);
        Harness::with(Options {
            cell_settings: Some(settings),
            cells: self.cells.clone(),
            replica: Some(replica),
            idempotency,
            ..Options::default()
        })
    }
}

async fn topology_with(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    gateway_desktop_material: Option<Vec<u8>>,
) -> Topology {
    topology_on(
        desktop_ids,
        saas_ids,
        gateway_desktop_material,
        Arc::new(CellDirectory::default()),
        None,
    )
    .await
}

/// A topology whose tenant pins live in `cells` (e.g. Redis-backed), with
/// the gateway's other stores in `redis` when given.
async fn topology_on(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    gateway_desktop_material: Option<Vec<u8>>,
    cells: Arc<CellDirectory>,
    redis: Option<tamma_brain_redis::RedisStores>,
) -> Topology {
    topology_keys(
        desktop_ids,
        saas_ids,
        gateway_desktop_material,
        cells,
        redis,
        true,
    )
    .await
}

/// [`topology_on`], optionally without the gateway's SaaS service key.
async fn topology_keys(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    gateway_desktop_material: Option<Vec<u8>>,
    cells: Arc<CellDirectory>,
    redis: Option<tamma_brain_redis::RedisStores>,
    with_saas_key: bool,
) -> Topology {
    topology_opts(
        desktop_ids,
        saas_ids,
        gateway_desktop_material,
        with_saas_key,
        Options {
            cells,
            redis,
            ..Options::default()
        },
    )
    .await
}

/// [`topology_keys`] on top of `base` (its keys, stores and cell
/// directory); the cells and their settings are added here.
async fn topology_opts(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    gateway_desktop_material: Option<Vec<u8>>,
    with_saas_key: bool,
    base: Options,
) -> Topology {
    let cells = base.cells.clone();
    let (_, desktop_material) = CellServiceKey::generate();
    let (_, saas_material) = CellServiceKey::generate();
    let mut desktop = Vec::new();
    for id in desktop_ids {
        let m = MockCell::spawn(id, CellPool::Desktop, &desktop_material);
        cells
            .register_cell(&m.registration())
            .expect("register desktop");
        desktop.push(m);
    }
    let mut saas = Vec::new();
    for id in saas_ids {
        let m = MockCell::spawn(id, CellPool::Saas, &saas_material);
        cells
            .register_cell(&m.registration())
            .expect("register saas");
        saas.push(m);
    }
    let http =
        build_cell_http_client(Duration::from_secs(1), Duration::from_secs(3), true).expect("http");
    let mut settings = ElsaCellSettings::new(http);
    let gw_desktop = gateway_desktop_material.unwrap_or_else(|| desktop_material.clone());
    settings.desktop_key = CellServiceKey::new(&gw_desktop);
    if with_saas_key {
        settings.saas_key = CellServiceKey::new(&saas_material);
    }
    // Fast `seat_busy` retries for the erase tests.
    settings.erase_retry = EraseRetry {
        max_attempts: 4,
        first_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(40),
        deadline: Duration::from_secs(3),
    };
    let h = Harness::with(Options {
        cell_settings: Some(settings),
        ..base
    });
    for m in desktop.iter().chain(saas.iter()) {
        m.set_clock(h.clock());
    }
    Topology {
        h,
        desktop,
        saas,
        desktop_material,
        saas_material,
        cells,
    }
}

async fn topology(desktop_ids: &[&str], saas_ids: &[&str]) -> Topology {
    topology_with(desktop_ids, saas_ids, None).await
}

fn stage_of(r: &Resp) -> (u64, String) {
    (
        r.body["directive"]["step_seq"].as_u64().expect("seq"),
        r.body["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    )
}

#[tokio::test]
async fn desktop_and_saas_never_cross_pools() {
    let t = topology(&["desktop-cell-1", "desktop-cell-2"], &["saas-cell-1"]).await;
    for i in 0..6 {
        let tenant = format!("tenant-{i}");
        let d = t.h.client_on(&tenant, "seat-d", CellPool::Desktop).await;
        let s = t.h.client_on(&tenant, "seat-s", CellPool::Saas).await;
        let rd = d.start("single-issue-cycle").await;
        assert_eq!(rd.status, StatusCode::OK, "{}", rd.body);
        let rs = s.start("single-issue-cycle").await;
        assert_eq!(rs.status, StatusCode::OK, "{}", rs.body);
        // Drive both runs to completion.
        for (c, r) in [(&d, rd), (&s, rs)] {
            let mut cur = Cursor::from_start(&r);
            assert_eq!(cur.step(c, receipt(&["plan"])).await.0, "execute");
            assert_eq!(cur.step(c, receipt(&["patch"])).await.0, "complete");
        }
    }
    let saas_hits: Vec<_> = t.saas.iter().flat_map(|m| m.hits()).collect();
    let desktop_hits: Vec<_> = t.desktop.iter().flat_map(|m| m.hits()).collect();
    assert_eq!(saas_hits.len(), 6 * 3);
    assert_eq!(desktop_hits.len(), 6 * 3);
    for hit in &saas_hits {
        assert_eq!(hit.body["caller"]["pool"], "saas");
        assert_eq!(hit.body["caller"]["seat_id"], "seat-s");
    }
    for hit in &desktop_hits {
        assert_eq!(hit.body["caller"]["pool"], "desktop");
        assert_eq!(hit.body["caller"]["seat_id"], "seat-d");
    }
    // Both Desktop cells were used (least-loaded placement).
    assert!(t.desktop.iter().all(|m| m.hit_count() > 0));
    // No cell ever had to refuse wrong-pool or badly signed traffic.
    assert!(t
        .desktop
        .iter()
        .chain(t.saas.iter())
        .all(|m| m.rejected() == 0));
}

#[tokio::test]
async fn cross_pool_run_token_is_rejected_with_pool_mismatch() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    // Same tenant, seat and device; two bearers for different surfaces.
    let desktop = t.h.client_on("tenant-x", "seat-1", CellPool::Desktop).await;
    let saas = desktop.on_surface(CellPool::Saas);

    let started = saas.start("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let (seq, stage) = stage_of(&started);
    let token = started.body["run_token"].clone();
    let desktop_before = t.desktop[0].hit_count();
    let saas_before = t.saas[0].hit_count();

    // SaaS-pinned token resumed from Desktop.
    let r = desktop.next(&token, seq, &stage, receipt(&["plan"])).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["code"], "CELL.POOL_MISMATCH");
    for path in ["/v1/workflows/evaluate", "/v1/orc/decide"] {
        let body = if path.ends_with("evaluate") {
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided"})
        } else {
            json!({"run_token": token, "providers": []})
        };
        let r = desktop.post(path, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(r.body["code"], "CELL.POOL_MISMATCH");
    }
    // ...and the reverse direction.
    let dstart = desktop.start("single-issue-cycle").await;
    let (dseq, dstage) = stage_of(&dstart);
    let r = saas
        .next(&dstart.body["run_token"], dseq, &dstage, receipt(&["plan"]))
        .await;
    assert_eq!(r.body["code"], "CELL.POOL_MISMATCH");

    // Rejected before any cell was contacted.
    assert_eq!(t.desktop[0].hit_count(), desktop_before + 1, "only dstart");
    assert_eq!(t.saas[0].hit_count(), saas_before);
    // The right surface still works.
    let ok = saas.next(&token, seq, &stage, receipt(&["plan"])).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
}

#[tokio::test]
async fn run_token_hides_elsa_internals_and_briefs_are_watermarked_per_seat() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let a = t.h.client_on("tenant-w", "seat-a", CellPool::Desktop).await;
    let b = t.h.client_on("tenant-w", "seat-b", CellPool::Desktop).await;
    let ra = a.start("single-issue-cycle").await;
    let rb = b.start("single-issue-cycle").await;
    assert_eq!(ra.status, StatusCode::OK, "{}", ra.body);

    let mut cur = Cursor::from_start(&ra);
    let (_, step2) = cur.step(&a, receipt(&["plan"])).await;
    let internals = t.desktop[0].internals();
    assert!(!internals.is_empty());
    for raw in [&ra.raw, &rb.raw, &step2.raw] {
        let text = String::from_utf8_lossy(raw);
        for internal_id in &internals {
            assert!(!text.contains(internal_id.as_str()), "leaked Elsa internal");
        }
        assert!(!text.contains("elsa-"), "no Elsa instance ids in responses");
        assert!(!text.contains("bookmark"), "no bookmarks in responses");
        assert!(!text.contains("desktop-cell"), "no cell ids in responses");
    }

    let brief_a = ra.body["directive"]["compiled_brief"]
        .as_str()
        .expect("brief");
    let brief_b = rb.body["directive"]["compiled_brief"]
        .as_str()
        .expect("brief");
    assert!(
        brief_a.contains(MOCK_BRIEF_MARKER),
        "Elsa content preserved"
    );
    assert!(brief_a.contains("## Working agreements"));
    let wm = t.h.state.engine.watermarker();
    let who = wm.attribute(brief_a).expect("attributed");
    assert_eq!(
        (who.tenant_id.as_str(), who.seat_id.as_str()),
        ("tenant-w", "seat-a")
    );
    assert_eq!(wm.attribute(brief_b).expect("b").seat_id, "seat-b");
    assert_ne!(
        ra.body["directive"]["watermark_id"],
        rb.body["directive"]["watermark_id"]
    );
    // Gateway-derived ids and hashes, not Elsa's.
    let step_id = ra.body["directive"]["step_id"].as_str().expect("id");
    assert!(step_id.starts_with("stp_"));
    assert_eq!(
        ra.body["directive"]["directive_hash"]
            .as_str()
            .expect("hash")
            .len(),
        64
    );
    assert_eq!(ra.body["pack_version"], "tamma-elsa@46");
    // The cell received the sealed cursor back, verbatim.
    let hits = t.desktop[0].hits();
    let next_hit = hits
        .iter()
        .find(|h| h.path.ends_with("next-step"))
        .expect("next");
    assert!(next_hit.body["elsa_instance_id"]
        .as_str()
        .expect("id")
        .starts_with("elsa-desktop-"));
    assert!(next_hit.body["bookmark_token"]
        .as_str()
        .expect("bm")
        .starts_with("bookmark-"));
}

#[tokio::test]
async fn sub_workflows_route_to_the_parents_pinned_cell_even_while_draining() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c = t.h.client_on("tenant-f", "seat-1", CellPool::Desktop).await;
    let r = c.start("fanout-review").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mut parent = Cursor::from_start(&r);
    let (kind, spawn) = parent.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows");

    // Scale out and drain the parent's cell before children run.
    let extra = MockCell::spawn("desktop-cell-2", CellPool::Desktop, &t.desktop_material);
    extra.set_clock(t.h.clock());
    let reg_resp =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(serde_json::to_value(extra.registration()).expect("json")),
        )
        .await;
    assert_eq!(reg_resp.status, StatusCode::CREATED);
    let drained =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/drain",
            Some(json!({"cell_id": "desktop-cell-1"})),
        )
        .await;
    assert_eq!(drained.status, StatusCode::OK);

    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .clone();
    assert_eq!(children.len(), 2);
    let mut summaries = Vec::new();
    for ch in &children {
        let text = ch.to_string();
        assert!(!text.contains("elsa-") && !text.contains("bookmark"));
        assert!(t
            .h
            .state
            .engine
            .watermarker()
            .attribute(ch["directive"]["compiled_brief"].as_str().expect("brief"))
            .is_some());
        let mut cur = Cursor {
            run_token: ch["child_run_token"].clone(),
            step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
            stage: ch["directive"]["stage_id"]
                .as_str()
                .expect("stage")
                .to_string(),
        };
        let (k, done) = cur.step(&c, receipt(&["review"])).await;
        assert_eq!(k, "complete");
        summaries.push(json!({
            "child_run_id": ch["child_run_id"],
            "outcome": "completed",
            "completion_proof": done.body["run_token"],
        }));
    }
    let mut fan_in = receipt(&[]);
    fan_in["child_summaries"] = Value::Array(summaries);
    let (k, _) = parent.step(&c, fan_in).await;
    assert_eq!(k, "complete");

    // Every request of the run tree (start, spawn, 2 children, fan-in) hit
    // the original cell; the new cell saw nothing.
    assert_eq!(t.desktop[0].hit_count(), 5);
    assert_eq!(extra.hit_count(), 0);
    // New runs now land on the new cell.
    let r2 = c.start("single-issue-cycle").await;
    assert_eq!(r2.status, StatusCode::OK);
    assert_eq!(extra.hit_count(), 1);
}

#[tokio::test]
async fn scale_out_keeps_pins_and_drain_lets_in_flight_runs_finish() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let a = t.h.client_on("tenant-a", "seat-1", CellPool::Desktop).await;
    let run_a = a.start("single-issue-cycle").await;
    assert_eq!(run_a.status, StatusCode::OK);
    let mut cur_a = Cursor::from_start(&run_a);

    let cell2 = MockCell::spawn("desktop-cell-2", CellPool::Desktop, &t.desktop_material);
    cell2.set_clock(t.h.clock());
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(serde_json::to_value(cell2.registration()).expect("json")),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);

    // Existing tenant keeps its pinned cell; a new tenant fills the new cell.
    let c1_before = t.desktop[0].hit_count();
    assert_eq!(a.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(t.desktop[0].hit_count(), c1_before + 1);
    assert_eq!(cell2.hit_count(), 0);
    let b = t.h.client_on("tenant-b", "seat-1", CellPool::Desktop).await;
    assert_eq!(b.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(cell2.hit_count(), 1);

    // Drain cell 1: the in-flight run continues there...
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/drain",
            Some(json!({"cell_id": "desktop-cell-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let c1_before = t.desktop[0].hit_count();
    assert_eq!(cur_a.step(&a, receipt(&["plan"])).await.0, "execute");
    assert_eq!(t.desktop[0].hit_count(), c1_before + 1);
    // ...while the tenant's new runs migrate to cell 2.
    assert_eq!(a.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(cell2.hit_count(), 2);

    // Offline: the pinned in-flight run gets 503 + Retry-After, never
    // silently re-routed to another cell.
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/offline",
            Some(json!({"cell_id": "desktop-cell-1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    let c2_before = cell2.hit_count();
    let r = a
        .next(
            &cur_a.run_token,
            cur_a.step_seq,
            &cur_a.stage,
            receipt(&["patch"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
    assert!(r.headers.get("retry-after").is_some());
    assert_eq!(cell2.hit_count(), c2_before);

    // The SaaS pool was never touched by any of this.
    assert_eq!(t.saas[0].hit_count(), 0);
    let list = t.h.admin(Method::GET, "/v1/admin/cells", None).await;
    let cells = list.body["cells"].as_array().expect("cells");
    let status = |id: &str| {
        cells
            .iter()
            .find(|c| c["cell_id"] == id)
            .map(|c| c["status"].clone())
            .expect("cell")
    };
    assert_eq!(status("desktop-cell-1"), "offline");
    assert_eq!(status("desktop-cell-2"), "active");
    assert_eq!(status("saas-cell-1"), "active");

    let text = String::from_utf8(t.h.get("/v1/metrics").await.raw).expect("utf8");
    assert!(text.contains("tamma_brain_cell_failures_total 1"));
}

#[tokio::test]
async fn free_tier_is_blocked_before_any_cell_traffic() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    for surface in [CellPool::Desktop, CellPool::Saas] {
        for (tier, ai) in [(SeatTier::Free, true), (SeatTier::Pro, false)] {
            let mut c = t.h.unregistered("tenant-free", "seat-free", tier, ai);
            c.bearer = t.h.bearer_on("tenant-free", "seat-free", tier, ai, surface);
            for path in [
                "/v1/workflows/start",
                "/v1/workflows/next-step",
                "/v1/workflows/respond",
                "/v1/workflows/events",
                "/v1/workflows/evaluate",
                "/v1/orc/decide",
            ] {
                let r = c
                    .post(
                        path,
                        json!({"workflow_id": "single-issue-cycle", "issue": issue()}),
                    )
                    .await;
                assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
                assert_eq!(r.body["code"], "ENTITLEMENT.TAMMA_AI_REQUIRED");
            }
        }
    }
    assert_eq!(t.desktop[0].hit_count(), 0);
    assert_eq!(t.saas[0].hit_count(), 0);
    assert_eq!(t.desktop[0].rejected() + t.saas[0].rejected(), 0);
}

#[tokio::test]
async fn cells_enforce_hmac_and_pool_header() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let http = build_cell_http_client(Duration::from_secs(1), Duration::from_secs(3), false)
        .expect("http");
    let body = br#"{"run_id":"r","caller":{"tenant_id":"t","seat_id":"s","seat_tier":"pro","pool":"desktop"},"workflow_id":"w","issue":{"title":"x"}}"#;
    let desktop_key = CellServiceKey::new(&t.desktop_material).expect("key");
    let send = |cell: &MockCell, pool: &str, cell_id: &str, sig: Option<(u64, String)>| {
        let mut req = http
            .post(format!("{}{}", cell.base_url, PATH_START))
            .header("content-type", "application/json")
            .header(HEADER_POOL, pool)
            .header(HEADER_CELL_ID, cell_id)
            .header(HEADER_TENANT_ID, "t")
            .body(body.to_vec());
        if let Some((ts, s)) = sig {
            req = req.header(HEADER_TS, ts.to_string()).header(HEADER_SIG, s);
        }
        req.send()
    };
    let sign = |pool: CellPool, cell_id: &str| {
        let s = desktop_key.sign(
            &SignedRequest {
                method: "POST",
                path: PATH_START,
                pool,
                cell_id,
                tenant_id: "t",
                body,
            },
            t.h.now(),
        );
        Some((s.ts_ms, s.sig))
    };
    let d = &t.desktop[0];
    let s = &t.saas[0];
    // Correctly signed direct request is accepted (control).
    let ok = send(
        d,
        "desktop",
        "desktop-cell-1",
        sign(CellPool::Desktop, "desktop-cell-1"),
    )
    .await
    .expect("send");
    assert_eq!(ok.status().as_u16(), 200);
    // Unsigned.
    let r = send(d, "desktop", "desktop-cell-1", None)
        .await
        .expect("send");
    assert_eq!(r.status().as_u16(), 401);
    // Wrong pool header on a Desktop cell (even with a "valid" saas-pool sig
    // made with the desktop key).
    let r = send(
        d,
        "saas",
        "desktop-cell-1",
        sign(CellPool::Saas, "desktop-cell-1"),
    )
    .await
    .expect("send");
    assert_eq!(r.status().as_u16(), 403);
    // Desktop key cannot drive the SaaS cell.
    let r = send(
        s,
        "saas",
        "saas-cell-1",
        sign(CellPool::Saas, "saas-cell-1"),
    )
    .await
    .expect("send");
    assert_eq!(r.status().as_u16(), 401);
    // Signature for a different cell id.
    let r = send(
        d,
        "desktop",
        "desktop-cell-1",
        sign(CellPool::Desktop, "desktop-cell-9"),
    )
    .await
    .expect("send");
    assert_eq!(r.status().as_u16(), 401);
    assert_eq!(d.rejected(), 3);
    assert_eq!(s.rejected(), 1);

    // A gateway holding the wrong Desktop key is refused by the cell and the
    // client sees a clean 502.
    let (_, wrong) = CellServiceKey::generate();
    let bad = topology_with(&["desktop-cell-1"], &[], Some(wrong)).await;
    let c = bad
        .h
        .client_on("tenant-k", "seat-1", CellPool::Desktop)
        .await;
    let r = c.start("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR");
    assert_eq!(bad.desktop[0].rejected(), 1);
    assert_eq!(bad.desktop[0].hit_count(), 0);
}

#[tokio::test]
async fn upstream_failures_map_to_502_and_503() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let c = t.h.client_on("tenant-u", "seat-1", CellPool::Desktop).await;
    t.desktop[0].fail_next_with(500);
    let r = c.start("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY);
    assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR");
    assert!(!r.raw.is_empty() && !String::from_utf8_lossy(&r.raw).contains("127.0.0.1"));
    t.desktop[0].fail_next_with(503);
    let r = c.start("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
    assert!(r.headers.get("retry-after").is_some());
    // Unknown workflow on the cell.
    let r = c.start("unknown-workflow").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Evaluate and orc are forwarded to the pinned cell.
    let started = c.start("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK);
    let token = &started.body["run_token"];
    let ev = c
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided"}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    assert_eq!(ev.body["protocol_version"], "v1");
    assert_eq!(ev.body["verdict"], "pass");
    let orc = c
        .post(
            "/v1/orc/decide",
            json!({"run_token": token, "providers": []}),
        )
        .await;
    assert_eq!(orc.status, StatusCode::OK, "{}", orc.body);
    assert_eq!(orc.body["rationale_code"], "elsa_policy");
    assert_eq!(orc.body["stage_id"], "plan");

    // A cell that is unreachable (closed port) is a 503, not a hang.
    let dead = Arc::new(CellDirectory::default());
    dead.register_cell(&AdminRegisterCellRequest {
        cell_id: "desktop-dead".into(),
        pool: CellPool::Desktop,
        base_url: "http://127.0.0.1:9".into(),
        region: String::new(),
        weight: 1,
        max_tenants: 0,
    })
    .expect("reg");
    let http = build_cell_http_client(Duration::from_millis(300), Duration::from_secs(1), true)
        .expect("http");
    let mut settings = ElsaCellSettings::new(http);
    settings.desktop_key = Some(CellServiceKey::generate().0);
    let h = Harness::with(Options {
        cell_settings: Some(settings),
        cells: dead,
        ..Options::default()
    });
    let c = h.client_on("tenant-d", "seat-1", CellPool::Desktop).await;
    let r = c.start("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
    // SaaS pool has no cells at all: no fallback to Desktop.
    let s = h.client_on("tenant-d", "seat-2", CellPool::Saas).await;
    let r = s.start("single-issue-cycle").await;
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
}

#[tokio::test]
async fn admin_cell_api_is_authenticated_and_validated() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    // Seat bearers cannot reach admin endpoints.
    let c = t.h.client_on("tenant-a", "seat-1", CellPool::Desktop).await;
    let r = c
        .post(
            "/v1/admin/cells/drain",
            json!({"cell_id": "desktop-cell-1"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    // Moving a cell to the other pool is refused.
    let r = t
        .h
        .admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(json!({"cell_id": "desktop-cell-1", "pool": "saas", "base_url": "http://x.internal"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    // Credentials in URLs are refused.
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(
                json!({"cell_id": "desktop-cell-3", "pool": "desktop", "base_url": "http://u:p@x"}),
            ),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/offline",
            Some(json!({"cell_id": "nope"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let list = t.h.admin(Method::GET, "/v1/admin/cells", None).await;
    let cells = list.body["cells"].as_array().expect("cells");
    assert_eq!(cells.len(), 2);
    assert_eq!(cells[0]["pool"], "desktop");
    assert_eq!(cells[1]["pool"], "saas");
    assert_eq!(cells[0]["weight"], 100);
    assert_eq!(
        t.h.get("/readyz").await.status,
        StatusCode::OK,
        "ready with active cells"
    );
    // The cells have the flows, so the gateway has no packs.
    let packs = t.h.admin(Method::GET, "/v1/admin/packs", None).await;
    assert_eq!(packs.body["packs"], json!([]));
}

#[tokio::test]
async fn respond_and_events_enforce_seat_pool_and_wait_lifecycle() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-h", "seat-owner", CellPool::Desktop)
            .await;
    let other_seat =
        t.h.client_on("tenant-h", "seat-other", CellPool::Desktop)
            .await;
    let wrong_pool = owner.on_surface(CellPool::Saas);

    // Opt into protocol v2 to receive await_human, wait_expired, and not_delivered.
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(started.body["protocol_version"], "v2");
    let mut cur = Cursor::from_start(&started);

    // Calling respond without resume_state while not awaiting human is rejected (409) before hitting the cell.
    let hits_before = t.desktop[0].hit_count();
    let premature = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-none",
                "choice": "approve",
                "answered_by": "auto"
            }),
        )
        .await;
    assert_eq!(premature.status, StatusCode::CONFLICT, "{}", premature.body);
    assert_eq!(t.desktop[0].hit_count(), hits_before);

    // Unknown fields on RespondRequest are rejected (deny_unknown_fields).
    let unknown_field = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "resume_state": "suspended",
                "unexpected": true
            }),
        )
        .await;
    assert_eq!(unknown_field.status, StatusCode::BAD_REQUEST);

    // Client-suspended resume (no wait_id) succeeds within the bounded suspension window.
    let resumed_susp = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "resume_state": "suspended",
                "client_request_id": "resume-susp-1"
            }),
        )
        .await;
    assert_eq!(resumed_susp.status, StatusCode::OK, "{}", resumed_susp.body);
    assert_eq!(cur.apply(&resumed_susp), "execute");

    // Step reports action_outcome = needs_approval -> workflow suspends on AwaitHuman.
    let mut needs_approval = receipt(&["plan"]);
    needs_approval["action_key"] = json!("push");
    needs_approval["action_outcome"] = json!("needs_approval");
    let (kind, paused) = cur.step(&owner, needs_approval).await;
    assert_eq!(kind, "await_human", "{}", paused.body);
    assert_eq!(paused.body["protocol_version"], "v2");
    let wait_body = &paused.body["decision"]["body"];
    let wait_id = wait_body["wait_id"].as_str().expect("wait_id").to_string();
    assert_eq!(wait_body["kind"], "action_approval");
    assert_eq!(wait_body["reason_code"], "action_approval_required");
    assert_eq!(wait_body["action_key"], "push");
    assert_eq!(
        wait_body["options"],
        json!([
            {"id": "approve", "label": "Approve"},
            {"id": "deny", "label": "Deny"}
        ])
    );
    let paused_text = String::from_utf8_lossy(&paused.raw);
    assert!(!paused_text.contains("elsa-") && !paused_text.contains("bookmark"));

    // Answers longer than 4000 chars are rejected; 4000 chars are accepted.
    let too_long = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": "approve",
                "answer": "x".repeat(4001)
            }),
        )
        .await;
    assert_eq!(too_long.status, StatusCode::BAD_REQUEST);

    // While paused, next-step is rejected with 409.
    let blocked_next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(
        blocked_next.status,
        StatusCode::CONFLICT,
        "{}",
        blocked_next.body
    );

    // Another seat or the wrong pool cannot respond or read events (and never touches the cell).
    let hits_before = t.desktop[0].hit_count();
    let other_resp = other_seat
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": "approve",
                "answered_by": "user"
            }),
        )
        .await;
    assert_eq!(
        other_resp.status,
        StatusCode::FORBIDDEN,
        "{}",
        other_resp.body
    );
    let pool_resp = wrong_pool
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": "approve",
                "answered_by": "user"
            }),
        )
        .await;
    assert_eq!(
        pool_resp.status,
        StatusCode::FORBIDDEN,
        "{}",
        pool_resp.body
    );
    assert_eq!(pool_resp.body["code"], "CELL.POOL_MISMATCH");

    let other_events = other_seat
        .post("/v1/workflows/events", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(
        other_events.status,
        StatusCode::FORBIDDEN,
        "{}",
        other_events.body
    );
    let pool_events = wrong_pool
        .post("/v1/workflows/events", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(
        pool_events.status,
        StatusCode::FORBIDDEN,
        "{}",
        pool_events.body
    );
    assert_eq!(pool_events.body["code"], "CELL.POOL_MISMATCH");
    assert_eq!(t.desktop[0].hit_count(), hits_before);

    // Owning seat responds with answered_by = "auto", a 4000-char answer, and client_request_id.
    let paused_token = cur.run_token.clone();
    let respond_req = json!({
        "run_token": paused_token,
        "wait_id": wait_id,
        "choice": "approve",
        "answered_by": "auto",
        "answer": "a".repeat(4000),
        "client_request_id": "cid-approve-1"
    });
    let resumed = owner
        .post("/v1/workflows/respond", respond_req.clone())
        .await;
    assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
    let replay = owner.post("/v1/workflows/respond", respond_req).await;
    assert_eq!(replay.status, StatusCode::OK, "{}", replay.body);
    assert_eq!(replay.body, resumed.body);

    let resumed_kind = cur.apply(&resumed);
    assert_eq!(resumed_kind, "execute");

    // Advance plan -> implement -> pause again -> respond with answered_by = "user" & choice = "deny".
    // Denied is NOT a run failure: ends cleanly as Complete(outcome = not_delivered).
    let (k2, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(k2, "execute");
    let mut needs_merge = receipt(&["patch"]);
    needs_merge["action_key"] = json!("merge");
    needs_merge["action_outcome"] = json!("needs_approval");
    let (k3, paused2) = cur.step(&owner, needs_merge).await;
    assert_eq!(k3, "await_human");
    let wait_id_2 = paused2.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("wait_id_2")
        .to_string();
    let denied = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id_2,
                "choice": "deny",
                "answered_by": "user"
            }),
        )
        .await;
    assert_eq!(denied.status, StatusCode::OK, "{}", denied.body);
    assert_eq!(denied.body["decision"]["kind"], "complete");
    assert_eq!(denied.body["decision"]["body"]["outcome"], "not_delivered");

    // Owning seat reads the run event ledger, including answered_by audit values and pagination.
    let ev = owner
        .post(
            "/v1/workflows/events",
            json!({"run_token": denied.body["run_token"], "after_seq": 0}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    assert_eq!(ev.body["protocol_version"], "v2");
    let events = ev.body["events"].as_array().expect("events");
    let kinds: Vec<&str> = events.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert_eq!(
        kinds,
        vec![
            "run.started",
            "run.resumed",
            "run.awaiting_human",
            "run.resumed",
            "run.awaiting_human",
            "run.resumed",
        ]
    );
    assert_eq!(events[1]["reason_code"], "suspended");
    assert_eq!(events[3]["answered_by"], "auto");
    assert_eq!(events[5]["answered_by"], "user");
    let tail = owner
        .post(
            "/v1/workflows/events",
            json!({"run_token": denied.body["run_token"], "after_seq": 4}),
        )
        .await;
    assert_eq!(tail.status, StatusCode::OK, "{}", tail.body);
    assert_eq!(tail.body["events"].as_array().expect("tail").len(), 2);

    // Direct action_outcome = denied on next-step finishes cleanly as not_delivered (not halt).
    let started2 = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(started2.status, StatusCode::OK);
    let mut cur2 = Cursor::from_start(&started2);
    let mut denied_receipt = receipt(&["plan"]);
    denied_receipt["action_key"] = json!("push");
    denied_receipt["action_outcome"] = json!("denied");
    let (done_kind, done_resp) = cur2.step(&owner, denied_receipt).await;
    assert_eq!(done_kind, "complete");
    assert_eq!(
        done_resp.body["decision"]["body"]["outcome"],
        "not_delivered"
    );

    // Suspension window expiry (aligned with step_ttl_ms = 60 min):
    // Gateway forwards `expired: true` to the cell so the parked Elsa instance terminates cleanly!
    let v2_susp = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(v2_susp.status, StatusCode::OK);
    let v1_susp = owner.start("single-issue-cycle").await;
    assert_eq!(v1_susp.status, StatusCode::OK);
    assert_eq!(v1_susp.body["protocol_version"], "v1");

    // At minute 45 (within aligned 60-min window), resume_state still succeeds!
    t.h.advance(45 * 60_000);
    let v2_mid = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": v2_susp.body["run_token"], "resume_state": "suspended"}),
        )
        .await;
    assert_eq!(v2_mid.status, StatusCode::OK, "{}", v2_mid.body);
    assert_eq!(v2_mid.body["decision"]["kind"], "execute");

    // Advance past the legacy 60-min suspension window AND past 24h:
    // the gateway never sends `expired: true` — parked runs stay resumable
    // until limits reset or the user explicitly cancels.
    t.h.advance(30 * 60 * 60_000);
    // The client refreshes its bearer (it lives at most an hour).
    let owner = owner.refreshed();
    let hits_before_resume = t.desktop[0].hit_count();
    let v2_resumed = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": v2_mid.body["run_token"], "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(v2_resumed.status, StatusCode::OK, "{}", v2_resumed.body);
    assert_eq!(v2_resumed.body["decision"]["kind"], "execute");
    assert_eq!(
        t.desktop[0].hit_count(),
        hits_before_resume + 1,
        "resume must be forwarded to the cell with expired=false"
    );
    let res_events = owner
        .post(
            "/v1/workflows/events",
            json!({"run_token": v2_resumed.body["run_token"]}),
        )
        .await;
    assert_eq!(res_events.status, StatusCode::OK);
    assert!(
        res_events.body["events"]
            .as_array()
            .expect("events")
            .iter()
            .any(|e| e["kind"] == "run.resumed"),
        "cell must record run.resumed on long suspension resume"
    );

    let v1_resumed = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": v1_susp.body["run_token"], "resume_state": "interrupted"}),
        )
        .await;
    assert_eq!(v1_resumed.status, StatusCode::OK, "{}", v1_resumed.body);
    assert_eq!(v1_resumed.body["decision"]["kind"], "execute");

    // Defense-in-depth full v1 gating in the gateway (S4):
    // 1. A v1 client NEVER receives await_human (downgraded to escalate).
    let v1_run = owner.start("single-issue-cycle").await;
    assert_eq!(v1_run.status, StatusCode::OK);
    assert_eq!(v1_run.body["protocol_version"], "v1");
    let mut v1_cur = Cursor::from_start(&v1_run);
    let mut v1_needs = receipt(&["plan"]);
    v1_needs["action_key"] = json!("push");
    v1_needs["action_outcome"] = json!("needs_approval");
    let (v1_kind, v1_resp) = v1_cur.step(&owner, v1_needs).await;
    assert_eq!(
        v1_kind, "escalate",
        "v1 must never receive await_human: {}",
        v1_resp.body
    );
    assert_eq!(v1_resp.body["protocol_version"], "v1");

    // 2. A v1 client NEVER receives v2-only delivery stages (push / open_pull_request / merge).
    let v1_stage_leak = owner.start("v2-leak-stage").await;
    assert_eq!(v1_stage_leak.status, StatusCode::OK);
    let v1_stage_cur = Cursor::from_start(&v1_stage_leak);
    let leaked_stage = owner
        .next(
            &v1_stage_cur.run_token,
            v1_stage_cur.step_seq,
            &v1_stage_cur.stage,
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(
        leaked_stage.status,
        StatusCode::BAD_GATEWAY,
        "v1 must never receive v2 stage open_pull_request: {}",
        leaked_stage.body
    );
    assert_eq!(leaked_stage.body["code"], "CELL.UPSTREAM_ERROR");

    // 3. A v1 client NEVER receives v2-only NotDelivered.
    let v1_nd_run = owner.start("single-issue-cycle").await;
    assert_eq!(v1_nd_run.status, StatusCode::OK);
    let v1_nd_cur = Cursor::from_start(&v1_nd_run);
    let mut v1_denied = receipt(&["plan"]);
    v1_denied["action_outcome"] = json!("denied");
    let leaked_nd = owner
        .next(
            &v1_nd_cur.run_token,
            v1_nd_cur.step_seq,
            &v1_nd_cur.stage,
            v1_denied,
        )
        .await;
    assert_eq!(
        leaked_nd.status,
        StatusCode::BAD_GATEWAY,
        "v1 must never receive not_delivered: {}",
        leaked_nd.body
    );
    assert_eq!(leaked_nd.body["code"], "CELL.UPSTREAM_ERROR");
}

/// Real Postgres-backed Elsa hosts from tests/cell-contract/run.sh.
#[tokio::test]
#[ignore = "requires the two compose cells"]
async fn real_cell_contract() {
    use std::env::var;
    use tamma_brain_core::util::b64d;

    // The gateway runs in this process: its warnings (why a cell answer was a
    // 502: the status, body size, decode error kind and path, never a body)
    // go to the test output, at the level RUST_LOG sets (run.sh).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let directory = Arc::new(CellDirectory::default());
    let http = build_cell_http_client(Duration::from_secs(2), Duration::from_secs(15), true)
        .expect("cell HTTP/2 client");
    let mut settings = ElsaCellSettings::new(http.clone());
    let desktop_url = var("DESKTOP_CELL_URL").expect("DESKTOP_CELL_URL");
    let desktop_2_url = var("DESKTOP_CELL_2_URL").ok();
    let saas_url = var("SAAS_CELL_URL").expect("SAAS_CELL_URL");
    let saas_2_url = var("SAAS_CELL_2_URL").ok();
    let desktop_admin_password =
        var("ELSA_DESKTOP_ADMIN_PASSWORD").expect("ELSA_DESKTOP_ADMIN_PASSWORD");
    for (pool, url, key_env) in [
        (CellPool::Desktop, desktop_url.clone(), "CELL_KEY_DESKTOP"),
        (CellPool::Saas, saas_url.clone(), "CELL_KEY_SAAS"),
    ] {
        directory
            .register_cell(&AdminRegisterCellRequest {
                pool,
                cell_id: format!("{}-cell-1", pool.as_str()),
                base_url: url,
                region: "local".into(),
                weight: 100,
                max_tenants: 0,
            })
            .expect("register cell");
        let key = CellServiceKey::new(
            &b64d(&var(key_env).expect("pool key environment")).expect("base64url pool key"),
        )
        .expect("valid pool key");
        match pool {
            CellPool::Desktop => settings.desktop_key = Some(key),
            CellPool::Saas => settings.saas_key = Some(key),
        }
    }

    // A cell that reads its flows from a signed store (Tamma #809 and later) runs the
    // made-up flows of tests/cell-contract/flows from the run's own store (run.sh).
    // Two things changed for the Desktop cycle (already in the live 65fa001 image):
    // a code task hands `implement` to `desktop-coding` children, so these runs say
    // they are a `docs` task, which keeps the single `implement` step (and fan-out
    // to `desktop-subtask`) they test; and a `sync` step comes after `verify`.
    let store = var("CELL_CONTRACT_FLOW_STORE").is_ok_and(|v| v == "1");
    let task = |labels: &[&str]| {
        let mut i = issue();
        let mut l: Vec<&str> = labels.to_vec();
        l.push("docs");
        i["labels"] = json!(l);
        i
    };

    // 1. B1: Admin auth hardening & S1/S2: Seeded editable JSON workflows across both cells.
    //    Unauthenticated calls, default admin/password, and Elsa's default all-zeros API key
    //    must all be rejected; configured per-pool admin password authenticates Desktop only.
    let unauth = http
        .get(format!("{desktop_url}/elsa/api/workflow-definitions"))
        .send()
        .await
        .expect("GET workflow-definitions unauthenticated");
    assert_eq!(unauth.status().as_u16(), 401);

    let default_api_key = http
        .get(format!("{desktop_url}/elsa/api/workflow-definitions"))
        .header(
            "authorization",
            "ApiKey 00000000-0000-0000-0000-000000000000",
        )
        .send()
        .await
        .expect("GET workflow-definitions with default API key");
    assert_eq!(
        default_api_key.status().as_u16(),
        401,
        "default all-zeros Elsa API key must be rejected"
    );

    let default_login = http
        .post(format!("{desktop_url}/elsa/api/identity/login"))
        .header("content-type", "application/json")
        .body(json!({"username": "admin", "password": "password"}).to_string())
        .send()
        .await
        .expect("POST identity/login with default password");
    let default_login_status = default_login.status().as_u16();
    let default_login_body: Value =
        serde_json::from_slice(&default_login.bytes().await.expect("default login bytes"))
            .unwrap_or_else(|_| json!({}));
    assert!(
        default_login_status == 401 || default_login_body["isAuthenticated"] == json!(false),
        "default admin/password must be rejected: status={default_login_status} body={}",
        shown(&default_login_body)
    );

    let login = http
        .post(format!("{desktop_url}/elsa/api/identity/login"))
        .header("content-type", "application/json")
        .body(json!({"username": "admin", "password": desktop_admin_password}).to_string())
        .send()
        .await
        .expect("POST identity/login with configured password");
    assert_eq!(login.status().as_u16(), 200);
    let login_body: Value =
        serde_json::from_slice(&login.bytes().await.expect("login bytes")).expect("login json");
    assert_eq!(
        login_body["isAuthenticated"],
        json!(true),
        "{}",
        shown(&login_body)
    );
    let desktop_admin_jwt = login_body["accessToken"]
        .as_str()
        .expect("accessToken")
        .to_string();

    let defs = http
        .get(format!(
            "{desktop_url}/elsa/api/workflow-definitions?versionOptions=Latest"
        ))
        .header("authorization", format!("Bearer {desktop_admin_jwt}"))
        .send()
        .await
        .expect("GET workflow-definitions authenticated");
    assert_eq!(defs.status().as_u16(), 200);
    let defs_body: Value =
        serde_json::from_slice(&defs.bytes().await.expect("defs bytes")).expect("defs json");
    let items = defs_body["items"].as_array().expect("items");
    let mut cell1_versions = std::collections::HashMap::new();
    for required_id in ["desktop-issue-cycle", "desktop-subtask"] {
        let def = items
            .iter()
            .find(|d| d["definitionId"] == required_id && d["isLatest"] == json!(true))
            .unwrap_or_else(|| {
                panic!(
                    "latest seeded workflow '{required_id}' missing from {}",
                    shown(&defs_body)
                )
            });
        assert_eq!(
            def["isPublished"],
            json!(true),
            "latest seeded workflow '{required_id}' must be published: {}",
            shown(def)
        );
        assert_eq!(
            def["isReadonly"],
            json!(false),
            "seeded workflow '{required_id}' must be editable in Studio: {}",
            shown(def)
        );
        assert_eq!(
            def["materializerName"],
            json!("Json"),
            "S1: seeded workflow '{required_id}' must be Json-materialized (not CLR): {}",
            shown(def)
        );
        cell1_versions.insert(required_id, def["version"].as_i64().expect("version"));
    }

    // S2: Verify the peer Desktop cell (desktop-cell-2) and SaaS cell (saas-cell-2) are healthy
    // and desktop-cell-2 sees the exact same seeded Json versions (no concurrent seeding race).
    if let Some(ref peer_desktop) = desktop_2_url {
        let h2 = http
            .get(format!("{peer_desktop}/internal/brain/v1/health"))
            .send()
            .await
            .expect("GET desktop-cell-2 health");
        assert_eq!(h2.status().as_u16(), 200);
        let defs2 = http
            .get(format!(
                "{peer_desktop}/elsa/api/workflow-definitions?versionOptions=Latest"
            ))
            .header("authorization", format!("Bearer {desktop_admin_jwt}"))
            .send()
            .await
            .expect("GET desktop-cell-2 workflow-definitions");
        assert_eq!(defs2.status().as_u16(), 200);
        let defs2_body: Value =
            serde_json::from_slice(&defs2.bytes().await.expect("defs2 bytes")).expect("defs2 json");
        let items2 = defs2_body["items"].as_array().expect("items2");
        for (required_id, v1) in &cell1_versions {
            let def2 = items2
                .iter()
                .find(|d| d["definitionId"] == *required_id && d["isLatest"] == json!(true))
                .expect("peer cell latest seeded workflow");
            assert_eq!(def2["materializerName"], json!("Json"));
            assert_eq!(def2["isReadonly"], json!(false));
            assert_eq!(def2["isPublished"], json!(true));
            assert_eq!(
                def2["version"].as_i64(),
                Some(*v1),
                "peer cells must converge on one seeded version"
            );
        }
    }
    if let Some(ref peer_saas) = saas_2_url {
        let h2 = http
            .get(format!("{peer_saas}/internal/brain/v1/health"))
            .send()
            .await
            .expect("GET saas-cell-2 health");
        assert_eq!(h2.status().as_u16(), 200);
    }

    // Desktop pool's Elsa Identity JWT must be rejected by the SaaS pool.
    let cross_pool_studio = http
        .get(format!("{saas_url}/elsa/api/workflow-definitions"))
        .header("authorization", format!("Bearer {desktop_admin_jwt}"))
        .send()
        .await
        .expect("cross-pool admin JWT check");
    assert_eq!(cross_pool_studio.status().as_u16(), 401);

    let h = Harness::with(Options {
        // The run takes longer than the cells' signature freshness window, so
        // a clock frozen at the start makes late requests fail as stale.
        live_clock: true,
        cell_settings: Some(settings),
        cells: directory,
        ..Options::default()
    });
    let c = h.client_on("contract", "seat", CellPool::Desktop).await;
    let other_seat = h
        .client_on("contract", "other-seat", CellPool::Desktop)
        .await;
    let saas = c.on_surface(CellPool::Saas);

    // 2. Pool capability gating: SaaS can start desktop-issue-cycle; Desktop rejects
    //    classic SaaS-only single-issue-cycle with CELL.UNSUPPORTED_IN_POOL.
    let saas_start = saas.start("desktop-issue-cycle").await;
    assert_eq!(
        saas_start.status,
        StatusCode::OK,
        "{}",
        shown(&saas_start.body)
    );
    let unsupported = c.start("single-issue-cycle").await;
    assert_eq!(
        unsupported.body["code"],
        "CELL.UNSUPPORTED_IN_POOL",
        "{}",
        shown(&unsupported.body)
    );

    // 2.5. Strict v1 backward compatibility: a v1 client (omitting protocol_version)
    //      runs the Desktop cycle unchanged (plan -> implement -> verify -> review -> complete)
    //      and NEVER receives push / open_pull_request / merge or await_human.
    let v1_start = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-issue-cycle", "issue": task(&["bug"])}),
        )
        .await;
    assert_eq!(v1_start.status, StatusCode::OK, "{}", shown(&v1_start.body));
    assert_eq!(v1_start.body["protocol_version"], "v1");
    let mut v1_cur = Cursor::from_start(&v1_start);
    assert_eq!(v1_cur.stage, "plan");
    assert_eq!(v1_cur.step(&c, receipt(&["plan"])).await.0, "execute");
    assert_eq!(v1_cur.stage, "implement");
    assert_eq!(v1_cur.step(&c, receipt(&["patch"])).await.0, "execute");
    assert_eq!(v1_cur.stage, "verify");
    assert_eq!(
        v1_cur.step(&c, receipt(&["test_report"])).await.0,
        "execute"
    );
    past_sync(&mut v1_cur, &c).await;
    assert_eq!(v1_cur.stage, "review");
    let (v1_end_kind, v1_end) = v1_cur.step(&c, receipt(&["review"])).await;
    assert_eq!(v1_end_kind, "complete", "{}", shown(&v1_end.body));
    assert_eq!(v1_end.body["protocol_version"], "v1");

    // 2.55. Tamma engine 17-19 (#119): a run whose start declared one of the
    //       capabilities the gateway keeps is carried on only by calls that
    //       declare it too; without it, refused before the cell.
    let sealed_seat = h
        .client_on("contract", "sealed-seat", CellPool::Desktop)
        .await;
    sealed_capability_cases(&sealed_seat).await;

    // 2.6. A code task (no kind label), the common Desktop case: implement runs one
    //      `desktop-coding` child through design -> red -> green -> refactor -> verify ->
    //      self_review; the root takes it at fan-in and goes on to its end.
    coding_child_case(&c).await;

    // 3. Full v2 Desktop cycle with fan-out, per-action outcomes (needs_approval -> respond
    //    with auto & user, {id, label} options, reason_code, client_request_id, 4000-char
    //    answer -> done / skip -> complete), and owning-seat run/stage events.
    let epic = task(&["fanout:2"]);
    let start = c
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-issue-cycle",
                "issue": epic,
                "protocol_version": "v2"
            }),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    assert_eq!(start.body["protocol_version"], "v2");
    let mut root = Cursor::from_start(&start);
    assert_eq!(root.stage, "plan");
    let evaluate = json!({"run_token":root.run_token,"kind":"ambiguity","autonomy":"guided"});
    let wrong_pool = saas.post("/v1/workflows/evaluate", evaluate.clone()).await;
    assert_eq!(wrong_pool.status, StatusCode::FORBIDDEN);
    assert_eq!(wrong_pool.body["code"], "CELL.POOL_MISMATCH");
    let evaluated = c.post("/v1/workflows/evaluate", evaluate).await;
    assert_eq!(
        evaluated.status,
        StatusCode::OK,
        "{}",
        shown(&evaluated.body)
    );

    // Client-interrupted resume (no wait_id) re-issues the active step cleanly.
    let interrupted_resume = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": root.run_token,
                "resume_state": "interrupted",
                "client_request_id": "real-interrupt-1"
            }),
        )
        .await;
    assert_eq!(
        interrupted_resume.status,
        StatusCode::OK,
        "{}",
        shown(&interrupted_resume.body)
    );
    assert_eq!(root.apply(&interrupted_resume), "execute");
    assert_eq!(root.stage, "plan");

    let (kind, spawn) = root.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows");
    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("spawned children");
    assert_eq!(children.len(), 2);
    // Tamma #846: while the root waits for them, `/v1/workflows/active` says
    // what each unfinished child is doing, at this stage too (no `sub_flow`).
    let root_run_id = &start.body["run_id"];
    let mut unfinished: Vec<&Value> = children.iter().map(|c| &c["child_run_id"]).collect();
    fan_out_states(&c, root_run_id, &unfinished).await;
    let mut summaries = Vec::new();
    for child in children {
        let mut cur = Cursor {
            run_token: child["child_run_token"].clone(),
            step_seq: child["directive"]["step_seq"]
                .as_u64()
                .expect("child sequence"),
            stage: child["directive"]["stage_id"]
                .as_str()
                .expect("child stage")
                .into(),
        };
        assert_eq!(cur.step(&c, receipt(&["patch"])).await.0, "execute");
        assert_eq!(cur.step(&c, receipt(&["test_report"])).await.0, "complete");
        summaries.push(json!({"child_run_id":child["child_run_id"], "outcome":"completed","completion_proof":cur.run_token}));
        // A finished child is left out of both lists.
        unfinished.retain(|id| **id != child["child_run_id"]);
        fan_out_states(&c, root_run_id, &unfinished).await;
    }
    let mut join = receipt(&[]);
    join["child_summaries"] = json!(summaries);
    assert_eq!(root.step(&c, join).await.0, "execute");
    assert_eq!(root.stage, "verify");
    assert_eq!(root.step(&c, receipt(&["test_report"])).await.0, "execute");
    past_sync(&mut root, &c).await;
    assert_eq!(root.stage, "review");
    assert_eq!(root.step(&c, receipt(&["review"])).await.0, "execute");
    assert_eq!(root.stage, "push");

    // Push requires approval -> suspends on durable Elsa bookmark -> Desktop answers auto.
    let mut push_needs_approval = receipt(&[]);
    push_needs_approval["action_key"] = json!("push");
    push_needs_approval["action_outcome"] = json!("needs_approval");
    let (push_wait_kind, push_wait) = root.step(&c, push_needs_approval).await;
    assert_eq!(push_wait_kind, "await_human", "{}", shown(&push_wait.body));
    let push_wait_body = &push_wait.body["decision"]["body"];
    let push_wait_id = push_wait_body["wait_id"]
        .as_str()
        .expect("push wait_id")
        .to_string();
    assert_eq!(push_wait_body["kind"], "action_approval");
    assert_eq!(push_wait_body["reason_code"], "action_approval_required");
    assert_eq!(push_wait_body["action_key"], "push");
    let opts = push_wait_body["options"].as_array().expect("options");
    assert_eq!(opts[0]["id"], "approve");
    assert!(opts[0]["label"].as_str().is_some_and(|l| !l.is_empty()));

    // Another seat cannot answer or inspect events for this run.
    let foreign_respond = other_seat
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": root.run_token,
                "wait_id": push_wait_id,
                "choice": "approve",
                "answered_by": "user"
            }),
        )
        .await;
    assert_eq!(foreign_respond.status, StatusCode::FORBIDDEN);
    let foreign_events = other_seat
        .post("/v1/workflows/events", json!({"run_token": root.run_token}))
        .await;
    assert_eq!(foreign_events.status, StatusCode::FORBIDDEN);

    // Owning seat responds with answered_by = "auto", client_request_id, and 4000-char answer.
    let push_resumed = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": root.run_token,
                "wait_id": push_wait_id,
                "choice": "approve",
                "answered_by": "auto",
                "answer": "a".repeat(4000),
                "client_request_id": "real-push-approve-1"
            }),
        )
        .await;
    assert_eq!(
        push_resumed.status,
        StatusCode::OK,
        "{}",
        shown(&push_resumed.body)
    );
    assert_eq!(root.apply(&push_resumed), "execute");
    assert_eq!(root.stage, "push");

    // Push succeeds -> open_pull_request -> needs_approval -> user chooses "skip" -> merge -> complete.
    let mut push_done = receipt(&[]);
    push_done["action_key"] = json!("push");
    push_done["action_outcome"] = json!("done");
    assert_eq!(root.step(&c, push_done).await.0, "execute");
    assert_eq!(root.stage, "open_pull_request");

    let mut pr_needs_approval = receipt(&[]);
    pr_needs_approval["action_key"] = json!("open_pull_request");
    pr_needs_approval["action_outcome"] = json!("needs_approval");
    let (pr_wait_kind, pr_wait) = root.step(&c, pr_needs_approval).await;
    assert_eq!(pr_wait_kind, "await_human", "{}", shown(&pr_wait.body));
    let pr_wait_id = pr_wait.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("pr wait_id")
        .to_string();
    let pr_resumed = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": root.run_token,
                "wait_id": pr_wait_id,
                "choice": "skip",
                "answered_by": "user",
                "answer": "merge locally instead"
            }),
        )
        .await;
    assert_eq!(
        pr_resumed.status,
        StatusCode::OK,
        "{}",
        shown(&pr_resumed.body)
    );
    assert_eq!(root.apply(&pr_resumed), "execute");
    assert_eq!(root.stage, "merge");

    let mut merge_done = receipt(&[]);
    merge_done["action_key"] = json!("merge");
    merge_done["action_outcome"] = json!("done");
    let (final_kind, final_resp) = root.step(&c, merge_done).await;
    assert_eq!(final_kind, "complete");
    assert_eq!(final_resp.body["decision"]["body"]["outcome"], "succeeded");

    // Owning seat reads persisted run/stage/action/wait events from Postgres.
    let events_resp = c
        .post("/v1/workflows/events", json!({"run_token": root.run_token}))
        .await;
    assert_eq!(
        events_resp.status,
        StatusCode::OK,
        "{}",
        shown(&events_resp.body)
    );
    let events = events_resp.body["events"].as_array().expect("events");
    let event_kinds: Vec<&str> = events.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert!(event_kinds.contains(&"run.started"), "{event_kinds:?}");
    assert!(event_kinds.contains(&"stage.changed"), "{event_kinds:?}");
    assert!(event_kinds.contains(&"action.outcome"), "{event_kinds:?}");
    assert!(
        event_kinds.contains(&"run.awaiting_human"),
        "{event_kinds:?}"
    );
    assert!(event_kinds.contains(&"run.resumed"), "{event_kinds:?}");
    assert!(event_kinds.contains(&"run.finished"), "{event_kinds:?}");
    let resumed_by: Vec<&str> = events
        .iter()
        .filter(|e| e["kind"] == "run.resumed")
        .filter_map(|e| e["answered_by"].as_str())
        .collect();
    assert_eq!(resumed_by, vec!["auto", "user"]);

    // 4. Per-action denied fallback chain: denied push falls back to local merge;
    //    if merge is denied too, the run ends normally with outcome = "not_delivered".
    let start_denied = c
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-issue-cycle",
                "issue": task(&["bug"]),
                "protocol_version": "v2"
            }),
        )
        .await;
    assert_eq!(
        start_denied.status,
        StatusCode::OK,
        "{}",
        shown(&start_denied.body)
    );
    let mut denied_cur = Cursor::from_start(&start_denied);
    assert_eq!(denied_cur.step(&c, receipt(&["plan"])).await.0, "execute");
    assert_eq!(denied_cur.step(&c, receipt(&["patch"])).await.0, "execute");
    assert_eq!(
        denied_cur.step(&c, receipt(&["test_report"])).await.0,
        "execute"
    );
    past_sync(&mut denied_cur, &c).await;
    assert_eq!(denied_cur.stage, "review");
    assert_eq!(denied_cur.step(&c, receipt(&["review"])).await.0, "execute");
    assert_eq!(denied_cur.stage, "push");
    let mut denied_push = receipt(&[]);
    denied_push["action_key"] = json!("push");
    denied_push["action_outcome"] = json!("denied");
    assert_eq!(denied_cur.step(&c, denied_push).await.0, "execute");
    assert_eq!(denied_cur.stage, "merge");
    let mut denied_merge = receipt(&[]);
    denied_merge["action_key"] = json!("merge");
    denied_merge["action_outcome"] = json!("denied");
    let (denied_kind, denied_resp) = denied_cur.step(&c, denied_merge).await;
    assert_eq!(denied_kind, "complete", "{}", shown(&denied_resp.body));
    assert_eq!(
        denied_resp.body["decision"]["body"]["outcome"],
        "not_delivered"
    );

    // 4.5. The store's own flows: engines 9, 10 and 11, and a flow switched off.
    if store {
        store_flow_cases(&c).await;
    }

    // 4.6. The gateway's Full catalog, on a seat of its own (its runs are
    //      cancelled again). CELL_CONTRACT_CATALOG=1: the cells have the
    //      cell's catalog route (run.sh reads it from their source).
    let catalog_seat = h
        .client_on("contract", "catalog-seat", CellPool::Desktop)
        .await;
    if var("CELL_CONTRACT_CATALOG").is_ok_and(|v| v == "1") {
        assert!(store, "the catalog cases need the run's flow store");
        catalog_cases(&catalog_seat).await;
        // Tamma #817: each pool lists the roots its files give it, and a
        // client cannot start a sub-flow or an unknown id. Before #817 (the
        // live cells' job) only the refusals, which must be the same.
        // A matrix entry that requires a feature (REQUIRE_FILE_POOLS,
        // REQUIRE_DATA_CALLS, REQUIRE_RELEASE_PUBLISH, REQUIRE_READ_ONLY_STEPS,
        // REQUIRE_PR_DELIVERY, REQUIRE_PREVIEW_TEARDOWN, REQUIRE_LOCAL_FLOWS,
        // REQUIRE_OPEN_APPROVAL_WAITS, and engine 20's REQUIRE_ASSUMPTIONS,
        // REQUIRE_MARKED_ANSWERS, REQUIRE_HISTORY_INCOMPLETE and
        // REQUIRE_REPAIR_TURNS) fails here when run.sh did not find it,
        // instead of skipping its cases (run.sh fails first; this is the
        // second lock).
        for (feature, found) in [
            ("FILE_POOLS", file_pools()),
            ("DATA_CALLS", data_calls()),
            ("RELEASE_PUBLISH", release_publish()),
            ("READ_ONLY_STEPS", read_only_steps()),
            ("PR_DELIVERY", pr_delivery()),
            ("PREVIEW_TEARDOWN", preview_teardown()),
            ("LOCAL_FLOWS", local_flows()),
            ("OPEN_APPROVAL_WAITS", open_approval_waits()),
            ("ASSUMPTIONS", assumptions_found()),
            ("MARKED_ANSWERS", marked_answers_found()),
            ("HISTORY_INCOMPLETE", history_incomplete_found()),
            ("REPAIR_TURNS", repair_turns_found()),
            ("REFUSAL_DISPUTE", real_engine22::refusal_dispute_found()),
        ] {
            let required = var(format!("REQUIRE_{feature}")).is_ok_and(|v| v == "1");
            assert!(
                found || !required,
                "this cell version requires the {feature} cases"
            );
        }
        if file_pools() {
            catalog_pool_cases(&catalog_seat).await;
        }
        unknown_and_subflow_refusals(&catalog_seat).await;
        // Engine 14 (Tamma #815): a call on an earlier stage's list.
        if data_calls() {
            data_call_cases(&catalog_seat).await;
        }
        // Engine 16 (Tamma #840): the call that publishes a release.
        if release_publish() {
            release_publish_cases(&catalog_seat).await;
        }
        // Tamma #848: a blocked step its stage has no route for, on every
        // cell (open_wait_cases). `local-notes` is a flow of #817's cells.
        if file_pools() {
            let seat = h
                .client_on("contract", "open-wait-seat", CellPool::Desktop)
                .await;
            open_wait_cases(&seat).await;
        }
        // Engine 17 (Tamma #849): a stage that may only read. Engine 18
        // (#853): the pull request calls and the preview teardown. Each on a
        // seat of its own. What needs the gateway to take the capability (the
        // catalog with it, and every step of a run started with it: a gateway
        // before #119 drops a step's read_only and refuses a call param that
        // is a whole number, such as forge.pr.checks.wait's deadline_minutes)
        // runs only on a gateway that takes it from the header
        // (REQUIRE_GATEWAY_<feature>=1, set in CI since #119, requires it); the
        // rest, the flow left out and refused without it, on every gateway.
        if read_only_steps() {
            let gateway = gateway_check("Read-only check", "READ_ONLY_STEPS", READ_ONLY_STEPS);
            let seat = h
                .client_on("contract", "read-only-seat", CellPool::Desktop)
                .await;
            read_only_cases(&seat, gateway).await;
        }
        if pr_delivery() {
            let gateway = gateway_check("PR delivery check", "PR_DELIVERY", PR_DELIVERY);
            let seat = h
                .client_on("contract", "pr-delivery-seat", CellPool::Desktop)
                .await;
            pr_delivery_cases(&seat, gateway).await;
        }
        if preview_teardown() {
            let gateway = gateway_check(
                "Preview teardown check",
                "PREVIEW_TEARDOWN",
                PREVIEW_TEARDOWN,
            );
            let seat = h
                .client_on("contract", "preview-seat", CellPool::Desktop)
                .await;
            preview_teardown_cases(&seat, gateway).await;
        }
        // Engine 19 (Tamma #854): a shared flow of the client.
        if local_flows() {
            let gateway = gateway_check("Local flow check", "LOCAL_FLOWS", LOCAL_FLOWS);
            let seat = h
                .client_on("contract", "local-flow-seat", CellPool::Desktop)
                .await;
            local_flow_cases(&seat, gateway).await;
        }
        // Engine 20 (Tamma #862, #867, #869): what Tamma assumed, the
        // answers only the person gives, a history that cannot be read
        // whole, and a step's repair turns. Each on a seat of its own.
        if assumptions_found() {
            let seat = h
                .client_on("contract", "assumption-seat", CellPool::Desktop)
                .await;
            assumption_cases(&seat).await;
        }
        if marked_answers_found() {
            let gateway = gateway_check("Marked answer check", "MARKED_ANSWERS", MARKED_ANSWERS);
            if gateway {
                let seat = h
                    .client_on("contract", "marked-answer-seat", CellPool::Desktop)
                    .await;
                marked_answer_cases(&seat).await;
            } else {
                step_cases_not_checked(
                    "Marked answer check",
                    "desktop-requirements",
                    MARKED_ANSWERS,
                );
            }
        }
        if history_incomplete_found() {
            let seat = h
                .client_on("contract", "history-seat", CellPool::Desktop)
                .await;
            history_incomplete_case(&seat).await;
        }
        if repair_turns_found() {
            let seat = h
                .client_on("contract", "repair-seat", CellPool::Desktop)
                .await;
            repair_turn_case(&seat).await;
        }
        // Engine 21 (Tamma #871, #872, #874, #876): the calls that got their
        // own type, the cell's own endings, and the question about a change
        // to the red tests. Each on a seat of its own.
        if engine_21_calls_found() {
            let gateway = gateway_check(
                "Engine 21 call check",
                "ENGINE_21_CALLS",
                GIT_BRANCH_DELETE_LOCAL,
            );
            let seat = h
                .client_on("contract", "engine-21-call-seat", CellPool::Desktop)
                .await;
            engine_21_call_cases(&seat, gateway).await;
        }
        if ended_by_cell_found() {
            let seat = h
                .client_on("contract", "ended-by-cell-seat", CellPool::Desktop)
                .await;
            ended_by_cell_cases(&seat).await;
        }
        if red_tests_edited_found() {
            let gateway = gateway_check(
                "Red test change check",
                "RED_TESTS_EDITED",
                RED_TESTS_EDITED,
            );
            let seat = h
                .client_on("contract", "red-edit-seat", CellPool::Desktop)
                .await;
            red_tests_edited_cases(&seat, gateway).await;
        }
        // Engine 22 (Tamma #875, #877): a debug start from a measured
        // failure, and where a dispute does not belong, on a seat of their
        // own. The disputes themselves are real_cell_disputes'.
        if real_engine22::refusal_dispute_found() {
            let gateway = gateway_check(
                "Refusal dispute check",
                "REFUSAL_DISPUTE",
                tamma_brain_protocol::CAPABILITY_REFUSAL_DISPUTE,
            );
            let seat = h
                .client_on("contract", "refusal-seat", CellPool::Desktop)
                .await;
            real_engine22::refusal_dispute_cases(&seat, gateway).await;
        }
    } else {
        no_catalog_route_cases(&catalog_seat).await;
    }

    // 4.7. A stage with a stored prompt (Tamma #813, engine 13), on a seat of
    //      its own. CELL_CONTRACT_STAGE_PROMPTS=1: run.sh read it from the
    //      cells' source, and put the made-up `spike` flow and its prompts in
    //      the store.
    let prompts_required = var("REQUIRE_STAGE_PROMPTS").is_ok_and(|v| v == "1");
    let prompts_found = var("CELL_CONTRACT_STAGE_PROMPTS").is_ok_and(|v| v == "1");
    assert!(
        prompts_found || !prompts_required,
        "this cell version requires the stage prompt case"
    );
    if prompts_found {
        assert!(store, "the prompt cases need the run's flow store");
        let prompt_seat = h
            .client_on("contract", "prompt-seat", CellPool::Desktop)
            .await;
        stage_prompt_cases(&prompt_seat).await;
    }

    // 4.8. Engine 15 (Tamma #826): asks the client's Orchestrator may answer,
    //      and Tamma #821: a step that edits reads a later stage once it has
    //      run. Each on a seat of its own, over the run's made-up store. A
    //      matrix entry that requires them (REQUIRE_ORCHESTRATOR_ASKS,
    //      REQUIRE_LATER_READS) fails here when run.sh did not find them
    //      (run.sh fails first; this is the second lock).
    for (feature, found) in [
        ("ORCHESTRATOR_ASKS", orchestrator_asks()),
        ("LATER_READS", later_reads()),
    ] {
        let required = var(format!("REQUIRE_{feature}")).is_ok_and(|v| v == "1");
        assert!(
            found || !required,
            "this cell version requires the {feature} cases"
        );
    }
    if orchestrator_asks() {
        assert!(
            store,
            "the Orchestrator ask cases need the run's flow store"
        );
        let seat = h
            .client_on("contract", "orchestrator-seat", CellPool::Desktop)
            .await;
        orchestrator_ask_cases(&seat).await;
    }
    if later_reads() {
        assert!(store, "the later reads case needs the run's flow store");
        let seat = h
            .client_on("contract", "later-reads-seat", CellPool::Desktop)
            .await;
        later_reads_case(&seat).await;
    }

    // 5. S7: Autonomous DelayFor wait timer firing (WITHOUT calling /respond first).
    let timed = task(&["plan-approval", "wait-timeout:2"]);
    let start_timed = c
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-issue-cycle",
                "issue": timed,
                "protocol_version": "v2"
            }),
        )
        .await;
    assert_eq!(
        start_timed.status,
        StatusCode::OK,
        "{}",
        shown(&start_timed.body)
    );
    let mut timed_cur = Cursor::from_start(&start_timed);
    let (plan_wait_kind, plan_wait) = timed_cur.step(&c, receipt(&["plan"])).await;
    assert_eq!(plan_wait_kind, "await_human", "{}", shown(&plan_wait.body));
    let plan_wait_id = plan_wait.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("plan wait_id")
        .to_string();

    // Do NOT call /respond yet! Poll /v1/workflows/events until Elsa's DelayFor fires on its own.
    let mut fired_autonomously = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let poll = c
            .post(
                "/v1/workflows/events",
                json!({"run_token": timed_cur.run_token}),
            )
            .await;
        assert_eq!(poll.status, StatusCode::OK, "{}", shown(&poll.body));
        let kinds: Vec<&str> = poll.body["events"]
            .as_array()
            .expect("poll events")
            .iter()
            .filter_map(|e| e["kind"].as_str())
            .collect();
        if kinds.contains(&"run.human_wait_expired") && kinds.contains(&"run.finished") {
            fired_autonomously = true;
            break;
        }
    }
    assert!(
        fired_autonomously,
        "S7: DelayFor timer must fire autonomously without /respond"
    );

    // Late /respond after autonomous timer expiry returns Halt(WaitExpired) with no duplicate events.
    let late_respond = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": timed_cur.run_token,
                "wait_id": plan_wait_id,
                "choice": "approve",
                "answered_by": "user"
            }),
        )
        .await;
    assert_eq!(
        late_respond.status,
        StatusCode::OK,
        "{}",
        shown(&late_respond.body)
    );
    assert_eq!(late_respond.body["decision"]["kind"], "halt");
    assert_eq!(
        late_respond.body["decision"]["body"]["code"],
        "wait_expired",
        "{}",
        shown(&late_respond.body)
    );
    let expired_events = c
        .post(
            "/v1/workflows/events",
            json!({"run_token": late_respond.body["run_token"]}),
        )
        .await;
    assert_eq!(
        expired_events.status,
        StatusCode::OK,
        "{}",
        shown(&expired_events.body)
    );
    let expired_kinds: Vec<&str> = expired_events.body["events"]
        .as_array()
        .expect("expired events")
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .collect();
    assert_eq!(
        expired_kinds
            .iter()
            .filter(|k| **k == "run.human_wait_expired")
            .count(),
        1,
        "expected exactly one run.human_wait_expired: {expired_kinds:?}"
    );
    assert_eq!(
        expired_kinds
            .iter()
            .filter(|k| **k == "run.finished")
            .count(),
        1,
        "expected exactly one run.finished: {expired_kinds:?}"
    );

    // 6. S7 (restart durability): Start a wait-timeout:8 run, restart desktop-cell-1 while the
    //    timer is pending, and verify the timer STILL fires autonomously after the restart!
    if let Ok(compose_project) = var("CELL_CONTRACT_COMPOSE_PROJECT") {
        let restart_issue = task(&["plan-approval", "wait-timeout:8"]);
        let start_restart = c
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "desktop-issue-cycle",
                    "issue": restart_issue,
                    "protocol_version": "v2"
                }),
            )
            .await;
        assert_eq!(
            start_restart.status,
            StatusCode::OK,
            "{}",
            shown(&start_restart.body)
        );
        let mut restart_cur = Cursor::from_start(&start_restart);
        let (rw_kind, rw_resp) = restart_cur.step(&c, receipt(&["plan"])).await;
        assert_eq!(rw_kind, "await_human", "{}", shown(&rw_resp.body));
        let rw_id = rw_resp.body["decision"]["body"]["wait_id"]
            .as_str()
            .expect("restart wait_id")
            .to_string();

        let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root");
        let status = std::process::Command::new("docker")
            .current_dir(repo_root)
            .args(compose_args(&compose_project, "desktop-cell-1"))
            .status()
            .expect("docker compose restart desktop-cell-1");
        assert!(
            status.success(),
            "docker compose restart desktop-cell-1 failed"
        );

        // Wait for desktop-cell-1 readiness after restart.
        let mut healthy = false;
        for _ in 0..80 {
            if let Ok(resp) = http
                .get(format!("{desktop_url}/internal/brain/v1/health"))
                .send()
                .await
            {
                if resp.status().as_u16() == 200 {
                    healthy = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(
            healthy,
            "desktop-cell-1 did not become healthy after restart"
        );

        // Poll /v1/workflows/events WITHOUT calling /respond — the restored timer must fire on its own!
        // The cell's health endpoint can answer before the gateway's next call to it
        // succeeds, so a 502/503 right after the restart is retried, for at most
        // MAX_TRANSIENT polls (10 s). Those retries do not use up the 60 polls the
        // timer gets to fire, and any other status still fails at once.
        const MAX_TRANSIENT: u32 = 20;
        let mut fired_after_restart = false;
        let mut transient = 0u32;
        let mut polls = 0u32;
        while polls < 60 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let poll = c
                .post(
                    "/v1/workflows/events",
                    json!({"run_token": restart_cur.run_token}),
                )
                .await;
            if matches!(
                poll.status,
                StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE
            ) && transient < MAX_TRANSIENT
            {
                transient += 1;
                // The gateway's warning just above says why.
                eprintln!(
                    "S7: events poll {transient}/{MAX_TRANSIENT} after the restart: {} {}",
                    poll.status, poll.body["code"]
                );
                continue;
            }
            polls += 1;
            assert_eq!(poll.status, StatusCode::OK, "{}", shown(&poll.body));
            let kinds: Vec<&str> = poll.body["events"]
                .as_array()
                .expect("post-restart poll events")
                .iter()
                .filter_map(|e| e["kind"].as_str())
                .collect();
            if kinds.contains(&"run.human_wait_expired") && kinds.contains(&"run.finished") {
                fired_after_restart = true;
                break;
            }
        }
        assert!(
            fired_after_restart,
            "S7: durable wait timer must fire autonomously after desktop-cell-1 restart"
        );

        let late_after_restart = c
            .post_run(
                "/v1/workflows/respond",
                json!({
                    "run_token": restart_cur.run_token,
                    "wait_id": rw_id,
                    "choice": "approve",
                    "answered_by": "user"
                }),
            )
            .await;
        assert_eq!(
            late_after_restart.status,
            StatusCode::OK,
            "{}",
            shown(&late_after_restart.body)
        );
        assert_eq!(late_after_restart.body["decision"]["kind"], "halt");
        assert_eq!(
            late_after_restart.body["decision"]["body"]["code"],
            "wait_expired"
        );

        // 7. N3 (two-cell timer vs respond race): Start a wait-timeout:6 run on desktop-cell-1
        //    (scheduling the timer in memory + Postgres), restart desktop-cell-2 so BOTH cells
        //    schedule the same stored timer from Postgres, then race /respond at the deadline.
        //    The shared PostgreSQL advisory lock `workflow-instance:{id}` must produce a single
        //    consistent winner with zero duplicate ledger events.
        if let Some(ref peer_desktop) = desktop_2_url {
            let race_issue = task(&["plan-approval", "wait-timeout:6"]);
            let start_race = c
                .post(
                    "/v1/workflows/start",
                    json!({
                        "workflow_id": "desktop-issue-cycle",
                        "issue": race_issue,
                        "protocol_version": "v2"
                    }),
                )
                .await;
            assert_eq!(
                start_race.status,
                StatusCode::OK,
                "{}",
                shown(&start_race.body)
            );
            let mut race_cur = Cursor::from_start(&start_race);
            let (race_kind, race_wait) = race_cur.step(&c, receipt(&["plan"])).await;
            assert_eq!(race_kind, "await_human", "{}", shown(&race_wait.body));
            let race_wait_id = race_wait.body["decision"]["body"]["wait_id"]
                .as_str()
                .expect("race wait_id")
                .to_string();
            let paused_at = std::time::Instant::now();

            // Restart desktop-cell-2 so it reloads the pending DelayFor bookmark from Postgres
            // and races desktop-cell-1's already-scheduled timer + /respond!
            let status2 = std::process::Command::new("docker")
                .current_dir(repo_root)
                .args(compose_args(&compose_project, "desktop-cell-2"))
                .status()
                .expect("docker compose restart desktop-cell-2");
            assert!(
                status2.success(),
                "docker compose restart desktop-cell-2 failed"
            );

            // Wait until ~5.9s after pause (right at the 6s deadline) and send /respond.
            let target = Duration::from_millis(5900);
            if let Some(rem) = target.checked_sub(paused_at.elapsed()) {
                tokio::time::sleep(rem).await;
            }
            let race_resp = c
                .post_run(
                    "/v1/workflows/respond",
                    json!({
                        "run_token": race_cur.run_token,
                        "wait_id": race_wait_id,
                        "choice": "approve",
                        "answered_by": "user"
                    }),
                )
                .await;
            assert_eq!(
                race_resp.status,
                StatusCode::OK,
                "{}",
                shown(&race_resp.body)
            );
            let race_decision = race_resp.body["decision"]["kind"]
                .as_str()
                .expect("race decision kind");
            assert!(
                race_decision == "execute" || race_decision == "halt",
                "unexpected two-cell race outcome: {}",
                shown(&race_resp.body)
            );

            // Allow any losing timer on either cell to finish attempting its post-lock check.
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = peer_desktop; // peer cell participated via shared Postgres DB

            let race_events = c
                .post(
                    "/v1/workflows/events",
                    json!({"run_token": race_resp.body["run_token"]}),
                )
                .await;
            assert_eq!(
                race_events.status,
                StatusCode::OK,
                "{}",
                shown(&race_events.body)
            );
            let race_kinds: Vec<&str> = race_events.body["events"]
                .as_array()
                .expect("race events")
                .iter()
                .filter_map(|e| e["kind"].as_str())
                .collect();
            let resumed_n = race_kinds.iter().filter(|k| **k == "run.resumed").count();
            let expired_n = race_kinds
                .iter()
                .filter(|k| **k == "run.human_wait_expired")
                .count();
            let finished_n = race_kinds.iter().filter(|k| **k == "run.finished").count();
            assert_eq!(
                resumed_n + expired_n,
                1,
                "N3: two-cell race must produce exactly one winner: {race_kinds:?}"
            );
            if race_decision == "execute" {
                assert_eq!(resumed_n, 1, "{race_kinds:?}");
                assert_eq!(finished_n, 0, "{race_kinds:?}");
            } else {
                assert_eq!(race_resp.body["decision"]["body"]["code"], "wait_expired");
                assert_eq!(expired_n, 1, "{race_kinds:?}");
                assert_eq!(finished_n, 1, "{race_kinds:?}");
            }
        }
    }
}

/// `docker compose … restart <service>` with the compose files run.sh used.
fn compose_args(project: &str, service: &str) -> Vec<String> {
    let files = std::env::var("CELL_CONTRACT_COMPOSE_FILES").unwrap_or_else(|_| {
        "deploy/docker-compose.cells.yml:tests/cell-contract/compose.yml".into()
    });
    let mut args = vec!["compose".to_string(), "-p".into(), project.into()];
    for f in files.split(':').filter(|f| !f.is_empty()) {
        args.extend(["-f".to_string(), f.to_string()]);
    }
    args.extend(["restart".to_string(), service.to_string()]);
    args
}

/// The Desktop cycle's `sync` step after the root's `verify` (Tamma #610; both
/// pinned cells have it): the branch is up to date, nothing changed.
async fn past_sync(cur: &mut Cursor, c: &Client<'_>) {
    assert_eq!(
        cur.stage, "sync",
        "the root's verify must be followed by sync"
    );
    let synced =
        json!({"status": "succeeded", "documents": [], "action_outcome": "done", "changed": false});
    let (kind, r) = cur.step(c, synced).await;
    assert_eq!(kind, "execute", "{}", shown(&r.body));
}

/// `receipt` for a catalog flow's AI stage: its `executed_role` is the role
/// the step asked for (the cell escalates `role_mismatch` otherwise).
fn as_role(mut receipt: Value, directive: &Value) -> Value {
    let role = &directive["role"];
    assert!(role.is_string(), "no role in {}", shown(directive));
    receipt["executed_role"] = role.clone();
    receipt
}

/// The `run.resumed` events of the run `token` names, as its ledger
/// (`/v1/workflows/events`) lists them.
async fn resumed_events(c: &Client<'_>, token: &Value, with: &[(&str, &str)]) -> usize {
    let ev = c
        .post_with_headers("/v1/workflows/events", json!({"run_token": token}), with)
        .await;
    assert_eq!(ev.status, StatusCode::OK, "events: {}", shown(&ev.body));
    ev.body["events"]
        .as_array()
        .unwrap_or_else(|| panic!("no events: {}", shown(&ev.body)))
        .iter()
        .filter(|e| e["kind"] == "run.resumed")
        .count()
}

/// Tamma engine 17-19 (#119), on real cells: for each capability the gateway
/// keeps from a start (`SEALED_STEP_CAPABILITIES`), a run whose start
/// declared it:
/// - without it in the header, gets exactly `422 PROTOCOL.UPDATE_REQUIRED`,
///   `step_needs_client_update: …`, `missing_capability` naming it, on
///   next-step, on an answer and on a resume, and nothing reaches the cell:
///   the run's high-water mark is unchanged, its ledger has no new
///   `run.resumed`, the answer is not the cell's `409` (the run is at no
///   wait), and the very receipt then moves it on;
/// - with it, resumes where it was and moves on.
async fn sealed_capability_cases(c: &Client<'_>) {
    let header = tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;
    // The contract's bug task (its `task(&["bug"])`).
    let mut bug = issue();
    bug["labels"] = json!(["bug", "docs"]);
    for (i, cap) in tamma_brain_protocol::SEALED_STEP_CAPABILITIES
        .iter()
        .enumerate()
    {
        let caps = format!("optional_max_turns, {cap}");
        let with = &[(header, caps.as_str())];
        let start = c
            .post_with_headers(
                "/v1/workflows/start",
                json!({"workflow_id": "desktop-issue-cycle", "issue": bug.clone(),
                       "protocol_version": "v2"}),
                with,
            )
            .await;
        assert_eq!(
            start.status,
            StatusCode::OK,
            "{cap}: {}",
            shown(&start.body)
        );
        let claims =
            c.h.state
                .engine
                .tokens()
                .open_unchecked_expiry(start.body["run_token"].as_str().expect("token"))
                .expect("token");
        assert_eq!(claims.sealed_capabilities, 1 << i, "{cap}");
        let scope = *claims.run_id.as_bytes();
        let mark = || c.h.state.idem.high_water(&scope, c.h.now()).expect("store");
        let before = mark();
        let mut cur = Cursor::from_start(&start);
        assert_eq!(cur.stage, "plan", "{cap}");
        let next = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                          "stage_id": cur.stage, "receipt": receipt(&["plan"])});
        let resume = json!({"run_token": cur.run_token, "resume_state": "suspended"});
        let answer = json!({"run_token": cur.run_token, "wait_id": "wait-sealed",
                            "choice": "go", "client_request_id": format!("sealed-{cap}")});
        let resumes_before = resumed_events(c, &cur.run_token, with).await;
        for (path, body) in [
            ("/v1/workflows/next-step", &next),
            ("/v1/workflows/respond", &resume),
            ("/v1/workflows/respond", &answer),
        ] {
            let r = c.post(path, body.clone()).await;
            assert_eq!(
                r.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{cap} {path}: {}",
                shown(&r.body)
            );
            assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{cap} {path}");
            assert_eq!(
                r.body["message"],
                format!(
                    "step_needs_client_update: this step needs a Tamma Desktop that declares {cap}; update Tamma Desktop"
                ),
                "{cap} {path}"
            );
            assert_eq!(r.body["missing_capability"], *cap, "{cap} {path}");
        }
        assert_eq!(mark(), before, "{cap}: the run did not move");
        assert_eq!(
            resumed_events(c, &cur.run_token, with).await,
            resumes_before,
            "{cap}: the refused resume records no run.resumed"
        );

        let resumed = c
            .post_with_headers("/v1/workflows/respond", resume, with)
            .await;
        assert_eq!(
            resumed.status,
            StatusCode::OK,
            "{cap}: {}",
            shown(&resumed.body)
        );
        assert_eq!(cur.apply(&resumed), "execute", "{cap}");
        assert_eq!(cur.stage, "plan", "{cap}: where it was");
        let moved = c
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                with,
            )
            .await;
        assert_eq!(cur.apply(&moved), "execute", "{cap}");
        assert_eq!(cur.stage, "implement", "{cap}: moved on");
        // The shared helpers declare it on their own.
        let (kind, r) = cur.step(c, receipt(&["patch"])).await;
        assert_eq!(kind, "execute", "{cap}: {}", shown(&r.body));
        let cancelled = cancel(c, &cur.run_token).await;
        assert_eq!(
            cancelled.status,
            StatusCode::OK,
            "{}",
            shown(&cancelled.body)
        );
    }
}

/// A `desktop-coding` receipt for `stage`: every checklist item of the stage done,
/// with evidence, and the stage's own outputs (Tamma `DesktopCodingPolicy`:
/// `RequiredChecks`, `JudgeRed`, the red-test hash kept from red on).
fn coding_receipt(stage: &str) -> Value {
    const RED_TESTS: &str = "7e57000000000000000000000000000000000000000000000000000000000001";
    let checks: &[&str] = match stage {
        "design" => &[
            "conventions",
            "error_handling",
            "logging",
            "observability",
            "data",
        ],
        "red" => &[
            "acceptance",
            "edge_cases",
            "invalid_input",
            "failure_paths",
            "logs_traces",
        ],
        "green" => &["red_tests_pass", "design_followed"],
        "refactor" => &["behaviour_kept"],
        "verify" => &["build", "tests", "lint", "run", "logs", "traces", "data"],
        "self_review" => &[
            "error_handling",
            "logging",
            "traces",
            "data",
            "tests",
            "docs",
            "config",
        ],
        other => panic!("no desktop-coding stage {other}"),
    };
    let checks: Vec<Value> = checks
        .iter()
        .map(|id| json!({"id": id, "status": "done", "evidence": format!("ran the project's command for {id}: ok")}))
        .collect();
    let mut r = receipt(match stage {
        "design" => &["plan"],
        "red" => &["test_report"],
        "self_review" => &["summary", "test_report"],
        _ => &[],
    });
    let obj = r.as_object_mut().expect("receipt object");
    for key in ["tests_passed", "lint_passed", "review_approved"] {
        obj.remove(key);
    }
    let mut coding = json!({"checks": checks});
    match stage {
        "red" => {
            obj.insert("tests_passed".into(), json!(false));
            obj.insert("action_outcome".into(), json!("done"));
            coding["tests_written"] = json!(3);
            coding["tests_failed"] = json!(3);
            coding["fail_reason"] = json!("assertion");
            coding["red_tests_sha256"] = json!(RED_TESTS);
        }
        "green" | "refactor" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("action_outcome".into(), json!("done"));
            coding["red_tests_sha256"] = json!(RED_TESTS);
        }
        "verify" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("lint_passed".into(), json!(true));
        }
        "self_review" => {
            obj.insert("tests_passed".into(), json!(true));
            obj.insert("review_approved".into(), json!(true));
        }
        _ => {}
    }
    obj.insert("coding".into(), coding);
    r
}

/// A v1 code task on the Desktop cycle: after plan, one `desktop-coding` child,
/// walked to its end with its own receipts, then reported at fan-in; the root
/// goes on through verify, sync and review to `complete`.
async fn coding_child_case(c: &Client<'_>) {
    let mut code_task = issue();
    code_task["labels"] = json!([]);
    let start = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-issue-cycle", "issue": code_task}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut root = Cursor::from_start(&start);
    assert_eq!(root.stage, "plan");
    let (kind, spawn) = root.step(c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let body = &spawn.body["decision"]["body"];
    assert_eq!(body["stage_id"], "implement", "{}", shown(body));
    let children = body["children"].as_array().expect("spawned children");
    assert_eq!(children.len(), 1, "{}", shown(body));
    let child = &children[0];
    assert_eq!(child["workflow_id"], "desktop-coding", "{}", shown(child));
    let mut cur = Cursor {
        run_token: child["child_run_token"].clone(),
        step_seq: child["directive"]["step_seq"]
            .as_u64()
            .expect("child sequence"),
        stage: child["directive"]["stage_id"]
            .as_str()
            .expect("child stage")
            .into(),
    };
    let stages = [
        "design",
        "red",
        "green",
        "refactor",
        "verify",
        "self_review",
    ];
    for (i, stage) in stages.iter().enumerate() {
        assert_eq!(cur.stage, *stage, "desktop-coding child");
        let (kind, r) = cur.step(c, coding_receipt(stage)).await;
        let want = if i + 1 == stages.len() {
            "complete"
        } else {
            "execute"
        };
        assert_eq!(kind, want, "after {stage}: {}", shown(&r.body));
    }
    let mut join = receipt(&[]);
    join["child_summaries"] = json!([{
        "child_run_id": child["child_run_id"],
        "outcome": "completed",
        "completion_proof": cur.run_token,
    }]);
    let (kind, r) = root.step(c, join).await;
    assert_eq!(kind, "execute", "{}", shown(&r.body));
    assert_eq!(root.stage, "verify");
    assert_eq!(root.step(c, receipt(&["test_report"])).await.0, "execute");
    past_sync(&mut root, c).await;
    assert_eq!(root.stage, "review");
    let (kind, end) = root.step(c, receipt(&["review"])).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// Start `workflow` as a v2 client that declares `capabilities`.
async fn start_declaring(c: &Client<'_>, workflow: &str, capabilities: &str) -> Resp {
    c.post_with_headers(
        "/v1/workflows/start",
        json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2"}),
        &[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            capabilities,
        )],
    )
    .await
}

/// The workflow (and flow) ids of the seat's active runs on the Desktop pool.
async fn active_workflows(c: &Client<'_>) -> Vec<String> {
    let active = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", shown(&active.body));
    let runs = active.body["runs"].as_array().expect("runs");
    runs.iter()
        .flat_map(|r| [&r["workflow_id"], &r["flow_id"]])
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// The real-cell cases of the made-up flows in tests/cell-contract/flows, which
/// the cell reads from the run's own signed store. The catalog ids are the cell's
/// own (only those start as roots); the flows behind them are made up.
async fn store_flow_cases(c: &Client<'_>) {
    const BASE: &str = "optional_max_turns, for_each";

    // A flow switched off in the index ("enabled": false) cannot be started, and
    // the refusal starts nothing: no run id, no token, no step, and the seat's
    // active runs list no `research` run.
    let off = start_declaring(c, "research", BASE).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", shown(&off.body));
    assert_eq!(
        off.body["code"],
        "WORKFLOW.NOT_AVAILABLE",
        "{}",
        shown(&off.body)
    );
    for key in [
        "run_id",
        "run_token",
        "instance_id",
        "elsa_instance_id",
        "directive",
        "decision",
    ] {
        assert!(off.body.get(key).is_none(), "{key} in {}", shown(&off.body));
    }
    let active = active_workflows(c).await;
    assert!(!active.contains(&"research".to_string()), "{active:?}");

    // Engine 9: a step with two calls after the model's turn, and a receipt
    // that says how each went. Without `calls_and_fill` no run is made.
    let old = start_declaring(c, "plan", BASE).await;
    assert_eq!(
        old.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&old.body)
    );
    assert_eq!(
        old.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&old.body)
    );
    let calls = start_declaring(c, "plan", "optional_max_turns, for_each, calls_and_fill").await;
    assert_eq!(calls.status, StatusCode::OK, "{}", shown(&calls.body));
    // The on-flow half of the off-flow proof: an enabled flow of the same signed
    // store starts (200) in the same run, and the active list shows it, so the
    // list check above would have seen a `research` run had one started.
    assert!(
        calls.body["run_token"].is_string(),
        "{}",
        shown(&calls.body)
    );
    let active = active_workflows(c).await;
    assert!(active.contains(&"plan".to_string()), "{active:?}");
    assert!(!active.contains(&"research".to_string()), "{active:?}");
    let step = &calls.body["directive"];
    assert_eq!(step["stage_id"], "tidy", "{}", shown(step));
    assert_eq!(step["after_calls"], 2, "{}", shown(step));
    let exact = step["exact_calls"].as_array().expect("exact_calls");
    assert_eq!(exact.len(), 3, "{}", shown(step));
    assert_eq!(exact[1]["type"], "verify_gate", "{}", shown(step));
    assert_eq!(
        exact[1]["required_checks"],
        json!(["tests", "lint"]),
        "{}",
        shown(step)
    );
    assert_eq!(exact[2]["type"], "git_action", "{}", shown(step));
    assert_eq!(exact[2]["action_key"], "commit", "{}", shown(step));
    let mut cur = Cursor::from_start(&calls);
    let (kind, end) = cur.step(c, plan_tidy_done(step)).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));

    // Engine 10: a panel of three seats that passes by majority.
    let old = start_declaring(c, "spec", BASE).await;
    assert_eq!(
        old.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&old.body)
    );
    assert_eq!(
        old.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&old.body)
    );
    let seats = start_declaring(c, "spec", "optional_max_turns, for_each, seats").await;
    assert_eq!(seats.status, StatusCode::OK, "{}", shown(&seats.body));
    let mut cur = Cursor::from_start(&seats);
    assert_eq!(cur.stage, "draft");
    let (kind, vote) = cur
        .step(c, as_role(receipt(&[]), &seats.body["directive"]))
        .await;
    assert_eq!(kind, "execute", "{}", shown(&vote.body));
    let body = &vote.body["decision"]["body"];
    assert_eq!(body["stage_id"], "vote", "{}", shown(body));
    assert_eq!(
        body["seats"],
        json!(["tester", "devops", "sre"]),
        "{}",
        shown(body)
    );
    assert_eq!(body["pass"], "majority", "{}", shown(body));
    let mut voted = as_role(receipt(&[]), body);
    voted["result"] = json!("approved");
    voted["votes"] = json!({"approved": 2, "rejected": 1, "undecided": 0});
    let (kind, end) = cur.step(c, voted).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));

    // Engine 11: the first step lists two targets; the next stage runs one child
    // flow per target, in parallel, and the report on them ends the run.
    let old = start_declaring(c, "split-work", BASE).await;
    assert_eq!(
        old.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&old.body)
    );
    assert_eq!(
        old.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&old.body)
    );
    let each = start_declaring(
        c,
        "split-work",
        "optional_max_turns, for_each, for_each_flows",
    )
    .await;
    assert_eq!(each.status, StatusCode::OK, "{}", shown(&each.body));
    let mut parent = Cursor::from_start(&each);
    assert_eq!(parent.stage, "list");
    assert_eq!(
        each.body["directive"]["count_targets"],
        true,
        "{}",
        shown(&each.body)
    );
    let mut listed = as_role(receipt(&[]), &each.body["directive"]);
    listed["targets"] = json!(2);
    let (kind, spawn) = parent.step(c, listed).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let body = &spawn.body["decision"]["body"];
    assert_eq!(body["for_each"]["mode"], "parallel", "{}", shown(body));
    let children = children_of(&spawn);
    assert_eq!(children.len(), 2, "{}", shown(body));
    let mut proofs = Vec::new();
    let mut targets = Vec::new();
    for (n, (id, target, mut child)) in children.into_iter().enumerate() {
        assert_eq!(target, json!(format!("target-{n}")), "{}", shown(body));
        assert_eq!(child.stage, "part");
        let directive = &body["children"][n]["directive"];
        let (kind, end) = child.step(c, as_role(receipt(&[]), directive)).await;
        assert_eq!(kind, "complete", "{}", shown(&end.body));
        proofs.push((id, end.body["run_token"].clone()));
        targets.push(target);
    }
    let report = fan_in_items(
        c,
        &parent,
        &proofs,
        succeeded(&targets.iter().collect::<Vec<_>>()),
    )
    .await;
    assert_eq!(parent.apply(&report), "complete", "{}", shown(&report.body));
}

/// One flow of the run's made-up store, as `cell_contract_store build` reads
/// it from tests/cell-contract/flows: the folder `<id>/` and its newest
/// `<x.y.z>.json` (the index's active version).
struct StoreFlow {
    id: String,
    /// `customProperties.tamma:pools`.
    pools: Vec<String>,
    /// The file has `customProperties.tamma:subflow`: only other flows start it.
    subflow: bool,
}

/// The flows of the store run.sh built for the cells under test, read from
/// the same folder with the same rules as the store builder: every folder is
/// a flow (other files are not), its newest version is the active one, and a
/// flow that needs a newer engine than the cells' (CELL_CONTRACT_CELL_ENGINE,
/// which run.sh passes as `--max-engine`) is left out.
fn store_flows() -> Vec<StoreFlow> {
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/cell-contract/flows");
    let max_engine: u32 = std::env::var("CELL_CONTRACT_CELL_ENGINE")
        .expect("CELL_CONTRACT_CELL_ENGINE (run.sh sets it)")
        .parse()
        .expect("a cell engine");
    let mut flows = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("the store's flow folder") {
        let path = entry.expect("entry").path();
        if !path.is_dir() {
            continue;
        }
        let id = path
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let mut versions: Vec<_> = std::fs::read_dir(&path)
            .expect("flow folder")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .collect();
        versions.sort();
        let newest = versions
            .last()
            .unwrap_or_else(|| panic!("{id}: no version"));
        let def: Value =
            serde_json::from_slice(&std::fs::read(newest).expect("flow file")).expect("flow JSON");
        let engine: u32 = def["requires"]["engine"]
            .as_str()
            .and_then(|e| e.strip_prefix(">="))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{id}: requires.engine is not >=N"));
        if engine > max_engine {
            continue;
        }
        let props = &def["customProperties"];
        flows.push(StoreFlow {
            pools: props["tamma:pools"]
                .as_array()
                .unwrap_or_else(|| panic!("{id}: no tamma:pools"))
                .iter()
                .map(|p| p.as_str().expect("pool").to_string())
                .collect(),
            subflow: props.get("tamma:subflow").is_some(),
            id,
        });
    }
    flows.sort_by(|a, b| a.id.cmp(&b.id));
    flows
}

/// The flows the store lists switched off (`"enabled": false`): run.sh's
/// `--disable` list, which it passes on as CELL_CONTRACT_DISABLED_FLOWS.
fn disabled_flows() -> Vec<String> {
    std::env::var("CELL_CONTRACT_DISABLED_FLOWS")
        .expect("CELL_CONTRACT_DISABLED_FLOWS (run.sh sets it)")
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// Coded roots that only the Desktop pool runs, whatever their file says
/// (Tamma `DesktopOnlyRoots`).
const CODED_DESKTOP_ONLY: [&str; 3] = ["desktop-coding", "desktop-debug", "desktop-requirements"];
/// Coded flows only a fan-out starts (Tamma `ChildWorkflows` that are no root).
const CODED_CHILD_ONLY: [&str; 1] = ["desktop-subtask"];
/// Made-up catalog flows whose ids the cells before Tamma #817 have no entry
/// for in their list in code: those cells start and list them nowhere.
const ONLY_FROM_817: [&str; 5] = [
    "file-issues",
    "fix-and-check",
    "hosted-notes",
    "local-notes",
    "sort-out",
];
/// The made-up flow that names a later stage in `reads_stages` (Tamma #821):
/// a cell before #821 refuses (and skips) it, so it lists it nowhere.
const LATER_READS_FLOW: &str = "fix-and-check";
/// What a store flow needs a client to declare, beyond `optional_max_turns,
/// for_each`, before a cell lists or starts it: the made-up flows' features
/// (tests/cell-contract/flows/generate.py), from engine 9 on.
/// A flow with more than one gate is listed once per gate; `ship-release` has
/// its gates from its child flow `release-part`. The gates a flow's file
/// shows by itself (file_gates) are added to these (gates_of).
const GATES: [(&str, &str); 12] = [
    ("answer-reviews", "data_calls"),
    ("file-issues", "data_calls"),
    ("plan", "calls_and_fill"),
    ("publish-release", "data_calls"),
    ("publish-release", "release_publish"),
    ("review-changes", "data_calls"),
    ("ship-release", "data_calls"),
    ("ship-release", "release_publish"),
    ("spec", "seats"),
    ("spike", "stage_prompts"),
    ("split-work", "for_each_flows"),
    ("tidy-branches", "data_calls"),
];

/// The roots the store's files give `pool` (`"desktop"` or `"saas"`): the
/// file lists the pool under `tamma:pools` and has no `tamma:subflow`. The
/// coded flows keep their rules in code (Tamma #817): a coded child is never
/// a root, and a coded Desktop-only root never runs in SaaS. On cells before
/// #817 also only the ids their list in code has.
fn store_roots_in(pool: &str) -> Vec<String> {
    store_flows()
        .into_iter()
        .filter(|f| {
            f.pools.iter().any(|p| p == pool)
                && !f.subflow
                && !CODED_CHILD_ONLY.contains(&f.id.as_str())
                && !(pool == "saas" && CODED_DESKTOP_ONLY.contains(&f.id.as_str()))
                && (file_pools() || !ONLY_FROM_817.contains(&f.id.as_str()))
                && (later_reads() || f.id != LATER_READS_FLOW)
        })
        .map(|f| f.id)
        .collect()
}

/// The capabilities the file of the store flow `id` (and of each flow it
/// starts) needs a client to declare, by Tamma's rules
/// (BrainCellBridgeService's start needs): `calls_and_fill` for a stage with
/// a `call` or `after` (CatalogFlowPolicy.NeedsCallsAndFill),
/// `read_only_steps` for one that says `read_only` (engine 17),
/// `pr_delivery` for a call of `merge_pull_request` or
/// `forge.pr.checks.wait`, `preview_teardown` for one of `preview.teardown`
/// (engine 18), `local_flows` for one of `local_flow.run` (engine 19), each
/// engine 21 call's own capability (ENGINE_21_CALLS), and `for_each_flows`
/// for a stage with `for_each` and `sub_flow`. None for a coded flow.
fn file_gates(id: &str) -> Vec<&'static str> {
    let Some(spec) = store_spec_of(id) else {
        return Vec::new();
    };
    let mut gates = Vec::new();
    let mut add = |gate: &'static str| {
        if !gates.contains(&gate) {
            gates.push(gate);
        }
    };
    for stage in spec["stages"].as_array().expect("stages") {
        let calls: Vec<Value> = if stage["call"].is_object() {
            vec![stage["call"].clone()]
        } else {
            stage["after"].as_array().cloned().unwrap_or_default()
        };
        if stage.get("call").is_some() || stage.get("after").is_some() {
            add("calls_and_fill");
        }
        if stage["read_only"] == true {
            add(READ_ONLY_STEPS);
        }
        for call in &calls {
            match call["key"].as_str().unwrap_or_default() {
                MERGE_PR_KEY | CHECKS_WAIT_KEY => add(PR_DELIVERY),
                PREVIEW_TEARDOWN_KEY => add(PREVIEW_TEARDOWN),
                LOCAL_FLOW_KEY => add(LOCAL_FLOWS),
                key => {
                    if let Some((_, _, cap)) = ENGINE_21_CALLS.iter().find(|(_, k, _)| *k == key) {
                        add(cap);
                    }
                }
            }
        }
        if stage.get("for_each").is_some() && stage.get("sub_flow").is_some() {
            add("for_each_flows");
        }
        if let Some(child) = stage["sub_flow"]["workflow_id"].as_str() {
            for gate in file_gates(child) {
                add(gate);
            }
        }
    }
    gates
}

/// Every gate of the store flow `id`: GATES's and its file's (file_gates).
fn gates_of(id: &str) -> Vec<&'static str> {
    let mut gates: Vec<&'static str> = GATES
        .iter()
        .filter(|(flow, _)| *flow == id)
        .map(|(_, cap)| *cap)
        .collect();
    for gate in file_gates(id) {
        if !gates.contains(&gate) {
            gates.push(gate);
        }
    }
    gates
}

/// The roots of `pool` a client declaring `capabilities` in the header sees
/// in the catalog: those whose every gate (gates_of) it declares and this
/// gateway takes from the header (header_takes).
fn catalog_ids_for(pool: &str, capabilities: &str) -> Vec<String> {
    let declared: Vec<&str> = capabilities.split(',').map(str::trim).collect();
    store_roots_in(pool)
        .into_iter()
        .filter(|id| {
            gates_of(id)
                .iter()
                .all(|cap| declared.contains(cap) && header_takes(cap))
        })
        .collect()
}

/// Cells whose flow files say where a catalog flow starts (Tamma #817):
/// run.sh reads it from their source.
fn file_pools() -> bool {
    std::env::var("CELL_CONTRACT_FILE_POOLS").is_ok_and(|v| v == "1")
}

/// Cells with calls on an earlier stage's list (Tamma #815, engine 14):
/// run.sh reads it from their source.
fn data_calls() -> bool {
    std::env::var("CELL_CONTRACT_DATA_CALLS").is_ok_and(|v| v == "1")
}

/// Cells with the call that publishes a release (Tamma #840, engine 16):
/// run.sh reads it from their source.
fn release_publish() -> bool {
    std::env::var("CELL_CONTRACT_RELEASE_PUBLISH").is_ok_and(|v| v == "1")
}

/// Cells with asks the client's Orchestrator may answer (Tamma #826, engine
/// 15): run.sh reads it from their source.
fn orchestrator_asks() -> bool {
    std::env::var("CELL_CONTRACT_ORCHESTRATOR_ASKS").is_ok_and(|v| v == "1")
}

/// Cells that let a step that edits name a later stage in `reads_stages`
/// (Tamma #821): run.sh reads it from their source.
fn later_reads() -> bool {
    std::env::var("CELL_CONTRACT_LATER_READS").is_ok_and(|v| v == "1")
}

/// Cells that say what each unfinished child of every fan-out is doing, not
/// only of a `sub_flow` (Tamma #846): run.sh reads it from their source.
fn fan_out_states_found() -> bool {
    std::env::var("CELL_CONTRACT_FAN_OUT_STATES").is_ok_and(|v| v == "1")
}

/// The seat's `/v1/workflows/active` entry for the root `root_run_id`, which
/// waits at its fan-out (`implement` of the store's made-up
/// `desktop-issue-cycle`, no `sub_flow`) on its `unfinished` children, each
/// at a step. The answer decodes as the protocol's, and lists each of them
/// under the run id the spawn gave it. Cells with #846
/// ([`fan_out_states_found`]) also name each in `child_states`, `running`
/// and with no `target` (no `for_each`), within the gateway's bound; once
/// none is left the field is absent. Older cells send no `child_states` at
/// a stage that is no `sub_flow`.
async fn fan_out_states(c: &Client<'_>, root_run_id: &Value, unfinished: &[&Value]) {
    use tamma_brain_protocol::{ActiveRunsResponse, ChildRunState, WaitingFor};
    let active = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", shown(&active.body));
    let decoded: ActiveRunsResponse = serde_json::from_value(active.body.clone())
        .unwrap_or_else(|e| panic!("active does not decode: {e}: {}", shown(&active.body)));
    let root_run_id = root_run_id.as_str().expect("root run id");
    let run = decoded
        .runs
        .iter()
        .find(|r| r.run_id == root_run_id)
        .unwrap_or_else(|| panic!("root {root_run_id} not listed: {}", shown(&active.body)));
    let entry = shown(&serde_json::to_value(run).expect("entry"));
    assert_eq!(run.waiting_for, WaitingFor::Children, "{entry}");
    assert_eq!(run.stage_id, "implement", "{entry}");
    let want: std::collections::BTreeSet<&str> = unfinished
        .iter()
        .map(|id| id.as_str().expect("child run id"))
        .collect();
    let listed: std::collections::BTreeSet<&str> =
        run.children.iter().map(|r| r.run_id.as_str()).collect();
    assert_eq!(listed, want, "children: {entry}");
    if !fan_out_states_found() || want.is_empty() {
        assert!(run.child_states.is_none(), "{entry}");
        return;
    }
    let states = run
        .child_states
        .as_deref()
        .unwrap_or_else(|| panic!("no child_states: {entry}"));
    assert!(
        states.len() <= tamma_brain_core::token::MAX_PENDING_CHILDREN,
        "{entry}"
    );
    assert_eq!(states.len(), want.len(), "{entry}");
    let named: std::collections::BTreeSet<&str> =
        states.iter().map(|s| s.child_run_id.as_str()).collect();
    assert_eq!(named, want, "child_states: {entry}");
    for s in states {
        assert_eq!(s.state, ChildRunState::Running, "{entry}");
        assert!(s.target.is_none(), "{entry}");
    }
}

/// The run ids of the seat's active runs on the client's pool, children too.
async fn active_run_ids(c: &Client<'_>) -> std::collections::BTreeSet<String> {
    fn collect(runs: &Value, out: &mut std::collections::BTreeSet<String>) {
        for r in runs.as_array().into_iter().flatten() {
            if let Some(id) = r["run_id"].as_str() {
                out.insert(id.to_string());
            }
            collect(&r["children"], out);
        }
    }
    let active = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", shown(&active.body));
    let mut out = std::collections::BTreeSet::new();
    collect(&active.body["runs"], &mut out);
    out
}

/// `GET /v1/workflows/catalog` as a v2 client declaring `capabilities`, with
/// `extra` headers.
async fn catalog_declaring(c: &Client<'_>, capabilities: &str, extra: &[(&str, &str)]) -> Resp {
    let mut headers = vec![(
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
        capabilities,
    )];
    headers.extend_from_slice(extra);
    c.catalog_with(&headers).await
}

/// The entries of a 200 catalog answer, after the checks every answer must
/// pass: protocol v2, `tier: "full"`, sorted by id, each id once and one of
/// the store's, and `unavailable_reason` (the neutral text) exactly on the
/// entries listed unavailable. Each entry is printed (id, availability,
/// `delivers_changes`, version): the catalog holds nothing else of a flow. A
/// catalog flow's `delivers_changes` must be what its files say
/// (reaches_outside).
fn catalog_entries(what: &str, r: &Resp) -> Vec<Value> {
    assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
    assert_eq!(r.body["protocol_version"], "v2", "{}", shown(&r.body));
    let workflows = r.body["workflows"]
        .as_array()
        .unwrap_or_else(|| panic!("{what}: no workflows list: {}", shown(&r.body)))
        .clone();
    let store_ids: Vec<String> = store_flows().into_iter().map(|f| f.id).collect();
    let ids: Vec<&str> = workflows
        .iter()
        .map(|w| w["id"].as_str().expect("catalog id"))
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(ids, sorted, "{what}: not sorted by id, or an id twice");
    for w in &workflows {
        let id = w["id"].as_str().expect("catalog id");
        assert!(
            store_ids.iter().any(|s| s == id),
            "{what}: '{id}' is not a flow of the store: {}",
            shown(w)
        );
        assert_eq!(w["tier"], "full", "{}", shown(w));
        assert!(w["delivers_changes"].is_boolean(), "{}", shown(w));
        assert!(w["roles"].is_array(), "{}", shown(w));
        match w["available"].as_bool() {
            Some(true) => assert!(w.get("unavailable_reason").is_none(), "{}", shown(w)),
            Some(false) => assert_eq!(
                w["unavailable_reason"],
                tamma_brain_protocol::WORKFLOW_UNAVAILABLE_REASON,
                "{}",
                shown(w)
            ),
            None => panic!("{what}: no available flag: {}", shown(w)),
        }
        eprintln!(
            ">>> Catalog check: {what}: {id} available={} delivers_changes={} version={}",
            w["available"], w["delivers_changes"], w["workflow_version"]
        );
        // A catalog flow's `delivers_changes` is what its files say:
        // engines <= 27 use reaches_outside; engine >= 28 (#939) uses the
        // hand-checked BrainFlowDelivery table (chosen by the job's cell engine,
        // never by the value the cell returned).
        if store_spec_of(id).is_some() {
            let expected = expected_catalog_delivers_changes(id);
            assert_eq!(
                w["delivers_changes"],
                expected,
                "{what}: {id}'s delivers_changes is not what its files say (expected {expected}): {}",
                shown(w)
            );
        }
    }
    workflows
}

fn catalog_entry<'a>(entries: &'a [Value], id: &str) -> Option<&'a Value> {
    entries.iter().find(|w| w["id"] == id)
}

/// The start answer's `delivers_changes` is the catalog's for that flow, and
/// the run is cancelled again (it was only started to compare).
async fn start_matches_catalog(c: &Client<'_>, entry: &Value, start: &Resp) {
    let id = &entry["id"];
    assert_eq!(start.status, StatusCode::OK, "{id}: {}", shown(&start.body));
    eprintln!(
        ">>> Catalog check: start of {id}: HTTP 200, delivers_changes={} (catalog: {})",
        start.body["delivers_changes"], entry["delivers_changes"]
    );
    assert!(
        start.body["delivers_changes"].is_boolean(),
        "{id}: the start answer has no delivers_changes: {}",
        shown(&start.body)
    );
    assert_eq!(
        start.body["delivers_changes"],
        entry["delivers_changes"],
        "{id}: the start and the catalog disagree: {}",
        shown(&start.body)
    );
    let cancelled = cancel(c, &start.body["run_token"]).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{id}: {}",
        shown(&cancelled.body)
    );
}

/// A v2 start of a listed root as a client declaring `capabilities`: the
/// Desktop cycle for a made-up `docs` task, the coded Desktop-only roots and
/// `local-notes` (Desktop-only by its file) with the `run_context` a Desktop-only root
/// needs, any other with a plain issue.
async fn start_listed(c: &Client<'_>, entry: &Value, capabilities: &str) -> Resp {
    let id = entry["id"].as_str().expect("id");
    let body = match id {
        "desktop-issue-cycle" => made_up_cycle("Catalog check: a listed flow starts", &[]),
        "desktop-coding" | "desktop-debug" | "desktop-requirements" | "local-notes" => json!({
            "workflow_id": id,
            "issue": issue(),
            "protocol_version": "v2",
            "run_context": {"device_id": "dev-1", "thread_id": "catalog-thread", "origin": "chat"}
        }),
        _ => json!({"workflow_id": id, "issue": issue(), "protocol_version": "v2"}),
    };
    c.post_with_headers(
        "/v1/workflows/start",
        body,
        &[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            capabilities,
        )],
    )
    .await
}

/// The gateway's Full catalog (`GET /v1/workflows/catalog`) on cells with the
/// cell's catalog route (Tamma #811), over the run's made-up store: what it
/// lists agrees with what a start does, flow by flow.
async fn catalog_cases(c: &Client<'_>) {
    const BASE: &str = "optional_max_turns, for_each";
    const ALL: &str = "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows";
    // The Desktop roots of the store that need a capability beyond BASE.
    let roots = store_roots_in("desktop");
    let gated: Vec<(&str, &str)> = roots
        .iter()
        .flat_map(|flow| {
            gates_of(flow)
                .into_iter()
                .map(move |cap| (flow.as_str(), cap))
        })
        .collect();

    let base = catalog_declaring(c, BASE, &[]).await;
    let listed = catalog_entries("without the gated capabilities", &base);

    // The switched-off flow is listed, unavailable, in neutral words; its
    // start is refused as before.
    let research = catalog_entry(&listed, "research")
        .unwrap_or_else(|| panic!("research is not listed: {}", shown(&base.body)));
    assert_eq!(research["available"], false, "{}", shown(research));
    let off = start_declaring(c, "research", BASE).await;
    assert_eq!(off.status, StatusCode::CONFLICT, "{}", shown(&off.body));
    assert_eq!(
        off.body["code"],
        "WORKFLOW.NOT_AVAILABLE",
        "{}",
        shown(&off.body)
    );

    // Children only other flows start are never listed.
    for child in ["contract-part", "desktop-subtask"] {
        assert!(
            catalog_entry(&listed, child).is_none(),
            "{child} is only a child flow: {}",
            shown(&base.body)
        );
    }

    // Exactly the store's roots this client could start: the Desktop roots
    // (desktop-coding too: Tamma lists it as a Desktop root) and the
    // switched-off `research`; never a child flow, nor a gated flow.
    let ids = |entries: &[Value]| -> Vec<String> {
        entries
            .iter()
            .map(|w| w["id"].as_str().expect("id").to_string())
            .collect()
    };
    // From the store's files (and on cells from Tamma #817 on, the made-up
    // Desktop-only `local-notes` too).
    assert_eq!(
        ids(&listed),
        catalog_ids_for("desktop", BASE),
        "{}",
        shown(&base.body)
    );

    // Every root listed available starts, with the catalog's `delivers_changes`.
    for entry in listed.iter().filter(|w| w["available"] == true) {
        let started = start_listed(c, entry, BASE).await;
        start_matches_catalog(c, entry, &started).await;
    }

    // Without its capability a gated flow is left out (the cell lists only
    // what this client could start) and its start says the client must update.
    for (flow, capability) in gated {
        let old = start_declaring(c, flow, BASE).await;
        assert_eq!(
            old.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{flow}: {}",
            shown(&old.body)
        );
        assert_eq!(
            old.body["code"],
            "PROTOCOL.UPDATE_REQUIRED",
            "{flow}: {}",
            shown(&old.body)
        );
        eprintln!(">>> Catalog check: {flow} without {capability}: not listed, start 422");
    }

    // With every capability the gated flows are listed too, available, and
    // every available root starts with the catalog's `delivers_changes`.
    let all = catalog_declaring(c, ALL, &[]).await;
    let full = catalog_entries("with every capability", &all);
    assert_eq!(
        ids(&full),
        catalog_ids_for("desktop", ALL),
        "{}",
        shown(&all.body)
    );
    for entry in full.iter().filter(|w| w["id"] != "research") {
        assert_eq!(entry["available"], true, "{}", shown(entry));
        let started = start_listed(c, entry, ALL).await;
        start_matches_catalog(c, entry, &started).await;
    }
    for entry in &listed {
        let same = catalog_entry(&full, entry["id"].as_str().expect("id"));
        assert_eq!(same, Some(entry), "more capabilities changed an entry");
    }

    // The strong ETag: the same list again is a 304.
    let etag = base
        .headers
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .expect("catalog ETag")
        .to_string();
    let again = catalog_declaring(c, BASE, &[("if-none-match", &etag)]).await;
    assert_eq!(
        again.status,
        StatusCode::NOT_MODIFIED,
        "{}",
        shown(&again.body)
    );
    assert_eq!(
        again.headers.get("etag").and_then(|v| v.to_str().ok()),
        Some(etag.as_str())
    );
    eprintln!(">>> Catalog check: If-None-Match with the ETag: 304");
}

/// Every capability a current client declares, `data_calls`, engine 16's
/// `release_publish`, engine 17's `read_only_steps`, engine 18's
/// `pr_delivery` and `preview_teardown`, and engine 19's `local_flows`
/// included: the catalog then leaves
/// out no flow for want of one. A cell before an engine does not know its
/// capabilities, and reads past them; so does this gateway in the header
/// (gateway_negotiates).
const EVERY_CAPABILITY: &str = "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts, data_calls, release_publish, read_only_steps, pr_delivery, preview_teardown, local_flows, git_branch_delete_local, forge_pr_comment, forge_pr_review_comment";

/// The client of `pool` (`"desktop"` or `"saas"`), on the same seat as `c`.
fn on_pool<'a>(c: &Client<'a>, pool: &str) -> Client<'a> {
    c.on_surface(if pool == "saas" {
        CellPool::Saas
    } else {
        CellPool::Desktop
    })
}

/// The refusal of a start of an id `pool` does not run, as the gateway gives
/// it (Tamma #817 kept the cell's codes): Desktop `422
/// CELL.UNSUPPORTED_IN_POOL`; SaaS the cell's `404 unknown_workflow`, which the
/// gateway gives as `404 not_found`.
fn not_run_here(pool: &str) -> (StatusCode, &'static str) {
    if pool == "saas" {
        (StatusCode::NOT_FOUND, "not_found")
    } else {
        (StatusCode::UNPROCESSABLE_ENTITY, "CELL.UNSUPPORTED_IN_POOL")
    }
}

/// A start the cell refused: the code `want`, no run in the answer, and the
/// seat's active runs on that pool the same before and after.
async fn refused_without_a_run(
    c: &Client<'_>,
    what: &str,
    workflow: &str,
    capabilities: &str,
    want: (StatusCode, &str),
) {
    refused_without_a_run_as(c, what, workflow, capabilities, want, false).await;
}

/// refused_without_a_run, with the capabilities in the start's body when
/// `in_body`, else in its header.
async fn refused_without_a_run_as(
    c: &Client<'_>,
    what: &str,
    workflow: &str,
    capabilities: &str,
    want: (StatusCode, &str),
    in_body: bool,
) {
    let before = active_run_ids(c).await;
    let r = if in_body {
        start_declaring_in_body(c, workflow, capabilities).await
    } else {
        start_declaring(c, workflow, capabilities).await
    };
    let after = active_run_ids(c).await;
    eprintln!(
        ">>> {what}: start of {workflow}: HTTP {} {}; active runs {} before, {} after, same: {}",
        r.status.as_u16(),
        r.body["code"],
        before.len(),
        after.len(),
        before == after
    );
    assert_eq!(
        (r.status, r.body["code"].as_str()),
        (want.0, Some(want.1)),
        "{what} {workflow}: {}",
        shown(&r.body)
    );
    for key in [
        "run_id",
        "run_token",
        "instance_id",
        "elsa_instance_id",
        "directive",
        "decision",
    ] {
        assert!(r.body.get(key).is_none(), "{key} in {}", shown(&r.body));
    }
    assert_eq!(
        before, after,
        "{what} {workflow}: a refused start made a run"
    );
}

/// Tamma #817 on both pools: the Full catalog of a client with every
/// capability lists exactly the roots the store's files give that pool, each
/// available but the switched-off ones, and never a sub-flow or a child-only
/// flow; each root listed available starts there, and a flow of the other
/// pool alone does not.
async fn catalog_pool_cases(c: &Client<'_>) {
    let disabled = disabled_flows();
    for (pool, other) in [("desktop", "saas"), ("saas", "desktop")] {
        let client = on_pool(c, pool);
        let r = catalog_declaring(&client, EVERY_CAPABILITY, &[]).await;
        let entries = catalog_entries(&format!("{pool} pool, every capability"), &r);
        let ids: Vec<&str> = entries
            .iter()
            .map(|w| w["id"].as_str().expect("id"))
            .collect();
        // The files' roots, but those with a gate this gateway does not take
        // from the header: the catalog negotiates through the header only.
        let roots = store_roots_in(pool);
        let want = catalog_ids_for(pool, EVERY_CAPABILITY);
        let held: Vec<(&String, Vec<&str>)> = roots
            .iter()
            .filter(|id| !want.contains(id))
            .map(|id| {
                let caps = gates_of(id)
                    .into_iter()
                    .filter(|c| !header_takes(c))
                    .collect();
                (id, caps)
            })
            .collect();
        eprintln!(
            ">>> Pool check: {pool} catalog {ids:?}, the files' roots for {pool} {roots:?}, \
             left out for capabilities this gateway does not take from the header: {held:?}"
        );
        assert!(
            held.iter().all(|(_, caps)| !caps.is_empty()),
            "{pool}: a root left out for no gate: {held:?}"
        );
        assert_eq!(ids, want, "{pool}: {}", shown(&r.body));
        for f in store_flows() {
            if f.subflow || CODED_CHILD_ONLY.contains(&f.id.as_str()) {
                assert!(!ids.contains(&f.id.as_str()), "{pool}: {} listed", f.id);
            }
        }
        // Every root is available, but the ones the index switches off.
        let unavailable: Vec<&str> = entries
            .iter()
            .filter(|w| w["available"] != true)
            .map(|w| w["id"].as_str().expect("id"))
            .collect();
        let want_off: Vec<&str> = ids
            .iter()
            .copied()
            .filter(|id| disabled.iter().any(|d| d == id))
            .collect();
        eprintln!(
            ">>> Pool check: {pool}: unavailable {unavailable:?} (switched off: {want_off:?})"
        );
        assert_eq!(unavailable, want_off, "{pool}: {}", shown(&r.body));
        for entry in entries.iter().filter(|w| w["available"] == true) {
            let started = start_listed(&client, entry, EVERY_CAPABILITY).await;
            start_matches_catalog(&client, entry, &started).await;
        }
        // A flow whose file names only the other pool: not listed, and its
        // start is this pool's refusal of an id it does not run.
        for f in store_flows()
            .into_iter()
            .filter(|f| f.pools == [other.to_string()])
        {
            refused_without_a_run(
                &client,
                &format!("Pool check: {pool}"),
                &f.id,
                EVERY_CAPABILITY,
                not_run_here(pool),
            )
            .await;
        }
    }
}

/// An id no store file has, and each sub-flow of the store (its file has
/// `tamma:subflow`: only other flows start it), started by a client on each
/// pool: the refusal the gateway has always given for an id the pool does
/// not run (not_run_here), and no run. On the live cells (before #817) the
/// same, as their list in code has neither id.
async fn unknown_and_subflow_refusals(c: &Client<'_>) {
    let mut ids = vec!["no-such-flow".to_string()];
    ids.extend(
        store_flows()
            .into_iter()
            .filter(|f| f.subflow)
            .map(|f| f.id),
    );
    assert!(ids.len() > 1, "the store has no sub-flow");
    for pool in ["desktop", "saas"] {
        let client = on_pool(c, pool);
        for id in &ids {
            refused_without_a_run(
                &client,
                &format!("Refusal check: {pool}"),
                id,
                EVERY_CAPABILITY,
                not_run_here(pool),
            )
            .await;
        }
    }
}

/// Engine 14 (Tamma #815): the made-up `file-issues` has a bookkeeping stage
/// whose `tracker_action` takes its `items` from the `draft` stage's reply
/// (`{"from": "draft.issues"}`). Without `data_calls` the catalog leaves the
/// flow out and its start is `422 PROTOCOL.UPDATE_REQUIRED`, with no run; with
/// it the call reaches the client as the file has it.
async fn data_call_cases(c: &Client<'_>) {
    const WITHOUT: &str =
        "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts";
    let r = catalog_declaring(c, WITHOUT, &[]).await;
    let listed = catalog_entries("without data_calls", &r);
    assert!(
        catalog_entry(&listed, "file-issues").is_none(),
        "{}",
        shown(&r.body)
    );
    refused_without_a_run(
        c,
        "Data call check: without data_calls (not in the catalog)",
        "file-issues",
        WITHOUT,
        (StatusCode::UNPROCESSABLE_ENTITY, "PROTOCOL.UPDATE_REQUIRED"),
    )
    .await;

    let r = catalog_declaring(c, EVERY_CAPABILITY, &[]).await;
    let listed = catalog_entries("with data_calls", &r);
    let entry = catalog_entry(&listed, "file-issues")
        .unwrap_or_else(|| panic!("file-issues is not listed: {}", shown(&r.body)));
    assert_eq!(entry["available"], true, "{}", shown(entry));
    let start = start_declaring(c, "file-issues", EVERY_CAPABILITY).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.stage, "draft");
    let (kind, next) = cur
        .step(c, as_role(receipt(&[]), &start.body["directive"]))
        .await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    let step = &next.body["decision"]["body"];
    assert_eq!(step["stage_id"], "create", "{}", shown(step));
    let call = step["exact_calls"]
        .as_array()
        .and_then(|calls| calls.iter().find(|x| x["type"] == "tracker_action"))
        .unwrap_or_else(|| panic!("no tracker_action call: {}", shown(step)))
        .clone();
    eprintln!(
        ">>> Data call check: with data_calls: the create step's call {}, reads_stages {}",
        call, step["reads_stages"]
    );
    assert_eq!(call["action"], "tracker.issue.create", "{}", shown(step));
    assert_eq!(
        call["params"],
        json!({"items": {"from": "draft.issues"}}),
        "{}",
        shown(step)
    );
    assert_eq!(step["reads_stages"], json!(["draft"]), "{}", shown(step));
    let cancelled = cancel(c, &start.body["run_token"]).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
}

/// The call that publishes a release (Tamma #840).
const RELEASE_PUBLISH_KEY: &str = "git.release.publish";

/// Whether a call of the made-up flows changes something: its entry's
/// `changes_something` in Tamma's activity catalog at f64987a, and for the
/// engine 18 calls at 74cb1fb
/// (flows/brain/catalog/activity-catalog.json), by type and key. A
/// `verify_gate` has no key and changes nothing (Tamma `CatalogCalls.Verify`).
/// A call the store's flows use that is not listed here fails the test, so
/// that a new one is looked up rather than guessed (the cell counts a key it
/// does not know as one that changes something).
fn call_changes(id: &str, call: &Value) -> bool {
    match (
        call["type"].as_str().unwrap_or_default(),
        call["key"].as_str().unwrap_or_default(),
    ) {
        ("verify_gate", _) => false,
        ("git_action", "commit" | MERGE_PR_KEY) => true,
        ("tracker_action", "tracker.issue.create" | RELEASE_PUBLISH_KEY | PREVIEW_TEARDOWN_KEY) => true,
        ("tracker_action", CHECKS_WAIT_KEY | LOCAL_FLOW_KEY) => false,
        // Engine 21 (Tamma #871): each changes something and delivers nothing.
        (ty, key) if ENGINE_21_CALLS.iter().any(|(t, k, _)| (*t, *k) == (ty, key)) => true,
        _ => panic!(
            "{id}: look up the call {call} in Tamma's activity catalog (changes_something) and add it here"
        ),
    }
}

/// Fixed `delivers_changes` expectations for engine 28+ (Tamma #939,
/// `BrainFlowDelivery.cs` at `b1be75c63`: "lands code in the repository").
/// Every catalog test flow must appear here; a missing flow fails the test.
const ENGINE_28_DELIVERS_CHANGES: &[(&str, bool)] = &[
    // Only reads
    ("look-first", false),
    ("read-notes", false),
    // Only edits / worktree / non-landing calls
    ("accept-findings", false),
    ("answer-reviews", false),
    ("contract-part", false),
    ("drop-preview", false),
    ("file-issues", false),
    ("fix-and-check", false),
    ("hold-notes", false),
    ("hosted-notes", false),
    ("hosted-summary", false),
    ("local-notes", false),
    ("requirement-question", false),
    ("research", false),
    ("review-changes", false),
    ("sample-repositories", false),
    ("sample-repository", false),
    ("short-hold", false),
    ("sort-out", false),
    ("spec", false),
    ("spike", false),
    ("split-work", false),
    ("tidy-branches", false),
    ("tool-availability", false),
    // Commits / merges / publishes release itself
    ("commit-notes", true),
    ("commit-plain", true),
    ("merge-when-green", true),
    ("plan", true),
    ("publish-release", true),
    ("release-part", true),
    // Lands only through a child flow (`release-part`)
    ("ship-release", true),
];

fn engine_28_delivers_changes(id: &str) -> bool {
    ENGINE_28_DELIVERS_CHANGES
        .iter()
        .find_map(|&(fid, val)| (fid == id).then_some(val))
        .unwrap_or_else(|| {
            panic!(
                "engine 28 delivers_changes table is missing test flow '{id}'; \
                 check it against BrainFlowDelivery.cs and add it to ENGINE_28_DELIVERS_CHANGES"
            )
        })
}

fn expected_catalog_delivers_changes(id: &str) -> bool {
    let engine: u32 = std::env::var("CELL_CONTRACT_CELL_ENGINE")
        .expect("CELL_CONTRACT_CELL_ENGINE (run.sh sets it)")
        .parse()
        .expect("CELL_CONTRACT_CELL_ENGINE must be a number");
    if engine >= 28 {
        engine_28_delivers_changes(id)
    } else {
        reaches_outside(id)
    }
}

/// The tools a step may have without reaching outside the run's worktree.
const WORKTREE_TOOLS: [&str; 5] = ["read", "grep", "glob", "edit", "write"];

/// A catalog flow's `delivers_changes`, from the store's files, by the rule of
/// Tamma's flows/brain/README.md (the workflow catalog) and
/// `CatalogFlowPolicy.ReachesOutside`: true when a stage of the flow, or of a
/// flow it starts, can change something outside the run's own worktree: one
/// of its calls changes something (call_changes), or, on a stage that is not
/// a gate, an `action_key`, a `human_approval_action`, the proof
/// `action_done`, or a tool other than WORKTREE_TOOLS; the tools of a stage
/// that says `read_only` do not count (Tamma #849). A stage's calls are its
/// `call`, or when it has none its `after` (Tamma `CallsOf`), gate or not.
///
/// Not to be confused with a call's own `delivers` in the activity catalog,
/// which says the call delivers the run's code (a push, a pull request, a
/// merge). The flow's `delivers_changes` says it reaches outside the
/// worktree: `git.release.publish` delivers nothing, and its flow still has
/// `delivers_changes: true`.
fn reaches_outside(id: &str) -> bool {
    let spec = store_spec(id);
    spec["stages"]
        .as_array()
        .expect("stages")
        .iter()
        .any(|stage| {
            let calls: Vec<Value> = if stage["call"].is_object() {
                vec![stage["call"].clone()]
            } else {
                stage["after"].as_array().cloned().unwrap_or_default()
            };
            let calls_change = calls.iter().any(|call| call_changes(id, call));
            // A gate only asks: its own approval, proof and tools stay in the run.
            let outside = stage["kind"] != "gate"
                && (stage.get("action_key").is_some()
                    || stage.get("human_approval_action").is_some()
                    || stage["proof_kind"] == "action_done"
                    || (stage["read_only"] != true
                        && stage["allowed_tools"].as_array().is_some_and(|tools| {
                            tools
                                .iter()
                                .any(|t| !WORKTREE_TOOLS.contains(&t.as_str().expect("tool")))
                        })));
            calls_change
                || outside
                || stage["sub_flow"]["workflow_id"]
                    .as_str()
                    .is_some_and(reaches_outside)
        })
}

/// The stages of the store flow `id` whose `call` has `key`.
fn stages_calling(id: &str, key: &str) -> Vec<Value> {
    store_spec(id)["stages"]
        .as_array()
        .expect("stages")
        .iter()
        .filter(|s| s["call"]["key"] == key)
        .cloned()
        .collect()
}

/// The stage of the store flow `id` that calls `git.release.publish`, by its
/// file: its stage id, its `reads_stages`, and the call as it must reach the
/// client (`{"type", "action", "params"}`). The file gives the stage retries,
/// so that `max_retries` 0 on the wire is the call's own rule.
fn release_stage_of(id: &str) -> (String, Value, Value) {
    let stages = stages_calling(id, RELEASE_PUBLISH_KEY);
    assert_eq!(
        stages.len(),
        1,
        "{id}: one stage calls {RELEASE_PUBLISH_KEY}"
    );
    let stage = &stages[0];
    let call = &stage["call"];
    assert_eq!(call["type"], "tracker_action", "{}", shown(stage));
    assert!(
        call["params"]["items"]["from"].is_string(),
        "{id}: the call does not take its items from a stage: {}",
        shown(stage)
    );
    assert!(
        stage["max_retries"].as_u64().is_some_and(|n| n > 0),
        "{id}: give the stage retries in the file, so that 0 on the wire is the call's rule"
    );
    (
        stage["stage_id"].as_str().expect("stage id").to_string(),
        stage["reads_stages"].clone(),
        json!({"type": call["type"], "action": call["key"], "params": call["params"]}),
    )
}

/// Steps `cur` (whose step is `step`) on with plain receipts until it is at
/// `stage`; returns that step.
async fn step_to(c: &Client<'_>, cur: &mut Cursor, mut step: Value, stage: &str) -> Value {
    while cur.stage != stage {
        let (kind, next) = cur.step(c, as_role(receipt(&[]), &step)).await;
        assert_eq!(kind, "execute", "{}", shown(&next.body));
        step = next.body["decision"]["body"].clone();
    }
    step
}

/// The step at the `git.release.publish` stage of the store flow `id`, as the
/// client got it: exactly the file's call, the file's `reads_stages`, and
/// `max_retries` 0.
fn check_release_step(what: &str, id: &str, step: &Value) {
    let (stage_id, reads, want_call) = release_stage_of(id);
    let calls = step["exact_calls"]
        .as_array()
        .unwrap_or_else(|| panic!("{what}: no exact_calls: {}", shown(step)));
    eprintln!(
        ">>> Release check: {what}: the {stage_id} step's calls {}, reads_stages {}, max_retries {}",
        json!(calls),
        step["reads_stages"],
        step["max_retries"]
    );
    assert_eq!(step["stage_id"], stage_id.as_str(), "{}", shown(step));
    assert_eq!(calls, &vec![want_call], "{what}: {}", shown(step));
    assert_eq!(step["reads_stages"], reads, "{what}: {}", shown(step));
    assert_eq!(step["max_retries"], 0, "{what}: {}", shown(step));
}

/// Engine 16 (Tamma #840): the made-up `publish-release` has a bookkeeping
/// stage whose `git.release.publish` call takes its `items` from an earlier
/// stage's reply (`{"from": "<stage>.<field>"}`); `ship-release` has the same
/// call only in the child flow it starts. A client must declare both
/// `data_calls` and `release_publish` for either: without one of them the
/// catalog of either pool leaves both out and their start there is `422
/// PROTOCOL.UPDATE_REQUIRED`, with no run. With both they are listed with the
/// `delivers_changes` their files give them (reaches_outside), as their starts
/// say too, and the call reaches the client as the file has it, on a step
/// that is never run twice by itself (`max_retries` 0 whatever the file gives
/// the stage), in the root flow and in the child alike. What the client then
/// reports decides: `done` takes the stage on (here the run ends: every later
/// stage is `only_on_fail`), a "no" (`denied`) takes the stage's `denied` route.
async fn release_publish_cases(c: &Client<'_>) {
    const FLOW: &str = "publish-release";
    const PARENT: &str = "ship-release";
    // What the files say.
    let spec = store_spec(FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    let (publish_id, _, _) = release_stage_of(FLOW);
    let at = stages
        .iter()
        .position(|s| s["stage_id"] == publish_id.as_str())
        .expect("the stage");
    assert!(
        stages[at + 1..].iter().all(|s| s["only_on_fail"] == true),
        "{FLOW}: a stage after {publish_id} runs after a done call"
    );
    let denied_to = stages[at]["routes"]["denied"]["goto"]
        .as_str()
        .unwrap_or_else(|| panic!("{FLOW}: {publish_id} has no denied route"));
    let parent = store_spec(PARENT);
    let (ship_id, child_id) = parent["stages"]
        .as_array()
        .expect("stages")
        .iter()
        .find_map(|s| {
            Some((
                s["stage_id"].as_str()?.to_string(),
                s["sub_flow"]["workflow_id"].as_str()?.to_string(),
            ))
        })
        .unwrap_or_else(|| panic!("{PARENT}: no stage starts a child flow"));
    assert!(
        stages_calling(PARENT, RELEASE_PUBLISH_KEY).is_empty(),
        "{PARENT}: the call must be in its child only"
    );
    let (child_publish_id, _, _) = release_stage_of(&child_id);

    // Without one of the two capabilities, on either pool: neither flow is
    // listed, and neither starts.
    for pool in ["desktop", "saas"] {
        let client = on_pool(c, pool);
        for missing in ["release_publish", "data_calls"] {
            let caps: Vec<&str> = EVERY_CAPABILITY
                .split(',')
                .map(str::trim)
                .filter(|c| *c != missing)
                .collect();
            let caps = caps.join(", ");
            let r = catalog_declaring(&client, &caps, &[]).await;
            let listed = catalog_entries(&format!("{pool} pool, without {missing}"), &r);
            for id in [FLOW, PARENT] {
                eprintln!(
                    ">>> Release check: {pool} pool, without {missing}: {id} listed: {}",
                    catalog_entry(&listed, id).is_some()
                );
                assert!(
                    catalog_entry(&listed, id).is_none(),
                    "{pool}: {id} without {missing}: {}",
                    shown(&r.body)
                );
                refused_without_a_run(
                    &client,
                    &format!("Release check: {pool} pool, without {missing} (not in the catalog)"),
                    id,
                    &caps,
                    (StatusCode::UNPROCESSABLE_ENTITY, "PROTOCOL.UPDATE_REQUIRED"),
                )
                .await;
            }
        }
    }

    // With both: listed, available, with the `delivers_changes` the files
    // give each (the parent's through its child).
    let r = catalog_declaring(c, EVERY_CAPABILITY, &[]).await;
    let listed = catalog_entries("with release_publish", &r);
    for id in [FLOW, PARENT] {
        let entry = catalog_entry(&listed, id)
            .unwrap_or_else(|| panic!("{id} is not listed: {}", shown(&r.body)));
        let want = expected_catalog_delivers_changes(id);
        eprintln!(
            ">>> Release check: with release_publish: {id} available={} delivers_changes={} (files: {want})",
            entry["available"], entry["delivers_changes"]
        );
        assert_eq!(entry["available"], true, "{}", shown(entry));
        assert_eq!(entry["delivers_changes"], want, "{}", shown(entry));
    }

    // The parent, to its child's call: the child's step is as the child's
    // file has it.
    let parent_entry = catalog_entry(&listed, PARENT).expect("listed").clone();
    let started = start_declaring(c, PARENT, EVERY_CAPABILITY).await;
    assert_eq!(started.status, StatusCode::OK, "{}", shown(&started.body));
    let parent_want = expected_catalog_delivers_changes(PARENT);
    eprintln!(
        ">>> Release check: start of {PARENT}: delivers_changes={} (catalog: {}, files: {parent_want})",
        started.body["delivers_changes"],
        parent_entry["delivers_changes"],
    );
    assert_eq!(
        started.body["delivers_changes"],
        parent_want,
        "{}",
        shown(&started.body)
    );
    assert_eq!(
        started.body["delivers_changes"],
        parent_entry["delivers_changes"],
        "{}",
        shown(&started.body)
    );
    let mut root = Cursor::from_start(&started);
    let mut step = started.body["directive"].clone();
    let spawn = loop {
        let (kind, next) = root.step(c, as_role(receipt(&[]), &step)).await;
        if kind == "spawn_sub_workflows" {
            break next;
        }
        assert_eq!(kind, "execute", "{}", shown(&next.body));
        step = next.body["decision"]["body"].clone();
    };
    let body = &spawn.body["decision"]["body"];
    assert_eq!(body["stage_id"], ship_id.as_str(), "{}", shown(body));
    assert_eq!(
        body["children"][0]["workflow_id"],
        child_id.as_str(),
        "{}",
        shown(body)
    );
    let mut children = children_of(&spawn);
    assert_eq!(children.len(), 1, "{}", shown(body));
    let (_, _, mut child) = children.remove(0);
    let child_step = step_to(
        c,
        &mut child,
        body["children"][0]["directive"].clone(),
        &child_publish_id,
    )
    .await;
    check_release_step(
        &format!("{PARENT}'s child {child_id}"),
        &child_id,
        &child_step,
    );
    let cancelled = cancel(c, &root.run_token).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );

    // One run of the root flow to the call for each answer the client may give.
    let flow_want = expected_catalog_delivers_changes(FLOW);
    for outcome in ["done", "denied"] {
        let start = start_declaring(c, FLOW, EVERY_CAPABILITY).await;
        assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
        eprintln!(
            ">>> Release check: start of {FLOW} ({outcome} run): delivers_changes={} (files: {flow_want})",
            start.body["delivers_changes"],
        );
        assert_eq!(
            start.body["delivers_changes"],
            flow_want,
            "{}",
            shown(&start.body)
        );
        let mut cur = Cursor::from_start(&start);
        assert_eq!(cur.stage, stages[0]["stage_id"].as_str().expect("stage id"));
        let step = step_to(c, &mut cur, start.body["directive"].clone(), &publish_id).await;
        check_release_step(&format!("{FLOW} ({outcome} run)"), FLOW, &step);
        let mut reply = receipt(&[]);
        reply["action_outcome"] = json!(outcome);
        let (kind, after) = cur.step(c, reply).await;
        eprintln!(
            ">>> Release check: {publish_id} reported {outcome}: {kind}, next stage {}",
            after.body["decision"]["body"]["stage_id"]
        );
        if outcome == "done" {
            assert_eq!(kind, "complete", "{}", shown(&after.body));
        } else {
            assert_eq!(kind, "execute", "{}", shown(&after.body));
            assert_eq!(cur.stage, denied_to, "{}", shown(&after.body));
            let cancelled = cancel(c, &after.body["run_token"]).await;
            assert_eq!(
                cancelled.status,
                StatusCode::OK,
                "{}",
                shown(&cancelled.body)
            );
        }
    }
}

/// Tamma engine 17 (#849): the capability of a client that keeps a step
/// that says `read_only` to reads.
const READ_ONLY_STEPS: &str = "read_only_steps";
/// Tamma engine 18 (#853): the capability of a client that makes the calls
/// `merge_pull_request` and `forge.pr.checks.wait`.
const PR_DELIVERY: &str = "pr_delivery";
/// Tamma engine 18 (#853): the capability of a client that makes the call
/// `preview.teardown`.
const PREVIEW_TEARDOWN: &str = "preview_teardown";
/// The made-up flow with a stage that may only read.
const READ_ONLY_FLOW: &str = "look-first";
/// The made-up flow that waits for its pull request's checks and merges it.
const PR_FLOW: &str = "merge-when-green";
/// The made-up flow that takes down a preview an earlier stage handed back.
const PREVIEW_FLOW: &str = "drop-preview";
/// Tamma engine 19 (#854): the capability of a client that runs its shared
/// flow `run.worktrees.prepare` for the call `local_flow.run`.
const LOCAL_FLOWS: &str = "local_flows";
/// The made-up flow that runs `sample-repository` for each repository it lists.
const LOCAL_FLOW_PARENT: &str = "sample-repositories";
/// Its child, whose first stage calls `local_flow.run`.
const LOCAL_FLOW_CHILD: &str = "sample-repository";
const LOCAL_FLOW_KEY: &str = "local_flow.run";
const CHECKS_WAIT_KEY: &str = "forge.pr.checks.wait";
const MERGE_PR_KEY: &str = "merge_pull_request";
const PREVIEW_TEARDOWN_KEY: &str = "preview.teardown";
/// The tools a `read_only` step may have (Tamma #849, and #853's three
/// that read git, the code host and the tracker without a shell).
const READ_ONLY_TOOLS: [&str; 7] = [
    "read",
    "grep",
    "glob",
    "bash",
    "git_read",
    "forge_read",
    "tracker_read",
];

/// Cells with stages that may only read (Tamma #849, engine 17): run.sh
/// reads it from their source.
fn read_only_steps() -> bool {
    std::env::var("CELL_CONTRACT_READ_ONLY_STEPS").is_ok_and(|v| v == "1")
}

/// Cells with the pull request calls (Tamma #853, engine 18): run.sh reads
/// it from their source.
fn pr_delivery() -> bool {
    std::env::var("CELL_CONTRACT_PR_DELIVERY").is_ok_and(|v| v == "1")
}

/// Cells with the preview teardown call (Tamma #853, engine 18): run.sh
/// reads it from their source.
fn preview_teardown() -> bool {
    std::env::var("CELL_CONTRACT_PREVIEW_TEARDOWN").is_ok_and(|v| v == "1")
}

/// Cells with the call that runs a shared flow of the client (Tamma #854,
/// engine 19): run.sh reads it from their source.
fn local_flows() -> bool {
    std::env::var("CELL_CONTRACT_LOCAL_FLOWS").is_ok_and(|v| v == "1")
}

/// Cells whose catalog flows wait for the person, with no deadline, at a
/// `needs_approval` or `blocked` the stage has no route for and no
/// `timeout_seconds` (Tamma #848). Older cells end such a wait after an
/// hour. run.sh reads it from their source.
fn open_approval_waits() -> bool {
    std::env::var("CELL_CONTRACT_OPEN_APPROVAL_WAITS").is_ok_and(|v| v == "1")
}

/// Whether this gateway takes `capability` from the client capability
/// header. It ignores a token it does not know, so a catalog request (which
/// negotiates through the header only) never carries it to the cell; a
/// start's body carries every capability as it is.
fn gateway_negotiates(capability: &str) -> bool {
    let mut req: tamma_brain_protocol::StartRunRequest =
        serde_json::from_value(json!({"workflow_id": "probe", "issue": issue()}))
            .expect("a start request");
    tamma_brain_protocol::merge_header_capabilities_all(&mut req, [capability])
        .expect("one capability");
    tamma_brain_protocol::client_declares(req.capabilities.as_deref(), capability)
}

/// gateway_negotiates, and a gateway that must take `capability` from the
/// header (REQUIRE_GATEWAY_<CAPABILITY>=1, its matrix entry) fails the run
/// if it does not.
fn header_takes(capability: &str) -> bool {
    let passes = gateway_negotiates(capability);
    let required = std::env::var(format!("REQUIRE_GATEWAY_{}", capability.to_uppercase()))
        .is_ok_and(|v| v == "1");
    assert!(
        passes || !required,
        "this cell version requires a gateway that takes {capability} from the header"
    );
    passes
}

/// Whether the gateway the test runs takes `capability` from the header:
/// printed, and required when REQUIRE_GATEWAY_<feature>=1 (its matrix
/// entry), which fails the run if it does not.
fn gateway_check(check: &str, feature: &str, capability: &str) -> bool {
    let passes = gateway_negotiates(capability);
    let required = std::env::var(format!("REQUIRE_GATEWAY_{feature}")).is_ok_and(|v| v == "1");
    eprintln!(
        ">>> {check}: this gateway takes {capability} from the header: {passes} (required: {})",
        u8::from(required)
    );
    assert!(
        passes || !required,
        "this cell version requires a gateway that passes {capability}"
    );
    passes
}

/// Says that the run cases of `flow`, started with `capability`, did not
/// run: this gateway does not take the capability (one before the gateway
/// PR that added it: #119 for engines 17 to 19, #127 for engine 20's
/// `marked_answers`, the engine 21 gateway PR for engine 21's). With
/// REQUIRE_GATEWAY_<feature>=1, as CI sets it, gateway_check fails instead.
fn step_cases_not_checked(check: &str, flow: &str, capability: &str) {
    let pr = if capability == MARKED_ANSWERS {
        "#127, the gateway PR for engine 20"
    } else if [
        tamma_brain_protocol::CAPABILITY_REFUSAL_DISPUTE,
        tamma_brain_protocol::CAPABILITY_REFUSAL_FLOWS,
    ]
    .contains(&capability)
    {
        "the gateway PR for engine 22 (Tamma b1bd00b5)"
    } else if capability == RED_TESTS_EDITED
        || ENGINE_21_CALLS.iter().any(|(_, _, c)| *c == capability)
    {
        "the gateway PR for engine 21 (Tamma a24fdbf5)"
    } else {
        "#119, the gateway PR for engines 17 to 19"
    };
    eprintln!(
        ">>> {check}: the runs of {flow} with {capability} NOT CHECKED: this gateway does not take {capability} ({pr})"
    );
}

/// EVERY_CAPABILITY without `capability`.
fn every_capability_but(capability: &str) -> String {
    EVERY_CAPABILITY
        .split(',')
        .map(str::trim)
        .filter(|c| *c != capability)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A v2 start of `workflow` that declares `capabilities` in its body. The
/// gateway passes a body's capabilities on to the cell as they are, ones it
/// does not know too.
async fn start_declaring_in_body(c: &Client<'_>, workflow: &str, capabilities: &str) -> Resp {
    let caps: Vec<&str> = capabilities
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .collect();
    c.post(
        "/v1/workflows/start",
        json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2", "capabilities": caps}),
    )
    .await
}

/// Without `capability` (every other one declared), on either pool: the
/// catalog leaves `flow` out, and a start of it, with the capabilities in the
/// header or in the body, is `422 PROTOCOL.UPDATE_REQUIRED`, with no run and
/// the seat's active runs as they were.
async fn left_out_without(c: &Client<'_>, check: &str, flow: &str, capability: &str) {
    let caps = every_capability_but(capability);
    for pool in ["desktop", "saas"] {
        let client = on_pool(c, pool);
        let r = catalog_declaring(&client, &caps, &[]).await;
        let listed = catalog_entries(&format!("{pool} pool, without {capability}"), &r);
        eprintln!(
            ">>> {check}: {pool} pool, without {capability}: {flow} listed: {}",
            catalog_entry(&listed, flow).is_some()
        );
        assert!(
            catalog_entry(&listed, flow).is_none(),
            "{pool}: {flow} without {capability}: {}",
            shown(&r.body)
        );
        for in_body in [false, true] {
            refused_without_a_run_as(
                &client,
                &format!(
                    "{check}: {pool} pool, without {capability}, in the {}",
                    if in_body { "body" } else { "header" }
                ),
                flow,
                &caps,
                (StatusCode::UNPROCESSABLE_ENTITY, "PROTOCOL.UPDATE_REQUIRED"),
                in_body,
            )
            .await;
        }
    }
}

/// With every capability, through a gateway that takes `capability` from
/// the header: the catalog lists `flow`, available, with the
/// `delivers_changes` its files give it; a start of it from the header
/// agrees.
async fn listed_with(c: &Client<'_>, check: &str, flow: &str) {
    let r = catalog_declaring(c, EVERY_CAPABILITY, &[]).await;
    let listed = catalog_entries(&format!("{check}: every capability"), &r);
    let entry = catalog_entry(&listed, flow)
        .unwrap_or_else(|| panic!("{flow} is not listed: {}", shown(&r.body)))
        .clone();
    let want = expected_catalog_delivers_changes(flow);
    eprintln!(
        ">>> {check}: every capability: {flow} available={} delivers_changes={} (files: {want})",
        entry["available"], entry["delivers_changes"]
    );
    assert_eq!(entry["available"], true, "{}", shown(&entry));
    assert_eq!(entry["delivers_changes"], want, "{}", shown(&entry));
    let started = start_declaring(c, flow, EVERY_CAPABILITY).await;
    start_matches_catalog(c, &entry, &started).await;
}

/// A start of `flow` declaring every capability in its body: 200, with the
/// `delivers_changes` the files give the flow, at the file's first stage.
async fn started_in_body(c: &Client<'_>, check: &str, flow: &str) -> (Cursor, Value) {
    let start = start_declaring_in_body(c, flow, EVERY_CAPABILITY).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let want = expected_catalog_delivers_changes(flow);
    eprintln!(
        ">>> {check}: start of {flow}, capabilities in the body: delivers_changes={} (files: {want})",
        start.body["delivers_changes"],
    );
    assert_eq!(
        start.body["delivers_changes"],
        want,
        "{}",
        shown(&start.body)
    );
    let cur = Cursor::from_start(&start);
    let first = store_spec(flow)["stages"][0]["stage_id"].clone();
    assert_eq!(cur.stage, first.as_str().expect("stage id"));
    (cur, start.body["directive"].clone())
}

/// The one stage of the store flow `id` whose `call` has `key`, and the call
/// as it must reach the client: a `tracker_action`'s or a `forge_action`'s
/// `action` and `params`, a `git_action`'s `action_key` and, from engine 21,
/// its `params`.
fn call_stage_of(id: &str, key: &str) -> (Value, Value) {
    let stages = stages_calling(id, key);
    assert_eq!(stages.len(), 1, "{id}: one stage calls {key}");
    let stage = stages[0].clone();
    let call = &stage["call"];
    let wire = match call["type"].as_str().expect("call type") {
        "tracker_action" if call.get("params").is_some() => {
            json!({"type": "tracker_action", "action": key, "params": call["params"]})
        }
        "tracker_action" => json!({"type": "tracker_action", "action": key}),
        "git_action" if call.get("params").is_some() => {
            json!({"type": "git_action", "action_key": key, "params": call["params"]})
        }
        "git_action" => json!({"type": "git_action", "action_key": key}),
        "forge_action" => json!({"type": "forge_action", "action": key, "params": call["params"]}),
        other => panic!("{id}: a {other} call"),
    };
    (stage, wire)
}

/// The step at a stage with a call, as the client got it: exactly that call
/// and no model turn, the file's `reads_stages`, and `max_retries` 0 when
/// the call changes something (nothing then runs it twice by itself).
fn check_call_step(check: &str, id: &str, step: &Value, stage: &Value, wire: &Value) {
    eprintln!(
        ">>> {check}: the {} step's calls {}, reads_stages {}, max_retries {}",
        stage["stage_id"], step["exact_calls"], step["reads_stages"], step["max_retries"]
    );
    assert_eq!(step["stage_id"], stage["stage_id"], "{}", shown(step));
    assert_eq!(
        step["exact_calls"],
        json!([wire]),
        "{check}: {}",
        shown(step)
    );
    assert_eq!(
        step["reads_stages"],
        stage["reads_stages"],
        "{check}: {}",
        shown(step)
    );
    if call_changes(id, &stage["call"]) {
        assert_eq!(step["max_retries"], 0, "{check}: {}", shown(step));
    }
}

/// The client's receipt of a call with no model turn, as Tamma's contract
/// fixture has it.
fn call_receipt(key: &str, outcome: &str) -> Value {
    json!({"status": "succeeded", "documents": [], "action_outcome": outcome, "action_key": key})
}

/// Engine 17 (Tamma #849, and #853's read tools): the made-up `look-first`
/// has a stage that says `read_only: true`, with a shell and the three
/// tools that read git, the code host and the tracker. Without
/// `read_only_steps` it is left out of the catalog and does not start
/// (left_out_without). With it, it starts with `delivers_changes` false (a
/// shell in such a stage is no change), and its step has exactly the
/// file's tools, each one a read-only stage may have; the next stage's
/// step does not say `read_only`. The catalog lists the flow too, and the
/// step says `"read_only": true`. All but the flow left out need a gateway
/// that knows the capability (gateway_negotiates): one before #119 drops the
/// field.
async fn read_only_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Read-only check";
    let spec = store_spec(READ_ONLY_FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    let at = stages
        .iter()
        .position(|s| s["read_only"] == true)
        .unwrap_or_else(|| panic!("{READ_ONLY_FLOW}: no read_only stage"));
    assert_eq!(at, 0, "{READ_ONLY_FLOW}: the read_only stage comes first");
    let mut want_tools: Vec<String> = stages[at]["allowed_tools"]
        .as_array()
        .expect("allowed_tools")
        .iter()
        .map(|t| t.as_str().expect("tool").to_string())
        .collect();
    want_tools.sort();
    for t in ["git_read", "forge_read", "tracker_read"] {
        assert!(
            want_tools.iter().any(|w| w == t),
            "{READ_ONLY_FLOW}: give the read_only stage {t}"
        );
    }
    assert!(
        !reaches_outside(READ_ONLY_FLOW),
        "{READ_ONLY_FLOW}: only the read_only stage may have a shell"
    );

    left_out_without(c, CHECK, READ_ONLY_FLOW, READ_ONLY_STEPS).await;
    if !gateway {
        step_cases_not_checked(CHECK, READ_ONLY_FLOW, READ_ONLY_STEPS);
        return;
    }
    listed_with(c, CHECK, READ_ONLY_FLOW).await;

    let (mut cur, step) = started_in_body(c, CHECK, READ_ONLY_FLOW).await;
    let tools = provider_tools(&step);
    eprintln!(
        ">>> {CHECK}: the {} step: tools {tools:?}, read_only {}",
        cur.stage,
        step.get("read_only").unwrap_or(&Value::Null)
    );
    assert_eq!(tools, want_tools, "{}", shown(&step));
    assert!(
        tools.iter().all(|t| READ_ONLY_TOOLS.contains(&t.as_str())),
        "{}",
        shown(&step)
    );
    assert_eq!(step["read_only"], true, "{}", shown(&step));
    let (kind, next) = cur.step(c, as_role(receipt(&[]), &step)).await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    let next_step = &next.body["decision"]["body"];
    assert_eq!(cur.stage, stages[at + 1]["stage_id"].as_str().expect("id"));
    assert!(next_step.get("read_only").is_none(), "{}", shown(next_step));
    let (kind, done) = cur.step(c, as_role(receipt(&[]), next_step)).await;
    eprintln!(">>> {CHECK}: {READ_ONLY_FLOW} after its last stage: {kind}");
    assert_eq!(kind, "complete", "{}", shown(&done.body));
}

/// What the stage's route for `result` must lead to: `next`, the next
/// stage's step; `escalate`, the run's escalation; `ask`, a wait for the
/// person at the same stage.
fn result_leads_to(stages: &[Value], at: usize, result: &str) -> (&'static str, Option<String>) {
    let route = &stages[at]["routes"][result];
    match route.as_str() {
        Some("next") => (
            "execute",
            Some(
                stages[at + 1]["stage_id"]
                    .as_str()
                    .expect("stage id")
                    .to_string(),
            ),
        ),
        Some("escalate") => ("escalate", None),
        Some("ask") => (
            "await_human",
            Some(stages[at]["stage_id"].as_str().expect("id").to_string()),
        ),
        _ => panic!("result {result}: route {route}: say here what it leads to"),
    }
}

/// The test's clock, in milliseconds since the epoch.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

/// A wait the cell made at a `needs_approval` or `blocked` that `stage` (of
/// a flow with routes, Tamma `UsesRoutes`) has no route for, on the wait
/// itself and on the seat's active runs. With the stage's
/// `timeout_seconds` (60 to 86400) it ends that long after it was made, on
/// every cell. Without it, cells with Tamma #848 give it no deadline
/// (`expires_at_ms` 0); older ones the default hour
/// (`WaitForHumanResponseActivity.DefaultTimeoutSeconds`).
async fn check_open_wait(
    c: &Client<'_>,
    check: &str,
    workflow: &str,
    stage: &Value,
    wait: &Value,
    made_at: u64,
) {
    let run = active_run_of(c, workflow).await;
    let expires = wait["expires_at_ms"].as_u64().expect("expires_at_ms");
    let want_secs = match stage["timeout_seconds"].as_u64() {
        Some(t) => Some(t.clamp(60, 86_400)),
        None if open_approval_waits() => None,
        None => Some(3_600),
    };
    eprintln!(
        ">>> {check}: {workflow} waits at {} ({} {}): expires_at_ms {} ({}), on /active {}; the stage's timeout_seconds {}, so want {}",
        wait["stage_id"],
        wait["kind"],
        wait["reason_code"],
        expires,
        if expires == 0 {
            "no deadline".to_string()
        } else {
            format!("{}s after the step", expires.saturating_sub(made_at) / 1000)
        },
        run["wait"]["expires_at_ms"],
        stage["timeout_seconds"],
        want_secs.map_or("no deadline".to_string(), |s| format!("{s}s"))
    );
    assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(&run));
    assert_eq!(
        run["wait"]["expires_at_ms"],
        wait["expires_at_ms"],
        "{}",
        shown(&run)
    );
    match want_secs {
        None => assert_eq!(expires, 0, "{check}: {}", shown(wait)),
        Some(secs) => assert!(
            expires >= made_at + secs * 1000 - 30_000 && expires <= now_ms() + secs * 1000 + 30_000,
            "{check}: not {secs}s: {}",
            shown(wait)
        ),
    }
}

/// Engine 18 (Tamma #853): the made-up `merge-when-green` waits for the
/// checks of the run's own pull request (`forge.pr.checks.wait`, no `pr`,
/// with `deadline_minutes`), then merges it (`git_action
/// merge_pull_request`). Without `pr_delivery` it is left out and does not
/// start (left_out_without). With it, each call reaches the client as the
/// file has it, and each `result` the client reports takes the wait stage's
/// route for it: `passed` the merge, `checks_failed` and `still_running`
/// theirs. A done merge ends the run. A merge the client reports as
/// `needs_approval`, which the stage has no route for, waits for the
/// person (Tamma #848: no deadline). Through a gateway that knows the
/// capability the catalog lists the flow too.
async fn pr_delivery_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "PR delivery check";
    let spec = store_spec(PR_FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    let (wait_stage, wait_call) = call_stage_of(PR_FLOW, CHECKS_WAIT_KEY);
    let (merge_stage, merge_call) = call_stage_of(PR_FLOW, MERGE_PR_KEY);
    let at = stages
        .iter()
        .position(|s| s["stage_id"] == wait_stage["stage_id"])
        .expect("the wait stage");
    assert!(
        wait_stage["call"]["params"].get("pr").is_none(),
        "{PR_FLOW}: the wait is for the run's own pull request"
    );
    assert!(
        wait_stage["call"]["params"]["deadline_minutes"].is_u64(),
        "{PR_FLOW}: the wait has a deadline (so still_running is a result)"
    );
    assert_eq!(
        wait_stage["result"],
        json!(["passed", "checks_failed", "still_running"]),
        "{PR_FLOW}: every result of a wait with a deadline"
    );
    assert_eq!(
        result_leads_to(stages, at, "passed").1.as_deref(),
        merge_stage["stage_id"].as_str(),
        "{PR_FLOW}: passed checks lead to the merge"
    );
    assert!(
        stages[at + 2..].is_empty() && stages[at + 1]["stage_id"] == merge_stage["stage_id"],
        "{PR_FLOW}: the merge is the last stage"
    );
    assert!(
        reaches_outside(PR_FLOW),
        "{PR_FLOW}: a merge changes something"
    );

    left_out_without(c, CHECK, PR_FLOW, PR_DELIVERY).await;
    if !gateway {
        step_cases_not_checked(CHECK, PR_FLOW, PR_DELIVERY);
        return;
    }
    listed_with(c, CHECK, PR_FLOW).await;

    let results = wait_stage["result"].as_array().expect("result").clone();
    for result in results.iter().map(|r| r.as_str().expect("result")) {
        let (mut cur, first) =
            started_in_body(c, &format!("{CHECK} ({result} run)"), PR_FLOW).await;
        let wait_id = wait_stage["stage_id"].as_str().expect("id");
        let step = step_to(c, &mut cur, first, wait_id).await;
        check_call_step(
            &format!("{CHECK} ({result} run)"),
            PR_FLOW,
            &step,
            &wait_stage,
            &wait_call,
        );
        let mut reply = call_receipt(CHECKS_WAIT_KEY, "done");
        reply["result"] = json!(result);
        let (kind, after) = cur.step(c, reply).await;
        let body = &after.body["decision"]["body"];
        eprintln!(
            ">>> {CHECK}: {wait_id} reported {result}: {kind}, stage {}, body {}",
            body["stage_id"],
            shown(body)
        );
        let (want_kind, want_stage) = result_leads_to(stages, at, result);
        assert_eq!(kind, want_kind, "{result}: {}", shown(&after.body));
        if let Some(stage) = &want_stage {
            assert_eq!(body["stage_id"], stage.as_str(), "{}", shown(body));
        }
        match kind.as_str() {
            "execute" => {
                check_call_step(
                    &format!("{CHECK} ({result} run)"),
                    PR_FLOW,
                    body,
                    &merge_stage,
                    &merge_call,
                );
                let (kind, done) = cur.step(c, call_receipt(MERGE_PR_KEY, "done")).await;
                eprintln!(
                    ">>> {CHECK}: the merge reported done: {kind} {}",
                    shown(&done.body["decision"]["body"])
                );
                assert_eq!(kind, "complete", "{}", shown(&done.body));
            }
            "await_human" => {
                let cancelled = cancel(c, &after.body["run_token"]).await;
                assert_eq!(
                    cancelled.status,
                    StatusCode::OK,
                    "{}",
                    shown(&cancelled.body)
                );
            }
            // An escalation ends the run; a cancel then finds nothing to do,
            // and the seat keeps no run of the flow either way.
            _ => {
                let cancelled = cancel(c, &after.body["run_token"]).await;
                eprintln!(
                    ">>> {CHECK}: cancel after {kind}: HTTP {} {}",
                    cancelled.status.as_u16(),
                    cancelled.body["code"]
                );
                assert!(
                    cancelled.status.as_u16() < 500,
                    "{}",
                    shown(&cancelled.body)
                );
            }
        }
    }

    // A merge the client must ask the person about, which its stage has no
    // route for.
    let (mut cur, first) =
        started_in_body(c, &format!("{CHECK} (merge needs approval)"), PR_FLOW).await;
    step_to(
        c,
        &mut cur,
        first,
        wait_stage["stage_id"].as_str().expect("id"),
    )
    .await;
    let mut passed = call_receipt(CHECKS_WAIT_KEY, "done");
    passed["result"] = json!("passed");
    let (kind, at_merge) = cur.step(c, passed).await;
    assert_eq!(kind, "execute", "{}", shown(&at_merge.body));
    let made_at = now_ms();
    let (kind, waits) = cur
        .step(c, call_receipt(MERGE_PR_KEY, "needs_approval"))
        .await;
    assert_eq!(kind, "await_human", "{}", shown(&waits.body));
    let wait = &waits.body["decision"]["body"];
    assert_eq!(wait["stage_id"], merge_stage["stage_id"], "{}", shown(wait));
    check_open_wait(
        c,
        &format!("{CHECK}, #848"),
        PR_FLOW,
        &merge_stage,
        wait,
        made_at,
    )
    .await;
    let cancelled = cancel(c, &waits.body["run_token"]).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
}

/// Engine 18 (Tamma #853): the made-up `drop-preview` has a stage that hands
/// back a preview's id in its `output.local` (only the client has it) and a
/// later one whose `preview.teardown` takes it as its `environment_id`, a
/// fill of that field. Without `preview_teardown` it is left out and does
/// not start (left_out_without). With it, the first step carries the file's
/// `output`, the teardown step exactly the file's call, its `reads_stages`
/// and `max_retries` 0, and a done teardown ends the run. Through a gateway
/// that knows the capability the catalog lists the flow too.
async fn preview_teardown_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Preview teardown check";
    let spec = store_spec(PREVIEW_FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    let (remove_stage, remove_call) = call_stage_of(PREVIEW_FLOW, PREVIEW_TEARDOWN_KEY);
    assert!(
        remove_stage["call"]["params"]["environment_id"]["fill"].is_string(),
        "{PREVIEW_FLOW}: environment_id is a fill"
    );
    assert_eq!(
        stages.len(),
        2,
        "{PREVIEW_FLOW}: the preview, then its teardown"
    );
    assert!(
        reaches_outside(PREVIEW_FLOW),
        "{PREVIEW_FLOW}: a teardown changes something"
    );

    left_out_without(c, CHECK, PREVIEW_FLOW, PREVIEW_TEARDOWN).await;
    if !gateway {
        step_cases_not_checked(CHECK, PREVIEW_FLOW, PREVIEW_TEARDOWN);
        return;
    }
    listed_with(c, CHECK, PREVIEW_FLOW).await;

    let (mut cur, first) = started_in_body(c, CHECK, PREVIEW_FLOW).await;
    eprintln!(
        ">>> {CHECK}: the {} step's output {}",
        cur.stage, first["output"]
    );
    assert_eq!(first["output"], stages[0]["output"], "{}", shown(&first));
    let (kind, next) = cur.step(c, as_role(receipt(&[]), &first)).await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    check_call_step(
        CHECK,
        PREVIEW_FLOW,
        &next.body["decision"]["body"],
        &remove_stage,
        &remove_call,
    );
    let (kind, done) = cur
        .step(c, call_receipt(PREVIEW_TEARDOWN_KEY, "done"))
        .await;
    eprintln!(
        ">>> {CHECK}: the teardown reported done: {kind} {}",
        shown(&done.body["decision"]["body"])
    );
    assert_eq!(kind, "complete", "{}", shown(&done.body));
}

/// The made-up `sample-repositories` started with every capability in the
/// body and its list step reporting one target: its one child,
/// `sample-repository`, at its first step. Returns the root's cursor, the
/// child's, and the child's step.
async fn local_flow_child(c: &Client<'_>, check: &str) -> (Cursor, Cursor, Value) {
    let (mut root, list) = started_in_body(c, check, LOCAL_FLOW_PARENT).await;
    let mut listed = as_role(receipt(&[]), &list);
    listed["targets"] = json!(1);
    let (kind, spawn) = root.step(c, listed).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", shown(&spawn.body));
    let body = &spawn.body["decision"]["body"];
    assert_eq!(
        body["children"][0]["workflow_id"],
        LOCAL_FLOW_CHILD,
        "{}",
        shown(body)
    );
    let mut children = children_of(&spawn);
    assert_eq!(children.len(), 1, "{}", shown(body));
    let (_, _, child) = children.remove(0);
    (root, child, body["children"][0]["directive"].clone())
}

/// Engine 19 (Tamma #854): the made-up `sample-repositories` (Tamma's flow
/// README example) runs `sample-repository` for each repository it lists,
/// and the child's first stage is a `local_flow.run` call of the client's
/// shared flow `run.worktrees.prepare`, which hands back the checkout's
/// `branch` in its `output.local`. Without `local_flows` the parent is left
/// out and does not start (left_out_without), though only its child has
/// the call. With it, the child's step is exactly the file's call (`flow`
/// and nothing else: `repository` is the target's), its `output` the
/// file's; a done call takes the child to its next stage. Through a gateway
/// that knows the capability the catalog lists the parent too.
async fn local_flow_cases(c: &Client<'_>, gateway: bool) {
    const CHECK: &str = "Local flow check";
    let (prepare, wire) = call_stage_of(LOCAL_FLOW_CHILD, LOCAL_FLOW_KEY);
    assert_eq!(
        prepare["call"]["params"],
        json!({"flow": "run.worktrees.prepare"}),
        "{LOCAL_FLOW_CHILD}: the README's call"
    );
    assert!(
        stages_calling(LOCAL_FLOW_PARENT, LOCAL_FLOW_KEY).is_empty(),
        "{LOCAL_FLOW_PARENT}: the call must be in its child only"
    );
    let child_spec = store_spec(LOCAL_FLOW_CHILD);
    let next_stage = child_spec["stages"][1]["stage_id"].clone();

    left_out_without(c, CHECK, LOCAL_FLOW_PARENT, LOCAL_FLOWS).await;
    if !gateway {
        step_cases_not_checked(CHECK, LOCAL_FLOW_PARENT, LOCAL_FLOWS);
        return;
    }
    listed_with(c, CHECK, LOCAL_FLOW_PARENT).await;

    let (root, mut child, step) = local_flow_child(c, CHECK).await;
    check_call_step(CHECK, LOCAL_FLOW_CHILD, &step, &prepare, &wire);
    eprintln!(
        ">>> {CHECK}: the {} step's output {}",
        child.stage, step["output"]
    );
    assert_eq!(step["output"], prepare["output"], "{}", shown(&step));
    let (kind, next) = child.step(c, call_receipt(LOCAL_FLOW_KEY, "done")).await;
    eprintln!(
        ">>> {CHECK}: the call reported done: {kind}, stage {}",
        next.body["decision"]["body"]["stage_id"]
    );
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    assert_eq!(child.stage, next_stage.as_str().expect("id"));
    let cancelled = cancel(c, &root.run_token).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
}

/// Tamma engine 20 (#867): the capability of a client whose Orchestrator
/// answers only options a wait marks `orchestrator: true`, in the coded
/// Desktop flows too.
const MARKED_ANSWERS: &str = "marked_answers";
/// The made-up engine 20 flow whose step's `output` has `repair_turns`.
const REPAIR_FLOW: &str = "hosted-summary";
/// Where a cell keeps a run's events (Tamma `DesktopStepMailbox.EventsProperty`).
const EVENTS_PROPERTY: &str = "Tamma:BrainCell:Events";

/// Cells that carry what Tamma assumed in the coded Desktop flows (Tamma
/// #862, engine 20): run.sh reads it from their source.
fn assumptions_found() -> bool {
    std::env::var("CELL_CONTRACT_ASSUMPTIONS").is_ok_and(|v| v == "1")
}

/// Cells that keep an automatic answer to the options marked for the
/// Orchestrator (Tamma #867, engine 20): run.sh reads it from their source.
fn marked_answers_found() -> bool {
    std::env::var("CELL_CONTRACT_MARKED_ANSWERS").is_ok_and(|v| v == "1")
}

/// Cells that answer a run whose stored events cannot be read with
/// `history_incomplete` (Tamma #869, engine 20): run.sh reads it from their
/// source.
fn history_incomplete_found() -> bool {
    std::env::var("CELL_CONTRACT_HISTORY_INCOMPLETE").is_ok_and(|v| v == "1")
}

/// Cells with a step `output`'s `repair_turns` (Tamma #869, engine 20):
/// run.sh reads it from their source.
fn repair_turns_found() -> bool {
    std::env::var("CELL_CONTRACT_REPAIR_TURNS").is_ok_and(|v| v == "1")
}

/// One query in the Desktop pool's database (the compose project run.sh
/// started), its rows unaligned, one per line, without the command tag.
fn desktop_db(sql: &str) -> String {
    let files = std::env::var("CELL_CONTRACT_COMPOSE_FILES").expect("compose files");
    let out = compose(&files)
        .args([
            "exec",
            "-T",
            "elsa-desktop-db",
            "psql",
            "-U",
            "elsa",
            "-d",
            "elsa",
            "-qtA",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            sql,
        ])
        .output()
        .expect("docker compose exec elsa-desktop-db psql");
    assert!(
        out.status.success(),
        "psql failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("psql output")
}

/// The cell instance of a run, from its token.
fn elsa_instance_of(c: &Client<'_>, token: &Value) -> String {
    let claims =
        c.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(token.as_str().expect("token"))
            .expect("token");
    claims.cell.expect("a cell run").elsa_instance_id
}

/// The run's events, as `/v1/workflows/events` answers them.
async fn run_events(c: &Client<'_>, check: &str, token: &Value) -> Value {
    let ev = c
        .post("/v1/workflows/events", json!({"run_token": token}))
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{check}: {}", shown(&ev.body));
    ev.body
}

/// Elsa's table of workflow instances in the Desktop pool's database.
fn instances_table(check: &str) -> String {
    let schema = desktop_db(
        "SELECT table_schema FROM information_schema.tables WHERE table_name = 'WorkflowInstances' \
         ORDER BY table_schema LIMIT 1",
    );
    let schema = schema.trim();
    assert!(!schema.is_empty(), "{check}: no WorkflowInstances table");
    format!("\"{schema}\".\"WorkflowInstances\"")
}

/// Replaces the stored event list of the run of `token` in the Desktop
/// pool's database by text that is no list, in exactly that run's instance.
fn garble_events(c: &Client<'_>, check: &str, token: &Value) {
    let instance = elsa_instance_of(c, token);
    let table = instances_table(check);
    let key = format!("\"{EVENTS_PROPERTY}\":\"");
    // The property's JSON string, whatever it holds, becomes `not json`.
    let updated = desktop_db(&format!(
        "UPDATE {table} SET \"Data\" = regexp_replace(\"Data\", '\"{EVENTS_PROPERTY}\":\"(\\\\.|[^\"\\\\])*\"', \
         '\"{EVENTS_PROPERTY}\":\"not json\"') WHERE \"Id\" = '{instance}' AND strpos(\"Data\", '{key}') > 0 \
         RETURNING \"Id\""
    ));
    // The returned ids only (`-q` leaves out the command tag `UPDATE n`).
    let rows = updated.lines().filter(|l| l.trim() == instance).count();
    eprintln!(">>> {check}: the stored event list replaced in {rows} instance");
    if rows != 1 {
        let shape = desktop_db(&format!(
            "SELECT strpos(\"Data\", '{EVENTS_PROPERTY}'), length(\"Data\") FROM {table} WHERE \"Id\" = '{instance}'"
        ));
        panic!("{check}: the run's stored events are not a JSON string in \"Data\" (position, length: {shape})");
    }
}

/// Engine 20 (Tamma #869), as Tamma's BrainCellRunLoadTests: a run whose
/// stored event list cannot be read. The list is replaced in the Desktop
/// pool's database by text that is no list (the run is a made-up
/// `hold-notes` run). Then `/v1/workflows/events` is `200` with no events
/// and `history_incomplete: true`, not an error; the run itself goes on;
/// and from its next event on the cell keeps a new list, which starts with
/// `run.history_incomplete`, and the answer still says the history is not
/// whole. Before that, a run's answer has no `history_incomplete`.
async fn history_incomplete_case(c: &Client<'_>) {
    const CHECK: &str = "History check";
    const FLOW: &str = "hold-notes";
    let start = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": FLOW, "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let whole = run_events(c, CHECK, &cur.run_token).await;
    let before = whole["events"].as_array().expect("events").len();
    eprintln!(
        ">>> {CHECK}: {FLOW} at {}: {before} events, history_incomplete {}",
        cur.stage, whole["history_incomplete"]
    );
    assert!(before > 0, "{}", shown(&whole));
    assert!(
        whole.get("history_incomplete").is_none(),
        "{}",
        shown(&whole)
    );

    garble_events(c, CHECK, &cur.run_token);

    let unreadable = run_events(c, CHECK, &cur.run_token).await;
    eprintln!(
        ">>> {CHECK}: unreadable list: {} events, history_incomplete {}",
        unreadable["events"].as_array().map_or(0, Vec::len),
        unreadable["history_incomplete"]
    );
    assert_eq!(unreadable["events"], json!([]), "{}", shown(&unreadable));
    assert_eq!(
        unreadable["history_incomplete"],
        true,
        "{}",
        shown(&unreadable)
    );

    let (kind, next) = cur
        .step(c, as_role(receipt(&[]), &start.body["directive"]))
        .await;
    assert_eq!(kind, "execute", "the run goes on: {}", shown(&next.body));
    let after = run_events(c, CHECK, &cur.run_token).await;
    let kinds: Vec<&str> = after["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    eprintln!(
        ">>> {CHECK}: after the next step: {kinds:?}, history_incomplete {}",
        after["history_incomplete"]
    );
    assert_eq!(after["history_incomplete"], true, "{}", shown(&after));
    assert_eq!(
        kinds.first(),
        Some(&"run.history_incomplete"),
        "{}",
        shown(&after)
    );
    assert!(kinds.len() > 1, "{}", shown(&after));
    let cancelled = cancel(c, &cur.run_token).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
}

/// Two made-up assumptions, one that keeps what the project has and one
/// that changes it.
fn made_up_assumptions() -> Value {
    json!([
        {"description": "Made-up check: the sample note keeps its sample heading.",
         "about": "sample heading", "chose": "keep", "keeps_existing": true},
        {"description": "Made-up check: the sample list is sorted by its sample name.",
         "about": "sample order", "chose": "by name", "keeps_existing": false,
         "changes": "the sample list's order"}
    ])
}

/// What each of `list`'s assumptions says and whether it keeps what exists.
fn said(list: &Value) -> Vec<(Value, Value)> {
    list.as_array()
        .unwrap_or_else(|| panic!("no assumptions: {list}"))
        .iter()
        .map(|a| (a["description"].clone(), a["keeps_existing"].clone()))
        .collect()
}

/// A made-up `desktop-requirements` run in a run context, through a client
/// declaring `capabilities` in the header, to its approval: assess
/// (`proceed`), then a `write` that reports `assumptions` when given.
/// Returns the run and the wait.
async fn requirements_to_approval(
    c: &Client<'_>,
    check: &str,
    capabilities: &str,
    assumptions: Option<Value>,
) -> (Cursor, Value) {
    let start = c
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
                   "run_context": {"device_id": "dev-1", "thread_id": "engine-20-thread", "origin": "chat"}}),
            &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, capabilities)],
        )
        .await;
    assert_eq!(
        start.status,
        StatusCode::OK,
        "{check}: {}",
        shown(&start.body)
    );
    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.stage, "assess", "{check}: {}", shown(&start.body));
    let assessed = json!({"status": "succeeded", "documents": [],
                          "requirements": {"verdict": "proceed", "cause_unknown": false}});
    let (kind, r) = cur.step(c, assessed).await;
    assert_eq!(kind, "execute", "{check}: {}", shown(&r.body));
    assert_eq!(cur.stage, "write", "{check}");
    let mut written = json!({"status": "succeeded", "documents": [
        {"kind": "plan", "sha256": digest("plan"), "byte_len": 10, "summary": "plan done"}]});
    if let Some(a) = assumptions {
        written["assumptions"] = a;
    }
    let (kind, wait) = cur.step(c, written).await;
    assert_eq!(kind, "await_human", "{check}: {}", shown(&wait.body));
    let body = wait.body["decision"]["body"].clone();
    assert_eq!(
        body["stage_id"],
        "approve",
        "{check}: {}",
        shown(&wait.body)
    );
    eprintln!(
        ">>> {check}: the approval ({}): options {}, assumptions {}",
        body["reason_code"],
        shown(&body["options"]),
        body.get("assumptions")
            .map_or(0, |a| a.as_array().map_or(0, Vec::len))
    );
    (cur, body)
}

/// `choice` on the wait, answered by `by` (left out when `None`).
async fn answer_wait(
    c: &Client<'_>,
    cur: &Cursor,
    wait: &Value,
    choice: &str,
    by: Option<&str>,
    request_id: &str,
) -> Resp {
    let mut body = json!({"run_token": cur.run_token, "wait_id": wait["wait_id"],
                          "choice": choice, "client_request_id": request_id});
    if let Some(by) = by {
        body["answered_by"] = json!(by);
    }
    c.post_run("/v1/workflows/respond", body).await
}

/// The option `id` of a wait.
fn option_of<'a>(wait: &'a Value, id: &str) -> &'a Value {
    wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .find(|o| o["id"] == id)
        .unwrap_or_else(|| panic!("no option {id}: {}", shown(wait)))
}

/// Engine 20 (Tamma #862): what Tamma assumed where nobody stated a
/// preference, in a made-up `desktop-requirements` run of a client without
/// `marked_answers`: the `write` step's `assumptions` reach the approval's
/// wait beside the person's answers, and the completed run hands them on
/// (`complete`'s `assumptions`, for the next flow). Without
/// `marked_answers` the coded wait marks no option for the Orchestrator.
async fn assumption_cases(c: &Client<'_>) {
    const CHECK: &str = "Assumption check";
    let sent = made_up_assumptions();
    let (cur, wait) = requirements_to_approval(
        c,
        CHECK,
        "optional_max_turns,reads_stages",
        Some(sent.clone()),
    )
    .await;
    assert_eq!(said(&wait["assumptions"]), said(&sent), "{}", shown(&wait));
    for option in wait["options"].as_array().expect("options") {
        assert!(option.get("orchestrator").is_none(), "{}", shown(&wait));
    }
    let done = answer_wait(c, &cur, &wait, "approve", Some("user"), "assumed-approve").await;
    assert_eq!(done.status, StatusCode::OK, "{}", shown(&done.body));
    let body = &done.body["decision"]["body"];
    eprintln!(
        ">>> {CHECK}: approved: {}, next {}, assumptions {}",
        done.body["decision"]["kind"],
        body["next_workflow_id"],
        body.get("assumptions")
            .map_or(0, |a| a.as_array().map_or(0, Vec::len))
    );
    assert_eq!(
        done.body["decision"]["kind"],
        "complete",
        "{}",
        shown(&done.body)
    );
    assert_eq!(
        said(&body["assumptions"]),
        said(&sent),
        "{}",
        shown(&done.body)
    );
}

/// Engine 20 (Tamma #867), on made-up `desktop-requirements` runs of a
/// client that declares `marked_answers` in the header: the approval marks
/// `approve` for the Orchestrator when nothing assumed changes what exists,
/// and an automatic `approve` then completes the run; with an assumption
/// that changes what exists it is the person's: an automatic answer, and one
/// that does not say who answered, are the cell's `400
/// approval_requires_user` (the run stays at the wait), and the person's
/// completes it. `abort` is never the Orchestrator's.
async fn marked_answer_cases(c: &Client<'_>) {
    const CHECK: &str = "Marked answer check";
    const CAPS: &str = "optional_max_turns,reads_stages,marked_answers";
    let (cur, wait) = requirements_to_approval(c, CHECK, CAPS, None).await;
    assert_eq!(
        option_of(&wait, "approve")["orchestrator"],
        true,
        "{}",
        shown(&wait)
    );
    if let Some(abort) = wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .find(|o| o["id"] == "abort")
    {
        assert!(abort.get("orchestrator").is_none(), "{}", shown(&wait));
    }
    let done = answer_wait(
        c,
        &cur,
        &wait,
        "approve",
        Some("auto"),
        "marked-approve-auto",
    )
    .await;
    eprintln!(
        ">>> {CHECK}: auto on the marked approve: HTTP {} {}",
        done.status.as_u16(),
        done.body["decision"]["kind"]
    );
    assert_eq!(done.status, StatusCode::OK, "{}", shown(&done.body));
    assert_eq!(
        done.body["decision"]["kind"],
        "complete",
        "{}",
        shown(&done.body)
    );

    let (cur, wait) = requirements_to_approval(c, CHECK, CAPS, Some(made_up_assumptions())).await;
    assert!(
        option_of(&wait, "approve").get("orchestrator").is_none(),
        "{}",
        shown(&wait)
    );
    let wait_id = wait["wait_id"].as_str().expect("wait id");
    auto_refused(
        c,
        "desktop-requirements",
        &cur,
        wait_id,
        "approve",
        "unmarked-approve-auto",
    )
    .await;
    let unsaid = answer_wait(c, &cur, &wait, "approve", None, "unmarked-approve-unsaid").await;
    eprintln!(
        ">>> {CHECK}: no answered_by on approve: HTTP {} {}",
        unsaid.status.as_u16(),
        unsaid.body["message"]
    );
    assert_eq!(
        unsaid.status,
        StatusCode::BAD_REQUEST,
        "{}",
        shown(&unsaid.body)
    );
    assert_eq!(
        unsaid.body["message"],
        "bad request: approval_requires_user",
        "{}",
        shown(&unsaid.body)
    );
    let run = active_run_of(c, "desktop-requirements").await;
    assert_eq!(run["wait"]["wait_id"], wait_id, "{}", shown(&run));
    let done = answer_wait(
        c,
        &cur,
        &wait,
        "approve",
        Some("user"),
        "unmarked-approve-user",
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", shown(&done.body));
    assert_eq!(
        done.body["decision"]["kind"],
        "complete",
        "{}",
        shown(&done.body)
    );
}

/// Engine 20 (Tamma #869): the made-up SaaS flow `hosted-summary`, whose
/// step's `output` says how often the client may ask the model to correct
/// it (`repair_turns: 2`). No capability gates it. The step reaches the
/// client with the file's `output` exactly, `repair_turns` in it, and the
/// run completes on the receipt.
async fn repair_turn_case(c: &Client<'_>) {
    const CHECK: &str = "Repair turn check";
    let stage = store_spec(REPAIR_FLOW)["stages"][0].clone();
    assert_eq!(
        stage["output"]["repair_turns"], 2,
        "{REPAIR_FLOW}: the file's"
    );
    let saas = on_pool(c, "saas");
    let start = saas
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": REPAIR_FLOW, "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let directive = &start.body["directive"];
    eprintln!(
        ">>> {CHECK}: the {} step's output {}",
        directive["stage_id"], directive["output"]
    );
    assert_eq!(directive["output"], stage["output"], "{}", shown(directive));
    let mut cur = Cursor::from_start(&start);
    let (kind, done) = cur.step(&saas, as_role(receipt(&[]), directive)).await;
    assert_eq!(kind, "complete", "{}", shown(&done.body));
}

/// Tamma #848 on every cell under test, as Tamma's BrainCellOpenWaitTests
/// (`A_missing_approval_or_a_blocked_step_waits_for_the_person_unless_the_stage_sets_a_deadline`).
/// A step reported `blocked`, alone or with `action_outcome:
/// needs_approval`, that its stage has no route for:
///
/// - in a flow without routes (Tamma `UsesRoutes` false: the made-up
///   `local-notes`), the run escalates, reason `blocked`, on every engine;
/// - in a flow with routes (the made-up `hold-notes`, `"routes": {"pass":
///   "next"}`), the cell asks the person, reason `blocked` (wait kind
///   `escalation`), or `approval_missing` (`action_approval`) with
///   needs_approval, with the deadline check_open_wait wants: on `open`
///   (no `timeout_seconds`) an hour before #848 and none from it on, on
///   `timed` (`timeout_seconds` 120) 120 seconds on every cell.
async fn open_wait_cases(c: &Client<'_>) {
    const CHECK: &str = "Open wait check";
    const PLAIN: &str = "local-notes";
    const ROUTED: &str = "hold-notes";
    let blocked = |directive: &Value, approval: bool| {
        let mut r = as_role(json!({"status": "blocked", "documents": []}), directive);
        if approval {
            r["action_outcome"] = json!("needs_approval");
        }
        r
    };

    // Without routes: an escalation.
    let plain = store_spec(PLAIN);
    assert!(
        plain["stages"]
            .as_array()
            .expect("stages")
            .iter()
            .all(|s| s.get("routes").is_none()),
        "{PLAIN}: a flow without routes"
    );
    let start = start_listed(c, &json!({"id": PLAIN}), "optional_max_turns, for_each").await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let (kind, ended) = cur.step(c, blocked(&start.body["directive"], false)).await;
    let body = &ended.body["decision"]["body"];
    eprintln!(
        ">>> {CHECK}: {PLAIN} (no routes) reported blocked: {kind} {}",
        shown(body)
    );
    assert_eq!(kind, "escalate", "{}", shown(&ended.body));
    assert_eq!(body["reason_code"], "blocked", "{}", shown(body));
    assert_eq!(
        body["stage_id"],
        plain["stages"][0]["stage_id"],
        "{}",
        shown(body)
    );

    // With routes: a wait for the person.
    let spec = store_spec(ROUTED);
    let stages = spec["stages"].as_array().expect("stages").clone();
    assert!(
        stages
            .iter()
            .all(|s| s["routes"] == json!({"pass": "next"})),
        "{ROUTED}: every stage routes only pass"
    );
    for (at, stage) in stages.iter().enumerate() {
        for approval in [false, true] {
            let (want_reason, want_kind) = if approval {
                ("approval_missing", "action_approval")
            } else {
                ("blocked", "escalation")
            };
            let start = c
                .post_with_headers(
                    "/v1/workflows/start",
                    json!({"workflow_id": ROUTED, "issue": issue(), "protocol_version": "v2"}),
                    &[(
                        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                        "optional_max_turns, for_each",
                    )],
                )
                .await;
            assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
            let mut cur = Cursor::from_start(&start);
            let mut directive = start.body["directive"].clone();
            for _ in 0..at {
                let (kind, next) = cur.step(c, as_role(receipt(&[]), &directive)).await;
                assert_eq!(kind, "execute", "{}", shown(&next.body));
                directive = next.body["decision"]["body"].clone();
            }
            assert_eq!(cur.stage, stage["stage_id"].as_str().expect("id"));
            let made_at = now_ms();
            let (kind, waits) = cur.step(c, blocked(&directive, approval)).await;
            let wait = &waits.body["decision"]["body"];
            eprintln!(
                ">>> {CHECK}: {ROUTED} at {} reported blocked{}: {kind}",
                cur.stage,
                if approval { " with needs_approval" } else { "" }
            );
            assert_eq!(kind, "await_human", "{}", shown(&waits.body));
            assert_eq!(wait["stage_id"], stage["stage_id"], "{}", shown(wait));
            assert_eq!(wait["reason_code"], want_reason, "{}", shown(wait));
            assert_eq!(wait["kind"], want_kind, "{}", shown(wait));
            check_open_wait(c, CHECK, ROUTED, stage, wait, made_at).await;
            let cancelled = cancel(c, &waits.body["run_token"]).await;
            assert_eq!(
                cancelled.status,
                StatusCode::OK,
                "{}",
                shown(&cancelled.body)
            );
        }
    }
}

/// The catalog spec (`customProperties.tamma:catalogSpec`) of the store flow
/// `id`, from its newest file in tests/cell-contract/flows; None for a flow
/// without one (a coded flow).
fn store_spec_of(id: &str) -> Option<Value> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/cell-contract/flows")
        .join(id);
    let mut versions: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{id}: {e}"))
        .map(|e| e.expect("entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    versions.sort();
    let newest = versions
        .last()
        .unwrap_or_else(|| panic!("{id}: no version"));
    let def: Value =
        serde_json::from_slice(&std::fs::read(newest).expect("flow file")).expect("flow JSON");
    let spec = def["customProperties"]["tamma:catalogSpec"].clone();
    spec["stages"].is_array().then_some(spec)
}

/// The catalog spec of the store flow `id` (store_spec_of), which it must have.
fn store_spec(id: &str) -> Value {
    store_spec_of(id).unwrap_or_else(|| panic!("{id}: no catalog spec"))
}

/// Whether the cell marks a choice of an ask with `"answers": "orchestrator"`
/// for the Orchestrator (Tamma #826): only a choice that keeps the run going.
/// `retry` does (the made-up flow locks no hash); `escalate`, `halt` and an
/// `end` stay the person's. The made-up flow uses no other route here.
fn orchestrator_may_pick(route: &Value) -> bool {
    match route.as_str() {
        Some("retry") => true,
        Some("escalate" | "halt") => false,
        _ if route.get("end").is_some() => false,
        _ => panic!(
            "no rule here for the route {route}: keep the made-up ask's choices to retry, escalate, halt and end"
        ),
    }
}

/// The `failed` route's ask of a made-up stage, and its choices sorted by id
/// (the order of the options on the wire is the cell's).
fn failed_ask(stage: &Value) -> (Value, Vec<(String, Value)>) {
    let ask = stage["routes"]["failed"]["ask"].clone();
    let mut choices: Vec<(String, Value)> = ask["choices"]
        .as_object()
        .unwrap_or_else(|| panic!("no choices: {}", shown(stage)))
        .iter()
        .map(|(id, route)| (id.clone(), route.clone()))
        .collect();
    choices.sort_by(|a, b| a.0.cmp(&b.0));
    (ask, choices)
}

/// A wait's options sorted by id, each checked to have exactly the agreed
/// keys: `id` and a `label`, and `"orchestrator": true` when `marked` names
/// it. An option that is not marked has no `orchestrator` key at all.
fn check_wait_options(what: &str, wait: &Value, marked: &[(String, bool)]) {
    let mut options: Vec<Value> = wait["options"]
        .as_array()
        .unwrap_or_else(|| panic!("{what}: no options: {}", shown(wait)))
        .clone();
    options.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let ids: Vec<&str> = options
        .iter()
        .map(|o| o["id"].as_str().expect("option id"))
        .collect();
    let want: Vec<&str> = marked.iter().map(|(id, _)| id.as_str()).collect();
    eprintln!(
        ">>> Orchestrator check: {what}: options {}",
        shown(&json!(options))
    );
    assert_eq!(ids, want, "{what}: {}", shown(wait));
    for (option, (id, may)) in options.iter().zip(marked) {
        let keys: Vec<&str> = option
            .as_object()
            .expect("option")
            .keys()
            .map(String::as_str)
            .collect();
        assert!(
            option["label"].as_str().is_some_and(|l| !l.is_empty()),
            "{what}: {id} has no label: {}",
            shown(option)
        );
        if *may {
            assert_eq!(
                option.get("orchestrator"),
                Some(&json!(true)),
                "{what}: {id} is the Orchestrator's to pick, and the client is not told: {}",
                shown(option)
            );
            assert_eq!(keys.len(), 3, "{what}: {}", shown(option));
        } else {
            assert!(
                option.get("orchestrator").is_none(),
                "{what}: {id} is the person's, and carries an orchestrator key: {}",
                shown(option)
            );
            assert_eq!(keys.len(), 2, "{what}: {}", shown(option));
        }
    }
}

/// The seat's active run of `workflow`: the one run of it the seat has.
async fn active_run_of(c: &Client<'_>, workflow: &str) -> Value {
    let active = c.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", shown(&active.body));
    let runs: Vec<&Value> = active.body["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .filter(|r| r["workflow_id"] == workflow || r["flow_id"] == workflow)
        .collect();
    assert_eq!(runs.len(), 1, "{workflow}: {}", shown(&active.body));
    runs[0].clone()
}

/// A step that fails, a wait comes, and the same step sent again: the
/// gateway replays its answer. Then the seat's active runs (read again):
/// the run waits there with the same wait. `marked` is what each option
/// must say. Returns the wait.
async fn fail_into_wait(
    c: &Client<'_>,
    workflow: &str,
    cur: &mut Cursor,
    directive: &Value,
    marked: &[(String, bool)],
) -> Value {
    let what = format!("{workflow} at {}", cur.stage);
    let before = cur.clone();
    let failed = as_role(json!({"status": "failed", "documents": []}), directive);
    let (kind, waits) = cur.step(c, failed.clone()).await;
    assert_eq!(kind, "await_human", "{what}: {}", shown(&waits.body));
    let wait = waits.body["decision"]["body"].clone();
    assert_eq!(wait["stage_id"], before.stage.as_str(), "{}", shown(&wait));
    check_wait_options(&format!("{what}, the wait"), &wait, marked);

    let again = c
        .next(&before.run_token, before.step_seq, &before.stage, failed)
        .await;
    assert_eq!(
        again.status,
        StatusCode::OK,
        "{what}: {}",
        shown(&again.body)
    );
    assert!(
        replayed(&again),
        "{what}: the step sent again is not a replay"
    );
    check_wait_options(
        &format!("{what}, the wait replayed"),
        &again.body["decision"]["body"],
        marked,
    );
    assert_eq!(again.body["decision"], waits.body["decision"]);

    let run = active_run_of(c, workflow).await;
    assert_eq!(
        run["wait"]["wait_id"],
        wait["wait_id"],
        "{what}: {}",
        shown(&run)
    );
    check_wait_options(
        &format!("{what}, the wait read again"),
        &run["wait"],
        marked,
    );
    wait
}

/// Engine 15 (Tamma #826): the made-up `sort-out`. Its first stage's
/// `failed` route is an ask with `"answers": "orchestrator"`: each option the
/// Orchestrator may pick reaches the client with `"orchestrator": true` (on
/// the wait, the replayed wait and the active run's wait), the others
/// without the key. `answered_by: auto` on an unmarked option is the cell's
/// `400 approval_requires_user`, passed on unchanged, and the run stays at
/// the wait; on a marked option it is taken and the run goes on. Its second
/// stage's ask has no `answers`: its wait looks as before, no option has the
/// key. What the test expects comes from the flow's file.
async fn orchestrator_ask_cases(c: &Client<'_>) {
    const FLOW: &str = "sort-out";
    let spec = store_spec(FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    // The test walks the file's first two stages in order.
    let (asked, plain) = (&stages[0], &stages[1]);
    let (ask, choices) = failed_ask(asked);
    assert_eq!(ask["answers"], "orchestrator", "{FLOW}: {}", shown(asked));
    let (plain_ask, plain_choices) = failed_ask(plain);
    assert!(
        plain_ask.get("answers").is_none(),
        "{FLOW}: {}",
        shown(plain)
    );
    let marked: Vec<(String, bool)> = choices
        .iter()
        .map(|(id, route)| (id.clone(), orchestrator_may_pick(route)))
        .collect();
    let pick = choices
        .iter()
        .find(|(_, route)| route == "retry")
        .map(|(id, _)| id.clone())
        .expect("a marked retry choice");
    let unmarked: Vec<String> = marked
        .iter()
        .filter(|(_, may)| !may)
        .map(|(id, _)| id.clone())
        .collect();
    assert!(!unmarked.is_empty(), "{FLOW}: no choice stays the person's");

    let r = catalog_declaring(c, EVERY_CAPABILITY, &[]).await;
    let listed = catalog_entries("with Orchestrator asks", &r);
    let entry = catalog_entry(&listed, FLOW)
        .unwrap_or_else(|| panic!("{FLOW} is not listed: {}", shown(&r.body)));
    assert_eq!(entry["available"], true, "{}", shown(entry));
    let start = start_declaring(c, FLOW, EVERY_CAPABILITY).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    assert_eq!(cur.stage, asked["stage_id"].as_str().expect("stage id"));

    let wait = fail_into_wait(c, FLOW, &mut cur, &start.body["directive"], &marked).await;
    let wait_id = wait["wait_id"].as_str().expect("wait_id").to_string();

    // `auto` on an option that stays the person's: the cell's 400, passed on.
    for (n, choice) in unmarked.iter().enumerate() {
        auto_refused(
            c,
            FLOW,
            &cur,
            &wait_id,
            choice,
            &format!("orchestrator-unmarked-{n}"),
        )
        .await;
    }

    // `auto` on the marked retry: taken, and the stage runs again.
    let taken = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": pick,
                "answered_by": "auto",
                "client_request_id": "orchestrator-marked"
            }),
        )
        .await;
    eprintln!(
        ">>> Orchestrator check: auto on the marked '{pick}': HTTP {} decision {} at {}",
        taken.status.as_u16(),
        taken.body["decision"]["kind"],
        taken.body["decision"]["body"]["stage_id"]
    );
    assert_eq!(taken.status, StatusCode::OK, "{}", shown(&taken.body));
    assert_eq!(cur.apply(&taken), "execute", "{}", shown(&taken.body));
    assert_eq!(cur.stage, asked["stage_id"].as_str().expect("stage id"));

    // The stage passes; the next one fails into a plain ask.
    let directive = taken.body["decision"]["body"].clone();
    let (kind, next) = cur.step(c, as_role(receipt(&[]), &directive)).await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    assert_eq!(cur.stage, plain["stage_id"].as_str().expect("stage id"));
    let as_before: Vec<(String, bool)> = plain_choices
        .iter()
        .map(|(id, _)| (id.clone(), false))
        .collect();
    let directive = next.body["decision"]["body"].clone();
    let wait = fail_into_wait(c, FLOW, &mut cur, &directive, &as_before).await;

    // Only a person answers it: `auto` is refused on every option, and the
    // run stays at the wait.
    let wait_id = wait["wait_id"].as_str().expect("wait_id").to_string();
    for (n, (choice, _)) in plain_choices.iter().enumerate() {
        auto_refused(
            c,
            FLOW,
            &cur,
            &wait_id,
            choice,
            &format!("orchestrator-plain-{n}"),
        )
        .await;
    }

    // A person's retry is taken; the stage runs again, passes, and the run completes.
    let (again, _) = plain_choices
        .iter()
        .find(|(_, route)| route == "retry")
        .expect("a retry choice");
    let retried = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": again,
                "answered_by": "user",
                "client_request_id": "orchestrator-plain-user"
            }),
        )
        .await;
    eprintln!(
        ">>> Orchestrator check: the person's '{again}' on the plain ask: HTTP {} decision {} at {}",
        retried.status.as_u16(),
        retried.body["decision"]["kind"],
        retried.body["decision"]["body"]["stage_id"]
    );
    assert_eq!(retried.status, StatusCode::OK, "{}", shown(&retried.body));
    assert_eq!(cur.apply(&retried), "execute", "{}", shown(&retried.body));
    assert_eq!(cur.stage, plain["stage_id"].as_str().expect("stage id"));
    let directive = retried.body["decision"]["body"].clone();
    let (kind, end) = cur.step(c, as_role(receipt(&[]), &directive)).await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// `answered_by: auto` on `choice` of the wait `wait_id`: the cell's `400
/// approval_requires_user`, passed on unchanged, and the run of `workflow`
/// still at that wait.
async fn auto_refused(
    c: &Client<'_>,
    workflow: &str,
    cur: &Cursor,
    wait_id: &str,
    choice: &str,
    request_id: &str,
) {
    let refused = c
        .post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": wait_id,
                "choice": choice,
                "answered_by": "auto",
                "client_request_id": request_id
            }),
        )
        .await;
    eprintln!(
        ">>> Orchestrator check: auto on the person's '{choice}' at {}: HTTP {} {} {}",
        cur.stage,
        refused.status.as_u16(),
        refused.body["code"],
        refused.body["message"]
    );
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{}",
        shown(&refused.body)
    );
    assert_eq!(
        refused.body["code"],
        "bad_request",
        "{}",
        shown(&refused.body)
    );
    assert_eq!(
        refused.body["message"],
        "bad request: approval_requires_user",
        "{}",
        shown(&refused.body)
    );
    let run = active_run_of(c, workflow).await;
    assert_eq!(run["wait"]["wait_id"], wait_id, "{}", shown(&run));
}

/// The tools of a step's provider turn, sorted.
fn provider_tools(step: &Value) -> Vec<String> {
    let turn = step["exact_calls"]
        .as_array()
        .and_then(|calls| calls.iter().find(|x| x["type"] == "provider_turn"))
        .unwrap_or_else(|| panic!("no provider_turn: {}", shown(step)));
    let mut tools: Vec<String> = turn["allowed_tools"]
        .as_array()
        .unwrap_or_else(|| panic!("no allowed_tools: {}", shown(turn)))
        .iter()
        .map(|t| t.as_str().expect("tool").to_string())
        .collect();
    tools.sort();
    tools
}

/// Tamma #821: the made-up `fix-and-check`. A step that edits (`fix`) names
/// a later stage (`check`) in `reads_stages`, and that stage's `revise`
/// route sends the run back to it. The cell takes the flow (it is listed and
/// starts); the first time round the step does not read the later stage
/// (it has not run); after the run was sent back, it does. What the test
/// expects comes from the flow's file.
async fn later_reads_case(c: &Client<'_>) {
    const FLOW: &str = LATER_READS_FLOW;
    let spec = store_spec(FLOW);
    let stages = spec["stages"].as_array().expect("stages");
    let (fix, check) = (&stages[0], &stages[1]);
    let fix_id = fix["stage_id"].as_str().expect("stage id");
    let check_id = check["stage_id"].as_str().expect("stage id");
    let reads = fix["reads_stages"]
        .as_array()
        .expect("reads_stages")
        .clone();
    assert!(
        reads.iter().any(|r| r == check_id),
        "{FLOW}: the first stage does not name the later one"
    );
    assert_eq!(
        check["routes"]["revise"]["goto"], fix_id,
        "{FLOW}: the later stage does not send the run back"
    );
    // The step edits: its turn has the file's tools, not only ones that read.
    let mut tools: Vec<String> = fix["allowed_tools"]
        .as_array()
        .expect("allowed_tools")
        .iter()
        .map(|t| t.as_str().expect("tool").to_string())
        .collect();
    tools.sort();

    let r = catalog_declaring(c, EVERY_CAPABILITY, &[]).await;
    let listed = catalog_entries("with a later stage read", &r);
    let entry = catalog_entry(&listed, FLOW)
        .unwrap_or_else(|| panic!("{FLOW} is not listed: {}", shown(&r.body)));
    assert_eq!(entry["available"], true, "{}", shown(entry));
    let start = start_declaring(c, FLOW, EVERY_CAPABILITY).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let first = &start.body["directive"];
    eprintln!(
        ">>> Later reads check: {fix_id} the first time round: reads_stages {}",
        first["reads_stages"]
    );
    // It is the first stage: the first time round nothing it names has run.
    assert_eq!(cur.stage, fix_id);
    assert!(first.get("reads_stages").is_none(), "{}", shown(first));
    eprintln!(
        ">>> Later reads check: {fix_id} the first time round: tools {:?} (file: {tools:?})",
        provider_tools(first)
    );
    assert_eq!(provider_tools(first), tools, "{}", shown(first));

    let (kind, next) = cur.step(c, as_role(receipt(&[]), first)).await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    assert_eq!(cur.stage, check_id);
    let revise = as_role(
        json!({"status": "needs_revision", "documents": []}),
        &next.body["decision"]["body"],
    );
    let (kind, back) = cur.step(c, revise).await;
    assert_eq!(kind, "execute", "{}", shown(&back.body));
    let again = &back.body["decision"]["body"];
    eprintln!(
        ">>> Later reads check: {fix_id} after {check_id} sent the run back: reads_stages {}",
        again["reads_stages"]
    );
    assert_eq!(cur.stage, fix_id);
    assert_eq!(again["reads_stages"], json!(reads), "{}", shown(again));
    eprintln!(
        ">>> Later reads check: {fix_id} after it was sent back: tools {:?} (file: {tools:?})",
        provider_tools(again)
    );
    assert_eq!(provider_tools(again), tools, "{}", shown(again));

    let (kind, next) = cur.step(c, as_role(receipt(&[]), again)).await;
    assert_eq!(kind, "execute", "{}", shown(&next.body));
    assert_eq!(cur.stage, check_id);
    let (kind, end) = cur
        .step(c, as_role(receipt(&[]), &next.body["decision"]["body"]))
        .await;
    assert_eq!(kind, "complete", "{}", shown(&end.body));
}

/// The made-up prompt files of the store (tests/cell-contract/prompts): the
/// role's text and the action's, each with `---` front matter, the action's
/// with a part for use without a flow.
const PROMPT_ROLE_FILE: &str =
    include_str!("../../../tests/cell-contract/prompts/contract_role/_system.md");
const PROMPT_ACTION_FILE: &str =
    include_str!("../../../tests/cell-contract/prompts/contract_role/probe.md");
/// What the cell sends of them: no front matter, nothing from the line
/// `## Standalone input and reply` on, no space around it, and the
/// placeholders (`{{role}}`, `{{conventions}}`) unfilled.
const PROMPT_ROLE_TEXT: &str = "You are the made-up role of the cell contract test, written as {{role}}.\nNothing here is a real prompt.";
const PROMPT_ACTION_TEXT: &str =
    "Probe the made-up issue and keep {{conventions}} as written.\nKeep the note short.";
/// The `probe` stage's own brief in tests/cell-contract/flows/spike/1.0.0.json.
const SPIKE_BRIEF: &str =
    "Input: the made-up issue. Output: one short note. Done when the note names the issue.";

/// The made-up `spike` flow: one `work` stage, `probe`, that names the stored
/// prompt `contract_role/probe`. A client with `stage_prompts` gets its step
/// with the prompt in three parts, in order (role, action, step), and may
/// fail it with `prompt.template_invalid`; one without it cannot start it,
/// and the catalog leaves it out.
async fn stage_prompt_cases(c: &Client<'_>) {
    const ALL: &str = "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows";
    const WITH: &str =
        "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts";

    // The files hold the texts, after their front matter.
    for (file, text) in [
        (PROMPT_ROLE_FILE, PROMPT_ROLE_TEXT),
        (PROMPT_ACTION_FILE, PROMPT_ACTION_TEXT),
    ] {
        assert!(file.starts_with("---\nversion: "), "front matter");
        assert!(file.contains(text), "the file holds the text");
    }
    assert!(PROMPT_ACTION_FILE.contains("\n## Standalone input and reply\n"));

    // Without `stage_prompts`: the catalog leaves the flow out (as it does a
    // flow gated on calls_and_fill, seats or for_each_flows), and its start
    // is the cell's 422 client_update_required, which the gateway gives the
    // client as 422 PROTOCOL.UPDATE_REQUIRED. No run is made.
    let without = catalog_declaring(c, ALL, &[]).await;
    let listed = catalog_entries("without stage_prompts", &without);
    assert!(
        catalog_entry(&listed, "spike").is_none(),
        "spike is listed without stage_prompts: {}",
        shown(&without.body)
    );
    let old = start_declaring(c, "spike", ALL).await;
    assert_eq!(
        old.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        shown(&old.body)
    );
    assert_eq!(
        old.body["code"],
        "PROTOCOL.UPDATE_REQUIRED",
        "{}",
        shown(&old.body)
    );
    assert!(old.body.get("run_token").is_none(), "{}", shown(&old.body));
    assert!(!active_workflows(c).await.contains(&"spike".to_string()));
    eprintln!(
        ">>> Prompt check: without stage_prompts: spike not in the catalog, start HTTP {} {}",
        old.status.as_u16(),
        old.body["code"]
    );

    // With it: listed, available, and the start's step carries the prompt.
    let with = catalog_declaring(c, WITH, &[]).await;
    let listed = catalog_entries("with stage_prompts", &with);
    let entry = catalog_entry(&listed, "spike")
        .unwrap_or_else(|| panic!("spike is not listed: {}", shown(&with.body)))
        .clone();
    assert_eq!(entry["available"], true, "{}", shown(&entry));
    let start = start_declaring(c, "spike", WITH).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    assert_eq!(
        start.body["delivers_changes"],
        entry["delivers_changes"],
        "{}",
        shown(&start.body)
    );
    let step = &start.body["directive"];
    assert_eq!(step["stage_id"], "probe", "{}", shown(step));
    let parts = step["prompt"]["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("no prompt parts: {}", shown(step)));
    let sources: Vec<&str> = parts
        .iter()
        .map(|p| p["source"].as_str().expect("source"))
        .collect();
    eprintln!(">>> Prompt check: the step's prompt parts, in order: {sources:?}");
    assert_eq!(sources, ["role", "action", "step"], "{}", shown(step));
    assert_eq!(
        parts[0],
        json!({"source": "role", "role": "contract_role", "text": PROMPT_ROLE_TEXT}),
        "the role part"
    );
    assert_eq!(
        parts[1],
        json!({"source": "action", "role": "contract_role", "action": "probe", "text": PROMPT_ACTION_TEXT}),
        "the action part"
    );
    // The stage's brief, then the gateway's watermark (checked below).
    assert_eq!(parts[2]["source"], "step", "the step part");
    assert!(
        parts[2]
            .as_object()
            .is_some_and(|p| p.len() == 2 && p.contains_key("text")),
        "the step part has only source and text"
    );
    assert!(
        parts[2]["text"]
            .as_str()
            .is_some_and(|t| t.starts_with(SPIKE_BRIEF)),
        "the step part starts with the stage's brief"
    );
    for part in &parts[..2] {
        let text = part["text"].as_str().expect("text");
        assert!(
            !text.contains("version:") && !text.contains("---"),
            "front matter sent"
        );
        assert!(
            !text.contains("Standalone"),
            "the part for use without a flow sent"
        );
    }
    assert!(
        PROMPT_ROLE_TEXT.contains("{{role}}") && PROMPT_ACTION_TEXT.contains("{{conventions}}")
    );
    // The step part is the brief the client gets, byte for byte: Desktop
    // fails a step where they differ. The wire brief is `compiled_brief`.
    let brief = step["compiled_brief"].as_str().expect("compiled_brief");
    let step_text = parts[2]["text"].as_str().expect("step part text");
    eprintln!(
        ">>> Prompt check: role and action texts as the files (front matter and the standalone part gone, \
         {{{{role}}}} and {{{{conventions}}}} unfilled); step part {} bytes, compiled_brief {} bytes, equal: {}",
        step_text.len(),
        brief.len(),
        brief == step_text
    );
    if brief != step_text {
        eprintln!(
            ">>> Prompt check: compiled_brief != step part: {}",
            text_difference(step_text, brief)
        );
    }
    assert!(
        brief == step_text,
        "compiled_brief ({} bytes) != the step part ({} bytes): {}",
        brief.len(),
        step_text.len(),
        text_difference(step_text, brief)
    );

    // The client could not complete the prompt: a failed receipt with
    // `prompt.template_invalid`. The cell takes it (the stage fails at once,
    // no retry spent) and, with no failed route, escalates with that reason.
    let mut cur = Cursor::from_start(&start);
    let unusable = as_role(
        json!({"status": "failed", "documents": [], "reason_code": "prompt.template_invalid"}),
        step,
    );
    let (kind, end) = cur.step(c, unusable).await;
    eprintln!(
        ">>> Prompt check: failed receipt with prompt.template_invalid: decision {kind}, reason_code {}",
        end.body["decision"]["body"]["reason_code"]
    );
    assert_eq!(kind, "escalate", "{}", shown(&end.body));
    assert_eq!(
        end.body["decision"]["body"]["reason_code"],
        "prompt.template_invalid",
        "{}",
        shown(&end.body)
    );
    assert_eq!(
        end.body["decision"]["body"]["stage_id"],
        "probe",
        "{}",
        shown(&end.body)
    );
    let active = active_workflows(c).await;
    eprintln!(
        ">>> Prompt check: after the escalation the seat's active runs list spike: {}",
        active.contains(&"spike".to_string())
    );
}

/// How `got` differs from `want`, by structure only (never the text: a
/// brief may carry a watermark): where they part, and the shape of what is
/// before and after it, with letters as `a` and digits as `0`.
fn text_difference(want: &str, got: &str) -> String {
    let common = want
        .bytes()
        .zip(got.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let shape = |t: &str| -> String {
        let (bytes, lines) = (t.len(), t.lines().count());
        let t: String = t
            .chars()
            .take(120)
            .map(|c| match c {
                c if c.is_alphabetic() => 'a',
                c if c.is_ascii_digit() => '0',
                c => c,
            })
            .collect();
        format!("{bytes} bytes, {lines} lines, shape {t:?}")
    };
    let tail = |t: &str| {
        t.get(common..)
            .map_or("(not on a char boundary)".into(), shape)
    };
    format!(
        "{common} bytes in common; then the step part has {}; the brief has {}",
        tail(want),
        tail(got)
    )
}

/// The same gateway on cells without the cell's catalog route (before Tamma
/// #811): the catalog is an empty list, not an error, and a start answer
/// carries no `delivers_changes` (those cells never send it).
async fn no_catalog_route_cases(c: &Client<'_>) {
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    assert_eq!(r.body["workflows"], json!([]), "{}", shown(&r.body));
    eprintln!(">>> Catalog check: a cell without the catalog route: HTTP 200, no workflows");
    let started = c
        .post(
            "/v1/workflows/start",
            made_up_cycle("Catalog check: a start on a cell before the catalog", &[]),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", shown(&started.body));
    eprintln!(
        ">>> Catalog check: a start on a cell without the catalog route: delivers_changes {}",
        started
            .body
            .get("delivers_changes")
            .map_or("absent".to_string(), Value::to_string)
    );
    assert!(
        started.body.get("delivers_changes").is_none(),
        "{}",
        shown(&started.body)
    );
    let cancelled = cancel(c, &started.body["run_token"]).await;
    assert_eq!(
        cancelled.status,
        StatusCode::OK,
        "{}",
        shown(&cancelled.body)
    );
}

/// The four compose cells, by service name and the environment variable of
/// their URL (run.sh pins each to its own port, so a swap keeps them).
const CONTRACT_CELLS: [(&str, &str); 4] = [
    ("desktop-cell-1", "DESKTOP_CELL_URL"),
    ("desktop-cell-2", "DESKTOP_CELL_2_URL"),
    ("saas-cell-1", "SAAS_CELL_URL"),
    ("saas-cell-2", "SAAS_CELL_2_URL"),
];

/// The flow store settings a cell gets from run.sh; production gives a cell
/// that has its flows built in none of them.
const RELAY_ENV: [&str; 6] = [
    "FLOWS_DESKTOP_RELAY_URL",
    "FLOWS_DESKTOP_RELAY_KEY_ID",
    "FLOWS_DESKTOP_RELAY_KEY",
    "FLOWS_SAAS_RELAY_URL",
    "FLOWS_SAAS_RELAY_KEY_ID",
    "FLOWS_SAAS_RELAY_KEY",
];

fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf()
}

/// `docker compose` on the contract project with `files` (`:`-separated).
fn compose(files: &str) -> std::process::Command {
    let project = std::env::var("CELL_CONTRACT_COMPOSE_PROJECT").expect("compose project");
    let mut cmd = std::process::Command::new("docker");
    cmd.current_dir(repo_root())
        .args(["compose", "-p", &project]);
    for f in files.split(':').filter(|f| !f.is_empty()) {
        cmd.args(["-f", f]);
    }
    cmd
}

/// Recreate the four cells on `image`, on the same database volumes, with the
/// flow store settings or without them, and wait until compose sees them healthy.
fn swap_cells(check: &str, label: &str, image: &str, files: &str, store: bool) {
    eprintln!(">>> {check}: swapping the four cells to {label} ({image})");
    let mut up = compose(files);
    up.args([
        "up",
        "-d",
        "--no-deps",
        "--force-recreate",
        "--wait",
        "--wait-timeout",
        "180",
    ])
    .args(CONTRACT_CELLS.map(|(svc, _)| svc))
    .env("TAMMA_ELSA_SERVER_IMAGE", image);
    if !store {
        for k in RELAY_ENV {
            up.env_remove(k);
        }
    }
    let out = up.output().expect("docker compose up");
    assert!(
        out.status.success(),
        "the cells did not come up on {label}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Each of the four cells must now run exactly `image`: a cell left on the
    // image before would pass every later check (both are engine 12 on the
    // same store) without testing the swap at all.
    let want = std::process::Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .output()
        .expect("docker image inspect");
    assert!(
        want.status.success(),
        "{check}: cannot inspect {image}: {}",
        String::from_utf8_lossy(&want.stderr)
    );
    let want = String::from_utf8_lossy(&want.stdout).trim().to_string();
    assert!(!want.is_empty(), "{check}: {image} has no image ID");
    for (svc, _) in CONTRACT_CELLS {
        let id = compose(files)
            .args(["ps", "-q", svc])
            .output()
            .expect("docker compose ps");
        assert!(
            id.status.success(),
            "{check}: docker compose ps {svc}: {}",
            String::from_utf8_lossy(&id.stderr)
        );
        let id = String::from_utf8_lossy(&id.stdout).trim().to_string();
        assert!(
            !id.is_empty() && !id.contains('\n'),
            "{check}: {svc} is not one running container: '{id}'"
        );
        let inspected = std::process::Command::new("docker")
            .args(["inspect", "--format", "{{.Image}} {{.State.Running}}", &id])
            .output()
            .expect("docker inspect");
        assert!(
            inspected.status.success(),
            "{check}: docker inspect {svc}: {}",
            String::from_utf8_lossy(&inspected.stderr)
        );
        let inspected = String::from_utf8_lossy(&inspected.stdout)
            .trim()
            .to_string();
        eprintln!(">>> {check}: {svc} on {label} runs {inspected}");
        assert_eq!(
            inspected,
            format!("{want} true"),
            "{check}: {svc} does not run {label} ({image})"
        );
    }
}

/// Every cell answers its health route 200: ready, its definitions seeded.
async fn all_cells_ready(check: &str, http: &reqwest::Client, label: &str) {
    for (svc, url_env) in CONTRACT_CELLS {
        let url = std::env::var(url_env).expect("cell URL");
        let mut last = String::from("no answer");
        let mut ready = false;
        for _ in 0..120 {
            match http
                .get(format!("{url}/internal/brain/v1/health"))
                .send()
                .await
            {
                Ok(r) if r.status().as_u16() == 200 => {
                    ready = true;
                    break;
                }
                Ok(r) => last = format!("HTTP {}", r.status().as_u16()),
                Err(e) => last = format!("{e}"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        assert!(ready, "{svc} is not ready on {label}: {last}");
        eprintln!(">>> {check}: {svc} ready on {label}");
    }
}

/// A gateway call right after a swap may meet a connection to the old
/// container: a 502 or 503 is tried again, at most 20 times in 10 s, each one
/// printed. Anything else, or a 5xx that persists, is the answer.
async fn after_swap<F, Fut>(check: &str, what: &str, call: F) -> Resp
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Resp>,
{
    let mut tries = 0;
    loop {
        let r = call().await;
        let transient = matches!(r.status.as_u16(), 502 | 503);
        if !transient || tries == 20 {
            return r;
        }
        tries += 1;
        eprintln!(
            ">>> {check}: {what}: transient HTTP {} {}, trying again",
            r.status.as_u16(),
            r.body["code"]
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The receipt for a stage of the Desktop cycle with a `docs` task.
fn cycle_receipt(stage: &str) -> Value {
    match stage {
        "plan" => receipt(&["plan"]),
        "implement" => receipt(&["patch"]),
        "verify" => receipt(&["test_report"]),
        "review" => receipt(&["review"]),
        _ => receipt(&[]),
    }
}

/// The log of a cell's container (after a swap: the new one's only).
fn cell_log(files: &str, svc: &str) -> String {
    let log = compose(files)
        .args(["logs", "--no-color", svc])
        .output()
        .expect("docker compose logs");
    String::from_utf8_lossy(&log.stdout).into_owned()
}

/// Every cell has logged the store index it took.
async fn store_in_use(check: &str, files: &str) {
    index_in_use(check, files, None).await;
}

/// Every cell has logged that it took the store's index `seq`, or any.
async fn index_in_use(check: &str, files: &str, seq: Option<u64>) {
    let index = seq.map_or("Brain flows: index ".to_string(), |n| {
        format!("Brain flows: index {n} in use")
    });
    for (svc, _) in CONTRACT_CELLS {
        let mut in_use = false;
        // A running cell looks once a minute (run.sh).
        for _ in 0..100 {
            if cell_log(files, svc)
                .lines()
                .any(|l| l.contains(&index) && l.contains("in use"))
            {
                in_use = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        assert!(
            in_use,
            "{svc} took no store index ({index}); a running cell looks every \
             FLOWS_<pool>_REFRESH_MINUTES, which run.sh sets to 1"
        );
        eprintln!(">>> {check}: {svc} has the store index in use");
    }
}

/// No cell skipped a flow of the store (as run.sh checks for the first
/// index): every one is a flow the test runs.
fn none_skipped(check: &str, files: &str) {
    for (svc, _) in CONTRACT_CELLS {
        let log = cell_log(files, svc);
        let skipped: Vec<&str> = log
            .lines()
            .filter(|l| l.contains("Brain flow ") && l.contains("skipped"))
            .collect();
        assert!(skipped.is_empty(), "{check}: {svc}: {skipped:#?}");
    }
}

/// The test's own gateway (as real_cell_contract builds it) on the compose
/// cells, and the HTTP client for their health routes.
fn contract_gateway() -> (Harness, reqwest::Client) {
    use std::env::var;
    use tamma_brain_core::util::b64d;
    let directory = Arc::new(CellDirectory::default());
    let http = build_cell_http_client(Duration::from_secs(2), Duration::from_secs(15), true)
        .expect("cell HTTP/2 client");
    let mut settings = ElsaCellSettings::new(http.clone());
    for (pool, url_env, key_env) in [
        (CellPool::Desktop, "DESKTOP_CELL_URL", "CELL_KEY_DESKTOP"),
        (CellPool::Saas, "SAAS_CELL_URL", "CELL_KEY_SAAS"),
    ] {
        directory
            .register_cell(&AdminRegisterCellRequest {
                pool,
                cell_id: format!("{}-cell-1", pool.as_str()),
                base_url: var(url_env).expect("cell URL"),
                region: "local".into(),
                weight: 100,
                max_tenants: 0,
            })
            .expect("register cell");
        let key = CellServiceKey::new(
            &b64d(&var(key_env).expect("pool key environment")).expect("base64url pool key"),
        )
        .expect("valid pool key");
        match pool {
            CellPool::Desktop => settings.desktop_key = Some(key),
            CellPool::Saas => settings.saas_key = Some(key),
        }
    }
    let h = Harness::with(Options {
        live_clock: true,
        cell_settings: Some(settings),
        cells: directory,
        ..Options::default()
    });
    (h, http)
}

/// A start of the Desktop cycle for a made-up `docs` task with `labels`.
fn made_up_cycle(title: &str, labels: &[&str]) -> Value {
    let mut i = issue();
    i["title"] = json!(title);
    let mut l = vec!["docs"];
    l.extend_from_slice(labels);
    i["labels"] = json!(l);
    json!({"workflow_id": "desktop-issue-cycle", "issue": i, "protocol_version": "v2"})
}

const RB: &str = "Rollback check";
const UP: &str = "Upgrade check";

/// The new cells keep more about a run than the cells named by `cells` do, so they
/// leave the runs those started as they are (run.sh reads it from both sources).
fn leaves_the_runs_of(cells: &str) -> bool {
    std::env::var(format!("CELL_CONTRACT_{cells}_RUNS_LEFT")).is_ok_and(|v| v == "1")
}

/// `refused` is the cell's `409 run_unreadable` to a request for a run that earlier
/// cells started. The run stays open and listed without its decision, and its
/// person can cancel it.
async fn left_as_it_is(c: &Client<'_>, check: &str, what: &str, cur: &Cursor, refused: &Resp) {
    assert_eq!(refused.status, StatusCode::CONFLICT, "{check}: {what}");
    assert_eq!(
        refused.body,
        json!({"code": "conflict", "message": "conflict: run_unreadable",
               "reason": "not_readable"}),
        "{check}: {what}"
    );
    let unreadable_runs = || async {
        let listed = c.post("/v1/workflows/active", json!({})).await;
        assert_eq!(listed.status, StatusCode::OK, "{}", shown(&listed.body));
        let runs = listed.body["runs"].as_array().expect("runs").clone();
        runs.iter()
            .filter(|r| r["decision_unreadable"] == true && r["decision"].is_null())
            .count()
    };
    let before = unreadable_runs().await;
    assert!(before > 0, "{check}: {what} is not listed as unreadable");
    let ended = cancel(c, &cur.run_token).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", shown(&ended.body));
    assert_eq!(ended.body["decision"]["kind"], "halt", "{check}: {what}");
    assert_eq!(ended.body["decision"]["body"]["code"], "cancelled");
    assert_eq!(unreadable_runs().await, before - 1, "{check}: {what}");
    eprintln!(">>> {check}: {what}: left as it is, listed, and cancelled by its person");
}

/// Paused runs across the upgrade (run.sh, UPGRADE_RUNS=1, before
/// real_cell_contract): on the cells in production (the S1 baseline image, as
/// production runs them), (a) a run paused at a person's
/// plan approval and (b) a run paused at a client step; the new cells then
/// take their place on the same databases, and the answer to (a) and the
/// receipt of (b) must carry both on. New cells that leave the runs of the cells in
/// production as they are refuse both by name, and both can be cancelled.
#[tokio::test]
#[ignore = "requires the compose cells on the S1 baseline image (run.sh)"]
async fn real_cell_upgrade() {
    use std::env::var;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let forward_image = var("CELL_CONTRACT_FORWARD_IMAGE").expect("forward image");
    let forward_files = var("CELL_CONTRACT_COMPOSE_FILES").expect("compose files");
    let (h, http) = contract_gateway();
    let c = h.client_on("upgrade", "seat", CellPool::Desktop).await;
    all_cells_ready(UP, &http, "the baseline cells").await;
    // A baseline that reads its flows from a store runs on this run's (run.sh).
    if var("CELL_CONTRACT_BASELINE_STORE").is_ok_and(|v| v == "1") {
        store_in_use(UP, &forward_files).await;
    }

    // (a) Paused at a person's plan approval (no wait timeout: it waits).
    let start_a = c
        .post(
            "/v1/workflows/start",
            made_up_cycle("Upgrade check: paused at plan approval", &["plan-approval"]),
        )
        .await;
    assert_eq!(start_a.status, StatusCode::OK, "{}", shown(&start_a.body));
    let mut a = Cursor::from_start(&start_a);
    let (kind, wait) = a.step(&c, cycle_receipt(&a.stage.clone())).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait_id = wait.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("wait_id")
        .to_string();
    eprintln!(">>> {UP}: run (a) paused at a human wait ({wait_id}) on the baseline cells");

    // (b) Paused at a client step.
    let start_b = c
        .post(
            "/v1/workflows/start",
            made_up_cycle("Upgrade check: paused at a client step", &[]),
        )
        .await;
    assert_eq!(start_b.status, StatusCode::OK, "{}", shown(&start_b.body));
    let mut b = Cursor::from_start(&start_b);
    eprintln!(
        ">>> {UP}: run (b) paused at a client step (stage '{}') on the baseline cells",
        b.stage
    );

    // The new cells, with their store, on the same databases.
    swap_cells(UP, "the new cells", &forward_image, &forward_files, true);
    all_cells_ready(UP, &http, "the new cells").await;
    store_in_use(UP, &forward_files).await;

    let answered = after_swap(UP, "the answer to (a)", || {
        c.post_run(
            "/v1/workflows/respond",
            json!({
                "run_token": a.run_token,
                "wait_id": wait_id,
                "choice": "approve",
                "answered_by": "user"
            }),
        )
    })
    .await;
    eprintln!(
        ">>> {UP}: the answer to (a) on the new cells: HTTP {}, code {}, decision {}",
        answered.status.as_u16(),
        answered.body["code"],
        answered.body["decision"]["kind"]
    );
    let left = leaves_the_runs_of("BASELINE");
    if left {
        left_as_it_is(&c, UP, "(a)", &a, &answered).await;
    } else {
        assert_eq!(
            answered.status,
            StatusCode::OK,
            "the new cells did not take (a) on: {}",
            shown(&answered.body)
        );
        let kind = a.apply(&answered);
        assert_eq!(kind, "execute", "{}", shown(&answered.body));
        eprintln!(">>> {UP}: (a) went on to stage '{}'", a.stage);
    }

    let receipted = after_swap(UP, "the receipt of (b)", || {
        c.next(&b.run_token, b.step_seq, &b.stage, cycle_receipt(&b.stage))
    })
    .await;
    eprintln!(
        ">>> {UP}: the receipt of (b) on the new cells: HTTP {}, code {}, decision {}",
        receipted.status.as_u16(),
        receipted.body["code"],
        receipted.body["decision"]["kind"]
    );
    if left {
        left_as_it_is(&c, UP, "(b)", &b, &receipted).await;
        return;
    }
    assert_eq!(
        receipted.status,
        StatusCode::OK,
        "the new cells did not take (b) on: {}",
        shown(&receipted.body)
    );
    let kind = b.apply(&receipted);
    assert_eq!(kind, "execute", "{}", shown(&receipted.body));
    eprintln!(">>> {UP}: (b) went on to stage '{}'", b.stage);
}

/// The receipt that ends the store's `plan` at `tidy`: the role the step asked
/// for, and both calls after the model's turn done.
fn plan_tidy_done(directive: &Value) -> Value {
    let mut done = as_role(receipt(&[]), directive);
    done["calls"] = json!([{"id": "call-0", "status": "done"}, {"id": "call-1", "status": "done"}]);
    done
}

/// The engine the store's `plan` needs (tests/cell-contract/flows/generate.py).
const PLAN_ENGINE: u32 = 9;

/// The store's flow with the call that publishes a release (Tamma #840).
const RELEASE_FLOW: &str = "publish-release";

/// The engine the store's flow `id` needs: its file's `requires.engine`
/// (`>=N`).
fn store_engine(id: &str) -> u32 {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/cell-contract/flows")
        .join(id)
        .join("1.0.0.json");
    let def: Value =
        serde_json::from_slice(&std::fs::read(&dir).expect("flow file")).expect("flow JSON");
    def["requires"]["engine"]
        .as_str()
        .and_then(|e| e.strip_prefix(">="))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{id}: requires.engine is not >=N"))
}

/// The client's report that the release was published.
fn release_done() -> Value {
    let mut done = receipt(&[]);
    done["action_outcome"] = json!("done");
    done
}

/// The engine the store's `hosted-summary` needs.
const REPAIR_ENGINE: u32 = 20;

/// The ids of a wait's options marked `orchestrator: true`.
fn marked_options(wait: &Value) -> Vec<String> {
    wait["options"]
        .as_array()
        .map(|o| {
            o.iter()
                .filter(|o| o["orchestrator"] == true)
                .map(|o| o["id"].as_str().expect("option id").to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// The kinds of an events answer's events, in order.
fn event_kinds(events: &Value) -> Vec<String> {
    events["events"]
        .as_array()
        .unwrap_or_else(|| panic!("no events: {}", shown(events)))
        .iter()
        .map(|e| e["kind"].as_str().expect("kind").to_string())
        .collect()
}

/// The way back (run.sh, after real_cell_contract passed): the cells in
/// production (ROLLBACK image) start on the databases the new cells have used,
/// with the run's flow store when they read one (CELL_CONTRACT_ROLLBACK_STORE=1),
/// start and step a new run, and answer what the new cells left: a run at a
/// client step, a run at a person's plan approval, and a run of the store's
/// engine-9 `plan`. Rollback cells of engine CELL_CONTRACT_ROLLBACK_ENGINE ≥ 9
/// (Tamma's BrainEngine.ApiVersion, read by run.sh from their source) carry all
/// three on; older ones answer the first without a 5xx and refuse the engine-9
/// run with the cell's `409 needs_newer_cell`, leaving it as it is. On new
/// cells with the release call (CELL_CONTRACT_RELEASE_PUBLISH=1) also a run of
/// the store's engine-16 `publish-release`, left at its call: rollback cells
/// of engine 16 or later carry it to its end, older ones refuse it the same
/// way. On new cells with the pull request calls (CELL_CONTRACT_PR_DELIVERY=1)
/// also a run of the store's engine-18 `merge-when-green`, left at its wait
/// for the checks, the same way again, and on cells with the shared flow call
/// (CELL_CONTRACT_LOCAL_FLOWS=1) a run of the engine-19 `sample-repositories`
/// whose child is left at its `local_flow.run`. On engine 20 cells, for rollback
/// cells before it: a `desktop-requirements` run with `marked_answers` and
/// assumptions, left at its approval, whose marks the rollback cells drop and
/// whose person's answer they take; a `hold-notes` run that went on after its
/// event list was made unreadable, whose new list they read, and one whose
/// list is still unreadable, which they answer `502`; and a run of the
/// engine-20 `hosted-summary`, which they refuse as above. On engine 21 cells,
/// for rollback cells before it (Engine21Left): two runs of `tidy-branches` and two
/// of `answer-reviews`, each left at its call by a seat of its own: the rollback
/// cells refuse its step and its cancel as above and cannot list that seat's
/// runs, while another seat's list works; on the new cells again one of each
/// two goes on to its end and the other is cancelled; a
/// `desktop-coding` run left at `red_tests_edited`, where the gateway refuses
/// an automatic answer and the person's is taken; and a run a cancel ended and
/// one the cell's timer ended, whose record a late answer and a resume get, on
/// the rollback cells and on the new cells again. The new cells then take
/// every run that is still open on again, to its next step or its end.
#[tokio::test]
#[ignore = "requires the compose cells, after real_cell_contract (run.sh)"]
async fn real_cell_rollback() {
    use std::env::var;

    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .try_init();

    let rollback_image = var("CELL_CONTRACT_ROLLBACK_IMAGE").expect("rollback image");
    let forward_image = var("CELL_CONTRACT_FORWARD_IMAGE").expect("forward image");
    let rollback_files =
        var("CELL_CONTRACT_ROLLBACK_COMPOSE_FILES").expect("rollback compose files");
    let forward_files = var("CELL_CONTRACT_COMPOSE_FILES").expect("compose files");
    let rollback_store = var("CELL_CONTRACT_ROLLBACK_STORE").is_ok_and(|v| v == "1");
    let rollback_engine: u32 = var("CELL_CONTRACT_ROLLBACK_ENGINE")
        .expect("rollback engine")
        .parse()
        .expect("rollback engine is a number");
    // The rollback cells run what the new cells left (same engine line).
    let carries_on = rollback_engine >= PLAN_ENGINE;
    eprintln!(
        ">>> Rollback check: the rollback cells are engine {rollback_engine}, {} the flow store",
        if rollback_store { "with" } else { "without" }
    );
    let (h, http) = contract_gateway();
    let c = h.client_on("rollback", "seat", CellPool::Desktop).await;
    let made_up = |title: &str| made_up_cycle(title, &[]);

    // Engine 21, for rollback cells before it (Engine21Left): first, so the
    // time its 60-second wait takes runs beside the steps below.
    let mut engine21 = Engine21Left::leave(&c, rollback_engine).await;

    // 1. On the new cells: a run left at its first client step.
    let start = c
        .post(
            "/v1/workflows/start",
            made_up("Rollback check: a run left at its first step"),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut left = Cursor::from_start(&start);
    assert_eq!(left.stage, "plan", "{}", shown(&start.body));
    eprintln!(
        ">>> Rollback check: a run left on the new cells at stage '{}', step {}",
        left.stage, left.step_seq
    );

    // 1b. On the new cells: a run of the store's engine-9 `plan` left at `tidy`.
    let newer = start_declaring(&c, "plan", "optional_max_turns, for_each, calls_and_fill").await;
    assert_eq!(newer.status, StatusCode::OK, "{}", shown(&newer.body));
    let newer_step = newer.body["directive"].clone();
    assert_eq!(newer_step["stage_id"], "tidy", "{}", shown(&newer_step));
    let mut engine9 = Cursor::from_start(&newer);
    eprintln!(
        ">>> Rollback check: an engine-9 run (store flow 'plan') left on the new cells at stage '{}', step {}",
        engine9.stage, engine9.step_seq
    );

    // 1c. On the new cells: a run left at a person's plan approval.
    let start_wait = c
        .post(
            "/v1/workflows/start",
            made_up_cycle(
                "Rollback check: a run left at plan approval",
                &["plan-approval"],
            ),
        )
        .await;
    assert_eq!(
        start_wait.status,
        StatusCode::OK,
        "{}",
        shown(&start_wait.body)
    );
    let mut waiting = Cursor::from_start(&start_wait);
    assert_eq!(waiting.stage, "plan", "{}", shown(&start_wait.body));
    let (kind, wait) = waiting
        .step(&c, cycle_receipt(&waiting.stage.clone()))
        .await;
    assert_eq!(kind, "await_human", "{}", shown(&wait.body));
    let wait_id = wait.body["decision"]["body"]["wait_id"]
        .as_str()
        .expect("wait_id")
        .to_string();
    eprintln!(">>> Rollback check: a run left on the new cells at a human wait ({wait_id})");

    // 1d. On the new cells (Tamma #840): a run of the store's `publish-release`
    //     left at its call.
    let release_engine = store_engine(RELEASE_FLOW);
    let mut release = None;
    if release_publish() {
        let start = start_declaring(&c, RELEASE_FLOW, EVERY_CAPABILITY).await;
        assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
        let mut cur = Cursor::from_start(&start);
        let (publish_id, _, _) = release_stage_of(RELEASE_FLOW);
        let step = step_to(&c, &mut cur, start.body["directive"].clone(), &publish_id).await;
        check_release_step(
            "Rollback check: a run left at its call",
            RELEASE_FLOW,
            &step,
        );
        eprintln!(
            ">>> Rollback check: an engine-{release_engine} run (store flow '{RELEASE_FLOW}') left on the new cells at stage '{}', step {}",
            cur.stage, cur.step_seq
        );
        release = Some(cur);
    }

    // 1e. On the new cells (Tamma #853): a run of the store's
    //     `merge-when-green` left at its wait for the checks, a step only
    //     cells of its engine know.
    let pr_engine = store_engine(PR_FLOW);
    let mut pr_run = None;
    let pr_gateway = pr_delivery() && gateway_check("Rollback check", "PR_DELIVERY", PR_DELIVERY);
    if pr_delivery() && !pr_gateway {
        step_cases_not_checked(RB, PR_FLOW, PR_DELIVERY);
    }
    if pr_gateway {
        let (mut cur, first) = started_in_body(&c, RB, PR_FLOW).await;
        let (wait_stage, wait_call) = call_stage_of(PR_FLOW, CHECKS_WAIT_KEY);
        let step = step_to(
            &c,
            &mut cur,
            first,
            wait_stage["stage_id"].as_str().expect("id"),
        )
        .await;
        check_call_step(
            "Rollback check: a run left at its wait",
            PR_FLOW,
            &step,
            &wait_stage,
            &wait_call,
        );
        eprintln!(
            ">>> Rollback check: an engine-{pr_engine} run (store flow '{PR_FLOW}') left on the new cells at stage '{}', step {}",
            cur.stage, cur.step_seq
        );
        pr_run = Some(cur);
    }

    // 1f. On the new cells (Tamma #854): a run of the store's
    //     `sample-repositories` whose child is left at its `local_flow.run`.
    let local_engine = store_engine(LOCAL_FLOW_CHILD);
    let mut local_run = None;
    let local_gateway =
        local_flows() && gateway_check("Rollback check", "LOCAL_FLOWS", LOCAL_FLOWS);
    if local_flows() && !local_gateway {
        step_cases_not_checked(RB, LOCAL_FLOW_PARENT, LOCAL_FLOWS);
    }
    if local_gateway {
        let (root, child, step) = local_flow_child(&c, RB).await;
        let (prepare, wire) = call_stage_of(LOCAL_FLOW_CHILD, LOCAL_FLOW_KEY);
        check_call_step(
            "Rollback check: a child left at its call",
            LOCAL_FLOW_CHILD,
            &step,
            &prepare,
            &wire,
        );
        eprintln!(
            ">>> Rollback check: an engine-{local_engine} child (store flow '{LOCAL_FLOW_CHILD}') left on the new cells at stage '{}', step {}",
            child.stage, child.step_seq
        );
        local_run = Some((root, child));
    }

    // 1g. On the new cells, engine 20 (Tamma #862, #867, #869), for rollback
    //     cells before it: (a) a `desktop-requirements` run of a client
    //     declaring marked_answers, with assumptions, left at its approval;
    //     (b) a `hold-notes` run whose event list was made unreadable and
    //     that went on one step (its new list starts with
    //     `run.history_incomplete`), and (b') and (b'') two whose lists are
    //     still unreadable: (b') is only read on the rollback cells, (b'')
    //     is stepped there; (c) a run of the store's engine-20
    //     `hosted-summary`, left at its step.
    let before_20 = rollback_engine < REPAIR_ENGINE;
    let mut marked_run = None;
    if before_20 && marked_answers_found() && assumptions_found() {
        if gateway_check(RB, "MARKED_ANSWERS", MARKED_ANSWERS) {
            let (cur, wait) = requirements_to_approval(
                &c,
                RB,
                "optional_max_turns,reads_stages,marked_answers",
                Some(made_up_assumptions()),
            )
            .await;
            assert_eq!(said(&wait["assumptions"]), said(&made_up_assumptions()));
            let marked = marked_options(&wait);
            eprintln!(
                ">>> {RB}: (a) left at its approval, marked for the Orchestrator: {marked:?}"
            );
            assert!(!marked.is_empty(), "{}", shown(&wait));
            assert!(!marked.contains(&"approve".to_string()), "{}", shown(&wait));
            marked_run = Some((cur, wait));
        } else {
            step_cases_not_checked(RB, "desktop-requirements", MARKED_ANSWERS);
        }
    }
    let mut history_runs = None;
    if before_20 && history_incomplete_found() && rollback_store {
        let hold = |title: &'static str| {
            let c = &c;
            async move {
                let start = c
                    .post(
                        "/v1/workflows/start",
                        json!({"workflow_id": "hold-notes", "issue": issue(), "protocol_version": "v2"}),
                    )
                    .await;
                assert_eq!(
                    start.status,
                    StatusCode::OK,
                    "{title}: {}",
                    shown(&start.body)
                );
                garble_events(c, &format!("{RB}: {title}"), &start.body["run_token"]);
                start
            }
        };
        let went_on = hold("(b)").await;
        let mut went = Cursor::from_start(&went_on);
        let (kind, next) = went
            .step(&c, as_role(receipt(&[]), &went_on.body["directive"]))
            .await;
        assert_eq!(kind, "execute", "{}", shown(&next.body));
        let kinds = event_kinds(&run_events(&c, RB, &went.run_token).await);
        assert_eq!(
            kinds.first().map(String::as_str),
            Some("run.history_incomplete")
        );
        let still = hold("(b')").await;
        let later = hold("(b'')").await;
        eprintln!(
            ">>> {RB}: (b) left at '{}' with a new list {kinds:?}; (b') and (b'') left with their lists unreadable",
            went.stage
        );
        history_runs = Some((went, next.body["decision"]["body"].clone(), still, later));
    }
    let mut repair_run = None;
    let saas = on_pool(&c, "saas");
    if before_20 && repair_turns_found() {
        let start = saas
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": REPAIR_FLOW, "issue": issue(), "protocol_version": "v2"}),
            )
            .await;
        assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
        assert_eq!(start.body["directive"]["output"]["repair_turns"], 2);
        eprintln!(">>> {RB}: (c) an engine-{REPAIR_ENGINE} run ({REPAIR_FLOW}) left at its step");
        repair_run = Some((Cursor::from_start(&start), start.body["directive"].clone()));
    }

    // 1h. The engine 21 run whose wait ends by the cell's timer has ended,
    //     and the gateway has its record.
    engine21.ends_recorded(&c).await;

    // 2. Back: the old cells on the same databases, as production runs them.
    swap_cells(
        RB,
        "the rollback cells",
        &rollback_image,
        &rollback_files,
        rollback_store,
    );
    all_cells_ready(RB, &http, "the rollback cells").await;
    if rollback_store {
        store_in_use(RB, &rollback_files).await;
    }

    let fresh = after_swap(RB, "a new run on the rollback cells", || {
        c.post(
            "/v1/workflows/start",
            made_up("Rollback check: a new run on the rollback cells"),
        )
    })
    .await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", shown(&fresh.body));
    let mut fresh_cur = Cursor::from_start(&fresh);
    assert_eq!(fresh_cur.stage, "plan", "{}", shown(&fresh.body));
    let stepped = after_swap(RB, "its first step", || {
        c.next(
            &fresh_cur.run_token,
            fresh_cur.step_seq,
            &fresh_cur.stage,
            cycle_receipt(&fresh_cur.stage),
        )
    })
    .await;
    let kind = fresh_cur.apply(&stepped);
    assert_eq!(kind, "execute", "{}", shown(&stepped.body));
    assert_eq!(fresh_cur.stage, "implement", "{}", shown(&stepped.body));
    eprintln!(
        ">>> Rollback check: a new run on the rollback cells started and moved to stage '{}'",
        fresh_cur.stage
    );

    let old = after_swap(RB, "the left run on the rollback cells", || {
        c.next(
            &left.run_token,
            left.step_seq,
            &left.stage,
            cycle_receipt(&left.stage),
        )
    })
    .await;
    eprintln!(
        ">>> Rollback check: the left run, stepped on the rollback cells: HTTP {}, code {}, decision {}",
        old.status.as_u16(),
        old.body["code"],
        old.body["decision"]["kind"]
    );
    assert!(
        old.status.as_u16() < 500,
        "the rollback cells answered the left run with a server error: {}",
        shown(&old.body)
    );
    if carries_on {
        assert_eq!(
            old.status,
            StatusCode::OK,
            "the rollback cells did not take the left run on: {}",
            shown(&old.body)
        );
    }
    if old.status == StatusCode::OK {
        let kind = left.apply(&old);
        eprintln!(
            ">>> Rollback check: the rollback cells took the left run on: {kind} at stage '{}'",
            left.stage
        );
        assert_eq!(kind, "execute", "{}", shown(&old.body));
        assert_eq!(left.stage, "implement", "{}", shown(&old.body));
    }
    let left_on_rollback = old.status == StatusCode::OK;

    // The run at plan approval: the person's answer on the rollback cells.
    let answered = after_swap(
        RB,
        "the answer to the left wait on the rollback cells",
        || {
            c.post_run(
                "/v1/workflows/respond",
                json!({
                    "run_token": waiting.run_token,
                    "wait_id": wait_id,
                    "choice": "approve",
                    "answered_by": "user"
                }),
            )
        },
    )
    .await;
    eprintln!(
        ">>> Rollback check: the answer to the left wait on the rollback cells: HTTP {}, code {}, decision {}",
        answered.status.as_u16(),
        answered.body["code"],
        answered.body["decision"]["kind"]
    );
    assert!(
        answered.status.as_u16() < 500,
        "the rollback cells answered the left wait with a server error: {}",
        shown(&answered.body)
    );
    if carries_on {
        assert_eq!(
            answered.status,
            StatusCode::OK,
            "the rollback cells did not take the left wait on: {}",
            shown(&answered.body)
        );
    }
    let wait_answered = answered.status == StatusCode::OK;
    if wait_answered {
        let kind = waiting.apply(&answered);
        assert_eq!(kind, "execute", "{}", shown(&answered.body));
        assert_eq!(waiting.stage, "implement", "{}", shown(&answered.body));
        eprintln!(
            ">>> Rollback check: the rollback cells took the left wait on to stage '{}'",
            waiting.stage
        );
    }

    // The engine-9 run: rollback cells of engine 9 or later carry it to its
    // end; older ones refuse it with the cell's own conflict code, passed on
    // by the gateway, and leave it as it is.
    let stepped9 = after_swap(RB, "the engine-9 run on the rollback cells", || {
        c.next(
            &engine9.run_token,
            engine9.step_seq,
            &engine9.stage,
            plan_tidy_done(&newer_step),
        )
    })
    .await;
    eprintln!(
        ">>> Rollback check: the engine-9 run, stepped on the rollback cells: HTTP {}, code {}, message {}, decision {}",
        stepped9.status.as_u16(),
        stepped9.body["code"],
        stepped9.body["message"],
        stepped9.body["decision"]["kind"]
    );
    if carries_on {
        assert_eq!(
            stepped9.status,
            StatusCode::OK,
            "the rollback cells (engine {rollback_engine}) did not take the engine-9 run on: {}",
            shown(&stepped9.body)
        );
        let kind = engine9.apply(&stepped9);
        assert_eq!(kind, "complete", "{}", shown(&stepped9.body));
        eprintln!(">>> Rollback check: the rollback cells carried the engine-9 run to its end");
    } else {
        assert_eq!(
            stepped9.status,
            StatusCode::CONFLICT,
            "the rollback cells did not refuse the engine-9 run: {}",
            shown(&stepped9.body)
        );
        assert_eq!(
            stepped9.body["code"],
            "conflict",
            "{}",
            shown(&stepped9.body)
        );
        assert_eq!(
            stepped9.body["message"],
            "conflict: needs_newer_cell",
            "{}",
            shown(&stepped9.body)
        );
    }

    // The engine-16 run: rollback cells of engine 16 or later carry it to its
    // end; older ones refuse it as the engine-9 run above, and leave it as it
    // is for the new cells.
    let mut release_left = None;
    if let Some(mut cur) = release.take() {
        let stepped = after_swap(RB, "the engine-16 run on the rollback cells", || {
            c.next(&cur.run_token, cur.step_seq, &cur.stage, release_done())
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{release_engine} run, stepped on the rollback cells: HTTP {}, code {}, message {}, decision {}",
            stepped.status.as_u16(),
            stepped.body["code"],
            stepped.body["message"],
            stepped.body["decision"]["kind"]
        );
        if rollback_engine >= release_engine {
            assert_eq!(
                stepped.status,
                StatusCode::OK,
                "the rollback cells (engine {rollback_engine}) did not take the engine-{release_engine} run on: {}",
                shown(&stepped.body)
            );
            let kind = cur.apply(&stepped);
            assert_eq!(kind, "complete", "{}", shown(&stepped.body));
        } else {
            assert_eq!(
                stepped.status,
                StatusCode::CONFLICT,
                "the rollback cells did not refuse the engine-{release_engine} run: {}",
                shown(&stepped.body)
            );
            assert_eq!(stepped.body["code"], "conflict", "{}", shown(&stepped.body));
            assert_eq!(
                stepped.body["message"],
                "conflict: needs_newer_cell",
                "{}",
                shown(&stepped.body)
            );
            release_left = Some(cur);
        }
    }

    // The engine-18 run, the same way: its checks passed.
    let checks_passed = || {
        let mut passed = call_receipt(CHECKS_WAIT_KEY, "done");
        passed["result"] = json!("passed");
        passed
    };
    let mut pr_left = None;
    if let Some(mut cur) = pr_run.take() {
        let stepped = after_swap(RB, "the engine-18 run on the rollback cells", || {
            c.next(&cur.run_token, cur.step_seq, &cur.stage, checks_passed())
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{pr_engine} run, stepped on the rollback cells: HTTP {}, code {}, message {}, decision {}",
            stepped.status.as_u16(),
            stepped.body["code"],
            stepped.body["message"],
            stepped.body["decision"]["kind"]
        );
        if rollback_engine >= pr_engine {
            assert_eq!(
                stepped.status,
                StatusCode::OK,
                "the rollback cells (engine {rollback_engine}) did not take the engine-{pr_engine} run on: {}",
                shown(&stepped.body)
            );
            let kind = cur.apply(&stepped);
            assert_eq!(kind, "execute", "{}", shown(&stepped.body));
            let (kind, done) = cur.step(&c, call_receipt(MERGE_PR_KEY, "done")).await;
            assert_eq!(kind, "complete", "{}", shown(&done.body));
        } else {
            assert_eq!(
                stepped.status,
                StatusCode::CONFLICT,
                "the rollback cells did not refuse the engine-{pr_engine} run: {}",
                shown(&stepped.body)
            );
            assert_eq!(stepped.body["code"], "conflict", "{}", shown(&stepped.body));
            assert_eq!(
                stepped.body["message"],
                "conflict: needs_newer_cell",
                "{}",
                shown(&stepped.body)
            );
            pr_left = Some(cur);
        }
    }

    // The engine-19 child, the same way: its call done.
    let mut local_left = None;
    if let Some((root, mut child)) = local_run.take() {
        let stepped = after_swap(RB, "the engine-19 child on the rollback cells", || {
            c.next(
                &child.run_token,
                child.step_seq,
                &child.stage,
                call_receipt(LOCAL_FLOW_KEY, "done"),
            )
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{local_engine} child, stepped on the rollback cells: HTTP {}, code {}, message {}, decision {}",
            stepped.status.as_u16(),
            stepped.body["code"],
            stepped.body["message"],
            stepped.body["decision"]["kind"]
        );
        if rollback_engine >= local_engine {
            assert_eq!(stepped.status, StatusCode::OK, "{}", shown(&stepped.body));
            assert_eq!(child.apply(&stepped), "execute", "{}", shown(&stepped.body));
            let cancelled = cancel(&c, &root.run_token).await;
            assert_eq!(
                cancelled.status,
                StatusCode::OK,
                "{}",
                shown(&cancelled.body)
            );
        } else {
            assert_eq!(
                stepped.status,
                StatusCode::CONFLICT,
                "the rollback cells did not refuse the engine-{local_engine} child: {}",
                shown(&stepped.body)
            );
            assert_eq!(stepped.body["code"], "conflict", "{}", shown(&stepped.body));
            assert_eq!(
                stepped.body["message"],
                "conflict: needs_newer_cell",
                "{}",
                shown(&stepped.body)
            );
            local_left = Some((root, child));
        }
    }

    // Engine 20 on the rollback cells. (a): the wait's options carry no
    // marks, and the person's answer is taken.
    if let Some((cur, wait)) = marked_run.take() {
        let run = after_swap(RB, "(a) in the active runs", || {
            c.post("/v1/workflows/active", json!({}))
        })
        .await;
        assert_eq!(run.status, StatusCode::OK, "{}", shown(&run.body));
        let run = active_run_of(&c, "desktop-requirements").await;
        eprintln!(
            ">>> {RB}: (a) on the rollback cells: wait {}, options {}",
            run["wait"]["wait_id"],
            shown(&run["wait"]["options"])
        );
        assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(&run));
        assert!(
            marked_options(&run["wait"]).is_empty(),
            "the rollback cells mark options: {}",
            shown(&run)
        );
        // The options marked before the swap are all still offered.
        let offered: Vec<&str> = run["wait"]["options"]
            .as_array()
            .map(|o| o.iter().filter_map(|o| o["id"].as_str()).collect())
            .unwrap_or_default();
        for id in marked_options(&wait) {
            assert!(
                offered.contains(&id.as_str()),
                "the rollback cells left out '{id}': {}",
                shown(&run)
            );
        }
        let done = answer_wait(&c, &cur, &wait, "approve", Some("user"), "rollback-approve").await;
        eprintln!(
            ">>> {RB}: (a) the person's approve on the rollback cells: HTTP {}, code {}, decision {}",
            done.status.as_u16(),
            done.body["code"],
            done.body["decision"]["kind"]
        );
        assert_eq!(done.status, StatusCode::OK, "{}", shown(&done.body));
        assert_eq!(
            done.body["decision"]["kind"],
            "complete",
            "{}",
            shown(&done.body)
        );
    }
    // (b): the new list is read, and the run goes on. (b'): the rollback
    // cells read a list they cannot read as none: `200`, no events and no
    // `history_incomplete` (`ReadFromProperty` before Tamma #869). That is
    // the old cell's known behaviour, not the behaviour we want; engine 20
    // and later set the flag, as the forward leg checks. (b''): stepped
    // there, the run carries on to its end, one stage at a time. What its
    // events then hold is only logged.
    let mut history_left = None;
    if let Some((mut went, at, still, later)) = history_runs.take() {
        // The stage after the first, where (b) went on the new cells.
        let second = went.stage.clone();
        let ev = after_swap(RB, "(b)'s events", || {
            c.post("/v1/workflows/events", json!({"run_token": went.run_token}))
        })
        .await;
        assert_eq!(ev.status, StatusCode::OK, "{}", shown(&ev.body));
        let kinds = event_kinds(&ev.body);
        eprintln!(
            ">>> {RB}: (b) on the rollback cells: {kinds:?}, history_incomplete {}",
            ev.body["history_incomplete"]
        );
        assert_eq!(
            kinds.first().map(String::as_str),
            Some("run.history_incomplete")
        );
        let (kind, done) = went.step(&c, as_role(receipt(&[]), &at)).await;
        assert_eq!(kind, "complete", "{}", shown(&done.body));
        let unread = c
            .post(
                "/v1/workflows/events",
                json!({"run_token": still.body["run_token"]}),
            )
            .await;
        eprintln!(
            ">>> {RB}: (b') on the rollback cells: HTTP {}, code {}, {} events, history_incomplete {}",
            unread.status.as_u16(),
            unread.body["code"],
            unread.body["events"].as_array().map_or(0, Vec::len),
            unread.body["history_incomplete"]
        );
        // The old cell's known behaviour, not the behaviour we want.
        assert_eq!(unread.status, StatusCode::OK, "{}", shown(&unread.body));
        assert_eq!(unread.body["events"], json!([]), "{}", shown(&unread.body));
        assert!(
            unread.body.get("history_incomplete").is_none(),
            "{}",
            shown(&unread.body)
        );
        let mut on = Cursor::from_start(&later);
        let (kind, next) = on
            .step(&c, as_role(receipt(&[]), &later.body["directive"]))
            .await;
        eprintln!(
            ">>> {RB}: (b'') stepped on the rollback cells: {kind}, now at '{}' (step {})",
            on.stage, on.step_seq
        );
        assert_eq!(kind, "execute", "{}", shown(&next.body));
        // Its place kept: the next stage, not the one it just did again.
        assert_eq!(on.stage, second, "{}", shown(&next.body));
        let renewed = c
            .post("/v1/workflows/events", json!({"run_token": on.run_token}))
            .await;
        eprintln!(
            ">>> {RB}: (b'') events on the rollback cells: HTTP {}, kinds {:?}, history_incomplete {}",
            renewed.status.as_u16(),
            event_kinds(&renewed.body),
            renewed.body["history_incomplete"]
        );
        let (kind, done) = on
            .step(&c, as_role(receipt(&[]), &next.body["decision"]["body"]))
            .await;
        eprintln!(">>> {RB}: (b'') on the rollback cells: {kind}");
        assert_eq!(kind, "complete", "{}", shown(&done.body));
        history_left = Some(still);
    }
    // (c): refused as a run the rollback cells are too old for, and left.
    if let Some((cur, step)) = &repair_run {
        let stepped = after_swap(RB, "the engine-20 run on the rollback cells", || {
            saas.next(
                &cur.run_token,
                cur.step_seq,
                &cur.stage,
                as_role(receipt(&[]), step),
            )
        })
        .await;
        eprintln!(
            ">>> {RB}: (c) on the rollback cells: HTTP {}, code {}, message {}",
            stepped.status.as_u16(),
            stepped.body["code"],
            stepped.body["message"]
        );
        assert_eq!(
            stepped.status,
            StatusCode::CONFLICT,
            "{}",
            shown(&stepped.body)
        );
        assert_eq!(stepped.body["code"], "conflict", "{}", shown(&stepped.body));
        assert_eq!(
            stepped.body["message"],
            "conflict: needs_newer_cell",
            "{}",
            shown(&stepped.body)
        );
        // A new run of it is refused there in the same way.
        let started = saas
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": REPAIR_FLOW, "issue": issue(), "protocol_version": "v2"}),
            )
            .await;
        eprintln!(
            ">>> {RB}: a new {REPAIR_FLOW} run on the rollback cells: HTTP {}, code {}, message {}",
            started.status.as_u16(),
            started.body["code"],
            started.body["message"]
        );
        assert_eq!(
            started.status,
            StatusCode::CONFLICT,
            "{}",
            shown(&started.body)
        );
        assert_eq!(
            started.body["message"],
            "conflict: needs_newer_cell",
            "{}",
            shown(&started.body)
        );
    }

    // Engine 21 on the rollback cells.
    engine21.on_rollback_cells(&c).await;

    // 3. Forward again: the new cells, with their store, take the left run on.
    swap_cells(RB, "the new cells", &forward_image, &forward_files, true);
    all_cells_ready(RB, &http, "the new cells").await;
    store_in_use(RB, &forward_files).await;
    if leaves_the_runs_of("ROLLBACK") {
        let refused = after_swap(RB, "the rollback cells' own run on the new cells", || {
            c.next(
                &fresh_cur.run_token,
                fresh_cur.step_seq,
                &fresh_cur.stage,
                cycle_receipt(&fresh_cur.stage),
            )
        })
        .await;
        left_as_it_is(&c, RB, "the rollback cells' own run", &fresh_cur, &refused).await;
    }
    let resumed = after_swap(RB, "the left run on the new cells", || {
        c.next(
            &left.run_token,
            left.step_seq,
            &left.stage,
            cycle_receipt(&left.stage),
        )
    })
    .await;
    assert_eq!(
        resumed.status,
        StatusCode::OK,
        "the new cells did not take the left run on: {}",
        shown(&resumed.body)
    );
    let kind = left.apply(&resumed);
    assert_eq!(kind, "execute", "{}", shown(&resumed.body));
    // plan -> implement (rollback cells) -> verify, or plan -> implement here.
    let want = if left_on_rollback {
        "verify"
    } else {
        "implement"
    };
    assert_eq!(left.stage, want, "{}", shown(&resumed.body));
    eprintln!(
        ">>> Rollback check: the new cells took the left run on: {kind} at stage '{}'",
        left.stage
    );

    // The run that waited: its next step on the new cells, or (if the
    // rollback cells left it) the answer to its wait.
    let next_wait = if wait_answered {
        after_swap(RB, "the answered run on the new cells", || {
            c.next(
                &waiting.run_token,
                waiting.step_seq,
                &waiting.stage,
                cycle_receipt(&waiting.stage),
            )
        })
        .await
    } else {
        after_swap(RB, "the answer to the left wait on the new cells", || {
            c.post_run(
                "/v1/workflows/respond",
                json!({
                    "run_token": waiting.run_token,
                    "wait_id": wait_id,
                    "choice": "approve",
                    "answered_by": "user"
                }),
            )
        })
        .await
    };
    assert_eq!(
        next_wait.status,
        StatusCode::OK,
        "the new cells did not take the run that waited on: {}",
        shown(&next_wait.body)
    );
    let kind = waiting.apply(&next_wait);
    assert_eq!(kind, "execute", "{}", shown(&next_wait.body));
    // Approved -> implement (rollback cells) -> verify, or approved -> implement here.
    let want = if wait_answered { "verify" } else { "implement" };
    assert_eq!(waiting.stage, want, "{}", shown(&next_wait.body));
    eprintln!(
        ">>> Rollback check: the new cells took the run that waited on: {kind} at stage '{}'",
        waiting.stage
    );

    // ...and carry the engine-16 run the rollback cells left to its end, from
    // the step it was left at.
    if let Some(mut cur) = release_left {
        let finished = after_swap(RB, "the engine-16 run on the new cells", || {
            c.next(&cur.run_token, cur.step_seq, &cur.stage, release_done())
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{release_engine} run on the new cells, at stage '{}': HTTP {}, code {}, decision {}",
            cur.stage,
            finished.status.as_u16(),
            finished.body["code"],
            finished.body["decision"]["kind"]
        );
        assert_eq!(
            finished.status,
            StatusCode::OK,
            "the new cells did not take the engine-{release_engine} run on: {}",
            shown(&finished.body)
        );
        let kind = cur.apply(&finished);
        assert_eq!(kind, "complete", "{}", shown(&finished.body));
    }

    // ...and the engine-18 run, from the wait it was left at: its checks
    // passed, the merge, its end.
    if let Some(mut cur) = pr_left {
        let (merge_stage, merge_call) = call_stage_of(PR_FLOW, MERGE_PR_KEY);
        let at_merge = after_swap(RB, "the engine-18 run on the new cells", || {
            c.next(&cur.run_token, cur.step_seq, &cur.stage, checks_passed())
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{pr_engine} run on the new cells, at stage '{}': HTTP {}, code {}, decision {}",
            cur.stage,
            at_merge.status.as_u16(),
            at_merge.body["code"],
            at_merge.body["decision"]["kind"]
        );
        assert_eq!(
            at_merge.status,
            StatusCode::OK,
            "the new cells did not take the engine-{pr_engine} run on: {}",
            shown(&at_merge.body)
        );
        let kind = cur.apply(&at_merge);
        assert_eq!(kind, "execute", "{}", shown(&at_merge.body));
        check_call_step(
            "Rollback check: the run on the new cells again",
            PR_FLOW,
            &at_merge.body["decision"]["body"],
            &merge_stage,
            &merge_call,
        );
        let (kind, done) = cur.step(&c, call_receipt(MERGE_PR_KEY, "done")).await;
        eprintln!(
            ">>> Rollback check: the new cells carried the engine-{pr_engine} run to its {kind}"
        );
        assert_eq!(kind, "complete", "{}", shown(&done.body));
    }

    // ...and the engine-19 child, from the call it was left at, to its next
    // stage; then the run is cancelled.
    if let Some((root, mut child)) = local_left {
        let next_stage = store_spec(LOCAL_FLOW_CHILD)["stages"][1]["stage_id"].clone();
        let stepped = after_swap(RB, "the engine-19 child on the new cells", || {
            c.next(
                &child.run_token,
                child.step_seq,
                &child.stage,
                call_receipt(LOCAL_FLOW_KEY, "done"),
            )
        })
        .await;
        eprintln!(
            ">>> Rollback check: the engine-{local_engine} child on the new cells, at stage '{}': HTTP {}, code {}, decision {}",
            child.stage,
            stepped.status.as_u16(),
            stepped.body["code"],
            stepped.body["decision"]["kind"]
        );
        assert_eq!(
            stepped.status,
            StatusCode::OK,
            "the new cells did not take the engine-{local_engine} child on: {}",
            shown(&stepped.body)
        );
        assert_eq!(child.apply(&stepped), "execute", "{}", shown(&stepped.body));
        assert_eq!(
            child.stage,
            next_stage.as_str().expect("id"),
            "{}",
            shown(&stepped.body)
        );
        let cancelled = cancel(&c, &root.run_token).await;
        assert_eq!(
            cancelled.status,
            StatusCode::OK,
            "{}",
            shown(&cancelled.body)
        );
    }

    // ...and engine 20's: (b') reads as an incomplete history again and
    // goes on; (c) completes.
    if let Some(still) = history_left {
        let ev = after_swap(RB, "(b')'s events on the new cells", || {
            c.post(
                "/v1/workflows/events",
                json!({"run_token": still.body["run_token"]}),
            )
        })
        .await;
        assert_eq!(ev.status, StatusCode::OK, "{}", shown(&ev.body));
        assert_eq!(ev.body["events"], json!([]), "{}", shown(&ev.body));
        assert_eq!(ev.body["history_incomplete"], true, "{}", shown(&ev.body));
        let mut cur = Cursor::from_start(&still);
        let (kind, next) = cur
            .step(&c, as_role(receipt(&[]), &still.body["directive"]))
            .await;
        assert_eq!(kind, "execute", "{}", shown(&next.body));
        let kinds = event_kinds(&run_events(&c, RB, &cur.run_token).await);
        eprintln!(">>> {RB}: (b') on the new cells again: {kinds:?}");
        assert_eq!(
            kinds.first().map(String::as_str),
            Some("run.history_incomplete")
        );
        let cancelled = cancel(&c, &cur.run_token).await;
        assert_eq!(
            cancelled.status,
            StatusCode::OK,
            "{}",
            shown(&cancelled.body)
        );
    }
    if let Some((mut cur, step)) = repair_run {
        let done = after_swap(RB, "(c) on the new cells again", || {
            saas.next(
                &cur.run_token,
                cur.step_seq,
                &cur.stage,
                as_role(receipt(&[]), &step),
            )
        })
        .await;
        let kind = cur.apply(&done);
        eprintln!(">>> {RB}: (c) on the new cells again: {kind}");
        assert_eq!(kind, "complete", "{}", shown(&done.body));
    }
    // ...and engine 21's.
    engine21.on_new_cells_again(&c).await;

    if carries_on {
        return;
    }
    // ...and carry the engine-9 run the rollback cells left to its end.
    let finished = after_swap(RB, "the engine-9 run on the new cells", || {
        c.next(
            &engine9.run_token,
            engine9.step_seq,
            &engine9.stage,
            plan_tidy_done(&newer_step),
        )
    })
    .await;
    eprintln!(
        ">>> Rollback check: the engine-9 run on the new cells: HTTP {}, code {}, decision {}",
        finished.status.as_u16(),
        finished.body["code"],
        finished.body["decision"]["kind"]
    );
    assert_eq!(
        finished.status,
        StatusCode::OK,
        "the new cells did not take the engine-9 run on: {}",
        shown(&finished.body)
    );
    let kind = engine9.apply(&finished);
    assert_eq!(kind, "complete", "{}", shown(&finished.body));
}

/// Tamma #626: `run_context`, wait `questions`, the `complete` body,
/// `/workflows/active` and `/workflows/cancel`, with the bridge's signing,
/// pool and ownership rules.
#[tokio::test]
async fn desktop_requirements_bridge() {
    let t = topology(&["desktop-cell-1", "desktop-cell-2"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-r", "seat-owner", CellPool::Desktop)
            .await;
    let other =
        t.h.client_on("tenant-r", "seat-other", CellPool::Desktop)
            .await;
    let saas = t.h.client_on("tenant-r", "seat-saas", CellPool::Saas).await;
    let ctx = json!({"device_id": "dev-1", "thread_id": "thread-1",
        "project_id": "proj-1", "origin": "chat"});
    let start = |run_context: Value| {
        json!({"workflow_id": "desktop-requirements", "issue": issue(),
            "protocol_version": "v2", "run_context": run_context})
    };

    // run_context is validated, forwarded and echoed.
    for bad in [
        json!({"device_id": "dev-1", "thread_id": "t", "origin": "email"}),
        json!({"device_id": "", "thread_id": "t", "origin": "chat"}),
        json!({"device_id": "d", "thread_id": "t", "origin": "chat", "path": "/x"}),
        json!({"device_id": "d", "thread_id": "x".repeat(257), "origin": "chat"}),
    ] {
        let r = owner.post("/v1/workflows/start", start(bad.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.body);
    }
    // run_context is a v2 field: refused on a v1 start.
    let mut v1 = start(ctx.clone());
    v1.as_object_mut().expect("obj").remove("protocol_version");
    let r = owner.post("/v1/workflows/start", v1).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    let started = owner.post("/v1/workflows/start", start(ctx.clone())).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(started.body["run_context"], ctx);
    let fwd = t
        .desktop
        .iter()
        .flat_map(|c| c.hits())
        .find(|h| h.path == PATH_START)
        .expect("start forwarded");
    assert_eq!(fwd.body["run_context"], ctx);

    // A clarify verdict pauses with questions; the context rides along.
    let mut cur = Cursor::from_start(&started);
    let mut clarify = receipt(&["plan"]);
    clarify["requirements"] = json!({"verdict": "clarify", "new_questions": true,
        "questions": [{"id": "q1", "text": "Which platforms?", "options": ["macOS"]}]});
    let (kind, paused) = cur.step(&owner, clarify).await;
    assert_eq!(kind, "await_human", "{}", paused.body);
    assert_eq!(paused.body["run_context"], ctx);
    assert_eq!(
        paused.body["decision"]["body"]["questions"],
        json!([{"id": "q1", "text": "Which platforms?", "options": ["macOS", "Windows"]}])
    );

    // Active lists it without any cell internals; other seats see nothing.
    let active = owner
        .post("/v1/workflows/active", json!({"thread_id": "thread-1"}))
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let runs = active.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{}", active.body);
    assert_eq!(runs[0]["run_id"], started.body["run_id"]);
    assert_eq!(runs[0]["waiting_for"], "human");
    assert_eq!(runs[0]["wait"]["wait_id"], "wait-requirements.ask-1");
    assert_eq!(runs[0]["wait"]["questions"][0]["id"], "q1");
    assert_eq!(runs[0]["run_context"], ctx);
    assert_eq!(runs[0]["stage_label"], "Ask questions");
    let text = String::from_utf8_lossy(&active.raw);
    assert!(
        !text.contains("elsa-") && !text.contains("bookmark"),
        "{text}"
    );
    let none = owner
        .post("/v1/workflows/active", json!({"thread_id": "thread-2"}))
        .await;
    assert_eq!(none.body["runs"], json!([]));
    let theirs = other.post("/v1/workflows/active", json!({})).await;
    assert_eq!(theirs.status, StatusCode::OK);
    assert_eq!(theirs.body["runs"], json!([]));
    let saas_hits = t.saas[0].hit_count();
    saas.post("/v1/workflows/active", json!({})).await;
    assert_eq!(t.desktop.iter().map(MockCell::rejected).sum::<u64>(), 0);
    assert!(
        t.saas[0].hit_count() > saas_hits,
        "saas seat asks its own pool"
    );
    let bad = owner
        .post("/v1/workflows/active", json!({"caller": {"seat_id": "x"}}))
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    // Cancel: only with the owner's token; then the run is finished.
    let stolen = other
        .post("/v1/workflows/cancel", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(stolen.status, StatusCode::FORBIDDEN, "{}", stolen.body);
    let cancelled = owner
        .post("/v1/workflows/cancel", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(cancelled.status, StatusCode::OK, "{}", cancelled.body);
    assert_eq!(cancelled.body["decision"]["kind"], "halt");
    assert_eq!(cancelled.body["decision"]["body"]["code"], "cancelled");
    assert_eq!(cancelled.body["run_context"], ctx);
    let after = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(after.body["runs"], json!([]));
    let done_token = cancelled.body["run_token"].as_str().expect("token");
    let again = owner
        .post("/v1/workflows/cancel", json!({"run_token": done_token}))
        .await;
    assert_eq!(again.status, StatusCode::CONFLICT, "{}", again.body);
    assert_eq!(again.body["code"], "instance_finished");
    // A stale, non-terminal token: the cell answers with how the run ended.
    let stale = owner
        .post("/v1/workflows/cancel", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(stale.status, StatusCode::OK, "{}", stale.body);
    assert_eq!(stale.body["decision"]["kind"], "halt");
    assert_eq!(stale.body["decision"]["body"]["code"], "cancelled");

    // Proceed completes with the body's fields.
    let started = owner.post("/v1/workflows/start", start(ctx.clone())).await;
    let mut cur = Cursor::from_start(&started);
    let mut proceed = receipt(&["plan"]);
    proceed["requirements"] = json!({"verdict": "proceed"});
    let (kind, done) = cur.step(&owner, proceed).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let body = &done.body["decision"]["body"];
    assert_eq!(body["assumed"], true);
    assert_eq!(body["stage_id"], "requirements.write");
    assert_eq!(body["next_workflow_id"], "desktop-issue-cycle");
    assert_eq!(body["document"]["byte_len"], 42);
    assert_eq!(done.body["run_context"], ctx);

    // requirements only on desktop-requirements runs.
    let plain = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let cur = Cursor::from_start(&plain);
    let mut stray = receipt(&["plan"]);
    stray["requirements"] = json!({"verdict": "proceed"});
    let refused = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, stray)
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
}

/// Tamma #627: `desktop-debug` runs. The `debug` receipt and `lint_passed`
/// reach the cell as sent, the new wait reasons pass, and the `complete`
/// body carries `fix` and `regression_test`.
#[tokio::test]
async fn desktop_debug_bridge() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-d", "seat-owner", CellPool::Desktop)
            .await;
    let ctx = json!({"device_id": "dev-1", "thread_id": "thread-1", "origin": "issue"});
    let start = json!({"workflow_id": "desktop-debug", "issue": issue(),
        "protocol_version": "v2", "run_context": ctx});

    // v2 and a run_context are required, before any cell traffic.
    let hits = t.desktop[0].hit_count();
    for bad in [
        json!({"workflow_id": "desktop-debug", "issue": issue(), "protocol_version": "v2"}),
        json!({"workflow_id": "desktop-debug", "issue": issue()}),
    ] {
        let r = owner.post("/v1/workflows/start", bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert_eq!(t.desktop[0].hit_count(), hits);

    // Not reproduced: a wait with the new reason and choices.
    let started = owner.post("/v1/workflows/start", start.clone()).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    let debug = json!({"verdict": "ready", "reproduced": false,
        "checks": [{"check": "repro", "status": "done", "commands": 2}]});
    let mut r = receipt(&["test_report"]);
    r["debug"] = debug.clone();
    r["lint_passed"] = json!(false);
    let (kind, paused) = cur.step(&owner, r).await;
    assert_eq!(kind, "await_human", "{}", paused.body);
    let wait = &paused.body["decision"]["body"];
    assert_eq!(wait["reason_code"], "not_reproduced");
    assert_eq!(wait["options"][0]["id"], "more_info");
    assert_eq!(wait["options"][1]["id"], "no_repro");
    let fwd = t.desktop[0]
        .hits()
        .into_iter()
        .rev()
        .find(|h| h.path == PATH_NEXT_STEP)
        .expect("next-step forwarded");
    assert_eq!(fwd.body["receipt"]["debug"], debug);
    assert_eq!(fwd.body["receipt"]["lint_passed"], false);
    let answered = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": cur.run_token, "wait_id": "wait-reproduce-1",
                "choice": "no_repro", "answered_by": "user",
                "answer": "TypeError at customer-42 checkout"}),
        )
        .await;
    assert_ne!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{}",
        answered.body
    );
    // The choice crosses; the answer text stays on the computer.
    let fwd = t.desktop[0]
        .hits()
        .into_iter()
        .rev()
        .find(|h| h.path == PATH_RESPOND)
        .expect("respond forwarded");
    assert_eq!(fwd.body["choice"], "no_repro");
    assert!(fwd.body["answer"].is_null(), "{}", fwd.body);

    // Reproduced: complete with the fix and the regression test.
    let started = owner.post("/v1/workflows/start", start).await;
    let mut cur = Cursor::from_start(&started);
    let mut r = receipt(&["test_report"]);
    r["debug"] = json!({"reproduced": true});
    let (kind, done) = cur.step(&owner, r).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let body = &done.body["decision"]["body"];
    assert_eq!(body["fix"]["byte_len"], 940);
    assert_eq!(body["fix"]["kind"], "patch");
    assert_eq!(body["regression_test"]["byte_len"], 610);
    assert_eq!(body["regression_test"]["kind"], "test_report");
    assert_eq!(body["document"]["byte_len"], 2210);
    assert_eq!(body["stage_id"], "complete");
    assert_eq!(done.body["run_context"], ctx);

    // `debug` only on desktop-debug runs, and bounded.
    let plain = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let cur = Cursor::from_start(&plain);
    let mut stray = receipt(&["plan"]);
    stray["debug"] = json!({"reproduced": true});
    let refused = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, stray)
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);

    // A triage body that only names the next workflow.
    let triage = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "triage-names-debug", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let mut cur = Cursor::from_start(&triage);
    let (kind, done) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    assert_eq!(
        done.body["decision"]["body"]["next_workflow_id"],
        "desktop-debug"
    );
    assert!(done.body["decision"]["body"].get("stage_id").is_none());
}

/// Tamma #628: `desktop-coding`, as a root (v2, run_context) and as a
/// planner child. The `coding` receipt reaches the cell as sent, a
/// `needs_debug` escalation wait forwards the root-cause answer, and the
/// `complete` body carries the coding result.
#[tokio::test]
async fn desktop_coding_bridge() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-c", "seat-owner", CellPool::Desktop)
            .await;
    let ctx = json!({"device_id": "dev-1", "thread_id": "thread-1", "origin": "chat"});
    let start = json!({"workflow_id": "desktop-coding", "issue": issue(),
        "protocol_version": "v2", "run_context": ctx});

    // A root needs v2 and a run_context, before any cell traffic.
    let hits = t.desktop[0].hit_count();
    let bare = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "desktop-coding", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(bare.status, StatusCode::BAD_REQUEST, "{}", bare.body);
    assert_eq!(t.desktop[0].hit_count(), hits);

    // Green keeps failing: a needs_debug escalation wait.
    let started = owner.post("/v1/workflows/start", start.clone()).await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    let coding = json!({"checks": [{"id": "tests_fail_first", "status": "done",
        "evidence": "cargo test: 3 failed (assertion)"}],
        "tests_written": 3, "tests_failed": 0, "fail_reason": "assertion",
        "red_tests_sha256": "c".repeat(64)});
    let mut r = receipt(&["test_report"]);
    r["coding"] = coding.clone();
    let (kind, paused) = cur.step(&owner, r).await;
    assert_eq!(kind, "await_human", "{}", paused.body);
    let wait = &paused.body["decision"]["body"];
    assert_eq!(wait["kind"], "escalation");
    assert_eq!(wait["reason_code"], "needs_debug");
    assert_eq!(wait["options"][0]["id"], "retry");
    assert_eq!(wait["options"][1]["id"], "abort");
    let fwd = t.desktop[0]
        .hits()
        .into_iter()
        .rev()
        .find(|h| h.path == PATH_NEXT_STEP)
        .expect("next-step forwarded");
    assert_eq!(fwd.body["receipt"]["coding"], coding);
    // `retry` carries the root cause as its answer, and it reaches the cell.
    let answered = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": cur.run_token, "wait_id": "wait-green-1", "choice": "retry",
                "answered_by": "user", "answer": "Off-by-one in the page size"}),
        )
        .await;
    assert_ne!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{}",
        answered.body
    );
    let fwd = t.desktop[0]
        .hits()
        .into_iter()
        .rev()
        .find(|h| h.path == PATH_RESPOND)
        .expect("respond forwarded");
    assert_eq!(fwd.body["choice"], "retry");
    assert_eq!(fwd.body["answer"], "Off-by-one in the page size");

    // Complete carries the coding result.
    let started = owner.post("/v1/workflows/start", start).await;
    let mut cur = Cursor::from_start(&started);
    let mut r = receipt(&["test_report"]);
    r["coding"] = json!({"tests_written": 3, "tests_failed": 3});
    let (kind, done) = cur.step(&owner, r).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let body = &done.body["decision"]["body"];
    assert_eq!(body["coding"]["tests_written"], 3);
    assert_eq!(body["coding"]["checks"][0]["id"], "tests_fail_first");
    // Evidence text never reaches the client, even if a cell sends it.
    assert!(body["coding"]["checks"][0].get("evidence").is_none());
    assert!(!String::from_utf8_lossy(&done.raw).contains("must not reach"));
    assert_eq!(done.body["run_context"], ctx);

    // As a planner child of another run: its receipts may carry `coding`.
    let parent = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "coding-fanout", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let mut pcur = Cursor::from_start(&parent);
    let (kind, spawn) = pcur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let ch = &spawn.body["decision"]["body"]["children"][0];
    assert_eq!(ch["workflow_id"], "desktop-coding");
    assert_eq!(ch["role"], "planner");
    let mut ccur = Cursor {
        run_token: ch["child_run_token"].clone(),
        step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
        stage: ch["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    let mut r = receipt(&["test_report"]);
    r["coding"] = json!({"tests_written": 1, "tests_failed": 1, "fail_reason": "missing_code"});
    let (kind, _) = ccur.step(&owner, r).await;
    assert_eq!(kind, "complete");

    // `coding` only on desktop-coding runs.
    let plain = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let cur = Cursor::from_start(&plain);
    let mut stray = receipt(&["plan"]);
    stray["coding"] = json!({"tests_written": 1});
    let refused = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, stray)
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
}

/// Tamma #633 / tamma-desktop #272: a child run is cancelled like a root.
/// The gateway forwards the child's own token to its pinned cell; another
/// seat is refused; a repeat cancel returns how the run ended; and any
/// terminal directive from the cell passes through, while a non-terminal
/// one is an upstream error.
#[tokio::test]
async fn child_runs_can_be_cancelled() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let cell = &t.desktop[0];
    let owner =
        t.h.client_on("tenant-k", "seat-owner", CellPool::Desktop)
            .await;
    let other =
        t.h.client_on("tenant-k", "seat-other", CellPool::Desktop)
            .await;
    // A coding-fanout root that has spawned one desktop-coding child.
    let spawn = || async {
        let parent = owner
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "coding-fanout", "issue": issue(),
                    "protocol_version": "v2"}),
            )
            .await;
        assert_eq!(parent.status, StatusCode::OK, "{}", parent.body);
        let mut pcur = Cursor::from_start(&parent);
        let (kind, spawned) = pcur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "spawn_sub_workflows", "{}", spawned.body);
        let ch = spawned.body["decision"]["body"]["children"][0].clone();
        (pcur, ch)
    };
    let cancels = || {
        cell.hits()
            .into_iter()
            .filter(|h| h.path == PATH_CANCEL)
            .collect::<Vec<_>>()
    };

    // Another seat: refused before the cell is asked.
    let (mut pcur, ch) = spawn().await;
    let token = ch["child_run_token"].clone();
    let before = cancels().len();
    let stolen = cancel(&other, &token).await;
    assert_eq!(stolen.status, StatusCode::FORBIDDEN, "{}", stolen.body);
    assert_eq!(cancels().len(), before);
    // The cell's owner check (404) reaches the client as 404.
    cell.fail_next_with(404);
    let missing = cancel(&owner, &token).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.body);

    // The owner cancels the child: forwarded with the child's run id and
    // instance, and the child ends halted (cancelled).
    let done = cancel(&owner, &token).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "halt");
    assert_eq!(done.body["decision"]["body"]["code"], "cancelled");
    let hit = cancels().pop().expect("cancel forwarded");
    assert_eq!(hit.body["run_id"], ch["child_run_id"]);
    assert_eq!(hit.body["caller"]["seat_id"], "seat-owner");
    assert!(hit.body["elsa_instance_id"]
        .as_str()
        .is_some_and(|i| i.starts_with("elsa-")));
    assert!(!String::from_utf8_lossy(&done.raw).contains("elsa-"));
    // Repeat with the same (stale) token: the final directive again.
    let again = cancel(&owner, &token).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.body["decision"]["body"]["code"], "cancelled");
    // The terminal token Brain returned: already finished.
    let terminal = cancel(&owner, &done.body["run_token"]).await;
    assert_eq!(terminal.status, StatusCode::CONFLICT, "{}", terminal.body);
    assert_eq!(terminal.body["code"], "instance_finished");
    // The cancelled child cannot advance any more: a receipt gets its recorded
    // cancelled ending without moving the run.
    let stage = ch["directive"]["stage_id"].as_str().expect("stage");
    let seq = ch["directive"]["step_seq"].as_u64().expect("seq");
    let stuck = owner
        .next(&token, seq, stage, receipt(&["test_report"]))
        .await;
    assert_eq!(stuck.status, StatusCode::OK, "{}", stuck.body);
    assert_eq!(stuck.raw, done.raw);
    // Fan-in with the halted proof: the parent escalates, it does not hang.
    let mut fan_in = receipt(&[]);
    fan_in["child_summaries"] = json!([{
        "child_run_id": ch["child_run_id"],
        "outcome": "halted",
        "completion_proof": done.body["run_token"],
    }]);
    let (kind, escalated) = pcur.step(&owner, fan_in).await;
    assert_eq!(kind, "escalate", "{}", escalated.body);
    assert_eq!(
        escalated.body["decision"]["body"]["reason_code"],
        "child_not_completed"
    );

    // A child that already completed through a receipt: a cancel with the
    // token before it gets the record that receipt claimed, the very same
    // answer and proof, and seals no second one.
    let (_, ch) = spawn().await;
    let mut ccur = Cursor {
        run_token: ch["child_run_token"].clone(),
        step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
        stage: ch["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    let (kind, completed) = ccur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete");
    let late = cancel(&owner, &ch["child_run_token"]).await;
    assert_eq!(late.status, StatusCode::OK, "{}", late.body);
    assert!(
        late.raw == completed.raw,
        "{} {}",
        late.body,
        completed.body
    );

    // Cancelling the parent halts its children; a later child cancel says so.
    let (pcur, ch) = spawn().await;
    let parent = cancel(&owner, &pcur.run_token).await;
    assert_eq!(parent.status, StatusCode::OK, "{}", parent.body);
    assert_eq!(parent.body["decision"]["body"]["code"], "cancelled");
    let child = cancel(&owner, &ch["child_run_token"]).await;
    assert_eq!(child.status, StatusCode::OK, "{}", child.body);
    assert_eq!(child.body["decision"]["kind"], "halt");
    assert_eq!(child.body["decision"]["body"]["code"], "cancelled");

    // Endings only a receipt or an answer can produce: the run is
    // finished, and no proof is sealed from the token sent.
    let escalation = EscalationDirective {
        stage_id: "red".into(),
        reason_code: "needs_human".into(),
        message: "stuck".into(),
    };
    let escalation = InternalCellDecision::Escalate(escalation);
    for (decision, kind, field) in [
        (InternalCellDecision::Complete(None), "complete", None),
        (
            InternalCellDecision::NotDelivered(None),
            "complete",
            Some(("outcome", json!("not_delivered"))),
        ),
        (
            escalation,
            "escalate",
            Some(("reason_code", json!("needs_human"))),
        ),
        (
            InternalCellDecision::Halt(HaltReason {
                code: HaltCode::StepBudgetExhausted,
                message: "budget".into(),
                reason_code: None,
                open_actions: Vec::new(),
            }),
            "halt",
            Some(("code", json!("step_budget_exhausted"))),
        ),
    ] {
        let (_, ch) = spawn().await;
        cell.cancel_next_with(decision);
        let r = cancel(&owner, &ch["child_run_token"]).await;
        assert_eq!(
            r.status,
            StatusCode::CONFLICT,
            "{kind} {field:?}: {}",
            r.body
        );
        assert_eq!(r.body["code"], "instance_finished", "{}", r.body);
        assert!(r.body.get("run_token").is_none(), "{}", r.body);
    }
    // The cell's own endings pass through, with their one proof.
    for (code, wire) in [
        (HaltCode::WaitExpired, "wait_expired"),
        (HaltCode::RunExpired, "run_expired"),
    ] {
        let (_, ch) = spawn().await;
        cell.cancel_next_with(InternalCellDecision::Halt(HaltReason {
            code,
            message: "ended by the cell".into(),
            reason_code: None,
            open_actions: Vec::new(),
        }));
        let r = cancel(&owner, &ch["child_run_token"]).await;
        assert_eq!(r.status, StatusCode::OK, "{wire}: {}", r.body);
        assert_eq!(r.body["decision"]["kind"], "halt", "{}", r.body);
        assert_eq!(r.body["decision"]["body"]["code"], wire, "{}", r.body);
        assert!(r.body["run_token"].is_string(), "{}", r.body);
    }
    // A non-terminal answer is refused as an upstream error.
    let (_, ch) = spawn().await;
    cell.cancel_next_with(execute("red"));
    let bad = cancel(&owner, &ch["child_run_token"]).await;
    assert_eq!(bad.status, StatusCode::BAD_GATEWAY, "{}", bad.body);
}

async fn cancel(c: &Client<'_>, token: &Value) -> Resp {
    c.post("/v1/workflows/cancel", json!({"run_token": token}))
        .await
}

#[tokio::test]
async fn elsa_work_until_done_no_deadline_budget_rejection_and_unknown_instance() {
    use tamma_brain_protocol::{
        internal::{InternalAwaitHuman, InternalCellDecision},
        HaltCode, HaltReason, HumanWaitKind, WaitOption,
    };

    let t = topology(&["d-1"], &["s-1"]).await;
    let cell = &t.desktop[0];
    let mut owner = t.h.client("tenant-wud", "seat-1").await;

    // 1. Run past 24h run_ttl_ms via steady steps — no gateway RunExpired halt
    //    and every step gets a fresh step_ttl_ms token.
    let s = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    let mut cur = Cursor::from_start(&s);
    for _ in 0..30 {
        // 50 min per step (< 60 min step_ttl_ms) -> > 25 hours total run time.
        t.h.advance(50 * 60_000);
        owner = owner.refreshed();
        cell.next_step_with(InternalCellDecision::Execute(
            tamma_brain_protocol::internal::InternalStep {
                stage_id: "plan".into(),
                role: tamma_brain_protocol::Role::Planner,
                recommended_tier: tamma_brain_protocol::ModelTier::Balanced,
                brief: "keep working".into(),
                acceptance_checks: vec![],
                exact_calls: vec![],
                max_retries: 0,
                output_schema: None,
                review_vote: None,
                labels: None,
                reads_stages: None,
                extras: Default::default(),
            },
        ));
        let (k, r) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(k, "execute", "{}", r.body);
    }

    // 2. All #641 `await_human` escalation reason codes + `expires_at_ms == 0`
    //    pass through cleanly and stay answerable past 72h.
    for reason in [
        "retries_exhausted",
        "step_failed",
        "blocked",
        "action_needs_approval",
        "evidence_missing",
        "fix_masks_symptom",
        "fix_rejected",
        "needs_debug",
    ] {
        cell.next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
            purpose: None,
            assumptions: None,
            wait_id: format!("wait-{reason}"),
            stage_id: "plan".into(),
            kind: HumanWaitKind::Escalation,
            reason_code: Some(reason.into()),
            question: format!("Paused for {reason}"),
            options: vec![
                WaitOption {
                    id: "retry".into(),
                    label: "Retry".into(),
                    orchestrator: false,
                    approves: false,
                    action_key: None,
                },
                WaitOption {
                    id: "abort".into(),
                    label: "Cancel".into(),
                    orchestrator: false,
                    approves: false,
                    action_key: None,
                },
            ],
            questions: None,
            action_key: None,
            assumed: None,
            assumption_reason: None,
            expires_at_ms: Some(0),
            binds: None,
            question_fill: None,
            questions_from: None,
            reads_stages: None,
            answer_stays_local: None,
            measured_failure: None,
        }));
        let (k, r) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(k, "await_human", "{reason}: {}", r.body);
        assert_eq!(r.body["decision"]["body"]["reason_code"], reason);
        assert_eq!(
            r.body["decision"]["body"]["expires_at_ms"], 0,
            "{reason} must pass expires_at_ms=0 through as no deadline"
        );
        // Wait 72 hours and still answer cleanly!
        t.h.advance(72 * 3_600_000);
        owner = owner.refreshed();
        let resumed = owner
            .post(
                "/v1/workflows/respond",
                json!({
                    "run_token": cur.run_token,
                    "wait_id": format!("wait-{reason}"),
                    "choice": "retry",
                    "answered_by": "user",
                }),
            )
            .await;
        assert_eq!(resumed.status, StatusCode::OK, "{reason}: {}", resumed.body);
        assert_eq!(cur.apply(&resumed), "execute");
    }

    // 3. Legitimate upstream terminals (including v1 step caps and child-run
    //    halts, as well as an older cell returning a budget halt after
    //    consuming its bookmark) pass through cleanly with terminal tokens —
    //    never turned into 502.
    for (proto, code, expected_code) in [
        ("v1", HaltCode::StepBudgetExhausted, "step_budget_exhausted"),
        ("v1", HaltCode::RunExpired, "run_expired"),
        ("v1", HaltCode::WaitExpired, "run_expired"),
        ("v2", HaltCode::StepBudgetExhausted, "step_budget_exhausted"),
    ] {
        let s2 = owner
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": proto}),
            )
            .await;
        let c2 = Cursor::from_start(&s2);
        cell.next_step_with(InternalCellDecision::Halt(HaltReason {
            code,
            message: "budget".into(),
            reason_code: None,
            open_actions: Vec::new(),
        }));
        let r = owner
            .next(&c2.run_token, c2.step_seq, &c2.stage, receipt(&["plan"]))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{proto} {code:?}: {}", r.body);
        assert_eq!(r.body["decision"]["kind"], "halt");
        assert_eq!(r.body["decision"]["body"]["code"], expected_code);
        assert!(r.body["run_token"].is_string());
    }

    // 4. Elsa `steps_executed` tracks past `u16::MAX` (via v4 token encoding),
    //    and `step_seq == u32::MAX` rejects BEFORE calling the upstream cell.
    let s_big = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(s_big.status, StatusCode::OK, "{}", s_big.body);
    let mut big_claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(s_big.body["run_token"].as_str().expect("tok"))
            .expect("open");
    big_claims.total_steps = 70_000;
    let big_tok = json!(t
        .h
        .state
        .engine
        .tokens()
        .seal(&big_claims)
        .expect("seal v4"));
    cell.next_step_with(InternalCellDecision::Complete(None));
    let completed_big = owner
        .next(
            &big_tok,
            u64::from(big_claims.step_seq),
            "plan",
            receipt(&["plan"]),
        )
        .await;
    assert_eq!(
        completed_big.status,
        StatusCode::OK,
        "{}",
        completed_big.body
    );
    assert_eq!(completed_big.body["decision"]["kind"], "complete");
    assert_eq!(
        completed_big.body["decision"]["body"]["steps_executed"],
        70_001
    );

    let s_ovf = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let mut ovf_claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(s_ovf.body["run_token"].as_str().expect("tok"))
            .expect("open");
    ovf_claims.step_seq = u32::MAX;
    let ovf_tok = json!(t
        .h
        .state
        .engine
        .tokens()
        .seal(&ovf_claims)
        .expect("seal ovf"));
    let hits_before_ovf = cell.hit_count();
    let ovf_next = owner
        .next(&ovf_tok, u64::from(u32::MAX), "plan", receipt(&["plan"]))
        .await;
    assert_eq!(ovf_next.status, StatusCode::CONFLICT, "{}", ovf_next.body);
    let ovf_resp = owner
        .post(
            "/v1/workflows/respond",
            json!({"run_token": ovf_tok, "resume_state": "suspended"}),
        )
        .await;
    assert_eq!(ovf_resp.status, StatusCode::CONFLICT, "{}", ovf_resp.body);
    let ovf_cancel = owner
        .post("/v1/workflows/cancel", json!({"run_token": ovf_tok}))
        .await;
    assert_eq!(
        ovf_cancel.status,
        StatusCode::CONFLICT,
        "{}",
        ovf_cancel.body
    );
    assert_eq!(
        cell.hit_count(),
        hits_before_ovf,
        "step_seq overflow must be rejected BEFORE mutating or calling the upstream cell"
    );

    // 5. Retention-pruned / missing instance (`{"error":"unknown_instance"}`)
    //    returns HTTP 404 `unknown_instance`, distinct from `404 not_found`
    //    for an unknown workflow.
    let s3 = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let c3 = Cursor::from_start(&s3);
    cell.prune_instances();
    for r in [
        owner
            .next(&c3.run_token, c3.step_seq, &c3.stage, receipt(&["plan"]))
            .await,
        owner
            .post(
                "/v1/workflows/respond",
                json!({"run_token": c3.run_token, "resume_state": "suspended"}),
            )
            .await,
        owner
            .post("/v1/workflows/events", json!({"run_token": c3.run_token}))
            .await,
        owner
            .post("/v1/workflows/cancel", json!({"run_token": c3.run_token}))
            .await,
    ] {
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
        assert_eq!(r.body["code"], "unknown_instance", "{}", r.body);
    }
    let unknown_wf = owner.start("unknown-workflow").await;
    assert_eq!(unknown_wf.status, StatusCode::NOT_FOUND);
    assert_eq!(unknown_wf.body["code"], "not_found");
}

// ---------------------------------------------------------------------------
// Seat erase (account deletion)
// ---------------------------------------------------------------------------

const ERASE: &str = "/v1/seats/erase";

async fn erase(h: &Harness, tenant: &str, seat: &str) -> Resp {
    h.admin(
        Method::POST,
        ERASE,
        Some(json!({"tenant_id": tenant, "seat_id": seat})),
    )
    .await
}

/// `SeatErased` audit events, waiting for the write-behind flush.
async fn erased_events(h: &Harness, want: usize) -> Vec<tamma_brain_core::store::AuditEvent> {
    let mut found = Vec::new();
    for _ in 0..40 {
        found = h
            .audit
            .events()
            .into_iter()
            .filter(|e| e.kind == tamma_brain_core::store::AuditKind::SeatErased)
            .collect();
        if found.len() >= want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    found
}

fn metrics_has(raw: &[u8], line: &str) -> bool {
    String::from_utf8_lossy(raw).lines().any(|l| l == line)
}

#[tokio::test]
async fn seat_erase_deletes_the_seats_runs_on_every_cell_of_both_pools() {
    let t = topology(&["desktop-cell-1", "desktop-cell-2"], &["saas-cell-1"]).await;
    let d = t.h.client_on("tenant-e", "seat-1", CellPool::Desktop).await;
    let s = d.on_surface(CellPool::Saas);
    let neighbour = t.h.client_on("tenant-e", "seat-2", CellPool::Desktop).await;

    // A fan-out run (root + two children) and a plain run on Desktop, one on SaaS.
    let fan = d.start("fanout-review").await;
    assert_eq!(fan.status, StatusCode::OK, "{}", fan.body);
    let (kind, _) = Cursor::from_start(&fan).step(&d, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows");
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(s.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(
        neighbour.start("single-issue-cycle").await.status,
        StatusCode::OK
    );
    let mine = |cells: &[MockCell]| -> usize {
        cells
            .iter()
            .map(|m| m.instances_of("tenant-e", "seat-1"))
            .sum()
    };
    assert_eq!(mine(&t.desktop), 4, "root + 2 children + plain run");
    assert_eq!(mine(&t.saas), 1);
    let cells = &t.h.state.cells;
    assert!(cells.pinned_cell(CellPool::Desktop, "tenant-e").is_some());
    assert!(cells.pinned_cell(CellPool::Saas, "tenant-e").is_some());

    let r = erase(&t.h, "tenant-e", "seat-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["erased"], true);

    // Every cell of both pools got one signed erase for this seat, even a
    // cell the tenant was never pinned to.
    for m in t.desktop.iter().chain(t.saas.iter()) {
        let hits = m.hits_on(PATH_ERASE_SEAT);
        assert_eq!(hits.len(), 1, "{}", m.cell_id);
        assert_eq!(hits[0].tenant_id, "tenant-e");
        assert_eq!(hits[0].body["caller"]["seat_id"], "seat-1");
        assert_eq!(hits[0].body["caller"]["pool"], m.pool.as_str());
        assert_eq!(m.rejected(), 0, "{}: signed with its pool's key", m.cell_id);
    }
    assert_eq!(mine(&t.desktop) + mine(&t.saas), 0);
    // Another seat of the same tenant keeps its run.
    let theirs: usize = t
        .desktop
        .iter()
        .map(|m| m.instances_of("tenant-e", "seat-2"))
        .sum();
    assert_eq!(theirs, 1);
    // The tenant's pins are gone.
    assert_eq!(cells.pinned_cell(CellPool::Desktop, "tenant-e"), None);
    assert_eq!(cells.pinned_cell(CellPool::Saas, "tenant-e"), None);

    // The erasure event names nobody.
    let events = erased_events(&t.h, 1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        (events[0].tenant_id.as_str(), events[0].seat_id.as_str()),
        ("", "")
    );
    assert_eq!(events[0].detail, "seat_erased");

    // Repeating is a success.
    let again = erase(&t.h, "tenant-e", "seat-1").await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
}

#[tokio::test]
async fn seat_erase_retries_seat_busy_then_succeeds() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let d = t.h.client_on("tenant-b", "seat-1", CellPool::Desktop).await;
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);
    t.desktop[0].busy_next(2);

    let r = erase(&t.h, "tenant-b", "seat-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        t.desktop[0].hits_on(PATH_ERASE_SEAT).len(),
        3,
        "busy, busy, done"
    );
    assert_eq!(t.saas[0].hits_on(PATH_ERASE_SEAT).len(), 1);
    assert_eq!(t.desktop[0].instances_of("tenant-b", "seat-1"), 0);
    assert_eq!(erased_events(&t.h, 1).await.len(), 1);
}

#[tokio::test]
async fn seat_erase_fails_closed_when_a_cell_stays_busy() {
    let t = topology(&["desktop-cell-1"], &[]).await;
    let d = t.h.client_on("tenant-b", "seat-1", CellPool::Desktop).await;
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);
    t.desktop[0].busy_next(100);

    let r = erase(&t.h, "tenant-b", "seat-1").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_ne!(r.body["erased"], true);
    // Bounded: exactly `max_attempts` calls.
    assert_eq!(t.desktop[0].hits_on(PATH_ERASE_SEAT).len(), 4);
}

#[tokio::test]
async fn seat_erase_with_one_cell_down_reports_failure() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let d = t.h.client_on("tenant-c", "seat-1", CellPool::Desktop).await;
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);
    // A second Desktop cell that is registered but not answering (a closed
    // port), marked offline: its data still exists, so it must confirm too.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        format!("http://{}", l.local_addr().expect("addr"))
    };
    t.h.state
        .cells
        .register_cell(&AdminRegisterCellRequest {
            cell_id: "desktop-cell-down".into(),
            pool: CellPool::Desktop,
            base_url: dead,
            region: "test-1".into(),
            weight: 100,
            max_tenants: 0,
        })
        .expect("register");
    t.h.state
        .cells
        .set_offline("desktop-cell-down")
        .expect("offline");

    let r = erase(&t.h, "tenant-c", "seat-1").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_ne!(r.body["erased"], true);
    // The reachable cells were still erased; the job is retried as a whole.
    assert_eq!(t.desktop[0].instances_of("tenant-c", "seat-1"), 0);
    assert_eq!(t.saas[0].hits_on(PATH_ERASE_SEAT).len(), 1);
    // Not reported erased: no erasure event, not counted, failure counted.
    assert!(erased_events(&t.h, 1).await.is_empty());
    let m = t.h.get("/v1/metrics").await.raw;
    assert!(metrics_has(&m, "tamma_brain_seats_erased_total 0"));
    assert!(metrics_has(&m, "tamma_brain_seat_erases_failed_total 1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seat_erase_deletes_the_tenant_pins_in_redis() {
    use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};
    let m = MockRedis::start().expect("mock redis");
    let cfg = RedisConfig::new(m.url())
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    let stores = RedisStores::connect(&cfg, StoreSettings::default()).expect("redis");
    let cells = Arc::new(CellDirectory::new(stores.pins.clone()));
    let t = topology_on(
        &["desktop-cell-1"],
        &["saas-cell-1"],
        None,
        cells,
        Some(stores),
    )
    .await;
    let d = t.h.client_on("tenant-r", "seat-1", CellPool::Desktop).await;
    let other = t.h.client_on("tenant-o", "seat-1", CellPool::Desktop).await;
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);
    assert_eq!(
        d.on_surface(CellPool::Saas)
            .start("single-issue-cycle")
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        other.start("single-issue-cycle").await.status,
        StatusCode::OK
    );
    let pin_keys = |tenant: &str| -> Vec<String> {
        m.key_names()
            .into_iter()
            .filter(|k| k.contains(":pin:") && k.ends_with(&format!(":{tenant}")))
            .collect()
    };
    assert_eq!(pin_keys("tenant-r").len(), 2, "{:?}", m.key_names());

    let r = erase(&t.h, "tenant-r", "seat-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    assert!(pin_keys("tenant-r").is_empty(), "{:?}", m.key_names());
    assert_eq!(
        pin_keys("tenant-o").len(),
        1,
        "another tenant keeps its pin"
    );
    // The per-cell tenant counts moved with the pins.
    let pins = &t.h.state.cells;
    assert_eq!(
        pins.pinned_cell(CellPool::Desktop, "tenant-o").as_deref(),
        Some("desktop-cell-1")
    );
    // Device keys of the seat are tombstoned, not live.
    assert!(m
        .key_names()
        .iter()
        .all(|k| !(k.contains("tenant-r/seat-1") && k.ends_with(":active"))));
}

#[tokio::test]
async fn seat_erase_without_a_pools_key_fails_closed_but_erases_the_other_pool() {
    let t = topology_keys(
        &["desktop-cell-1"],
        &["saas-cell-1"],
        None,
        Arc::new(CellDirectory::default()),
        None,
        false,
    )
    .await;
    let d = t.h.client_on("tenant-k", "seat-1", CellPool::Desktop).await;
    assert_eq!(d.start("single-issue-cycle").await.status, StatusCode::OK);

    let r = erase(&t.h, "tenant-k", "seat-1").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(t.desktop[0].instances_of("tenant-k", "seat-1"), 0);
    assert!(t.saas[0].hits_on(PATH_ERASE_SEAT).is_empty());
    assert!(erased_events(&t.h, 1).await.is_empty());
}

#[tokio::test]
async fn seat_erase_reads_the_shared_registry_first() {
    use tamma_brain_core::cells::{InMemoryCellRegistryStore, InMemoryTenantCellStore};
    let registry = Arc::new(InMemoryCellRegistryStore::new());
    let pins = Arc::new(InMemoryTenantCellStore::new());
    let this = Arc::new(CellDirectory::with_registry(pins.clone(), registry.clone()));
    let other = CellDirectory::with_registry(pins, registry);
    let t = topology_on(&["desktop-cell-1"], &[], None, this, None).await;
    // Another replica registers a cell; this replica has not synced yet.
    let fresh = MockCell::spawn("desktop-cell-new", CellPool::Desktop, &t.desktop_material);
    fresh.set_clock(t.h.clock());
    other
        .register_cell(&fresh.registration())
        .expect("register on the other replica");
    assert!(
        t.h.state.cells.get("desktop-cell-new").is_none(),
        "stale snapshot"
    );

    let r = erase(&t.h, "tenant-s", "seat-1").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(fresh.hits_on(PATH_ERASE_SEAT).len(), 1);
}

/// TAM-113 / TAM-114 (Tamma #732, #737, #739): `capabilities` on start,
/// `review_issues` and `acceptance` on the receipt, and `acceptance` on
/// `run.finished` pass through the gateway unchanged. A client that sends
/// none of them still works, and nothing extra reaches the cell.
#[tokio::test]
async fn desktop_fields_pass_through_to_the_cell_and_back() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-p", "seat-owner", CellPool::Desktop)
            .await;
    let last = |path: &str| {
        t.desktop[0]
            .hits_on(path)
            .pop()
            .unwrap_or_else(|| panic!("{path} forwarded"))
    };
    let finished = |r: &Resp| -> Value {
        r.body["events"]
            .as_array()
            .expect("events")
            .iter()
            .find(|e| e["kind"] == "run.finished")
            .cloned()
            .unwrap_or_else(|| panic!("run.finished in {}", r.body))
    };

    // New client: every field reaches the cell as sent.
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "acceptance-cycle", "issue": issue(),
                "protocol_version": "v2", "capabilities": ["acceptance"]}),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(
        last(PATH_START).body["capabilities"],
        json!(["acceptance", "optional_max_turns"])
    );
    let mut cur = Cursor::from_start(&started);
    let issues = json!([
        {"id": "sec-1", "severity": "high", "category": "security"},
        {"id": "perf_2", "severity": "low", "category": "performance"}
    ]);
    let acceptance = json!({"criteria": 3, "met": 2, "unmet": 0, "untested": 1});
    let mut r = receipt(&["review"]);
    r["review_issues"] = issues.clone();
    r["acceptance"] = acceptance.clone();
    let (kind, done) = cur.step(&owner, r).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let fwd = last(PATH_NEXT_STEP);
    assert_eq!(fwd.body["receipt"]["review_issues"], issues);
    assert_eq!(fwd.body["receipt"]["acceptance"], acceptance);
    let events = owner
        .post("/v1/workflows/events", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(events.status, StatusCode::OK, "{}", events.body);
    assert_eq!(finished(&events)["acceptance"], "judged");

    // A client without acceptance: none of the fields; the run still
    // completes, and the cell sees no empty placeholders.
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "acceptance-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(
        last(PATH_START).body["capabilities"],
        json!(["optional_max_turns"])
    );
    let mut cur = Cursor::from_start(&started);
    let (kind, done) = cur.step(&owner, receipt(&["review"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let fwd = last(PATH_NEXT_STEP);
    assert!(
        fwd.body["receipt"].get("review_issues").is_none(),
        "{}",
        fwd.body
    );
    assert!(
        fwd.body["receipt"].get("acceptance").is_none(),
        "{}",
        fwd.body
    );
    let events = owner
        .post("/v1/workflows/events", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(finished(&events)["acceptance"], "not_judged");

    // Over the cell's review_issues limits: refused before any cell traffic.
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "acceptance-cycle", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let cur = Cursor::from_start(&started);
    let hits = t.desktop[0].hit_count();
    let too_many: Vec<Value> = (0..33)
        .map(|i| json!({"id": format!("i{i}"), "severity": "low", "category": "style"}))
        .collect();
    let long = json!([{"id": "a", "severity": "x".repeat(33), "category": "style"}]);
    for bad in [json!(too_many), long] {
        let mut r = receipt(&["review"]);
        r["review_issues"] = bad;
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    }
    // Too many capabilities: refused at start.
    let caps: Vec<String> = (0..=tamma_brain_protocol::limits::MAX_CAPABILITIES)
        .map(|i| format!("c{i}"))
        .collect();
    let resp = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "acceptance-cycle", "issue": issue(),
                "protocol_version": "v2", "capabilities": caps}),
        )
        .await;
    assert_eq!(resp.status, StatusCode::BAD_REQUEST, "{}", resp.body);
    assert_eq!(t.desktop[0].hit_count(), hits);
}

/// The gateway takes up to `MAX_CAPABILITIES` (64) capability header
/// lines and refuses the 65th with `400` before any cell traffic. Made-up
/// names are dropped, so only the line count refuses them.
#[tokio::test]
async fn sixty_four_capability_header_lines_start_and_sixty_five_are_refused() {
    use tamma_brain_protocol::limits::{MAX_CAPABILITIES, MAX_CAPABILITY_CHARS};
    assert_eq!(MAX_CAPABILITIES, 64);
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-caplines", "seat-caplines", CellPool::Desktop)
            .await;
    let made_up: Vec<String> = (0..MAX_CAPABILITIES)
        .map(|i| {
            format!(
                "made_up_{i:0>w$}",
                w = MAX_CAPABILITY_CHARS - "made_up_".len()
            )
        })
        .collect();
    // `optional_max_turns` on a line of its own, then `extra` made-up lines.
    let start = |extra: usize| {
        let mut headers = vec![
            ("x-tamma-protocol-version", "v2"),
            ("x-tamma-client-capabilities", "optional_max_turns"),
        ];
        headers.extend(
            made_up[..extra]
                .iter()
                .map(|c| ("x-tamma-client-capabilities", c.as_str())),
        );
        let owner = &owner;
        async move {
            owner
                .post_with_headers(
                    "/v1/workflows/start",
                    json!({"workflow_id": "single-issue-cycle", "issue": issue()}),
                    &headers,
                )
                .await
        }
    };

    let hits_before = t.desktop[0].hit_count();
    let over = start(MAX_CAPABILITIES).await;
    assert_eq!(over.status, StatusCode::BAD_REQUEST, "{}", over.body);
    assert!(
        over.body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("too many capability headers"),
        "{}",
        over.body
    );
    assert_eq!(t.desktop[0].hit_count(), hits_before, "no cell traffic");

    let at = start(MAX_CAPABILITIES - 1).await;
    assert_eq!(at.status, StatusCode::OK, "{}", at.body);
}

#[tokio::test]
async fn elsa_clients_without_optional_max_turns_are_told_to_update() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-opt", "seat-opt", CellPool::Desktop)
            .await;

    // 1) A client older than Tamma Desktop 0.1.67 (no `optional_max_turns`):
    //    told to update before any cell traffic; no limit is filled in.
    let hits_before_old = t.desktop[0].hit_count();
    let old_start = owner
        .post_as_old_client(
            "/v1/workflows/start",
            json!({
                "workflow_id": "single-issue-cycle",
                "issue": issue(),
                "protocol_version": "v2",
                "capabilities": ["file_issue"],
            }),
        )
        .await;
    assert_eq!(old_start.status.as_u16(), 426, "{}", old_start.body);
    assert_eq!(old_start.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    assert_eq!(t.desktop[0].hit_count(), hits_before_old);

    // 1b) Capability header: tokens the gateway does not negotiate over the header (unknown,
    //     overlong, or body-only like `file_issue` / `acceptance`) are ignored, never 400, and
    //     never forwarded to the cell. Ignored, they leave an old client, told to update.
    for (hdr, omits) in [
        ("unknown_capability_far_over_limit_of_32_characters", false),
        ("file_issue", false),
        ("acceptance", false),
        ("some_future_capability", false),
        ("optional_max_turns,acceptance", true),
    ] {
        let hits_before = t.desktop[0].hits_on(PATH_START).len();
        let r = owner
            .post_with_headers(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "single-issue-cycle",
                    "issue": issue(),
                }),
                &[
                    ("x-tamma-protocol-version", "v2"),
                    ("x-tamma-client-capabilities", hdr),
                ],
            )
            .await;
        if !omits {
            assert_eq!(
                r.status.as_u16(),
                426,
                "header capability `{hdr}` must be ignored: {}",
                r.body
            );
            assert_eq!(t.desktop[0].hits_on(PATH_START).len(), hits_before);
            continue;
        }
        assert_eq!(r.status, StatusCode::OK, "`{hdr}`: {}", r.body);
        assert!(
            r.body["directive"]["exact_calls"][0]
                .get("max_turns")
                .is_none(),
            "`{hdr}`: {}",
            r.body
        );
        let starts = t.desktop[0].hits_on(PATH_START);
        assert_eq!(starts.len(), hits_before + 1);
        let forwarded = starts.last().expect("start hit").body.to_string();
        for never in [
            "acceptance",
            "file_issue",
            "some_future_capability",
            "unknown_capability",
        ] {
            assert!(
                !forwarded.contains(never),
                "`{never}` from the header must not reach the cell: {forwarded}"
            );
        }
    }
    // Repeated headers share one token budget: more known tokens across
    // headers than `MAX_CAPABILITIES` still 400.
    let hits_before_bad = t.desktop[0].hit_count();
    let half_over = tamma_brain_protocol::limits::MAX_CAPABILITIES / 2 + 1;
    let over_half = vec!["optional_max_turns"; half_over].join(",");
    let repeated_over_cap = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({
                "workflow_id": "single-issue-cycle",
                "issue": issue(),
            }),
            &[
                ("x-tamma-protocol-version", "v2"),
                ("x-tamma-client-capabilities", over_half.as_str()),
                ("x-tamma-client-capabilities", over_half.as_str()),
            ],
        )
        .await;
    assert_eq!(
        repeated_over_cap.status,
        StatusCode::BAD_REQUEST,
        "repeated capability headers exceeding total token cap must return 400: {}",
        repeated_over_cap.body
    );
    assert_eq!(
        t.desktop[0].hit_count(),
        hits_before_bad,
        "rejected capability headers must never reach any Elsa cell"
    );

    // 2) New Desktop client on plain v1 start (no `protocol_version` and no `capabilities` in body,
    //    advertising `optional_max_turns` via `x-tamma-client-capabilities` header, exactly as
    //    plain `run_start` / `run_from_chat` do): gateway omits `max_turns` on both `start` and
    //    `next_step`.
    let new_v1_start = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({
                "workflow_id": "single-issue-cycle",
                "issue": issue(),
            }),
            &[
                ("x-tamma-protocol-version", "v2"),
                ("x-tamma-client-capabilities", "optional_max_turns"),
            ],
        )
        .await;
    assert_eq!(new_v1_start.status, StatusCode::OK, "{}", new_v1_start.body);
    assert!(
        new_v1_start.body["directive"]["exact_calls"][0]
            .get("max_turns")
            .is_none(),
        "plain header-advertised new client must receive omitted max_turns: {}",
        new_v1_start.body
    );
    let mut new_v1_cur = Cursor::from_start(&new_v1_start);
    let (kind, next_v1) = new_v1_cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next_v1.body);
    assert!(
        next_v1.body["decision"]["body"]["exact_calls"][0]
            .get("max_turns")
            .is_none(),
        "plain header-advertised new client next_step must omit max_turns: {}",
        next_v1.body
    );

    // 3) New Desktop client on v2 (declares `optional_max_turns`): gateway omits `max_turns` on both
    //    `start` and `next_step` (never silently re-imposing a turn limit).
    let new_start = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "single-issue-cycle",
                "issue": issue(),
                "protocol_version": "v2",
                "capabilities": ["file_issue", "optional_max_turns"],
            }),
        )
        .await;
    assert_eq!(new_start.status, StatusCode::OK, "{}", new_start.body);
    let new_calls = new_start.body["directive"]["exact_calls"]
        .as_array()
        .expect("exact_calls");
    assert!(
        new_calls[0].get("max_turns").is_none(),
        "new client must receive omitted max_turns: {}",
        new_start.body
    );
    let mut new_cur = Cursor::from_start(&new_start);
    let (kind, next) = new_cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next.body);
    assert!(
        next.body["decision"]["body"]["exact_calls"][0]
            .get("max_turns")
            .is_none(),
        "new client next_step must omit max_turns: {}",
        next.body
    );
}

/// A run an older client started (its token says no `optional_max_turns`)
/// is not moved on: refused before any replay or cell traffic. It can still
/// be read and cancelled.
#[tokio::test]
async fn elsa_run_from_an_old_client_is_refused_but_can_be_cancelled() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-old", "seat-old", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let codec = t.h.state.engine.tokens();
    let token = start.body["run_token"].as_str().expect("token");
    let mut claims = codec.open(token, t.h.now()).expect("open");
    assert!(claims.optional_max_turns);
    claims.optional_max_turns = false;
    let old = codec.seal(&claims).expect("seal");
    let hits = t.desktop[0].hit_count();
    let step_seq = start.body["directive"]["step_seq"].as_u64().expect("seq");
    let stage = start.body["directive"]["stage_id"].as_str().expect("stage");
    let next = owner
        .next(&json!(old), step_seq, stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status.as_u16(), 426, "{}", next.body);
    assert_eq!(next.body["code"], "PROTOCOL.UPDATE_REQUIRED");
    assert_eq!(t.desktop[0].hit_count(), hits, "no cell traffic");
    let cancel = owner
        .post("/v1/workflows/cancel", json!({"run_token": old}))
        .await;
    assert_eq!(cancel.status, StatusCode::OK, "{}", cancel.body);
}

/// The start refusal comes before the replay cache, and a capability in the
/// body alone is enough.
#[tokio::test]
async fn elsa_old_client_start_is_refused_before_any_replay() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-old", "seat-replay", CellPool::Desktop)
            .await;
    let body = json!({"workflow_id": "single-issue-cycle", "issue": issue(),
        "protocol_version": "v2", "client_request_id": "cid-old",
        "capabilities": ["optional_max_turns"]});
    let first = owner
        .post_as_old_client("/v1/workflows/start", body.clone())
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let hits = t.desktop[0].hit_count();
    let mut old = body;
    old.as_object_mut().expect("object").remove("capabilities");
    let again = owner.post_as_old_client("/v1/workflows/start", old).await;
    assert_eq!(again.status.as_u16(), 426, "{}", again.body);
    assert_eq!(t.desktop[0].hit_count(), hits);
}

fn step_with_turns(max_turns: Option<u16>) -> tamma_brain_protocol::internal::InternalCellDecision {
    tamma_brain_protocol::internal::InternalCellDecision::Execute(
        tamma_brain_protocol::internal::InternalStep {
            stage_id: "implement".into(),
            role: tamma_brain_protocol::Role::Implementer,
            recommended_tier: tamma_brain_protocol::ModelTier::Balanced,
            brief: "implement".into(),
            acceptance_checks: vec![],
            exact_calls: vec![tamma_brain_protocol::ExactCall::ProviderTurn {
                role: tamma_brain_protocol::Role::Implementer,
                tier: tamma_brain_protocol::ModelTier::Balanced,
                allowed_tools: vec!["read".into()],
                max_turns,
                timeout_ms: None,
                skill: None,
            }],
            max_retries: 1,
            output_schema: None,
            review_vote: None,
            labels: None,
            reads_stages: None,
            extras: Default::default(),
        },
    )
}

/// A cell's `reads_stages` reaches the client as sent; a list out of bounds
/// (too long, the stage itself, a duplicate, not an id) is the cell's error.
#[tokio::test]
async fn elsa_cell_reads_stages_reaches_the_client_within_bounds() {
    use tamma_brain_protocol::internal::InternalCellDecision;
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rs", "seat-rs", CellPool::Desktop)
            .await;
    let with_reads = |reads: Vec<&str>| {
        let InternalCellDecision::Execute(mut step) = step_with_turns(Some(8)) else {
            unreachable!()
        };
        step.reads_stages = Some(reads.into_iter().map(String::from).collect());
        InternalCellDecision::Execute(step)
    };
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(with_reads(vec!["plan", "understand"]));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next.body);
    assert_eq!(
        next.body["decision"]["body"]["reads_stages"],
        json!(["plan", "understand"])
    );
    let nine: Vec<&str> = vec!["a", "b", "c", "d", "e", "f", "g", "h", "i"];
    for bad in [
        nine,
        vec!["implement"],
        vec!["plan", "plan"],
        vec!["not an id"],
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(with_reads(bad.clone()));
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_GATEWAY,
            "{bad:?}: {}",
            next.body
        );
    }
}

#[tokio::test]
async fn elsa_cell_supplied_max_turns_reaches_the_client_unchanged() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-mt8", "seat-mt8", CellPool::Desktop)
            .await;
    for capabilities in [
        json!(["optional_max_turns"]),
        json!(["file_issue", "optional_max_turns"]),
    ] {
        let start = owner
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "single-issue-cycle",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "capabilities": capabilities,
                }),
            )
            .await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(step_with_turns(Some(8)));
        let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "execute", "{}", next.body);
        assert_eq!(
            next.body["decision"]["body"]["exact_calls"][0]["max_turns"].as_u64(),
            Some(8),
            "cell-supplied max_turns must reach {capabilities} unchanged: {}",
            next.body
        );
    }
}

#[tokio::test]
async fn elsa_cell_out_of_range_max_turns_is_rejected() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-mt0", "seat-mt0", CellPool::Desktop)
            .await;
    for bad in [0u16, 501] {
        let start = owner
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "single-issue-cycle",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "capabilities": ["optional_max_turns"],
                }),
            )
            .await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(step_with_turns(Some(bad)));
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_GATEWAY,
            "max_turns {bad} from a cell must be refused: {}",
            next.body
        );
        assert_eq!(next.body["code"], "CELL.UPSTREAM_ERROR");
    }
}

#[tokio::test]
async fn await_human_and_active_pass_through_action_key_assumed_and_reason() {
    use tamma_brain_protocol::v1::{
        internal::{InternalAwaitHuman, InternalCellDecision},
        HumanWaitKind, WaitOption,
    };

    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-a", "seat-1").await;
    let cell = &t.desktop[0];

    let started = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": "dev-1",
                    "thread_id": "thread-meta",
                    "origin": "chat"
                }
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);

    // Cell sends approve wait carrying action_key, assumed, and assumption_reason.
    cell.next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-approve-1".into(),
        stage_id: "approve".into(),
        kind: HumanWaitKind::PlanDecision,
        reason_code: Some("requirements_review".into()),
        question: "Approve these requirements, or ask for a change.".into(),
        options: vec![
            WaitOption {
                id: "approve".into(),
                label: "Approve".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
            WaitOption {
                id: "change".into(),
                label: "Ask for a change".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
        ],
        action_key: Some("doc.accept.acceptance_criteria".into()),
        assumed: Some(true),
        assumption_reason: Some("round_cap".into()),
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));

    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);
    let body = &next.body["decision"]["body"];
    assert_eq!(body["action_key"], "doc.accept.acceptance_criteria");
    assert_eq!(body["assumed"], true);
    assert_eq!(body["assumption_reason"], "round_cap");

    // `/v1/workflows/active` must preserve all three fields on the active wait.
    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-meta"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let runs = active.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{}", active.body);
    let wait = &runs[0]["wait"];
    assert_eq!(wait["action_key"], "doc.accept.acceptance_criteria");
    assert_eq!(wait["assumed"], true);
    assert_eq!(wait["assumption_reason"], "round_cap");

    // Old wait without any of the three fields still works and omits them on the wire.
    let started2 = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": "dev-1",
                    "thread_id": "thread-old",
                    "origin": "chat"
                }
            }),
        )
        .await;
    assert_eq!(started2.status, StatusCode::OK, "{}", started2.body);
    let mut cur2 = Cursor::from_start(&started2);
    cell.next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-ask-1".into(),
        stage_id: "ask".into(),
        kind: HumanWaitKind::Question,
        reason_code: Some("clarifying_questions".into()),
        question: "Any questions?".into(),
        options: vec![WaitOption {
            id: "answer".into(),
            label: "Answer".into(),
            orchestrator: false,
            approves: false,
            action_key: None,
        }],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
    let (kind2, next2) = cur2.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind2, "await_human", "{}", next2.body);
    let body2 = &next2.body["decision"]["body"];
    assert!(body2.get("action_key").is_none(), "{body2}");
    assert!(body2.get("assumed").is_none(), "{body2}");
    assert!(body2.get("assumption_reason").is_none(), "{body2}");

    let active2 = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-old"}),
        )
        .await;
    assert_eq!(active2.status, StatusCode::OK, "{}", active2.body);
    let wait2 = &active2.body["runs"][0]["wait"];
    assert!(wait2.get("action_key").is_none(), "{wait2}");
    assert!(wait2.get("assumed").is_none(), "{wait2}");
    assert!(wait2.get("assumption_reason").is_none(), "{wait2}");
}

#[tokio::test]
async fn back_to_back_runs_can_approve_same_wait_id_without_idempotency_collision() {
    use tamma_brain_protocol::v1::{
        internal::{InternalAwaitHuman, InternalCellDecision},
        HumanWaitKind, WaitOption,
    };

    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-a", "seat-1").await;
    let cell = &t.desktop[0];

    let approve_wait = || {
        InternalCellDecision::AwaitHuman(InternalAwaitHuman {
            purpose: None,
            assumptions: None,
            wait_id: "wait-approve-1".into(),
            stage_id: "approve".into(),
            kind: HumanWaitKind::PlanDecision,
            reason_code: Some("requirements_review".into()),
            question: "Approve these requirements, or ask for a change.".into(),
            options: vec![
                WaitOption {
                    id: "approve".into(),
                    label: "Approve".into(),
                    orchestrator: false,
                    approves: false,
                    action_key: None,
                },
                WaitOption {
                    id: "change".into(),
                    label: "Ask for a change".into(),
                    orchestrator: false,
                    approves: false,
                    action_key: None,
                },
            ],
            action_key: Some("doc.accept.acceptance_criteria".into()),
            assumed: None,
            assumption_reason: None,
            expires_at_ms: Some(0),
            questions: None,
            binds: None,
            question_fill: None,
            questions_from: None,
            reads_stages: None,
            answer_stays_local: None,
            measured_failure: None,
        })
    };

    // Run 1 approves `wait-approve-1` with a wait-only client_request_id (as older clients sent).
    let start1 = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": "dev-1",
                    "thread_id": "thread-run-1",
                    "origin": "chat"
                }
            }),
        )
        .await;
    assert_eq!(start1.status, StatusCode::OK, "{}", start1.body);
    let mut cur1 = Cursor::from_start(&start1);
    cell.next_step_with(approve_wait());
    let (kind1, next1) = cur1.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind1, "await_human", "{}", next1.body);

    let resp1 = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur1.run_token,
                "wait_id": "wait-approve-1",
                "choice": "approve",
                "answered_by": "auto",
                "client_request_id": "wait-approve-1:approve"
            }),
        )
        .await;
    assert_eq!(resp1.status, StatusCode::OK, "{}", resp1.body);
    assert_eq!(resp1.body["decision"]["kind"], "execute", "{}", resp1.body);

    // Run 2 immediately follows on the same seat with the same wait_id AND same client_request_id.
    let start2 = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": "dev-1",
                    "thread_id": "thread-run-2",
                    "origin": "chat"
                }
            }),
        )
        .await;
    assert_eq!(start2.status, StatusCode::OK, "{}", start2.body);
    let mut cur2 = Cursor::from_start(&start2);
    cell.next_step_with(approve_wait());
    let (kind2, next2) = cur2.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind2, "await_human", "{}", next2.body);

    let req2 = json!({
        "run_token": cur2.run_token,
        "wait_id": "wait-approve-1",
        "choice": "approve",
        "answered_by": "auto",
        "client_request_id": "wait-approve-1:approve"
    });
    let resp2 = owner.post("/v1/workflows/respond", req2.clone()).await;
    assert_eq!(resp2.status, StatusCode::OK, "{}", resp2.body);
    assert_eq!(resp2.body["decision"]["kind"], "execute", "{}", resp2.body);

    // Same-run replay still hits the idempotency cache.
    let replay2 = owner.post("/v1/workflows/respond", req2).await;
    assert_eq!(replay2.status, StatusCode::OK, "{}", replay2.body);
    assert_eq!(replay2.body, resp2.body);

    // Same-run reuse of the same client_request_id with a different choice still conflicts.
    let conflict2 = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur2.run_token,
                "wait_id": "wait-approve-1",
                "choice": "change",
                "answered_by": "user",
                "client_request_id": "wait-approve-1:approve"
            }),
        )
        .await;
    assert_eq!(conflict2.status, StatusCode::CONFLICT, "{}", conflict2.body);
}

#[tokio::test]
async fn cell_400_error_code_passes_through_on_respond() {
    use tamma_brain_protocol::v1::{
        internal::{InternalAwaitHuman, InternalCellDecision},
        HumanWaitKind, WaitOption,
    };

    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-a", "seat-1").await;
    let cell = &t.desktop[0];

    let started = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {
                    "device_id": "dev-1",
                    "thread_id": "thread-400",
                    "origin": "chat"
                }
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    cell.next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-ask-1".into(),
        stage_id: "ask".into(),
        kind: HumanWaitKind::Question,
        reason_code: Some("clarifying_questions".into()),
        question: "Answer the questions.".into(),
        options: vec![
            WaitOption {
                id: "answer".into(),
                label: "Answer".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
            WaitOption {
                id: "proceed".into(),
                label: "Proceed".into(),
                orchestrator: false,
                approves: false,
                action_key: None,
            },
        ],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);

    // Valid cell error code (`proceed_requires_user`) passes through in the 400 error message.
    cell.fail_next_with_error(400, "proceed_requires_user");
    let rejected = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-ask-1",
                "choice": "proceed",
                "answered_by": "auto",
                "client_request_id": "cid-auto-proceed"
            }),
        )
        .await;
    assert_eq!(
        rejected.status,
        StatusCode::BAD_REQUEST,
        "{}",
        rejected.body
    );
    assert_eq!(rejected.body["code"], "bad_request", "{}", rejected.body);
    assert!(
        rejected.body["message"]
            .as_str()
            .is_some_and(|m| m.contains("proceed_requires_user")),
        "expected proceed_requires_user in message: {}",
        rejected.body
    );

    // Free-form / unsafe cell error text never leaks through: falls back to generic message.
    cell.fail_next_with_error(400, "secret details with spaces");
    let sanitized = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-ask-1",
                "choice": "proceed",
                "answered_by": "auto",
                "client_request_id": "cid-unsafe-error"
            }),
        )
        .await;
    assert_eq!(
        sanitized.status,
        StatusCode::BAD_REQUEST,
        "{}",
        sanitized.body
    );
    assert_eq!(
        sanitized.body["message"], "bad request: rejected by workflow cell",
        "{}",
        sanitized.body
    );

    // 400 with free-text `error` and structured `code`: `code` wins and passes through.
    cell.fail_next_with_body(
        400,
        json!({"error": "Only the person may skip questions", "code": "proceed_requires_user"}),
    );
    let coded_400 = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-ask-1",
                "choice": "proceed",
                "answered_by": "auto",
                "client_request_id": "cid-free-error-with-code"
            }),
        )
        .await;
    assert_eq!(
        coded_400.status,
        StatusCode::BAD_REQUEST,
        "{}",
        coded_400.body
    );
    assert!(
        coded_400.body["message"]
            .as_str()
            .is_some_and(|m| m.contains("proceed_requires_user")),
        "expected proceed_requires_user from code field: {}",
        coded_400.body
    );

    // Legacy 404 with free-text `error` and `code: "unknown_instance"` still maps to unknown_instance.
    cell.fail_next_with_body(
        404,
        json!({"error": "Instance missing", "code": "unknown_instance"}),
    );
    let legacy_404 = owner
        .post(
            "/v1/workflows/respond",
            json!({
                "run_token": cur.run_token,
                "wait_id": "wait-ask-1",
                "choice": "answer",
                "answered_by": "user",
                "client_request_id": "cid-legacy-404"
            }),
        )
        .await;
    assert_eq!(
        legacy_404.status,
        StatusCode::NOT_FOUND,
        "{}",
        legacy_404.body
    );
    assert_eq!(
        legacy_404.body["code"], "unknown_instance",
        "{}",
        legacy_404.body
    );
}

#[tokio::test]
async fn elsa_cell_d15_wave0_v3_triage_roles_review_vote_labels_and_executed_role() {
    use tamma_brain_protocol::{
        internal::{InternalCellDecision, InternalStep},
        triage::{PENTESTER_REVIEW_STAGE, REVIEW_VOTE_OUTPUT_SCHEMA},
        ExactCall, ModelTier, Role,
    };

    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-d15", "seat-d15", CellPool::Desktop)
            .await;
    let cell = &t.desktop[0];

    // Start a v3 desktop-triage run (starts at triage.mark bookkeeping stage).
    let start = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-triage",
                "issue": issue(),
                "protocol_version": "v3",
                "capabilities": ["optional_max_turns"]
            }),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    assert_eq!(start.body["protocol_version"], "v3");
    assert_eq!(start.body["directive"]["stage_id"], "triage.mark");
    assert_eq!(start.body["directive"]["role"], "orchestrator");

    // Advance from triage.mark to decision.review.pentester (v3 specialist seat with review_vote + output_schema).
    cell.next_step_with(InternalCellDecision::Execute(InternalStep {
        stage_id: PENTESTER_REVIEW_STAGE.into(),
        role: Role::Pentester,
        recommended_tier: ModelTier::Frontier,
        brief: "Review the draft triage decision from the pentester perspective.".into(),
        acceptance_checks: vec!["review_approved reported".into()],
        exact_calls: vec![ExactCall::ProviderTurn {
            role: Role::Pentester,
            tier: ModelTier::Frontier,
            allowed_tools: vec!["read".into()],
            max_turns: None,
            timeout_ms: None,
            skill: None,
        }],
        max_retries: 2,
        output_schema: Some(REVIEW_VOTE_OUTPUT_SCHEMA.into()),
        review_vote: Some(true),
        labels: None,
        reads_stages: None,
        extras: Default::default(),
    }));
    let to_review = owner
        .post(
            "/v1/workflows/next-step",
            json!({
                "run_token": start.body["run_token"],
                "step_seq": start.body["directive"]["step_seq"],
                "stage_id": "triage.mark",
                "receipt": { "status": "succeeded" }
            }),
        )
        .await;
    assert_eq!(to_review.status, StatusCode::OK, "{}", to_review.body);
    assert_eq!(to_review.body["protocol_version"], "v3");
    let review_dir = &to_review.body["decision"]["body"];
    assert_eq!(review_dir["stage_id"], PENTESTER_REVIEW_STAGE);
    assert_eq!(review_dir["role"], "pentester");
    assert_eq!(review_dir["output_schema"], REVIEW_VOTE_OUTPUT_SCHEMA);
    assert_eq!(review_dir["review_vote"], true);
    assert!(review_dir.get("labels").is_none());

    // Queue next step: labels.write with Brain-supplied closed labels.
    cell.next_step_with(InternalCellDecision::Execute(InternalStep {
        stage_id: "labels.write".into(),
        role: Role::Orchestrator,
        recommended_tier: ModelTier::Fast,
        brief: "Write labels.".into(),
        acceptance_checks: vec!["labels written".into()],
        exact_calls: vec![],
        max_retries: 2,
        output_schema: None,
        review_vote: None,
        labels: Some(vec![
            "tamma:feature".into(),
            "tamma:p2".into(),
            "tamma:auto".into(),
        ]),
        reads_stages: None,
        extras: Default::default(),
    }));

    // Submit vote receipt with executed_role: "pentester".
    let step1 = owner
        .post(
            "/v1/workflows/next-step",
            json!({
                "run_token": to_review.body["run_token"],
                "step_seq": review_dir["step_seq"],
                "stage_id": PENTESTER_REVIEW_STAGE,
                "receipt": {
                    "status": "succeeded",
                    "review_approved": true,
                    "executed_role": "pentester"
                }
            }),
        )
        .await;
    assert_eq!(step1.status, StatusCode::OK, "{}", step1.body);
    assert_eq!(step1.body["protocol_version"], "v3");
    let labels_dir = &step1.body["decision"]["body"];
    assert_eq!(labels_dir["stage_id"], "labels.write");
    assert_eq!(labels_dir["role"], "orchestrator");
    assert_eq!(
        labels_dir["labels"],
        json!(["tamma:feature", "tamma:p2", "tamma:auto"])
    );
    assert!(labels_dir.get("output_schema").is_none());
    assert!(labels_dir.get("review_vote").is_none());

    // Bookkeeping stage rejects executed_role.
    let bad_bookkeeping = owner
        .post(
            "/v1/workflows/next-step",
            json!({
                "run_token": step1.body["run_token"],
                "step_seq": labels_dir["step_seq"],
                "stage_id": "labels.write",
                "receipt": {
                    "status": "succeeded",
                    "executed_role": "orchestrator"
                }
            }),
        )
        .await;
    assert_eq!(
        bad_bookkeeping.status,
        StatusCode::BAD_REQUEST,
        "{}",
        bad_bookkeeping.body
    );

    // Bookkeeping succeeds when executed_role is omitted; cell returning a
    // non-allowlisted label on labels.write is refused as upstream error.
    cell.next_step_with(InternalCellDecision::Execute(InternalStep {
        stage_id: "labels.write".into(),
        role: Role::Orchestrator,
        recommended_tier: ModelTier::Fast,
        brief: "Bad labels.".into(),
        acceptance_checks: vec![],
        exact_calls: vec![],
        max_retries: 0,
        output_schema: None,
        review_vote: None,
        labels: Some(vec!["arbitrary-free-text-label".into()]),
        reads_stages: None,
        extras: Default::default(),
    }));
    let bad_upstream = owner
        .post(
            "/v1/workflows/next-step",
            json!({
                "run_token": step1.body["run_token"],
                "step_seq": labels_dir["step_seq"],
                "stage_id": "labels.write",
                "receipt": { "status": "succeeded" }
            }),
        )
        .await;
    assert_eq!(
        bad_upstream.status,
        StatusCode::BAD_GATEWAY,
        "{}",
        bad_upstream.body
    );
}

fn contract_fixture() -> serde_json::Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../schemas/contract/brain-protocol-contract.v1.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("read fixture")).expect("parse")
}

/// Every exact call type and optional step field in the shared contract
/// fixture reaches the client exactly as the cell sent it.
#[tokio::test]
async fn elsa_cell_calls_and_step_fields_reach_the_client_unchanged() {
    use tamma_brain_protocol::internal::{InternalCellDecision, InternalStep};
    let f = contract_fixture();
    let calls = f["exact_calls"].as_array().expect("calls");
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ec", "seat-ec", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    // A step holds at most MAX_EXACT_CALLS calls; the fixture has more, so
    // they go out over as many steps as that takes.
    for (i, chunk) in calls
        .chunks(tamma_brain_protocol::limits::MAX_EXACT_CALLS)
        .enumerate()
    {
        let mut step_json = f["steps"][0].clone();
        step_json["exact_calls"] = serde_json::Value::Array(chunk.to_vec());
        let step: InternalStep = serde_json::from_value(step_json.clone()).expect("step");
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        // The calls of engines 21 and 22 are not kept in the run token: a client that
        // takes them declares them on each next-step.
        let next = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                &[(
                    tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                    "optional_max_turns, git_branch_delete_local, forge_pr_comment, \
                     forge_pr_review_comment, refusal_dispute, approval_changes",
                )],
            )
            .await;
        let kind = cur.apply(&next);
        assert_eq!(kind, "execute", "chunk {i}: {}", next.body);
        let body = &next.body["decision"]["body"];
        assert_eq!(body["exact_calls"], step_json["exact_calls"], "chunk {i}");
        for key in [
            "reads_stages",
            "labels",
            "output_schema",
            "review_vote",
            "step_kind",
            "narration",
            "timeout_ms",
            "poll_interval_ms",
            "retry_policy",
            "approval_policy",
            "for_each",
            "brief_fill",
            "after_calls",
        ] {
            assert_eq!(body[key], step_json[key], "{key}");
        }
    }
}

/// A plain step carries none of the optional fields.
#[tokio::test]
async fn elsa_cell_step_without_extras_carries_none() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ne", "seat-ne", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(step_with_turns(Some(8)));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next.body);
    let body = next.body["decision"]["body"].as_object().expect("body");
    for key in [
        "step_kind",
        "narration",
        "timeout_ms",
        "poll_interval_ms",
        "retry_policy",
        "approval_policy",
        "for_each",
        "brief_fill",
        "after_calls",
    ] {
        assert!(!body.contains_key(key), "{key}");
    }
    assert!(body["exact_calls"][0].get("skill").is_none());
}

/// An exact call type the gateway does not read fails with a closed code
/// that names the type, never a generic contract error; an unprintable
/// name is not echoed.
#[tokio::test]
async fn elsa_cell_unknown_call_type_fails_with_a_closed_code_naming_it() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-uc", "seat-uc", CellPool::Desktop)
            .await;
    for (ty, shown) in [
        ("sample_future_call", "sample_future_call"),
        ("Bad Type\n<b>", "(unreadable)"),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let cur = Cursor::from_start(&start);
        let mut step = f["steps"][1].clone();
        step["exact_calls"] = json!([f["exact_calls"][13], {"type": ty, "anything": 1}]);
        t.desktop[0].fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": "inst-x",
                "bookmark_token": "bm-x",
                "workflow_version": "1.0.0",
                "pack_version": "cells@1.0.0",
                "decision": {"kind": "execute", "body": step},
            }),
        );
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(next.status, StatusCode::BAD_GATEWAY, "{}", next.body);
        assert_eq!(
            next.body["code"], f["unknown_exact_call"]["error_code"],
            "{}",
            next.body
        );
        let msg = next.body["message"].as_str().expect("message");
        assert!(msg.contains(&format!("'{shown}'")), "{msg}");
    }
}

/// A malformed response that is not a step is a generic contract error, even
/// if some unrelated part of it holds an `exact_calls` list.
#[tokio::test]
async fn elsa_cell_unknown_type_outside_a_step_is_a_generic_error() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ug", "seat-ug", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": "inst-x",
            "bookmark_token": "bm-x",
            "workflow_version": "1.0.0",
            "pack_version": "cells@1.0.0",
            "decision": {"kind": "complete", "body": {"assumed": "not a bool",
                "coding": {"exact_calls": [{"type": "sample_future_call"}]}}},
        }),
    );
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::BAD_GATEWAY, "{}", next.body);
    assert_eq!(next.body["code"], "CELL.UPSTREAM_ERROR", "{}", next.body);
}

/// Text fields may carry Windows line ends.
#[tokio::test]
async fn elsa_cell_file_issue_body_with_crlf_passes() {
    use tamma_brain_protocol::internal::{InternalCellDecision, InternalStep};
    let f = contract_fixture();
    let mut call = f["exact_calls"][7].clone();
    call["body"] = json!("Found during review.\r\n\r\n- reads the file twice\r\n");
    let mut step = f["steps"][1].clone();
    step["exact_calls"] = json!([call]);
    let step: InternalStep = serde_json::from_value(step).expect("step");
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cr", "seat-cr", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next.body);
    assert_eq!(next.body["decision"]["body"]["exact_calls"][0], call);
}

/// Out-of-bounds values in the new call types and step fields are the
/// cell's error, not passed on.
#[tokio::test]
async fn elsa_cell_new_fields_out_of_bounds_are_refused() {
    use tamma_brain_protocol::internal::{InternalCellDecision, InternalStep};
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ob", "seat-ob", CellPool::Desktop)
            .await;
    let bad: Vec<(&str, serde_json::Value)> = vec![
        ("timeout_ms", json!(0)),
        ("timeout_ms", json!(90_000_000u64)),
        (
            "narration",
            json!({"label": "x\ny", "message": "m", "importance": "normal"}),
        ),
        (
            "retry_policy",
            json!({"max_retries": 200, "backoff_base_ms": 90_000_000u64, "backoff_max_ms": 0, "max_turn_resumes": 0}),
        ),
        (
            "exact_calls",
            json!([{"type": "tracker_action", "action": ""}]),
        ),
        (
            "exact_calls",
            json!([{"type": "file_issue", "kind": "tech-debt", "title": "a\nb", "body": "", "labels": [], "doc_location_hint": "", "code_comment": {"prefix": "", "sites": []}, "when": "backlog", "finding_ids": []}]),
        ),
    ];
    for (key, value) in bad {
        let mut step = f["steps"][1].clone();
        step[key] = value.clone();
        let step: InternalStep = serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_GATEWAY,
            "{key}={value}: {}",
            next.body
        );
    }
}

/// Elsa's undo endings reach the client with their reason codes unchanged.
#[tokio::test]
async fn elsa_cell_undo_escalation_reason_codes_pass_unchanged() {
    use tamma_brain_protocol::internal::InternalCellDecision;
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-un", "seat-un", CellPool::Desktop)
            .await;
    for e in f["escalations"].as_array().expect("escalations") {
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        let d: tamma_brain_protocol::EscalationDirective =
            serde_json::from_value(e.clone()).expect("escalation");
        t.desktop[0].next_step_with(InternalCellDecision::Escalate(d));
        let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "escalate", "{}", next.body);
        assert_eq!(
            next.body["decision"]["body"]["reason_code"],
            e["reason_code"]
        );
    }
}

/// R1: a receipt's `result` reaches the cell as the client sent it; a
/// malformed one is refused before the cell is called.
#[tokio::test]
async fn receipt_result_reaches_the_cell_unchanged_and_malformed_is_refused() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rr", "seat-rr", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    for bad in f["malformed_receipt_results"].as_array().expect("bad") {
        let hits = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
        let mut r = receipt(&["plan"]);
        r["result"] = bad.clone();
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::BAD_REQUEST, "{bad}: {}", next.body);
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), hits, "{bad}");
    }
    let mut cur = cur;
    let mut r = receipt(&["plan"]);
    r["result"] = json!("needs_changes");
    let (kind, next) = cur.step(&owner, r).await;
    assert_eq!(kind, "execute", "{}", next.body);
    let fwd = t.desktop[0]
        .hits_on(PATH_NEXT_STEP)
        .pop()
        .expect("next-step forwarded");
    assert_eq!(
        fwd.body["receipt"]["result"], "needs_changes",
        "{}",
        fwd.body
    );
    // No result: none is sent.
    let (_, _) = cur.step(&owner, receipt(&["patch"])).await;
    let fwd = t.desktop[0]
        .hits_on(PATH_NEXT_STEP)
        .pop()
        .expect("forwarded");
    assert!(fwd.body["receipt"].get("result").is_none(), "{}", fwd.body);
}

/// R1 waits: named choices reach the client as the cell sent them, the
/// chosen id goes back unchanged, and `answered_by` is passed on exactly as
/// the client sent it, never filled in.
#[tokio::test]
async fn named_wait_choices_and_answered_by_pass_through_both_ways() {
    use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalCellDecision};
    let f = contract_fixture();
    let wait: InternalAwaitHuman =
        serde_json::from_value(f["waits"]["await_human"].clone()).expect("wait");
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-wc", "seat-wc", CellPool::Desktop)
            .await;
    for answer in [
        f["waits"]["answer"].clone(),
        f["waits"]["answer_without_answered_by"].clone(),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait.clone()));
        let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "await_human", "{}", next.body);
        let body = &next.body["decision"]["body"];
        assert_eq!(body["options"], f["waits"]["await_human"]["options"]);
        assert_eq!(body["reason_code"], "sample_choice");
        let mut req = answer.clone();
        req["run_token"] = json!(cur.run_token);
        let r = owner.respond(req).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let fwd = t.desktop[0]
            .hits_on(PATH_RESPOND)
            .pop()
            .expect("respond forwarded");
        assert_eq!(fwd.body["choice"], answer["choice"], "{}", fwd.body);
        assert_eq!(
            fwd.body.get("answered_by"),
            answer.get("answered_by"),
            "{}",
            fwd.body
        );
    }
}

/// Option labels are the flow's fixed text: passed on unchanged (braces and
/// spacing included); a label that is not one clean line is the cell's error.
#[tokio::test]
async fn wait_option_labels_pass_unchanged_and_control_chars_are_refused() {
    use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalCellDecision};
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-lb", "seat-lb", CellPool::Desktop)
            .await;
    for (label, ok) in [("Keep {{name}}  as  is", true), ("Bad\u{7}label", false)] {
        let mut wait: InternalAwaitHuman =
            serde_json::from_value(f["waits"]["await_human"].clone()).expect("wait");
        wait.options[0].label = label.into();
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
        if ok {
            let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
            assert_eq!(kind, "await_human", "{}", next.body);
            assert_eq!(next.body["decision"]["body"]["options"][0]["label"], label);
        } else {
            let next = owner
                .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
                .await;
            assert_eq!(next.status, StatusCode::BAD_GATEWAY, "{}", next.body);
        }
    }
}

/// A `sub_flow` stage's spawn answer from a cell on engine 6, for the run
/// `start` began.
fn sub_flow_spawn(f: &Value, start: &Value, child_states: Value) -> Value {
    let mut d = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["body"].get("child_states").is_some())
        .expect("a sub_flow spawn")
        .clone();
    d["body"]["child_states"] = child_states;
    json!({
        "elsa_instance_id": "inst-parent",
        "bookmark_token": "bm-parent",
        "workflow_version": start["workflow_version"],
        "pack_version": start["pack_version"],
        "decision": d,
    })
}

/// Tamma #798 (a flow runs another flow): a child's `inputs` and
/// `reads_stages` reach the client as the cell sent them, and
/// `child_states` reach it naming each child by the run id the client
/// holds. A cell's `elsa_instance_id` never does.
#[tokio::test]
async fn sub_flow_child_fields_reach_the_client() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sf", "seat-sf", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    let sent = sub_flow_spawn(&f, &start.body, f_states(&f));
    let child = &sent["decision"]["body"]["children"][0];
    t.desktop[0].fail_next_with_body(200, sent.clone());
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    assert_eq!(next.body["decision"]["kind"], "spawn_sub_workflows");
    let body = &next.body["decision"]["body"];
    let got = &body["children"][0];
    assert_eq!(got["inputs"], child["inputs"]);
    assert_eq!(got["reads_stages"], child["reads_stages"]);
    // Every child is named by the run id the client gets for it: the one
    // at a step by its token's, the other by the same derivation.
    let run_id: uuid::Uuid = start.body["run_id"]
        .as_str()
        .expect("run_id")
        .parse()
        .expect("uuid");
    let engine = &t.h.state.engine;
    assert_eq!(
        got["child_run_id"],
        json!(engine.child_run_id(&run_id, "inst-child-2").to_string())
    );
    assert_eq!(
        body["child_states"],
        json!([
            {"child_run_id": got["child_run_id"], "state": "running"},
            {"child_run_id": engine.child_run_id(&run_id, "inst-child-3").to_string(),
             "state": "waiting_for_person"},
        ])
    );
    assert!(!String::from_utf8_lossy(&next.raw).contains("inst-"));

    // No sub_flow: none of the fields.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let mut plain = sub_flow_spawn(&f, &start.body, Value::Null);
    let c = &mut plain["decision"]["body"]["children"][0];
    c.as_object_mut().expect("child").remove("inputs");
    c.as_object_mut().expect("child").remove("reads_stages");
    plain["decision"]["body"]
        .as_object_mut()
        .expect("body")
        .remove("child_states");
    t.desktop[0].fail_next_with_body(200, plain);
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    let body = next.body["decision"]["body"].as_object().expect("body");
    assert!(!body.contains_key("child_states"));
    let child = body["children"][0].as_object().expect("child");
    assert!(!child.contains_key("inputs") && !child.contains_key("reads_stages"));
}

fn f_states(f: &Value) -> Value {
    let d = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["body"].get("child_states").is_some())
        .expect("a sub_flow spawn");
    d["body"]["child_states"].clone()
}

type Edit = Box<dyn Fn(&mut Value)>;

/// A state outside the closed set, or child fields beyond the cell's own
/// bounds, are an upstream error: never passed on half-read.
#[tokio::test]
async fn sub_flow_fields_out_of_bounds_are_refused() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sb", "seat-sb", CellPool::Desktop)
            .await;
    let too_many: serde_json::Map<String, Value> =
        (0..17).map(|i| (format!("in_{i}"), json!("x"))).collect();
    let bad: [(&str, Edit); 8] = [
        (
            "unknown state",
            Box::new(|b| b["decision"]["body"]["child_states"][0]["state"] = json!("paused")),
        ),
        (
            "too many inputs",
            Box::new(move |b| {
                b["decision"]["body"]["children"][0]["inputs"] = Value::Object(too_many.clone())
            }),
        ),
        (
            "a control character",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["inputs"] = json!({"target": "a\nb"})
            }),
        ),
        (
            "a bad input name",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["inputs"] = json!({"Target": "docs"})
            }),
        ),
        (
            "a repeated read",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["reads_stages"] = json!(["outline", "outline"])
            }),
        ),
        (
            "a brace in a value",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["inputs"] = json!({"target": "{target}"})
            }),
        ),
        (
            "a value over 500 UTF-16 units",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["inputs"] =
                    json!({"target": "\u{1F600}".repeat(251)})
            }),
        ),
        (
            "a read id over 64",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["reads_stages"] = json!(["r".repeat(65)])
            }),
        ),
    ];
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(200, sub_flow_spawn(&f, &start.body, f_states(&f)));
    let ok = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(ok.status, StatusCode::OK, "unedited: {}", ok.body);
    // The bounds themselves pass.
    let edge: [(&str, Edit); 3] = [
        (
            "500 UTF-16 units",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["inputs"] =
                    json!({"target": "\u{1F600}".repeat(250), "plain": "x".repeat(500)})
            }),
        ),
        (
            "a read id of 64",
            Box::new(|b| {
                b["decision"]["body"]["children"][0]["reads_stages"] = json!(["r".repeat(64)])
            }),
        ),
        (
            "16 inputs",
            Box::new(|b| {
                let most: serde_json::Map<String, Value> =
                    (0..16).map(|i| (format!("in_{i}"), json!("x"))).collect();
                b["decision"]["body"]["children"][0]["inputs"] = Value::Object(most)
            }),
        ),
    ];
    for (what, edit) in edge {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut sent = sub_flow_spawn(&f, &start.body, f_states(&f));
        edit(&mut sent);
        t.desktop[0].fail_next_with_body(200, sent);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(next.status, StatusCode::OK, "{what}: {}", next.body);
    }
    for (what, edit) in bad {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut sent = sub_flow_spawn(&f, &start.body, f_states(&f));
        edit(&mut sent);
        t.desktop[0].fail_next_with_body(200, sent);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_GATEWAY,
            "{what}: {}",
            next.body
        );
    }
}

/// `/v1/workflows/active` never shows a cell's instance ids: its
/// `child_states` and child entries name each child by the run id the
/// client got for it on the spawn answer, a grandchild by the same
/// derivation from its parent's.
#[tokio::test]
async fn active_runs_name_children_by_their_client_run_ids() {
    use tamma_brain_protocol::internal::InternalActiveRun;
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sa", "seat-sa", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let (kind, spawn) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let child_id = spawn.body["decision"]["body"]["children"][0]["child_run_id"].clone();
    let tokens = t.h.state.engine.tokens();
    let child_token = tokens
        .open_unchecked_expiry(
            spawn.body["decision"]["body"]["children"][0]["child_run_token"]
                .as_str()
                .expect("token"),
        )
        .expect("child token");
    let instance = child_token.cell.expect("cursor").elsa_instance_id;

    t.desktop[0].active_child_states(Some(vec![tamma_brain_protocol::ChildState::new(
        instance.clone(),
        tamma_brain_protocol::ChildRunState::WaitingForPerson,
        None,
    )]));
    let entry = |run_id: &str, instance: &str, children: Option<Vec<InternalActiveRun>>| {
        InternalActiveRun {
            run_id: run_id.into(),
            elsa_instance_id: instance.into(),
            workflow_id: "desktop-coding".into(),
            workflow_version: "2.3.0".into(),
            stage_id: "red".into(),
            stage_label: "Red".into(),
            waiting_for: "step".into(),
            step_waits_since_ms: None,
            decision: None,
            decision_unreadable: None,
            decision_unreadable_reason: None,
            child_instance_ids: None,
            children,
            child_states: None,
            round: 0,
            bookmark_token: "bm".into(),
            run_context: None,
            started_at_ms: 1,
            updated_at_ms: 1,
        }
    };
    let root_run_id = start.body["run_id"].as_str().expect("run_id");
    let grandchild = entry(root_run_id, "inst-grand-1", None);
    t.desktop[0].active_children(Some(vec![entry(
        root_run_id,
        &instance,
        Some(vec![grandchild]),
    )]));
    let r = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let run = r.body["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .find(|run| run["run_id"] == start.body["run_id"])
        .expect("the parent run")
        .clone();
    assert_eq!(
        run["child_states"],
        json!([{"child_run_id": child_id, "state": "waiting_for_person"}])
    );
    assert_eq!(run["children"][0]["run_id"], child_id);
    let child_uuid: uuid::Uuid = child_id.as_str().expect("id").parse().expect("uuid");
    assert_eq!(
        run["children"][0]["children"][0]["run_id"],
        json!(t
            .h
            .state
            .engine
            .child_run_id(&child_uuid, "inst-grand-1")
            .to_string())
    );
    let raw = String::from_utf8_lossy(&r.raw);
    assert!(
        !raw.contains(&instance) && !raw.contains("inst-grand"),
        "{raw}"
    );
}

/// A fan-in may carry each child's `summary_id`: the gateway accepts it.
#[tokio::test]
async fn a_fan_in_with_summary_ids_is_accepted() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-si", "seat-si", CellPool::Desktop)
            .await;
    let parent = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "coding-fanout", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(parent.status, StatusCode::OK, "{}", parent.body);
    let mut pcur = Cursor::from_start(&parent);
    let (kind, spawn) = pcur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let ch = spawn.body["decision"]["body"]["children"][0].clone();
    let mut ccur = Cursor {
        run_token: ch["child_run_token"].clone(),
        step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
        stage: ch["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    let (kind, done) = ccur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{
        "child_run_id": ch["child_run_id"],
        "outcome": "completed",
        "completion_proof": done.body["run_token"],
        "summary_id": "sum-1",
    }]);
    let fan_in = owner
        .next(&pcur.run_token, pcur.step_seq, &pcur.stage, r)
        .await;
    assert!(
        fan_in.status.is_success(),
        "{}: {}",
        fan_in.status,
        fan_in.body
    );
}

fn uuid_of(v: &Value) -> uuid::Uuid {
    v.as_str().expect("id").parse().expect("uuid")
}

/// The child of a spawn answer: its run id and a cursor for its token.
fn child_of(spawn: &Resp) -> (Value, Cursor) {
    let ch = spawn.body["decision"]["body"]["children"][0].clone();
    let cur = Cursor {
        run_token: ch["child_run_token"].clone(),
        step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
        stage: ch["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    (ch["child_run_id"].clone(), cur)
}

async fn fan_in(owner: &Client<'_>, parent: &Cursor, child_id: &Value, proof: &Value) -> Resp {
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{
        "child_run_id": child_id,
        "outcome": "completed",
        "completion_proof": proof,
    }]);
    owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await
}

/// Tamma #798: asking again where a `sub_flow` parent is (respond with
/// `resume_state`) answers its spawn again. The child keeps its run id, so
/// its completion still counts at fan-in on the parent's newest token, and
/// a child that waits for a person (no child at a step) keeps it too.
#[tokio::test]
async fn a_sub_flow_reask_keeps_the_child_id_through_completion() {
    for waiting in [false, true] {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-ra", "seat-ra", CellPool::Desktop)
                .await;
        let start = owner.start_v2("subflow-parent").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let mut parent = Cursor::from_start(&start);
        let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
        let (child_id, mut child) = child_of(&spawn);
        // Derived from the parent's run id and the child's instance.
        let instance =
            t.h.state
                .engine
                .tokens()
                .open_unchecked_expiry(child.run_token.as_str().expect("token"))
                .expect("child")
                .cell
                .expect("cursor")
                .elsa_instance_id;
        assert_eq!(
            uuid_of(&child_id),
            t.h.state
                .engine
                .child_run_id(&uuid_of(&start.body["run_id"]), &instance)
        );

        t.desktop[0].reask_child_waiting(waiting);
        let again = owner
            .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
            .await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.body);
        let body = &again.body["decision"]["body"];
        let state = if waiting {
            "waiting_for_person"
        } else {
            "running"
        };
        assert_eq!(
            body["child_states"],
            json!([{"child_run_id": child_id, "state": state}])
        );
        if waiting {
            assert_eq!(body["children"], json!([]));
        } else {
            assert_eq!(body["children"][0]["child_run_id"], child_id);
            child = child_of(&again).1;
        }
        parent.apply(&again);
        t.desktop[0].reask_child_waiting(false);

        let (kind, done) = child.step(&owner, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        let joined = fan_in(&owner, &parent, &child_id, &done.body["run_token"]).await;
        assert_eq!(
            joined.status,
            StatusCode::OK,
            "waiting={waiting}: {}",
            joined.body
        );
        assert_eq!(
            joined.body["decision"]["kind"], "complete",
            "{}",
            joined.body
        );
    }
}

/// A parent token from before children were mapped to their instances
/// (random child ids, no map) keeps its children's ids when asked again,
/// and the re-asked token then carries the map. Such a token keeps no
/// spawn bookmark, so a child it names gets a token only from a position
/// kept at the cell's bookmark.
#[tokio::test]
async fn a_reask_of_an_old_token_keeps_its_random_child_ids() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ro", "seat-ro", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (_, child) = child_of(&spawn);
    // Remint both tokens as a gateway before this change did.
    let tokens = t.h.state.engine.tokens();
    let legacy = uuid::Uuid::new_v4();
    let mut p = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("parent");
    assert_eq!(p.pending_child_instances.len(), 1);
    p.pending_children = vec![legacy];
    p.pending_child_instances.clear();
    parent.run_token = json!(tokens.seal(&p).expect("seal"));
    let mut c = tokens
        .open_unchecked_expiry(child.run_token.as_str().expect("token"))
        .expect("child");
    c.run_id = legacy;
    let mut child = Cursor {
        run_token: json!(tokens.seal(&c).expect("seal")),
        ..child
    };

    // The old token keeps no bookmark the child was spawned at, so the
    // gateway cannot tell an unadvanced child from one whose records are
    // gone: no first token, 503.
    let refused = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "interrupted"}))
        .await;
    assert_retry_later(&refused);
    // Once the child's next step is answered, its position is kept, and
    // the re-ask names it by its old id, minted where it is.
    child_stays_at_a_step(&t);
    let (kind, moved) = child.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    let again = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "interrupted"}))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let body = &again.body["decision"]["body"];
    assert_eq!(
        body["children"][0]["child_run_id"],
        json!(legacy.to_string())
    );
    let (_, minted) = child_of(&again);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": legacy.to_string(), "state": "running"}])
    );
    parent.apply(&again);
    let mapped = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("parent");
    assert_eq!(mapped.pending_children, vec![legacy]);
    assert_eq!(
        mapped.pending_child_instances,
        vec![c.cell.expect("cursor").elsa_instance_id]
    );

    let (kind, done) = child.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(
        &owner,
        &parent,
        &json!(legacy.to_string()),
        &done.body["run_token"],
    )
    .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// A spawn answer with no child at a step is #798's re-ask, accepted only
/// with unfinished children in `child_states`; every other one is refused.
#[tokio::test]
async fn an_empty_spawn_needs_child_states() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-es", "seat-es", CellPool::Desktop)
            .await;
    for (states, ok) in [
        (Value::Null, false),
        (json!([]), false),
        (
            json!([{"child_run_id": "inst-child-9", "state": "waiting_for_person"}]),
            true,
        ),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut sent = sub_flow_spawn(&f, &start.body, states.clone());
        sent["decision"]["body"]["children"] = json!([]);
        if states.is_null() {
            sent["decision"]["body"]
                .as_object_mut()
                .expect("body")
                .remove("child_states");
        }
        t.desktop[0].fail_next_with_body(200, sent);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        if ok {
            assert_eq!(next.status, StatusCode::OK, "{states}: {}", next.body);
            let body = &next.body["decision"]["body"];
            assert_eq!(body["children"], json!([]));
            let named =
                t.h.state
                    .engine
                    .child_run_id(&uuid_of(&start.body["run_id"]), "inst-child-9");
            assert_eq!(
                body["child_states"],
                json!([{"child_run_id": named.to_string(), "state": "waiting_for_person"}])
            );
            // The parent waits for that child.
            let p =
                t.h.state
                    .engine
                    .tokens()
                    .open_unchecked_expiry(next.body["run_token"].as_str().expect("token"))
                    .expect("parent");
            assert_eq!(p.pending_children, vec![named]);
        } else {
            assert_eq!(
                next.status,
                StatusCode::BAD_GATEWAY,
                "{states}: {}",
                next.body
            );
        }
    }
}

/// Tamma #799: a `for_each` step reaches the client as the cell sent it;
/// out of the cell's bounds it is refused.
#[tokio::test]
async fn for_each_reaches_the_client_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fe", "seat-fe", CellPool::Desktop)
            .await;
    let each = f["steps"][0]["for_each"].clone();
    let with = |fe: Value| {
        let mut step = f["steps"][1].clone();
        step["for_each"] = fe;
        serde_json::from_value::<tamma_brain_protocol::internal::InternalStep>(step).expect("step")
    };
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::Execute(with(each.clone())));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", next.body);
    assert_eq!(next.body["decision"]["body"]["for_each"], each);
    for (field, bad) in [
        ("max", json!(0)),
        ("max", json!(33)),
        ("from_stage", json!("")),
        ("from_stage", json!("a b")),
        ("from_stage", json!("s".repeat(65))),
    ] {
        let mut fe = each.clone();
        fe[field] = bad.clone();
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(with(fe)));
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            r.status,
            StatusCode::BAD_GATEWAY,
            "{field}={bad}: {}",
            r.body
        );
        cur.stage.clear();
    }
}

/// A receipt's `items` reach the cell unchanged; an empty list stays `[]`
/// and a receipt without them carries none. More than the cell's most
/// targets is refused before the cell.
#[tokio::test]
async fn receipt_items_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-it", "seat-it", CellPool::Desktop)
            .await;
    let listed = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .find(|r| r["items"].as_array().is_some_and(|i| !i.is_empty()))
        .expect("items")["items"]
        .clone();
    for items in [Some(listed), Some(json!([])), None] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        if let Some(i) = &items {
            r["items"] = i.clone();
        }
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::OK, "{}", next.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
        match &items {
            Some(i) => assert_eq!(&hit.body["receipt"]["items"], i),
            None => assert!(hit.body["receipt"].get("items").is_none()),
        }
    }
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let mut r = receipt(&["plan"]);
    r["items"] = (0..33)
        .map(|n| json!({"id": format!("target-{n}"), "status": "succeeded"}))
        .collect();
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, r)
        .await;
    assert_eq!(next.status, StatusCode::BAD_REQUEST, "{}", next.body);
    assert_eq!(
        next.body["message"], "bad request: invalid_items",
        "{}",
        next.body
    );
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
}

/// The cell's `for_each` refusals reach the client with their codes:
/// `400 invalid_items` and `400 unexpected_items` on next-step, and
/// `422 client_update_required` on start. Another `422` stays
/// `CELL.UNSUPPORTED_IN_POOL`.
#[tokio::test]
async fn for_each_cell_refusals_reach_the_client() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cr", "seat-cr", CellPool::Desktop)
            .await;
    // The cell's `409` codes have a test of their own
    // (`the_cells_conflict_codes_reach_the_client`).
    for e in f["cell_errors"]
        .as_array()
        .expect("cell_errors")
        .iter()
        .filter(|e| e["status"] != 409)
    {
        let status = e["status"].as_u64().expect("status") as u16;
        let code = e["error"].as_str().expect("error");
        let r = if status == 400 {
            let start = owner.start_v2("single-issue-cycle").await;
            let cur = Cursor::from_start(&start);
            t.desktop[0].fail_next_with_error(status, code);
            owner
                .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
                .await
        } else {
            t.desktop[0].fail_next_with_error(status, code);
            owner.start_v2("single-issue-cycle").await
        };
        assert_eq!(r.status.as_u16(), status, "{code}: {}", r.body);
        let msg = r.body["message"].as_str().expect("message");
        assert!(msg.contains(code), "{code}: {msg}");
        let public = if status == 422 {
            "PROTOCOL.UPDATE_REQUIRED"
        } else {
            "bad_request"
        };
        assert_eq!(r.body["code"], public, "{code}: {}", r.body);
    }
    t.desktop[0].fail_next_with_error(422, "CELL.UNSUPPORTED_IN_POOL");
    let r = owner.start_v2("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.UNSUPPORTED_IN_POOL", "{}", r.body);
}

/// A body naming an object key twice is refused with `400 duplicate_key`,
/// at any depth and in any spelling, before the cell sees it.
#[tokio::test]
async fn a_repeated_key_in_a_client_body_is_refused() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-dk", "seat-dk", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let token = cur.run_token.as_str().expect("token");
    let next = |receipt: &str| {
        format!(
            r#"{{"run_token":"{token}","step_seq":{},"stage_id":"{}","receipt":{receipt}}}"#,
            cur.step_seq, cur.stage
        )
    };
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for body in [
        next(r#"{"status":"failed","status":"succeeded"}"#),
        next(r#"{"status":"succeeded","coding":{"tests_written":1,"tests_written":2}}"#),
        next(
            r#"{"status":"succeeded","items":[{"id":"target-0","status":"failed","status":"succeeded"}]}"#,
        ),
        next(r#"{"status":"succeeded","notes":"a","notes":"b"}"#),
        format!(
            r#"{{"run_token":"{token}","run_token":"{token}","step_seq":1,"stage_id":"plan","receipt":{{"status":"succeeded"}}}}"#
        ),
    ] {
        let r = owner.post_text("/v1/workflows/next-step", &body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.body);
        assert_eq!(r.body["code"], "bad_request", "{}", r.body);
        assert!(
            r.body["message"]
                .as_str()
                .expect("message")
                .contains("duplicate_key"),
            "{}",
            r.body
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
    // The same key in two objects, and a plain receipt, pass.
    let ok = owner
        .post_text(
            "/v1/workflows/next-step",
            &next(r#"{"status":"succeeded","documents":[{"kind":"plan","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","byte_len":1,"summary":"s"}],"items":[{"id":"target-0","status":"succeeded"}],"review_issues":[{"id":"r-1"},{"id":"r-2"}]}"#),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    // A start body too.
    let r = owner
        .post_text(
            "/v1/workflows/start",
            r#"{"workflow_id":"single-issue-cycle","workflow_id":"other","issue":{"title":"t","summary":"s","labels":[]}}"#,
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
}

/// A start that declares `for_each` (body or header) starts as before:
/// the capability is passed to the cell.
#[tokio::test]
async fn a_start_declaring_for_each_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fc", "seat-fc", CellPool::Desktop)
            .await;
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    let caps: Vec<String> =
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities");
    assert!(caps.iter().any(|c| c == "for_each"), "{caps:?}");
}

/// A child the parent's token maps keeps the id it has there, even when
/// the derivation would now give another (a new token key): a key change
/// never renames a running child.
#[tokio::test]
async fn a_reask_keeps_the_id_the_token_maps_whatever_the_key() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rk", "seat-rk", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (_, child) = child_of(&spawn);
    let tokens = t.h.state.engine.tokens();
    // As if a gateway under another key had given the child this id.
    let earlier = uuid::Uuid::new_v4();
    let mut p = tokens
        .open_unchecked_expiry(parent.run_token.as_str().expect("token"))
        .expect("parent");
    p.pending_children = vec![earlier];
    parent.run_token = json!(tokens.seal(&p).expect("seal"));
    let mut c = tokens
        .open_unchecked_expiry(child.run_token.as_str().expect("token"))
        .expect("child");
    c.run_id = earlier;
    let mut child = Cursor {
        run_token: json!(tokens.seal(&c).expect("seal")),
        ..child
    };
    let again = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(
        again.body["decision"]["body"]["children"][0]["child_run_id"],
        json!(earlier.to_string())
    );
    parent.apply(&again);
    let (kind, done) = child.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(
        &owner,
        &parent,
        &json!(earlier.to_string()),
        &done.body["run_token"],
    )
    .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// A re-ask that no longer names a child of the same stage (it ended)
/// keeps it pending, so its completion proof still counts at fan-in.
#[tokio::test]
async fn a_reask_keeps_a_finished_sibling_pending() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fs", "seat-fs", CellPool::Desktop)
            .await;
    let start = owner.start_v2("fanout-review").await;
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let kids = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .clone();
    assert_eq!(kids.len(), 2);
    let cursor = |ch: &Value| Cursor {
        run_token: ch["child_run_token"].clone(),
        step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
        stage: ch["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .to_string(),
    };
    let tokens = t.h.state.engine.tokens();
    let open = |v: &Value| {
        tokens
            .open_unchecked_expiry(v.as_str().expect("token"))
            .expect("token")
    };
    // The first child ends; the cell then names only the second.
    let mut first = cursor(&kids[0]);
    let (kind, first_done) = first.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", first_done.body);
    let p = open(&parent.run_token).cell.expect("cursor");
    let second = open(&kids[1]["child_run_token"]).cell.expect("cursor");
    t.desktop[0].fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": p.elsa_instance_id,
            "bookmark_token": p.bookmark_token,
            "workflow_version": start.body["workflow_version"],
            "pack_version": start.body["pack_version"],
            "decision": {"kind": "spawn_sub_workflows", "body": {
                "stage_id": "fan", "await_all": true,
                "children": [{
                    "elsa_instance_id": second.elsa_instance_id,
                    "bookmark_token": second.bookmark_token,
                    "workflow_id": "panel-reviewer", "role": "reviewer",
                    "step": {"stage_id": "implement", "role": "reviewer",
                             "recommended_tier": "fast", "brief": "child review",
                             "acceptance_checks": [], "exact_calls": [], "max_retries": 0},
                }],
                "child_states": [{"child_run_id": second.elsa_instance_id, "state": "running"}],
            }},
        }),
    );
    let again = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(
        again.body["decision"]["body"]["children"][0]["child_run_id"],
        kids[1]["child_run_id"]
    );
    parent.apply(&again);
    let mut second_cur = cursor(&kids[1]);
    let (kind, second_done) = second_cur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", second_done.body);
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([
        {"child_run_id": kids[0]["child_run_id"], "outcome": "completed",
         "completion_proof": first_done.body["run_token"]},
        {"child_run_id": kids[1]["child_run_id"], "outcome": "completed",
         "completion_proof": second_done.body["run_token"]},
    ]);
    let joined = owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// The fixture's first example of `kind` in `list`.
fn fixture_where(f: &Value, list: &str, field: &str) -> Value {
    f[list]
        .as_array()
        .expect("list")
        .iter()
        .find(|x| x.get(field).is_some())
        .expect("example")
        .clone()
}

/// A step's `output` and `hash` (Tamma #800) reach the client unchanged;
/// one past the cell's own bounds is the cell's fault (`502`).
#[tokio::test]
async fn output_and_hash_reach_the_client_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-oh", "seat-oh", CellPool::Desktop)
            .await;
    let step = f["steps"][0].clone();
    let with = |field: &str, v: Value| {
        let mut s = f["steps"][1].clone();
        s[field] = v;
        serde_json::from_value::<tamma_brain_protocol::internal::InternalStep>(s).expect("step")
    };
    let lock = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["hash"].get("lock").is_some())
        .expect("lock")["hash"]
        .clone();
    // No client supports `sections` and `documents`, but the cell lets a flow
    // have them: the gateway passes them on, and the client refuses the step.
    let mut lists = step["output"].clone();
    lists["local"]["sections"] = json!(["intro", "plan"]);
    lists["local"]["documents"] = json!(["plan"]);
    for (field, v) in [
        ("output", step["output"].clone()),
        ("output", lists),
        ("hash", step["hash"].clone()),
        ("hash", lock),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(with(field, v.clone())));
        let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "execute", "{}", next.body);
        assert_eq!(next.body["decision"]["body"][field], v, "{field}");
    }
    let output = |edit: &dyn Fn(&mut Value)| {
        let mut o = step["output"].clone();
        edit(&mut o);
        ("output", o)
    };
    let many = |n: usize, v: Value| -> Value {
        (0..n)
            .map(|i| (format!("f{i}"), v.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    for (field, bad) in [
        output(&|o| o["report"] = many(17, json!({"bool": true}))),
        output(&|o| o["report"]["verdict"]["enum"] = json!(["a b"])),
        output(&|o| o["report"]["bad name"] = json!({"bool": true})),
        output(&|o| {
            o["report"]["verdict"]["enum"] =
                json!((0..17).map(|i| format!("v{i}")).collect::<Vec<_>>())
        }),
        output(&|o| o["result_from"] = json!("a b")),
        output(&|o| o["rules"] = json!(vec![o["rules"][0].clone(); 9])),
        output(&|o| o["rules"][0]["result"] = json!("a b")),
        output(&|o| o["local"] = many(17, json!(1))),
        output(&|o| o["local"]["summary"] = json!("x".repeat(5000))),
        // The cell's own rules (`ValidateOutputs`, `ValidateHashes`).
        output(&|o| o["local"]["summary"]["max_items"] = json!(101)),
        output(&|o| o["local"]["summary"]["max_chars"] = json!(10_001)),
        output(&|o| o["local"]["summary"]["max_items"] = json!(0)),
        output(&|o| o["local"]["summary"] = json!({})),
        output(&|o| o["local"]["summary"] = json!({"max_lines": 3})),
        output(&|o| o["local"]["sections"] = json!([])),
        output(&|o| o["local"]["sections"] = json!(["a b"])),
        output(&|o| o["local"] = json!({})),
        output(&|o| o["report"]["verdict"]["enum"] = json!([])),
        output(&|o| o["report"]["verdict"]["enum"] = json!(["good", "good"])),
        output(&|o| o["report"]["met"] = json!({"count": true, "bool": true})),
        output(&|o| o["report"]["met"] = json!({"count": false})),
        output(&|o| o["report"]["met"] = json!({})),
        output(&|o| o["report"] = json!({})),
        output(&|o| {
            let m = o.as_object_mut().expect("output");
            m.remove("report");
            m.remove("local");
        }),
        output(&|o| o["result_from"] = json!("met")),
        output(&|o| o["result_from"] = json!("missing")),
        output(&|o| o["rules"] = json!([])),
        output(&|o| o["rules"][0]["if"] = json!({"lt": ["met", "total"]})),
        output(&|o| o["rules"][0]["if"] = json!({"ne": ["met", "total"], "eq": ["met", 1]})),
        output(&|o| o["rules"][0]["if"] = json!({"ne": ["met"]})),
        output(&|o| o["rules"][0]["if"] = json!({"ne": ["missing", "total"]})),
        output(&|o| o["rules"][0]["if"] = json!({"ne": ["verdict", 1]})),
        output(&|o| o["rules"][0]["if"] = json!({"gt": ["met", -1]})),
        output(&|o| o["rules"][0]["if"] = json!({"gt": ["met", "tested"]})),
        output(&|o| o["rules"][0]["if"] = json!({"is": ["tested", 1]})),
        output(&|o| o["rules"][0]["if"] = json!({"is": ["met", true]})),
        output(&|o| o["rules"][0]["if"] = json!({"in": ["verdict", []]})),
        output(&|o| o["rules"][0]["if"] = json!({"in": ["verdict", ["other"]]})),
        output(&|o| o["rules"][0]["if"] = json!({"in": ["met", [1]]})),
        // A rule's result is the step's: one of `result_from`'s enum, or
        // `failed`.
        output(&|o| o["rules"][0]["result"] = json!("other")),
        // Engine 20's `repair_turns` is 0 to 3 (`MaxRepairTurns`).
        output(&|o| o["repair_turns"] = json!(4)),
        ("hash", json!({"match": "draft"})),
        ("hash", json!({"lock": "draft", "match": "draft"})),
        ("hash", json!({})),
        ("hash", json!({"lock": "draft", "sha256": "ab".repeat(32)})),
        ("hash", json!({"match": "draft", "sha256": "ABAB"})),
        ("hash", json!({"lock": "a b"})),
        ("hash", json!({"match": "a b"})),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(with(field, bad.clone())));
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(
            r.status,
            StatusCode::BAD_GATEWAY,
            "{field}={bad}: {}",
            r.body
        );
    }
}

/// The contract's examples keep to what a client can run: a local field has
/// `max_items`, `max_chars` or both, no name a saved step result has for
/// itself, none that is also reported, and caps within the 64 KiB kept.
#[test]
fn contract_examples_declare_output_a_client_supports() {
    // Every `output` with a report or local part, on a step or a spawn body.
    fn outputs<'a>(v: &'a Value, found: &mut Vec<&'a Value>) {
        found.extend(
            v.get("output")
                .filter(|o| o.get("report").is_some() || o.get("local").is_some()),
        );
        match v {
            Value::Object(o) => o.values().for_each(|v| outputs(v, found)),
            Value::Array(a) => a.iter().for_each(|v| outputs(v, found)),
            _ => {}
        }
    }
    let f = contract_fixture();
    let mut found = Vec::new();
    outputs(&f, &mut found);
    let none = serde_json::Map::new();
    let mut seen = 0;
    for output in found {
        let part = |name: &str| output[name].as_object().unwrap_or(&none);
        let (report, local) = (part("report"), part("local"));
        assert!(!report.contains_key("summary"));
        for name in report.keys().chain(local.keys()) {
            assert!(
                ![
                    "status",
                    "data",
                    "files",
                    "full_json_path",
                    "data_omitted_inline",
                ]
                .contains(&name.as_str()),
                "{name}"
            );
        }
        let mut most = 0;
        for (name, caps) in local {
            seen += 1;
            assert!(!report.contains_key(name), "{name}");
            let caps = caps.as_object().expect("caps, not a list of ids");
            assert!(!caps.is_empty(), "{name}");
            assert!(
                caps.keys().all(|c| c == "max_items" || c == "max_chars"),
                "{name}"
            );
            let cap = |c: &str, or: u64| caps.get(c).map_or(or, |n| n.as_u64().expect("count"));
            most += cap("max_items", 1) * cap("max_chars", 0);
        }
        assert!(most <= 64 * 1024, "{most}");
    }
    assert!(seen > 1, "a step and a spawn body with local fields");
}

/// Engine 20's `repair_turns` (0 to 3) reaches the client as the cell sent
/// it, and an answer without it stays without it; one the cell would never
/// write, even one no count holds, is the cell's fault (`502`).
#[tokio::test]
async fn repair_turns_reach_the_client_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rt", "seat-rt", CellPool::Desktop)
            .await;
    let send = |turns: Option<Value>| {
        let (f, t, owner) = (&f, &t, &owner);
        async move {
            let start = owner.start_v2("single-issue-cycle").await;
            let cur = Cursor::from_start(&start);
            let mut step = f["steps"][1].clone();
            step["output"] = f["steps"][0]["output"].clone();
            let o = step["output"].as_object_mut().expect("output");
            match turns {
                Some(n) => o.insert("repair_turns".into(), n),
                None => o.remove("repair_turns"),
            };
            t.desktop[0].fail_next_with_body(
                200,
                json!({
                    "elsa_instance_id": "inst-parent",
                    "bookmark_token": "bm-parent",
                    "workflow_version": start.body["workflow_version"],
                    "pack_version": start.body["pack_version"],
                    "decision": {"kind": "execute", "body": step},
                }),
            );
            owner
                .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
                .await
        }
    };
    assert_eq!(f["steps"][0]["output"]["repair_turns"], json!(2), "fixture");
    for n in [0, 1, 3] {
        let r = send(Some(json!(n))).await;
        assert_eq!(r.status, StatusCode::OK, "{n}: {}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["output"]["repair_turns"],
            json!(n)
        );
    }
    let r = send(None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let output = &r.body["decision"]["body"]["output"];
    assert!(output.is_object(), "{}", r.body);
    assert!(output.get("repair_turns").is_none(), "{}", r.body);
    for bad in [json!(4), json!(-1), json!(256), json!("1"), json!(1.5)] {
        let r = send(Some(bad.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{bad}: {}", r.body);
    }
}

/// A wait's `binds` (Tamma #800) reaches the client on the decision and on
/// `/v1/workflows/active`; a malformed one is the cell's fault.
#[tokio::test]
async fn binds_reach_the_client_on_the_wait_and_active() {
    let f = contract_fixture();
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-bd", "seat-bd").await;
    let example = f["waits"]["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .find(|w| w.get("binds").is_some())
        .expect("binds")
        .clone();
    let start = |thread: &str| {
        owner.post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {"device_id": "dev-1", "thread_id": thread, "origin": "chat"}
            }),
        )
    };
    let started = start("thread-bound").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
        serde_json::from_value(example.clone()).expect("wait");
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);
    assert_eq!(next.body["decision"]["body"]["binds"], example["binds"]);
    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-bound"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let runs = active.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{}", active.body);
    assert_eq!(
        runs[0]["wait"]["binds"], example["binds"],
        "{}",
        active.body
    );

    for bad in [
        json!({"name": "a b", "sha256": example["binds"]["sha256"]}),
        json!({"name": "draft", "sha256": "abab"}),
    ] {
        let started = start("thread-bad").await;
        let cur = Cursor::from_start(&started);
        let mut w = example.clone();
        w["binds"] = bad.clone();
        let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
            serde_json::from_value(w).expect("wait");
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{bad}: {}", r.body);
    }
}

/// A start's `inputs` (Tamma #800) reach the cell unchanged, and a start
/// without them carries none. Ones past the cell's bounds are refused
/// before the cell with its own code.
#[tokio::test]
async fn start_inputs_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-in", "seat-in", CellPool::Desktop)
            .await;
    let inputs = fixture_where(&f, "start_requests", "inputs")["inputs"].clone();
    let body = |inputs: Option<Value>| {
        let mut b = json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"});
        if let Some(i) = inputs {
            b["inputs"] = i;
        }
        b
    };
    for given in [Some(inputs.clone()), None] {
        let r = owner.post("/v1/workflows/start", body(given.clone())).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
        match &given {
            Some(i) => assert_eq!(&hit.body["inputs"], i),
            None => assert!(hit.body.get("inputs").is_none(), "{}", hit.body),
        }
    }
    let before = t.desktop[0].hits_on(PATH_START).len();
    let many: serde_json::Map<String, Value> =
        (0..17).map(|i| (format!("in{i}"), json!("v"))).collect();
    for bad in [
        json!({"size": "a b"}),
        json!({"bad name": "large"}),
        Value::Object(many),
    ] {
        let r = owner
            .post("/v1/workflows/start", body(Some(bad.clone())))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.body);
        assert!(
            r.body["message"]
                .as_str()
                .expect("message")
                .contains("invalid_inputs"),
            "{}",
            r.body
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_START).len(), before);
}

/// A receipt's `report` and `hashes` (Tamma #800) reach the cell unchanged;
/// ones past the cell's bounds are refused before the cell with its codes.
#[tokio::test]
async fn receipt_report_and_hashes_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rh", "seat-rh", CellPool::Desktop)
            .await;
    let example = fixture_where(&f, "receipts", "report");
    let mut r = receipt(&["plan"]);
    r["report"] = example["report"].clone();
    r["hashes"] = example["hashes"].clone();
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, r)
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
    assert_eq!(hit.body["receipt"]["report"], example["report"]);
    assert_eq!(hit.body["receipt"]["hashes"], example["hashes"]);

    let sha = example["hashes"]["draft"].clone();
    let many = |n: usize, v: Value| -> Value {
        (0..n)
            .map(|i| (format!("f{i}"), v.clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for (field, bad, code) in [
        ("report", json!({"verdict": "a b"}), "invalid_report"),
        ("report", json!({"bad name": true}), "invalid_report"),
        ("report", json!({"met": 1_000_001}), "invalid_report"),
        ("report", many(17, json!(true)), "invalid_report"),
        ("hashes", json!({"draft": "ABAB"}), "invalid_hashes"),
        ("hashes", json!({"bad name": sha}), "invalid_hashes"),
        ("hashes", many(5, sha.clone()), "invalid_hashes"),
        // Values the typed parse refuses get the cell's code too.
        ("report", json!({"met": -1}), "invalid_report"),
        ("report", json!({"met": 1.5}), "invalid_report"),
        ("report", json!({"met": [1]}), "invalid_report"),
        (
            "items",
            json!([{"id": "target-0", "status": "done"}]),
            "invalid_items",
        ),
        (
            "items",
            json!([{"id": "target-0", "status": "failed", "reason_code": "oops"}]),
            "invalid_items",
        ),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r[field] = bad.clone();
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::BAD_REQUEST, "{bad}: {}", next.body);
        assert_eq!(next.body["code"], "bad_request", "{bad}: {}", next.body);
        assert_eq!(
            next.body["message"],
            format!("bad request: {code}"),
            "{bad}: {}",
            next.body
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
    // `/v1/workflows/evaluate` checks the same bounds before the cell.
    let start = owner.start_v2("single-issue-cycle").await;
    let mut r = receipt(&["plan"]);
    r["hashes"] = many(5, sha.clone());
    let before = t.desktop[0].hits_on(PATH_EVALUATE).len();
    let e = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": start.body["run_token"], "kind": "ambiguity",
                   "autonomy": "guided", "receipt": r}),
        )
        .await;
    assert_eq!(e.status, StatusCode::BAD_REQUEST, "{}", e.body);
    assert_eq!(
        e.body["message"], "bad request: invalid_hashes",
        "{}",
        e.body
    );
    assert_eq!(t.desktop[0].hits_on(PATH_EVALUATE).len(), before);
}

/// Drives `subflow-parent` to its spawn and its child one step on, staying
/// at a step: the parent's cursor, the child's id and the child's cursor
/// after that step.
async fn child_one_step_on(t: &Topology, owner: &Client<'_>) -> (Cursor, Value, Cursor) {
    let f = contract_fixture();
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (child_id, mut child) = child_of(&spawn);
    let mut again_red = f["steps"][1].clone();
    again_red["stage_id"] = json!("red");
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(again_red).expect("step"),
    ));
    let (kind, moved) = child.step(owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    (parent, child_id, child)
}

/// Re-asks `parent` (respond with `resume_state`).
async fn reask(owner: &Client<'_>, parent: &Cursor) -> Resp {
    owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await
}

/// Tamma #798's re-ask after the child has advanced: the gateway mints the
/// child's token at the child's own position (the step after its
/// high-water mark, its receipt chain and its count), kept with the mark,
/// and the cell's current step. That token works, and the child's
/// completion counts at fan-in.
#[tokio::test]
async fn a_reask_after_the_child_advanced_mints_its_token_where_it_is() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ad", "seat-ad", CellPool::Desktop)
            .await;
    let (mut parent, child_id, held) = child_one_step_on(&t, &owner).await;
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let body = &again.body["decision"]["body"];
    assert_eq!(
        body["children"][0]["child_run_id"], child_id,
        "{}",
        again.body
    );
    let (_, mut minted) = child_of(&again);
    assert_eq!(minted.step_seq, held.step_seq, "{}", again.body);
    let tokens = t.h.state.engine.tokens();
    let open = |v: &Value| {
        tokens
            .open_unchecked_expiry(v.as_str().expect("token"))
            .expect("token")
    };
    let (m, h) = (open(&minted.run_token), open(&held.run_token));
    assert_eq!(
        (
            m.step_seq,
            m.prev_receipt_hash,
            m.total_steps,
            m.run_started_ms
        ),
        (
            h.step_seq,
            h.prev_receipt_hash,
            h.total_steps,
            h.run_started_ms
        )
    );
    parent.apply(&again);

    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(&owner, &parent, &child_id, &done.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(
        joined.body["decision"]["kind"], "complete",
        "{}",
        joined.body
    );
}

/// The answer to a child's step is lost, and its replay has expired while
/// its high-water mark has not: the old token is stale for good. A re-ask
/// of the parent gives a token where the child is, and the run goes on.
#[tokio::test]
async fn a_lost_answer_is_recovered_by_a_reask() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-la", "seat-la", CellPool::Desktop)
            .await;
    let f = contract_fixture();
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (child_id, child) = child_of(&spawn);
    let mut again_red = f["steps"][1].clone();
    again_red["stage_id"] = json!("red");
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(again_red).expect("step"),
    ));
    // The answer never reaches the client.
    let lost = owner
        .next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(lost.status, StatusCode::OK, "{}", lost.body);
    // Past the replay window (15 minutes here), within the mark's.
    t.h.advance(16 * 60_000);
    let retried = owner
        .next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(retried.status, StatusCode::CONFLICT, "{}", retried.body);

    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(
        again.body["decision"]["body"]["children"][0]["child_run_id"],
        child_id
    );
    let (_, mut minted) = child_of(&again);
    assert_eq!(minted.step_seq, child.step_seq + 1);
    parent.apply(&again);
    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(&owner, &parent, &child_id, &done.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

use std::sync::atomic::Ordering::Relaxed;
use tamma_brain_core::store::{
    IdemKey, IdemOutcome, IdempotencyStore, InMemoryIdempotencyStore, Op, PositionWrite, RunHead,
    RunMark, RunPosition, StoreUnavailable,
};

/// What a held step write does to the run's position.
enum Held {
    Set(RunPosition),
    Clear,
    End,
}

/// A step write held back: the cell has moved, the store not yet.
type HeldWrite = (IdemKey, [u8; 32], Arc<[u8]>, Held, u64);

/// A run (its scope) and the terminal record it reads.
type PlantedRecord = ([u8; 16], Arc<[u8]>);

/// The in-memory store, scripted to fail or lag as Redis can: reads of a
/// run's mark that fail, step writes that fail or land late, and a read
/// that returns what the test says (a torn read).
struct ScriptedStore {
    inner: InMemoryIdempotencyStore,
    fail_marks: std::sync::atomic::AtomicBool,
    fail_writes: std::sync::atomic::AtomicBool,
    fail_high_water: std::sync::atomic::AtomicBool,
    hold_writes: std::sync::atomic::AtomicBool,
    /// Writes under a request id (`client_request_id`) fail.
    fail_request_id_writes: std::sync::atomic::AtomicBool,
    held: std::sync::Mutex<Vec<HeldWrite>>,
    read_as: std::sync::Mutex<Option<RunMark>>,
    /// The next terminal-record read finds none (it ran before another
    /// request's claim landed).
    miss_terminal_once: std::sync::atomic::AtomicBool,
    /// The terminal record this run reads instead of its own.
    terminal_as: std::sync::Mutex<Option<PlantedRecord>>,
}

impl ScriptedStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryIdempotencyStore::new(15 * 60_000),
            fail_marks: false.into(),
            fail_writes: false.into(),
            fail_high_water: false.into(),
            hold_writes: false.into(),
            fail_request_id_writes: false.into(),
            held: Default::default(),
            read_as: Default::default(),
            miss_terminal_once: false.into(),
            terminal_as: Default::default(),
        })
    }

    /// Lands the held writes, in order.
    fn release(&self) {
        self.hold_writes.store(false, Relaxed);
        for (key, fp, body, pos, now) in std::mem::take(&mut *self.held.lock().expect("lock")) {
            let write = match &pos {
                Held::Set(p) => PositionWrite::Set(p),
                Held::Clear => PositionWrite::Clear,
                Held::End => PositionWrite::End,
            };
            assert_eq!(
                self.inner.store_at(key, fp, body, write, now),
                IdemOutcome::Miss,
                "a held step write lands: nothing else took its step"
            );
        }
    }
}

impl IdempotencyStore for ScriptedStore {
    fn lookup(&self, key: &IdemKey, fingerprint: &[u8; 32], now_ms: u64) -> IdemOutcome {
        self.inner.lookup(key, fingerprint, now_ms)
    }
    fn store_at(
        &self,
        key: IdemKey,
        fingerprint: [u8; 32],
        body: Arc<[u8]>,
        position: PositionWrite<'_>,
        now_ms: u64,
    ) -> IdemOutcome {
        if self.fail_writes.load(Relaxed)
            || (self.fail_request_id_writes.load(Relaxed)
                && key.op == Op::Respond
                && key.step_seq == 0)
        {
            return IdemOutcome::Unavailable;
        }
        if self.hold_writes.load(Relaxed) {
            let held = match position {
                PositionWrite::Set(p) => Some(Held::Set(p.clone())),
                PositionWrite::Clear => Some(Held::Clear),
                PositionWrite::End => Some(Held::End),
                PositionWrite::Keep => None,
            };
            if let Some(pos) = held {
                self.held
                    .lock()
                    .expect("lock")
                    .push((key, fingerprint, body, pos, now_ms));
                return IdemOutcome::Miss;
            }
        }
        self.inner
            .store_at(key, fingerprint, body, position, now_ms)
    }
    fn high_water(&self, scope: &[u8; 16], now_ms: u64) -> Result<Option<u32>, StoreUnavailable> {
        if self.fail_high_water.load(Relaxed) {
            return Err(StoreUnavailable);
        }
        self.inner.high_water(scope, now_ms)
    }
    fn run_mark(&self, scope: &[u8; 16], now_ms: u64) -> Result<RunMark, StoreUnavailable> {
        if self.fail_marks.load(Relaxed) {
            return Err(StoreUnavailable);
        }
        if let Some(m) = self.read_as.lock().expect("lock").take() {
            return Ok(m);
        }
        self.inner.run_mark(scope, now_ms)
    }
    fn clear_positions(&self, scopes: &[[u8; 16]]) -> Result<(), StoreUnavailable> {
        self.inner.clear_positions(scopes)
    }
    fn head(&self, scope: &[u8; 16]) -> Result<Option<RunHead>, StoreUnavailable> {
        self.inner.head(scope)
    }
    fn head_note(
        &self,
        scope: &[u8; 16],
        token: &str,
        since: u64,
    ) -> Result<bool, StoreUnavailable> {
        self.inner.head_note(scope, token, since)
    }
    fn head_renew(
        &self,
        scope: &[u8; 16],
        token: &str,
        since: u64,
    ) -> Result<bool, StoreUnavailable> {
        self.inner.head_renew(scope, token, since)
    }
    fn head_raise(&self, scope: &[u8; 16], since: u64) -> Result<(), StoreUnavailable> {
        self.inner.head_raise(scope, since)
    }
    fn head_drop(&self, scope: &[u8; 16]) -> Result<(), StoreUnavailable> {
        self.inner.head_drop(scope)
    }
    fn terminal(&self, scope: &[u8; 16]) -> Result<Option<Arc<[u8]>>, StoreUnavailable> {
        if let Some((of, record)) = self.terminal_as.lock().expect("lock").clone() {
            if of == *scope {
                return Ok(Some(record));
            }
        }
        if self.miss_terminal_once.swap(false, Relaxed) {
            return Ok(None);
        }
        self.inner.terminal(scope)
    }
    fn claim_terminal(
        &self,
        scope: &[u8; 16],
        record: Arc<[u8]>,
    ) -> Result<Arc<[u8]>, StoreUnavailable> {
        self.inner.claim_terminal(scope, record)
    }
    fn purge_expired(&self, now_ms: u64) -> usize {
        self.inner.purge_expired(now_ms)
    }
}

/// A topology whose gateway uses `store`.
async fn scripted_topology(store: &Arc<ScriptedStore>, id: Option<ReplicaIdentity>) -> Topology {
    topology_opts(
        &["desktop-cell-1"],
        &["saas-cell-1"],
        None,
        true,
        Options {
            idempotency: Some(store.clone()),
            replica: id,
            ..Options::default()
        },
    )
    .await
}

/// The parts of a child token a re-ask must get right.
fn place_of(h: &Harness, token: &Value) -> (u32, [u8; 32], u32, u64) {
    let c = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(token.as_str().expect("token"))
        .expect("token");
    (
        c.step_seq,
        c.prev_receipt_hash,
        c.total_steps,
        c.run_started_ms,
    )
}

fn scope_of(child_id: &Value) -> [u8; 16] {
    *uuid::Uuid::parse_str(child_id.as_str().expect("id"))
        .expect("uuid")
        .as_bytes()
}

/// The child's next step, scripted to stay at a step (stage `red` again).
fn child_stays_at_a_step(t: &Topology) {
    let mut again_red = contract_fixture()["steps"][1].clone();
    again_red["stage_id"] = json!("red");
    t.desktop[0].next_step_with(InternalCellDecision::Execute(
        serde_json::from_value(again_red).expect("step"),
    ));
}

/// Asserts a re-ask is the retryable 503 and carries no token at all.
fn assert_retry_later(r: &Resp) {
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["code"], "unavailable", "{}", r.body);
    assert!(r.body["retry_after_ms"].as_u64().is_some(), "{}", r.body);
    assert!(r.body.get("run_token").is_none(), "{}", r.body);
    assert!(
        !r.body.to_string().contains("child_run_token"),
        "{}",
        r.body
    );
}

/// Replica B steps a child on while replica A re-asks its parent, in both
/// orders the two can interleave. Whenever the cell's bookmark and the
/// stored position disagree, the re-ask is a retryable 503; once they
/// agree, the minted token is exactly where B left the child, and works.
#[tokio::test]
async fn a_reask_racing_a_step_on_another_replica_never_mixes_two_positions() {
    let id = ReplicaIdentity::generate();
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, Some(id.clone())).await;
    let b = t.replica_with(id, Some(store.clone()));
    let owner =
        t.h.client_on("tenant-rc", "seat-rc", CellPool::Desktop)
            .await;
    let owner_b = Client {
        h: &b,
        bearer: owner.bearer.clone(),
        device: owner.device.clone(),
        device_id: owner.device_id.clone(),
    };
    assert_eq!(owner_b.register().await.status, StatusCode::CREATED);

    // 1. B's step reaches the cell, and its write lands only later: the
    // cell has the new bookmark, the store the old position.
    let (mut parent, child_id, mut child) = child_one_step_on(&t, &owner).await;
    child_stays_at_a_step(&t);
    store.hold_writes.store(true, Relaxed);
    let (kind, moved) = child.step(&owner_b, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    assert_retry_later(&reask(&owner, &parent).await);
    store.release();
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (got_id, mut minted) = child_of(&again);
    assert_eq!(got_id, child_id);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
    parent.apply(&again);
    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(&owner, &parent, &child_id, &done.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);

    // 2. The cell answers A's re-ask from before B's step, and B's write
    // lands before A reads the store: the old bookmark, the new position.
    let (mut parent, child_id, mut child) = child_one_step_on(&t, &owner).await;
    child_stays_at_a_step(&t);
    let (kind, moved) = child.step(&owner_b, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    t.desktop[0].stale_reask_once();
    assert_retry_later(&reask(&owner, &parent).await);
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (got_id, mut minted) = child_of(&again);
    assert_eq!(got_id, child_id);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
    parent.apply(&again);
    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
}

/// A child parked past every TTL (a cell run can wait on a person with no
/// deadline): its high-water mark has expired, its position has not, and a
/// re-ask mints its token where it is. Should both records be gone, the
/// re-ask is a 503, never the child's first step on a fresh chain.
#[tokio::test]
async fn a_child_parked_past_every_ttl_is_never_minted_at_its_first_step() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-pk", "seat-pk", CellPool::Desktop)
            .await;
    let (mut parent, child_id, child) = child_one_step_on(&t, &owner).await;
    t.h.advance(49 * 3_600_000);
    let owner = owner.refreshed();
    store.purge_expired(t.h.now());
    let scope = scope_of(&child_id);
    // The mark has expired; the kept position is the floor.
    assert_eq!(
        store
            .inner
            .run_mark(&scope, t.h.now())
            .expect("mark")
            .high_water,
        None
    );
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (_, minted) = child_of(&again);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
    // Both records gone: no first token on a new chain (asked with the
    // parent's newest token, which keeps the bookmark the child was
    // spawned at).
    parent.apply(&again);
    store.clear_positions(&[scope]).expect("clear");
    assert_retry_later(&reask(&owner, &parent).await);
}

/// What a read of the mark and the position may return when it is not one
/// write's result: anything that does not put the child at the cell's
/// bookmark is a 503, and no missing record counts as a fresh child.
#[tokio::test]
async fn a_torn_or_partial_read_never_counts_as_a_fresh_child() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-tr", "seat-tr", CellPool::Desktop)
            .await;
    let (parent, child_id, child) = child_one_step_on(&t, &owner).await;
    let real = store
        .inner
        .run_mark(&scope_of(&child_id), t.h.now())
        .expect("mark");
    let pos = real.position.clone().expect("position");
    let elsewhere = RunPosition {
        bookmark: [9; 16],
        ..pos.clone()
    };
    for (case, read) in [
        ("nothing", RunMark::default()),
        (
            "a mark, no position",
            RunMark {
                high_water: real.high_water,
                position: None,
            },
        ),
        (
            "a position at another bookmark",
            RunMark {
                high_water: None,
                position: Some(elsewhere),
            },
        ),
        (
            "a mark past its position",
            RunMark {
                high_water: Some(pos.answered + 1),
                position: Some(pos.clone()),
            },
        ),
    ] {
        *store.read_as.lock().expect("lock") = Some(read);
        let r = reask(&owner, &parent).await;
        assert_eq!(
            r.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{case}: {}",
            r.body
        );
        assert_retry_later(&r);
    }
    // The position alone, at the cell's bookmark, is where the child is.
    *store.read_as.lock().expect("lock") = Some(RunMark {
        high_water: None,
        position: Some(pos),
    });
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (_, minted) = child_of(&again);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
}

/// The store failing to record an answer the cell gave is a retryable 503,
/// not a 409 that claims another receipt won the step.
#[tokio::test]
async fn a_store_write_failure_is_a_retryable_503_not_a_conflict() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-wf", "seat-wf", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    store.fail_writes.store(true, Relaxed);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["code"], "unavailable", "{}", r.body);
    assert!(r.body["retry_after_ms"].as_u64().is_some(), "{}", r.body);
}

/// Tamma's bridge answers a resume with the step a run is at, under the
/// same bookmark. That re-emission takes no step: it claims nothing and
/// moves no position, and its token is the one it was given, step for
/// step. So whichever of a resume (replica A) and the step's receipt
/// (replica B) comes first, the receipt is answered, and the child is
/// never left with a token nothing can use.
#[tokio::test]
async fn a_resume_that_reemits_a_step_never_takes_it_from_its_receipt() {
    let id = ReplicaIdentity::generate();
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, Some(id.clone())).await;
    let b = t.replica_with(id, Some(store.clone()));
    let owner =
        t.h.client_on("tenant-re", "seat-re", CellPool::Desktop)
            .await;
    let owner_b = Client {
        h: &b,
        bearer: owner.bearer.clone(),
        device: owner.device.clone(),
        device_id: owner.device_id.clone(),
    };
    assert_eq!(owner_b.register().await.status, StatusCode::CREATED);
    let resume = |c: &Cursor| json!({"run_token": c.run_token, "resume_state": "suspended"});

    // 1. The resume first: the step, again, with nothing claimed.
    let (mut parent, child_id, child) = child_one_step_on(&t, &owner).await;
    let scope = scope_of(&child_id);
    let before = store.inner.run_mark(&scope, t.h.now()).expect("mark");
    let again = owner.respond(resume(&child)).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.body["decision"]["kind"], "execute", "{}", again.body);
    let mut reemitted = child.clone();
    reemitted.apply(&again);
    assert_eq!(reemitted.step_seq, child.step_seq);
    assert_eq!(
        place_of(&t.h, &reemitted.run_token),
        place_of(&t.h, &child.run_token)
    );
    assert_eq!(
        store.inner.run_mark(&scope, t.h.now()).expect("mark"),
        before,
        "a re-emission claims nothing and moves no position"
    );
    // The receipt for that step, on B, is answered, with either token.
    child_stays_at_a_step(&t);
    let mut moved = reemitted.clone();
    let (kind, r) = moved.step(&owner_b, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
    // The parent's re-ask finds the child where B left it.
    let asked = reask(&owner, &parent).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    let (_, mut minted) = child_of(&asked);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &moved.run_token)
    );
    parent.apply(&asked);
    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);

    // 2. The receipt first: the resume of that step is stale, and nothing
    // it could return would work.
    let (parent, _, child) = child_one_step_on(&t, &owner).await;
    child_stays_at_a_step(&t);
    let mut moved = child.clone();
    let (kind, r) = moved.step(&owner_b, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
    let late = owner.respond(resume(&child)).await;
    assert_eq!(late.status, StatusCode::CONFLICT, "{}", late.body);
    assert!(late.body.get("run_token").is_none(), "{}", late.body);
    let asked = reask(&owner, &parent).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    let (_, minted) = child_of(&asked);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &moved.run_token)
    );

    // 3. The resume reaches the cell first, and its reply comes back only
    // after B's receipt took the step. The re-emitted token is already
    // used: the resume gets a conflict to re-ask on, and no token.
    let (parent, _, child) = child_one_step_on(&t, &owner).await;
    child_stays_at_a_step(&t);
    t.desktop[0].delay_next_respond_reply(Duration::from_millis(400));
    let mut moved = child.clone();
    let (late, (kind, r)) = tokio::join!(owner.respond(resume(&child)), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        moved.step(&owner_b, receipt(&["test_report"])).await
    });
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(late.status, StatusCode::CONFLICT, "{}", late.body);
    assert!(late.body.get("run_token").is_none(), "{}", late.body);
    let asked = reask(&owner, &parent).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);
    let (_, minted) = child_of(&asked);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &moved.run_token)
    );
}

/// A resume carries no answer, so it never takes a step. Here a child's
/// last receipt has ended it in the cell, and its write has not landed
/// when a resume of the same step comes in; the bridge answers that
/// resume with the run's ending (a replayable ending). The resume gets a
/// conflict and no token or proof, and the receipt's write still lands,
/// so a retry of the receipt is its own answer again.
#[tokio::test]
async fn a_resume_never_takes_the_step_a_delayed_receipt_ended() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-dr", "seat-dr", CellPool::Desktop)
            .await;
    t.desktop[0].replay_endings(true);
    let (_parent, child_id, child) = child_one_step_on(&t, &owner).await;
    let scope = scope_of(&child_id);
    let send = || {
        owner.next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
    };
    store.hold_writes.store(true, Relaxed);
    let done = send().await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "complete", "{}", done.body);

    let late = owner
        .respond(json!({"run_token": child.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(late.status, StatusCode::CONFLICT, "{}", late.body);
    assert!(late.body.get("run_token").is_none(), "{}", late.body);
    assert!(late.body.get("decision").is_none(), "{}", late.body);

    store.release();
    assert_eq!(
        store.inner.high_water(&scope, t.h.now()).expect("mark"),
        Some(child.step_seq as u32)
    );
    let again = send().await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(
        again
            .headers
            .get(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER)
            .map(|v| v.as_bytes()),
        Some(&b"true"[..])
    );
    assert!(again.raw == done.raw, "the receipt's own answer");
}

/// A resume is a read: the same resume sent twice with one
/// `client_request_id` is answered fresh both times, from the cell (it is
/// never cached under its request id, and never a replay), and takes no
/// step. Once a receipt has answered that step and ended the run, the
/// resume gets that ending.
#[tokio::test]
async fn a_repeated_resume_is_answered_fresh_each_time() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-rr", "seat-rr", CellPool::Desktop)
            .await;
    let (_parent, child_id, child) = child_one_step_on(&t, &owner).await;
    let scope = scope_of(&child_id);
    let before = store.inner.run_mark(&scope, t.h.now()).expect("mark");
    let ask = || {
        owner.respond(
            json!({"run_token": child.run_token, "resume_state": "suspended",
                             "client_request_id": "resume-1"}),
        )
    };
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let first = ask().await;
    let again = ask().await;
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked + 2);
    for r in [&first, &again] {
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["kind"], "execute", "{}", r.body);
        assert!(!replayed(r), "{}", r.body);
    }
    assert_eq!(
        store.inner.run_mark(&scope, t.h.now()).expect("mark"),
        before,
        "a resume takes nothing"
    );
    let mut c = child.clone();
    c.apply(&again);
    let (kind, r) = c.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", r.body);
    // The receipt ended the run: a resume now gets that ending.
    let ended = ask().await;
    assert!(ended.raw == r.raw, "{}", ended.body);
    assert!(!replayed(&ended), "{}", ended.body);
}

fn replayed(r: &Resp) -> bool {
    r.headers
        .get(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER)
        .is_some_and(|v| v.as_bytes() == b"true")
}
/// A step's answer is lost and its token expires before the client sends
/// the step again. Within the replay window the cached answer is still
/// served: the token's seal and seat binding are checked, its expiry is
/// not. Anything not served from the cache still needs a live token.
#[tokio::test]
async fn a_lost_answer_is_replayed_after_its_token_expired_within_the_window() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-xw", "seat-xw", CellPool::Desktop)
            .await;
    let (_parent, _child_id, child) = child_one_step_on(&t, &owner).await;
    async fn step_of(o: &Client<'_>, c: &Cursor, what: &[&str]) -> Resp {
        o.next(&c.run_token, c.step_seq, &c.stage, receipt(what))
            .await
    }
    let send = |o, what| step_of(o, &child, what);
    // The step keeps the run going (an ended run's ending is served to
    // any of its tokens, whatever their age).
    child_stays_at_a_step(&t);
    t.h.advance(59 * 60_000);
    let owner = owner.refreshed();
    let lost = send(&owner, &["test_report"]).await;
    assert_eq!(lost.status, StatusCode::OK, "{}", lost.body);
    // The step token (an hour) has expired; the answer (15 min) is kept.
    t.h.advance(2 * 60_000);
    let owner = owner.refreshed();
    let again = send(&owner, &["test_report"]).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(again.raw == lost.raw, "the cached answer");
    assert_eq!(
        again
            .headers
            .get(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER)
            .map(|v| v.as_bytes()),
        Some(&b"true"[..])
    );
    // A different receipt is not a replay: within the window it is `409 conflict`.
    let other = send(&owner, &["summary"]).await;
    assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.body);
    assert_eq!(other.body["code"], "conflict", "{}", other.body);
    // Another seat never gets the cached answer.
    let stranger =
        t.h.client_on("tenant-xw", "seat-other", CellPool::Desktop)
            .await;
    let r = send(&stranger, &["test_report"]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    // Past the replay window the step is stale (`409 stale_step`).
    t.h.advance(16 * 60_000);
    let owner = owner.refreshed();
    let stale = send(&owner, &["test_report"]).await;
    assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.body);
    assert_eq!(stale.body["code"], "stale_step", "{}", stale.body);
}

/// A child that spawned children of its own is not at a step, so the
/// bridge's re-ask of its parent names it only in `child_states`, as
/// `running`. The gateway mints no token for it and invents none (a known
/// exception, like a child waiting for a person: a lost answer to that
/// child's own spawn is not recovered through its parent).
#[tokio::test]
async fn a_reask_names_a_child_running_its_own_children_with_no_token() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ns", "seat-ns", CellPool::Desktop)
            .await;
    let (parent, child_id, _child) = child_one_step_on(&t, &owner).await;
    t.desktop[0].reask_child_nested(true);
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let body = &again.body["decision"]["body"];
    assert_eq!(body["children"], json!([]), "{}", again.body);
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": child_id, "state": "running"}])
    );
    assert!(
        !again.body.to_string().contains("child_run_token"),
        "{}",
        again.body
    );
}

/// A child completed through its receipt, and a cancel comes with its
/// token from before that step while the receipt's write has not landed.
/// `complete` is an ending only a receipt produces, so the cancel is
/// `409 instance_finished` and seals nothing: only the receipt's proof
/// passes fan-in. A run the cell ended on its own gets one proof, sealed
/// from its kept position, whichever of its tokens asks.
#[tokio::test]
async fn a_cancel_never_seals_a_second_proof_for_a_finished_child() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-cf", "seat-cf", CellPool::Desktop)
            .await;
    // The child's last receipt completes it in the cell, and its write
    // lands late: the cancel comes in between, with the mark still behind.
    let (parent, child_id, child) = child_one_step_on(&t, &owner).await;
    store.hold_writes.store(true, Relaxed);
    let mut done = child.clone();
    let (kind, completed) = done.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", completed.body);
    let cancels = t.desktop[0].hits_on(PATH_CANCEL).len();
    let late = cancel(&owner, &child.run_token).await;
    assert_eq!(t.desktop[0].hits_on(PATH_CANCEL).len(), cancels + 1);
    assert_eq!(late.status, StatusCode::CONFLICT, "{}", late.body);
    assert_eq!(late.body["code"], "instance_finished", "{}", late.body);
    assert!(late.body.get("run_token").is_none(), "{}", late.body);
    store.release();
    let joined = fan_in(&owner, &parent, &child_id, &completed.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);

    // The cell's own ending, sent with a token from before a step that was
    // answered: the run's one proof, sealed from its kept position, the
    // same as its newest token gets.
    let (_parent, _, child) = child_one_step_on(&t, &owner).await;
    child_stays_at_a_step(&t);
    let mut moved = child.clone();
    let (kind, r) = moved.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
    t.desktop[0].end_children_with(halt(HaltCode::WaitExpired));
    let old = cancel(&owner, &child.run_token).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    let newest = cancel(&owner, &moved.run_token).await;
    assert!(old.raw == newest.raw, "{} {}", old.body, newest.body);

    // The cell's own ending (here its wait timer), cancelled with the
    // newest token: the ending and its proof.
    let (parent, child_id, child) = child_one_step_on(&t, &owner).await;
    t.desktop[0].cancel_next_with(InternalCellDecision::Halt(HaltReason {
        code: HaltCode::WaitExpired,
        message: "the wait expired".into(),
        reason_code: None,
        open_actions: Vec::new(),
    }));
    let ended = cancel(&owner, &child.run_token).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", ended.body);
    assert_eq!(ended.body["decision"]["body"]["code"], "wait_expired");
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{
        "child_run_id": child_id,
        "outcome": "halted",
        "completion_proof": ended.body["run_token"],
    }]);
    let joined = owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// Two replicas get resumes with one `client_request_id` at the same
/// time. Both reach the cell and both are answered from it: a resume is
/// never cached, so neither is a replay, and a different resume under the
/// same id is no conflict.
#[tokio::test]
async fn concurrent_resumes_with_one_request_id_are_each_answered() {
    let id = ReplicaIdentity::generate();
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, Some(id.clone())).await;
    let b = t.replica_with(id, Some(store.clone()));
    let owner =
        t.h.client_on("tenant-cr", "seat-cr", CellPool::Desktop)
            .await;
    let owner_b = Client {
        h: &b,
        bearer: owner.bearer.clone(),
        device: owner.device.clone(),
        device_id: owner.device_id.clone(),
    };
    assert_eq!(owner_b.register().await.status, StatusCode::CREATED);
    let (_parent, _child_id, child) = child_one_step_on(&t, &owner).await;
    let resume = |state: &str| {
        json!({"run_token": child.run_token, "resume_state": state,
               "client_request_id": "resume-1"})
    };
    for (a, b) in [("suspended", "suspended"), ("suspended", "interrupted")] {
        let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
        // Both wait in the cell until both have arrived: they overlap.
        t.desktop[0].rendezvous(2);
        let (x, y) = tokio::join!(owner.respond(resume(a)), owner_b.respond(resume(b)));
        assert_eq!(
            t.desktop[0].hits_on(PATH_RESPOND).len(),
            asked + 2,
            "both reached the cell"
        );
        for r in [&x, &y] {
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
            assert_eq!(r.body["decision"]["kind"], "execute", "{}", r.body);
            assert!(!replayed(r), "{}", r.body);
        }
    }
}
/// A parent's re-ask is a resume, so it is never cached: asked again with
/// the same `client_request_id` after its child moved on, it mints the
/// child where it is now, never the token it handed out before.
#[tokio::test]
async fn a_reask_with_one_request_id_always_gives_the_child_where_it_is() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-ck", "seat-ck", CellPool::Desktop)
            .await;
    let (parent, _child_id, _child) = child_one_step_on(&t, &owner).await;
    let ask = || {
        owner.respond(
            json!({"run_token": parent.run_token, "resume_state": "suspended",
                             "client_request_id": "reask-1"}),
        )
    };
    let first = ask().await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let (_, mut handed) = child_of(&first);
    child_stays_at_a_step(&t);
    let (kind, moved) = handed.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    let again = ask().await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(!replayed(&again), "{}", again.body);
    let (_, minted) = child_of(&again);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &handed.run_token)
    );
}

/// The parent of a `sub_flow` at a wait for a person, at its first stage.
async fn parent_at_a_wait(t: &Topology, owner: &Client<'_>) -> Value {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-plan-1".into(),
        stage_id: parent.stage.clone(),
        kind: HumanWaitKind::PlanDecision,
        reason_code: None,
        question: "Go on?".into(),
        options: vec![WaitOption {
            id: "go".into(),
            label: "Go on".into(),
            orchestrator: false,
            approves: false,
            action_key: None,
        }],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
    let (kind, r) = parent.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", r.body);
    r.body["run_token"].clone()
}

/// An approval that starts a child is retried with its request id after
/// the child has moved on: the original answer comes back as it was, as a
/// replay, child token included. The client keeps its newer tokens.
#[tokio::test]
async fn a_retried_approval_replays_its_answer_as_it_was() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-ap", "seat-ap", CellPool::Desktop)
            .await;
    let waiting = parent_at_a_wait(&t, &owner).await;
    t.desktop[0].wait_answer_spawns(true);
    let approve = || {
        owner.respond(
            json!({"run_token": waiting, "wait_id": "wait-plan-1", "choice": "go",
                             "answered_by": "user", "client_request_id": "approve-1"}),
        )
    };
    let first = approve().await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(
        first.body["decision"]["kind"], "spawn_sub_workflows",
        "{}",
        first.body
    );
    let (_, mut child) = child_of(&first);
    child_stays_at_a_step(&t);
    let (kind, moved) = child.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let again = approve().await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(replayed(&again), "{}", again.body);
    assert!(again.raw == first.raw, "the answer as it was");
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked);
}

/// The step an answer takes is recorded, and only the write under its
/// request id fails: the answer is a retryable `503`. The retry, with the
/// same request, is the recorded answer, as a replay.
#[tokio::test]
async fn a_lost_request_id_write_is_a_503_and_the_retry_replays() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-lr", "seat-lr", CellPool::Desktop)
            .await;
    let waiting = parent_at_a_wait(&t, &owner).await;
    let approve = || {
        owner.respond(
            json!({"run_token": waiting, "wait_id": "wait-plan-1", "choice": "go",
                             "answered_by": "user", "client_request_id": "approve-1"}),
        )
    };
    store.fail_request_id_writes.store(true, Relaxed);
    let lost = approve().await;
    assert_retry_later(&lost);
    store.fail_request_id_writes.store(false, Relaxed);
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let again = approve().await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(replayed(&again), "{}", again.body);
    assert_eq!(again.body["decision"]["kind"], "execute", "{}", again.body);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked);
}
fn halt(code: HaltCode) -> InternalCellDecision {
    InternalCellDecision::Halt(HaltReason {
        code,
        message: "ended by the cell".into(),
        reason_code: None,
        open_actions: Vec::new(),
    })
}

/// A `sub_flow` child with its first token (older) and its token after
/// one step (newest).
async fn child_with_two_tokens(
    t: &Topology,
    owner: &Client<'_>,
) -> (Cursor, Value, Cursor, Cursor) {
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (child_id, older) = child_of(&spawn);
    child_stays_at_a_step(t);
    let mut newest = older.clone();
    let (kind, moved) = newest.step(owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", moved.body);
    (parent, child_id, older, newest)
}

/// A `sub_flow` child moved into a wait for a person; the wait's token.
async fn child_at_a_wait(t: &Topology, owner: &Client<'_>) -> (Cursor, Value, Value) {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (_, spawn) = parent.step(owner, receipt(&["plan"])).await;
    let (child_id, child) = child_of(&spawn);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-child-1".into(),
        stage_id: child.stage.clone(),
        kind: HumanWaitKind::PlanDecision,
        reason_code: None,
        question: "Go on?".into(),
        options: vec![WaitOption {
            id: "go".into(),
            label: "Go on".into(),
            orchestrator: false,
            approves: false,
            action_key: None,
        }],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
    let waiting = owner
        .next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(waiting.status, StatusCode::OK, "{}", waiting.body);
    assert_eq!(waiting.body["decision"]["kind"], "await_human");
    (parent, child_id, waiting.body["run_token"].clone())
}

/// Fan-in of one child with `proof` as its outcome.
async fn fan_in_as(
    owner: &Client<'_>,
    parent: &Cursor,
    child_id: &Value,
    outcome: &str,
    proof: &Value,
) -> Resp {
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{
        "child_run_id": child_id,
        "outcome": outcome,
        "completion_proof": proof,
    }]);
    owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await
}

/// A child's wait timer ended it. A late answer to the wait (the cell
/// replays the ending) and a cancel race, at once in the cell, or with the
/// answer's write landing after the cancel: one proof, sealed once from
/// the run's kept position, and both answers are the same bytes. Every
/// later request gets it again, and it passes fan-in.
#[tokio::test]
async fn a_cancel_racing_a_late_answer_on_a_timer_ended_child_gives_one_proof() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-tr", "seat-tr", CellPool::Desktop)
            .await;
    t.desktop[0].replay_endings(true);
    for held in [false, true] {
        let (parent, child_id, wait) = child_at_a_wait(&t, &owner).await;
        t.desktop[0].end_children_with(halt(HaltCode::WaitExpired));
        let answer = owner.respond(json!({"run_token": wait, "wait_id": "wait-child-1",
                                          "choice": "go", "answered_by": "user"}));
        let stop = cancel(&owner, &wait);
        let (a, c) = if held {
            store.hold_writes.store(true, Relaxed);
            let a = answer.await;
            let c = stop.await;
            store.release();
            (a, c)
        } else {
            t.desktop[0].rendezvous(2);
            tokio::join!(answer, stop)
        };
        for r in [&a, &c] {
            assert_eq!(r.status, StatusCode::OK, "held {held}: {}", r.body);
            assert_eq!(
                r.body["decision"]["body"]["code"], "wait_expired",
                "{}",
                r.body
            );
        }
        assert!(a.raw == c.raw, "one proof: {} {}", a.body, c.body);
        let again = cancel(&owner, &wait).await;
        assert!(again.raw == a.raw, "{}", again.body);
        let joined = fan_in_as(&owner, &parent, &child_id, "halted", &a.body["run_token"]).await;
        assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    }
}

/// The cell ended a child on its own, and the 48 h mark has expired. Its
/// older token gets the very proof its newest token gets: sealed once,
/// from the kept position, never from the token that asks.
#[tokio::test]
async fn an_older_token_after_the_mark_expires_gets_the_same_proof() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-ox", "seat-ox", CellPool::Desktop)
            .await;
    let (_parent, _child_id, older, newest) = child_with_two_tokens(&t, &owner).await;
    t.desktop[0].end_children_with(halt(HaltCode::RunExpired));
    t.h.advance(49 * 3_600_000);
    store.purge_expired(t.h.now());
    let owner = owner.refreshed();
    let old = cancel(&owner, &older.run_token).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    assert_eq!(
        old.body["decision"]["body"]["code"], "run_expired",
        "{}",
        old.body
    );
    let new = cancel(&owner, &newest.run_token).await;
    assert!(old.raw == new.raw, "{} {}", old.body, new.body);
}

/// A child's timer ended it, and the client holds only its older token:
/// a cancel with it gets the run's proof, and the parent's fan-in takes
/// it, so the parent is never stuck.
#[tokio::test]
async fn a_fan_in_completes_with_only_an_older_child_token_after_a_timer_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-fo", "seat-fo", CellPool::Desktop)
            .await;
    let (parent, child_id, older, _newest) = child_with_two_tokens(&t, &owner).await;
    t.desktop[0].end_children_with(halt(HaltCode::WaitExpired));
    let ended = cancel(&owner, &older.run_token).await;
    assert_eq!(ended.status, StatusCode::OK, "{}", ended.body);
    let joined = fan_in_as(
        &owner,
        &parent,
        &child_id,
        "halted",
        &ended.body["run_token"],
    )
    .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// A flow with routes can end any way after its wait timer; here the
/// route escalates with `wait_expired`. That is the cell's own ending: one
/// proof, from the kept position, for any of the run's tokens.
#[tokio::test]
async fn a_routed_wait_expired_ending_gets_one_proof() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-rw", "seat-rw", CellPool::Desktop)
            .await;
    let (parent, child_id, older, newest) = child_with_two_tokens(&t, &owner).await;
    t.desktop[0].end_children_with(InternalCellDecision::Escalate(EscalationDirective {
        stage_id: "red".into(),
        reason_code: "wait_expired".into(),
        message: "nobody answered in time".into(),
    }));
    let old = cancel(&owner, &older.run_token).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    assert_eq!(old.body["decision"]["kind"], "escalate", "{}", old.body);
    let new = cancel(&owner, &newest.run_token).await;
    assert!(old.raw == new.raw, "{} {}", old.body, new.body);
    let joined = fan_in_as(
        &owner,
        &parent,
        &child_id,
        "escalated",
        &old.body["run_token"],
    )
    .await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
}

/// Cells send `not_delivered` with a body (`reason_code`, Tamma #803). The
/// gateway decodes it as it is: a cancel of a run that ended so is
/// `409 instance_finished`, not a `502`. A body the contract does not
/// have (another reason, another field) is a malformed answer, `502`,
/// never decoded by dropping the body.
#[tokio::test]
async fn a_not_delivered_with_a_body_decodes_on_cancel() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-nd", "seat-nd", CellPool::Desktop)
            .await;
    let (_parent, _child_id, child) = child_one_step_on(&t, &owner).await;
    t.desktop[0].cancel_next_with(InternalCellDecision::NotDelivered(None));
    t.desktop[0].not_delivered_body(json!({"reason_code": "undo_failed"}));
    let r = cancel(&owner, &child.run_token).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["code"], "instance_finished", "{}", r.body);
    for body in [
        json!({"reason_code": "declined"}),
        json!({"reason_code": "undo_failed", "note": "made up"}),
        json!("undo_failed"),
    ] {
        let (_parent, _child_id, child) = child_one_step_on(&t, &owner).await;
        t.desktop[0].cancel_next_with(InternalCellDecision::NotDelivered(None));
        t.desktop[0].not_delivered_body(body.clone());
        let r = cancel(&owner, &child.run_token).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{body}: {}", r.body);
    }
}

/// After the mark expires, a token from behind the child's kept position
/// (here one sealed at an earlier step, at the cell's current bookmark, as
/// a re-emission from before this fix made) cannot answer: the kept
/// position's step bounds the claim, and the position never goes back.
#[tokio::test]
async fn an_old_token_never_moves_a_kept_position_back() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-ob", "seat-ob", CellPool::Desktop)
            .await;
    let (parent, child_id, child) = child_one_step_on(&t, &owner).await;
    let scope = scope_of(&child_id);
    let kept = store.inner.run_mark(&scope, t.h.now()).expect("mark");
    let tokens = t.h.state.engine.tokens();
    let mut old = tokens
        .open_unchecked_expiry(child.run_token.as_str().expect("token"))
        .expect("child");
    old.step_seq = kept.position.as_ref().expect("position").answered;
    // Live past the wait below: only the step is old.
    old.expires_at_ms = t.h.now() + 100 * 3_600_000;
    let old = Cursor {
        run_token: json!(tokens.seal(&old).expect("seal")),
        step_seq: u64::from(old.step_seq),
        ..child.clone()
    };
    t.h.advance(49 * 3_600_000);
    store.purge_expired(t.h.now());
    let owner = owner.refreshed();
    let r = owner
        .next(
            &old.run_token,
            old.step_seq,
            &old.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    let r = owner
        .respond(json!({"run_token": old.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(
        store
            .inner
            .run_mark(&scope, t.h.now())
            .expect("mark")
            .position,
        kept.position
    );
    // The child is not stuck: a re-ask mints its token where it stands.
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let (_, mut minted) = child_of(&again);
    assert_eq!(
        place_of(&t.h, &minted.run_token),
        place_of(&t.h, &child.run_token)
    );
    child_stays_at_a_step(&t);
    let (kind, r) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
}

/// A high-water read the store cannot answer is a retryable 503, not a
/// stale step (409) with an out-of-order signal.
#[tokio::test]
async fn a_high_water_read_failure_is_a_503_not_a_stale_step() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-hw", "seat-hw", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    store.fail_high_water.store(true, Relaxed);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["code"], "unavailable", "{}", r.body);
    let r = owner
        .respond(json!({"run_token": cur.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    // Once the store answers, the same step goes through.
    store.fail_high_water.store(false, Relaxed);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// The answer that moved a child into a wait for a person is lost. Within
/// the replay window the client gets it back by sending its step again (a
/// real recovery: the cached answer, with the wait's token). Past it, no
/// path hands out a token for the wait: `/workflows/active` carries no
/// tokens, and the bridge's re-ask names a waiting child only in
/// `child_states`. So the re-ask says where the child is and gives no
/// token for it, and the old token answers nothing (a known exception; it
/// needs the cell to send the wait with the child's bookmark).
#[tokio::test]
async fn a_lost_answer_into_a_human_wait_fails_closed_past_the_replay_window() {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-lw", "seat-lw", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (_, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    let (child_id, child) = child_of(&spawn);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-child-1".into(),
        stage_id: child.stage.clone(),
        kind: HumanWaitKind::PlanDecision,
        reason_code: None,
        question: "Go on?".into(),
        options: vec![WaitOption {
            id: "go".into(),
            label: "Go on".into(),
            orchestrator: false,
            approves: false,
            action_key: None,
        }],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(0),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
    let send = || {
        owner.next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
    };
    let lost = send().await;
    assert_eq!(lost.status, StatusCode::OK, "{}", lost.body);
    assert_eq!(
        lost.body["decision"]["kind"], "await_human",
        "{}",
        lost.body
    );
    // Within the window: the same answer again, with a token for the wait.
    let replayed = send().await;
    assert_eq!(replayed.status, StatusCode::OK, "{}", replayed.body);
    assert_eq!(replayed.body["run_token"], lost.body["run_token"]);

    // Past it: the step is stale for good.
    t.h.advance(16 * 60_000);
    assert_eq!(send().await.status, StatusCode::CONFLICT);
    // The re-ask names the child as waiting for a person, with no token.
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let body = &again.body["decision"]["body"];
    assert_eq!(body["children"], json!([]), "{}", again.body);
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": child_id, "state": "waiting_for_person"}])
    );
    // The old token cannot answer the wait either.
    let r = owner
        .respond(
            json!({"run_token": child.run_token, "wait_id": "wait-child-1",
                        "choice": "go", "answered_by": "user"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    // The wait's own token, had the client kept it, still answers.
    let r = owner
        .respond(
            json!({"run_token": lost.body["run_token"], "wait_id": "wait-child-1",
                        "choice": "go", "answered_by": "user"}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// When the store cannot say where a child is, a spawn never answers
/// without its token: a new spawn needs no position and gets its tokens; a
/// re-ask of a child the parent already waits for is `503` (retry later),
/// and goes through once the store answers again.
#[tokio::test]
async fn a_store_failure_never_answers_a_spawn_without_its_token() {
    let store = ScriptedStore::new();
    store.fail_marks.store(true, Relaxed);
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-sf", "seat-sf", CellPool::Desktop)
            .await;
    // A new spawn while the store fails: every child has its token.
    let start = owner.start_v2("fanout-review").await;
    let mut fanout = Cursor::from_start(&start);
    let (kind, spawn) = fanout.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let kids = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children");
    assert_eq!(kids.len(), 2);
    assert!(
        kids.iter().all(|c| c["child_run_token"].is_string()),
        "{}",
        spawn.body
    );

    // A re-ask of a known child while the store fails: 503, no token.
    store.fail_marks.store(false, Relaxed);
    let (parent, child_id, _) = child_one_step_on(&t, &owner).await;
    store.fail_marks.store(true, Relaxed);
    let refused = reask(&owner, &parent).await;
    assert_eq!(
        refused.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        refused.body
    );
    assert_eq!(refused.body["code"], "unavailable", "{}", refused.body);
    assert!(
        refused.body["retry_after_ms"].as_u64().is_some(),
        "{}",
        refused.body
    );
    assert!(refused.body.get("run_token").is_none(), "{}", refused.body);
    // Asked again once the store answers: the token where the child is.
    store.fail_marks.store(false, Relaxed);
    let again = reask(&owner, &parent).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(
        again.body["decision"]["body"]["children"][0]["child_run_id"],
        child_id
    );
    let (_, mut minted) = child_of(&again);
    let (kind, done) = minted.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
}

/// A real rotation of the run-token key: a second replica seals with a new
/// key and keeps the old one to open earlier tokens. Child ids come from
/// the watermark key, which a rotation leaves alone, so a re-ask on the new
/// replica and its `/v1/workflows/active` name the child as the old one
/// did, and the child's completion counts at fan-in.
#[tokio::test]
async fn a_token_key_rotation_never_renames_a_child() {
    use tamma_brain_protocol::internal::InternalActiveRun;
    let id = ReplicaIdentity::generate();
    let t = topology_opts(
        &["desktop-cell-1"],
        &["saas-cell-1"],
        None,
        true,
        Options {
            replica: Some(id.clone()),
            ..Options::default()
        },
    )
    .await;
    let owner =
        t.h.client_on("tenant-kr", "seat-kr", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (child_id, mut child) = child_of(&spawn);
    let instance =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(child.run_token.as_str().expect("token"))
            .expect("child")
            .cell
            .expect("cursor")
            .elsa_instance_id;

    let rotated = t.replica(ReplicaIdentity {
        run_token_material: rand::random::<[u8; 32]>().to_vec(),
        previous_run_token_material: Some(id.run_token_material.clone()),
        ..id.clone()
    });
    for m in t.desktop.iter().chain(t.saas.iter()) {
        m.set_clock(rotated.clock());
    }
    let owner2 = Client {
        h: &rotated,
        bearer: owner.bearer.clone(),
        device: owner.device.clone(),
        device_id: owner.device_id.clone(),
    };
    assert_eq!(owner2.register().await.status, StatusCode::CREATED);

    let again = owner2
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let body = &again.body["decision"]["body"];
    assert_eq!(body["children"][0]["child_run_id"], child_id);
    assert_eq!(
        body["child_states"],
        json!([{"child_run_id": child_id, "state": "running"}])
    );
    // Sealed with the new key: the old replica cannot open it.
    let resealed = again.body["run_token"].as_str().expect("token");
    assert!(t
        .h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(resealed)
        .is_err());
    parent.apply(&again);

    // `/v1/workflows/active` on the new replica names the child alike.
    let root_run_id = start.body["run_id"].as_str().expect("run_id");
    t.desktop[0].active_children(Some(vec![InternalActiveRun {
        run_id: root_run_id.into(),
        elsa_instance_id: instance.clone(),
        workflow_id: "desktop-coding".into(),
        workflow_version: "2.3.0".into(),
        stage_id: "red".into(),
        stage_label: "Red".into(),
        waiting_for: "step".into(),
        step_waits_since_ms: Some(1_700_000_000_000),
        decision: None,
        decision_unreadable: None,
        decision_unreadable_reason: None,
        child_instance_ids: None,
        children: None,
        child_states: None,
        round: 0,
        bookmark_token: "bm".into(),
        run_context: None,
        started_at_ms: 1,
        updated_at_ms: 1,
    }]));
    let active = owner2.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let run = active.body["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .find(|r| r["run_id"] == start.body["run_id"])
        .expect("the parent run")
        .clone();
    assert_eq!(run["children"][0]["run_id"], child_id, "{run}");

    // The child, on its token from before the rotation, completes and
    // counts at fan-in on the new replica.
    let (kind, done) = child.step(&owner2, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let joined = fan_in(&owner2, &parent, &child_id, &done.body["run_token"]).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(
        joined.body["decision"]["kind"], "complete",
        "{}",
        joined.body
    );
}

/// A parent token from before children were mapped names two children by
/// random ids, and nothing says which instance each is. The gateway never
/// pairs them by position: when the answer does not name exactly one child
/// for the one id the token holds, it names none of them, hands out no new
/// id, and the parent keeps its ids. The client keeps the child tokens it
/// holds, and their completions count at fan-in.
#[tokio::test]
async fn a_reask_of_an_old_token_with_two_children_never_guesses() {
    // Which children the cell's answer names: at a step, and in
    // `child_states` (in that order).
    for (case, at_step, states) in [
        ("only the second is left", vec![1], vec![(1, "running")]),
        (
            "the first waits, the second is at a step",
            vec![1],
            vec![(1, "running"), (0, "waiting_for_person")],
        ),
        (
            "both at a step",
            vec![0, 1],
            vec![(0, "running"), (1, "running")],
        ),
    ] {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-lg", "seat-lg", CellPool::Desktop)
                .await;
        let start = owner.start_v2("fanout-review").await;
        let mut parent = Cursor::from_start(&start);
        let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
        let kids = spawn.body["decision"]["body"]["children"]
            .as_array()
            .expect("children")
            .clone();
        assert_eq!(kids.len(), 2);
        let tokens = t.h.state.engine.tokens();
        let open = |v: &Value| {
            tokens
                .open_unchecked_expiry(v.as_str().expect("token"))
                .expect("token")
        };
        // Remint every token as a gateway before the map did: random ids.
        let legacy = [uuid::Uuid::new_v4(), uuid::Uuid::new_v4()];
        let mut p = open(&parent.run_token);
        p.pending_children = legacy.to_vec();
        p.pending_child_instances.clear();
        parent.run_token = json!(tokens.seal(&p).expect("seal"));
        let mut cursors = Vec::new();
        let mut cells = Vec::new();
        for (n, ch) in kids.iter().enumerate() {
            let mut c = open(&ch["child_run_token"]);
            c.run_id = legacy[n];
            cells.push(c.cell.clone().expect("cursor"));
            cursors.push(Cursor {
                run_token: json!(tokens.seal(&c).expect("seal")),
                step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
                stage: ch["directive"]["stage_id"]
                    .as_str()
                    .expect("stage")
                    .to_string(),
            });
        }
        let pc = open(&parent.run_token).cell.expect("cursor");
        let child = |n: usize| {
            json!({
                "elsa_instance_id": cells[n].elsa_instance_id,
                "bookmark_token": cells[n].bookmark_token,
                "workflow_id": "panel-reviewer", "role": "reviewer",
                "step": {"stage_id": "implement", "role": "reviewer",
                         "recommended_tier": "fast", "brief": "child review",
                         "acceptance_checks": [], "exact_calls": [], "max_retries": 0},
            })
        };
        t.desktop[0].fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": pc.elsa_instance_id,
                "bookmark_token": pc.bookmark_token,
                "workflow_version": start.body["workflow_version"],
                "pack_version": start.body["pack_version"],
                "decision": {"kind": "spawn_sub_workflows", "body": {
                    "stage_id": "fan", "await_all": true,
                    "children": at_step.iter().map(|n| child(*n)).collect::<Vec<_>>(),
                    "child_states": states.iter().map(|(n, s)| json!({
                        "child_run_id": cells[*n].elsa_instance_id, "state": s,
                    })).collect::<Vec<_>>(),
                }},
            }),
        );
        let again = owner
            .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
            .await;
        assert_eq!(again.status, StatusCode::OK, "{case}: {}", again.body);
        let body = &again.body["decision"]["body"];
        assert_eq!(body["children"], json!([]), "{case}: {}", again.body);
        assert!(body.get("child_states").is_none(), "{case}: {}", again.body);
        parent.apply(&again);
        let kept = open(&parent.run_token);
        assert_eq!(kept.pending_children, legacy.to_vec(), "{case}");
        assert!(kept.pending_child_instances.is_empty(), "{case}");

        // The tokens the client holds go on; both count at fan-in.
        let mut r = receipt(&[]);
        let mut summaries = Vec::new();
        for (n, cur) in cursors.iter_mut().enumerate() {
            let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
            assert_eq!(kind, "complete", "{case}: {}", done.body);
            summaries.push(json!({
                "child_run_id": legacy[n].to_string(),
                "outcome": "completed",
                "completion_proof": done.body["run_token"],
            }));
        }
        r["child_summaries"] = json!(summaries);
        let joined = owner
            .next(&parent.run_token, parent.step_seq, &parent.stage, r)
            .await;
        assert_eq!(joined.status, StatusCode::OK, "{case}: {}", joined.body);
    }
}

// ── Tamma #803 (engine 9): calls and text the client fills ───────────

/// A step's `brief_fill` and `after_calls`, and a `tracker_action`'s
/// `params`, reach the client as the cell sent them (templates unfilled).
/// One the cell's own checker would never make is the cell's fault (`502`):
/// calls after the turn that are not the last ones after a provider turn,
/// `after_calls` with `for_each`, and a template that is not one (no
/// placeholder, a stray brace, over the cap in UTF-16 units).
#[tokio::test]
async fn calls_and_fill_reach_the_client_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cf", "seat-cf", CellPool::Desktop)
            .await;
    let good = fixture_where(&f, "steps", "after_calls");
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let step: tamma_brain_protocol::internal::InternalStep =
            serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let r = send(good.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = &r.body["decision"]["body"];
    assert_eq!(body["brief_fill"], good["brief_fill"]);
    assert_eq!(body["after_calls"], good["after_calls"]);
    assert_eq!(body["exact_calls"], good["exact_calls"]);
    // A list param takes `{fill}` entries.
    assert!(body["exact_calls"][2]["params"]["labels"][1]["fill"].is_string());

    // At the cell's caps, counted in UTF-16 units as the cell counts them,
    // and with any character the cell's template check lets through.
    let emoji = "\u{1F600}"; // two UTF-16 units

    // A literal param text as `file_issue` takes it: line breaks, a tab,
    // and the cap in UTF-16 units.
    let literal_at_cap = |cap: usize| {
        let head = "Line one\r\nLine two\n\tindented\n";
        let rest = cap - head.len();
        format!("{head}{}{}", emoji.repeat(rest / 2), "x".repeat(rest % 2))
    };
    assert_eq!(literal_at_cap(4000).encode_utf16().count(), 4000);
    let at_cap = |cap: usize| {
        format!(
            "{{plan.files}}{}{}",
            emoji.repeat((cap - 12) / 2),
            "x".repeat((cap - 12) % 2)
        )
    };
    let passing: Vec<(&str, Edit)> = vec![
        (
            "brief at the cap",
            Box::new(move |s| s["brief_fill"] = json!({"fill": at_cap(4000)})),
        ),
        (
            "form feed",
            Box::new(|s| s["brief_fill"] = json!({"fill": "Ship {plan.files}\u{c} now.\n\tDone."})),
        ),
        (
            "input and dotted stage",
            Box::new(|s| s["brief_fill"] = json!({"fill": "{input.size} {plan.v2.files}"})),
        ),
        ("one call after", Box::new(|s| s["after_calls"] = json!(1))),
        (
            "a list of fills",
            Box::new(|s| {
                s["exact_calls"][2]["params"] =
                    json!({"labels": [{"fill": "{input.label}"}, {"fill": "{triage.kind}"}]})
            }),
        ),
        (
            "file_issue with a multi-line literal body at the cap",
            Box::new(move |s| {
                s["exact_calls"][2] = json!({
                    "type": "tracker_action",
                    "action": "file_issue",
                    "params": {
                        "title": "Fixed title",
                        "body": literal_at_cap(4000),
                        "labels": ["known-issue"],
                    },
                })
            }),
        ),
        (
            "a multi-line literal in a list at the cap",
            Box::new(move |s| {
                s["exact_calls"][2]["params"] =
                    json!({"labels": [literal_at_cap(4000), {"fill": "{triage.kind}"}]})
            }),
        ),
    ];
    for (what, edit) in passing {
        let mut s = good.clone();
        edit(&mut s);
        let r = send(s.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["brief_fill"], s["brief_fill"],
            "{what}"
        );
        assert_eq!(
            r.body["decision"]["body"]["exact_calls"], s["exact_calls"],
            "{what}"
        );
    }

    let over_cap = format!("{{plan.files}}x{}", emoji.repeat(1994));
    assert!(over_cap.chars().count() < 4000 && over_cap.encode_utf16().count() == 4001);
    let edits: Vec<(&str, Edit)> = vec![
        ("after_calls 0", Box::new(|s| s["after_calls"] = json!(0))),
        ("after_calls 5", Box::new(|s| s["after_calls"] = json!(5))),
        (
            "after_calls past the calls",
            Box::new(|s| s["after_calls"] = json!(4)),
        ),
        (
            "a provider turn after the turn",
            Box::new(|s| s["after_calls"] = json!(3)),
        ),
        (
            "no provider turn before the calls",
            Box::new(|s| {
                let calls = s["exact_calls"].as_array().expect("calls")[1..].to_vec();
                s["exact_calls"] = Value::Array(calls);
            }),
        ),
        (
            "only a provider turn",
            Box::new(|s| {
                s["exact_calls"] = json!([s["exact_calls"][0]]);
                s["after_calls"] = json!(1);
            }),
        ),
        (
            "an mcp_tool after the turn",
            Box::new(|s| {
                s["exact_calls"][2] =
                    json!({"type": "mcp_tool", "server": "s", "tool": "t", "args_schema_ref": "r"})
            }),
        ),
        (
            "with for_each",
            Box::new(|s| {
                s["for_each"] = json!({"from_stage": "find", "max": 3, "mode": "sequential", "on_error": "stop"})
            }),
        ),
        (
            "empty brief_fill",
            Box::new(|s| s["brief_fill"] = json!({"fill": ""})),
        ),
        (
            "plain text brief_fill",
            Box::new(|s| s["brief_fill"] = json!({"fill": "Ship it."})),
        ),
        (
            "long brief_fill",
            Box::new(move |s| s["brief_fill"] = json!({"fill": over_cap.clone()})),
        ),
    ];
    let mut edits = edits;
    for bad in [
        "{plan.files",
        "plan.files}",
        "{plan}",
        "{.files}",
        "{plan.Files}",
        "{plan.files}}",
        "{{plan.files}}",
        "{plan.a b}",
    ] {
        edits.push((
            "malformed placeholder",
            Box::new(move |s| s["brief_fill"] = json!({"fill": format!("Ship {bad} now.")})),
        ));
    }
    let params: Vec<(&str, Value)> = vec![
        ("params name", json!({"a b": true})),
        (
            "params object without fill",
            json!({"labels": {"text": "x"}}),
        ),
        (
            "params fill without placeholder",
            json!({"labels": [{"fill": "tamma:docs"}]}),
        ),
        (
            "params long fill",
            json!({"labels": {"fill": format!("{{input.x}}{}", "x".repeat(3992))}}),
        ),
        (
            "params list too long",
            json!({"labels": (0..17).map(|i| format!("l{i}")).collect::<Vec<_>>()}),
        ),
        ("params empty list", json!({"labels": []})),
        ("params long literal", json!({"body": literal_at_cap(4001)})),
        (
            "params long literal in a list",
            json!({"labels": [literal_at_cap(4001)]}),
        ),
        ("params empty literal", json!({"body": ""})),
        ("params empty literal in a list", json!({"labels": [""]})),
        (
            "params literal with a bell",
            json!({"body": "Line one\n\u{7} ring"}),
        ),
        (
            "params literal in a list with a bell",
            json!({"labels": ["ring \u{7}"]}),
        ),
        // Engine 18 takes a whole number (forge.pr.checks.wait's
        // deadline_minutes and pr); never a negative or a fraction, nor
        // one in a list.
        ("params negative number", json!({"labels": -3})),
        ("params fraction", json!({"labels": 1.5})),
        ("params number in a list", json!({"labels": [3]})),
        ("params nested list", json!({"labels": [["x"]]})),
        (
            "params too many",
            Value::Object((0..9).map(|i| (format!("p{i}"), json!(true))).collect()),
        ),
    ];
    for (what, p) in params {
        edits.push((
            what,
            Box::new(move |s| s["exact_calls"][2]["params"] = p.clone()),
        ));
    }
    for (what, edit) in edits {
        let mut s = good.clone();
        edit(&mut s);
        let r = send(s).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

// ── Tamma engine 14: calls on an earlier stage's list ─────────────────

/// A tracker_action's `{"from": "stage.field"}` param reaches the client as
/// the cell sent it: the client has the list, the cell and the gateway
/// never do. The stage is a stage id (dots allowed, split at the last one),
/// the field a result name. Any other shape is the cell's fault (`502`):
/// an empty side, no dot, a bad character, too long, a `from` that is not a
/// text, another key next to it, or a `from` inside a list.
#[tokio::test]
async fn data_calls_reach_the_client_unchanged_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-dc", "seat-dc", CellPool::Desktop)
            .await;
    let good = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][1]["params"]["items"]["from"].is_string())
        .expect("a step with a from call")
        .clone();
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let step: tamma_brain_protocol::internal::InternalStep =
            serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let r = send(good.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = &r.body["decision"]["body"];
    assert_eq!(body["exact_calls"], good["exact_calls"]);
    assert_eq!(
        body["exact_calls"][1]["params"],
        json!({"items": {"from": "draft_issues.issues"}})
    );
    assert_eq!(body["reads_stages"], good["reads_stages"]);
    assert_eq!(body["after_calls"], good["after_calls"]);

    let max_stage = "s".repeat(tamma_brain_protocol::limits::MAX_ID_CHARS);
    let max_field = format!("f{}", "_".repeat(31));
    let passing: Vec<(&str, Value)> = vec![
        ("dotted stage", json!({"items": {"from": "plan.v2.issues"}})),
        (
            "stage id characters",
            json!({"items": {"from": "Draft-2_x:y.issues-2_b"}}),
        ),
        (
            "stage (128 ASCII bytes) and field at their caps",
            json!({"items": {"from": format!("{max_stage}.{max_field}")}}),
        ),
        (
            "next to a literal and a fill",
            json!({"title": "Fixed", "labels": [{"fill": "{input.label}"}],
                   "items": {"from": "draft_issues.issues"}}),
        ),
    ];
    for (what, params) in passing {
        let mut s = good.clone();
        s["exact_calls"][1]["params"] = params;
        let r = send(s.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["exact_calls"], s["exact_calls"],
            "{what}"
        );
    }

    let from = |v: Value| json!({"items": {"from": v}});
    let refused: Vec<(&str, Value)> = vec![
        ("no dot", from(json!("draft_issues"))),
        ("empty", from(json!(""))),
        ("only a dot", from(json!("."))),
        ("empty stage", from(json!(".issues"))),
        ("empty field", from(json!("draft_issues."))),
        ("dotted field side empty", from(json!("plan.v2."))),
        ("upper-case field", from(json!("draft_issues.Issues"))),
        ("field starts with a digit", from(json!("draft_issues.2nd"))),
        ("space in the field", from(json!("draft_issues.the issues"))),
        ("space in the stage", from(json!("draft issues.issues"))),
        // Today's gateway stage-id rule (`is_valid_id`): ASCII only, up to
        // 128 bytes. Tamma's own `reads_stages` check also takes Unicode
        // letters and digits, up to 64 UTF-16 units; these pin the
        // gateway's side of that difference until it is settled.
        ("Unicode letter in the stage", from(json!("dräft.issues"))),
        ("Unicode stage", from(json!("草稿.issues"))),
        ("Unicode digit in the stage", from(json!("draft٣.issues"))),
        ("slash in the stage", from(json!("draft/issues.issues"))),
        ("line break", from(json!("draft_issues.\nissues"))),
        ("brace", from(json!("{draft_issues.issues}"))),
        (
            "stage one past the cap (129 ASCII bytes)",
            from(json!(format!("{max_stage}s.issues"))),
        ),
        (
            "field too long",
            from(json!(format!("draft_issues.{max_field}x"))),
        ),
        ("number", from(json!(1))),
        ("null", from(Value::Null)),
        ("bool", from(json!(true))),
        ("list", from(json!(["draft_issues.issues"]))),
        ("nested", from(json!({"from": "draft_issues.issues"}))),
        (
            "another key",
            json!({"items": {"from": "draft_issues.issues", "max": 3}}),
        ),
        (
            "a fill next to it",
            json!({"items": {"from": "draft_issues.issues", "fill": "{input.x}"}}),
        ),
        (
            "key case",
            json!({"items": {"From": "draft_issues.issues"}}),
        ),
        ("empty object", json!({"items": {}})),
        (
            "inside a list",
            json!({"items": [{"from": "draft_issues.issues"}]}),
        ),
        (
            "inside a list with a literal",
            json!({"items": ["x", {"from": "draft_issues.issues"}]}),
        ),
        (
            "bad param name",
            json!({"Items": {"from": "draft_issues.issues"}}),
        ),
    ];
    for (what, params) in refused {
        let mut s = good.clone();
        s["exact_calls"][1]["params"] = params;
        let r = send(s).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

/// A key named twice in a cell answer refuses it whole (`502`), read from
/// the raw bytes: a decode to `Value` or a map keeps only the last one, so
/// `{"from": 123, "from": "draft_issues.issues"}` would pass as the second.
/// The same answer without the repeat passes.
#[tokio::test]
async fn a_cell_answer_with_a_key_named_twice_is_refused() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-dd", "seat-dd", CellPool::Desktop)
            .await;
    let step = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][1]["params"]["items"]["from"].is_string())
        .expect("a step with a from call")
        .clone();
    let step: tamma_brain_protocol::internal::InternalStep =
        serde_json::from_value(step).expect("step");
    let decision = serde_json::to_value(InternalCellDecision::Execute(step)).expect("decision");
    let from = r#""items":{"from":"draft_issues.issues"}"#;
    let cases: [(&str, Option<&str>); 5] = [
        ("as sent", None),
        (
            "a number, then the path",
            Some(r#""items":{"from":123,"from":"draft_issues.issues"}"#),
        ),
        (
            "the path, then a number",
            Some(r#""items":{"from":"draft_issues.issues","from":123}"#),
        ),
        (
            "the same path twice",
            Some(r#""items":{"from":"draft_issues.issues","from":"draft_issues.issues"}"#),
        ),
        (
            "the param twice",
            Some(r#""items":{"from":"nowhere"},"items":{"from":"draft_issues.issues"}"#),
        ),
    ];
    for (what, edit) in cases {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let text =
            serde_json::to_string(&cell_answer(&start.body, decision.clone())).expect("answer");
        assert_eq!(text.matches(from).count(), 1, "{text}");
        let text = edit.map_or(text.clone(), |e| text.replace(from, e));
        t.desktop[0].fail_next_with_text(200, text);
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        if edit.is_none() {
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
            assert_eq!(
                r.body["decision"]["body"]["exact_calls"][1]["params"]["items"],
                json!({"from": "draft_issues.issues"}),
                "{what}"
            );
        } else {
            assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
            let raw = String::from_utf8_lossy(&r.raw);
            assert!(!raw.contains("draft_issues"), "{what}: {raw}");
        }
    }
}

/// Tamma engine 14: `data_calls` in the header reaches the cell on a start
/// and on the catalog request; in the body it reaches the cell as sent.
#[tokio::test]
async fn a_start_declaring_data_calls_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-dk", "seat-dk", CellPool::Desktop)
            .await;
    let caps_of = |hit: &Hit| -> Vec<String> {
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities")
    };
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts, data_calls",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        caps_of(&hit).iter().any(|c| c == "data_calls"),
        "{:?}",
        caps_of(&hit)
    );

    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": ["calls_and_fill", "data_calls"]}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        caps_of(&hit).iter().any(|c| c == "data_calls"),
        "{:?}",
        caps_of(&hit)
    );

    t.desktop[0].catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = owner
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "optional_max_turns, data_calls",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0]
        .hits_on(tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "data_calls"]),
        "{}",
        hit.body
    );
}

/// Tamma engine 16: a `git.release.publish` tracker_action with an engine 14
/// `{"from": "stage.field"}` param reaches the client unchanged, as any
/// other action does: the gateway bounds the action name and the params,
/// never checks the name against a list.
#[tokio::test]
async fn a_release_publish_call_reaches_the_client_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rp", "seat-rp", CellPool::Desktop)
            .await;
    let good = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][1]["action"] == "git.release.publish")
        .expect("a step with a release publish call")
        .clone();
    assert_eq!(
        good["exact_calls"][1]["params"],
        json!({"items": {"from": "draft_release.releases"}})
    );
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let step: tamma_brain_protocol::internal::InternalStep =
            serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let r = send(good.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = &r.body["decision"]["body"];
    assert_eq!(body["exact_calls"], good["exact_calls"]);
    assert_eq!(body["reads_stages"], good["reads_stages"]);

    // The same params under a made-up action name pass too: nothing in the
    // gateway knows `git.release.publish`.
    let mut other = good.clone();
    other["exact_calls"][1]["action"] = json!("sample.made_up.action");
    let r = send(other.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["exact_calls"],
        other["exact_calls"]
    );

    // The engine 14 bounds still hold for this action.
    let mut bad = good.clone();
    bad["exact_calls"][1]["params"] = json!({"items": {"from": "draft_release"}});
    let r = send(bad).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

/// Tamma engine 16: a release publish flow needs `release_publish` and
/// `data_calls` together, so a client sends both. Both reach the cell on a
/// start from the header, on a start from the body, and on the catalog
/// request, which has no body and negotiates through the header only.
#[tokio::test]
async fn a_start_declaring_release_publish_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rk", "seat-rk", CellPool::Desktop)
            .await;
    let caps_of = |hit: &Hit| -> Vec<String> {
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities")
    };
    let both = |what: &str, caps: &[String]| {
        for want in ["data_calls", "release_publish"] {
            assert!(caps.iter().any(|c| c == want), "{what}: {want} in {caps:?}");
        }
    };

    // Start, both in the header.
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts, data_calls, release_publish",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    both("start, header", &caps_of(&hit));

    // Start, both in the body.
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": ["data_calls", "release_publish"]}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    both("start, body", &caps_of(&hit));

    // Catalog, both in the header, in the gateway's fixed order.
    t.desktop[0].catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = owner
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "release_publish, data_calls, optional_max_turns",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0]
        .hits_on(tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    both("catalog", &caps_of(&hit));
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "data_calls", "release_publish"]),
        "{}",
        hit.body
    );
}

/// A wait's `question_fill`, `questions_from` and `reads_stages` reach the
/// client on the decision and on `/v1/workflows/active`; out of the cell's
/// bounds they are the cell's fault.
#[tokio::test]
async fn filled_wait_fields_reach_the_client_on_the_wait_and_active() {
    let f = contract_fixture();
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-qf", "seat-qf").await;
    let example = fixture_where(&f["waits"], "kinds", "questions_from");
    let start = |thread: &str| {
        owner.post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {"device_id": "dev-1", "thread_id": thread, "origin": "chat"}
            }),
        )
    };
    let started = start("thread-filled").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let mut cur = Cursor::from_start(&started);
    let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
        serde_json::from_value(example.clone()).expect("wait");
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);
    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-filled"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let runs = active.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{}", active.body);
    for key in [
        "question_fill",
        "questions_from",
        "reads_stages",
        "answer_stays_local",
    ] {
        assert_eq!(next.body["decision"]["body"][key], example[key], "{key}");
        assert_eq!(runs[0]["wait"][key], example[key], "active {key}");
    }

    // At the cap in UTF-16 units, the cell's count: 1000 passes.
    let emoji = "\u{1F600}";
    let started = start("thread-cap").await;
    let mut cur = Cursor::from_start(&started);
    let mut w = example.clone();
    w["question_fill"] = json!({"fill": format!("{{plan.files}}xx{}", emoji.repeat(493))});
    let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
        serde_json::from_value(w.clone()).expect("wait");
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);
    assert_eq!(
        next.body["decision"]["body"]["question_fill"],
        w["question_fill"]
    );

    for (what, key, bad) in [
        (
            "long question_fill",
            "question_fill",
            json!({"fill": format!("{{plan.files}}xxx{}", emoji.repeat(493))}),
        ),
        ("empty question_fill", "question_fill", json!({"fill": " "})),
        (
            "plain question_fill",
            "question_fill",
            json!({"fill": "Tidy the files?"}),
        ),
        (
            "stray brace in question_fill",
            "question_fill",
            json!({"fill": "Tidy {plan.files} {files?"}),
        ),
        (
            "questions_from stage",
            "questions_from",
            json!({"stage": "a b", "field": "questions"}),
        ),
        (
            "questions_from field",
            "questions_from",
            json!({"stage": "plan", "field": "a.b"}),
        ),
        ("reads_stages name", "reads_stages", json!(["a b"])),
        (
            "reads_stages twice",
            "reads_stages",
            json!(["plan", "plan"]),
        ),
        ("reads_stages empty", "reads_stages", json!([])),
        (
            "reads_stages too many",
            "reads_stages",
            json!((0..17).map(|i| format!("s{i}")).collect::<Vec<_>>()),
        ),
    ] {
        let started = start("thread-bad").await;
        let cur = Cursor::from_start(&started);
        let mut w = example.clone();
        w[key] = bad;
        let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
            serde_json::from_value(w).expect("wait");
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

/// A receipt's `calls` and `reason_code` reach the cell unchanged, and a
/// receipt without them carries none. Ones out of the cell's bounds are
/// refused before the cell with its codes.
#[tokio::test]
async fn receipt_calls_and_reason_code_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rc", "seat-rc", CellPool::Desktop)
            .await;
    let calls = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .find(|r| r["calls"].as_array().is_some_and(|c| c.len() == 4))
        .expect("calls")["calls"]
        .clone();
    for (key, value) in [
        ("calls", Some(calls.clone())),
        ("reason_code", Some(json!("missing_stage_output"))),
        ("calls", None),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        if let Some(v) = &value {
            r[key] = v.clone();
        }
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::OK, "{}", next.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
        match &value {
            Some(v) => assert_eq!(&hit.body["receipt"][key], v),
            None => {
                assert!(hit.body["receipt"].get("calls").is_none());
                assert!(hit.body["receipt"].get("reason_code").is_none());
            }
        }
    }
    let call = |id: &str, status: &str| json!({"id": id, "status": status});
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    for (what, key, bad, code) in [
        (
            "five calls",
            "calls",
            json!((0..5)
                .map(|i| call(&format!("call-{i}"), "done"))
                .collect::<Vec<_>>()),
            "invalid_calls",
        ),
        (
            "a gap",
            "calls",
            json!([call("call-0", "done"), call("call-2", "done")]),
            "invalid_calls",
        ),
        (
            "an id twice",
            "calls",
            json!([call("call-0", "done"), call("call-0", "done")]),
            "invalid_calls",
        ),
        (
            "another id",
            "calls",
            json!([call("first", "done")]),
            "invalid_calls",
        ),
        (
            "a status",
            "calls",
            json!([call("call-0", "ok")]),
            "invalid_calls",
        ),
        (
            "a reason",
            "reason_code",
            json!("the text was too long"),
            "invalid_reason_code",
        ),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r[key] = bad;
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_REQUEST,
            "{what}: {}",
            next.body
        );
        assert_eq!(
            next.body["message"],
            format!("bad request: {code}"),
            "{what}: {}",
            next.body
        );
    }
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
}

/// A respond's `reason_code` (the client could not show the wait) reaches
/// the cell instead of a choice. With a choice, an answer or a resume it is
/// refused; out of the closed set it gets the cell's code; the cell's own
/// refusals reach the client with theirs.
#[tokio::test]
async fn a_respond_reason_code_reaches_the_cell_instead_of_a_choice() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rr", "seat-rr", CellPool::Desktop)
            .await;
    let example = fixture_where(&f["waits"], "kinds", "questions_from");
    let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
        serde_json::from_value(example).expect("wait");
    let waiting = || async {
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait.clone()));
        let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "await_human", "{}", next.body);
        cur.run_token
    };
    let answer = f["waits"]["answer_not_shown"].clone();
    let token = waiting().await;
    let mut req = answer.clone();
    req["run_token"] = token;
    let r = owner.respond(req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fwd = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("forwarded");
    assert_eq!(
        fwd.body["reason_code"], answer["reason_code"],
        "{}",
        fwd.body
    );
    assert!(fwd.body.get("choice").is_none(), "{}", fwd.body);
    assert!(fwd.body.get("answer").is_none(), "{}", fwd.body);

    let before = t.desktop[0].hits_on(PATH_RESPOND).len();
    let edits: Vec<(&str, Edit, &str)> = vec![
        (
            "with a choice",
            Box::new(|r| r["choice"] = json!("yes")),
            "",
        ),
        (
            "with an answer",
            Box::new(|r| r["answer"] = json!("text")),
            "",
        ),
        (
            "a reason out of the set",
            Box::new(|r| r["reason_code"] = json!("could_not")),
            "invalid_reason_code",
        ),
    ];
    for (what, edit, code) in edits {
        let mut req = answer.clone();
        req["run_token"] = waiting().await;
        edit(&mut req);
        let r = owner.respond(req).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{what}: {}", r.body);
        assert!(
            r.body["message"].as_str().expect("message").contains(code),
            "{what}: {}",
            r.body
        );
    }
    // With resume_state: no wait_id, still refused.
    let start = owner.start_v2("single-issue-cycle").await;
    let r = owner
        .respond(json!({
            "run_token": start.body["run_token"],
            "resume_state": "suspended",
            "reason_code": "fill_too_long",
        }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), before);

    for code in ["invalid_reason_code", "unexpected_reason_code"] {
        let mut req = answer.clone();
        req["run_token"] = waiting().await;
        t.desktop[0].fail_next_with_error(400, code);
        let r = owner.respond(req).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{code}: {}", r.body);
        assert_eq!(
            r.body["message"],
            format!("bad request: {code}"),
            "{}",
            r.body
        );
    }
}

/// `not_delivered` with a body (the undo after a refusal failed) reaches
/// the client as `reason_code: undo_failed`; without a body there is none.
#[tokio::test]
async fn not_delivered_says_when_the_undo_failed() {
    use tamma_brain_protocol::{internal::NotDeliveredBody, NotDeliveredReason};
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-nd", "seat-nd", CellPool::Desktop)
            .await;
    for body in [
        Some(NotDeliveredBody {
            reason_code: NotDeliveredReason::UndoFailed,
        }),
        None,
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::NotDelivered(body.clone()));
        let (kind, done) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        let summary = &done.body["decision"]["body"];
        assert_eq!(summary["outcome"], "not_delivered", "{}", done.body);
        match body {
            Some(_) => assert_eq!(summary["reason_code"], "undo_failed", "{}", done.body),
            None => assert!(summary.get("reason_code").is_none(), "{}", done.body),
        }
    }
}

/// A refused delivery in a child flow ends the flow above it as
/// `not_delivered` (Tamma #803), through a real fan-in: nothing is scripted.
/// The child's `not_delivered` (with `undo_failed` or without) is sealed so
/// its proof says `escalated`, which is how the cell classes such a child
/// (`SubFlowResultOf`): a `completed` claim for it is refused by the gateway
/// (it would be the cell's `409 child_outcome_mismatch`), an `escalated`
/// one reaches the cell, and the parent ends `not_delivered`, carrying
/// `undo_failed` when the child's undo failed.
#[tokio::test]
async fn a_refusal_in_a_child_ends_the_parent_not_delivered() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cn", "seat-cn", CellPool::Desktop)
            .await;
    for undo_failed in [false, true] {
        let parent = owner
            .post(
                "/v1/workflows/start",
                json!({"workflow_id": "coding-fanout", "issue": issue(), "protocol_version": "v2"}),
            )
            .await;
        assert_eq!(parent.status, StatusCode::OK, "{}", parent.body);
        let mut pcur = Cursor::from_start(&parent);
        let (kind, spawn) = pcur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
        let (child_id, mut ccur) = child_of(&spawn);
        let mut refused = receipt(&["test_report"]);
        refused["action_key"] = json!("push");
        refused["action_outcome"] = json!("denied");
        if undo_failed {
            refused["notes"] = json!("undo_failed");
        }
        let (kind, done) = ccur.step(&owner, refused).await;
        assert_eq!(kind, "complete", "{}", done.body);
        let summary = &done.body["decision"]["body"];
        assert_eq!(summary["outcome"], "not_delivered", "{}", done.body);
        assert_eq!(
            summary.get("reason_code").is_some(),
            undo_failed,
            "{}",
            done.body
        );
        let proof = &done.body["run_token"];
        let fan_in_as = |outcome: &'static str| {
            let mut r = receipt(&[]);
            r["child_summaries"] = json!([{
                "child_run_id": child_id,
                "outcome": outcome,
                "completion_proof": proof,
            }]);
            owner.next(&pcur.run_token, pcur.step_seq, &pcur.stage, r)
        };
        let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
        let wrong = fan_in_as("completed").await;
        assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{}", wrong.body);
        assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
        let end = fan_in_as("escalated").await;
        assert_eq!(end.status, StatusCode::OK, "{}", end.body);
        assert_eq!(end.body["decision"]["kind"], "complete", "{}", end.body);
        let summary = &end.body["decision"]["body"];
        assert_eq!(summary["outcome"], "not_delivered", "{}", end.body);
        if undo_failed {
            assert_eq!(summary["reason_code"], "undo_failed", "{}", end.body);
        } else {
            assert!(summary.get("reason_code").is_none(), "{}", end.body);
        }
        // The parent has ended: it is no longer an active run.
        let active = owner.post("/v1/workflows/active", json!({})).await;
        assert_eq!(active.status, StatusCode::OK, "{}", active.body);
        let runs = active.body["runs"].as_array().expect("runs");
        assert!(
            runs.iter().all(|r| r["run_id"] != parent.body["run_id"]),
            "{}",
            active.body
        );
    }
}

/// A fan-in that claims `outcome` for one child.
async fn fan_in_claiming(
    owner: &Client<'_>,
    parent: &Cursor,
    child_id: &Value,
    proof: &Value,
    outcome: &str,
) -> Resp {
    let mut r = receipt(&[]);
    r["child_summaries"] = json!([{
        "child_run_id": child_id,
        "outcome": outcome,
        "completion_proof": proof,
    }]);
    owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await
}

/// Tamma #803: a refusal two flows down keeps going up. The grandchild's
/// refusal ends its parent `not_delivered`; that child's proof says
/// `escalated` too, so the root's fan-in claims it so and the root ends
/// `not_delivered`, with `undo_failed` carried all the way, and is no
/// longer active.
#[tokio::test]
async fn a_refusal_two_flows_down_reaches_the_root() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-nf", "seat-nf", CellPool::Desktop)
            .await;
    let root = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "nested-fanout", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    assert_eq!(root.status, StatusCode::OK, "{}", root.body);
    let mut rcur = Cursor::from_start(&root);
    let (kind, spawn) = rcur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (child_id, mut ccur) = child_of(&spawn);
    let (kind, spawn) = ccur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (grandchild_id, mut gcur) = child_of(&spawn);
    let mut refused = receipt(&["test_report"]);
    refused["action_key"] = json!("push");
    refused["action_outcome"] = json!("denied");
    refused["notes"] = json!("undo_failed");
    let (kind, done) = gcur.step(&owner, refused).await;
    assert_eq!(kind, "complete", "{}", done.body);

    let mid = fan_in_claiming(
        &owner,
        &ccur,
        &grandchild_id,
        &done.body["run_token"],
        "escalated",
    )
    .await;
    assert_eq!(mid.status, StatusCode::OK, "{}", mid.body);
    assert_eq!(mid.body["decision"]["kind"], "complete", "{}", mid.body);
    assert_eq!(mid.body["decision"]["body"]["outcome"], "not_delivered");
    assert_eq!(mid.body["decision"]["body"]["reason_code"], "undo_failed");

    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let wrong = fan_in_claiming(
        &owner,
        &rcur,
        &child_id,
        &mid.body["run_token"],
        "completed",
    )
    .await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{}", wrong.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);
    let end = fan_in_claiming(
        &owner,
        &rcur,
        &child_id,
        &mid.body["run_token"],
        "escalated",
    )
    .await;
    assert_eq!(end.status, StatusCode::OK, "{}", end.body);
    assert_eq!(end.body["decision"]["kind"], "complete", "{}", end.body);
    assert_eq!(end.body["decision"]["body"]["outcome"], "not_delivered");
    assert_eq!(end.body["decision"]["body"]["reason_code"], "undo_failed");

    let active = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    assert_eq!(active.body["runs"], json!([]), "{}", active.body);
}

/// A child that completes still fans in as `completed`, and one that the
/// cell ended otherwise but a client claims completed is the cell's
/// `409 child_outcome_mismatch` (the mock cell keeps the cell's rule).
#[tokio::test]
async fn the_mock_cell_keeps_the_cells_fan_in_outcome_rule() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fr", "seat-fr", CellPool::Desktop)
            .await;
    let parent = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "coding-fanout", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let mut pcur = Cursor::from_start(&parent);
    let (_, spawn) = pcur.step(&owner, receipt(&["plan"])).await;
    let (child_id, mut ccur) = child_of(&spawn);
    let (kind, done) = ccur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    let end = fan_in(&owner, &pcur, &child_id, &done.body["run_token"]).await;
    assert_eq!(end.status, StatusCode::OK, "{}", end.body);
    assert_eq!(end.body["decision"]["body"]["outcome"], "succeeded");
}

/// The mock's `409 child_outcome_mismatch`: a claim the gateway lets
/// through (the proof says completed) but that the cell has recorded
/// otherwise is refused by the cell, and the gateway answers `409` and
/// keeps the parent where it was, so the right claim still fans in.
#[tokio::test]
async fn a_fan_in_the_cell_finds_mismatched_is_a_conflict() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fm", "seat-fm", CellPool::Desktop)
            .await;
    let parent = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "coding-fanout", "issue": issue(), "protocol_version": "v2"}),
        )
        .await;
    let mut pcur = Cursor::from_start(&parent);
    let (_, spawn) = pcur.step(&owner, receipt(&["plan"])).await;
    let (child_id, mut ccur) = child_of(&spawn);
    let (kind, done) = ccur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", done.body);
    // The cell records the child as refused, though its proof says done.
    t.desktop[0].record_child_outcomes(InternalCellDecision::NotDelivered(None));
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let end = fan_in(&owner, &pcur, &child_id, &done.body["run_token"]).await;
    assert_eq!(end.status, StatusCode::CONFLICT, "{}", end.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before + 1);
    // The cell's own record again: the same claim fans in.
    t.desktop[0].record_child_outcomes(InternalCellDecision::Complete(None));
    let end = fan_in(&owner, &pcur, &child_id, &done.body["run_token"]).await;
    assert_eq!(end.status, StatusCode::OK, "{}", end.body);
    assert_eq!(end.body["decision"]["body"]["outcome"], "succeeded");
}

/// A start that declares `calls_and_fill` in the header passes it to the
/// cell; one that does not gets the cell's `422 client_update_required`
/// as `PROTOCOL.UPDATE_REQUIRED`, as for `for_each`.
#[tokio::test]
async fn a_start_declaring_calls_and_fill_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ca", "seat-ca", CellPool::Desktop)
            .await;
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    let caps: Vec<String> =
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities");
    assert!(caps.iter().any(|c| c == "calls_and_fill"), "{caps:?}");
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    let r = owner.start_v2("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
}

// ── Tamma #805 (engine 10): seats, votes and next_flow ──────────────

/// A review step's `seats` and `pass` reach the client as the cell sent
/// them. One outside the cell's own shape (`CatalogFlowPolicy.ValidateSeats`
/// and `StepFor`) is the cell's fault (`502`).
#[tokio::test]
async fn seats_and_pass_reach_the_client_within_bounds() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-se", "seat-se", CellPool::Desktop)
            .await;
    let panel = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["pass"] == "all")
        .expect("a panel")
        .clone();
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let step: tamma_brain_protocol::internal::InternalStep =
            serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let trio = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["pass"] == "majority")
        .expect("a review by three")
        .clone();
    for good in [panel.clone(), trio] {
        let r = send(good.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let body = &r.body["decision"]["body"];
        assert_eq!(body["seats"], good["seats"], "{}", r.body);
        assert_eq!(body["pass"], good["pass"], "{}", r.body);
    }
    // Without them, the step carries neither.
    let plain = f["decisions"][0]["body"].clone();
    let r = send(plain).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = r.body["decision"]["body"].as_object().expect("step");
    assert!(!body.contains_key("seats") && !body.contains_key("pass"));

    let edits: Vec<(&str, Edit)> = vec![
        (
            "seats without pass",
            Box::new(|s| {
                s.as_object_mut().expect("step").remove("pass");
            }),
        ),
        (
            "pass without seats",
            Box::new(|s| {
                s.as_object_mut().expect("step").remove("seats");
            }),
        ),
        ("no seats", Box::new(|s| s["seats"] = json!([]))),
        (
            "seven seats",
            Box::new(|s| {
                s["seats"] = json!([
                    "reviewer",
                    "pentester",
                    "tech_writer",
                    "ux_designer",
                    "dba",
                    "support",
                    "tester"
                ])
            }),
        ),
        (
            "a seat twice",
            Box::new(|s| s["seats"] = json!(["reviewer", "tester", "reviewer"])),
        ),
        (
            "a legacy role",
            Box::new(|s| s["seats"] = json!(["reviewer", "planner"])),
        ),
        (
            "not a review",
            Box::new(|s| {
                s.as_object_mut().expect("step").remove("review_vote");
            }),
        ),
        (
            "review_vote false",
            Box::new(|s| s["review_vote"] = json!(false)),
        ),
    ];
    for (what, edit) in edits {
        let mut s = panel.clone();
        edit(&mut s);
        let r = send(s).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

/// A receipt's `votes` reach the cell unchanged, with the `result` they
/// come with; a receipt without them carries none. Votes outside the
/// cell's bounds are refused before the cell with its code, on next-step
/// and on evaluate; the cell's own refusals reach the client with theirs.
#[tokio::test]
async fn receipt_votes_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-vo", "seat-vo", CellPool::Desktop)
            .await;
    let voted: Vec<Value> = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .filter(|r| r.get("votes").is_some())
        .cloned()
        .collect();
    assert!(voted.len() >= 2);
    for example in voted.iter().map(Some).chain([None]) {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        if let Some(e) = example {
            r["votes"] = e["votes"].clone();
            r["result"] = e["result"].clone();
        }
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::OK, "{}", next.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
        match example {
            Some(e) => {
                assert_eq!(hit.body["receipt"]["votes"], e["votes"]);
                assert_eq!(hit.body["receipt"]["result"], e["result"]);
            }
            None => assert!(hit.body["receipt"].get("votes").is_none()),
        }
    }

    let votes = |a: i64, r: i64, u: i64| json!({"approved": a, "rejected": r, "undecided": u});
    let before = (
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        t.desktop[0].hits_on(PATH_EVALUATE).len(),
    );
    for (what, bad) in [
        ("below zero", votes(-1, 0, 0)),
        ("more than six", votes(4, 2, 1)),
        (
            "past the cell's int sum",
            votes(2_147_483_647, 2_147_483_647, 2),
        ),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r["votes"] = bad;
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r.clone())
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_REQUEST,
            "{what}: {}",
            next.body
        );
        assert_eq!(next.body["message"], "bad request: invalid_votes", "{what}");
        let eval = owner
            .post(
                "/v1/workflows/evaluate",
                json!({"run_token": cur.run_token, "kind": "gate", "autonomy": "guided",
                       "receipt": r}),
            )
            .await;
        assert_eq!(
            eval.status,
            StatusCode::BAD_REQUEST,
            "{what}: {}",
            eval.body
        );
        assert_eq!(eval.body["message"], "bad request: invalid_votes", "{what}");
    }
    assert_eq!(
        (
            t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
            t.desktop[0].hits_on(PATH_EVALUATE).len(),
        ),
        before
    );

    for code in ["unexpected_votes", "invalid_votes"] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r["votes"] = votes(3, 0, 0);
        r["result"] = json!("approved");
        t.desktop[0].fail_next_with_error(400, code);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_REQUEST,
            "{code}: {}",
            next.body
        );
        assert_eq!(next.body["message"], format!("bad request: {code}"));
    }
}

/// A panel whose votes do not bear out its result fails as `votes_invalid`,
/// which reaches the client unchanged.
#[tokio::test]
async fn votes_invalid_reaches_the_client_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-vi", "seat-vi", CellPool::Desktop)
            .await;
    let example = f["escalations"]
        .as_array()
        .expect("escalations")
        .iter()
        .find(|e| e["reason_code"] == "votes_invalid")
        .expect("votes_invalid")
        .clone();
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::Escalate(
        serde_json::from_value(example.clone()).expect("escalation"),
    ));
    let (kind, r) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "escalate", "{}", r.body);
    assert_eq!(r.body["decision"]["body"], example);
}

/// `complete`'s `next_flow` reaches the client on the run's summary, as
/// the cell pinned it; without one there is none. One the cell could not
/// have made is the cell's fault (`502`), never passed on.
#[tokio::test]
async fn complete_offers_the_next_flow_to_the_client() {
    use tamma_brain_protocol::internal::InternalCompleteBody;
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-nf", "seat-nf", CellPool::Desktop)
            .await;
    let offer = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["kind"] == "complete" && d["body"].get("next_flow").is_some())
        .expect("an offer")["body"]
        .clone();
    let (owner, t) = (&owner, &t);
    let finish = |body: Value| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let body: InternalCompleteBody = serde_json::from_value(body).expect("body");
        t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let done = finish(offer.clone()).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert_eq!(done.body["decision"]["kind"], "complete", "{}", done.body);
    let summary = &done.body["decision"]["body"];
    assert_eq!(summary["next_flow"], offer["next_flow"], "{}", done.body);
    assert_eq!(summary["outcome"], "succeeded");
    assert_eq!(summary["stage_id"], offer["stage_id"]);

    let mut plain = offer.clone();
    plain.as_object_mut().expect("body").remove("next_flow");
    let done = finish(plain).await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.body["decision"]["body"].get("next_flow").is_none());

    for (what, next) in [
        (
            "an id with capitals",
            json!({"workflow_id": "Sample", "version": "1.0.0"}),
        ),
        (
            "an id too long",
            json!({"workflow_id": "a".repeat(65), "version": "1.0.0"}),
        ),
        (
            "a range",
            json!({"workflow_id": "sample", "version": "^1.0.0"}),
        ),
        (
            "a pre-release",
            json!({"workflow_id": "sample", "version": "1.0.0-rc1"}),
        ),
        (
            "no version",
            json!({"workflow_id": "sample", "version": ""}),
        ),
    ] {
        let mut body = offer.clone();
        body["next_flow"] = next;
        let r = finish(body).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

/// A start that declares `seats` in the header passes it to the cell; one
/// that does not gets the cell's `422 client_update_required` as
/// `PROTOCOL.UPDATE_REQUIRED`, as for `for_each` and `calls_and_fill`.
#[tokio::test]
async fn a_start_declaring_seats_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sc", "seat-sc", CellPool::Desktop)
            .await;
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill, seats",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    let caps: Vec<String> =
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities");
    assert!(caps.iter().any(|c| c == "seats"), "{caps:?}");
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    let r = owner.start_v2("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
}

/// Tamma #806 (engine 11): the fixture's spawn answer of a stage that runs
/// one flow per target, in `mode`, as the cell would send it for `start`.
fn per_target_spawn(f: &Value, start: &Value, mode: &str) -> Value {
    let d = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["body"]["for_each"]["mode"] == mode)
        .unwrap_or_else(|| panic!("a {mode} spawn"))
        .clone();
    json!({
        "elsa_instance_id": "inst-parent",
        "bookmark_token": "bm-parent",
        "workflow_version": start["workflow_version"],
        "pack_version": start["pack_version"],
        "decision": d,
    })
}

/// Tamma #806: a stage that runs one flow per target reaches the client
/// as the cell sent it: `for_each`, `output` and `count_targets`, each
/// child's `target` and inputs (the cell's `index` and `count` too), and
/// `child_states` with `ended` children and their targets, each child named
/// by the run id the client holds for it.
#[tokio::test]
async fn a_flow_per_target_reaches_the_client() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-pt", "seat-pt", CellPool::Desktop)
            .await;
    let engine = &t.h.state.engine;
    for mode in ["parallel", "sequential"] {
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let cur = Cursor::from_start(&start);
        let sent = per_target_spawn(&f, &start.body, mode);
        t.desktop[0].fail_next_with_body(200, sent.clone());
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(next.status, StatusCode::OK, "{mode}: {}", next.body);
        assert_eq!(next.body["decision"]["kind"], "spawn_sub_workflows");
        let body = &next.body["decision"]["body"];
        let cell = &sent["decision"]["body"];
        for key in ["for_each", "output", "count_targets"] {
            assert_eq!(body[key], cell[key], "{mode} {key}");
        }
        let run_id = uuid_of(&start.body["run_id"]);
        let id_of = |inst: &Value| {
            json!(engine
                .child_run_id(&run_id, inst.as_str().expect("instance"))
                .to_string())
        };
        let sent_children = cell["children"].as_array().expect("children");
        let got = body["children"].as_array().expect("children");
        assert_eq!(got.len(), sent_children.len(), "{mode}");
        for (got, sent) in got.iter().zip(sent_children) {
            assert_eq!(got["child_run_id"], id_of(&sent["elsa_instance_id"]));
            assert_eq!(got["target"], sent["target"]);
            assert_eq!(got["inputs"], sent["inputs"]);
            assert_eq!(got["reads_stages"], sent["reads_stages"]);
        }
        let want: Vec<Value> = cell["child_states"]
            .as_array()
            .expect("child_states")
            .iter()
            .map(|s| {
                json!({"child_run_id": id_of(&s["child_run_id"]), "state": s["state"],
                       "target": s["target"]})
            })
            .collect();
        assert_eq!(body["child_states"], json!(want), "{mode}");
        let raw = String::from_utf8_lossy(&next.raw);
        assert!(
            !raw.contains("inst-part") && !raw.contains("inst-step"),
            "{raw}"
        );
    }
}

/// Tamma #806: a spawn answer the cell would never make is the cell's fault
/// (`502`), never passed to the client.
#[tokio::test]
async fn a_flow_per_target_out_of_the_cells_bounds_is_refused() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-pb", "seat-pb", CellPool::Desktop)
            .await;
    let (owner, t) = (&owner, &t);
    let send = |answer: Value| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut answer = answer;
        answer["workflow_version"] = start.body["workflow_version"].clone();
        answer["pack_version"] = start.body["pack_version"].clone();
        t.desktop[0].fail_next_with_body(200, answer);
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let parallel = per_target_spawn(&f, &json!({}), "parallel");
    let sequential = per_target_spawn(&f, &json!({}), "sequential");
    let single = sub_flow_spawn(&f, &json!({}), f_states(&f));
    let other_inputs = |n: usize| -> Value {
        (0..n)
            .map(|i| (format!("in_{i}"), json!("x")))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    // Within bounds: sixteen inputs of the parent's and the cell's two.
    let mut full = parallel.clone();
    let mut inputs = other_inputs(16);
    inputs["index"] = json!("0");
    inputs["count"] = json!("4");
    full["decision"]["body"]["children"][0]["inputs"] = inputs;
    // A round that starts again: only the targets left, in any order.
    let again = json!({
        "elsa_instance_id": "inst-parent",
        "bookmark_token": "bm-parent",
        "decision": f["decisions"]
            .as_array()
            .expect("decisions")
            .iter()
            .find(|d| {
                d["body"]["children"].as_array().is_some_and(|c| {
                    c.len() == 2 && c[0]["target"] == "target-1" && c[1]["target"] == "target-4"
                })
            })
            .expect("a round of target-1 and target-4"),
    });
    let mut reversed = again.clone();
    reversed["decision"]["body"]["children"]
        .as_array_mut()
        .expect("children")
        .reverse();
    for (what, good) in [
        ("parallel", parallel.clone()),
        ("sequential", sequential.clone()),
        ("all inputs", full),
        ("targets left", again.clone()),
        ("targets left, last first", reversed),
    ] {
        let r = send(good).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
    }
    let edits: Vec<(&str, &Value, Edit)> = vec![
        (
            "max above 8",
            &parallel,
            Box::new(|b| b["for_each"]["max"] = json!(9)),
        ),
        (
            "max 0",
            &parallel,
            Box::new(|b| b["for_each"]["max"] = json!(0)),
        ),
        (
            "from_stage not an id",
            &parallel,
            Box::new(|b| b["for_each"]["from_stage"] = json!("find parts")),
        ),
        (
            "output with a report",
            &parallel,
            Box::new(|b| b["output"]["report"] = json!({"met": {"count": true}})),
        ),
        (
            "output empty",
            &parallel,
            Box::new(|b| b["output"] = json!({})),
        ),
        (
            // The cell's `CatalogFlowPolicy.SubFlows`: a fan-out's output
            // is `local` only.
            "output with repair_turns",
            &parallel,
            Box::new(|b| b["output"]["repair_turns"] = json!(1)),
        ),
        (
            "a child without a target",
            &parallel,
            Box::new(|b| {
                b["children"][0]
                    .as_object_mut()
                    .expect("child")
                    .remove("target");
            }),
        ),
        (
            "a target at max",
            &parallel,
            Box::new(|b| {
                b["children"][1]["target"] = json!("target-4");
                b["child_states"][2]["target"] = json!("target-4");
            }),
        ),
        (
            "a target with a leading zero",
            &parallel,
            Box::new(|b| {
                b["children"][0]["target"] = json!("target-00");
                b["child_states"][0]["target"] = json!("target-00");
            }),
        ),
        (
            "two children for one target",
            &parallel,
            Box::new(|b| b["child_states"][3]["target"] = json!("target-1")),
        ),
        (
            "a child with two targets",
            &parallel,
            Box::new(|b| {
                b["child_states"].as_array_mut().expect("states").pop();
                b["child_states"][0]["target"] = json!("target-3");
            }),
        ),
        (
            "a state without a target",
            &parallel,
            Box::new(|b| {
                b["child_states"][3]
                    .as_object_mut()
                    .expect("state")
                    .remove("target");
            }),
        ),
        (
            "an ended child at a step",
            &parallel,
            Box::new(|b| b["child_states"][0]["state"] = json!("ended")),
        ),
        (
            "two children in a sequential round",
            &sequential,
            Box::new(|b| {
                b["child_states"]
                    .as_array_mut()
                    .expect("states")
                    .push(json!({"child_run_id": "inst-step-2", "state": "running",
                                 "target": "target-2"}));
            }),
        ),
        (
            "count_targets false",
            &sequential,
            Box::new(|b| b["count_targets"] = json!(false)),
        ),
        (
            "count_targets on a flow per target",
            &sequential,
            Box::new(|b| b["count_targets"] = json!(true)),
        ),
        (
            "a child twice in a sequential answer",
            &sequential,
            Box::new(|b| {
                let c = b["children"][0].clone();
                b["children"].as_array_mut().expect("children").push(c);
            }),
        ),
        (
            "a child twice in a parallel answer",
            &parallel,
            Box::new(|b| {
                let c = b["children"][1].clone();
                b["children"].as_array_mut().expect("children").push(c);
            }),
        ),
        (
            "a child twice without for_each",
            &single,
            Box::new(|b| {
                let c = b["children"][0].clone();
                b["children"].as_array_mut().expect("children").push(c);
            }),
        ),
        (
            "a child at a step without a state",
            &parallel,
            Box::new(|b| {
                b["child_states"].as_array_mut().expect("states").remove(0);
            }),
        ),
        (
            "a child at a step waiting for a person",
            &parallel,
            Box::new(|b| b["child_states"][2]["state"] = json!("waiting_for_person")),
        ),
        (
            "no child states at all",
            &sequential,
            Box::new(|b| {
                b.as_object_mut().expect("body").remove("child_states");
            }),
        ),
        (
            "a retry round whose state names another child",
            &again,
            Box::new(|b| b["child_states"][1]["child_run_id"] = json!("inst-again-9")),
        ),
        (
            "an index not the target's",
            &parallel,
            Box::new(|b| b["children"][0]["inputs"]["index"] = json!("1")),
        ),
        (
            "an index with a leading zero",
            &parallel,
            Box::new(|b| b["children"][0]["inputs"]["index"] = json!("00")),
        ),
        (
            "a count above max",
            &parallel,
            Box::new(|b| b["children"][0]["inputs"]["count"] = json!("5")),
        ),
        (
            "a count not above the target",
            &parallel,
            Box::new(|b| b["children"][1]["inputs"]["count"] = json!("2")),
        ),
        (
            "seventeen inputs of the parent's",
            &parallel,
            Box::new(move |b| b["children"][0]["inputs"] = other_inputs(17)),
        ),
        (
            "a target without for_each",
            &single,
            Box::new(|b| b["children"][0]["target"] = json!("target-0")),
        ),
        (
            "a state's target without for_each",
            &single,
            Box::new(|b| b["child_states"][1]["target"] = json!("target-0")),
        ),
        (
            "ended without for_each",
            &single,
            Box::new(|b| b["child_states"][1]["state"] = json!("ended")),
        ),
        (
            "output without for_each",
            &single,
            Box::new(|b| b["output"] = json!({"local": {"summary": {"max_items": 5}}})),
        ),
        (
            "a for_each without targets",
            &single,
            Box::new(|b| {
                b["for_each"] =
                    json!({"from_stage": "find", "max": 4, "mode": "parallel", "on_error": "stop"})
            }),
        ),
    ];
    for (what, base, edit) in edits {
        let mut answer = base.clone();
        edit(&mut answer["decision"]["body"]);
        let r = send(answer).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
    }
}

/// Tamma #806: a step's `for_each` stays sequential and stops at the
/// first failure, and its `count_targets` is only ever `true`, which
/// reaches the client unchanged.
#[tokio::test]
async fn a_step_counts_targets_and_its_for_each_stays_sequential() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ct", "seat-ct", CellPool::Desktop)
            .await;
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let step: tamma_brain_protocol::internal::InternalStep =
            serde_json::from_value(step).expect("step");
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::Execute(step));
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    let find = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["count_targets"] == true)
        .expect("a step that counts")
        .clone();
    let r = send(find.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["count_targets"], true);
    let mut not = find.clone();
    not["count_targets"] = json!(false);
    let r = send(not).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    for (key, value) in [("mode", "parallel"), ("on_error", "continue")] {
        let mut step = f["steps"][0].clone();
        step["for_each"][key] = json!(value);
        let r = send(step).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{key}: {}", r.body);
    }
}

/// Tamma #806: a receipt's `targets` and a fan-in's `merge_conflict` reach
/// the cell unchanged; `targets` out of the cell's bounds is refused with
/// its code on next-step and evaluate alike, and the cell's own codes reach
/// the client unchanged.
#[tokio::test]
async fn receipt_targets_and_merge_conflicts_reach_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-tg", "seat-tg", CellPool::Desktop)
            .await;
    let examples: Vec<Value> = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .filter(|r| {
            r.get("targets").is_some()
                || r["items"]
                    .as_array()
                    .is_some_and(|i| i.iter().any(|i| i["reason_code"] == "merge_conflict"))
        })
        .cloned()
        .collect();
    assert!(examples.len() >= 2);
    for e in &examples {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        for key in ["status", "targets", "items"] {
            if let Some(v) = e.get(key) {
                r[key] = v.clone();
            }
        }
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(next.status, StatusCode::OK, "{}", next.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
        for key in ["targets", "items"] {
            assert_eq!(hit.body["receipt"].get(key), e.get(key), "{key}");
        }
    }
    let before = (
        t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
        t.desktop[0].hits_on(PATH_EVALUATE).len(),
    );
    for bad in [-1, 1_000_001, i64::from(i32::MAX)] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r["targets"] = json!(bad);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r.clone())
            .await;
        assert_eq!(next.status, StatusCode::BAD_REQUEST, "{bad}: {}", next.body);
        assert_eq!(
            next.body["message"], "bad request: invalid_targets",
            "{bad}"
        );
        let eval = owner
            .post(
                "/v1/workflows/evaluate",
                json!({"run_token": cur.run_token, "kind": "gate", "autonomy": "guided",
                       "receipt": r}),
            )
            .await;
        assert_eq!(eval.status, StatusCode::BAD_REQUEST, "{bad}: {}", eval.body);
        assert_eq!(
            eval.body["message"], "bad request: invalid_targets",
            "{bad}"
        );
    }
    assert_eq!(
        (
            t.desktop[0].hits_on(PATH_NEXT_STEP).len(),
            t.desktop[0].hits_on(PATH_EVALUATE).len(),
        ),
        before
    );
    for code in ["unexpected_targets", "invalid_targets", "invalid_items"] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut r = receipt(&["plan"]);
        r["targets"] = json!(3);
        t.desktop[0].fail_next_with_error(400, code);
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(
            next.status,
            StatusCode::BAD_REQUEST,
            "{code}: {}",
            next.body
        );
        assert_eq!(next.body["message"], format!("bad request: {code}"));
    }
}

/// A stage with more targets than its `max` fails as `too_many_items`,
/// which reaches the client unchanged.
#[tokio::test]
async fn too_many_items_reaches_the_client_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-tm", "seat-tm", CellPool::Desktop)
            .await;
    let example = f["escalations"]
        .as_array()
        .expect("escalations")
        .iter()
        .find(|e| e["reason_code"] == "too_many_items")
        .expect("too_many_items")
        .clone();
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::Escalate(
        serde_json::from_value(example.clone()).expect("escalation"),
    ));
    let (kind, r) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "escalate", "{}", r.body);
    assert_eq!(r.body["decision"]["body"], example);
}

/// Tamma #806: an active run's `child_states` keep each child's target and
/// list the ended ones, named by the run ids the client holds. A run whose
/// states the cell could not have made (`ended` without a target) fails the
/// list.
#[tokio::test]
async fn active_runs_show_ended_children_and_their_targets() {
    use tamma_brain_protocol::{ChildRunState, ChildState};
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ae", "seat-ae", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut cur = Cursor::from_start(&start);
    let (kind, spawn) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let run_id = uuid_of(&start.body["run_id"]);
    let state = |inst: &str, state, target: Option<&str>| {
        ChildState::new(inst.into(), state, target.map(Into::into))
    };
    let (owner, start) = (&owner, &start);
    let active = move || async move {
        let r = owner.post("/v1/workflows/active", json!({})).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.body["runs"]
            .as_array()
            .expect("runs")
            .iter()
            .find(|run| run["run_id"] == start.body["run_id"])
            .cloned()
    };
    t.desktop[0].active_child_states(Some(vec![
        state("inst-part-0", ChildRunState::Ended, Some("target-0")),
        state(
            "inst-part-1",
            ChildRunState::WaitingForPerson,
            Some("target-1"),
        ),
    ]));
    let run = active().await.expect("the parent run");
    let id = |inst: &str| t.h.state.engine.child_run_id(&run_id, inst).to_string();
    assert_eq!(
        run["child_states"],
        json!([
            {"child_run_id": id("inst-part-0"), "state": "ended", "target": "target-0"},
            {"child_run_id": id("inst-part-1"), "state": "waiting_for_person",
             "target": "target-1"},
        ])
    );
    for bad in [
        vec![state("inst-part-0", ChildRunState::Ended, None)],
        vec![state(
            "inst-part-0",
            ChildRunState::Running,
            Some("target-8"),
        )],
        vec![
            state("inst-part-0", ChildRunState::Running, Some("target-0")),
            state("inst-part-0", ChildRunState::Ended, Some("target-0")),
        ],
    ] {
        t.desktop[0].active_child_states(Some(bad.clone()));
        let r = owner.post("/v1/workflows/active", json!({})).await;
        assert_incomplete(&format!("{bad:?}"), &r);
    }
}

/// A start that declares `for_each_flows` in the header passes it to the
/// cell; one that does not gets the cell's `422 client_update_required` as
/// `PROTOCOL.UPDATE_REQUIRED`, as for `seats`.
#[tokio::test]
async fn a_start_declaring_for_each_flows_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-fe", "seat-fe", CellPool::Desktop)
            .await;
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    let caps: Vec<String> =
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities");
    assert!(caps.iter().any(|c| c == "for_each_flows"), "{caps:?}");
    t.desktop[0].fail_next_with_error(422, "client_update_required");
    let r = owner.start_v2("single-issue-cycle").await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
    assert_eq!(r.body["code"], "PROTOCOL.UPDATE_REQUIRED", "{}", r.body);
}

/// Each child of a spawn answer: its run id, its target and a cursor for
/// its token.
fn children_of(spawn: &Resp) -> Vec<(Value, Value, Cursor)> {
    spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
        .iter()
        .map(|ch| {
            let cur = Cursor {
                run_token: ch["child_run_token"].clone(),
                step_seq: ch["directive"]["step_seq"].as_u64().expect("seq"),
                stage: ch["directive"]["stage_id"]
                    .as_str()
                    .expect("stage")
                    .to_string(),
            };
            (ch["child_run_id"].clone(), ch["target"].clone(), cur)
        })
        .collect()
}

/// A fan-in of a flow per target: each child's completion proof, and one
/// item per child, `succeeded` unless `items` says otherwise.
async fn fan_in_items(
    owner: &Client<'_>,
    parent: &Cursor,
    proofs: &[(Value, Value)],
    items: Value,
) -> Resp {
    let mut r = receipt(&[]);
    r["child_summaries"] = proofs
        .iter()
        .map(|(id, proof)| json!({"child_run_id": id, "outcome": "completed", "completion_proof": proof}))
        .collect();
    r["items"] = items;
    if r["items"]
        .as_array()
        .is_some_and(|i| i.iter().any(|i| i["status"] != "succeeded"))
    {
        r["status"] = json!("failed");
    }
    owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, r)
        .await
}

fn succeeded(targets: &[&Value]) -> Value {
    targets
        .iter()
        .map(|t| json!({"id": t, "status": "succeeded"}))
        .collect()
}

/// The (instance, run id, spawn tag) a parent token waits for, sorted.
fn waits_for(h: &Harness, token: &Value) -> Vec<(String, String, bool)> {
    let p = h
        .state
        .engine
        .tokens()
        .open_unchecked_expiry(token.as_str().expect("token"))
        .expect("parent");
    assert_eq!(p.pending_child_instances.len(), p.pending_children.len());
    assert_eq!(p.pending_child_spawns.len(), p.pending_children.len());
    let mut w: Vec<_> = p
        .pending_child_instances
        .iter()
        .zip(&p.pending_children)
        .zip(&p.pending_child_spawns)
        .map(|((i, id), tag)| (i.clone(), id.to_string(), *tag != [0; 16]))
        .collect();
    w.sort();
    w
}

/// Tamma #806, end to end with the cell's own spawn answers: eight children
/// at once, each named by the id derived from its instance, with the
/// parent's token mapping each instance and keeping its spawn bookmark
/// (v7). A re-ask that lists them in another order names the same
/// children; one after all of them ended lists them as `ended` and none
/// at a step. The fan-in brings eight completion proofs, and a completed
/// child that could not be merged reaches the cell as `failed` with
/// `merge_conflict`.
#[tokio::test]
async fn eight_children_at_once_keep_their_ids_through_reasks_and_fan_in() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e8", "seat-e8", CellPool::Desktop)
            .await;
    let start = owner.start_v2("each-parallel").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let mut plan = receipt(&["plan"]);
    plan["targets"] = json!(8);
    let spawn = owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, plan)
        .await;
    assert_eq!(
        parent.apply(&spawn),
        "spawn_sub_workflows",
        "{}",
        spawn.body
    );
    let body = &spawn.body["decision"]["body"];
    assert_eq!(body["for_each"]["mode"], "parallel");
    let first = children_of(&spawn);
    assert_eq!(first.len(), 8);
    let run_id = uuid_of(&start.body["run_id"]);
    let engine = &t.h.state.engine;
    let mut mapped = Vec::new();
    let mut target_of = std::collections::HashMap::new();
    for (n, (id, target, cur)) in first.iter().enumerate() {
        assert_eq!(target, &json!(format!("target-{n}")));
        let instance = engine
            .tokens()
            .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
            .expect("child")
            .cell
            .expect("cursor")
            .elsa_instance_id;
        assert_eq!(uuid_of(id), engine.child_run_id(&run_id, &instance));
        assert_eq!(body["children"][n]["inputs"]["index"], json!(n.to_string()));
        assert_eq!(body["children"][n]["inputs"]["count"], json!("8"));
        target_of.insert(instance.clone(), target.clone());
        mapped.push((instance, id.as_str().expect("id").to_string(), true));
    }
    mapped.sort();
    assert_eq!(waits_for(&t.h, &parent.run_token), mapped);

    // Asked again, last first: the same children by the same ids.
    t.desktop[0].reask_reversed(true);
    let again = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let reordered = children_of(&again);
    let ids =
        |c: &[(Value, Value, Cursor)]| -> Vec<Value> { c.iter().map(|c| c.0.clone()).collect() };
    let mut want = ids(&first);
    want.reverse();
    assert_eq!(ids(&reordered), want);
    parent.apply(&again);
    assert_eq!(waits_for(&t.h, &parent.run_token), mapped);

    // Every child ends; asked again, all of them are `ended` and none is
    // at a step.
    let mut proofs = Vec::new();
    for (id, _, mut cur) in reordered {
        let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        proofs.push((id, done.body["run_token"].clone()));
    }
    let ended = owner
        .respond(json!({"run_token": parent.run_token, "resume_state": "suspended"}))
        .await;
    assert_eq!(ended.status, StatusCode::OK, "{}", ended.body);
    let b = &ended.body["decision"]["body"];
    assert_eq!(b["children"], json!([]));
    let states = b["child_states"].as_array().expect("states");
    assert_eq!(states.len(), 8);
    assert!(states.iter().all(|s| s["state"] == "ended"));
    let mut named: Vec<Value> = states.iter().map(|s| s["child_run_id"].clone()).collect();
    named.sort_by_key(|v| v.to_string());
    let mut all = ids(&first);
    all.sort_by_key(|v| v.to_string());
    assert_eq!(named, all);
    parent.apply(&ended);
    assert_eq!(waits_for(&t.h, &parent.run_token), mapped);

    // The fan-in: eight proofs, one completed child that could not be
    // merged.
    let targets: Vec<Value> = first.iter().map(|c| c.1.clone()).collect();
    let mut items = succeeded(&targets.iter().collect::<Vec<_>>());
    items[5] = json!({"id": "target-5", "status": "failed", "reason_code": "merge_conflict"});
    let joined = fan_in_items(&owner, &parent, &proofs, items.clone()).await;
    assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
    assert_eq!(
        joined.body["decision"]["kind"], "escalate",
        "{}",
        joined.body
    );
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
    assert_eq!(hit.body["receipt"]["items"], items);
    let children = hit.body["children"].as_array().expect("children");
    assert_eq!(children.len(), 8);
    assert!(children.iter().all(|c| c["outcome"] == "completed"));
    // Each proof reaches the cell as the child of its item: one child per
    // item, each by the instance the item's target was spawned as.
    let mut forwarded: Vec<String> = children
        .iter()
        .map(|c| {
            target_of[c["elsa_instance_id"].as_str().expect("instance")]
                .as_str()
                .expect("target")
                .to_string()
        })
        .collect();
    forwarded.sort();
    let mut reported: Vec<String> = items
        .as_array()
        .expect("items")
        .iter()
        .map(|i| i["id"].as_str().expect("id").to_string())
        .collect();
    reported.sort();
    assert_eq!(forwarded, reported);
}

/// Tamma #806: a fan-in that says a completed child failed for another
/// reason gets the cell's `409 child_outcome_mismatch`, with its code.
#[tokio::test]
async fn a_fan_in_that_misreports_a_completed_child_gets_the_cells_code() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-em", "seat-em", CellPool::Desktop)
            .await;
    let start = owner.start_v2("each-parallel").await;
    let mut parent = Cursor::from_start(&start);
    let mut plan = receipt(&["plan"]);
    plan["targets"] = json!(2);
    let spawn = owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, plan)
        .await;
    assert_eq!(
        parent.apply(&spawn),
        "spawn_sub_workflows",
        "{}",
        spawn.body
    );
    let mut proofs = Vec::new();
    for (id, _, mut cur) in children_of(&spawn) {
        let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        proofs.push((id, done.body["run_token"].clone()));
    }
    let r = fan_in_items(
        &owner,
        &parent,
        &proofs,
        json!([{"id": "target-0", "status": "succeeded"},
               {"id": "target-1", "status": "failed", "reason_code": "failed"}]),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["code"], "conflict", "{}", r.body);
    assert_eq!(r.body["message"], "conflict: child_outcome_mismatch");
}

/// Tamma #806: a sequential stage runs one child at a time. Its fan-in
/// answers the next child at the same stage, which the parent then waits
/// for alone: the last round's proof no longer counts.
#[tokio::test]
async fn a_sequential_round_answers_the_next_child_and_refuses_the_last_rounds_proof() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-es", "seat-es", CellPool::Desktop)
            .await;
    let start = owner.start_v2("each-sequential").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let mut plan = receipt(&["plan"]);
    plan["targets"] = json!(3);
    let mut spawn = owner
        .next(&parent.run_token, parent.step_seq, &parent.stage, plan)
        .await;
    assert_eq!(
        parent.apply(&spawn),
        "spawn_sub_workflows",
        "{}",
        spawn.body
    );
    let mut last: Option<(Value, Value)> = None;
    for n in 0..3 {
        let round = children_of(&spawn);
        assert_eq!(round.len(), 1, "{}", spawn.body);
        let (id, target, mut cur) = round.into_iter().next().expect("child");
        assert_eq!(target, json!(format!("target-{n}")));
        assert_eq!(spawn.body["decision"]["body"]["stage_id"], "fan");
        assert_eq!(
            spawn.body["decision"]["body"]["child_states"],
            json!([{"child_run_id": id, "state": "running", "target": target}])
        );
        let waits = waits_for(&t.h, &parent.run_token);
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].1, id.as_str().expect("id"));
        if let Some(old) = &last {
            assert_ne!(old.0, id);
            let stale = fan_in_items(&owner, &parent, std::slice::from_ref(old), json!([])).await;
            assert_eq!(stale.status, StatusCode::BAD_REQUEST, "{}", stale.body);
        }
        let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        let proof = (id, done.body["run_token"].clone());
        let next = fan_in_items(
            &owner,
            &parent,
            std::slice::from_ref(&proof),
            succeeded(&[&target]),
        )
        .await;
        let kind = parent.apply(&next);
        if n < 2 {
            assert_eq!(kind, "spawn_sub_workflows", "{}", next.body);
        } else {
            assert_eq!(kind, "complete", "{}", next.body);
        }
        last = Some(proof);
        spawn = next;
    }
}

/// Tamma #806: the ordinary child that makes the list counts its targets.
/// Its spawn carries `count_targets` to the client, and its fan-in's
/// `targets` reaches the cell unchanged.
#[tokio::test]
async fn a_child_that_makes_the_list_counts_its_targets() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ls", "seat-ls", CellPool::Desktop)
            .await;
    let lister = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["body"]["count_targets"] == true)
        .expect("a child that makes the list")
        .clone();
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        json!({"elsa_instance_id": "inst-parent", "bookmark_token": "bm-parent",
               "workflow_version": start.body["workflow_version"],
               "pack_version": start.body["pack_version"], "decision": lister}),
    );
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["body"]["count_targets"], true);
    assert!(r.body["decision"]["body"].get("for_each").is_none());

    // A real round of the mock cell: the spawn of a child that makes the
    // list counts its targets, and its fan-in says how many. A child that
    // makes no list may not (`400 unexpected_targets`, as the bridge).
    for (flow, counts) in [("list-parent", true), ("subflow-parent", false)] {
        let start = owner.start_v2(flow).await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let mut parent = Cursor::from_start(&start);
        let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
        let body = &spawn.body["decision"]["body"];
        if counts {
            assert_eq!(body["count_targets"], true, "{flow}");
        } else {
            assert!(body.get("count_targets").is_none(), "{flow}");
        }
        let (child_id, mut child) = child_of(&spawn);
        let (kind, done) = child.step(&owner, receipt(&["test_report"])).await;
        assert_eq!(kind, "complete", "{}", done.body);
        let mut r = receipt(&[]);
        r["child_summaries"] = json!([{"child_run_id": child_id, "outcome": "completed",
                                       "completion_proof": done.body["run_token"]}]);
        r["targets"] = json!(2);
        let joined = owner
            .next(&parent.run_token, parent.step_seq, &parent.stage, r)
            .await;
        if counts {
            assert_eq!(joined.status, StatusCode::OK, "{}", joined.body);
            let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
            assert_eq!(hit.body["receipt"]["targets"], 2);
        } else {
            assert_eq!(joined.status, StatusCode::BAD_REQUEST, "{}", joined.body);
            assert_eq!(joined.body["message"], "bad request: unexpected_targets");
        }
    }
}

/// Tamma #805: the cell offers a next flow only when a root run ends, so a
/// child's `complete` with one is the cell's fault (`502`).
#[tokio::test]
async fn a_child_never_offers_a_next_flow() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cn", "seat-cn", CellPool::Desktop)
            .await;
    let start = owner.start_v2("subflow-parent").await;
    let mut parent = Cursor::from_start(&start);
    let (kind, spawn) = parent.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows", "{}", spawn.body);
    let (_, child) = child_of(&spawn);
    let child_token =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(child.run_token.as_str().expect("token"))
            .expect("child");
    let cursor = child_token.cell.expect("cursor");
    let complete = |next_flow: Option<Value>| {
        let mut body = json!({"stage_id": "complete", "assumed": false});
        if let Some(n) = next_flow {
            body["next_flow"] = n;
        }
        json!({"elsa_instance_id": cursor.elsa_instance_id, "bookmark_token": "bm-done",
               "workflow_version": "2.3.0", "pack_version": "tamma-elsa@46",
               "decision": {"kind": "complete", "body": body}})
    };
    t.desktop[0].fail_next_with_body(
        200,
        complete(Some(
            json!({"workflow_id": "sample-release", "version": "1.0.0"}),
        )),
    );
    let r = owner
        .next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    t.desktop[0].fail_next_with_body(200, complete(None));
    let r = owner
        .next(
            &child.run_token,
            child.step_seq,
            &child.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "complete", "{}", r.body);
}

/// Tamma #805: a `next_flow` the cell sends as a list of its two values is
/// not one the cell makes (`502`).
#[tokio::test]
async fn a_next_flow_as_a_list_is_refused() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-nl", "seat-nl", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        json!({"elsa_instance_id": "inst-x", "bookmark_token": "bm-x",
               "workflow_version": start.body["workflow_version"],
               "pack_version": start.body["pack_version"],
               "decision": {"kind": "complete", "body": {"stage_id": "complete",
                   "assumed": false, "next_flow": ["sample-release", "1.0.0"]}}}),
    );
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

/// The cell's documented `409` codes reach the client with status 409:
/// `WORKFLOW.NOT_AVAILABLE` and `instance_finished` as the public codes of
/// the same name, every other as the message's code. A code not on the list,
/// or none, stays the generic conflict.
#[tokio::test]
async fn the_cells_conflict_codes_reach_the_client() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let listed: Vec<&str> = f["cell_errors"]
        .as_array()
        .expect("cell_errors")
        .iter()
        .filter(|e| e["status"] == 409)
        .map(|e| e["error"].as_str().expect("error"))
        .collect();
    assert_eq!(listed, tamma_brain_protocol::CELL_CONFLICT_CODES);
    // A seat of its own for each: conflicts in a row look like an attack.
    let t = &t;
    let seats = std::sync::atomic::AtomicUsize::new(0);
    let seats = &seats;
    let send = |body: Value| async move {
        let n = seats.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let owner =
            t.h.client_on("tenant-cc", &format!("seat-cc-{n}"), CellPool::Desktop)
                .await;
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(409, body);
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    for code in listed {
        let r = send(json!({"error": code})).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{code}: {}", r.body);
        match code {
            "WORKFLOW.NOT_AVAILABLE" => assert_eq!(r.body["code"], code, "{}", r.body),
            "instance_finished" => assert_eq!(r.body["code"], code, "{}", r.body),
            _ => {
                assert_eq!(r.body["code"], "conflict", "{code}: {}", r.body);
                assert_eq!(r.body["message"], format!("conflict: {code}"));
            }
        }
    }
    // The cell's older `code` field counts too.
    let r = send(json!({"code": "stale_bookmark"})).await;
    assert_eq!(r.body["message"], "conflict: stale_bookmark", "{}", r.body);
    for body in [
        json!({"error": "sample_future_conflict"}),
        json!({"error": "Stale_Bookmark"}),
        json!({}),
        json!("stale_bookmark"),
    ] {
        let r = send(body.clone()).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{body}: {}", r.body);
        assert_eq!(r.body["code"], "conflict", "{body}");
        assert_eq!(
            r.body["message"], "conflict: workflow cell rejected the step",
            "{body}"
        );
    }
}

/// Only the cell's `instance_finished` tells a cancel that the run has
/// ended. After any other conflict, known or not, the run is still open: the
/// client gets that conflict, and the same cancel ends the run later.
#[tokio::test]
async fn a_cancel_the_cell_refuses_leaves_the_run_open() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let refusals = [
        (
            "WORKFLOW.NOT_AVAILABLE",
            json!({"code": "WORKFLOW.NOT_AVAILABLE",
                   "message": "This workflow is not available right now."}),
        ),
        (
            "instance_state_not_ready",
            json!({"code": "conflict", "message": "conflict: instance_state_not_ready"}),
        ),
        (
            "stale_bookmark",
            json!({"code": "conflict", "message": "conflict: stale_bookmark"}),
        ),
        (
            "sample_future_conflict",
            json!({"code": "conflict", "message": "conflict: workflow cell rejected the step"}),
        ),
    ];
    for (n, (code, body)) in refusals.into_iter().enumerate() {
        let owner =
            t.h.client_on("tenant-cx", &format!("seat-cx-{n}"), CellPool::Desktop)
                .await;
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        t.desktop[0].fail_next_with_error(409, code);
        let r = cancel(&owner, &start.body["run_token"]).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{code}: {}", r.body);
        assert_eq!(r.body, body, "{code}");
        let r = cancel(&owner, &start.body["run_token"]).await;
        assert_eq!(r.status, StatusCode::OK, "{code}: {}", r.body);
        assert_eq!(r.body["decision"]["body"]["code"], "cancelled", "{code}");
    }

    let owner =
        t.h.client_on("tenant-cx", "seat-cx-f", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    t.desktop[0].fail_next_with_error(409, "instance_finished");
    let r = cancel(&owner, &start.body["run_token"]).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(r.body["code"], "instance_finished", "{}", r.body);
}

/// Two cancels of a child the cell ended on its own, with tokens of
/// different ages. The older one reads no record, the newer one claims it
/// (and the position goes), and only then does the older one look for the
/// position: it answers with the record, never a `503`.
#[tokio::test]
async fn an_older_cancel_that_loses_the_claim_gets_the_record() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-lc", "seat-lc", CellPool::Desktop)
            .await;
    let (_parent, _child_id, older, newest) = child_with_two_tokens(&t, &owner).await;
    t.desktop[0].end_children_with(halt(HaltCode::WaitExpired));
    let new = cancel(&owner, &newest.run_token).await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.body);
    // The older cancel's first read ran before the claim above landed.
    store.miss_terminal_once.store(true, Relaxed);
    let old = cancel(&owner, &older.run_token).await;
    assert_eq!(old.status, StatusCode::OK, "{}", old.body);
    assert!(old.raw == new.raw, "{} {}", old.body, new.body);
}

/// Two late answers, with different request ids, to a wait the cell's
/// timer ended: both get the run's one ending, and each is cached under
/// its own request id.
#[tokio::test]
async fn two_late_answers_with_different_request_ids_get_the_same_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    let owner =
        t.h.client_on("tenant-la", "seat-la", CellPool::Desktop)
            .await;
    t.desktop[0].replay_endings(true);
    let (_parent, _child_id, wait) = child_at_a_wait(&t, &owner).await;
    t.desktop[0].end_children_with(halt(HaltCode::WaitExpired));
    let answer = |cid: &str| {
        owner.respond(json!({"run_token": wait, "wait_id": "wait-child-1",
                             "choice": "go", "answered_by": "user",
                             "client_request_id": cid}))
    };
    let a = answer("late-answer-1").await;
    let b = answer("late-answer-2").await;
    for r in [&a, &b] {
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["code"], "wait_expired",
            "{}",
            r.body
        );
    }
    assert!(a.raw == b.raw, "one ending: {} {}", a.body, b.body);
    let asked = t.desktop[0].hits_on(PATH_RESPOND).len();
    let again = answer("late-answer-2").await;
    assert!(replayed(&again), "{}", again.body);
    assert!(again.raw == a.raw, "{}", again.body);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), asked);
}

/// A cell answer with a duplicate key is malformed, body or no body:
/// `502`: a typed decode refuses a field named twice.
#[tokio::test]
async fn a_not_delivered_body_never_hides_a_duplicate_key() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-dk", "seat-dk", CellPool::Desktop)
            .await;
    let (_parent, _child_id, child) = child_one_step_on(&t, &owner).await;
    t.desktop[0].cancel_next_with(InternalCellDecision::NotDelivered(None));
    t.desktop[0].not_delivered_body(json!({"reason_code": "undo_failed"}));
    t.desktop[0].duplicate_instance_id_next_cancel("elsa-instance-made-up");
    let r = cancel(&owner, &child.run_token).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

/// The cell's answer for `start` with `decision`, as the cell would send it.
fn cell_answer(start: &Value, decision: Value) -> Value {
    json!({
        "elsa_instance_id": "inst-parent",
        "bookmark_token": "bm-parent",
        "workflow_version": start["workflow_version"],
        "pack_version": start["pack_version"],
        "decision": decision,
    })
}

/// Tamma engine 13: a step's `prompt` parts reach the client in the step
/// body, next to `stage_id` and `brief`, as the cell sent them and in their
/// order, placeholders unfilled, except the `step` part: the cell sends the
/// brief there, and the client gets the brief it gets, watermark included,
/// byte for byte. A step without one has none. At their bounds (with the
/// watermarked step part) they pass; past them, or with names or keys a
/// source does not take, or a step part that is not the brief, they are the
/// cell's fault (`502`), and no name or text is echoed in the answer.
#[tokio::test]
async fn step_prompt_parts_reach_the_client_unchanged() {
    use tamma_brain_protocol::limits as L;
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sp", "seat-sp", CellPool::Desktop)
            .await;
    let (owner, t) = (&owner, &t);
    let send = |step: Value| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await
    };
    // The shared fixture's step part is not its step's brief; a cell sends
    // the brief there, as Tamma's own step does.
    let mut step = fixture_where(&f, "steps", "prompt");
    let brief = step["brief"].as_str().expect("brief").to_string();
    let n = step["prompt"]["parts"].as_array().expect("parts").len();
    assert_eq!(step["prompt"]["parts"][n - 1]["source"], "step");
    step["prompt"]["parts"][n - 1]["text"] = json!(brief);
    let r = send(step.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "execute");
    let body = &r.body["decision"]["body"];
    assert_eq!(body["stage_id"], step["stage_id"]);
    let compiled = body["compiled_brief"].as_str().expect("brief").to_string();
    assert!(compiled.starts_with(&brief) && compiled.len() > brief.len());
    // The role and action parts unchanged and in order; the step part is the
    // brief the client gets, watermark and all, byte for byte.
    let mut want = step["prompt"].clone();
    want["parts"][n - 1]["text"] = json!(compiled);
    assert_eq!(body["prompt"], want, "{body}");
    // What the watermark adds to the brief, `\n` included: its length
    // varies from step to step, below MARK_ROOM.
    assert!(compiled.len() - brief.len() < MARK_ROOM);

    let mut without = step.clone();
    without.as_object_mut().expect("step").remove("prompt");
    let r = send(without).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body["decision"]["body"].get("prompt").is_none(),
        "{}",
        r.body
    );

    // A step part that is not the cell's brief, two of them, or none: the
    // cell's fault (502), nothing echoed.
    let step_part = json!({"source": "step", "text": brief});
    let role =
        |bytes: usize| json!({"source": "role", "role": "security", "text": "x".repeat(bytes)});
    let act = |bytes: usize| json!({"source": "action", "role": "security", "action": "probe", "text": "x".repeat(bytes)});
    let exactly = |parts: Vec<Value>| {
        let mut s = step.clone();
        s["prompt"] = json!({"parts": parts});
        s
    };
    for (what, parts) in [
        (
            "a step part that is not the brief",
            vec![role(1), json!({"source": "step", "text": "marker-text"})],
        ),
        (
            "two step parts",
            vec![role(1), step_part.clone(), step_part.clone()],
        ),
        ("no step part", vec![role(1)]),
        ("no parts", vec![]),
    ] {
        let r = send(exactly(parts)).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
        assert!(
            !String::from_utf8_lossy(&r.raw).contains("marker-text"),
            "{what}"
        );
    }

    // The other parts, then the step part.
    let with_parts = |mut parts: Vec<Value>| {
        parts.push(step_part.clone());
        exactly(parts)
    };
    let half = L::MAX_PROMPT_TEXT_BYTES / L::MAX_PROMPT_PARTS;
    let full = L::MAX_PROMPT_PART_TEXT_BYTES;
    // Near the bounds, with room for the watermark in the step part.
    for (what, parts) in [
        (
            "eight parts",
            (1..L::MAX_PROMPT_PARTS).map(|_| role(half)).collect(),
        ),
        ("a part at 64 KiB", vec![role(full)]),
        ("a 1-character text", vec![role(1)]),
        (
            "128 KiB in all but the room for the watermark",
            vec![
                role(full),
                act(L::MAX_PROMPT_TEXT_BYTES - full - brief.len() - MARK_ROOM),
            ],
        ),
    ] {
        let sent = with_parts(parts);
        let r = send(sent.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        let mut want = sent["prompt"].clone();
        let last = want["parts"].as_array().expect("parts").len() - 1;
        want["parts"][last]["text"] = r.body["decision"]["body"]["compiled_brief"].clone();
        assert_eq!(r.body["decision"]["body"]["prompt"], want, "{what}");
    }
    // Within the bounds as the cell sent them, past them once the watermark
    // is in the step part: refused (502), never sent past them.
    let at_cell = with_parts(vec![
        role(full),
        act(L::MAX_PROMPT_TEXT_BYTES - full - brief.len()),
    ]);
    let r = send(at_cell).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_GATEWAY,
        "128 KiB at the cell, more with the watermark: {}",
        r.body
    );
    // A brief (and so a step part) of exactly 64 KiB at the cell, within
    // the brief's 32,000 characters.
    let long_brief = format!("{}x", "\u{20ac}".repeat(full / 3));
    assert_eq!(long_brief.len(), full);
    let mut long = exactly(vec![role(1), json!({"source": "step", "text": long_brief})]);
    long["brief"] = json!(long_brief);
    let r = send(long).await;
    assert_eq!(
        r.status,
        StatusCode::BAD_GATEWAY,
        "a 64 KiB step part, more with the watermark: {}",
        r.body
    );

    // Past them, or names out of bounds: 502, nothing echoed.
    let text = role;
    let long = "a".repeat(L::MAX_PROMPT_NAME_CHARS + 1);
    let name = |n: &str| json!({"source": "role", "role": n, "text": "marker-text"});
    let action = |n: &str| json!({"source": "action", "role": "security", "action": n, "text": "marker-text"});
    let cases: Vec<(&str, Vec<Value>)> = vec![
        (
            "nine parts",
            (1..=L::MAX_PROMPT_PARTS).map(|_| text(1)).collect(),
        ),
        ("a text past 64 KiB", vec![text(full + 1)]),
        ("an empty text", vec![act(0)]),
        (
            "an empty role text",
            vec![json!({"source": "role", "role": "security", "text": ""})],
        ),
        ("past 128 KiB in all", vec![text(full), text(full), text(1)]),
        ("an empty name", vec![name("")]),
        ("a 65-char name", vec![name(&long)]),
        ("upper case", vec![name("Security")]),
        ("a space", vec![action("threat model")]),
        ("a slash", vec![action("threat/model")]),
        ("unicode", vec![name("sécurité")]),
        (
            "a role part with an action",
            vec![
                json!({"source": "role", "role": "security", "action": "x", "text": "marker-text"}),
            ],
        ),
        (
            "an action part without one",
            vec![json!({"source": "action", "role": "security", "text": "marker-text"})],
        ),
        (
            "a step part with a role",
            vec![json!({"source": "step", "role": "security", "text": "marker-text"})],
        ),
        (
            "another source",
            vec![json!({"source": "pack", "text": "marker-text"})],
        ),
        (
            "an extra key",
            vec![json!({"source": "step", "text": "marker-text", "note": "marker-note"})],
        ),
    ];
    for (what, parts) in cases {
        let r = send(with_parts(parts)).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
        let raw = String::from_utf8_lossy(&r.raw);
        for secret in [
            "marker-text",
            "marker-note",
            "sécurité",
            "threat model",
            "Security",
        ] {
            assert!(!raw.contains(secret), "{what}: {raw}");
        }
    }
    let mut extra = step.clone();
    extra["prompt"]["note"] = json!("marker-note");
    let r = send(extra).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    // `null` is refused, never read as left out; positional arrays too.
    for prompt in [
        Value::Null,
        json!({"parts": [["step", "marker-text"]]}),
        json!({"parts": [{"source": 2, "text": "marker-text"}]}),
    ] {
        let mut s = step.clone();
        s["prompt"] = prompt.clone();
        let r = send(s).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{prompt}: {}", r.body);
        assert!(!String::from_utf8_lossy(&r.raw).contains("marker-text"));
    }
}

/// `v` as JSON with every non-ASCII character escaped as `\uXXXX` (a
/// character outside the BMP as two), as .NET's default writer sends it.
fn escaped_json(v: &Value) -> String {
    let plain = serde_json::to_string(v).expect("json");
    let mut out = String::with_capacity(plain.len() * 3);
    for c in plain.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// The largest spawn a cell may send (Tamma engine 13): 8 children, each
/// with 32 acceptance checks at 512 characters of `text_char`, and a prompt
/// at 128 KiB once the gateway's watermark (under [`MARK_ROOM`] bytes) is
/// in its step part: a role part at 64 KiB and an action part of
/// `prompt_char`, and the step part, which is the brief: 32,000 bytes of
/// `text_char`.
/// Room left in a prompt for what the watermark adds to the step part.
const MARK_ROOM: usize = 4096;

fn largest_spawn(f: &Value, prompt_char: char, text_char: char) -> Value {
    use tamma_brain_protocol::limits as L;
    let template = f["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .find(|d| d["kind"] == "spawn_sub_workflows" && d["body"].get("for_each").is_none())
        .expect("a spawn")
        .clone();
    let child = template["body"]["children"][0].clone();
    let text = |bytes: usize| {
        prompt_char
            .to_string()
            .repeat(bytes / prompt_char.len_utf8())
    };
    let part = |source: &str| {
        let mut p = json!({"source": source, "text": text(L::MAX_PROMPT_PART_TEXT_BYTES)});
        if source == "role" {
            p["role"] = json!("security");
        }
        p
    };
    let children: Vec<Value> = (0..8)
        .map(|i| {
            let mut c = child.clone();
            c["elsa_instance_id"] = json!(format!("inst-child-{i}"));
            c["bookmark_token"] = json!(format!("bm-child-{i}"));
            let brief = text_char.to_string().repeat(32_000 / text_char.len_utf8());
            let action = text(
                L::MAX_PROMPT_TEXT_BYTES - L::MAX_PROMPT_PART_TEXT_BYTES - brief.len() - MARK_ROOM,
            );
            c["step"]["brief"] = json!(brief);
            c["step"]["acceptance_checks"] = json!(vec![text_char.to_string().repeat(512); 32]);
            c["step"]["prompt"] = json!({"parts": [
                part("role"),
                {"source": "action", "role": "security", "action": "probe", "text": action},
                {"source": "step", "text": brief},
            ]});
            c
        })
        .collect();
    let mut spawn = template;
    spawn["body"]["children"] = json!(children);
    spawn
}

/// Tamma engine 13: the largest spawn a cell may send, every character
/// escaped at worst (prompt bytes as `\u0001`, six bytes each; briefs and
/// checks outside the BMP, twelve bytes a character), is read whole and
/// each child's directive carries its prompt, the step part as the brief
/// the client gets (watermark included). It is smaller than before engine
/// 13's rule that the step part is the brief: the brief is counted in the
/// prompt's 128 KiB. What the gateway
/// keeps for a replay is its own answer, as the client got it, within the
/// stated bounds; a replay gives the same bytes.
#[tokio::test]
async fn the_largest_spawn_with_full_prompts_passes_and_is_kept_in_bounds() {
    use tamma_brain_server::backend::MAX_CELL_ANSWER_BYTES;
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-sz", "seat-sz", CellPool::Desktop)
            .await;
    // (prompt character, brief and check character, bound kept for a replay)
    for (prompt_char, text_char, kept_max) in [
        // Worst case for the cell's writer.
        ('\u{1}', '\u{1F600}', 8 * 1024 * 1024),
        // Ordinary text.
        ('x', 'x', 2 * 1024 * 1024),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let spawn = largest_spawn(&f, prompt_char, text_char);
        let answer = cell_answer(&start.body, spawn);
        let text = escaped_json(&answer);
        assert!(text.len() <= MAX_CELL_ANSWER_BYTES, "{}", text.len());
        if text_char != 'x' {
            assert!(text.len() > 7 * 1024 * 1024, "{}", text.len());
        }
        t.desktop[0].fail_next_with_text(200, text.clone());
        let receipt = receipt(&["plan"]);
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt.clone())
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body["message"]);
        let got = r.body["decision"]["body"]["children"]
            .as_array()
            .expect("children");
        assert_eq!(got.len(), 8);
        for (i, ch) in got.iter().enumerate() {
            let sent = &answer["decision"]["body"]["children"][i]["step"];
            let compiled = ch["directive"]["compiled_brief"].as_str().expect("brief");
            let brief = sent["brief"].as_str().expect("brief");
            assert!(compiled.starts_with(brief) && compiled.len() - brief.len() < MARK_ROOM);
            let mut want = sent["prompt"].clone();
            want["parts"][2]["text"] = json!(compiled);
            assert_eq!(ch["directive"]["prompt"], want, "child {i}");
        }
        eprintln!(
            "largest spawn ({prompt_char:?}, {text_char:?}): cell answer {} bytes, kept {} bytes",
            text.len(),
            r.raw.len()
        );
        assert!(r.raw.len() <= kept_max, "kept {} bytes", r.raw.len());
        let again = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt)
            .await;
        assert_eq!(again.status, StatusCode::OK);
        assert_eq!(again.raw, r.raw, "a replay gives the kept answer");
    }
}

/// Tamma engine 13: a failed receipt's `prompt.template_invalid` reaches
/// the cell unchanged, dot and all: the gateway does not ask whether the
/// step had a prompt, the cell does. `prompt.not_found` is not a code and
/// is refused before the cell. A respond's passes on too, for the cell to
/// judge; the cell's refusals reach the client with its codes.
#[tokio::test]
async fn the_prompt_reason_code_reaches_the_cell_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-pr", "seat-pr", CellPool::Desktop)
            .await;
    let code = "prompt.template_invalid";
    let example = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .find(|r| r["reason_code"] == code)
        .expect("example")
        .clone();
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, example.clone())
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("hit");
    assert_eq!(hit.body["receipt"]["reason_code"], code);
    assert_eq!(hit.body["receipt"]["status"], "failed");

    // The cell's own refusal reaches the client with its code.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_error(400, "invalid_reason_code");
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, example.clone())
        .await;
    assert_eq!(next.status, StatusCode::BAD_REQUEST, "{}", next.body);
    assert_eq!(next.body["message"], "bad request: invalid_reason_code");

    // The dropped code never reaches the cell.
    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let mut dropped = example.clone();
    dropped["reason_code"] = json!("prompt.not_found");
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, dropped)
        .await;
    assert_eq!(next.status, StatusCode::BAD_REQUEST, "{}", next.body);
    assert_eq!(next.body["message"], "bad request: invalid_reason_code");
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);

    // A respond's prompt code is the cell's to judge, as any other.
    let example = fixture_where(&f["waits"], "kinds", "questions_from");
    let wait: tamma_brain_protocol::internal::InternalAwaitHuman =
        serde_json::from_value(example).expect("wait");
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);
    let mut req = f["waits"]["answer_not_shown"].clone();
    req["run_token"] = cur.run_token.clone();
    req["reason_code"] = json!(code);
    let r = owner.respond(req).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fwd = t.desktop[0].hits_on(PATH_RESPOND).pop().expect("forwarded");
    assert_eq!(fwd.body["reason_code"], code, "{}", fwd.body);
}

/// Tamma engine 13: `stage_prompts` in the header reaches the cell on a
/// start and on the catalog request; in the body it reaches the cell as
/// sent.
#[tokio::test]
async fn a_start_declaring_stage_prompts_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ps", "seat-ps", CellPool::Desktop)
            .await;
    let caps_of = |hit: &Hit| -> Vec<String> {
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities")
    };
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns, for_each, calls_and_fill, seats, for_each_flows, stage_prompts",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        caps_of(&hit).iter().any(|c| c == "stage_prompts"),
        "{:?}",
        caps_of(&hit)
    );

    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": ["stage_prompts"]}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        caps_of(&hit).iter().any(|c| c == "stage_prompts"),
        "{:?}",
        caps_of(&hit)
    );

    t.desktop[0].catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = owner
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "optional_max_turns, stage_prompts",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0]
        .hits_on(tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "stage_prompts"]),
        "{}",
        hit.body
    );
}

/// The engine 15 example wait from the contract fixture: an option the
/// Orchestrator may pick and one only the person may.
fn orchestrator_wait(f: &Value) -> Value {
    f["waits"]["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .find(|w| {
            w["options"]
                .as_array()
                .is_some_and(|o| o.iter().any(|o| o.get("orchestrator").is_some()))
        })
        .expect("a wait with an orchestrator option")
        .clone()
}

/// Tamma engine 15: an option's `orchestrator` flag reaches the client as
/// the cell sent it, on the wait, on its idempotent replay and on
/// `/v1/workflows/active`. An option without it, and a wait with none, are
/// on the wire byte for byte as before: no `orchestrator` key at all.
#[tokio::test]
async fn orchestrator_wait_option_reaches_the_client_and_its_replay() {
    use tamma_brain_protocol::internal::InternalAwaitHuman;
    let f = contract_fixture();
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-oo", "seat-oo").await;
    let example = orchestrator_wait(&f);
    let start = |thread: &str| {
        owner.post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements",
                "issue": issue(),
                "protocol_version": "v2",
                "run_context": {"device_id": "dev-1", "thread_id": thread, "origin": "chat"}
            }),
        )
    };
    let started = start("thread-orch").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);
    let wait: InternalAwaitHuman = serde_json::from_value(example.clone()).expect("wait");
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let first = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["kind"], "await_human");
    assert_eq!(
        first.body["decision"]["body"]["options"], example["options"],
        "{}",
        first.body
    );
    let raw = String::from_utf8_lossy(&first.raw).into_owned();
    assert!(
        raw.contains(r#"{"id":"try_again","label":"Try again","orchestrator":true}"#),
        "{raw}"
    );
    assert!(
        raw.contains(r#"{"id":"stop","label":"Stop here"}"#),
        "{raw}"
    );

    // The same step sent again is served from the cache, flag and all.
    let again = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert!(replayed(&again), "a replay");
    assert!(again.raw == first.raw, "the cached answer");

    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-orch"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let runs = active.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 1, "{}", active.body);
    assert_eq!(
        runs[0]["wait"]["options"], example["options"],
        "{}",
        active.body
    );

    // A wait with no flagged option: exactly today's bytes, no key at all.
    let person_only =
        r#""options":[{"id":"try_again","label":"Try again"},{"id":"stop","label":"Stop here"}]"#;
    let started = start("thread-person").await;
    let cur = Cursor::from_start(&started);
    let mut plain = example.clone();
    plain["wait_id"] = json!("wait-person-only");
    plain["options"] = json!([
        {"id": "try_again", "label": "Try again"},
        {"id": "stop", "label": "Stop here"}
    ]);
    let wait: InternalAwaitHuman = serde_json::from_value(plain.clone()).expect("wait");
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait));
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    let raw = String::from_utf8_lossy(&next.raw).into_owned();
    assert!(raw.contains(person_only), "{raw}");
    assert!(!raw.contains("orchestrator"), "{raw}");
    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-person"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    let active_raw = String::from_utf8_lossy(&active.raw).into_owned();
    assert!(active_raw.contains(person_only), "{active_raw}");
    assert!(!active_raw.contains("orchestrator"), "{active_raw}");

    // The cell's own bytes say `"orchestrator":false`: the client gets the
    // same bytes as for a wait without the key.
    let started = start("thread-explicit-false").await;
    let cur = Cursor::from_start(&started);
    let mut sent = plain.clone();
    sent["wait_id"] = json!("wait-explicit-false");
    sent["options"][0]["orchestrator"] = json!(false);
    let text = json!({
        "elsa_instance_id": "inst-explicit-false",
        "bookmark_token": "bm-explicit-false",
        "workflow_version": started.body["workflow_version"],
        "pack_version": started.body["pack_version"],
        "decision": {"kind": "await_human", "body": sent},
    })
    .to_string();
    assert!(
        text.contains(r#"{"id":"try_again","label":"Try again","orchestrator":false}"#),
        "{text}"
    );
    t.desktop[0].fail_next_with_text(200, text);
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    assert_eq!(
        next.body["decision"]["kind"], "await_human",
        "{}",
        next.body
    );
    let raw = String::from_utf8_lossy(&next.raw).into_owned();
    assert!(raw.contains(person_only), "{raw}");
    assert!(!raw.contains("orchestrator"), "{raw}");
}

/// Tamma #893: a receipt with `action_outcome: nothing_to_do` reaches the
/// cell exactly as the client sent it, and the cell's event with it reaches
/// the client. An outcome no one knows is still refused at the gateway.
#[tokio::test]
async fn nothing_to_do_reaches_the_cell_and_its_event_the_client() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ntd", "seat-ntd", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);

    let before = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let mut unknown = action_receipt("commit", "nothing_at_all");
    unknown["status"] = json!("failed");
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, unknown)
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), before);

    let mut sent = action_receipt("commit", "nothing_to_do");
    sent["status"] = json!("failed");
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, sent.clone())
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hits = t.desktop[0].hits_on(PATH_NEXT_STEP);
    assert_eq!(hits.len(), before + 1);
    let got = &hits.last().expect("hit").body["receipt"];
    for key in ["status", "action_key", "action_outcome"] {
        assert_eq!(got[key], sent[key], "{key}: {got}");
    }
    assert_eq!(got["action_outcome"], "nothing_to_do");

    t.desktop[0].fail_next_with_body(
        200,
        json!({
            "protocol_version": "v1",
            "run_id": start.body["run_id"],
            "workflow_version": start.body["workflow_version"],
            "events": [{"seq": 1, "at_ms": 1, "kind": "action.outcome", "stage_id": "commit",
                        "action_key": "commit", "action_outcome": "nothing_to_do"}]
        }),
    );
    let r = owner
        .post("/v1/workflows/events", json!({"run_token": cur.run_token}))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(
        r.body["events"]
            .as_array()
            .expect("events")
            .iter()
            .any(|e| e["kind"] == "action.outcome" && e["action_outcome"] == "nothing_to_do"),
        "{}",
        r.body
    );
}

/// Tamma #892: an option's `approves` (and its `action_key`, and the wait's
/// `purpose`) reaches the client as the cell sent it,
/// on the wait, on its idempotent replay and on `/v1/workflows/active`. Left
/// out, or an explicit `false`, there is no key at all, whatever the id. A
/// value that is not a JSON boolean is the cell's fault.
#[tokio::test]
async fn approving_wait_option_reaches_the_client_and_its_replay() {
    let f = contract_fixture();
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ap", "seat-ap").await;
    let example = f["waits"]["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .find(|w| w["wait_id"] == "wait-approves")
        .expect("a wait with an approving option")
        .clone();
    let marked = r#""options":[{"id":"post","label":"Post it","approves":true,"action_key":"sample.post"},{"id":"skip","label":"Go on without posting"}]"#;
    let plain = r#""options":[{"id":"approve","label":"Approve"},{"id":"skip","label":"Skip"}]"#;
    let cases = [
        ("marked", example["options"].clone(), Some(marked)),
        (
            "left-out",
            json!([{"id": "approve", "label": "Approve"}, {"id": "skip", "label": "Skip"}]),
            Some(plain),
        ),
        (
            "explicit-false",
            json!([{"id": "approve", "label": "Approve", "approves": false},
                   {"id": "skip", "label": "Skip"}]),
            Some(plain),
        ),
        (
            "not-a-boolean",
            json!([{"id": "approve", "label": "Approve", "approves": "true"}]),
            None,
        ),
        (
            "not-a-purpose",
            json!([{"id": "approve", "label": "Approve"}]),
            None,
        ),
        (
            "not-an-action",
            json!([{"id": "approve", "label": "Approve", "action_key": "push it!"}]),
            None,
        ),
    ];
    for (name, options, want) in cases {
        let started = owner
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "desktop-requirements",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "run_context": {"device_id": "dev-1", "thread_id": name, "origin": "chat"}
                }),
            )
            .await;
        assert_eq!(started.status, StatusCode::OK, "{name}: {}", started.body);
        let cur = Cursor::from_start(&started);
        let mut wait = example.clone();
        wait["wait_id"] = json!(format!("wait-{name}"));
        wait["options"] = options;
        wait["purpose"] = json!(match name {
            "left-out" => "made_up_later",
            "not-a-purpose" => "for you!",
            _ => "approval",
        });
        let purpose = wait["purpose"].clone();
        // The cell's own bytes, not our types: a dropped field would show.
        t.desktop[0].fail_next_with_text(
            200,
            json!({
                "elsa_instance_id": format!("inst-{name}"),
                "bookmark_token": format!("bm-{name}"),
                "workflow_version": started.body["workflow_version"],
                "pack_version": started.body["pack_version"],
                "decision": {"kind": "await_human", "body": wait},
            })
            .to_string(),
        );
        let first = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        let Some(want) = want else {
            assert_eq!(first.status, StatusCode::BAD_GATEWAY, "{}", first.body);
            assert_eq!(first.body["code"], "CELL.UPSTREAM_ERROR", "{}", first.body);
            continue;
        };
        assert_eq!(first.status, StatusCode::OK, "{name}: {}", first.body);
        let raw = String::from_utf8_lossy(&first.raw).into_owned();
        assert!(raw.contains(want), "{name}: {raw}");
        assert_eq!(first.body["decision"]["body"]["purpose"], purpose);

        let again = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(again.status, StatusCode::OK, "{name}: {}", again.body);
        assert!(replayed(&again), "{name}: a replay");
        assert!(again.raw == first.raw, "{name}: the cached answer");
    }

    // The runs the seat has open show the same options.
    for (name, want) in [("marked", marked), ("left-out", plain)] {
        // The fake cell lists the waits it was given as typed decisions.
        let started = owner
            .post(
                "/v1/workflows/start",
                json!({
                    "workflow_id": "desktop-requirements",
                    "issue": issue(),
                    "protocol_version": "v2",
                    "run_context": {"device_id": "dev-1", "thread_id": format!("active-{name}"),
                                    "origin": "chat"}
                }),
            )
            .await;
        let cur = Cursor::from_start(&started);
        let mut wait = example.clone();
        wait["wait_id"] = json!(format!("wait-active-{name}"));
        if name != "marked" {
            wait["options"] = json!([{"id": "approve", "label": "Approve"},
                                     {"id": "skip", "label": "Skip"}]);
        }
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(
            serde_json::from_value(wait).expect("wait"),
        ));
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(next.status, StatusCode::OK, "{name}: {}", next.body);
        let active = owner
            .post(
                "/v1/workflows/active",
                json!({"device_id": "dev-1", "thread_id": format!("active-{name}")}),
            )
            .await;
        assert_eq!(active.status, StatusCode::OK, "{name}: {}", active.body);
        let raw = String::from_utf8_lossy(&active.raw).into_owned();
        assert!(raw.contains(want), "{name}: {raw}");
        assert!(raw.contains(r#""purpose":"approval""#), "{name}: {raw}");
    }
}

/// An `orchestrator` that is not a JSON boolean is a malformed cell answer:
/// `502 CELL.UPSTREAM_ERROR`, as any other.
#[tokio::test]
async fn orchestrator_wait_option_that_is_not_a_boolean_is_the_cells_fault() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ob", "seat-ob", CellPool::Desktop)
            .await;
    for bad in [json!("true"), json!(1), Value::Null, json!({})] {
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let cur = Cursor::from_start(&start);
        let mut wait = orchestrator_wait(&f);
        wait["options"][0]["orchestrator"] = bad.clone();
        t.desktop[0].fail_next_with_body(
            200,
            json!({
                "elsa_instance_id": "inst-ob",
                "bookmark_token": "bm-ob",
                "workflow_version": start.body["workflow_version"],
                "pack_version": start.body["pack_version"],
                "decision": {"kind": "await_human", "body": wait},
            }),
        );
        let next = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert_eq!(next.status, StatusCode::BAD_GATEWAY, "{bad}: {}", next.body);
        assert_eq!(next.body["code"], "CELL.UPSTREAM_ERROR", "{}", next.body);
    }
    // The same answer with a boolean passes: only the value was wrong.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": "inst-ob",
            "bookmark_token": "bm-ob",
            "workflow_version": start.body["workflow_version"],
            "pack_version": start.body["pack_version"],
            "decision": {"kind": "await_human", "body": orchestrator_wait(&f)},
        }),
    );
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    assert_eq!(
        next.body["decision"]["kind"], "await_human",
        "{}",
        next.body
    );
}

/// `answered_by: auto` goes to the cell, which decides: the gateway never
/// refuses it itself. On an option without the flag the cell's
/// `400 approval_requires_user` reaches the client unchanged; on a flagged
/// one the cell takes it.
#[tokio::test]
async fn auto_answer_goes_to_the_cell_and_its_approval_requires_user_passes_through() {
    use tamma_brain_protocol::internal::InternalAwaitHuman;
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-oa", "seat-oa", CellPool::Desktop)
            .await;
    let wait: InternalAwaitHuman = serde_json::from_value(orchestrator_wait(&f)).expect("wait");

    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait.clone()));
    let (kind, next) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", next.body);

    // `stop` is the person's: the cell refuses the Orchestrator's answer.
    let before = t.desktop[0].hits_on(PATH_RESPOND).len();
    t.desktop[0].fail_next_with_error(400, "approval_requires_user");
    let r = owner
        .respond(json!({
            "run_token": cur.run_token,
            "wait_id": wait.wait_id,
            "choice": "stop",
            "answered_by": "auto",
            "client_request_id": "cid-auto-stop"
        }))
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert_eq!(r.body["code"], "bad_request", "{}", r.body);
    assert_eq!(
        r.body["message"], "bad request: approval_requires_user",
        "{}",
        r.body
    );
    let hits = t.desktop[0].hits_on(PATH_RESPOND);
    assert_eq!(hits.len(), before + 1, "forwarded to the cell");
    let fwd = hits.last().expect("respond forwarded");
    assert_eq!(fwd.body["choice"], "stop", "{}", fwd.body);
    assert_eq!(fwd.body["answered_by"], "auto", "{}", fwd.body);

    // `try_again` is flagged: the same kind of answer goes through.
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait.clone()));
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human");
    let mut answer = f["waits"]["answer_by_orchestrator"].clone();
    answer["run_token"] = json!(cur.run_token);
    let r = owner.respond(answer.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let fwd = t.desktop[0]
        .hits_on(PATH_RESPOND)
        .pop()
        .expect("respond forwarded");
    assert_eq!(fwd.body["choice"], answer["choice"], "{}", fwd.body);
    assert_eq!(fwd.body["answered_by"], "auto", "{}", fwd.body);
}

/// A cell's active run as JSON, at a step, made up for a test.
fn active_entry(run_id: &str, stage: &str, updated_at_ms: u64) -> Value {
    json!({
        "run_id": run_id,
        "elsa_instance_id": format!("inst-{stage}"),
        "workflow_id": "desktop-coding",
        "workflow_version": "2.3.0",
        "stage_id": stage,
        "stage_label": "A stage",
        "waiting_for": "step",
        "round": 0,
        "bookmark_token": "bm",
        "started_at_ms": 1,
        "updated_at_ms": updated_at_ms,
    })
}

/// A run of a cell's active list that does not decode (a decision `kind`,
/// a strict type's key or a child state this gateway does not know) drops
/// only that run, and a bad child only that child; each is counted, and
/// there is no list without them.
#[tokio::test]
async fn an_active_run_that_does_not_decode_is_counted_and_fails_the_list() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ad", "seat-ad", CellPool::Desktop)
            .await;
    let good = uuid::Uuid::new_v4().to_string();
    let mut bad_kind = active_entry(&uuid::Uuid::new_v4().to_string(), "review", 4);
    bad_kind["waiting_for"] = json!("human");
    bad_kind["decision"] = json!({"kind": "made_up_kind", "body": {}});
    let mut wait = f["waits"]["kinds"]
        .as_array()
        .expect("kinds")
        .iter()
        .find(|w| w.get("binds").is_some())
        .expect("binds")
        .clone();
    wait["binds"]["made_up_key"] = json!("x");
    let mut bad_binds = active_entry(&uuid::Uuid::new_v4().to_string(), "approve", 3);
    bad_binds["waiting_for"] = json!("human");
    bad_binds["decision"] = json!({"kind": "await_human", "body": wait});
    let mut parent = active_entry(&good, "red", 2);
    let mut bad_child = active_entry(&good, "green", 1);
    bad_child["child_states"] = json!([{"child_run_id": "inst-x", "state": "made_up_state"}]);
    parent["children"] = json!([active_entry(&good, "blue", 1), bad_child]);
    t.desktop[0].fail_next_with_body(
        200,
        json!({"protocol_version": "v2", "more": false,
               "runs": [bad_kind, parent, bad_binds]}),
    );
    let r = owner.post("/v1/workflows/active", json!({})).await;
    assert_incomplete("three do not decode", &r);
    let m = t.h.get("/v1/metrics").await.raw;
    assert!(
        metrics_has(&m, "tamma_brain_active_runs_dropped_total 3"),
        "{}",
        String::from_utf8_lossy(&m)
    );
}

/// No list, and the client is told to ask again.
#[track_caller]
fn assert_incomplete(what: &str, r: &Resp) {
    assert_eq!(
        r.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: {}",
        r.body
    );
    assert!(r.body["retry_after_ms"].is_u64(), "{what}: {}", r.body);
    assert!(r.body.get("runs").is_none(), "{what}: {}", r.body);
}

/// The list has every open run or there is none; only one past its size says
/// `more`, and the list of one thread not even then.
#[tokio::test]
async fn the_active_list_has_every_open_run_or_is_no_answer() {
    let t = topology(&["desktop-cell-1", "desktop-cell-2"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-am", "seat-am", CellPool::Desktop)
            .await;
    let entry = || active_entry(&uuid::Uuid::new_v4().to_string(), "red", 1);
    let runs = |n: usize| -> Vec<Value> { (0..n).map(|_| entry()).collect() };
    let with_child = |child: Value| {
        let mut parent = entry();
        parent["children"] = json!([child]);
        vec![parent]
    };
    let mut unknown = entry();
    unknown["waiting_for"] = json!("made_up");
    let mut undecoded = entry();
    undecoded["waiting_for"] = json!("human");
    undecoded["decision"] = json!({"kind": "made_up_kind", "body": {}});
    let mut unknown_child = entry();
    unknown_child["waiting_for"] = json!("made_up");

    let mut damaged = with_child(entry());
    damaged[0]["run_id"] = json!("broken");
    let mut twice = runs(49);
    twice.push(twice[0].clone());
    let spelled = |spell: fn(uuid::Uuid) -> String| {
        let mut run = entry();
        let id: uuid::Uuid = run["run_id"].as_str().expect("id").parse().expect("uuid");
        run["run_id"] = json!(spell(id));
        json!({"runs": [run], "more": false})
    };

    let ask = |body: Value| owner.post("/v1/workflows/active", body);
    let thread = || json!({"thread_id": "thread-1"});
    let all = || json!({"runs": [], "more": false});
    // `Some`: how many are listed, and `more`.
    for (what, body, full, of_thread) in [
        ("none", all(), Some((0, false)), Some((0, false))),
        (
            "all",
            json!({"runs": runs(1), "more": false}),
            Some((1, false)),
            Some((1, false)),
        ),
        (
            "full",
            json!({"runs": runs(50), "more": false}),
            Some((50, false)),
            Some((50, false)),
        ),
        (
            "too many",
            json!({"runs": runs(51), "more": false}),
            Some((50, true)),
            None,
        ),
        (
            "cut by the cell",
            json!({"runs": runs(50), "more": true}),
            Some((50, true)),
            None,
        ),
        (
            "cut by the cell, with one twice",
            json!({"runs": twice, "more": true}),
            None,
            None,
        ),
        (
            "a root id that no start gave",
            json!({"runs": damaged, "more": false}),
            None,
            None,
        ),
        (
            "an id without hyphens",
            spelled(|id| id.simple().to_string()),
            None,
            None,
        ),
        (
            "an id in upper case",
            spelled(|id| id.to_string().to_uppercase()),
            None,
            None,
        ),
        (
            "a cell that does not say",
            json!({"runs": runs(1)}),
            None,
            None,
        ),
        (
            "one is moving on",
            json!({"runs": runs(1), "more": true}),
            None,
            None,
        ),
        (
            "the only one is moving on",
            json!({"runs": [], "more": true}),
            None,
            None,
        ),
        (
            "past the bounds",
            json!({"runs": [entry(), unknown], "more": false}),
            None,
            None,
        ),
        (
            "not decoded",
            json!({"runs": [undecoded], "more": false}),
            None,
            None,
        ),
        (
            "a child not decoded",
            json!({"runs": with_child(json!({"run_id": "no"})), "more": false}),
            None,
            None,
        ),
        (
            "a child past the bounds",
            json!({"runs": with_child(unknown_child), "more": false}),
            None,
            None,
        ),
    ] {
        for (asked, want) in [(json!({}), full), (thread(), of_thread)] {
            t.desktop[0].fail_next_with_body(200, body.clone());
            // Runs of another cell never make up for a missing one.
            let other = json!({"runs": runs(1), "more": false});
            t.desktop[1].fail_next_with_body(200, if want.is_some() { all() } else { other });
            let r = ask(asked.clone()).await;
            let what = format!("{what}, {asked}");
            let Some((listed, more)) = want else {
                assert_incomplete(&what, &r);
                continue;
            };
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
            assert_eq!(
                r.body["runs"].as_array().expect("runs").len(),
                listed,
                "{what}"
            );
            assert_eq!(r.body["more"], more, "{what}");
        }
    }
    // Two cells with 51 runs between them.
    for asked in [json!({}), thread()] {
        t.desktop[0].fail_next_with_body(200, json!({"runs": runs(26), "more": false}));
        t.desktop[1].fail_next_with_body(200, json!({"runs": runs(25), "more": false}));
        let r = ask(asked.clone()).await;
        if asked.get("thread_id").is_some() {
            assert_incomplete("26 and 25, by thread", &r);
            continue;
        }
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["runs"].as_array().expect("runs").len(), 50);
        assert_eq!(r.body["more"], true);
    }
    // One cell that cannot say what it has, beside one that can.
    let one = || json!({"runs": runs(1), "more": false});
    for (status, body, want) in [
        (404, json!({}), 503),
        (500, json!({}), 502),
        (503, json!({}), 503),
        (200, json!({"more": false}), 502),
        (200, json!({}), 502),
        (200, json!({"runs": null, "more": false}), 502),
    ] {
        for asked in [json!({}), thread()] {
            t.desktop[0].fail_next_with_body(200, one());
            t.desktop[1].fail_next_with_body(status, body.clone());
            let r = ask(asked.clone()).await;
            let what = format!("{status} {body}, {asked}");
            assert_eq!(r.status.as_u16(), want, "{what}: {}", r.body);
            assert!(r.body.get("runs").is_none(), "{what}: {}", r.body);
            if want == 503 {
                assert_incomplete(&what, &r);
            }
        }
    }
    // One that does not answer in time.
    t.desktop[1].slow_down(Duration::from_secs(4));
    for asked in [json!({}), thread()] {
        t.desktop[0].fail_next_with_body(200, one());
        assert_incomplete(&format!("no answer, {asked}"), &ask(asked.clone()).await);
    }
}

/// Tamma #888: a run or child whose stored step or wait the cell cannot
/// read is listed with the cell's mark, and nothing is dropped. A reason
/// this gateway does not know leaves only the reason out. A readable run
/// has neither field, whatever else the cell says of it.
#[tokio::test]
async fn an_active_run_the_cell_cannot_read_is_listed_with_its_mark() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ur", "seat-ur", CellPool::Desktop)
            .await;
    let marked = |run_id: &str, stage: &str, waiting_for: &str, reason: Value| {
        let mut v = active_entry(run_id, stage, 2);
        v["waiting_for"] = json!(waiting_for);
        v["decision_unreadable"] = json!(true);
        v["decision_unreadable_reason"] = reason;
        v
    };
    let id = || uuid::Uuid::new_v4().to_string();
    let step = marked(&id(), "at-step", "step", json!("not_decodable"));
    let human = marked(&id(), "at-wait", "human", json!("not_readable"));
    let unknown = marked(&id(), "unknown", "step", json!("made_up_reason"));
    let parent_id = id();
    let mut parent = active_entry(&parent_id, "parent", 2);
    parent["waiting_for"] = json!("children");
    parent["children"] = json!([
        marked(&parent_id, "child", "step", json!("not_decodable")),
        active_entry(&parent_id, "good-child", 1),
    ]);
    let good = active_entry(&id(), "good", 1);
    // Not the cell's to say: a reason, or a `false`, without the mark.
    let mut unmarked = active_entry(&id(), "unmarked", 1);
    unmarked["decision_unreadable"] = json!(false);
    unmarked["decision_unreadable_reason"] = json!("not_readable");
    // A mark of another shape is no mark, and never loses the run.
    let mut odd = active_entry(&id(), "odd", 1);
    odd["decision_unreadable"] = json!("true");
    odd["decision_unreadable_reason"] = json!("not_readable");
    t.desktop[0].fail_next_with_body(
        200,
        json!({"protocol_version": "v2",
               "more": false,
               "runs": [step, human, unknown, parent, good, unmarked, odd]}),
    );
    let r = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let runs = r.body["runs"].as_array().expect("runs");
    assert_eq!(runs.len(), 7, "{}", r.body);
    let children = runs[3]["children"].as_array().expect("children");
    assert_eq!(children.len(), 2, "{}", r.body);
    let mark = |v: &Value| {
        (
            v["stage_id"].as_str().expect("stage").to_owned(),
            v["waiting_for"].as_str().expect("waiting_for").to_owned(),
            v.get("decision_unreadable").cloned(),
            v.get("decision_unreadable_reason").cloned(),
        )
    };
    let want = |stage: &str, waiting_for: &str, mark: bool, reason: Option<&str>| {
        (
            stage.to_owned(),
            waiting_for.to_owned(),
            mark.then_some(json!(true)),
            reason.map(|r| json!(r)),
        )
    };
    assert_eq!(
        runs.iter().chain(children).map(mark).collect::<Vec<_>>(),
        [
            want("at-step", "step", true, Some("not_decodable")),
            want("at-wait", "human", true, Some("not_readable")),
            want("unknown", "step", true, None),
            want("parent", "children", false, None),
            want("good", "step", false, None),
            want("unmarked", "step", false, None),
            want("odd", "step", false, None),
            want("child", "step", true, Some("not_decodable")),
            want("good-child", "step", false, None),
        ]
    );
    assert!(runs[1].get("wait").is_none(), "{}", r.body);
    assert!(!String::from_utf8_lossy(&r.raw).contains("made_up_reason"));
    let m = t.h.get("/v1/metrics").await.raw;
    assert!(
        metrics_has(&m, "tamma_brain_active_runs_dropped_total 0"),
        "{}",
        String::from_utf8_lossy(&m)
    );
}

/// The checks on a cell's whole active answer stay: a key named twice, an
/// answer that is not an object or a `runs` that is not a list refuses it.
#[tokio::test]
async fn a_malformed_active_answer_is_still_refused_whole() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-am", "seat-am", CellPool::Desktop)
            .await;
    let run = active_entry(&uuid::Uuid::new_v4().to_string(), "red", 1).to_string();
    // Refused before any run decodes, so the second run need not be whole.
    let twice = format!(r#"{{"runs": [{run}, {{"stage_id": "a", "stage_id": "b"}}]}}"#);
    for text in [
        twice,
        r#"{"runs": {}}"#.to_string(),
        r#"{"runs": "x"}"#.to_string(),
        format!("[{run}]"),
        "[]".to_string(),
    ] {
        t.desktop[0].fail_next_with_text(200, text.clone());
        let r = owner.post("/v1/workflows/active", json!({})).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{text}: {}", r.body);
    }
}

/// `child_states` on a stage that is not a `sub_flow` (any stage that waits
/// for children) decode and reach the client, on `/active` and on a
/// next-step spawn.
#[tokio::test]
async fn child_states_on_any_stage_reach_the_client() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-cs", "seat-cs", CellPool::Desktop)
            .await;
    let run_id = uuid::Uuid::new_v4();
    let mut run = active_entry(&run_id.to_string(), "review_all", 1);
    run["waiting_for"] = json!("children");
    run["child_states"] = json!([{"child_run_id": "inst-c1", "state": "running"}]);
    t.desktop[0].fail_next_with_body(200, json!({"runs": [run], "more": false}));
    let r = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let engine = &t.h.state.engine;
    assert_eq!(
        r.body["runs"][0]["child_states"],
        json!([{"child_run_id": engine.child_run_id(&run_id, "inst-c1").to_string(),
                "state": "running"}]),
        "{}",
        r.body
    );

    // A spawn of plain children (no `inputs`, no `reads_stages`) with
    // `child_states`, from a stage that runs no flow.
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    let mut plain = sub_flow_spawn(&f, &start.body, f_states(&f));
    plain["decision"]["body"]["stage_id"] = json!("review_all");
    let c = &mut plain["decision"]["body"]["children"][0];
    c.as_object_mut().expect("child").remove("inputs");
    c.as_object_mut().expect("child").remove("reads_stages");
    t.desktop[0].fail_next_with_body(200, plain);
    let next = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    let states = next.body["decision"]["body"]["child_states"]
        .as_array()
        .expect("child_states");
    assert_eq!(states.len(), 2, "{}", next.body);
}

/// A wait with no deadline (`expires_at_ms` `0` or left out by the cell)
/// shows `expires_at_ms: 0` on `/v1/workflows/active`, as next-step sends
/// it; a wait with a deadline shows it.
#[tokio::test]
async fn an_active_wait_with_no_deadline_shows_expires_at_ms_zero() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ex", "seat-ex", CellPool::Desktop)
            .await;
    let wait = |expires: Option<u64>| {
        let mut w = json!({
            "wait_id": "wait-1",
            "stage_id": "approve",
            "kind": "question",
            "question": "Go on?",
            "options": [{"id": "yes", "label": "Yes"}],
        });
        if let Some(e) = expires {
            w["expires_at_ms"] = json!(e);
        }
        w
    };
    let mut runs = Vec::new();
    for (i, expires) in [Some(0), None, Some(1_900_000_000_000)]
        .into_iter()
        .enumerate()
    {
        let mut run = active_entry(&uuid::Uuid::new_v4().to_string(), "approve", 10 - i as u64);
        run["waiting_for"] = json!("human");
        run["decision"] = json!({"kind": "await_human", "body": wait(expires)});
        runs.push(run);
    }
    t.desktop[0].fail_next_with_body(200, json!({"runs": runs, "more": false}));
    let r = owner.post("/v1/workflows/active", json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let got: Vec<&Value> = r.body["runs"]
        .as_array()
        .expect("runs")
        .iter()
        .map(|run| &run["wait"]["expires_at_ms"])
        .collect();
    assert_eq!(
        got,
        [&json!(0), &json!(0), &json!(1_900_000_000_000u64)],
        "{}",
        r.body
    );
}

/// A run or child past the bounds is left out and counted like one that
/// does not decode: a `waiting_for` the gateway does not know drops its
/// run; a child with a bad instance id, or past the 8-child cap, drops
/// alone.
#[tokio::test]
async fn an_active_run_past_the_bounds_is_counted_and_fails_the_list() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ab", "seat-ab", CellPool::Desktop)
            .await;
    let good = uuid::Uuid::new_v4().to_string();
    let mut trigger = active_entry(&uuid::Uuid::new_v4().to_string(), "wake", 3);
    trigger["waiting_for"] = json!("trigger");
    let mut parent = active_entry(&good, "red", 2);
    parent["waiting_for"] = json!("children");
    let mut children: Vec<Value> = (0..9)
        .map(|i| {
            let mut c = active_entry(&good, "blue", 1);
            c["elsa_instance_id"] = json!(format!("inst-child-{i}"));
            c
        })
        .collect();
    children[0]["elsa_instance_id"] = json!("inst bad");
    parent["children"] = json!(children);
    t.desktop[0].fail_next_with_body(200, json!({"runs": [trigger, parent], "more": false}));
    let r = owner.post("/v1/workflows/active", json!({})).await;
    // The run; of 9 children, the first (its instance id) and the 9th (past
    // the cap).
    assert_incomplete("three past the bounds", &r);
    let m = t.h.get("/v1/metrics").await.raw;
    assert!(
        metrics_has(&m, "tamma_brain_active_runs_dropped_total 3"),
        "{}",
        String::from_utf8_lossy(&m)
    );
}

/// Tamma #893: a step's `accepts_action_outcomes` reaches the client as the
/// cell sent it, unknown names included, on next-step and its replay and on a
/// start's first step. Left out or empty there is no key. A list out of bounds
/// is the cell's fault.
#[tokio::test]
async fn accepted_outcomes_reach_the_client_unchanged() {
    const KEY: &str = "accepts_action_outcomes";
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ao", "seat-ao", CellPool::Desktop)
            .await;
    let (owner, t) = (&owner, &t);
    let good = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s.get(KEY).is_some())
        .expect("a step with accepted outcomes")
        .clone();
    assert_eq!(good[KEY], json!(["nothing_to_do"]));
    let with = |list: Value| {
        let mut s = good.clone();
        s[KEY] = list;
        s
    };
    let send = |step: Value| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        (cur, r)
    };

    for list in [
        json!(["nothing_to_do"]),
        json!(["a_later_value", "nothing_to_do"]),
    ] {
        let (cur, r) = send(with(list.clone())).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["body"][KEY], list, "{}", r.body);
        let again = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        assert!(replayed(&again) && again.raw == r.raw);
    }

    let mut left_out = good.clone();
    left_out.as_object_mut().expect("step").remove(KEY);
    for step in [left_out, with(json!([]))] {
        let (_, r) = send(step).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["decision"]["body"]["stage_id"], "commit");
        assert!(r.body["decision"]["body"].get(KEY).is_none(), "{}", r.body);
    }

    let many: Vec<String> = (0..17).map(|i| format!("value_{i}")).collect();
    let most = json!(many[..16]);
    let (_, r) = send(with(most.clone())).await;
    assert_eq!(r.body["decision"]["body"][KEY], most, "{}", r.body);
    for bad in [json!(many), json!([""]), json!(["two words"]), json!("x")] {
        let (_, r) = send(with(bad.clone())).await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{bad}: {}", r.body);
    }

    let first = owner.start_v2("single-issue-cycle").await;
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&first.body, json!({"kind": "execute", "body": good})),
    );
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(
        started.body["directive"][KEY], good[KEY],
        "{}",
        started.body
    );
}

/// Tamma engine 17: a step's `read_only: true` reaches the client in the
/// step body unchanged: on next-step, on a start's first step, on a
/// resume, and on a child's first step in a spawn. A step without it has
/// no `read_only` key, and is otherwise the same step. It is only ever
/// `true`: a cell that sends `false` is at fault (`502`), as with
/// `count_targets`.
#[tokio::test]
async fn a_read_only_step_reaches_the_client_unchanged() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ro", "seat-ro", CellPool::Desktop)
            .await;
    let (owner, t) = (&owner, &t);
    let good = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s.get("read_only").is_some())
        .expect("a read-only step")
        .clone();
    assert_eq!(good["read_only"], true);
    let send = |step: Value| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        // A client that declares read_only_steps on this request too.
        owner
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                READ_ONLY_CLIENT,
            )
            .await
    };

    // Next-step: with it, then the same step without it.
    let r = send(good.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "execute");
    let with = r.body["decision"]["body"].clone();
    assert_eq!(with["read_only"], true, "{with}");
    assert_eq!(with["stage_id"], good["stage_id"]);
    assert_eq!(with["exact_calls"], good["exact_calls"]);
    let mut plain = good.clone();
    plain.as_object_mut().expect("step").remove("read_only");
    let r = send(plain).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let without = r.body["decision"]["body"].clone();
    assert!(without.get("read_only").is_none(), "{without}");
    // Apart from the key and what differs from run to run, the same step.
    let strip = |mut b: Value| {
        let o = b.as_object_mut().expect("body");
        for k in [
            "read_only",
            "step_id",
            "directive_hash",
            "watermark_id",
            "compiled_brief",
            "expires_at_ms",
        ] {
            o.remove(k);
        }
        b
    };
    assert_eq!(strip(with), strip(without));

    // Only ever true.
    let mut not = good.clone();
    not["read_only"] = json!(false);
    let r = send(not).await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);

    // A start's first step.
    let first = owner.start_v2("single-issue-cycle").await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&first.body, json!({"kind": "execute", "body": good})),
    );
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    assert_eq!(
        started.body["directive"]["read_only"], true,
        "{}",
        started.body
    );

    // A resume.
    let start = owner.start_v2("single-issue-cycle").await;
    let p =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(start.body["run_token"].as_str().expect("token"))
            .expect("token")
            .cell
            .expect("cursor");
    t.desktop[0].fail_next_with_body(
        200,
        json!({
            "elsa_instance_id": p.elsa_instance_id,
            "bookmark_token": p.bookmark_token,
            "workflow_version": start.body["workflow_version"],
            "pack_version": start.body["pack_version"],
            "decision": {"kind": "execute", "body": good},
        }),
    );
    let again = owner
        .post_with_headers(
            "/v1/workflows/respond",
            json!({"run_token": start.body["run_token"], "resume_state": "suspended"}),
            READ_ONLY_CLIENT,
        )
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.body["decision"]["kind"], "execute", "{}", again.body);
    assert_eq!(again.body["decision"]["body"]["read_only"], true);

    // A child's first step in a spawn.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let mut sent = sub_flow_spawn(&f, &start.body, Value::Null);
    sent["decision"]["body"]
        .as_object_mut()
        .expect("body")
        .remove("child_states");
    sent["decision"]["body"]["children"][0]["step"]["read_only"] = json!(true);
    t.desktop[0].fail_next_with_body(200, sent);
    let next = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
            READ_ONLY_CLIENT,
        )
        .await;
    assert_eq!(next.status, StatusCode::OK, "{}", next.body);
    assert_eq!(
        next.body["decision"]["body"]["children"][0]["directive"]["read_only"], true,
        "{}",
        next.body
    );
}

/// Tamma engine 17: `read_only_steps` reaches the cell on a start from the
/// header, on a start from the body, and on the catalog request, which has
/// no body and negotiates through the header only.
#[tokio::test]
async fn a_start_declaring_read_only_steps_passes_it_to_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rs", "seat-rs", CellPool::Desktop)
            .await;
    let caps_of = |hit: &Hit| -> Vec<String> {
        serde_json::from_value(hit.body["capabilities"].clone()).expect("capabilities")
    };
    let has = |what: &str, caps: &[String]| {
        assert!(
            caps.iter().any(|c| c == "read_only_steps"),
            "{what}: read_only_steps in {caps:?}"
        );
    };

    // Start, in the header with every other capability.
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                EVERY_CAPABILITY,
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    has("start, header", &caps_of(&hit));

    // Start, in the body.
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": ["read_only_steps"]}),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                "optional_max_turns",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    has("start, body", &caps_of(&hit));

    // Catalog, in the header, in the gateway's fixed order.
    t.desktop[0].catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = owner
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "read_only_steps, release_publish, optional_max_turns",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0]
        .hits_on(tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    has("catalog", &caps_of(&hit));
    assert_eq!(
        hit.body["capabilities"],
        json!(["optional_max_turns", "release_publish", "read_only_steps"]),
        "{}",
        hit.body
    );
}

/// The gateway forwards to the cell only the capabilities it knows. A
/// client that declares an unknown one, in the body or the header, gets a
/// start and a catalog as if it had not, and the cell never sees it.
#[tokio::test]
async fn an_unknown_capability_never_reaches_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-uc", "seat-uc", CellPool::Desktop)
            .await;
    const UNKNOWN: &str = "sample_future_capability";
    let caps_of = |hit: &Hit| hit.body["capabilities"].clone();

    // Start: the unknown token in the body and the header, next to known ones.
    let start = |body_caps: Value, header: &'static str| {
        let owner = &owner;
        async move {
            owner
                .post_with_headers(
                    "/v1/workflows/start",
                    json!({"workflow_id": "single-issue-cycle", "issue": issue(),
                           "protocol_version": "v2", "capabilities": body_caps}),
                    &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, header)],
                )
                .await
        }
    };
    let with = start(
        json!(["acceptance", UNKNOWN, "file_issue"]),
        "optional_max_turns, sample_future_capability, read_only_steps",
    )
    .await;
    assert_eq!(with.status, StatusCode::OK, "{}", with.body);
    let with_hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    let without = start(
        json!(["acceptance", "file_issue"]),
        "optional_max_turns, read_only_steps",
    )
    .await;
    assert_eq!(without.status, StatusCode::OK, "{}", without.body);
    let without_hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(
        caps_of(&with_hit),
        json!([
            "acceptance",
            "file_issue",
            "optional_max_turns",
            "read_only_steps"
        ])
    );
    assert_eq!(caps_of(&with_hit), caps_of(&without_hit));
    assert!(!with_hit.body.to_string().contains(UNKNOWN));
    // Only an unknown one in the body: an empty list, as if none were known.
    let only = start(json!([UNKNOWN]), "optional_max_turns").await;
    assert_eq!(only.status, StatusCode::OK, "{}", only.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(caps_of(&hit), json!(["optional_max_turns"]));

    // Catalog: the header is its only way in.
    t.desktop[0].catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = owner
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "sample_future_capability, read_only_steps, optional_max_turns",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0]
        .hits_on(tamma_brain_protocol::internal::PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    assert_eq!(
        caps_of(&hit),
        json!(["optional_max_turns", "read_only_steps"]),
        "{}",
        hit.body
    );
}

/// The read-only step of the shared fixture, as a cell sends it.
fn read_only_step(f: &Value) -> Value {
    f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s.get("read_only").is_some())
        .expect("a read-only step")
        .clone()
}

/// A client that declares `read_only_steps` on this request.
const READ_ONLY_CLIENT: &[(&str, &str)] = &[(
    tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
    "optional_max_turns, read_only_steps",
)];

/// A step held back from a client without its capability: the start
/// refusal's code (Tamma Desktop 0.1.69 reads only the codes it knows), and
/// its own message, `step_needs_client_update: …; update Tamma Desktop`,
/// naming the capability when one is lacking.
fn assert_step_held(body: &Value, capability: Option<&str>) {
    assert_eq!(body["code"], "PROTOCOL.UPDATE_REQUIRED", "{body}");
    let want = match capability {
        Some(c) => format!(
            "step_needs_client_update: this step needs a Tamma Desktop that declares {c}; update Tamma Desktop"
        ),
        None => "step_needs_client_update: this step needs a newer Tamma Desktop; update Tamma Desktop"
            .to_string(),
    };
    assert_eq!(body["message"], want.as_str(), "{body}");
    assert!(want.starts_with("step_needs_client_update: "));
    match capability {
        Some(c) => assert_eq!(body["missing_capability"], c, "{body}"),
        None => assert!(body.get("missing_capability").is_none(), "{body}"),
    }
}

/// Tamma engine 17: the cell checks `read_only_steps` only at start, so on
/// next-step the gateway holds a read-only step back from a client that
/// does not declare it on this request: `422` (see [`assert_step_held`]), as a
/// start refusal. The answer is kept: the run stays where the cell put it,
/// the same request again is held back again without reaching the cell,
/// and the same request from a client that declares it gets the very bytes.
/// A step without `read_only` reaches either client as before.
#[tokio::test]
async fn next_step_holds_back_a_read_only_step_from_a_client_without_the_capability() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-hb", "seat-hb", CellPool::Desktop)
            .await;
    let step = read_only_step(&f);
    let start = owner.start_v2("single-issue-cycle").await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let cur = Cursor::from_start(&start);
    let req = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                     "stage_id": cur.stage, "receipt": receipt(&["plan"])});
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&start.body, json!({"kind": "execute", "body": step})),
    );
    let sent = t.desktop[0].hits_on(PATH_NEXT_STEP).len();
    let old = owner.post("/v1/workflows/next-step", req.clone()).await;
    assert_eq!(old.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", old.body);
    assert_step_held(&old.body, Some("read_only_steps"));
    assert!(old.body.get("decision").is_none(), "no step: {}", old.body);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), sent + 1);
    // Again: held back again, from what was kept; the cell is not asked.
    let again = owner.post("/v1/workflows/next-step", req.clone()).await;
    assert_eq!(
        again.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        again.body
    );
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), sent + 1);
    // An updated client, same request: the step, byte for byte the same
    // each time, and still not from the cell.
    let new = owner
        .post_with_headers("/v1/workflows/next-step", req.clone(), READ_ONLY_CLIENT)
        .await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.body);
    assert_eq!(
        new.body["decision"]["body"]["read_only"], true,
        "{}",
        new.body
    );
    assert_eq!(
        new.body["decision"]["body"]["exact_calls"],
        step["exact_calls"]
    );
    let new_again = owner
        .post_with_headers("/v1/workflows/next-step", req, READ_ONLY_CLIENT)
        .await;
    assert_eq!(new_again.status, StatusCode::OK, "{}", new_again.body);
    assert_eq!(new_again.raw, new.raw);
    assert_eq!(t.desktop[0].hits_on(PATH_NEXT_STEP).len(), sent + 1);

    // Without read_only: either client gets it.
    let mut plain = step.clone();
    plain.as_object_mut().expect("step").remove("read_only");
    for headers in [&[][..], READ_ONLY_CLIENT] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": plain})),
        );
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                headers,
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert!(r.body["decision"]["body"].get("read_only").is_none());
    }

    // A child's first step in a spawn counts too.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let mut spawn = sub_flow_spawn(&f, &start.body, Value::Null);
    spawn["decision"]["body"]
        .as_object_mut()
        .expect("body")
        .remove("child_states");
    spawn["decision"]["body"]["children"][0]["step"]["read_only"] = json!(true);
    t.desktop[0].fail_next_with_body(200, spawn);
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);
}

/// The same on respond: an answer the cell applied, whose next step is
/// read-only, is kept and held back from a client without
/// `read_only_steps`; the same answer from an updated client gets the same
/// bytes, and the cell sees the answer once. A resume (a read: the cell
/// re-emits the step it is at, nothing is kept) is held back too, and an
/// updated client's resume gets the step.
#[tokio::test]
async fn respond_holds_back_a_read_only_step_from_a_client_without_the_capability() {
    use tamma_brain_protocol::internal::{InternalAwaitHuman, InternalCellDecision};
    let f = contract_fixture();
    let wait: InternalAwaitHuman =
        serde_json::from_value(f["waits"]["await_human"].clone()).expect("wait");
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-hr", "seat-hr", CellPool::Desktop)
            .await;
    let step = read_only_step(&f);
    for with_flag in [true, false] {
        let start = owner.start_v2("single-issue-cycle").await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let mut cur = Cursor::from_start(&start);
        t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(wait.clone()));
        let (kind, paused) = cur.step(&owner, receipt(&["plan"])).await;
        assert_eq!(kind, "await_human", "{}", paused.body);
        let mut answer = f["waits"]["answer"].clone();
        answer["run_token"] = json!(cur.run_token);
        let mut next = step.clone();
        if !with_flag {
            next.as_object_mut().expect("step").remove("read_only");
        }
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": next})),
        );
        let sent = t.desktop[0].hits_on(PATH_RESPOND).len();
        let old = owner.respond(answer.clone()).await;
        if !with_flag {
            assert_eq!(old.status, StatusCode::OK, "{}", old.body);
            assert!(old.body["decision"]["body"].get("read_only").is_none());
            continue;
        }
        assert_eq!(old.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", old.body);
        assert_step_held(&old.body, Some("read_only_steps"));
        let again = owner.respond(answer.clone()).await;
        assert_eq!(
            again.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            again.body
        );
        let new = owner
            .post_with_headers("/v1/workflows/respond", answer.clone(), READ_ONLY_CLIENT)
            .await;
        assert_eq!(new.status, StatusCode::OK, "{}", new.body);
        assert_eq!(new.body["decision"]["body"]["read_only"], true);
        let new_again = owner
            .post_with_headers("/v1/workflows/respond", answer, READ_ONLY_CLIENT)
            .await;
        assert_eq!(new_again.raw, new.raw);
        assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), sent + 1);
    }

    // A resume at a read-only step.
    let start = owner.start_v2("single-issue-cycle").await;
    let p =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(start.body["run_token"].as_str().expect("token"))
            .expect("token")
            .cell
            .expect("cursor");
    let at_step = json!({
        "elsa_instance_id": p.elsa_instance_id,
        "bookmark_token": p.bookmark_token,
        "workflow_version": start.body["workflow_version"],
        "pack_version": start.body["pack_version"],
        "decision": {"kind": "execute", "body": step},
    });
    let resume = json!({"run_token": start.body["run_token"], "resume_state": "suspended"});
    t.desktop[0].fail_next_with_body(200, at_step.clone());
    let old = owner.respond(resume.clone()).await;
    assert_eq!(old.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", old.body);
    t.desktop[0].fail_next_with_body(200, at_step);
    let new = owner
        .post_with_headers("/v1/workflows/respond", resume, READ_ONLY_CLIENT)
        .await;
    assert_eq!(new.status, StatusCode::OK, "{}", new.body);
    assert_eq!(new.body["decision"]["body"]["read_only"], true);
}

/// `/v1/workflows/active` carries no step, only waits: a run at a
/// read-only step is listed for every client (never hidden), with nothing
/// of the step in it. The step itself comes from a resume, which holds it
/// back as above.
#[tokio::test]
async fn active_lists_a_run_at_a_read_only_step_without_the_step() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-ha", "seat-ha", CellPool::Desktop)
            .await;
    let run_id = uuid::Uuid::new_v4().to_string();
    let active = json!({
        "protocol_version": "v2",
        "more": false,
        "runs": [{
            "run_id": run_id,
            "elsa_instance_id": "inst-sample-1",
            "workflow_id": "single-issue-cycle",
            "workflow_version": "1.0.0",
            "stage_id": "inspect_target",
            "stage_label": "Inspect",
            "waiting_for": "step",
            "decision": {"kind": "execute", "body": read_only_step(&f)},
            "round": 0,
            "bookmark_token": "bm-sample-1",
            "started_at_ms": 1,
            "updated_at_ms": 2,
        }],
    });
    let mut seen = Vec::new();
    for headers in [&[][..], READ_ONLY_CLIENT] {
        t.desktop[0].fail_next_with_body(200, active.clone());
        let r = owner
            .post_with_headers("/v1/workflows/active", json!({}), headers)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["runs"][0]["run_id"], json!(run_id), "{}", r.body);
        assert_eq!(r.body["runs"][0]["waiting_for"], "step");
        assert!(!String::from_utf8_lossy(&r.raw).contains("read_only"));
        seen.push(r.raw);
    }
    assert_eq!(seen[0], seen[1]);
}

/// Every capability this gateway knows, in the header: such a client is
/// handed every step.
const ALL_KNOWN: &[(&str, &str)] = &[(
    tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
    "optional_max_turns, reads_stages, for_each, calls_and_fill, seats, for_each_flows, \
     stage_prompts, data_calls, release_publish, read_only_steps, pr_delivery, preview_teardown, \
     local_flows",
)];

/// The fixture's steps with an engine 18 call: `merge_pull_request`,
/// `forge.pr.checks.wait` (with params, a whole number among them, and
/// without) and `preview.teardown`, with the capability each needs.
fn engine_18_steps(f: &Value) -> Vec<(Value, &'static str)> {
    let has = |s: &Value, key: &str, name: &str| {
        s["exact_calls"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c[key] == name))
    };
    let steps: Vec<(Value, &'static str)> = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter_map(|s| {
            if has(s, "action_key", "merge_pull_request")
                || has(s, "action", "forge.pr.checks.wait")
            {
                Some((s.clone(), "pr_delivery"))
            } else if has(s, "action", "preview.teardown") {
                Some((s.clone(), "preview_teardown"))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(steps.len(), 4, "merge, two checks waits, teardown");
    steps
}

/// Tamma engine 18: each engine 18 call reaches a client that declares its
/// capability unchanged (a whole-number param included), and a client that
/// declares only the other one, or none, gets `422` (see [`assert_step_held`])
/// with nothing lost: the same request with the capability then gets the
/// step. The calls' receipts (`passed`, `checks_failed`, `still_running`,
/// `notes: no_checks`, failed and denied ones) reach the cell unchanged.
#[tokio::test]
async fn engine_18_calls_reach_the_client_and_are_held_back_without_their_capability() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e18", "seat-e18", CellPool::Desktop)
            .await;
    let checks = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][0]["params"]["deadline_minutes"].is_u64())
        .expect("a checks wait with a deadline");
    assert_eq!(
        checks["exact_calls"][0]["action"], "forge.pr.checks.wait",
        "{checks}"
    );
    for (step, cap) in engine_18_steps(&f) {
        let other = if cap == "pr_delivery" {
            "optional_max_turns, preview_teardown"
        } else {
            "optional_max_turns, pr_delivery"
        };
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let req = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                         "stage_id": cur.stage, "receipt": receipt(&["plan"])});
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        let held = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                req.clone(),
                &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, other)],
            )
            .await;
        let what = &step["stage_id"];
        assert_eq!(
            held.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{what}: {}",
            held.body
        );
        assert_step_held(&held.body, Some(cap));
        let none = owner.post("/v1/workflows/next-step", req.clone()).await;
        assert_eq!(none.status, StatusCode::UNPROCESSABLE_ENTITY, "{what}");
        let header = format!("optional_max_turns, {cap}");
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                req,
                &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, &header)],
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["exact_calls"], step["exact_calls"],
            "{what}"
        );
    }

    // The receipts of the engine 18 calls reach the cell unchanged.
    let receipts: Vec<Value> = f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .filter(|r| {
            [
                "merge_pull_request",
                "forge.pr.checks.wait",
                "preview.teardown",
            ]
            .iter()
            .any(|k| r["action_key"] == *k)
                || ["passed", "checks_failed", "still_running"]
                    .iter()
                    .any(|k| r["result"] == *k)
        })
        .cloned()
        .collect();
    assert!(receipts.len() >= 9, "{}", receipts.len());
    for rc in receipts {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, rc.clone())
            .await;
        assert_eq!(r.status, StatusCode::OK, "{rc}: {}", r.body);
        let fwd = t.desktop[0]
            .hits_on(PATH_NEXT_STEP)
            .pop()
            .expect("forwarded");
        for key in ["status", "action_outcome", "action_key", "result", "notes"] {
            assert_eq!(fwd.body["receipt"].get(key), rc.get(key), "{key}: {rc}");
        }
    }
}

/// A step with several features needs every capability any of them needs:
/// a read-only step that also merges is held back from a client with only
/// one of the two.
#[tokio::test]
async fn a_step_needs_every_capability_its_calls_need() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-e2", "seat-e2", CellPool::Desktop)
            .await;
    let mut step = read_only_step(&f);
    step["exact_calls"]
        .as_array_mut()
        .expect("calls")
        .push(json!({"type": "git_action", "action_key": "merge_pull_request"}));
    for (header, ok) in [
        ("optional_max_turns, read_only_steps", false),
        ("optional_max_turns, pr_delivery", false),
        ("optional_max_turns, pr_delivery, read_only_steps", true),
    ] {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, header)],
            )
            .await;
        let want = if ok {
            StatusCode::OK
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        assert_eq!(r.status, want, "{header}: {}", r.body);
    }
    // ALL_KNOWN declares them all.
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&start.body, json!({"kind": "execute", "body": step})),
    );
    let r = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
            ALL_KNOWN,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

/// Tamma engine 19: a `local_flow.run` step reaches a client that declares
/// `local_flows` unchanged (its literal `flow` and filled params as the cell
/// sent them), and is held back with `422` (see [`assert_step_held`]) from one
/// that does not; the same request with it then gets the step. A
/// `params.flow` the gateway does not know, a missing one or one that is
/// not a text is held back from every client. The call's receipts reach the
/// cell unchanged.
#[tokio::test]
async fn a_local_flow_run_step_needs_the_capability_of_its_flow() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-lf", "seat-lf", CellPool::Desktop)
            .await;
    let steps: Vec<Value> = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter(|s| s["exact_calls"][0]["action"] == "local_flow.run")
        .cloned()
        .collect();
    assert_eq!(steps.len(), 2, "with and without a repository");
    let owner = &owner;
    let t = &t;
    let send = |step: Value, header: &'static str| async move {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let req = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                         "stage_id": cur.stage, "receipt": receipt(&["plan"])});
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&start.body, json!({"kind": "execute", "body": step})),
        );
        let first = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                req.clone(),
                &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, header)],
            )
            .await;
        (first, req)
    };
    for step in &steps {
        let (held, req) = send(step.clone(), "optional_max_turns, pr_delivery").await;
        assert_eq!(
            held.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            held.body
        );
        assert_step_held(&held.body, Some("local_flows"));
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                req,
                &[(
                    tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                    "optional_max_turns, local_flows",
                )],
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(
            r.body["decision"]["body"]["exact_calls"],
            step["exact_calls"]
        );
    }
    // A flow the gateway does not know, none, or not a text: held back
    // from a client that declares every capability the gateway knows.
    let mut odd: Vec<Value> = [
        json!({"flow": "sample.flow.later"}),
        json!({"flow": 7}),
        json!({}),
    ]
    .into_iter()
    .map(|params| {
        let mut step = steps[0].clone();
        step["exact_calls"][0]["params"] = params;
        step
    })
    .collect();
    let mut bare = steps[0].clone();
    bare["exact_calls"][0]
        .as_object_mut()
        .expect("call")
        .remove("params");
    odd.push(bare);
    for step in odd {
        let (r, _) = send(step.clone(), ALL_KNOWN[0].1).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}: {}",
            step["exact_calls"][0],
            r.body
        );
        assert_step_held(&r.body, None);
    }

    // Its receipts reach the cell unchanged.
    for rc in f["receipts"]
        .as_array()
        .expect("receipts")
        .iter()
        .filter(|r| r["action_key"] == "local_flow.run")
    {
        let start = owner.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, rc.clone())
            .await;
        assert_eq!(r.status, StatusCode::OK, "{rc}: {}", r.body);
        let fwd = t.desktop[0]
            .hits_on(PATH_NEXT_STEP)
            .pop()
            .expect("forwarded");
        for key in ["status", "action_outcome", "action_key"] {
            assert_eq!(fwd.body["receipt"].get(key), rc.get(key), "{key}: {rc}");
        }
    }
}

/// A start from a client with `caps` in the header (a Desktop sends its
/// start capabilities there too).
async fn start_with(owner: &Client<'_>, workflow: &str, caps: &str) -> Resp {
    owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2"}),
            &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, caps)],
        )
        .await
}

/// Tamma engine 17-19: a run whose start declared a gated capability keeps
/// it in its token, and a next-step, an answer or a resume that does not
/// declare it in its header is refused (`422`, see [`assert_step_held`])
/// before anything is looked up, stored or asked of the cell: the cell
/// sees nothing and the run's high-water mark is where it was. A value in
/// another casing is not the capability; the header's name in any casing
/// is the header. The same request from a client that declares it then
/// reaches the cell.
#[tokio::test]
async fn a_run_that_keeps_a_capability_is_refused_without_it_before_the_cell() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-seal", "seat-seal", CellPool::Desktop)
            .await;
    let start = start_with(
        &owner,
        "single-issue-cycle",
        "optional_max_turns, read_only_steps",
    )
    .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let codec = t.h.state.engine.tokens();
    let token = start.body["run_token"].as_str().expect("token");
    let claims = codec.open(token, t.h.now()).expect("open");
    assert_eq!(claims.sealed_capabilities, 0b0001);
    let scope = *claims.run_id.as_bytes();
    let mark = |t: &Topology| t.h.state.idem.high_water(&scope, t.h.now()).expect("store");
    let before = mark(&t);
    let hits = t.desktop[0].hit_count();
    let cur = Cursor::from_start(&start);
    let next = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                      "stage_id": cur.stage, "receipt": receipt(&["plan"])});
    let header = tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;
    let calls = [
        ("/v1/workflows/next-step", next.clone()),
        (
            "/v1/workflows/respond",
            json!({"run_token": cur.run_token, "resume_state": "suspended"}),
        ),
        (
            "/v1/workflows/respond",
            json!({"run_token": cur.run_token, "resume_state": "interrupted",
                   "client_request_id": "resume-seal-1"}),
        ),
        (
            "/v1/workflows/respond",
            json!({"run_token": cur.run_token, "wait_id": "wait-1", "choice": "approve",
                   "client_request_id": "answer-seal-1"}),
        ),
    ];
    for (path, body) in &calls {
        for caps in [
            None,
            Some("optional_max_turns, pr_delivery, preview_teardown, local_flows"),
            Some("optional_max_turns, READ_ONLY_STEPS"),
            Some("optional_max_turns, read_only_steps_v2"),
        ] {
            let r = match caps {
                None => owner.post(path, body.clone()).await,
                Some(c) => {
                    owner
                        .post_with_headers(path, body.clone(), &[(header, c)])
                        .await
                }
            };
            assert_eq!(
                r.status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{path} {caps:?}: {}",
                r.body
            );
            assert_step_held(&r.body, Some("read_only_steps"));
        }
    }
    assert_eq!(t.desktop[0].hit_count(), hits, "the cell saw nothing");
    assert_eq!(mark(&t), before, "the run did not move");
    // The header's name in another casing is the same header.
    let r = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            next,
            &[(
                "X-Tamma-CLIENT-capabilities",
                "optional_max_turns, read_only_steps",
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(t.desktop[0].hit_count(), hits + 1, "asked once, now");
}

/// Refused up front, the run waits where it is: hours later (past the
/// replay window and the step token's life) the device's client, updated
/// to declare the run's capabilities (a new client process, a fresh
/// bearer), resumes it with the token it had and carries it on. (A run
/// token is bound to its device, as before: another device of the seat
/// cannot use it.) A start that declared none of them keeps none, and any
/// client moves it on, as before.
#[tokio::test]
async fn a_refused_run_is_carried_on_hours_later_by_a_client_that_declares_it() {
    {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-late", "seat-late", CellPool::Desktop)
                .await;
        let caps = "optional_max_turns, read_only_steps, pr_delivery";
        let start = start_with(&owner, "single-issue-cycle", caps).await;
        assert_eq!(start.status, StatusCode::OK, "{}", start.body);
        let codec = t.h.state.engine.tokens();
        let claims = codec
            .open(start.body["run_token"].as_str().expect("token"), t.h.now())
            .expect("open");
        assert_eq!(claims.sealed_capabilities, 0b0011);
        let mut cur = Cursor::from_start(&start);
        let next = json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                          "stage_id": cur.stage, "receipt": receipt(&["plan"])});
        let header = tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;
        let r = owner.post("/v1/workflows/next-step", next.clone()).await;
        assert_step_held(&r.body, Some("read_only_steps"));
        let r = owner
            .post_with_headers(
                "/v1/workflows/next-step",
                next.clone(),
                &[(header, "optional_max_turns, read_only_steps")],
            )
            .await;
        assert_step_held(&r.body, Some("pr_delivery"));

        t.h.advance(6 * 60 * 60_000);
        let with = &[(header, caps)];
        let c = owner.refreshed();
        // `respond {resume_state}` still renews a step token on a cell run.
        let resumed = c
            .post_with_headers(
                "/v1/workflows/respond",
                json!({"run_token": cur.run_token, "resume_state": "suspended"}),
                with,
            )
            .await;
        assert_eq!(resumed.status, StatusCode::OK, "{}", resumed.body);
        let stage = cur.stage.clone();
        assert_eq!(cur.apply(&resumed), "execute");
        assert_eq!(cur.stage, stage, "where it was");
        let r = c
            .post_with_headers(
                "/v1/workflows/next-step",
                json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                       "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
                with,
            )
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(cur.apply(&r), "execute");
        assert_ne!(cur.stage, stage, "moved on");
        let kept = codec
            .open(cur.run_token.as_str().expect("token"), t.h.now())
            .expect("open");
        assert_eq!(kept.sealed_capabilities, 0b0011, "kept step to step");
    }

    // A start that declared none: any client, as before.
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-late", "seat-none", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let claims =
        t.h.state
            .engine
            .tokens()
            .open(start.body["run_token"].as_str().expect("token"), t.h.now())
            .expect("open");
    assert_eq!(claims.sealed_capabilities, 0);
    let mut cur = Cursor::from_start(&start);
    let (kind, r) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute", "{}", r.body);
}

/// Children keep the capabilities their parent's start declared: a child
/// is refused up front, as its parent is, from a client without them.
#[tokio::test]
async fn children_keep_the_capabilities_of_their_parent() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-kids", "seat-kids", CellPool::Desktop)
            .await;
    let caps = "optional_max_turns, local_flows";
    let start = start_with(&owner, "fanout-review", caps).await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut parent = Cursor::from_start(&start);
    let header = tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;
    let spawn = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            json!({"run_token": parent.run_token, "step_seq": parent.step_seq,
                   "stage_id": parent.stage, "receipt": receipt(&["plan"])}),
            &[(header, caps)],
        )
        .await;
    assert_eq!(
        parent.apply(&spawn),
        "spawn_sub_workflows",
        "{}",
        spawn.body
    );
    let codec = t.h.state.engine.tokens();
    for ch in spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("children")
    {
        let token = &ch["child_run_token"];
        let claims = codec
            .open(token.as_str().expect("token"), t.h.now())
            .expect("open");
        assert_eq!(claims.sealed_capabilities, 0b1000);
        let next = json!({"run_token": token,
                          "step_seq": ch["directive"]["step_seq"],
                          "stage_id": ch["directive"]["stage_id"],
                          "receipt": receipt(&["test_report"])});
        let r = owner.post("/v1/workflows/next-step", next.clone()).await;
        assert_step_held(&r.body, Some("local_flows"));
        let r = owner
            .post_with_headers("/v1/workflows/next-step", next, &[(header, caps)])
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    }
}

/// Two clients of a device at one step (say an old and an updated
/// Desktop): the first receipt moves the run on; a different receipt for
/// the same step from the other is a conflict (`409`), never asked of the
/// cell. Today's behaviour.
#[tokio::test]
async fn a_second_client_with_a_different_receipt_gets_a_conflict() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-two", "seat-two", CellPool::Desktop)
            .await;
    let other = owner.refreshed();
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    let first = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let hits = t.desktop[0].hit_count();
    let second = other
        .next(&cur.run_token, cur.step_seq, &cur.stage, failing())
        .await;
    assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.body);
    assert_eq!(t.desktop[0].hit_count(), hits, "not asked of the cell");
    // The same receipt from the other device is the first's answer.
    let same = other
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(same.status, StatusCode::OK, "{}", same.body);
    assert_eq!(same.raw, first.raw);
}

/// A receipt sent again is the same with or without its filed issue; the
/// cell gets the issue of the first one.
#[tokio::test]
async fn a_repeated_receipt_is_the_same_whatever_issue_it_names() {
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let c =
        t.h.client_on("tenant-fi", "seat-fi", CellPool::Desktop)
            .await;
    let filed = |number: u32, reused: bool| {
        let mut r = receipt(&["plan"]);
        r["filed_issue"] = json!({"number": number, "reused": reused, "doc_location": "wiki",
                                  "url": "https://example.com/o/r/issues/41"});
        r
    };
    for (sent, again) in [
        (receipt(&["plan"]), filed(41, false)),
        (filed(41, false), filed(41, true)),
        (filed(41, false), filed(42, false)),
        (filed(41, false), receipt(&["plan"])),
    ] {
        let start = c.start_v2("single-issue-cycle").await;
        let cur = Cursor::from_start(&start);
        let mut issue = sent["filed_issue"].clone();
        if let Some(issue) = issue.as_object_mut() {
            issue.remove("url");
        }
        let first = c.next(&cur.run_token, cur.step_seq, &cur.stage, sent).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        let got = t.desktop[0].hits_on(PATH_NEXT_STEP);
        assert_eq!(
            got.last().expect("asked").body["receipt"]["filed_issue"],
            issue
        );
        let hits = t.desktop[0].hit_count();
        let r = c
            .next(&cur.run_token, cur.step_seq, &cur.stage, again)
            .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.raw, first.raw);
        let other = c
            .next(&cur.run_token, cur.step_seq, &cur.stage, failing())
            .await;
        assert_eq!(other.status, StatusCode::CONFLICT, "{}", other.body);
        assert_eq!(t.desktop[0].hit_count(), hits, "not asked of the cell");
    }
}

/// Every answer the gateway writes reads back as a next-step answer, so
/// none is refused for being unreadable: a step with a prompt, a whole
/// number in a call's params and `read_only`, and a spawn whose child's
/// step has them too.
#[tokio::test]
async fn every_answer_the_gateway_writes_reads_back() {
    let f = contract_fixture();
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-rb", "seat-rb", CellPool::Desktop)
            .await;
    let mut step = fixture_where(&f, "steps", "prompt");
    let brief = step["brief"].clone();
    let n = step["prompt"]["parts"].as_array().expect("parts").len();
    step["prompt"]["parts"][n - 1]["text"] = brief;
    let checks = f["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .find(|s| s["exact_calls"][0]["params"]["deadline_minutes"].is_u64())
        .expect("a checks wait")
        .clone();
    step["exact_calls"] = checks["exact_calls"].clone();
    step["read_only"] = json!(true);
    let caps = "optional_max_turns, read_only_steps, pr_delivery";
    let header = tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER;

    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].fail_next_with_body(
        200,
        cell_answer(&start.body, json!({"kind": "execute", "body": step})),
    );
    let r = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
            &[(header, caps)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = &r.body["decision"]["body"];
    assert_eq!(body["exact_calls"], step["exact_calls"]);
    assert_eq!(body["read_only"], true);
    assert!(body["prompt"]["parts"].is_array(), "{body}");

    let start = owner.start_v2("fanout-review").await;
    let cur = Cursor::from_start(&start);
    let mut child_step = step.clone();
    child_step["stage_id"] = json!("implement");
    child_step["role"] = json!("reviewer");
    let cell = cell_answer(
        &start.body,
        json!({"kind": "spawn_sub_workflows", "body": {
            "stage_id": "fan", "await_all": true,
            "children": [{
                "elsa_instance_id": "elsa-child-rb-1",
                "bookmark_token": "bookmark-child-rb-1",
                "workflow_id": "panel-reviewer", "role": "reviewer",
                "step": child_step,
            }],
        }}),
    );
    t.desktop[0].fail_next_with_body(200, cell);
    let r = owner
        .post_with_headers(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
            &[(header, caps)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let child = &r.body["decision"]["body"]["children"][0]["directive"];
    assert_eq!(child["exact_calls"], step["exact_calls"], "{}", r.body);
    assert_eq!(child["read_only"], true);
}

#[path = "elsa_cells/gate_parity.rs"]
mod gate_parity;
#[path = "elsa_cells/long_wait.rs"]
mod long_wait;

// ── A resume or a receipt for a run that has ended gets its ending ──────

/// `raw` names nothing of the cell's: no instance id, no bookmark.
fn shows_no_internals(t: &Topology, raw: &[u8]) {
    let text = String::from_utf8_lossy(raw);
    assert!(!text.contains("elsa_instance_id"), "{text}");
    for internal in t.desktop.iter().flat_map(MockCell::internals) {
        assert!(!text.contains(&internal), "{internal} in {text}");
    }
}

/// The run's ending as next-step answers one: `200`, the terminal
/// decision, and the run's one proof.
fn is_ending(r: &Resp, kind: &str) {
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    assert_eq!(r.body["decision"]["kind"], kind, "{}", shown(&r.body));
    assert!(r.body["run_token"].is_string(), "{}", shown(&r.body));
    assert!(
        r.headers
            .get(tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER)
            .is_none(),
        "an ending is no replay"
    );
}

fn resume_of(c: &Cursor) -> Value {
    json!({"run_token": c.run_token, "resume_state": "suspended"})
}

/// The cell's parked-run sweep ended the run `run_expired`. A resume gets
/// that ending (the bridge replays it), sealed once: every later resume and
/// receipt, with any of the run's tokens, gets the same bytes.
#[tokio::test]
async fn a_resume_of_a_run_the_cell_expired_gets_its_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rx", "seat-rx", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let first = Cursor::from_start(&start);
    let mut cur = first.clone();
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    t.desktop[0].end_roots_with(halt(HaltCode::RunExpired));

    let ended = owner.respond(resume_of(&cur)).await;
    is_ending(&ended, "halt");
    assert_eq!(ended.body["decision"]["body"]["code"], "run_expired");
    shows_no_internals(&t, &ended.raw);

    let again = owner.respond(resume_of(&cur)).await;
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    // A token from before a step that was answered: the same ending.
    let old = owner.respond(resume_of(&first)).await;
    assert!(old.raw == ended.raw, "{}", shown(&old.body));
    // A receipt for the step the run was at: the same ending.
    let step = owner
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert!(step.raw == ended.raw, "{}", shown(&step.body));
}

/// A cancelled run: the bridge answers a resume or a receipt
/// `409 instance_finished` (it replays no cancel), and the gateway answers
/// with the cancel's record.
#[tokio::test]
async fn a_resume_or_a_receipt_for_a_cancelled_run_gets_its_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rc", "seat-rc", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    let cancelled = cancel(&owner, &cur.run_token).await;
    is_ending(&cancelled, "halt");
    assert_eq!(cancelled.body["decision"]["body"]["code"], "cancelled");

    let resumes = t.desktop[0].hits_on(PATH_RESPOND).len();
    let resumed = owner.respond(resume_of(&cur)).await;
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), resumes + 1);
    assert!(resumed.raw == cancelled.raw, "{}", shown(&resumed.body));
    shows_no_internals(&t, &resumed.raw);

    let step = owner
        .next(
            &cur.run_token,
            cur.step_seq,
            &cur.stage,
            receipt(&["test_report"]),
        )
        .await;
    assert!(step.raw == cancelled.raw, "{}", shown(&step.body));
}

/// A run that completed on a step's answer: a resume with an older token,
/// and a different receipt for the step that ended it, get that answer.
#[tokio::test]
async fn a_resume_or_a_receipt_for_a_completed_run_gets_its_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rd", "seat-rd", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    let last = cur.clone();
    let (kind, done) = cur.step(&owner, receipt(&["test_report"])).await;
    assert_eq!(kind, "complete", "{}", shown(&done.body));

    let resumed = owner.respond(resume_of(&last)).await;
    is_ending(&resumed, "complete");
    assert!(resumed.raw == done.raw, "{}", shown(&resumed.body));
    shows_no_internals(&t, &resumed.raw);

    // Another receipt for the step that ended it: within the replay
    // window that step's answer was another's (`409`); past it, the
    // receipt gets the run's ending.
    let other = || {
        owner.next(
            &last.run_token,
            last.step_seq,
            &last.stage,
            receipt(&["test_report", "plan"]),
        )
    };
    let r = other().await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", shown(&r.body));
    // Past the window, and past the token's own expiry (an hour).
    t.h.advance(61 * 60_000);
    store.purge_expired(t.h.now());
    let owner = owner.refreshed();
    let step = owner
        .next(
            &last.run_token,
            last.step_seq,
            &last.stage,
            receipt(&["test_report", "plan"]),
        )
        .await;
    assert!(step.raw == done.raw, "{}", shown(&step.body));
    // Another seat's request with that expired token learns nothing.
    let stranger =
        t.h.client_on("tenant-rd", "seat-other", CellPool::Desktop)
            .await;
    let r = stranger
        .next(
            &last.run_token,
            last.step_seq,
            &last.stage,
            receipt(&["test_report", "plan"]),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", shown(&r.body));
    assert!(r.body.get("decision").is_none(), "{}", shown(&r.body));
    let r = stranger.respond(resume_of(&last)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", shown(&r.body));
}

/// A receipt for a run the sweep ended, before anything asked about it:
/// the bridge answers the receipt `409 instance_finished`, so the gateway
/// reads how it ended with a resume (a read on a finished instance) and
/// seals it once.
#[tokio::test]
async fn a_receipt_for_a_run_the_cell_expired_gets_its_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rr", "seat-rr", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].end_roots_with(halt(HaltCode::RunExpired));

    let step = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    is_ending(&step, "halt");
    assert_eq!(step.body["decision"]["body"]["code"], "run_expired");
    shows_no_internals(&t, &step.raw);
    let resumed = owner.respond(resume_of(&cur)).await;
    assert!(resumed.raw == step.raw, "{}", shown(&resumed.body));
}

/// A run still alive past the token's step moved on: a resume with that
/// token is `409` with no token and no decision, whether the gateway
/// knows the step was answered or only the cell does (`stale_bookmark`).
#[tokio::test]
async fn a_resume_of_a_run_that_moved_on_is_still_a_conflict() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rm", "seat-rm", CellPool::Desktop)
            .await;
    let moved_on = |r: &Resp| {
        assert_eq!(r.status, StatusCode::CONFLICT, "{}", shown(&r.body));
        assert!(r.body.get("run_token").is_none(), "{}", shown(&r.body));
        assert!(r.body.get("decision").is_none(), "{}", shown(&r.body));
    };

    let start = owner.start_v2("single-issue-cycle").await;
    let first = Cursor::from_start(&start);
    let mut cur = first.clone();
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    moved_on(&owner.respond(resume_of(&first)).await);
    // The newest token still resumes the step it is at.
    let at = owner.respond(resume_of(&cur)).await;
    assert_eq!(at.status, StatusCode::OK, "{}", shown(&at.body));
    assert_eq!(at.body["decision"]["kind"], "execute");

    // The step's answer has not landed here yet: only the cell knows.
    let start = owner.start_v2("single-issue-cycle").await;
    let first = Cursor::from_start(&start);
    let mut cur = first.clone();
    store.hold_writes.store(true, Relaxed);
    let (kind, _) = cur.step(&owner, receipt(&["plan"])).await;
    assert_eq!(kind, "execute");
    moved_on(&owner.respond(resume_of(&first)).await);
    store.release();
}

/// The run's ending is not on record here: `409 instance_finished`, with
/// no token and no decision.
fn not_on_record(r: &Resp) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", shown(&r.body));
    assert_eq!(r.body["code"], "instance_finished", "{}", shown(&r.body));
    assert!(r.body.get("run_token").is_none(), "{}", shown(&r.body));
    assert!(r.body.get("decision").is_none(), "{}", shown(&r.body));
}

/// A routed flow's ending made on the cell's side (here `not_delivered`
/// from the sweep), which the bridge replays but which is not the cell's
/// own by `is_own_ending`: it is never sealed (an answer may still be on
/// its way), so a resume and a receipt get `409 instance_finished` and
/// read the run's events (Tamma #856).
#[tokio::test]
async fn a_routed_cell_ending_with_no_record_stays_instance_finished() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    t.desktop[0].replay_endings(true);
    let owner =
        t.h.client_on("tenant-rn", "seat-rn", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let cur = Cursor::from_start(&start);
    t.desktop[0].end_roots_with(InternalCellDecision::NotDelivered(None));

    let resumes = t.desktop[0].hits_on(PATH_RESPOND).len();
    not_on_record(&owner.respond(resume_of(&cur)).await);
    assert_eq!(t.desktop[0].hits_on(PATH_RESPOND).len(), resumes + 1);
    not_on_record(
        &owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await,
    );
    // Still nothing sealed: the same answer again.
    not_on_record(&owner.respond(resume_of(&cur)).await);
}

/// Puts the next step of a run at a wait for a person (`wait-1`, at `plan`).
fn wait_next(t: &Topology) {
    wait_next_until(t, 0);
}

/// [`wait_next`] with a deadline; `0` is none.
fn wait_next_until(t: &Topology, expires_at_ms: u64) {
    use tamma_brain_protocol::{internal::InternalAwaitHuman, HumanWaitKind, WaitOption};
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(InternalAwaitHuman {
        purpose: None,
        assumptions: None,
        wait_id: "wait-1".into(),
        stage_id: "plan".into(),
        kind: HumanWaitKind::PlanDecision,
        reason_code: None,
        question: "Go on?".into(),
        options: vec![WaitOption {
            id: "go".into(),
            label: "Go on".into(),
            orchestrator: false,
            approves: false,
            action_key: None,
        }],
        action_key: None,
        assumed: None,
        assumption_reason: None,
        expires_at_ms: Some(expires_at_ms),
        questions: None,
        binds: None,
        question_fill: None,
        questions_from: None,
        reads_stages: None,
        answer_stays_local: None,
        measured_failure: None,
    }));
}

/// A run at a wait for a person, as a client holds it: the wait's token.
async fn at_a_wait(t: &Topology, owner: &Client<'_>) -> Cursor {
    let start = owner.start_v2("single-issue-cycle").await;
    let mut cur = Cursor::from_start(&start);
    wait_next(t);
    let (kind, r) = cur.step(owner, receipt(&["plan"])).await;
    assert_eq!(kind, "await_human", "{}", shown(&r.body));
    cur
}

/// A resume with a wait's token: refused as before while the run has no
/// recorded ending, and the ending once it has one (here a cancel's).
#[tokio::test]
async fn a_resume_with_a_wait_token_gets_a_recorded_ending_or_the_refusal() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rw", "seat-rw", CellPool::Desktop)
            .await;
    let wait = at_a_wait(&t, &owner).await;
    let refused = owner.respond(resume_of(&wait)).await;
    assert_eq!(
        refused.status,
        StatusCode::CONFLICT,
        "{}",
        shown(&refused.body)
    );
    assert!(
        refused.body.get("run_token").is_none(),
        "{}",
        shown(&refused.body)
    );
    assert!(
        refused.body.get("decision").is_none(),
        "{}",
        shown(&refused.body)
    );

    let cancelled = cancel(&owner, &wait.run_token).await;
    is_ending(&cancelled, "halt");
    assert_eq!(cancelled.body["decision"]["body"]["code"], "cancelled");
    let resumed = owner.respond(resume_of(&wait)).await;
    assert!(resumed.raw == cancelled.raw, "{}", shown(&resumed.body));
    shows_no_internals(&t, &resumed.raw);
}

/// The cell's wait timer ended the run (`wait_expired`): a late answer to
/// the wait gets that ending (the bridge replays it), sealed once, and a
/// resume with the wait's token then gets the same bytes.
#[tokio::test]
async fn a_late_answer_gets_a_wait_expired_ending() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-rl", "seat-rl", CellPool::Desktop)
            .await;
    let wait = at_a_wait(&t, &owner).await;
    t.desktop[0].end_roots_with(halt(HaltCode::WaitExpired));

    let late = owner
        .respond(json!({"run_token": wait.run_token, "wait_id": "wait-1",
                        "choice": "go", "answered_by": "user"}))
        .await;
    is_ending(&late, "halt");
    assert_eq!(late.body["decision"]["body"]["code"], "wait_expired");
    shows_no_internals(&t, &late.raw);
    let resumed = owner.respond(resume_of(&wait)).await;
    assert!(resumed.raw == late.raw, "{}", shown(&resumed.body));
}

#[path = "elsa_cells/flow_unavailable.rs"]
mod flow_unavailable;

// Tamma engine 20: assumptions pass through; marked_answers reaches the cell.
#[path = "elsa_cells/assumptions.rs"]
mod assumptions;

// Tamma engine 20 (#869): a run's events that cannot be read.
#[path = "elsa_cells/history.rs"]
mod history;

// Tamma engine 21: git_action params, forge_action, ended_by_cell,
// subflow_unavailable's reason, red_tests_edited.
#[path = "elsa_cells/engine21.rs"]
mod engine21;

// Tamma #888: a run the cell cannot read (`409 run_unreadable`).
#[path = "elsa_cells/unreadable.rs"]
mod unreadable;

// Tamma engine 21 on the real cells (real_cell_contract): the calls that got
// their own type, the cell's own endings, red_tests_edited.
#[path = "elsa_cells/real_engine21.rs"]
mod real_engine21;
use real_engine21::*;
// Tamma engine 22 (#875, #877): a disputed refusal.
#[path = "elsa_cells/engine22.rs"]
mod engine22;

// Tamma engine 23 (#889): tool_sha256, accepted_open_findings.
#[path = "elsa_cells/engine23.rs"]
mod engine23;

// Tamma engine 25: settled_by, requirements_settled_by.
#[path = "elsa_cells/engine25.rs"]
mod engine25;

// Tamma engine 26: approval_changes, rework, changed.
#[path = "elsa_cells/engine26.rs"]
mod engine26;

// Handover from the Orchestrator to the person keeping the same wait_id.
#[path = "elsa_cells/handover_request_id.rs"]
mod handover_request_id;

// Open runs, listed and cancelled by the seat without a run token.
#[path = "elsa_cells/continue_run.rs"]
mod continue_run;

#[path = "elsa_cells/open_runs.rs"]
mod open_runs;

/// A step that waits for a person in a card on the computer.
#[path = "elsa_cells/step_waits.rs"]
mod step_waits;

// Tamma engine 22 on the real cells (real_cell_contract, real_cell_disputes).
#[path = "elsa_cells/real_engine22.rs"]
mod real_engine22;

// Tamma engine 23 and `run_unreadable` on the real cells (real_cell_disputes).
#[path = "elsa_cells/real_engine23.rs"]
mod real_engine23;

// Tamma engine 24 on the real cells (real_cell_disputes).
#[path = "elsa_cells/real_engine24.rs"]
mod real_engine24;

// Tamma engine 25 on the real cells (real_cell_disputes).
#[path = "elsa_cells/real_engine25.rs"]
mod real_engine25;

// Tamma engine 26 (`approval_changes`, #909) on the real cells (real_cell_disputes).
#[path = "elsa_cells/real_engine26.rs"]
mod real_engine26;

// Tamma engine 27 (`temporary_error_retry`, #912) old-client behaviour on today's gateway (real_cell_disputes).
#[path = "elsa_cells/real_engine27.rs"]
mod real_engine27;

// Tamma engine 28 (`b1be75c6`: #933, #934, #935, #938, #939) on the real cells (real_cell_disputes).
#[path = "elsa_cells/real_engine28.rs"]
mod real_engine28;

/// Runs by their run id on the real cells: listed, cancelled, continued.
#[path = "elsa_cells/real_by_run_id.rs"]
mod real_by_run_id;

// A flow version taken back while its runs are open (real_cell_disputes).
#[path = "elsa_cells/real_way_back.rs"]
mod real_way_back;

// desktop-debug `retry` passing an exact direction document hash (Tamma #918).
#[path = "elsa_cells/direction_by_hash.rs"]
mod direction_by_hash;

// Waiting for an intentionally closed cell pool during a cell move.
#[path = "elsa_cells/closed_pool_wait.rs"]
mod closed_pool_wait;

// Absent project checks (`checks_absent` / `accepts_checks_absent`).
#[path = "elsa_cells/checks_absent.rs"]
mod checks_absent;
