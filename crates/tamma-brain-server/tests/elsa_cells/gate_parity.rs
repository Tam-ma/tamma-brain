//! The gate parity check for Tamma engine 17-19 (#119): a Desktop that
//! knows none of the new capabilities gets, through this gateway, the very
//! answers today's gateway (origin/main 19102b7) gives it, for every step
//! it can be handed.
//!
//! Two clients: Tamma Desktop 0.1.69 and the Desktop of tamma-desktop main
//! (1d71ebe), each starting with its exact start capabilities (body and
//! header) and sending no capability header on next-step, respond and
//! resume. Every step of `gate_parity.steps.json` (origin/main's contract
//! fixture steps, and one step per example exact call: every `ExactCall`
//! variant) is handed to each by next-step, by resume, as a spawned child's
//! first step and after an answered wait.
//!
//! What each answer is: its status and its body, byte for byte, with what
//! differs from run to run named instead (see [`normalise`]): run tokens
//! (their claims, decoded, are kept instead), run ids, step ids, directive
//! hashes and the watermark the brief carries.
//!
//! CI's `gate-parity` job runs this file twice: on the base gateway
//! (19102b7, origin/main before #119) with `GATE_PARITY_WRITE=<path>`, which
//! writes that gateway's transcript, then on this one with
//! `GATE_PARITY_GOLDEN=<path>`, which must equal it, byte for byte. Without
//! either it is ignored: it needs the other gateway's transcript.

use std::collections::BTreeMap;

use super::*;

/// Tamma Desktop 0.1.69's start: body, then header (its client.rs).
const DESKTOP_0_1_69: (&[&str], &str) = (
    &[
        "file_issue",
        "optional_max_turns",
        "reads_stages",
        "for_each",
    ],
    "optional_max_turns,reads_stages,for_each",
);
/// tamma-desktop main 1d71ebe's start: body, then header.
const DESKTOP_MAIN: (&[&str], &str) = (
    &[
        "file_issue",
        "optional_max_turns",
        "reads_stages",
        "for_each",
        "calls_and_fill",
        "seats",
    ],
    "optional_max_turns,reads_stages,for_each,calls_and_fill,seats",
);

fn steps() -> Value {
    serde_json::from_str(include_str!("gate_parity.steps.json")).expect("steps")
}

/// Keys whose text values differ from run to run.
const VARYING: &[&str] = &[
    "run_id",
    "child_run_id",
    "step_id",
    "directive_hash",
    "request_id",
    "watermark_id",
];

/// What a run token says, field by field, for the fields today's gateway
/// and this one both have, the run's own ids named as in the bodies.
fn claims_of(t: &Topology, token: &str) -> Value {
    let c =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(token)
            .expect("a token this gateway sealed");
    json!({
        "tenant_id": c.tenant_id,
        "seat_id": c.seat_id,
        "device_id": c.device_id,
        "workflow_id": c.workflow_id,
        "workflow_version": c.workflow_version,
        "pack_version": c.pack_version,
        "stage_idx": c.stage_idx,
        "step_seq": c.step_seq,
        "retry_count": c.retry_count,
        "loop_count": c.loop_count,
        "total_steps": c.total_steps,
        "flags": c.flags,
        "parent": c.parent_run_id.is_some(),
        "depth": c.depth,
        "pending_children": c.pending_children.len(),
        "pending_child_instances": c.pending_child_instances,
        "run_started_ms": c.run_started_ms,
        "issued_at_ms": c.issued_at_ms,
        "expires_at_ms": c.expires_at_ms,
        "issue": format!("{:?}", c.issue),
        "pool": format!("{:?}", c.pool),
        "cell_id": c.cell_id,
        "cell": c.cell.as_ref().map(|k| json!([k.elsa_instance_id, k.bookmark_token, k.stage_id])),
        "pending_wait": c.pending_wait.is_some(),
        "user_decisions": c.user_decisions,
        "optional_max_turns": c.optional_max_turns,
        "protocol_v3": c.protocol_v3,
        "ran_stages": c.ran_stages,
        "tracks_ran": c.tracks_ran,
    })
}

/// The heading of the watermark a brief ends with (tamma-brain-core's
/// watermark.rs): from it to the end of the text is chosen per step.
const MARK_HEADING: &str = "## Working agreements";

/// Names for what varies, numbered in the order first seen.
#[derive(Default)]
struct Names(BTreeMap<String, String>);

impl Names {
    fn name(&mut self, kind: &str, value: &str) -> String {
        let n = self.0.len();
        self.0
            .entry(value.to_string())
            .or_insert_with(|| format!("<{kind} {n}>"))
            .clone()
    }
}

/// `raw` with every varying value replaced by its name, and each run token's
/// claims beside it. Replaced in the raw text, so the rest stays the bytes
/// the client got. The watermark a brief ends with (its "Working
/// agreements" block, chosen per step) is named too.
fn normalise(t: &Topology, names: &mut Names, raw: &[u8]) -> Value {
    let mut text = String::from_utf8(raw.to_vec()).expect("utf-8");
    let body: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    let mut found: Vec<(String, String)> = Vec::new();
    let mut claims = Vec::new();
    fn walk(v: &Value, found: &mut Vec<(String, String)>) {
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    if let Value::String(s) = v {
                        if k.ends_with("token") || k == "completion_proof" {
                            found.push(("token".into(), s.clone()));
                        } else if VARYING.contains(&k.as_str()) {
                            found.push((k.clone(), s.clone()));
                        } else if let Some(at) = s.find(MARK_HEADING) {
                            // The watermark: its lines are chosen per step.
                            found.push(("mark".into(), s[at..].to_string()));
                        }
                    }
                    walk(v, found);
                }
            }
            Value::Array(a) => a.iter().for_each(|v| walk(v, found)),
            _ => {}
        }
    }
    walk(&body, &mut found);
    for (kind, value) in &found {
        if value.is_empty() {
            continue;
        }
        if kind == "token" {
            claims.push(json!([names.name("token", value), claims_of(t, value)]));
        }
        // Watermarks may repeat by chance: one name for them all.
        let name = if kind == "mark" {
            "<mark>".to_string()
        } else {
            names.name(kind, value)
        };
        let quoted = serde_json::to_string(value).expect("text");
        let inner = &quoted[1..quoted.len() - 1];
        text = text.replace(inner, &name);
    }
    json!({"body": text, "claims": claims})
}

/// One client's run of every step, as a transcript.
async fn transcript(client: (&[&str], &str)) -> Value {
    let (body_caps, header) = client;
    let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
    let owner =
        t.h.client_on("tenant-parity", "seat-parity", CellPool::Desktop)
            .await;
    let start_header = [(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, header)];
    let start = |workflow: &'static str| {
        owner.post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": workflow, "issue": issue(), "protocol_version": "v2",
                   "capabilities": body_caps}),
            &start_header,
        )
    };
    let data = steps();
    let mut names = Names::default();
    let mut out = Vec::new();
    let mut record = |what: String, r: &Resp, names: &mut Names| {
        out.push(json!({"what": what, "status": r.status.as_u16(),
                        "answer": normalise(&t, names, &r.raw)}));
    };
    for case in data["steps"].as_array().expect("steps") {
        let name = case["name"].as_str().expect("name");
        let step = &case["step"];

        // Next-step, then a resume at it.
        let started = start("single-issue-cycle").await;
        record(format!("{name}: start"), &started, &mut names);
        let mut cur = Cursor::from_start(&started);
        let answer = cell_answer(&started.body, json!({"kind": "execute", "body": step}));
        t.desktop[0].fail_next_with_body(200, answer.clone());
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        record(format!("{name}: next-step"), &r, &mut names);
        if r.status != StatusCode::OK {
            continue;
        }
        cur.apply(&r);
        t.desktop[0].fail_next_with_body(200, answer);
        let r = owner
            .respond(json!({"run_token": cur.run_token, "resume_state": "suspended"}))
            .await;
        record(format!("{name}: resume"), &r, &mut names);

        // A spawned child's first step.
        let started = start("fanout-review").await;
        let cur = Cursor::from_start(&started);
        let mut child = step.clone();
        child["role"] = json!("reviewer");
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(
                &started.body,
                json!({"kind": "spawn_sub_workflows", "body": {
                    "stage_id": "fan", "await_all": true,
                    "children": [{
                        "elsa_instance_id": "elsa-child-parity",
                        "bookmark_token": "bm-child-parity",
                        "workflow_id": "panel-reviewer", "role": "reviewer",
                        "step": child,
                    }],
                }}),
            ),
        );
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        record(format!("{name}: spawn"), &r, &mut names);

        // After an answered wait.
        let started = start("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&started);
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(
                &started.body,
                json!({"kind": "await_human", "body": data["wait"]}),
            ),
        );
        let r = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
            .await;
        record(format!("{name}: wait"), &r, &mut names);
        if r.status != StatusCode::OK {
            continue;
        }
        cur.apply(&r);
        let mut answer = data["answer"].clone();
        answer["run_token"] = cur.run_token.clone();
        answer["client_request_id"] = json!(format!("answer-{name}"));
        t.desktop[0].fail_next_with_body(
            200,
            cell_answer(&started.body, json!({"kind": "execute", "body": step})),
        );
        let r = owner.respond(answer).await;
        record(format!("{name}: respond"), &r, &mut names);
    }
    Value::Array(out)
}

/// Both Desktops, on this gateway, against the base gateway's transcript.
#[tokio::test]
#[ignore = "CI's gate-parity job: needs GATE_PARITY_WRITE or GATE_PARITY_GOLDEN"]
async fn a_desktop_without_the_new_capabilities_gets_todays_answers() {
    let got = json!({
        "desktop_0_1_69": transcript(DESKTOP_0_1_69).await,
        "desktop_main": transcript(DESKTOP_MAIN).await,
    });
    let text = serde_json::to_string_pretty(&got).expect("json") + "\n";
    let write = std::env::var("GATE_PARITY_WRITE").ok();
    let golden = std::env::var("GATE_PARITY_GOLDEN").ok();
    assert!(
        write.is_some() || golden.is_some(),
        "set GATE_PARITY_WRITE or GATE_PARITY_GOLDEN"
    );
    if let Some(path) = write {
        std::fs::write(path, &text).expect("write");
    }
    let Some(path) = golden else { return };
    let want = std::fs::read_to_string(path).expect("the base gateway's transcript");
    if text != want {
        let got: Value = serde_json::from_str(&text).expect("json");
        let want: Value = serde_json::from_str(&want).expect("golden");
        for client in ["desktop_0_1_69", "desktop_main"] {
            let (g, w) = (&got[client], &want[client]);
            assert_eq!(
                g.as_array().map(Vec::len),
                w.as_array().map(Vec::len),
                "{client}"
            );
            for (g, w) in g
                .as_array()
                .into_iter()
                .flatten()
                .zip(w.as_array().into_iter().flatten())
            {
                assert_eq!(g, w, "{client}");
            }
        }
        panic!("the transcript differs from the base gateway's");
    }
}
