//! `GET /v1/lite/workflows/catalog`, and the index's per-workflow `enabled`
//! flag: a workflow turned off starts nowhere, is listed as unavailable, and
//! runs already started go on.

mod common;

use common::*;
use serde_json::{json, Value};
use tamma_brain_core::{flow_store::IndexedWorkflow, sample};
use tamma_brain_protocol::{LITE_START_PATH, LITE_WORKFLOW_CATALOG_PATH};

const MINUTE: u64 = 60_000;
const NOT_AVAILABLE: &str = "This workflow is not available right now.";

/// A made-up pack: the sample flows under `id`, plus one that delivers
/// nothing (`sample-check`) and one only a parent run starts
/// (`sample-part`).
fn pack(id: &str) -> (String, String) {
    let mut v: Value = serde_json::from_str(sample::V1_1_0).expect("json");
    v["pack_id"] = json!(id);
    let quick = v["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["workflow_id"] == "sample-quick")
        .expect("sample-quick")
        .clone();
    let mut check = quick;
    check["workflow_id"] = json!("sample-check");
    check["title"] = json!("Sample flow sample-check");
    let stages = check["stages"].as_array_mut().expect("stages");
    stages.truncate(2);
    stages[1]["on_pass"] = json!("complete");
    let mut part = check.clone();
    part["workflow_id"] = json!("sample-part");
    part["title"] = json!("Sample flow sample-part");
    part["child_only"] = json!(true);
    let all = v["workflows"].as_array_mut().expect("workflows");
    all.push(check);
    all.push(part);
    (format!("{id}@1.1.0"), v.to_string())
}

fn off(index: &mut tamma_brain_core::flow_store::FlowIndex, pack: &str, workflow: &str) {
    index
        .flows
        .get_mut(pack)
        .expect("pack")
        .workflows
        .insert(workflow.into(), IndexedWorkflow { enabled: false });
}

fn seat_on(f: Fixture) -> InProcess {
    let mut t = InProcess::new(f, 1);
    t.tick_ms = 0;
    t
}

fn demo() -> InProcess {
    let f = Fixture::new();
    let (tag, json) = pack("demo");
    f.publish(2, &[(&tag, json)]);
    seat_on(f)
}

fn header<'a>(r: &'a tamma_brain_lite::LiteResponse, name: &str) -> Option<&'a str> {
    r.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn ids(body: &Body) -> Vec<&str> {
    body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .map(|w| w["id"].as_str().expect("id"))
        .collect()
}

fn entry<'a>(body: &'a Body, id: &str) -> &'a Body {
    body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["id"] == id)
        .unwrap_or_else(|| panic!("{id} not listed: {body}"))
}

fn refused(r: &Resp) {
    assert_eq!(r.status, 409, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NOT_AVAILABLE", "{}", r.body);
    assert_eq!(r.body["message"], NOT_AVAILABLE, "{}", r.body);
}

#[test]
fn the_catalog_lists_what_a_start_would_pin_and_nothing_of_the_steps() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-c", "seat-1");
    assert_eq!(s.register().status, 201);
    let raw = t.send(s.catalog_request(Some("v2"), None));
    assert_eq!(raw.status, 200);
    let etag = header(&raw, "etag").expect("etag");
    let body = Body::from(serde_json::from_slice::<Value>(&raw.body).expect("json"));
    let sum = hex::encode(tamma_brain_core::util::sha256(&[&raw.body]));
    assert_eq!(etag, format!("\"{sum}\""), "strong, over the body");
    assert_eq!(header(&raw, "cache-control"), Some("private, no-cache"));

    assert_eq!(body["protocol_version"], "v2");
    assert_eq!(body["pack_version"], "demo@1.1.0");
    // Sorted; the child-only flow is left out.
    assert_eq!(ids(&body), ["sample-check", "sample-main", "sample-quick"]);
    let check = entry(&body, "sample-check");
    assert_eq!(
        check,
        &json!({
            "id": "sample-check",
            "title": "Sample flow sample-check",
            "workflow_version": "1.1.0",
            "tier": "lite",
            "delivers_changes": false,
            "roles": ["implementer", "tester"],
            "available": true,
        })
    );
    let main = entry(&body, "sample-main");
    assert_eq!(main["delivers_changes"], true);
    assert_eq!(
        main["roles"],
        json!(["planner", "implementer", "tester", "reviewer"])
    );
    // Nothing a flow is made of: only the outline keys.
    let keys = [
        "id",
        "title",
        "workflow_version",
        "tier",
        "delivers_changes",
        "roles",
        "available",
        "unavailable_reason",
    ];
    for w in body["workflows"].as_array().expect("workflows") {
        for k in w.as_object().expect("entry").keys() {
            assert!(keys.contains(&k.as_str()), "{k} in {w}");
        }
    }

    // A start says the same about delivery.
    let r = s.post(
        LITE_START_PATH,
        json!({"workflow_id": "sample-check", "issue": issue(), "protocol_version": "v2"}),
    );
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["delivers_changes"], false);
    assert_eq!(s.start_v2("sample-main").body["delivers_changes"], true);
}

#[test]
fn a_disabled_workflow_is_unavailable_and_others_and_running_runs_carry_on() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-d", "seat-1");
    assert_eq!(s.register().status, 201);
    let mut run = Cursor::from_start(&s.start_v2("sample-quick"));
    let earlier = json!({
        "workflow_id": "sample-quick",
        "issue": issue(),
        "protocol_version": "v2",
        "client_request_id": "before-the-flag",
    });
    let first = s.post("/v1/workflows/start", earlier.clone());
    assert_eq!(first.status, 200, "{}", first.body);

    let (tag, json) = pack("demo");
    t.fixture.publish_with(3, &[(&tag, json)], |i| {
        off(i, "demo", "sample-quick");
        // A workflow the pack does not have is ignored.
        off(i, "demo", "sample-nowhere");
    });
    t.advance(2 * MINUTE);

    refused(&s.start_v2("sample-quick"));
    refused(&s.post(
        LITE_START_PATH,
        json!({"workflow_id": "sample-quick", "issue": issue(), "protocol_version": "v2"}),
    ));
    // A start made before the flag still replays.
    let again = s.post("/v1/workflows/start", earlier);
    assert_eq!(again.status, 200, "{}", again.body);
    assert!(again.replay);
    assert_eq!(again.body["run_id"], first.body["run_id"]);
    // The others in the same pack start.
    let other = s.start_v2("sample-check");
    assert_eq!(other.status, 200, "{}", other.body);
    // The run that began before goes on.
    let (kind, r) = run.step(&s, receipt(&["patch"]));
    assert_eq!(kind, "execute", "{}", r.body);

    let c = s.catalog();
    assert_eq!(c.status, 200, "{}", c.body);
    let quick = entry(&c.body, "sample-quick");
    assert_eq!(quick["available"], false);
    assert_eq!(quick["unavailable_reason"], NOT_AVAILABLE);
    let check = entry(&c.body, "sample-check");
    assert_eq!(check["available"], true);
    assert!(check.get("unavailable_reason").is_none());
    assert_eq!(
        ids(&c.body),
        ["sample-check", "sample-main", "sample-quick"]
    );

    // Turned back on by a newer index.
    let (tag, json) = pack("demo");
    t.fixture.publish(4, &[(&tag, json)]);
    t.advance(2 * MINUTE);
    assert_eq!(s.start_v2("sample-quick").status, 200);
}

#[test]
fn the_flag_is_per_pack() {
    let f = Fixture::new();
    let (a, b) = (pack("alpha"), pack("beta"));
    let both = [(a.0.as_str(), a.1.clone()), (b.0.as_str(), b.1.clone())];
    // Off in beta: new runs of it pin alpha, which has it on.
    f.publish_with(2, &both, |i| off(i, "beta", "sample-quick"));
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-p", "seat-1");
    assert_eq!(s.register().status, 201);
    let r = s.start_v2("sample-quick");
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.body["pack_version"], "alpha@1.1.0");
    let c = s.catalog();
    assert_eq!(c.body["pack_version"], "alpha@1.1.0");
    assert_eq!(entry(&c.body, "sample-quick")["available"], true);

    // Off in alpha, the pack it pins: refused.
    t.fixture
        .publish_with(3, &both, |i| off(i, "alpha", "sample-quick"));
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-quick"));
    let c = s.catalog();
    assert_eq!(entry(&c.body, "sample-quick")["available"], false);
}

#[test]
fn a_v1_client_sees_no_v2_workflow() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-v", "seat-1");
    assert_eq!(s.register().status, 201);
    for protocol in [None, Some("v1")] {
        let r = to_resp(t.send(s.catalog_request(protocol, None)));
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.body["protocol_version"], "v1");
        assert_eq!(r.body["workflows"], json!([]));
        assert!(r.body.get("pack_version").is_none(), "{}", r.body);
    }
    let r = to_resp(t.send(s.catalog_request(Some("v9"), None)));
    assert_eq!(r.status, 400, "{}", r.body);
}

#[test]
fn a_matching_etag_gets_304() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-e", "seat-1");
    assert_eq!(s.register().status, 201);
    let first = t.send(s.catalog_request(Some("v2"), None));
    let etag = header(&first, "etag").expect("etag").to_string();

    for sent in [
        etag.clone(),
        format!("\"other\", {etag}"),
        format!("W/{etag}"),
    ] {
        let r = t.send(s.catalog_request(Some("v2"), Some(&sent)));
        assert_eq!(r.status, 304, "{sent}");
        assert!(r.body.is_empty());
        assert_eq!(header(&r, "etag"), Some(etag.as_str()));
        assert_eq!(header(&r, "cache-control"), Some("private, no-cache"));
    }
    let r = t.send(s.catalog_request(Some("v2"), Some("\"other\"")));
    assert_eq!(r.status, 200);
    // `*` matches only as the whole field; a comma inside a quoted tag is
    // part of that tag.
    let r = t.send(s.catalog_request(Some("v2"), Some("*")));
    assert_eq!(r.status, 304);
    for sent in ["\"a,*,b\"", "\"a,*\", \"b\"", "\"x\", *"] {
        let r = t.send(s.catalog_request(Some("v2"), Some(sent)));
        assert_eq!(r.status, 200, "{sent}");
    }
    let inner = etag.trim_matches('"');
    let r = t.send(s.catalog_request(Some("v2"), Some(&format!("\"a,{inner}\""))));
    assert_eq!(r.status, 200, "a tag holding the right one is another tag");

    // Another answer, another tag.
    let (tag, json) = pack("demo");
    t.fixture
        .publish_with(3, &[(&tag, json)], |i| off(i, "demo", "sample-main"));
    t.advance(2 * MINUTE);
    let r = t.send(s.catalog_request(Some("v2"), Some(&etag)));
    assert_eq!(r.status, 200);
    let new_etag = header(&r, "etag").expect("etag").to_string();
    assert_ne!(new_etag, etag);
    let body = Body::from(serde_json::from_slice::<Value>(&r.body).expect("json"));
    assert_eq!(entry(&body, "sample-main")["available"], false);
    let sum = hex::encode(tamma_brain_core::util::sha256(&[&r.body]));
    assert_eq!(new_etag, format!("\"{sum}\""));
    let r = t.send(s.catalog_request(Some("v2"), Some(&new_etag)));
    assert_eq!(r.status, 304);
}

#[test]
fn the_catalog_is_authenticated_like_a_start() {
    let t = demo();
    let k = &t.fixture.keys;
    let s = Seat::new(&t, k, "tenant-a", "seat-1");
    // No bearer.
    let mut req = s.catalog_request(Some("v2"), None);
    req.headers.retain(|(k, _)| k != "authorization");
    assert_eq!(t.send(req).status, 401);
    // A device the seat has not registered.
    assert_eq!(s.catalog().status, 401);
    assert_eq!(s.register().status, 201);
    assert_eq!(s.catalog().status, 200);
    // A proof for the start path does not open the catalog.
    let mut req = s.request(LITE_START_PATH, &json!({}));
    req.method = "GET".into();
    req.path = LITE_WORKFLOW_CATALOG_PATH.into();
    req.body.clear();
    assert_eq!(t.send(req).status, 401);
    // Nor a GET proof for another path.
    let mut req = s.catalog_request(Some("v2"), None);
    req.headers
        .retain(|(k, _)| k != tamma_brain_protocol::DPOP_HEADER);
    let proof = tamma_brain_core::auth::client::dpop_proof(
        &s.device,
        &s.device_id,
        "GET",
        LITE_START_PATH,
        &s.bearer,
        t.now(),
    );
    req.headers
        .push((tamma_brain_protocol::DPOP_HEADER.into(), proof));
    assert_eq!(t.send(req).status, 401);
    // Nor one made for POST.
    let mut req = s.catalog_request(Some("v2"), None);
    req.headers
        .retain(|(k, _)| k != tamma_brain_protocol::DPOP_HEADER);
    let proof = tamma_brain_core::auth::client::dpop_proof(
        &s.device,
        &s.device_id,
        "POST",
        LITE_WORKFLOW_CATALOG_PATH,
        &s.bearer,
        t.now(),
    );
    req.headers
        .push((tamma_brain_protocol::DPOP_HEADER.into(), proof));
    assert_eq!(t.send(req).status, 401);
    // A seat without Tamma AI.
    let off = Seat::with_tier(
        &t,
        k,
        "tenant-a",
        "seat-off",
        tamma_brain_protocol::SeatTier::Pro,
        false,
    );
    assert_eq!(t.send(off.catalog_request(Some("v2"), None)).status, 403);
    // A client that cannot read a turn without a limit must update.
    let mut req = s.catalog_request(Some("v2"), None);
    req.headers
        .retain(|(k, _)| k != tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER);
    let r = to_resp(t.send(req));
    assert_eq!(r.status, 426, "{}", r.body);
}

#[test]
fn only_get_serves_the_catalog() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-m", "seat-1");
    assert_eq!(s.register().status, 201);
    let r = s.post(LITE_WORKFLOW_CATALOG_PATH, json!({}));
    assert_eq!(r.status, 404, "{}", r.body);
    // And GET serves nothing else.
    let mut req = s.catalog_request(Some("v2"), None);
    req.path = LITE_START_PATH.into();
    assert_eq!(t.send(req).status, 404);
}

#[test]
fn without_an_index_the_catalog_asks_to_retry() {
    let f = Fixture::new();
    f.r2.lock()
        .expect("lock")
        .retain(|k, _| !k.ends_with("index.json"));
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-n", "seat-1");
    assert_eq!(s.register().status, 201);
    let r = s.catalog();
    assert_eq!(r.status, 503, "{}", r.body);
    assert!(r.body["retry_after_ms"].as_u64().is_some(), "{}", r.body);
}

/// A request as `s` sends it, declaring only `capabilities`.
fn with_capabilities(
    mut req: tamma_brain_lite::LiteRequest,
    capabilities: &str,
) -> tamma_brain_lite::LiteRequest {
    req.headers
        .retain(|(k, _)| k != tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER);
    req.headers.push((
        tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER.into(),
        capabilities.into(),
    ));
    req
}

/// A workflow the client lacks a capability for is left out, as one above
/// its protocol is: a start of it could never succeed. The same check
/// decides both.
#[test]
fn a_workflow_needing_a_capability_the_client_lacks_is_left_out() {
    let f = Fixture::new();
    let (tag, json) = pack("demo");
    let mut v: Value = serde_json::from_str(&json).expect("json");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        if w["workflow_id"] != "sample-main" {
            continue;
        }
        for st in w["stages"].as_array_mut().expect("stages") {
            if st["stage_id"] == "build" {
                st["reads_stages"] = json!(["outline"]);
            }
        }
    }
    f.publish(2, &[(&tag, v.to_string())]);
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-r", "seat-1");
    assert_eq!(s.register().status, 201);
    let old = tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS;

    let c = to_resp(t.send(with_capabilities(s.catalog_request(Some("v2"), None), old)));
    assert_eq!(c.status, 200, "{}", c.body);
    assert_eq!(ids(&c.body), ["sample-check", "sample-quick"]);
    let body = json!({"workflow_id": "sample-main", "issue": issue(), "protocol_version": "v2"});
    let r = to_resp(t.send(with_capabilities(s.request(LITE_START_PATH, &body), old)));
    assert_eq!(r.status, 426, "{}", r.body);

    // A client that declares it sees it, and starts it.
    let c = s.catalog();
    assert_eq!(
        ids(&c.body),
        ["sample-check", "sample-main", "sample-quick"]
    );
    assert_eq!(entry(&c.body, "sample-main")["available"], true);
    assert_eq!(s.start_v2("sample-main").status, 200);
}

/// A `holds.json` left in the store is ignored: what it names starts and
/// is listed as available, and the catalog's tag does not change. Only the
/// index's `enabled: false` turns a workflow off.
#[test]
fn a_stray_holds_document_is_ignored_and_only_the_flag_refuses() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-h", "seat-1");
    assert_eq!(s.register().status, 201);
    let first = t.send(s.catalog_request(Some("v2"), None));
    let etag = header(&first, "etag").expect("etag").to_string();

    t.fixture.put_stray_holds(&["sample-quick", "sample-main"]);
    t.advance(2 * MINUTE);
    let r = s.start_v2("sample-quick");
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(s.start_v2("sample-main").status, 200);
    let r = t.send(s.catalog_request(Some("v2"), Some(&etag)));
    assert_eq!(r.status, 304, "the stray file changes nothing");

    // The index's flag still refuses, with the holds file still there.
    let (tag, json) = pack("demo");
    t.fixture
        .publish_with(3, &[(&tag, json)], |i| off(i, "demo", "sample-quick"));
    t.advance(2 * MINUTE);
    refused(&s.start_v2("sample-quick"));
    let c = s.catalog();
    assert_eq!(c.status, 200, "{}", c.body);
    let quick = entry(&c.body, "sample-quick");
    assert_eq!(quick["available"], false);
    assert_eq!(quick["unavailable_reason"], NOT_AVAILABLE);
    assert!(!c.body.to_string().contains("being rewritten"));
    // What the stray file names but the index leaves on stays available.
    assert_eq!(entry(&c.body, "sample-main")["available"], true);
    assert_eq!(s.start_v2("sample-main").status, 200);
}

/// When new runs wait for a newer gateway, the catalog asks to retry and
/// names no pack.
#[test]
fn a_catalog_waiting_for_a_gateway_names_no_pack() {
    let f = Fixture::new();
    let (_, json) = pack("demo");
    let mut v: Value = serde_json::from_str(&json).expect("json");
    v["version"] = json!("2.0.0");
    for w in v["workflows"].as_array_mut().expect("workflows") {
        w["requires"] = json!({"engine": ">=3", "gateway": ">=0.2.0"});
    }
    f.publish(2, &[("demo@2.0.0", v.to_string())]);
    *f.engine_cap.lock().expect("lock") = Some(2);
    let t = seat_on(f);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-g", "seat-1");
    assert_eq!(s.register().status, 201);
    // A start says what it waits for.
    let r = s.start_v2("sample-main");
    assert_eq!(r.status, 503, "{}", r.body);
    assert_eq!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY", "{}", r.body);

    let raw = t.send(s.catalog_request(Some("v2"), None));
    let text = String::from_utf8_lossy(&raw.body).to_string();
    let r = to_resp(raw);
    assert_eq!(r.status, 503, "{}", r.body);
    assert!(r.body["retry_after_ms"].as_u64().is_some(), "{}", r.body);
    assert_ne!(r.body["code"], "WORKFLOW.NEEDS_GATEWAY", "{}", r.body);
    for word in ["demo", "2.0.0", "needs_gateway", "0.2.0"] {
        assert!(!text.contains(word), "{word} in {text}");
    }
}

/// The catalog and a start draw on the seat's one rate limit.
#[test]
fn the_catalog_counts_against_the_starts_rate_limit() {
    let f = Fixture::with(|v| {
        v.insert("RATE_BURST".into(), "4".into());
        v.insert("RATE_PER_SECOND".into(), "0.0001".into());
    });
    let (tag, json) = pack("demo");
    f.publish(2, &[(&tag, json)]);
    let t = seat_on(f);
    let limited = |r: &Resp| {
        assert_eq!(r.status, 429, "{}", r.body);
        assert_eq!(r.body["code"], "rate_limited", "{}", r.body);
    };

    // Catalog calls use it up: a start is refused.
    let a = Seat::new(&t, &t.fixture.keys, "tenant-l", "seat-a");
    assert_eq!(a.register().status, 201);
    for _ in 0..3 {
        assert_eq!(a.catalog().status, 200);
    }
    limited(&a.start_v2("sample-quick"));

    // Starts use it up: the catalog is refused.
    let b = Seat::new(&t, &t.fixture.keys, "tenant-l", "seat-b");
    assert_eq!(b.register().status, 201);
    for _ in 0..3 {
        assert_eq!(b.start_v2("sample-quick").status, 200);
    }
    limited(&b.catalog());
}

/// Lite starts nothing without a title, counts no such start, and takes no
/// issue without one to evaluate.
#[test]
fn an_issue_without_a_title_is_refused() {
    let t = demo();
    let s = Seat::new(&t, &t.fixture.keys, "tenant-c", "seat-1");
    assert_eq!(s.register().status, 201);
    let start = |issue: Option<Value>| {
        let mut body = json!({"workflow_id": "sample-quick", "protocol_version": "v2"});
        if let Some(issue) = issue {
            body["issue"] = issue;
        }
        s.post(LITE_START_PATH, body)
    };
    // Each form alone more often than the limit on starts (30).
    for issue in [
        None,
        Some(json!({"title": " "})),
        Some(json!({"title": "\u{200b}"})),
    ] {
        for n in 0..31 {
            let r = start(issue.clone());
            assert_eq!(r.status, 400, "{issue:?} {n}: {}", r.body);
        }
    }
    let r = start(Some(json!(["Fix the login"])));
    assert_eq!(r.status, 400, "{}", r.body);
    let r = start(Some(json!({"title": "Fix the login"})));
    assert_eq!(r.status, 200, "{}", r.body);
    for kind in ["ambiguity", "plan_critique", "gate"] {
        let r = s.post(
            "/v1/workflows/evaluate",
            json!({"run_token": r.body["run_token"], "kind": kind, "autonomy": "guided",
                   "issue": {}, "receipt": {"status": "succeeded"}}),
        );
        assert_eq!(r.status, 400, "{kind}: {}", r.body);
    }
}
