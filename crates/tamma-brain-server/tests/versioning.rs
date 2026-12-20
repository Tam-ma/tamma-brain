//! Pack versioning: pin-on-start, drain, canary, rollback, retire and
//! validation-before-swap — exercised through the admin API.

mod common;

use axum::http::{Method, StatusCode};
use common::*;
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};
use tamma_brain_core::pack::{sign_bundle, REFERENCE_PACK_1_0_JSON, REFERENCE_PACK_JSON};

/// Reference pack re-versioned; `issue-to-pr` gets workflow version `wf_version`
/// and a recognisable change to its first stage title.
fn pack_json(version: &str, wf_version: &str) -> Vec<u8> {
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    v["version"] = version.into();
    v["workflows"][0]["version"] = wf_version.into();
    v["workflows"][0]["stages"][0]["title"] = format!("Clarify the request ({wf_version})").into();
    serde_json::to_vec_pretty(&v).expect("json")
}

fn bundle(signer: &SigningKey, pack: Vec<u8>) -> Value {
    let b = sign_bundle(signer, "pack.json", &[("pack.json".into(), pack)]).expect("bundle");
    serde_json::to_value(b).expect("json")
}

async fn publish(h: &Harness, body: Value) -> Resp {
    h.admin(Method::POST, "/v1/admin/packs/publish", Some(body))
        .await
}

fn state_of(list: &Value, version: &str) -> String {
    list["packs"]
        .as_array()
        .expect("packs")
        .iter()
        .find(|p| p["pack_version"] == version)
        .map(|p| p["state"].as_str().expect("state").to_string())
        .unwrap_or_default()
}

#[tokio::test]
async fn in_flight_v1_completes_after_v2_publish_and_new_runs_get_v2() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;

    // (a) Start v2 run on active 1.1.1 and take a step.
    let s1 = c.start_v2("issue-to-pr").await;
    assert_eq!(s1.body["pack_version"], "reference@1.1.1");
    let mut v1 = Cursor::from_start(&s1);
    v1.step(&c, receipt(&["plan"])).await;

    // Publish v2 as active.
    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, pack_json("2.0.0", "2.0.0"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(state_of(&r.body, "reference@2.0.0"), "active");
    assert_eq!(state_of(&r.body, "reference@1.1.1"), "draining");
    assert_eq!(state_of(&r.body, "reference@1.0.0"), "draining");

    // (b) New v2 runs get v2.
    let s2 = c.start_v2("issue-to-pr").await;
    assert_eq!(s2.body["pack_version"], "reference@2.0.0");
    assert_eq!(s2.body["workflow_version"], "2.0.0");
    assert!(s2.body["directive"]["compiled_brief"]
        .as_str()
        .expect("brief")
        .contains("(2.0.0)"));

    // The 1.1.1 run keeps going on its pinned (draining) version to completion.
    for (rec, stage) in [
        (receipt(&["plan"]), "implement"),
        (receipt(&["patch"]), "verify"),
        (receipt(&["test_report"]), "review"),
        (receipt(&["review"]), "push"),
        (action_receipt("push", "done"), "open_pr"),
    ] {
        let (k, r) = v1.step(&c, rec).await;
        assert_eq!(k, "execute");
        assert_eq!(r.body["decision"]["body"]["stage_id"], stage);
        assert_eq!(
            r.body["decision"]["body"]["pack_version"],
            "reference@1.1.1"
        );
        assert_eq!(r.body["decision"]["body"]["workflow_version"], "1.1.1");
    }
    let (k, r) = v1
        .step(&c, action_receipt("open_pull_request", "done"))
        .await;
    assert_eq!(k, "complete");
    assert_eq!(r.body["decision"]["body"]["outcome"], "succeeded");
}

#[tokio::test]
async fn a_rollback_is_a_new_version_and_retire_rejects_stale_tokens() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s1 = c.start_v2("issue-to-pr").await;
    let v1 = Cursor::from_start(&s1);

    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, pack_json("2.0.0", "2.0.0"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let s2 = c.start_v2("issue-to-pr").await;
    let mut v2 = Cursor::from_start(&s2);

    // (c) Owner rule: activating an older version is refused; a rollback is
    // published as a new version.
    let r = h
        .admin(
            Method::POST,
            "/v1/admin/packs/activate",
            Some(json!({"pack_version": "reference@1.1.1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert!(r.body["message"]
        .as_str()
        .expect("msg")
        .contains("new version"));
    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, pack_json("2.0.1", "2.0.1"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(state_of(&r.body, "reference@2.0.1"), "active");
    assert_eq!(state_of(&r.body, "reference@2.0.0"), "draining");
    assert_eq!(
        c.start_v2("issue-to-pr").await.body["pack_version"],
        "reference@2.0.1"
    );
    // The 2.0.0 run finishes on 2.0.0.
    let (k, r) = v2.step(&c, receipt(&["plan"])).await;
    assert_eq!(k, "execute");
    assert_eq!(
        r.body["decision"]["body"]["pack_version"],
        "reference@2.0.0"
    );

    // Active versions cannot be retired.
    let r = h
        .admin(
            Method::POST,
            "/v1/admin/packs/retire",
            Some(json!({"pack_version": "reference@2.0.1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // (d) Retire 1.1.1 → the stale 1.1.1 token is rejected.
    let r = h
        .admin(
            Method::POST,
            "/v1/admin/packs/retire",
            Some(json!({"pack_version": "reference@1.1.1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(state_of(&r.body, "reference@1.1.1"), "retired");
    let r = c
        .next(&v1.run_token, v1.step_seq, &v1.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::GONE);
    assert_eq!(r.body["code"], "WORKFLOW.VERSION_RETIRED");
    // Retired versions cannot be revived.
    let r = h
        .admin(
            Method::POST,
            "/v1/admin/packs/activate",
            Some(json!({"pack_version": "reference@1.1.1"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn canary_is_tenant_scoped() {
    let h = Harness::new();
    let r = publish(
        &h,
        json!({
            "bundle": bundle(&h.pack_signer, pack_json("3.0.0-rc1", "3.0.0")),
            "keep_canary": true,
            "canary_tenants": ["tenant-canary"]
        }),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(state_of(&r.body, "reference@3.0.0-rc1"), "canary");
    assert_eq!(state_of(&r.body, "reference@1.1.1"), "active");
    let canary = h.client("tenant-canary", "seat-1").await;
    let normal = h.client("tenant-a", "seat-1").await;
    assert_eq!(
        canary.start_v2("issue-to-pr").await.body["pack_version"],
        "reference@3.0.0-rc1"
    );
    assert_eq!(
        normal.start_v2("issue-to-pr").await.body["pack_version"],
        "reference@1.1.1"
    );
}

#[tokio::test]
async fn invalid_or_tampered_packs_never_affect_live_traffic() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start_v2("issue-to-pr").await;
    let mut live = Cursor::from_start(&s);
    let before = h.admin(Method::GET, "/v1/admin/packs", None).await.body;

    // Signed by an untrusted key.
    let rogue = SigningKey::generate(&mut rand::rngs::OsRng);
    let r = publish(
        &h,
        json!({"bundle": bundle(&rogue, pack_json("2.0.0", "2.0.0"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.body);

    // File tampered after signing.
    let mut b = bundle(&h.pack_signer, pack_json("2.0.0", "2.0.0"));
    let evil = pack_json("2.0.0", "2.0.0-evil");
    b["files"]["pack.json"] = json!(tamma_brain_core::util::b64e(&evil));
    let r = publish(&h, json!({"bundle": b})).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body["message"]
        .as_str()
        .expect("msg")
        .contains("digest mismatch"));

    // Extra unlisted file smuggled into the bundle.
    let mut b = bundle(&h.pack_signer, pack_json("2.0.0", "2.0.0"));
    b["files"]["extra.md"] = json!(tamma_brain_core::util::b64e(b"surprise"));
    assert_eq!(
        publish(&h, json!({"bundle": b})).await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );

    // Properly signed but broken graph (missing stage target).
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    v["version"] = "2.0.0".into();
    v["workflows"][0]["stages"][0]["on_pass"] = json!({"goto": "nowhere"});
    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, serde_json::to_vec(&v).expect("json"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(r.body["message"]
        .as_str()
        .expect("msg")
        .contains("unknown stage"));

    // Properly signed but invalid child workflow reference (fan-out lives in 1.0.0).
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_1_0_JSON).expect("json");
    v["version"] = "2.0.0".into();
    let wfs = v["workflows"].as_array_mut().expect("arr");
    let pf = wfs
        .iter_mut()
        .find(|w| w["workflow_id"] == "parallel-feature")
        .expect("wf");
    pf["stages"][1]["spawn"][0]["workflow_id"] = "ghost".into();
    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, serde_json::to_vec(&v).expect("json"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);

    // Re-publishing an existing immutable version.
    let r = publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, pack_json("1.0.0", "1.0.0"))}),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // Registry unchanged; the live run continues normally.
    let after = h.admin(Method::GET, "/v1/admin/packs", None).await.body;
    assert_eq!(before, after);
    let (k, r) = live.step(&c, receipt(&["plan"])).await;
    assert_eq!(k, "execute");
    assert_eq!(
        r.body["decision"]["body"]["pack_version"],
        "reference@1.1.1"
    );
    assert_eq!(
        c.start_v2("issue-to-pr").await.body["pack_version"],
        "reference@1.1.1"
    );
}

#[tokio::test]
async fn children_are_pinned_to_the_parent_pack() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    // Fan-out flows are not in Lite (1.1.0); a v1 client runs them on 1.0.0.
    let s = c.start("parallel-feature").await;
    assert_eq!(s.body["pack_version"], "reference@1.0.0");
    let mut parent = Cursor::from_start(&s);
    let (k, r) = parent.step(&c, receipt(&["plan"])).await;
    assert_eq!(k, "spawn_sub_workflows");
    let child = r.body["decision"]["body"]["children"][0].clone();

    // v2 published mid-run: the already-spawned child stays on 1.0.0.
    publish(
        &h,
        json!({"bundle": bundle(&h.pack_signer, pack_json("2.0.0", "2.0.0"))}),
    )
    .await;
    let mut cc = Cursor {
        run_token: child["child_run_token"].clone(),
        step_seq: child["directive"]["step_seq"].as_u64().expect("seq"),
        stage: child["directive"]["stage_id"]
            .as_str()
            .expect("stage")
            .into(),
    };
    let (_, r) = cc.step(&c, receipt(&["patch"])).await;
    assert_eq!(
        r.body["decision"]["body"]["pack_version"],
        "reference@1.0.0"
    );
}

#[tokio::test]
async fn v1_client_is_pinned_to_1_0_0_and_completes() {
    let h = Harness::new();
    let c = h.client("tenant-a", "seat-1").await;
    let s = c.start("issue-to-pr").await;
    assert_eq!(s.status, StatusCode::OK, "{}", s.body);
    assert_eq!(s.body["protocol_version"], "v1");
    assert_eq!(s.body["pack_version"], "reference@1.0.0");
    let mut run = Cursor::from_start(&s);
    for kinds in [["plan"], ["plan"], ["patch"], ["test_report"]] {
        let (k, _) = run.step(&c, receipt(&kinds)).await;
        assert_eq!(k, "execute");
    }
    let (k, r) = run.step(&c, receipt(&["review"])).await;
    assert_eq!(k, "complete", "{}", r.body);
    // v1 summaries carry no v2-only outcome.
    assert!(r.body["decision"]["body"].get("outcome").is_none());

    // bugfix-fast is in both packs; a v1 client gets the 1.0.0 copy.
    let r = c.start("bugfix-fast").await;
    assert_eq!(r.body["pack_version"], "reference@1.0.0", "{}", r.body);
}
