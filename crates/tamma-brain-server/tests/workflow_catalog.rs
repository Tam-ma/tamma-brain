//! `GET /v1/workflows/catalog` on the Full gateway, against the stand-in
//! cells: what the caller's cell lists, bounded and in Lite's public shape
//! with `tier: "full"`; and `delivers_changes` from a cell's start answer.

mod common;

use axum::http::StatusCode;
use common::{cell::MockCell, *};
use serde_json::{json, Value};
use tamma_brain_core::limits::{AnomalyConfig, RateConfig};
use tamma_brain_protocol::{
    internal::PATH_WORKFLOW_CATALOG, CellPool, SeatTier, CAPABILITY_OPTIONAL_MAX_TURNS,
    MAX_CATALOG_RESPONSE_BYTES, MAX_CATALOG_WORKFLOWS, WORKFLOW_CATALOG_PATH,
    WORKFLOW_UNAVAILABLE_REASON,
};

fn desktop(h: &Harness) -> &MockCell {
    &h.pools.as_ref().expect("stand-in cells").desktop
}

fn saas(h: &Harness) -> &MockCell {
    &h.pools.as_ref().expect("stand-in cells").saas
}

/// A cell's catalog in the cell's own shape (Tamma #811): its example
/// workflow, and one after it in id order that is not available (the cell
/// gives no reason).
fn cell_catalog() -> Value {
    json!({
        "pack_version": "tamma-elsa@1.0.0",
        "workflows": [
            {
                "id": "sample-tidy",
                "title": "Tidy up",
                "workflow_version": "sample-tidy@3",
                "delivers_changes": true,
                "roles": ["architect", "developer"],
                "available": true,
            },
            {
                "id": "sample-review",
                "title": "Review the change",
                "workflow_version": "sample-review@2",
                "delivers_changes": false,
                "roles": ["reviewer"],
                "available": false,
            },
        ],
    })
}

fn header<'a>(r: &'a Resp, name: &str) -> Option<&'a str> {
    r.headers.get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn the_catalog_lists_what_the_cell_says_in_lites_shape_with_tier_full() {
    let h = Harness::new();
    let c = h.client("tenant-1", "seat-1").await;
    desktop(&h).catalog_reply(Some((200, cell_catalog())));
    let r = c
        .catalog_with(&[(
            tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
            "for_each, calls_and_fill",
        )])
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.body,
        json!({
            "protocol_version": "v2",
            "pack_version": "tamma-elsa@1.0.0",
            "workflows": [
                {
                    "id": "sample-review",
                    "title": "Review the change",
                    "workflow_version": "sample-review@2",
                    "tier": "full",
                    "delivers_changes": false,
                    "roles": ["reviewer"],
                    "available": false,
                    "unavailable_reason": WORKFLOW_UNAVAILABLE_REASON,
                },
                {
                    "id": "sample-tidy",
                    "title": "Tidy up",
                    "workflow_version": "sample-tidy@3",
                    "tier": "full",
                    "delivers_changes": true,
                    "roles": ["architect", "developer"],
                    "available": true,
                },
            ],
        })
    );
    let sum = hex::encode(tamma_brain_core::util::sha256(&[&r.raw]));
    assert_eq!(header(&r, "etag"), Some(format!("\"{sum}\"").as_str()));
    assert_eq!(header(&r, "cache-control"), Some("private, no-cache"));

    // The cell is asked as a start would ask it: the caller, the
    // negotiated protocol and the client's capabilities.
    let hits = desktop(&h).hits_on(PATH_WORKFLOW_CATALOG);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].tenant_id, "tenant-1");
    assert_eq!(
        hits[0].body,
        json!({
            "caller": {
                "tenant_id": "tenant-1",
                "seat_id": "seat-1",
                "seat_tier": "pro",
                "pool": "desktop",
            },
            "protocol_version": "v2",
            "capabilities": [CAPABILITY_OPTIONAL_MAX_TURNS, "for_each", "calls_and_fill"],
        })
    );
}

/// A cell that starts a run without its text says so, and the client reads
/// it; the start then reaches the cell without a title, with or without the
/// issue. On the SaaS pool a title stays required, whatever its cell says.
#[tokio::test]
async fn a_start_needs_no_text_where_the_catalog_says_so() {
    let h = Harness::new();
    let c = h.client("tenant-1", "seat-1").await;
    let mut announced = cell_catalog();
    announced["workflows"][0]["id"] = json!("desktop-issue-cycle");
    desktop(&h).catalog_reply(Some((200, announced.clone())));
    let listed = c.catalog().await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(listed.body.get("start_without_text"), None);
    announced["start_without_text"] = json!(true);
    desktop(&h).catalog_reply(Some((200, announced.clone())));
    let listed = c.catalog().await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(listed.body["start_without_text"], json!(true));
    let offered = &listed.body["workflows"][0];
    assert_eq!(offered["available"], json!(true));
    let id = offered["id"].clone();
    assert_eq!(id, "desktop-issue-cycle");

    let cases = [
        (None, json!([])),
        (Some(json!({})), json!([])),
        (
            Some(json!({"title": "", "summary": "", "labels": ["tamma:bug"]})),
            json!(["tamma:bug"]),
        ),
    ];
    for (n, (issue, labels)) in cases.into_iter().enumerate() {
        let mut body = json!({"workflow_id": id, "protocol_version": "v2"});
        if let Some(issue) = issue {
            body["issue"] = issue;
        }
        let r = c.post("/v1/workflows/start", body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let sent = desktop(&h).start_bodies();
        assert_eq!(sent.len(), n + 1);
        assert_eq!(
            sent[n]["issue"],
            json!({"title": "", "summary": "", "labels": labels})
        );
    }

    let long = json!({"workflow_id": "desktop-issue-cycle", "issue": {"title": "x".repeat(257)}});
    let r = c.post("/v1/workflows/start", long).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    assert!(
        r.body.to_string().contains("at most 256"),
        "none at all is fine here: {}",
        r.body
    );
    // A list is not an object with everything left out.
    for body in [
        json!(["desktop-issue-cycle"]),
        json!({"workflow_id": "desktop-issue-cycle", "issue": []}),
        json!({"workflow_id": "desktop-issue-cycle", "issue": ["Fix"]}),
    ] {
        let r = c.post("/v1/workflows/start", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert_eq!(desktop(&h).start_bodies().len(), 3);

    let s = h.client_on("tenant-2", "seat-2", CellPool::Saas).await;
    saas(&h).catalog_reply(Some((200, announced)));
    let listed = s.catalog().await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    assert_eq!(listed.body.get("start_without_text"), None);
    for body in [
        json!({"workflow_id": "desktop-issue-cycle"}),
        json!({"workflow_id": "desktop-issue-cycle", "issue": {"title": " "}}),
    ] {
        let r = s.post("/v1/workflows/start", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert!(saas(&h).start_bodies().is_empty());
}

/// The answer to a start without a title is replayed on the Desktop pool
/// only: the same request on the SaaS pool is refused as any other there.
#[tokio::test]
async fn a_start_without_a_title_is_replayed_on_its_own_pool_only() {
    let h = Harness::new();
    let c = h.client("tenant-1", "seat-1").await;
    let none = json!({"workflow_id": "desktop-issue-cycle", "client_request_id": "start-1"});
    // Nothing is left of this one once it is cleaned up.
    let invisible = json!({"workflow_id": "desktop-issue-cycle", "client_request_id": "start-2",
                           "issue": {"title": "\u{200b}"}});
    let on_saas = c.on_surface(CellPool::Saas);
    for (n, body) in [none, invisible].into_iter().enumerate() {
        let first = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        let again = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(again.status, StatusCode::OK, "{}", again.body);
        assert_eq!(again.body["run_id"], first.body["run_id"]);
        let sent = desktop(&h).start_bodies();
        assert_eq!(sent.len(), n + 1);
        assert_eq!(sent[n]["issue"]["title"], "");

        let r = on_saas.post("/v1/workflows/start", body).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    assert!(saas(&h).start_bodies().is_empty());
}

/// On the SaaS pool a start refused for its title does not count toward the
/// seat's limit on starts. On the Desktop pool the cell decides, so a start
/// it refuses counts like any other that reaches it.
#[tokio::test]
async fn a_start_the_saas_pool_refuses_for_its_title_is_not_counted() {
    let h = Harness::with(Options {
        anomaly: AnomalyConfig {
            max_run_starts: 2,
            ..AnomalyConfig::default()
        },
        ..Options::default()
    });
    let s = h.client_on("tenant-2", "seat-2", CellPool::Saas).await;
    for issue in [
        json!({}),
        json!({"title": " "}),
        json!({"title": "x".repeat(257)}),
    ] {
        for _ in 0..3 {
            let body = json!({"workflow_id": "desktop-issue-cycle", "issue": issue});
            let r = s.post("/v1/workflows/start", body).await;
            assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
        }
    }
    let titled = json!({"workflow_id": "desktop-issue-cycle", "issue": {"title": "Fix"}});
    let r = s.post("/v1/workflows/start", titled).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn the_catalog_goes_to_the_cell_a_start_would() {
    let h = Harness::new();
    let c = h.client_on("tenant-pool", "seat-1", CellPool::Saas).await;
    saas(&h).catalog_reply(Some((200, cell_catalog())));
    desktop(&h).catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["workflows"].as_array().map(Vec::len), Some(2));
    assert_eq!(saas(&h).hits_on(PATH_WORKFLOW_CATALOG).len(), 1);
    assert!(desktop(&h).hits_on(PATH_WORKFLOW_CATALOG).is_empty());
    let hit = &saas(&h).hits_on(PATH_WORKFLOW_CATALOG)[0];
    assert_eq!(hit.body["caller"]["pool"], "saas");
    // A v1 client's catalog is negotiated as v1.
    let path = WORKFLOW_CATALOG_PATH;
    let r = c
        .get_with(
            path,
            Some(c.proof("GET", path)),
            &[(
                tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
                CAPABILITY_OPTIONAL_MAX_TURNS,
            )],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1");
    let hits = saas(&h).hits_on(PATH_WORKFLOW_CATALOG);
    assert_eq!(hits[1].body["protocol_version"], "v1");
}

#[tokio::test]
async fn a_cell_without_the_catalog_route_lists_nothing() {
    let h = Harness::new();
    let c = h.client("tenant-old", "seat-1").await;
    // The stand-in answers 404 with no body, as an older cell image.
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body, json!({"protocol_version": "v2", "workflows": []}));
    assert!(header(&r, "etag").is_some());
    // A 404 with an error body is the same.
    desktop(&h).catalog_reply(Some((404, json!({"error": "not_found"}))));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["workflows"], json!([]));
    // A cell that lists nothing names no pack version.
    desktop(&h).catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": []}),
    )));
    let r = c.catalog().await;
    assert_eq!(r.body, json!({"protocol_version": "v2", "workflows": []}));
}

#[tokio::test]
async fn a_cell_failure_maps_as_a_start_failure() {
    let h = Harness::new();
    let c = h.client("tenant-fail", "seat-1").await;
    desktop(&h).catalog_reply(Some((200, cell_catalog())));
    for (status, want, code) in [
        (503, StatusCode::SERVICE_UNAVAILABLE, "CELL.UNAVAILABLE"),
        (502, StatusCode::SERVICE_UNAVAILABLE, "CELL.UNAVAILABLE"),
        (504, StatusCode::SERVICE_UNAVAILABLE, "CELL.UNAVAILABLE"),
        (500, StatusCode::BAD_GATEWAY, "CELL.UPSTREAM_ERROR"),
        (
            422,
            StatusCode::UNPROCESSABLE_ENTITY,
            "CELL.UNSUPPORTED_IN_POOL",
        ),
    ] {
        desktop(&h).fail_next_with(status);
        let r = c.catalog().await;
        assert_eq!(r.status, want, "cell {status}: {}", r.body);
        assert_eq!(r.body["code"], code, "cell {status}");
    }
    // A cell with no flows answers 503 `flow_unavailable`, to a start and
    // to the catalog alike: an error, never an empty list.
    desktop(&h).fail_next_with_error(503, "flow_unavailable");
    let start = c.start("single-issue-cycle").await;
    desktop(&h).fail_next_with_error(503, "flow_unavailable");
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.UNAVAILABLE");
    assert_eq!(r.status, start.status, "{}", start.body);
    assert_eq!(r.body["code"], start.body["code"]);
    // Then the cell answers again.
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

fn entry(id: &str) -> Value {
    json!({
        "id": id,
        "title": "A flow",
        "workflow_version": "sample@1",
        "delivers_changes": false,
        "roles": ["tester"],
        "available": true,
    })
}

/// What is wrong with the answer as a whole refuses it whole: too many
/// entries, an id twice, a pack version missing, null or out of bounds, or a
/// body that does not decode.
#[tokio::test]
async fn an_invalid_cell_catalog_answer_is_refused_whole() {
    let h = Harness::new();
    let c = h.client("tenant-bad", "seat-1").await;
    // 121 Full flows already: room for 512; 513 is refused.
    assert_eq!(MAX_CATALOG_WORKFLOWS, 512);
    let list =
        |n: usize| -> Vec<Value> { (0..n).map(|i| entry(&format!("flow-{i:03}"))).collect() };
    let secret = "SECRET-cell-text";
    let pack = "tamma-elsa@1.0.0";
    let bad: Vec<(&str, Value)> = vec![
        (
            "513 workflows",
            json!({"pack_version": pack, "workflows": list(MAX_CATALOG_WORKFLOWS + 1)}),
        ),
        (
            "an id twice",
            json!({"pack_version": pack, "workflows": [entry("same"), entry("other"), entry("same")]}),
        ),
        ("pack_version missing", json!({"workflows": [entry("a")]})),
        (
            "pack_version null",
            json!({"pack_version": null, "workflows": [entry("a")]}),
        ),
        (
            "long pack_version",
            json!({"pack_version": "p".repeat(65), "workflows": [entry("a")]}),
        ),
        (
            "pack_version with a space",
            json!({"pack_version": format!("{secret} x"), "workflows": [entry("a")]}),
        ),
        ("no workflows", json!({"pack_version": pack})),
        (
            "workflows not a list",
            json!({"pack_version": pack, "workflows": {"a": entry("a")}}),
        ),
        ("not an object", json!([secret])),
        ("the fields as a list", json!([pack, [], true])),
    ];
    for (what, body) in bad {
        desktop(&h).catalog_reply(Some((200, body)));
        let r = c.catalog().await;
        assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{what}: {}", r.body);
        assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR", "{what}");
        let raw = String::from_utf8_lossy(&r.raw);
        assert!(!raw.contains(secret), "{what}: {raw}");
    }
    // Not JSON at all.
    desktop(&h).catalog_reply_text(Some((200, format!("{{{secret}"))));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    desktop(&h).catalog_reply_text(None);
    // 512 is listed.
    desktop(&h).catalog_reply(Some((
        200,
        json!({"pack_version": pack, "workflows": list(MAX_CATALOG_WORKFLOWS)}),
    )));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.body["workflows"].as_array().map(Vec::len),
        Some(MAX_CATALOG_WORKFLOWS)
    );
}

/// An entry out of bounds is left out and the rest listed: one flow with a
/// title too long never takes the whole catalog down.
#[tokio::test]
async fn an_entry_out_of_bounds_is_left_out_and_the_rest_listed() {
    let h = Harness::new();
    let c = h.client("tenant-entry", "seat-1").await;
    let secret = "SECRET-cell-text";
    let with = |f: &dyn Fn(&mut Value)| {
        let mut e = entry("bad-one");
        f(&mut e);
        e
    };
    let bad: Vec<(&str, Value)> = vec![
        (
            "id with a space",
            with(&|e| e["id"] = json!(format!("{secret} id"))),
        ),
        ("empty id", with(&|e| e["id"] = json!(""))),
        ("long id", with(&|e| e["id"] = json!("a".repeat(129)))),
        (
            "id missing",
            with(&|e| drop(e.as_object_mut().map(|o| o.remove("id")))),
        ),
        ("empty title", with(&|e| e["title"] = json!(""))),
        (
            "long title",
            with(&|e| e["title"] = json!(format!("{secret}{}", "t".repeat(257)))),
        ),
        (
            "control character in title",
            with(&|e| e["title"] = json!(format!("{secret}\u{7}"))),
        ),
        (
            "line break in title",
            with(&|e| e["title"] = json!(format!("{secret}\nmore"))),
        ),
        (
            "workflow_version with a space",
            with(&|e| e["workflow_version"] = json!("1 0")),
        ),
        (
            "long workflow_version",
            with(&|e| e["workflow_version"] = json!("1".repeat(65))),
        ),
        (
            "workflow_version missing",
            with(&|e| drop(e.as_object_mut().map(|o| o.remove("workflow_version")))),
        ),
        (
            "workflow_version null",
            with(&|e| e["workflow_version"] = Value::Null),
        ),
        ("unknown role", with(&|e| e["roles"] = json!(["wizard"]))),
        (
            "a role twice",
            with(&|e| e["roles"] = json!(["tester", "tester"])),
        ),
        (
            "available not a bool",
            with(&|e| e["available"] = json!("yes")),
        ),
        ("not an object", json!(secret)),
    ];
    for (what, bad_entry) in bad {
        desktop(&h).catalog_reply(Some((
            200,
            json!({
                "pack_version": "tamma-elsa@1.0.0",
                "workflows": [entry("kept-a"), bad_entry, entry("kept-b")],
            }),
        )));
        let r = c.catalog().await;
        assert_eq!(r.status, StatusCode::OK, "{what}: {}", r.body);
        let ids: Vec<&str> = r.body["workflows"]
            .as_array()
            .expect("workflows")
            .iter()
            .filter_map(|w| w["id"].as_str())
            .collect();
        assert_eq!(ids, ["kept-a", "kept-b"], "{what}");
        assert_eq!(r.body["pack_version"], "tamma-elsa@1.0.0", "{what}");
        let raw = String::from_utf8_lossy(&r.raw);
        assert!(!raw.contains(secret), "{what}: {raw}");
    }
    // A field the gateway does not read is left behind, not refused.
    let mut extra = entry("kept-a");
    extra["held_by"] = json!(secret);
    desktop(&h).catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [extra]}),
    )));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["workflows"][0]["id"], "kept-a");
    assert!(!String::from_utf8_lossy(&r.raw).contains(secret));
    // Every entry left out: nothing listed, and no pack version named.
    desktop(&h).catalog_reply(Some((
        200,
        json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [with(&|e| e["title"] = json!(""))]}),
    )));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body, json!({"protocol_version": "v2", "workflows": []}));
}

/// The longest catalog a cell may send fits the read limit of a catalog
/// answer: 512 workflows, each with an id of 128, a title of 256 characters
/// that a .NET cell writes as `\uXXXX` pairs (12 bytes each), a version of
/// 64 and every role, indented. One byte over the limit is refused.
#[tokio::test]
async fn the_largest_cell_catalog_fits_the_read_limit() {
    use tamma_brain_protocol::Role;
    let h = Harness::new();
    let c = h.client("tenant-big", "seat-1").await;
    let roles: Vec<Value> = Role::ALL_CANONICAL
        .iter()
        .chain(&[Role::Planner, Role::Implementer, Role::Repairer])
        .map(|r| serde_json::to_value(r).expect("role"))
        .collect();
    assert_eq!(roles.len(), 18);
    let title = "\\ud83d\\ude00".repeat(256);
    let entries: Vec<String> = (0..MAX_CATALOG_WORKFLOWS)
        .map(|i| {
            let entry = json!({
                "id": format!("{i:0>128}"),
                "title": "TITLE",
                "workflow_version": "v".repeat(64),
                "delivers_changes": true,
                "roles": roles,
                "available": true,
            });
            serde_json::to_string_pretty(&entry)
                .expect("json")
                .replace("\"TITLE\"", &format!("\"{title}\""))
        })
        .collect();
    let body = format!(
        "{{\n  \"pack_version\": \"{}\",\n  \"workflows\": [\n{}\n  ]\n}}",
        "p".repeat(64),
        entries.join(",\n")
    );
    assert!(body.len() > 1024 * 1024, "{}", body.len());
    assert!(
        body.len() < MAX_CATALOG_RESPONSE_BYTES / 2,
        "{}",
        body.len()
    );
    desktop(&h).catalog_reply_text(Some((200, body.clone())));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.status);
    let listed = r.body["workflows"].as_array().expect("workflows");
    assert_eq!(listed.len(), MAX_CATALOG_WORKFLOWS);
    assert_eq!(
        listed[0]["title"].as_str().map(|t| t.chars().count()),
        Some(256)
    );

    // The same answer padded past the limit with whitespace (still JSON).
    let mut over = body;
    over.push_str(&" ".repeat(MAX_CATALOG_RESPONSE_BYTES + 1 - over.len()));
    desktop(&h).catalog_reply_text(Some((200, over)));
    let r = c.catalog().await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    assert_eq!(r.body["code"], "CELL.UPSTREAM_ERROR");
}

#[tokio::test]
async fn a_matching_etag_gets_304() {
    let h = Harness::new();
    let c = h.client("tenant-etag", "seat-1").await;
    desktop(&h).catalog_reply(Some((200, cell_catalog())));
    let first = c.catalog().await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let etag = header(&first, "etag").expect("etag").to_string();
    for sent in [
        etag.clone(),
        format!("\"other\", {etag}"),
        format!("W/{etag}"),
        "*".to_string(),
    ] {
        let r = c.catalog_with(&[("if-none-match", &sent)]).await;
        assert_eq!(r.status, StatusCode::NOT_MODIFIED, "{sent}");
        assert!(r.raw.is_empty(), "{sent}");
        assert_eq!(header(&r, "etag"), Some(etag.as_str()));
        assert_eq!(header(&r, "cache-control"), Some("private, no-cache"));
    }
    for sent in ["\"other\"", "\"x\", *"] {
        let r = c.catalog_with(&[("if-none-match", sent)]).await;
        assert_eq!(r.status, StatusCode::OK, "{sent}");
    }
    // Another answer, another tag.
    let mut changed = cell_catalog();
    changed["workflows"][1]["available"] = json!(true);
    desktop(&h).catalog_reply(Some((200, changed)));
    let r = c.catalog_with(&[("if-none-match", &etag)]).await;
    assert_eq!(r.status, StatusCode::OK);
    let new_etag = header(&r, "etag").expect("etag").to_string();
    assert_ne!(new_etag, etag);
    let r = c.catalog_with(&[("if-none-match", &new_etag)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
}

/// A tag is of a body, not of a seat: tenant A's tag sent by tenant B, whose
/// cell lists something else, gets B's own list.
#[tokio::test]
async fn another_tenants_etag_gets_the_callers_own_catalog() {
    let h = Harness::new();
    let a = h.client("tenant-a", "seat-1").await;
    let b = h.client("tenant-b", "seat-1").await;
    desktop(&h).catalog_reply_for("tenant-a", Some((200, cell_catalog())));
    desktop(&h).catalog_reply_for(
        "tenant-b",
        Some((
            200,
            json!({"pack_version": "tamma-elsa@1.0.0", "workflows": [entry("only-b")]}),
        )),
    );
    let ra = a.catalog().await;
    assert_eq!(ra.status, StatusCode::OK, "{}", ra.body);
    let etag_a = header(&ra, "etag").expect("etag").to_string();
    let rb = b.catalog_with(&[("if-none-match", &etag_a)]).await;
    assert_eq!(rb.status, StatusCode::OK, "{}", rb.body);
    assert_eq!(rb.body["workflows"][0]["id"], "only-b");
    assert_eq!(rb.body["workflows"].as_array().map(Vec::len), Some(1));
    assert_ne!(header(&rb, "etag"), Some(etag_a.as_str()));
    // A's tag still holds for A.
    let ra = a.catalog_with(&[("if-none-match", &etag_a)]).await;
    assert_eq!(ra.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn the_catalog_is_authenticated_and_negotiated_like_a_start() {
    let h = Harness::new();
    let path = WORKFLOW_CATALOG_PATH;
    let caps = (
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER,
        CAPABILITY_OPTIONAL_MAX_TURNS,
    );
    let c = h.client("tenant-auth", "seat-1").await;
    desktop(&h).catalog_reply(Some((200, cell_catalog())));

    // No bearer.
    let r = h.get(path).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    // No DPoP proof.
    let r = c.get_with(path, None, &[caps]).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    // A proof bound to another method or path.
    for (m, p) in [("POST", path), ("GET", "/v1/workflows/start")] {
        let r = c.get_with(path, Some(c.proof(m, p)), &[caps]).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{m} {p}: {}", r.body);
    }
    // The same proof twice.
    let proof = c.proof("GET", path);
    let r = c.get_with(path, Some(proof.clone()), &[caps]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = c.get_with(path, Some(proof), &[caps]).await;
    assert!(
        r.status == StatusCode::UNAUTHORIZED || r.status == StatusCode::FORBIDDEN,
        "{}: {}",
        r.status,
        r.body
    );
    // A device the seat never registered.
    let stranger = h.unregistered("tenant-auth", "seat-2", SeatTier::Pro, true);
    let r = stranger.catalog().await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.body);
    // A seat without Tamma AI.
    let off = h.unregistered("tenant-auth", "seat-3", SeatTier::Pro, false);
    let r = off.catalog().await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(r.body["code"], "ENTITLEMENT.TAMMA_AI_REQUIRED");
    // A client older than `optional_max_turns`, as a start refuses it.
    let r = c.get_with(path, Some(c.proof("GET", path)), &[]).await;
    assert_eq!(r.status, StatusCode::UPGRADE_REQUIRED, "{}", r.body);
    // An unknown protocol.
    let r = c
        .get_with(
            path,
            Some(c.proof("GET", path)),
            &[caps, ("x-tamma-protocol-version", "v9")],
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    // None of the refused requests reached the cell.
    assert_eq!(desktop(&h).hits_on(PATH_WORKFLOW_CATALOG).len(), 1);
}

#[tokio::test]
async fn the_catalog_is_rate_limited_like_a_start() {
    let h = Harness::with(Options {
        rate: RateConfig {
            burst: 3,
            per_second: 0.001,
        },
        ..Options::default()
    });
    // Registering takes one token.
    let c = h.client("tenant-rate", "seat-1").await;
    desktop(&h).catalog_reply(Some((200, cell_catalog())));
    let mut statuses = Vec::new();
    for _ in 0..4 {
        statuses.push(c.catalog().await.status);
    }
    assert!(statuses.contains(&StatusCode::OK), "{statuses:?}");
    assert_eq!(statuses.last(), Some(&StatusCode::TOO_MANY_REQUESTS));
}

#[tokio::test]
async fn delivers_changes_from_the_cell_reaches_the_start_answer() {
    let h = Harness::new();
    let c = h.client("tenant-dc", "seat-1").await;
    for (sent, want) in [
        (Some(true), Some(json!(true))),
        (Some(false), Some(json!(false))),
        (None, None),
    ] {
        desktop(&h).start_delivers_changes(sent);
        let r = c.start("single-issue-cycle").await;
        assert_eq!(r.status, StatusCode::OK, "{sent:?}: {}", r.body);
        assert_eq!(r.body.get("delivers_changes").cloned(), want, "{sent:?}");
    }
}

/// A replayed start (same `client_request_id`) answers from the cache:
/// `delivers_changes` as first sent, even after the cell says otherwise.
#[tokio::test]
async fn delivers_changes_survives_an_idempotent_start_replay() {
    let h = Harness::new();
    let c = h.client("tenant-replay", "seat-1").await;
    for (i, (sent, later)) in [
        (Some(true), Some(false)),
        (Some(false), Some(true)),
        (None, Some(true)),
    ]
    .into_iter()
    .enumerate()
    {
        let body = json!({
            "workflow_id": "single-issue-cycle",
            "issue": issue(),
            "client_request_id": format!("cid-replay-{i}"),
        });
        desktop(&h).start_delivers_changes(sent);
        let first = c.post("/v1/workflows/start", body.clone()).await;
        assert_eq!(first.status, StatusCode::OK, "{sent:?}: {}", first.body);
        desktop(&h).start_delivers_changes(later);
        let again = c.post("/v1/workflows/start", body).await;
        assert_eq!(again.status, StatusCode::OK, "{sent:?}: {}", again.body);
        assert_eq!(
            header(&again, tamma_brain_protocol::IDEMPOTENT_REPLAY_HEADER),
            Some("true"),
            "{sent:?}"
        );
        assert_eq!(again.raw, first.raw, "{sent:?}");
        assert_eq!(
            again.body.get("delivers_changes").cloned(),
            sent.map(Value::from),
            "{sent:?}"
        );
    }
}
