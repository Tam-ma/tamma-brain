//! The flow runner against the Lite seat service in this process. The same
//! runs on the real Worker in workerd are in `scripts/test-flow-runner.sh`,
//! which also runs [`a_workflow_turned_off_in_the_index_starts_nowhere_on_workerd`].

use std::{
    collections::BTreeMap,
    sync::{mpsc, Arc},
};
use tamma_brain_core::sample;

use serde_json::{json, Value};
use tamma_brain_core::{catalog::ENGINE_VERSION, now_ms, pack::CompiledPack};
use tamma_brain_flows::run::{
    gateway::{wrangler_command, Gateway, Keys, Seat, Workerd},
    replay::{compare, Recording},
    run,
    script::{Script, RECEIPTS_SCHEMA},
    stage_list, Control, Finished, Mode, Options, Stop, SCHEMA,
};
use tamma_brain_lite::{
    packs::{now_or_never, Need},
    Front, LiteRequest, LiteSettings, MemSeatStorage, PackCache, SeatService,
};
use tamma_brain_protocol::{
    CAPABILITY_OPTIONAL_MAX_TURNS, CLIENT_CAPABILITIES_HEADER, LITE_WORKFLOW_CATALOG_PATH,
    PROTOCOL_VERSION_HEADER,
};

struct InProcess {
    front: Front,
    settings: LiteSettings,
    store: BTreeMap<String, Vec<u8>>,
    packs: PackCache,
    service: SeatService<MemSeatStorage>,
}

impl InProcess {
    fn new(keys: &Keys, pack: &CompiledPack, text: &str) -> Self {
        Self::with(&keys.vars(None), keys.objects(&pack.version_tag, text))
    }

    fn with(vars: &Value, objects: Vec<(String, Vec<u8>)>) -> Self {
        let get = |k: &str| vars[k].as_str().map(String::from);
        let settings = LiteSettings::from_env(&get).expect("settings");
        Self {
            front: Front::new(&settings),
            store: objects.into_iter().collect(),
            packs: PackCache::default(),
            service: SeatService::new(Arc::new(MemSeatStorage::default()), &settings),
            settings,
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
        self.send(LiteRequest {
            method: "POST".into(),
            path: path.into(),
            headers: headers.to_vec(),
            body: body.to_vec(),
        })
    }

    fn get(&self, path: &str, headers: &[(String, String)]) -> Result<(u16, Value), String> {
        self.send(LiteRequest {
            method: "GET".into(),
            path: path.into(),
            headers: headers.to_vec(),
            body: Vec::new(),
        })
    }
}

impl InProcess {
    fn send(&self, req: LiteRequest) -> Result<(u16, Value), String> {
        let r = match self.front.seat_for(&req, now_ms()) {
            Ok(_) => {
                let need = Need::of(&req, &self.settings, self.service.storage().as_ref());
                let seen = self.service.storage().as_ref();
                let log = |l: &str| eprintln!("{l}");
                let packs =
                    self.packs
                        .get(&self.store, &self.settings, seen, &need, now_ms(), &log);
                let packs = now_or_never(packs).expect("in memory");
                self.service.handle(&packs.expect("packs"), &req, now_ms())
            }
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
    Script::parse(&f.to_string(), &compile(sample::LATEST)).expect("script")
}

fn sandbox(flow: &str, stages: Value, waits: Value) -> Outcome {
    let s = script(stages, waits);
    go(sample::LATEST, flow, Mode::Sandbox, s, Control::default())
}

fn dry(control: Control) -> Outcome {
    let s = Script::default();
    go(sample::LATEST, "sample-main", Mode::DryRun, s, control)
}

#[test]
fn a_dry_run_streams_the_whole_run_and_no_token() {
    let o = dry(Control::default());
    assert_eq!(o.end.as_ref().expect("end").outcome, "succeeded");
    assert_eq!(
        o.stages(),
        ["outline", "build", "probe", "look", "send", "propose"]
    );
    for l in &o.lines {
        assert_eq!(l["schema"], SCHEMA);
        assert_eq!(l["flow_id"], "sample-main");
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
    assert_eq!(last["steps"], 6);
    let text = o.jsonl();
    for field in ["run_token", "completion_proof", "authorization"] {
        assert!(!text.contains(field), "{field} in the output");
    }
}

/// Runs that between them take every outcome and every kind of wait.
fn varied() -> Vec<(&'static str, Value, Value)> {
    vec![
        (
            "sent back, then approval denied",
            json!({"probe": [{"outcome": "fail"}], "send": [{"outcome": "needs_approval"}]}),
            json!({"send": [{"choice": "deny"}]}),
        ),
        (
            "approved, then denied everywhere",
            json!({
                "send": [{"outcome": "needs_approval"}],
                "propose": [{"outcome": "denied"}],
                "fold": [{"outcome": "denied"}]
            }),
            json!({"send": [{"choice": "approve"}]}),
        ),
        (
            "review revised, then unknown and approved",
            json!({"look": [{"outcome": "revise"}, {"outcome": "review_approval_unknown"}]}),
            json!({"look": [{"choice": "approve"}]}),
        ),
        (
            "review unknown, changes requested",
            json!({"look": [{"outcome": "review_approval_unknown"}]}),
            json!({"look": [{"choice": "request_changes"}]}),
        ),
        (
            "blocked, resumed",
            json!({"outline": [{"outcome": "blocked"}]}),
            json!({"outline": [{"choice": "resume"}]}),
        ),
        (
            "blocked, aborted",
            json!({"outline": [{"outcome": "blocked"}]}),
            json!({"outline": [{"choice": "abort"}]}),
        ),
        (
            "done checks failed at delivery",
            json!({"send": [{"outcome": "checks_failed"}]}),
            json!({}),
        ),
        (
            "cancelled",
            json!({"build": [{"outcome": "cancel"}]}),
            json!({}),
        ),
    ]
}

#[test]
fn a_replay_of_a_run_goes_the_same_way() {
    for (name, stages, waits) in varied() {
        let first = sandbox("sample-main", stages, waits);
        let first_end = first.end.as_ref().expect("end");
        let unused = &first.lines.last().expect("last")["unused_receipts"];
        assert_eq!(*unused, json!([]), "{name}");
        // From this runner's own output, and from the gateway's log alone.
        for text in [first.jsonl(), first.gateway_log()] {
            let rec = Recording::parse(&text).expect("recording");
            assert_eq!(rec.pack_version.as_deref(), Some("sample@1.1.1"));
            let s = rec.answers(&compile(sample::LATEST)).script;
            let pack = sample::LATEST;
            let again = go(pack, "sample-main", Mode::Replay, s, Control::default());
            let end = again.end.expect("end");
            assert_eq!(compare(&rec, &end.runs), [], "{name}");
            assert_eq!(end.outcome, first_end.outcome, "{name}");
        }
    }
}

/// `sample-main` allowing one loop. The review asks twice for a verdict
/// and is sent back each time: the first `auto` `request_changes` is taken,
/// the second would go past `max_loops`, so Lite refuses it from `auto`
/// and the runner answers it once more as the person. A replay of that
/// run compares equal. Made-up pack.
#[test]
fn a_back_route_past_max_loops_is_answered_again_as_the_person() {
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    v["workflows"][0]["limits"]["max_loops"] = 1.into();
    let text = v.to_string();
    let unknown = json!({"outcome": "review_approval_unknown"});
    let changes = json!({"choice": "request_changes"});
    let f = json!({"schema": RECEIPTS_SCHEMA,
        "stages": {"look": [unknown.clone(), unknown]},
        "waits": {"look": [changes.clone(), changes]}});
    let s = Script::parse(&f.to_string(), &compile(&text)).expect("script");
    let first = go(&text, "sample-main", Mode::Sandbox, s, Control::default());
    let first_end = first.end.as_ref().expect("end");
    assert_eq!(first_end.outcome, "succeeded");

    let notes = first.of("wait.answered_as_user");
    assert_eq!(notes.len(), 1, "{}", first.jsonl());
    assert_eq!(notes[0]["stage_id"], "look");
    assert_eq!(notes[0]["choice"], "request_changes");
    assert_eq!(
        notes[0]["message"],
        "Lite asked for a person's answer at look (request_changes); answered as user"
    );
    // The refused answer left no event: one `run.resumed` per wait, the
    // first by `auto`, the second by the person.
    let resumed: Vec<Value> = first
        .of("engine.event")
        .into_iter()
        .filter(|l| l["event"]["kind"] == "run.resumed")
        .map(|l| l["event"]["answered_by"].clone())
        .collect();
    assert_eq!(resumed, [json!("auto"), json!("user")]);
    assert_eq!(
        first.stages(),
        [
            "outline", "build", "probe", "look", "build", "probe", "look", "build", "probe",
            "look", "send", "propose"
        ]
    );

    for rec_text in [first.jsonl(), first.gateway_log()] {
        let rec = Recording::parse(&rec_text).expect("recording");
        let s = rec.answers(&compile(&text)).script;
        let again = go(&text, "sample-main", Mode::Replay, s, Control::default());
        let end = again.end.as_ref().expect("end");
        assert_eq!(compare(&rec, &end.runs), []);
        assert_eq!(end.outcome, first_end.outcome);
        assert_eq!(again.of("wait.answered_as_user").len(), 1);
    }
}

/// A choice whose route ends the run is the person's, and the shared check
/// sees that without the run's counts: the runner answers it as `user` from
/// the start, so Lite never refuses it and there is no
/// `wait.answered_as_user` line. Here `look`'s changes halt the run. Made-up
/// pack. (The runner's own test `a_halting_route_is_the_persons` checks the
/// answer it sends.)
#[test]
fn a_halting_route_is_answered_as_the_person_from_the_start() {
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    let stages = v["workflows"][0]["stages"].as_array_mut().expect("stages");
    let look = stages.iter_mut().find(|s| s["stage_id"] == "look");
    look.expect("look")["on_revise"] = json!("halt");
    let text = v.to_string();
    let f = json!({"schema": RECEIPTS_SCHEMA,
        "stages": {"look": [{"outcome": "review_approval_unknown"}]},
        "waits": {"look": [{"choice": "request_changes"}]}});
    let s = Script::parse(&f.to_string(), &compile(&text)).expect("script");
    let o = go(&text, "sample-main", Mode::Sandbox, s, Control::default());
    let end = o.end.as_ref().expect("end");
    // Lite refuses the halt from `auto`, so had the runner sent it as
    // `auto` it would have sent it again and said so: it halted, and there
    // is no such line.
    assert_eq!(end.outcome, "halted", "{}", o.jsonl());
    let answered = o.of("wait.answered");
    assert_eq!(answered.len(), 1, "{}", o.jsonl());
    assert_eq!(answered[0]["decision"], "halt", "{}", o.jsonl());
    assert!(o.of("wait.answered_as_user").is_empty(), "{}", o.jsonl());
}

#[test]
fn a_replay_on_an_edited_flow_reports_where_it_differs() {
    let first = sandbox(
        "sample-main",
        json!({"probe": [{"outcome": "fail"}]}),
        json!({}),
    );
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    let stages = v["workflows"][0]["stages"].as_array_mut().expect("stages");
    let probe = stages.iter_mut().find(|s| s["stage_id"] == "probe");
    probe.expect("probe")["on_fail"] = json!({"goto": "outline"});
    let edited = v.to_string();
    // Only the runner's own output says how each stage ended.
    for (text, outcomes) in [(first.jsonl(), true), (first.gateway_log(), false)] {
        let rec = Recording::parse(&text).expect("recording");
        let s = rec.answers(&compile(sample::LATEST)).script;
        let again = go(&edited, "sample-main", Mode::Replay, s, Control::default());
        let d = compare(&rec, &again.end.expect("end").runs);
        let said: Vec<_> = d
            .iter()
            .map(|x| (x.only_in, x.event["to_stage"].as_str().unwrap_or_default()))
            .collect();
        let mut want = vec![
            ("recorded", "build"),
            ("replayed", "outline"),
            ("replayed", ""),
            ("replayed", "build"),
        ];
        want.retain(|(_, to)| outcomes || !to.is_empty());
        assert_eq!(said, want);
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
        ..Control::default()
    }
}

#[test]
fn a_paused_run_shows_the_inputs_and_waits_for_its_orders() {
    let (tx, rx) = mpsc::channel();
    let c = Control {
        breakpoints: stage_list("outline,sample-main/send"),
        step: false,
        input: Some(rx),
        ..Control::default()
    };
    let pack = compile(sample::LATEST);
    let keys = Keys::generate();
    let gateway = InProcess::new(&keys, &pack, sample::LATEST);
    let mut seat = Seat::register(&gateway, &keys.seat).expect("seat");
    let mut seen = Vec::new();
    let mut before = Value::Null;
    // The orders sent at each pause.
    let mut orders = [
        &["nonsense", "step"][..],
        &["breakpoints look", "resume"],
        &["resume"],
    ]
    .into_iter();
    let mut rejected = 0;
    let options = Options {
        mode: Mode::DryRun,
        pack: &pack,
        workflow: "sample-main",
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
    // `send` is no longer a breakpoint once the list was replaced.
    assert_eq!(
        seen,
        ["outline breakpoint", "build step", "look breakpoint"]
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
    let s = script(json!({"outline": always}), json!({}));
    let o = go_for(
        sample::LATEST,
        "sample-main",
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
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    let mut child = v["workflows"][1].clone();
    child["workflow_id"] = "child".into();
    child["child_only"] = true.into();
    let mut parent = v["workflows"][1].clone();
    parent["workflow_id"] = "parent".into();
    let mut plan = v["workflows"][0]["stages"][0].clone();
    plan["on_pass"] = json!({"goto": "fan"});
    let spawn =
        |label: &str| json!({"workflow_id": "child", "role": "implementer", "label": label});
    parent["stages"] = json!([plan, {
        "stage_id": "fan", "title": "Split", "role": "orchestrator", "tier": "fast",
        "kind": "fanout", "max_retries": 0, "on_pass": "complete", "on_fail": {"goto": "outline"},
        "spawn": [spawn("one"), spawn("two")]
    }]);
    parent["entry"] = "outline".into();
    v["workflows"] = json!([parent, child]);
    v.to_string()
}

#[test]
fn children_run_as_their_own_flows_and_replay_with_the_parent() {
    let text = fan_out_pack();
    let f = json!({
        "schema": RECEIPTS_SCHEMA,
        // The first child is cancelled, so the parent plans and splits again.
        "stages": {"child/mend": [{"outcome": "cancel"}]}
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
    let s = rec.answers(&compile(&text)).script;
    let again = go(&text, "parent", Mode::Replay, s, Control::default());
    let end = again.end.expect("end");
    assert_eq!(compare(&rec, &end.runs), []);

    // Aborting while a child runs cancels the whole run.
    let o = go(
        &text,
        "parent",
        Mode::DryRun,
        Script::default(),
        control("child/mend", false, &[]),
    );
    assert_eq!(o.end.expect_err("stopped"), Stop::Aborted);
    let last = o.lines.last().expect("last");
    assert_eq!(last["flow_id"], "parent");
    assert_eq!(last["reason_code"], "cancelled");
}

fn replay(text: &str, flow: &str, recording: &str, recorded_on: &str) -> (Vec<String>, Finished) {
    let rec = Recording::parse(recording).expect("recording");
    let s = rec.answers(&compile(recorded_on)).script;
    let end = go(text, flow, Mode::Replay, s, Control::default()).end;
    let end = end.expect("end");
    let d = compare(&rec, &end.runs);
    let said = d
        .iter()
        .map(|x| format!("{} {} {}", x.run, x.only_in, x.event));
    (said.collect(), end)
}

fn edited(f: impl FnOnce(&mut Vec<Value>)) -> String {
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    f(v["workflows"][0]["stages"].as_array_mut().expect("stages"));
    v.to_string()
}

fn stage_mut<'a>(stages: &'a mut [Value], id: &str) -> &'a mut Value {
    let found = stages.iter_mut().find(|s| s["stage_id"] == id);
    found.expect("stage")
}

#[test]
fn a_failed_review_is_not_replayed_as_a_revision() {
    let text = edited(|s| stage_mut(s, "look")["on_fail"] = json!("escalate"));
    let f = json!({
        "schema": RECEIPTS_SCHEMA,
        "stages": {"look": [{"outcome": "fail"}]},
        "waits": {"look": [{"choice": "retry"}]}
    });
    let s = Script::parse(&f.to_string(), &compile(&text)).expect("script");
    let first = go(&text, "sample-main", Mode::Sandbox, s, Control::default());
    let (d, _) = replay(&text, "sample-main", &first.gateway_log(), &text);
    assert_eq!(d, [""; 0]);
}

#[test]
fn an_action_reported_by_a_failed_attempt_is_not_replayed_as_a_success() {
    let failed = json!({"receipt": {
        "status": "failed", "action_key": "push", "action_outcome": "done"
    }});
    // Tried again and passed; and tried again and cancelled.
    for then in ["pass", "cancel"] {
        let first = sandbox(
            "sample-main",
            json!({"send": [failed, {"outcome": then}]}),
            json!({}),
        );
        let pack = sample::LATEST;
        let (d, end) = replay(pack, "sample-main", &first.gateway_log(), pack);
        assert_eq!(d, [""; 0], "{then}");
        assert_eq!(end.outcome, first.end.expect("end").outcome);
    }
}

#[test]
fn a_run_cancelled_while_it_waits_replays() {
    let first = sandbox(
        "sample-main",
        json!({"outline": [{"outcome": "blocked"}]}),
        json!({"outline": [{"choice": "cancel"}]}),
    );
    for text in [first.jsonl(), first.gateway_log()] {
        let pack = sample::LATEST;
        let (d, end) = replay(pack, "sample-main", &text, pack);
        assert_eq!(d, [""; 0]);
        assert_eq!(end.outcome, "halted");
    }
}

#[test]
fn an_aborted_run_replays_as_far_as_it_went() {
    let pack = sample::LATEST;
    for lines in [&["abort"][..], &[]] {
        let o = dry(control("outline", false, lines));
        assert_eq!(o.end.as_ref().expect_err("stopped"), &Stop::Aborted);
        let (d, end) = replay(pack, "sample-main", &o.jsonl(), pack);
        assert_eq!(d, [""; 0]);
        assert_eq!(end.outcome, "halted");
    }
    // While a child was running: the parent must not go on.
    let text = fan_out_pack();
    let c = control("child/mend", false, &[]);
    let o = go(&text, "parent", Mode::DryRun, Script::default(), c);
    let (d, end) = replay(&text, "parent", &o.jsonl(), &text);
    assert_eq!(d, [""; 0]);
    assert_eq!(end.runs.len(), 2);
    // Stopped by the step limit.
    let s = Script::default();
    let o = go_for(pack, "sample-main", Mode::DryRun, s, Control::default(), 3);
    let (d, _) = replay(pack, "sample-main", &o.jsonl(), pack);
    assert_eq!(d, [""; 0]);
}

#[test]
fn another_child_or_another_outcome_is_a_difference() {
    let text = fan_out_pack();
    let o = go(
        &text,
        "parent",
        Mode::DryRun,
        Script::default(),
        Control::default(),
    );
    let mut v: Value = serde_json::from_str(&text).expect("json");
    let spawn = v["workflows"][0]["stages"][1]["spawn"].as_array_mut();
    let spawn = spawn.expect("spawn");
    spawn.push(spawn[0].clone());
    let (d, _) = replay(&v.to_string(), "parent", &o.jsonl(), &text);
    assert!(!d.is_empty());
    assert!(d.iter().all(|x| x.starts_with("3 replayed")), "{d:?}");

    // The same way through, but the first answer is no longer enough.
    let o = dry(Control::default());
    let stricter = edited(|s| {
        let first = stage_mut(s, "outline");
        first["requires"] = json!({"documents": ["patch"]});
    });
    let (d, _) = replay(&stricter, "sample-main", &o.jsonl(), sample::LATEST);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].contains("fail"), "{d:?}");
}

#[test]
fn a_recording_without_flow_ids_replays_once_it_is_named() {
    let first = sandbox(
        "sample-main",
        json!({"probe": [{"outcome": "fail"}]}),
        json!({}),
    );
    let mut v: Value = serde_json::from_str(&first.gateway_log()).expect("json");
    for e in v["events"].as_array_mut().expect("events") {
        for k in ["flow_id", "flow_version", "pack_version"] {
            e.as_object_mut().expect("event").remove(k);
        }
    }
    let mut rec = Recording::parse(&v.to_string()).expect("recording");
    rec.name_flow("sample-main");
    let s = rec.answers(&compile(sample::LATEST)).script;
    let pack = sample::LATEST;
    let end = go(pack, "sample-main", Mode::Replay, s, Control::default()).end;
    assert_eq!(compare(&rec, &end.expect("end").runs), []);
}

#[test]
fn a_step_the_events_do_not_settle_is_named() {
    // Passing and failing lead the same way.
    let text = edited(|s| stage_mut(s, "outline")["on_fail"] = json!({"goto": "build"}));
    let s = Script::default();
    let o = go(&text, "sample-main", Mode::DryRun, s, Control::default());
    let rec = Recording::parse(&o.gateway_log()).expect("recording");
    let unsure = rec.answers(&compile(&text)).unsure;
    assert_eq!(unsure, [("outline".to_string(), 3)]);
}

#[test]
fn a_fan_out_can_be_cancelled_and_takes_no_other_answer() {
    let text = fan_out_pack();
    let parse = |o: &str| {
        let f = json!({"schema": RECEIPTS_SCHEMA, "stages": {"fan": [{"outcome": o}]}});
        Script::parse(&f.to_string(), &compile(&text))
    };
    assert!(parse("pass").is_err());
    let s = parse("cancel").expect("script");
    let o = go(&text, "parent", Mode::Sandbox, s, Control::default());
    let end = o.end.as_ref().expect("end");
    assert_eq!((end.outcome.as_str(), end.runs.len()), ("halted", 1));
    let (d, _) = replay(&text, "parent", &o.jsonl(), &text);
    assert_eq!(d, [""; 0]);
}

#[test]
fn orders_sent_ahead_are_kept_for_the_pauses_they_end() {
    let paused = |c: Control| {
        let o = dry(c);
        let p = o.of("stage.paused").into_iter();
        let p: Vec<_> = p
            .map(|l| l["stage_id"].as_str().map(String::from))
            .collect();
        (p.into_iter().flatten().collect::<Vec<_>>(), o.end.is_ok())
    };
    let c = control("outline", false, &["resume"]);
    assert_eq!(paused(c), (vec!["outline".into()], true));
    let c = control(
        "outline",
        false,
        &["step", "breakpoints send", "resume", "resume"],
    );
    let want = ["outline", "build", "send"].map(String::from).to_vec();
    assert_eq!(paused(c), (want, true));
    let c = control("", false, &["pause", "resume"]);
    assert_eq!(paused(c), (vec!["outline".into()], true));
    // `abort` does not wait its turn.
    let c = control("outline", false, &["resume", "abort"]);
    assert_eq!(paused(c), (vec![], false));
}

/// A made-up pack of two workflows, `on` and `off`, from the sample's quick
/// flow; `off` is turned off in the signed index.
fn switch_pack() -> (CompiledPack, String) {
    let mut v: Value = serde_json::from_str(sample::LATEST).expect("json");
    v["pack_id"] = json!("switch");
    let quick = v["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["workflow_id"] == "sample-quick")
        .expect("sample-quick")
        .clone();
    let flow = |id: &str| {
        let mut w = quick.clone();
        w["workflow_id"] = json!(id);
        w["title"] = json!(format!("Switch {id}"));
        w
    };
    v["workflows"] = json!([flow("on"), flow("off")]);
    let text = v.to_string();
    (compile(&text), text)
}

/// The vars and the store of the switch pack; one start a day, so a refused
/// start that started a run would leave none for `on`.
fn switch_store(keys: &Keys) -> (Value, Vec<(String, Vec<u8>)>, CompiledPack) {
    let (pack, text) = switch_pack();
    let mut vars = keys.vars(None);
    vars["DAILY_RUN_STARTS"] = json!("1");
    let objects = keys.objects_turning_off(&pack.version_tag, &text, &["off"]);
    (vars, objects, pack)
}

/// What a failed check shows of an answer: never a run token.
fn said(status: u16, body: &Value) -> String {
    format!("{status} {} run_id {}", body["code"], body["run_id"])
}

/// On any gateway: `off` is listed as unavailable and refused with 409
/// WORKFLOW.NOT_AVAILABLE, leaving the stored run state as it was; `on` is
/// listed and starts. `runs` is everything the gateway stores about runs.
fn a_workflow_turned_off_starts_nowhere(
    gateway: &dyn Gateway,
    keys: &Keys,
    pack: &CompiledPack,
    runs: &dyn Fn() -> Vec<String>,
) {
    let mut seat = Seat::register(gateway, &keys.seat).expect("seat");
    let (status, catalog) = seat
        .get(
            LITE_WORKFLOW_CATALOG_PATH,
            &[
                (PROTOCOL_VERSION_HEADER, "v2"),
                (CLIENT_CAPABILITIES_HEADER, CAPABILITY_OPTIONAL_MAX_TURNS),
            ],
        )
        .expect("catalog");
    assert_eq!(status, 200, "{catalog}");
    assert_eq!(
        catalog["pack_version"],
        json!(pack.version_tag),
        "{catalog}"
    );
    let available = |id: &str| {
        let all = catalog["workflows"].as_array().expect("workflows");
        let w = all.iter().find(|w| w["id"] == id);
        w.unwrap_or_else(|| panic!("{id} not listed: {catalog}"))["available"].clone()
    };
    assert_eq!(available("off"), json!(false), "{catalog}");
    assert_eq!(available("on"), json!(true), "{catalog}");

    let start = |seat: &mut Seat, id: &str| {
        let body = json!({
            "workflow_id": id,
            "issue": {"title": "t", "summary": "s"},
            "protocol_version": "v2",
            "capabilities": [CAPABILITY_OPTIONAL_MAX_TURNS],
        });
        seat.post("/v1/workflows/start", &body).expect("start")
    };
    let before = runs();
    for _ in 0..2 {
        let (status, body) = start(&mut seat, "off");
        let shown = said(status, &body);
        assert_eq!(status, 409, "{shown}");
        assert_eq!(body["code"], "WORKFLOW.NOT_AVAILABLE", "{shown}");
        assert!(body.get("run_id").is_none(), "{shown}");
        assert!(body.get("run_token").is_none(), "{shown}");
    }
    // Nothing stored about any run, and the day's only start is still there.
    assert_eq!(runs(), before, "a refused start changed the run state");
    let (status, body) = start(&mut seat, "on");
    let shown = said(status, &body);
    assert_eq!(status, 200, "{shown}");
    assert!(
        body["run_id"].as_str().is_some_and(|r| !r.is_empty()),
        "{shown}"
    );
    // The state does show a start: the comparison above is not blind.
    assert_ne!(runs(), before, "a start left no run state");
    // And it is used up now, so a start does count.
    let (status, body) = start(&mut seat, "on");
    assert_eq!(status, 429, "{}", said(status, &body));
}

#[test]
fn a_workflow_turned_off_in_the_index_starts_nowhere() {
    let keys = Keys::generate();
    let (vars, objects, pack) = switch_store(&keys);
    let gateway = InProcess::with(&vars, objects);
    let runs = || gateway.service.storage().run_state();
    a_workflow_turned_off_starts_nowhere(&gateway, &keys, &pack, &runs);
}

/// The same on the real Worker in workerd. `scripts/test-flow-runner.sh` runs
/// it, with the built Worker in `TAMMA_LITE_WORKER`.
#[test]
#[ignore = "needs the built Worker and wrangler: scripts/test-flow-runner.sh"]
fn a_workflow_turned_off_in_the_index_starts_nowhere_on_workerd() {
    let worker = std::env::var_os("TAMMA_LITE_WORKER").expect("TAMMA_LITE_WORKER");
    // As the script has it, from the repository's root.
    let worker = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(worker);
    let keys = Keys::generate();
    let (vars, objects, pack) = switch_store(&keys);
    let wrangler = wrangler_command(None, None).expect("wrangler");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    // In a test this process is the harness: the supervisor is the CLI.
    let runner = std::path::Path::new(env!("CARGO_BIN_EXE_tamma-brain-flows"));
    let gateway = Workerd::start_with(runner, &worker, &wrangler, &vars, &objects, stop)
        .unwrap_or_else(|e| panic!("local gateway: {e:?}"));
    gateway.started();
    let state = gateway.state_dir();
    let runs = || durable_object_runs(&state);
    a_workflow_turned_off_starts_nowhere(&gateway, &keys, &pack, &runs);
}

/// The run tables of every Durable Object workerd keeps under `state`, one
/// line a row. Devices and single-use proofs are left out, as in
/// `MemSeatStorage::run_state`.
fn durable_object_runs(state: &std::path::Path) -> Vec<String> {
    const TABLES: &[&str] = &[
        "meta",
        "idem",
        "hwm",
        "runs",
        "run_events",
        "run_starts",
        "run_event_seq",
    ];
    fn files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                files(&p, out);
            } else if p.extension().is_some_and(|x| x == "sqlite") {
                out.push(p);
            }
        }
    }
    let mut dbs = Vec::new();
    files(state, &mut dbs);
    let mut out = Vec::new();
    let mut seen = false;
    for db in dbs {
        let c = rusqlite::Connection::open(&db).expect("open");
        for t in TABLES {
            let Ok(mut q) = c.prepare(&format!("SELECT * FROM {t}")) else {
                continue;
            };
            seen |= *t == "runs";
            let n = q.column_count();
            let rows = q
                .query_map([], |r| {
                    let cells: Vec<String> = (0..n)
                        .map(|i| format!("{:?}", r.get_ref(i).map(|v| v.to_owned()).ok()))
                        .collect();
                    Ok(format!("{t} {}", cells.join(" ")))
                })
                .expect("query");
            out.extend(rows.map(|r| r.expect("row")));
        }
    }
    assert!(
        seen,
        "no Durable Object with a runs table under {}",
        state.display()
    );
    out.sort();
    out
}
