//! The flow runner against the Lite seat service in this process. The same
//! runs on the real Worker in workerd are in `scripts/test-flow-runner.sh`.

use std::{
    collections::HashMap,
    sync::{mpsc, Arc},
};

use serde_json::{json, Value};
use tamma_brain_core::{
    catalog::ENGINE_VERSION,
    now_ms,
    pack::{CompiledPack, REFERENCE_PACK_JSON},
};
use tamma_brain_flows::run::{
    gateway::{Gateway, Keys, Seat},
    replay::{compare, Recording},
    run,
    script::{Script, RECEIPTS_SCHEMA},
    stage_list, Control, Finished, Mode, Options, Stop, SCHEMA,
};
use tamma_brain_lite::{
    channel::channel_key, Front, LitePacks, LiteRequest, LiteSettings, MemSeatStorage, SeatService,
};

struct InProcess {
    front: Front,
    packs: LitePacks,
    service: SeatService<MemSeatStorage>,
}

impl InProcess {
    fn new(keys: &Keys, pack: &CompiledPack, text: &str) -> Self {
        let vars = keys.vars(None);
        let get = |k: &str| vars[k].as_str().map(String::from);
        let settings = LiteSettings::from_env(&get).expect("settings");
        let objects = keys.objects(&pack.version_tag, text).expect("objects");
        let r2: HashMap<String, Vec<u8>> = objects.into_iter().collect();
        let channel = &r2[&channel_key("lite").expect("key")];
        let read = |k: &str| r2.get(k).cloned();
        let packs = LitePacks::from_bytes(channel, "lite", &read, &settings, now_ms());
        Self {
            front: Front::new(&settings),
            packs: packs.expect("packs"),
            service: SeatService::new(Arc::new(MemSeatStorage::default()), &settings),
        }
    }
}

impl Gateway for InProcess {
    fn post(
        &self,
        path: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(u16, Value), String> {
        let req = LiteRequest {
            method: "POST".into(),
            path: path.into(),
            headers: headers.to_vec(),
            body: body.to_vec(),
        };
        let r = match self.front.seat_for(&req, now_ms()) {
            Ok(_) => self.service.handle(&self.packs, &req, now_ms()),
            Err(r) => r,
        };
        let v = serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
        Ok((r.status, v))
    }
}

struct Outcome {
    lines: Vec<Value>,
    end: Result<Finished, Stop>,
}

impl Outcome {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.lines.iter().filter(|l| l["type"] == kind).collect()
    }

    fn stages(&self) -> Vec<String> {
        let name = |l: &&Value| l["stage_id"].as_str().unwrap_or_default().to_string();
        self.of("stage.started").iter().map(name).collect()
    }

    fn jsonl(&self) -> String {
        self.lines.iter().map(|l| format!("{l}\n")).collect()
    }

    /// The root run's log, as `/v1/workflows/events` answers.
    fn gateway_log(&self) -> String {
        let root = &self.lines[0]["run_id"];
        let events = self.of("engine.event").into_iter();
        let events: Vec<_> = events
            .filter(|l| l["run_id"] == *root)
            .map(|l| &l["event"])
            .collect();
        json!({"protocol_version": "v2", "run_id": root, "events": events}).to_string()
    }
}

fn compile(text: &str) -> CompiledPack {
    CompiledPack::compile(text, &|_| None).expect("pack")
}

fn go(text: &str, flow: &str, mode: Mode, script: Script, control: Control) -> Outcome {
    go_for(text, flow, mode, script, control, 100)
}

fn go_for(
    text: &str,
    flow: &str,
    mode: Mode,
    script: Script,
    control: Control,
    max_steps: u32,
) -> Outcome {
    let pack = compile(text);
    let keys = Keys::generate();
    let gateway = InProcess::new(&keys, &pack, text);
    let mut seat = Seat::register(&gateway, &keys.seat).expect("seat");
    let mut lines = Vec::new();
    let options = Options {
        mode,
        pack: &pack,
        workflow: flow,
        issue: serde_json::from_value(json!({"title": "t", "summary": "s"})).expect("issue"),
        script,
        control,
        engine: ENGINE_VERSION,
        max_steps,
    };
    let end = run(options, &mut |p, b| seat.post(p, b), &mut |v| {
        lines.push(v.clone());
        Ok(())
    });
    Outcome { lines, end }
}

fn script(stages: Value, waits: Value) -> Script {
    let f = json!({"schema": RECEIPTS_SCHEMA, "stages": stages, "waits": waits});
    Script::parse(&f.to_string(), &compile(REFERENCE_PACK_JSON)).expect("script")
}

fn sandbox(flow: &str, stages: Value, waits: Value) -> Outcome {
    let s = script(stages, waits);
    go(
        REFERENCE_PACK_JSON,
        flow,
        Mode::Sandbox,
        s,
        Control::default(),
    )
}

fn dry(control: Control) -> Outcome {
    let s = Script::default();
    go(REFERENCE_PACK_JSON, "issue-to-pr", Mode::DryRun, s, control)
}

#[test]
fn a_dry_run_streams_the_whole_run_and_no_token() {
    let o = dry(Control::default());
    assert_eq!(o.end.as_ref().expect("end").outcome, "succeeded");
    assert_eq!(
        o.stages(),
        [
            "clarify",
            "plan",
            "implement",
            "verify",
            "review",
            "push",
            "open_pr"
        ]
    );
    for l in &o.lines {
        assert_eq!(l["schema"], SCHEMA);
        assert_eq!(l["flow_id"], "issue-to-pr");
        assert_eq!(l["flow_version"], "1.1.1");
        assert_eq!(l["engine"], ENGINE_VERSION);
    }
    assert_eq!(o.lines[0]["type"], "run.started");
    assert_eq!(o.lines[0]["mode"], "dry-run");
    let first = o.of("stage.started")[0];
    assert!(first["inputs"]["brief"].as_str().expect("brief").len() > 20);
    assert!(o.of("stage.finished").iter().all(|l| l["source"] == "stub"));
    // The gateway's events are passed on whole: no gap in their order.
    let seqs = o.of("engine.event").into_iter();
    let seqs: Vec<u64> = seqs.filter_map(|l| l["event"]["seq"].as_u64()).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());
    let last = o.lines.last().expect("last");
    assert_eq!(last["type"], "run.finished");
    assert_eq!(last["steps"], 7);
    let text = o.jsonl();
    for secret in ["run_token", "completion_proof", "authorization"] {
        assert!(!text.contains(secret), "{secret} in the output");
    }
}

/// Runs that between them take every outcome and every kind of wait.
fn varied() -> Vec<(&'static str, Value, Value)> {
    vec![
        (
            "repair loop, then approval denied",
            json!({"verify": [{"outcome": "fail"}], "push": [{"outcome": "needs_approval"}]}),
            json!({"push": [{"choice": "deny"}]}),
        ),
        (
            "approved, then denied everywhere",
            json!({
                "push": [{"outcome": "needs_approval"}],
                "open_pr": [{"outcome": "denied"}],
                "merge_local": [{"outcome": "denied"}]
            }),
            json!({"push": [{"choice": "approve"}]}),
        ),
        (
            "review revised, then unknown and approved",
            json!({"review": [{"outcome": "revise"}, {"outcome": "review_approval_unknown"}]}),
            json!({"review": [{"choice": "approve"}]}),
        ),
        (
            "review unknown, changes requested",
            json!({"review": [{"outcome": "review_approval_unknown"}]}),
            json!({"review": [{"choice": "request_changes"}]}),
        ),
        (
            "blocked, resumed",
            json!({"plan": [{"outcome": "blocked"}]}),
            json!({"plan": [{"choice": "resume"}]}),
        ),
        (
            "blocked, aborted",
            json!({"plan": [{"outcome": "blocked"}]}),
            json!({"plan": [{"choice": "abort"}]}),
        ),
        (
            "done checks failed at delivery",
            json!({"push": [{"outcome": "checks_failed"}]}),
            json!({}),
        ),
        (
            "cancelled",
            json!({"implement": [{"outcome": "cancel"}]}),
            json!({}),
        ),
    ]
}

#[test]
fn a_replay_of_a_run_goes_the_same_way() {
    for (name, stages, waits) in varied() {
        let first = sandbox("issue-to-pr", stages, waits);
        let first_end = first.end.as_ref().expect("end");
        let unused = &first.lines.last().expect("last")["unused_receipts"];
        assert_eq!(*unused, json!([]), "{name}");
        // From this runner's own output, and from the gateway's log alone.
        for text in [first.jsonl(), first.gateway_log()] {
            let rec = Recording::parse(&text).expect("recording");
            assert_eq!(rec.pack_version.as_deref(), Some("reference@1.1.1"));
            let s = rec.script(&compile(REFERENCE_PACK_JSON));
            let pack = REFERENCE_PACK_JSON;
            let again = go(pack, "issue-to-pr", Mode::Replay, s, Control::default());
            let end = again.end.expect("end");
            assert_eq!(compare(&rec.runs, &end.runs), [], "{name}");
            assert_eq!(end.outcome, first_end.outcome, "{name}");
        }
    }
}

#[test]
fn a_replay_on_an_edited_flow_reports_where_it_differs() {
    let first = sandbox(
        "issue-to-pr",
        json!({"verify": [{"outcome": "fail"}]}),
        json!({}),
    );
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    let stages = v["workflows"][0]["stages"].as_array_mut().expect("stages");
    let verify = stages.iter_mut().find(|s| s["stage_id"] == "verify");
    verify.expect("verify")["on_fail"] = json!({"goto": "implement"});
    stages.retain(|s| s["stage_id"] != "repair");
    let edited = v.to_string();
    for text in [first.jsonl(), first.gateway_log()] {
        let rec = Recording::parse(&text).expect("recording");
        let s = rec.script(&compile(REFERENCE_PACK_JSON));
        let again = go(&edited, "issue-to-pr", Mode::Replay, s, Control::default());
        let d = compare(&rec.runs, &again.end.expect("end").runs);
        let said: Vec<_> = d
            .iter()
            .map(|x| (x.only_in, x.event["to_stage"].as_str().unwrap_or_default()))
            .collect();
        assert_eq!(
            said,
            [
                ("recorded", "repair"),
                ("recorded", "verify"),
                ("replayed", "implement"),
                ("replayed", "verify")
            ]
        );
    }
}

fn control(breaks: &str, step: bool, lines: &[&str]) -> Control {
    let (tx, rx) = mpsc::channel();
    for l in lines {
        tx.send(l.to_string()).expect("send");
    }
    Control {
        breakpoints: stage_list(breaks),
        step,
        input: Some(rx),
    }
}

#[test]
fn a_paused_run_shows_the_inputs_and_waits_for_its_orders() {
    let (tx, rx) = mpsc::channel();
    let c = Control {
        breakpoints: stage_list("plan,issue-to-pr/push"),
        step: false,
        input: Some(rx),
    };
    let pack = compile(REFERENCE_PACK_JSON);
    let keys = Keys::generate();
    let gateway = InProcess::new(&keys, &pack, REFERENCE_PACK_JSON);
    let mut seat = Seat::register(&gateway, &keys.seat).expect("seat");
    let mut seen = Vec::new();
    let mut before = Value::Null;
    // The orders sent at each pause.
    let mut orders = [
        &["nonsense", "step"][..],
        &["breakpoints review", "resume"],
        &["resume"],
    ]
    .into_iter();
    let mut rejected = 0;
    let options = Options {
        mode: Mode::DryRun,
        pack: &pack,
        workflow: "issue-to-pr",
        issue: serde_json::from_value(json!({"title": "t", "summary": "s"})).expect("issue"),
        script: Script::default(),
        control: c,
        engine: ENGINE_VERSION,
        max_steps: 100,
    };
    let end = run(options, &mut |p, b| seat.post(p, b), &mut |v| {
        if v["type"] == "stage.paused" {
            assert_eq!(before["type"], "stage.started");
            assert!(before["inputs"].is_object());
            let name = v["stage_id"].as_str().unwrap_or_default();
            seen.push(format!(
                "{name} {}",
                v["reason"].as_str().unwrap_or_default()
            ));
            for order in orders.next().expect("orders") {
                tx.send(order.to_string()).expect("send");
            }
        }
        rejected += usize::from(v["type"] == "control.rejected");
        before = v.clone();
        Ok(())
    });
    assert!(end.is_ok());
    assert_eq!(rejected, 1);
    // `push` is no longer a breakpoint once the list was replaced.
    assert_eq!(
        seen,
        ["plan breakpoint", "implement step", "review breakpoint"]
    );
}

#[test]
fn abort_or_a_closed_input_cancels_the_run() {
    for lines in [&["abort"][..], &[]] {
        let o = dry(control("", true, lines));
        assert_eq!(o.end.expect_err("stopped"), Stop::Aborted);
        let last = o.lines.last().expect("last");
        assert_eq!(last["type"], "run.finished");
        assert_eq!(last["outcome"], "halted");
        assert_eq!(last["reason_code"], "cancelled");
    }
}

#[test]
fn a_run_that_does_not_end_is_stopped() {
    let always: Vec<Value> = (0..50).map(|_| json!({"outcome": "fail"})).collect();
    let s = script(json!({"plan": always}), json!({}));
    let o = go_for(
        REFERENCE_PACK_JSON,
        "issue-to-pr",
        Mode::Sandbox,
        s,
        Control::default(),
        10,
    );
    let Err(Stop::Failed { code, .. }) = o.end else {
        panic!("not stopped");
    };
    assert_eq!(code, "RUNNER.MAX_STEPS");
    let last = o.lines.last().expect("last");
    assert_eq!(last["reason_code"], "cancelled");
}

/// `parent` plans, then runs `child` twice.
fn fan_out_pack() -> String {
    let mut v: Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
    let mut child = v["workflows"][1].clone();
    child["workflow_id"] = "child".into();
    child["child_only"] = true.into();
    let mut parent = v["workflows"][1].clone();
    parent["workflow_id"] = "parent".into();
    let mut plan = v["workflows"][0]["stages"][1].clone();
    plan["on_pass"] = json!({"goto": "fan"});
    let spawn =
        |label: &str| json!({"workflow_id": "child", "role": "implementer", "label": label});
    parent["stages"] = json!([plan, {
        "stage_id": "fan", "title": "Split", "role": "orchestrator", "tier": "fast",
        "kind": "fanout", "max_retries": 0, "on_pass": "complete", "on_fail": {"goto": "plan"},
        "spawn": [spawn("one"), spawn("two")]
    }]);
    parent["entry"] = "plan".into();
    v["workflows"] = json!([parent, child]);
    v.to_string()
}

#[test]
fn children_run_as_their_own_flows_and_replay_with_the_parent() {
    let text = fan_out_pack();
    let f = json!({
        "schema": RECEIPTS_SCHEMA,
        // The first child is cancelled, so the parent plans and splits again.
        "stages": {"child/fix": [{"outcome": "cancel"}]}
    });
    let s = Script::parse(&f.to_string(), &compile(&text)).expect("script");
    let o = go(&text, "parent", Mode::Sandbox, s, Control::default());
    let end = o.end.as_ref().expect("end");
    assert_eq!(end.outcome, "succeeded");
    assert_eq!(end.runs.len(), 5, "the parent and two children, twice");
    let fans: Vec<_> = o
        .of("stage.finished")
        .into_iter()
        .filter(|l| l["stage_id"] == "fan")
        .collect();
    let results: Vec<_> = fans.iter().map(|l| l["outcome"].clone()).collect();
    assert_eq!(results, ["fail", "pass"]);
    assert_eq!(fans[0]["children"][0]["outcome"], "halted");
    let child = o.lines.iter().find(|l| l["flow_id"] == "child");
    assert_eq!(child.expect("child")["parent_run_id"], o.lines[0]["run_id"]);
    assert!(!o.jsonl().contains("completion_proof"));

    let rec = Recording::parse(&o.jsonl()).expect("recording");
    let s = rec.script(&compile(&text));
    let again = go(&text, "parent", Mode::Replay, s, Control::default());
    let end = again.end.expect("end");
    assert_eq!(compare(&rec.runs, &end.runs), []);

    // Aborting while a child runs cancels the whole run.
    let o = go(
        &text,
        "parent",
        Mode::DryRun,
        Script::default(),
        control("child/fix", false, &[]),
    );
    assert_eq!(o.end.expect_err("stopped"), Stop::Aborted);
    let last = o.lines.last().expect("last");
    assert_eq!(last["flow_id"], "parent");
    assert_eq!(last["reason_code"], "cancelled");
}
