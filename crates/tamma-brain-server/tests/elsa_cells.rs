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
    internal::{HEADER_CELL_ID, HEADER_POOL, HEADER_SIG, HEADER_TENANT_ID, HEADER_TS, PATH_START},
    CellPool, SeatTier,
};
use tamma_brain_server::{
    backend::{build_cell_http_client, ElsaCellSettings},
    state::BackendChoice,
};

struct Topology {
    h: Harness,
    desktop: Vec<MockCell>,
    saas: Vec<MockCell>,
    desktop_material: Vec<u8>,
}

fn reg(m: &MockCell) -> AdminRegisterCellRequest {
    AdminRegisterCellRequest {
        cell_id: m.cell_id.clone(),
        pool: m.pool,
        base_url: m.base_url.clone(),
        region: "test-1".into(),
        weight: 100,
        max_tenants: 0,
    }
}

async fn topology_with(
    desktop_ids: &[&str],
    saas_ids: &[&str],
    gateway_desktop_material: Option<Vec<u8>>,
) -> Topology {
    let (_, desktop_material) = CellServiceKey::generate();
    let (_, saas_material) = CellServiceKey::generate();
    let cells = Arc::new(CellDirectory::default());
    let mut desktop = Vec::new();
    for id in desktop_ids {
        let m = MockCell::spawn(id, CellPool::Desktop, &desktop_material).await;
        cells.register_cell(&reg(&m)).expect("register desktop");
        desktop.push(m);
    }
    let mut saas = Vec::new();
    for id in saas_ids {
        let m = MockCell::spawn(id, CellPool::Saas, &saas_material).await;
        cells.register_cell(&reg(&m)).expect("register saas");
        saas.push(m);
    }
    let http =
        build_cell_http_client(Duration::from_secs(1), Duration::from_secs(3), true).expect("http");
    let mut settings = ElsaCellSettings::new(http);
    let gw_desktop = gateway_desktop_material.unwrap_or_else(|| desktop_material.clone());
    settings.desktop_key = CellServiceKey::new(&gw_desktop);
    settings.saas_key = CellServiceKey::new(&saas_material);
    let h = Harness::with(Options {
        backend: BackendChoice::ElsaCells(Box::new(settings)),
        cells,
        ..Options::default()
    });
    for m in desktop.iter().chain(saas.iter()) {
        m.set_clock(h.clock());
    }
    Topology {
        h,
        desktop,
        saas,
        desktop_material,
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
    let extra = MockCell::spawn("desktop-cell-2", CellPool::Desktop, &t.desktop_material).await;
    extra.set_clock(t.h.clock());
    let reg_resp =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(serde_json::to_value(reg(&extra)).expect("json")),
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

    let cell2 = MockCell::spawn("desktop-cell-2", CellPool::Desktop, &t.desktop_material).await;
    cell2.set_clock(t.h.clock());
    let r =
        t.h.admin(
            Method::POST,
            "/v1/admin/cells/register",
            Some(serde_json::to_value(reg(&cell2)).expect("json")),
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
        backend: BackendChoice::ElsaCells(Box::new(settings)),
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
}

/// Real Postgres-backed Elsa hosts from tests/cell-contract/run.sh.
#[tokio::test]
#[ignore = "requires the two compose cells"]
async fn real_cell_contract() {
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
        let url = var(url_env).expect("cell URL");
        directory
            .register_cell(&AdminRegisterCellRequest {
                pool,
                cell_id: format!("{}-cell-1", pool.as_str()),
                base_url: url.clone(),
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
            CellPool::Desktop => {
                settings.desktop_key = Some(key);
                let rejected = http
                    .post(format!(
                        "{url}/elsa/api/workflow-definitions/single-issue-cycle/execute"
                    ))
                    .send()
                    .await
                    .expect("POST classic workflow");
                assert_eq!(rejected.status().as_u16(), 422);
                assert_eq!(
                    serde_json::from_slice::<Value>(
                        &rejected.bytes().await.expect("read rejection")
                    )
                    .expect("typed rejection")["code"],
                    "CELL.UNSUPPORTED_IN_POOL"
                );
            }
            CellPool::Saas => settings.saas_key = Some(key),
        }
    }
    let h = Harness::with(Options {
        initial_ms: tamma_brain_core::now_ms(),
        backend: BackendChoice::ElsaCells(Box::new(settings)),
        cells: directory,
        ..Options::default()
    });
    let c = h.client_on("contract", "seat", CellPool::Desktop).await;
    let saas = c.on_surface(CellPool::Saas);
    let saas_start = saas.start("desktop-issue-cycle").await;
    assert_eq!(saas_start.status, StatusCode::OK, "{}", saas_start.body);
    let unsupported = c.start("single-issue-cycle").await;
    assert_eq!(
        unsupported.body["code"], "CELL.UNSUPPORTED_IN_POOL",
        "{}",
        unsupported.body
    );

    let mut epic = issue();
    epic["labels"] = json!(["fanout:2"]);
    let start = c
        .post(
            "/v1/workflows/start",
            json!({"workflow_id":"desktop-issue-cycle","issue":epic}),
        )
        .await;
    assert_eq!(start.status, StatusCode::OK, "{}", start.body);
    let mut root = Cursor::from_start(&start);
    assert_eq!(root.stage, "plan");
    let evaluate = json!({"run_token":root.run_token,"kind":"ambiguity","autonomy":"guided"});
    let wrong_pool = saas.post("/v1/workflows/evaluate", evaluate.clone()).await;
    assert_eq!(wrong_pool.status, StatusCode::FORBIDDEN);
    assert_eq!(wrong_pool.body["code"], "CELL.POOL_MISMATCH");
    let evaluated = c.post("/v1/workflows/evaluate", evaluate).await;
    assert_eq!(evaluated.status, StatusCode::OK, "{}", evaluated.body);
    let (kind, spawn) = root.step(&c, receipt(&["plan"])).await;
    assert_eq!(kind, "spawn_sub_workflows");
    let children = spawn.body["decision"]["body"]["children"]
        .as_array()
        .expect("spawned children");
    assert_eq!(children.len(), 2);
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
    }
    let mut join = receipt(&[]);
    join["child_summaries"] = json!(summaries);
    assert_eq!(root.step(&c, join).await.0, "execute");
    assert_eq!(root.stage, "verify");
    assert_eq!(root.step(&c, receipt(&["test_report"])).await.0, "execute");
    assert_eq!(root.step(&c, receipt(&["review"])).await.0, "complete");
}
