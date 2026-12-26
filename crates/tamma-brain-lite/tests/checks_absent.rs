//! Lite engine tests for `checks_absent` and `accepts_checks_absent`.

mod common;

use common::*;
use serde_json::{json, Value};

fn start_at_verify(s: &Seat<'_>) -> (Cursor, Value) {
    let start = s.start_v2("sample-main");
    assert_eq!(start.status, 200, "{}", start.body);
    assert!(
        start.body["directive"]
            .get("accepts_checks_absent")
            .is_none(),
        "non-verify stage omits accepts_checks_absent: {}",
        start.body
    );
    let mut cur = Cursor::from_start(&start);
    let (kind, r) = cur.step(s, receipt(&["plan"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(cur.stage, "build");
    assert!(
        r.body["decision"]["body"]
            .get("accepts_checks_absent")
            .is_none(),
        "non-verify stage omits accepts_checks_absent: {}",
        r.body
    );
    let (kind, r) = cur.step(s, receipt(&["patch"]));
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(cur.stage, "probe");
    (cur, r.body["decision"]["body"].to_value())
}

#[test]
fn lite_verify_announces_accepts_checks_absent_and_passes_when_lint_absent() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-lca", "seat-lca");
    assert_eq!(s.register().status, 201);

    let (mut cur, step) = start_at_verify(&s);
    assert_eq!(step["accepts_checks_absent"], json!(["lint"]), "{step}");

    let (kind, r) = cur.step(
        &s,
        json!({
            "status": "succeeded",
            "documents": [],
            "tests_passed": true,
            "checks_absent": ["lint", "lint"]
        }),
    );
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(cur.stage, "look", "{}", r.body);
    let brief = r.body["decision"]["body"]["compiled_brief"]
        .as_str()
        .unwrap_or_default();
    assert!(!brief.contains("lint passed"), "{brief}");
    assert!(
        brief.contains("This project has no lint command."),
        "{brief}"
    );
}

#[test]
fn lite_verify_rejects_contradiction_false_and_missing_tests() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-lcb", "seat-lcb");
    assert_eq!(s.register().status, 201);

    // lint_passed: true + lint in checks_absent -> contradiction, fails (routes back to build)
    let (mut cur, _) = start_at_verify(&s);
    let (kind, r) = cur.step(
        &s,
        json!({
            "status": "succeeded",
            "documents": [],
            "tests_passed": true,
            "lint_passed": true,
            "checks_absent": ["lint"]
        }),
    );
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(
        cur.stage, "build",
        "contradiction must not pass: {}",
        r.body
    );

    // lint_passed: false + lint in checks_absent -> fails (routes back to build)
    let (mut cur, _) = start_at_verify(&s);
    let (kind, r) = cur.step(
        &s,
        json!({
            "status": "succeeded",
            "documents": [],
            "tests_passed": true,
            "lint_passed": false,
            "checks_absent": ["lint"]
        }),
    );
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(
        cur.stage, "build",
        "lint_passed false must not pass: {}",
        r.body
    );

    // tests missing with everything else absent -> fails (routes back to build)
    let (mut cur, _) = start_at_verify(&s);
    let (kind, r) = cur.step(
        &s,
        json!({
            "status": "succeeded",
            "documents": [],
            "checks_absent": ["build", "lint", "typecheck"]
        }),
    );
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(
        cur.stage, "build",
        "missing tests must not pass: {}",
        r.body
    );
}

#[test]
fn lite_refuses_invalid_checks_absent_with_400_and_keeps_step_open() {
    let t = InProcess::new(Fixture::new(), 1);
    let s = Seat::new(&t, &t.fixture.keys, "tenant-lcc", "seat-lcc");
    assert_eq!(s.register().status, 201);

    let (mut cur, _) = start_at_verify(&s);
    let sixteen = Value::Array(vec![json!("lint"); 16]);
    let seventeen = Value::Array(vec![json!("lint"); 17]);
    for bad in [
        json!(["tests"]),
        json!(["test"]),
        json!(["lint", "tests"]),
        json!(["unknown"]),
        json!([""]),
        json!([null]),
        json!("lint"),
        json!({}),
        json!([1]),
        json!([{"lint": null}]),
        seventeen,
    ] {
        let receipt = json!({
            "status": "succeeded",
            "documents": [],
            "tests_passed": true,
            "checks_absent": bad
        });
        let r = s.next(&cur, receipt.clone());
        assert_eq!(r.status, 400, "next {bad}: {}", r.body);
        assert_eq!(
            r.body["message"], "bad request: invalid_checks_absent",
            "next {bad}: {}",
            r.body
        );

        let eval = s.post(
            "/v1/workflows/evaluate",
            json!({
                "run_token": cur.run_token,
                "kind": "gate",
                "autonomy": "guided",
                "receipt": receipt
            }),
        );
        assert_eq!(eval.status, 400, "eval {bad}: {}", eval.body);
        assert_eq!(
            eval.body["message"], "bad request: invalid_checks_absent",
            "eval {bad}: {}",
            eval.body
        );
    }

    // /evaluate scores and verdicts are unchanged by checks_absent.
    let base_eval = s.post(
        "/v1/workflows/evaluate",
        json!({
            "run_token": cur.run_token,
            "kind": "gate",
            "autonomy": "guided",
            "receipt": {
                "status": "succeeded",
                "documents": [],
                "tests_passed": true
            }
        }),
    );
    assert_eq!(base_eval.status, 200, "{}", base_eval.body);
    let absent_eval = s.post(
        "/v1/workflows/evaluate",
        json!({
            "run_token": cur.run_token,
            "kind": "gate",
            "autonomy": "guided",
            "receipt": {
                "status": "succeeded",
                "documents": [],
                "tests_passed": true,
                "checks_absent": ["lint"]
            }
        }),
    );
    assert_eq!(absent_eval.status, 200, "{}", absent_eval.body);
    assert_eq!(absent_eval.body, base_eval.body);

    // 16 entries and null pass on evaluate too.
    for ok_val in [Value::Null, sixteen.clone()] {
        let eval = s.post(
            "/v1/workflows/evaluate",
            json!({
                "run_token": cur.run_token,
                "kind": "gate",
                "autonomy": "guided",
                "receipt": {
                    "status": "succeeded",
                    "documents": [],
                    "tests_passed": true,
                    "checks_absent": ok_val
                }
            }),
        );
        assert_eq!(eval.status, 200, "{ok_val}: {}", eval.body);
    }

    // Step stayed open and still passes with 16 duplicate entries.
    let (kind, r) = cur.step(
        &s,
        json!({
            "status": "succeeded",
            "documents": [],
            "tests_passed": true,
            "checks_absent": sixteen
        }),
    );
    assert_eq!(kind, "execute", "{}", r.body);
    assert_eq!(cur.stage, "look", "{}", r.body);
}
