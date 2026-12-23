//! Replaying a recorded run: the answers it gave, and where a new run of them
//! went a different way.

use serde_json::{json, Value};
use tamma_brain_core::{
    catalog::outcome,
    engine::{checks_failed_target, choice_target},
    pack::{CompiledPack, CompiledStage, CompiledWorkflow, StageKind, Target},
};
use tamma_brain_protocol::RunEvent;

use super::{
    script::{exhausts, receipt_for, Script, StageEntry, WaitAnswer, ABORT, CANCEL},
    SCHEMA,
};

/// The trail entry for a stage's outcome. Only the runner knows it: the
/// gateway's events say where the run went next, not why.
const STAGE_OUTCOME: &str = "stage.outcome";

/// What one run did.
#[derive(Debug, Default, Clone)]
pub struct RecordedRun {
    pub flow_id: String,
    /// The gateway's events.
    pub events: Vec<RunEvent>,
    /// What is compared, with the `seq` of the event it is or follows.
    trail: Vec<(u32, Value)>,
}

impl RecordedRun {
    pub fn new(flow_id: &str) -> Self {
        Self {
            flow_id: flow_id.into(),
            ..Self::default()
        }
    }

    pub fn push_event(&mut self, ev: RunEvent) {
        self.trail.push((ev.seq, comparable(&ev)));
        self.events.push(ev);
    }

    pub fn push_outcome(&mut self, stage: &str, outcome: &str) {
        let seq = self.events.last().map_or(0, |e| e.seq);
        let v = json!({"kind": STAGE_OUTCOME, "stage_id": stage, "outcome": outcome});
        self.trail.push((seq, v));
    }

    fn finished(&self) -> bool {
        self.events.last().is_some_and(|e| e.kind == "run.finished")
    }

    /// Whether these are a run's events from its first one on. The gateway
    /// keeps only the newest of a long run, and can be asked for a later part.
    fn check(&self) -> Result<(), String> {
        for (i, ev) in self.events.iter().enumerate() {
            if ev.seq as usize != i + 1 {
                return Err(format!(
                    "the recording is not a run's whole history: event {} has seq {}",
                    i + 1,
                    ev.seq
                ));
            }
        }
        let first = self
            .events
            .first()
            .ok_or("the recording has no run events")?;
        if first.kind != "run.started" {
            return Err("the recording does not begin with run.started".into());
        }
        let pin = |e: &RunEvent| {
            (
                e.flow_id.clone(),
                e.flow_version.clone(),
                e.pack_version.clone(),
            )
        };
        if self.events.iter().any(|e| pin(e) != pin(first)) {
            return Err("the recording mixes runs of different flows or versions".into());
        }
        Ok(())
    }
}

/// A recording: the root run first, then its children in order.
#[derive(Debug, Default)]
pub struct Recording {
    pub runs: Vec<RecordedRun>,
    /// `pack_id@version` the run was pinned to.
    pub pack_version: Option<String>,
    /// The answers given, when the recording is this runner's own output. The
    /// gateway's events do not hold them.
    script: Option<Script>,
}

/// Answers worked out of a recording.
pub struct Answers {
    pub script: Script,
    /// Steps the events do not settle, as `(stage, seq)`: more than one
    /// outcome, or none, leads where the run went.
    pub unsure: Vec<(String, u32)>,
}

impl Recording {
    /// Read this runner's output, or a gateway's run events: the answer of
    /// `/v1/workflows/events`, an array of events, or one event per line.
    pub fn parse(text: &str) -> Result<Self, String> {
        let lines: Vec<Value> = match serde_json::from_str::<Value>(text) {
            Ok(Value::Array(a)) => a,
            Ok(mut v) => match v.get_mut("events").map(Value::take) {
                Some(Value::Array(a)) => a,
                _ => vec![v],
            },
            Err(_) => text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .enumerate()
                .map(|(i, l)| {
                    serde_json::from_str(l).map_err(|e| format!("events line {}: {e}", i + 1))
                })
                .collect::<Result<_, _>>()?,
        };
        let rec = if lines.iter().any(|l| l.get("schema").is_some()) {
            Self::from_runner(&lines)?
        } else {
            Self::from_gateway(lines)?
        };
        if rec.runs.is_empty() {
            return Err("the recording has no run events".into());
        }
        rec.runs.iter().try_for_each(RecordedRun::check)?;
        Ok(rec)
    }

    fn from_gateway(lines: Vec<Value>) -> Result<Self, String> {
        let mut rec = Self::default();
        for l in lines {
            let ev: RunEvent = serde_json::from_value(l).map_err(|e| format!("events: {e}"))?;
            if rec.runs.is_empty() {
                rec.pack_version = ev.pack_version.clone();
                let flow = ev.flow_id.clone().unwrap_or_default();
                rec.runs.push(RecordedRun::new(&flow));
            }
            rec.runs[0].push_event(ev);
        }
        Ok(rec)
    }

    fn from_runner(lines: &[Value]) -> Result<Self, String> {
        let mut rec = Self::default();
        let mut script = Script::default();
        let mut ids: Vec<String> = Vec::new();
        for l in lines {
            if l["schema"] != SCHEMA {
                return Err(format!("events: every line must have schema {SCHEMA}"));
            }
            let text = |k: &str| l[k].as_str().unwrap_or_default().to_string();
            let (flow, stage, run) = (text("flow_id"), text("stage_id"), text("run_id"));
            let kind = l["type"].as_str().unwrap_or_default();
            if kind == "run.started" {
                if !ids.is_empty() && l["parent_run_id"].is_null() {
                    return Err("the recording holds more than one run; split it".into());
                }
                ids.push(run.clone());
                rec.runs.push(RecordedRun::new(&flow));
            }
            let at = ids.iter().position(|x| *x == run);
            let i = match (kind, at) {
                ("engine.event" | "stage.finished" | "wait.answered", Some(i)) => i,
                ("engine.event" | "stage.finished" | "wait.answered", None) => {
                    return Err("the recording does not begin with run.started".into());
                }
                _ => continue,
            };
            match kind {
                "engine.event" => {
                    let ev: RunEvent = serde_json::from_value(l["event"].clone())
                        .map_err(|e| format!("events: {e}"))?;
                    if rec.pack_version.is_none() {
                        rec.pack_version = ev.pack_version.clone();
                    }
                    rec.runs[i].push_event(ev);
                }
                "stage.finished" => {
                    let o = text("outcome");
                    rec.runs[i].push_outcome(&stage, &o);
                    if o == CANCEL || o == ABORT {
                        script.push_stage(&flow, &stage, StageEntry::Outcome(o));
                    } else if l["receipt"].is_object() {
                        let r = serde_json::from_value(l["receipt"].clone())
                            .map_err(|e| format!("events: receipt: {e}"))?;
                        script.push_stage(&flow, &stage, StageEntry::Receipt(Box::new(r)));
                    }
                }
                _ => script.push_wait(
                    &flow,
                    &stage,
                    WaitAnswer {
                        choice: text("choice"),
                        answer: l["answer"].as_str().map(String::from),
                    },
                ),
            }
        }
        rec.script = Some(script);
        Ok(rec)
    }

    /// Whether this is a gateway's log: one run, without its receipts.
    pub fn from_events(&self) -> bool {
        self.script.is_none()
    }

    /// Name the flow of a recording older than `flow_id` on events.
    pub fn name_flow(&mut self, flow: &str) {
        let root = &mut self.runs[0];
        if root.flow_id.is_empty() {
            root.flow_id = flow.into();
        }
    }

    /// The answers that lead a run of `recorded` (the version the recording is
    /// from) the way the recording went.
    pub fn answers(&self, recorded: &CompiledPack) -> Answers {
        let mut out = Answers {
            script: self.script.clone().unwrap_or_default(),
            unsure: Vec::new(),
        };
        if self.from_events() {
            let root = &self.runs[0];
            if let Some(wf) = recorded.workflows.get(&root.flow_id) {
                Inference::new(wf, &root.flow_id, &mut out).run(&root.events);
            }
        }
        out
    }
}

/// What an attempt led to.
enum Led<'a> {
    To(&'a str),
    /// A wait, with its reason.
    Waiting(&'a str),
    /// The same stage again.
    Again,
    Ended(&'a RunEvent),
    /// The recording stops here.
    Unknown,
}

/// Works the answers out of a gateway's events. Attempts that were retried at
/// the same stage leave an event only when they reported an action.
struct Inference<'a> {
    wf: &'a CompiledWorkflow,
    flow: &'a str,
    out: &'a mut Answers,
    /// The stage the run is at, if it has yet to be answered.
    at: Option<String>,
    /// The action the pending attempt reported, as `(key, outcome)`.
    action: Option<(String, String)>,
    /// The reason of the wait the run is in.
    waiting: Option<String>,
}

impl<'a> Inference<'a> {
    fn new(wf: &'a CompiledWorkflow, flow: &'a str, out: &'a mut Answers) -> Self {
        Self {
            wf,
            flow,
            out,
            at: None,
            action: None,
            waiting: None,
        }
    }

    fn run(mut self, events: &[RunEvent]) {
        for ev in events {
            let stage = ev.stage_id.clone().unwrap_or_default();
            match ev.kind.as_str() {
                "run.started" => self.at = Some(stage),
                "action.outcome" => {
                    if self.action.is_some() {
                        self.settle(Led::Again, ev.seq);
                    }
                    self.at = Some(stage);
                    let text = |x: &Option<String>| x.clone().unwrap_or_default();
                    self.action = Some((text(&ev.action_key), text(&ev.action_outcome)));
                }
                "stage.changed" => {
                    let to = ev.to_stage.clone().unwrap_or_default();
                    // The first one names the entry stage.
                    if ev.from_stage.is_some() {
                        self.settle(Led::To(&to), ev.seq);
                    }
                    self.at = Some(to);
                }
                "run.awaiting_human" => {
                    let reason = ev.reason_code.clone().unwrap_or_default();
                    self.settle(Led::Waiting(&reason), ev.seq);
                    self.at = Some(stage);
                    self.waiting = Some(reason);
                }
                "run.resumed" => self.resumed(ev),
                "run.finished" => {
                    let cancelled = ev.reason_code.as_deref() == Some("cancelled");
                    if cancelled && self.waiting.is_some() {
                        self.wait_answer(CANCEL);
                    } else {
                        if cancelled && self.action.is_some() {
                            // That attempt was over: the run was trying again.
                            let at = self.at.clone();
                            self.settle(Led::Again, ev.seq);
                            self.at = at;
                        }
                        self.settle(Led::Ended(ev), ev.seq);
                    }
                    self.at = None;
                }
                _ => {}
            }
        }
        if self.action.is_some() {
            self.settle(Led::Unknown, events.last().map_or(0, |e| e.seq));
        }
    }

    fn wait_answer(&mut self, choice: &str) {
        let stage = self.at.clone().unwrap_or_default();
        let a = WaitAnswer {
            choice: choice.into(),
            answer: None,
        };
        self.out.script.push_wait(self.flow, &stage, a);
    }

    fn resumed(&mut self, ev: &RunEvent) {
        // Without a choice a suspended run went on where it was.
        let (Some(choice), Some(reason)) = (&ev.choice, self.waiting.take()) else {
            return;
        };
        self.wait_answer(choice);
        let at = self.at.as_deref().and_then(|s| self.index(s));
        let moves = at.and_then(|i| choice_target(self.wf, i, &reason, choice));
        if moves.is_some() || choice == "abort" {
            // What follows comes from the choice, not from a receipt.
            self.at = None;
        }
    }

    fn index(&self, stage: &str) -> Option<u16> {
        let i = self.wf.stages.iter().position(|s| s.stage_id == stage)?;
        u16::try_from(i).ok()
    }

    /// Add the answer to the stage the run is at, knowing what it led to.
    fn settle(&mut self, led: Led<'_>, seq: u32) {
        let action = self.action.take();
        let Some(i) = self.at.take().and_then(|s| self.index(&s)) else {
            return;
        };
        let stage = &self.wf.stages[i as usize];
        // Children are runs of their own.
        if stage.kind == StageKind::Fanout {
            return;
        }
        // What the reported action means when the attempt itself succeeded.
        let reported = action.as_ref().map(|(_, o)| match o.as_str() {
            "needs_approval" => outcome::NEEDS_APPROVAL,
            "denied" => outcome::DENIED,
            _ => outcome::PASS,
        });
        let could = match led {
            Led::To(to) => outcomes_to(
                self.wf,
                i,
                |t| matches!(t, Target::Goto(j) if self.wf.stages[j as usize].stage_id == to),
            ),
            Led::Waiting(reason) => match reason {
                "action_needs_approval" => vec![outcome::NEEDS_APPROVAL],
                "delivery_denied" => vec![outcome::DENIED],
                "done_checks_failed" => vec![outcome::CHECKS_FAILED],
                "retries_exhausted" => vec![outcome::EXHAUSTED],
                "revision_requested" => vec![outcome::REVISE],
                "change_unverified" => vec![outcome::REVISE],
                "stage_failed" => vec![outcome::FAIL],
                "stage_passed" => vec![outcome::PASS],
                "blocked" => vec![outcome::BLOCKED],
                "review_approval_unknown" => vec![outcome::REVIEW_APPROVAL_UNKNOWN],
                _ => vec![],
            },
            Led::Again => vec![outcome::FAIL],
            Led::Ended(ev) => match (ev.outcome.as_deref(), ev.reason_code.as_deref()) {
                (Some("halted"), Some("cancelled")) => vec![CANCEL],
                (Some("succeeded"), _) => outcomes_to(self.wf, i, |t| t == Target::Complete)
                    .into_iter()
                    .filter(|o| *o != outcome::DENIED)
                    .collect(),
                (Some("not_delivered"), _) => vec![outcome::DENIED],
                (Some("halted"), _) => outcomes_to(self.wf, i, |t| t == Target::Halt),
                _ => vec![],
            },
            Led::Unknown => vec![],
        };
        // The reported action is the likeliest, where it fits.
        let name = reported
            .filter(|o| could.contains(o) || could.is_empty())
            .or(could.first().copied());
        if name.is_none_or(|n| could != [n]) {
            self.out.unsure.push((stage.stage_id.clone(), seq));
        }
        let Some(name) = name else { return };
        let entry = match action {
            // Keep what was reported, also on an attempt that failed.
            Some((key, o)) if name != outcome::EXHAUSTED && name != CANCEL => {
                let mut v = json!(receipt_for(stage, name));
                v["action_key"] = key.into();
                v["action_outcome"] = o.into();
                match serde_json::from_value(v) {
                    Ok(r) => StageEntry::Receipt(Box::new(r)),
                    Err(_) => StageEntry::Outcome(name.into()),
                }
            }
            _ => StageEntry::Outcome(name.into()),
        };
        self.out
            .script
            .push_stage(self.flow, &stage.stage_id, entry);
    }
}

/// The outcomes of a stage whose route `goes` where the run went.
fn outcomes_to(wf: &CompiledWorkflow, i: u16, goes: impl Fn(Target) -> bool) -> Vec<&'static str> {
    let stage: &CompiledStage = &wf.stages[i as usize];
    let deliver = stage.kind == StageKind::Deliver;
    let checks = checks_failed_target(wf, i).filter(|_| deliver);
    [
        (outcome::PASS, Some(stage.on_pass)),
        (
            outcome::REVISE,
            stage
                .on_revise
                .filter(|_| !deliver || stage.revises_delivery),
        ),
        (outcome::FAIL, Some(stage.on_fail)),
        (outcome::DENIED, deliver.then_some(stage.on_denied)),
        (outcome::CHECKS_FAILED, checks),
        (
            outcome::EXHAUSTED,
            exhausts(stage).then_some(stage.on_exhausted),
        ),
    ]
    .into_iter()
    .filter_map(|(o, t)| t.is_some_and(&goes).then_some(o))
    .collect()
}

/// What of an event says where a run went (not when, or on which version).
fn comparable(ev: &RunEvent) -> Value {
    let mut v = json!({"kind": ev.kind});
    for (k, x) in [
        ("stage_id", &ev.stage_id),
        ("from_stage", &ev.from_stage),
        ("to_stage", &ev.to_stage),
        ("action_key", &ev.action_key),
        ("action_outcome", &ev.action_outcome),
        ("choice", &ev.choice),
        ("outcome", &ev.outcome),
        ("reason_code", &ev.reason_code),
    ] {
        if let Some(x) = x {
            v[k] = x.as_str().into();
        }
    }
    v
}

/// One difference: an event only in the recording, or only in the replay.
#[derive(Debug, Clone, PartialEq)]
pub struct Difference {
    pub run: usize,
    /// `recorded` or `replayed`: where the event is.
    pub only_in: &'static str,
    /// The event's `seq` in its run.
    pub seq: u32,
    pub event: Value,
}

/// Compare run by run. A recording that stops before its root run finished is
/// compared as far as it goes; a gateway's log says nothing about outcomes or
/// children.
pub fn compare(recorded: &Recording, replayed: &[RecordedRun]) -> Vec<Difference> {
    let events_only = recorded.from_events();
    let whole = recorded.runs[0].finished();
    let none = RecordedRun::default();
    let runs = if events_only {
        1
    } else {
        recorded.runs.len().max(replayed.len())
    };
    let trail = |r: Option<&RecordedRun>| -> Vec<(u32, Value)> {
        let all = r.unwrap_or(&none).trail.iter();
        all.filter(|(_, v)| !events_only || v["kind"] != STAGE_OUTCOME)
            .cloned()
            .collect()
    };
    (0..runs)
        .flat_map(|run| {
            let a = trail(recorded.runs.get(run));
            diff(run, &a, &trail(replayed.get(run)), whole)
        })
        .collect()
}

/// The longest common sequence is what the runs share; the rest differs.
/// Unless the recording is `whole`, what the replay did after it is left out.
fn diff(run: usize, a: &[(u32, Value)], b: &[(u32, Value)], whole: bool) -> Vec<Difference> {
    let mut len = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            len[i][j] = if a[i].1 == b[j].1 {
                len[i + 1][j + 1] + 1
            } else {
                len[i + 1][j].max(len[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || (j < b.len() && whole) {
        if i < a.len() && j < b.len() && a[i].1 == b[j].1 {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        let from_a = j == b.len() || (i < a.len() && len[i + 1][j] >= len[i][j + 1]);
        let (only_in, (seq, event)) = if from_a {
            i += 1;
            ("recorded", a[i - 1].clone())
        } else {
            j += 1;
            ("replayed", b[j - 1].clone())
        };
        out.push(Difference {
            run,
            only_in,
            seq,
            event,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(kinds: &[(&str, &str)]) -> Recording {
        let ev = |(i, (kind, stage)): (usize, &(&str, &str))| json!({"seq": i + 1, "at_ms": i, "kind": kind, "stage_id": stage});
        let events: Vec<_> = kinds.iter().enumerate().map(ev).collect();
        Recording::parse(&json!(events).to_string()).expect("recording")
    }

    #[test]
    fn runs_differ_only_where_they_went_another_way() {
        let way = |mid: &'static str| {
            [
                ("run.started", "a"),
                ("stage.changed", mid),
                ("stage.changed", "c"),
                ("run.finished", "c"),
            ]
        };
        let (a, b) = (run(&way("b")), run(&way("x")));
        assert!(compare(&a, &a.runs).is_empty());
        let d = compare(&a, &b.runs);
        let sides: Vec<_> = d.iter().map(|x| (x.only_in, x.seq)).collect();
        assert_eq!(sides, [("recorded", 2), ("replayed", 2)]);

        // A recording that stopped early: what follows is not a difference.
        let cut = run(&way("b")[..2]);
        assert!(compare(&cut, &a.runs).is_empty());
        let d = compare(&cut, &b.runs);
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].only_in, d[0].seq), ("recorded", 2));
    }

    /// A revising deliver stage (engine 7): its route back reads as revise,
    /// and so does a `change_unverified` wait.
    #[test]
    fn a_delivery_sent_back_or_waiting_unverified_was_a_revise() {
        use tamma_brain_protocol::ReceiptStatus;

        use super::super::script::{revising_pack, Answer};

        let pack = revising_pack();
        let ev = |seq: u32, kind: &str, extra: Value| {
            let mut v = json!({"seq": seq, "at_ms": seq, "kind": kind, "flow_id": "ship"});
            for (k, x) in extra.as_object().expect("object") {
                v[k] = x.clone();
            }
            v
        };
        let moved = |seq, from: &str, to: &str| {
            ev(
                seq,
                "stage.changed",
                json!({"stage_id": to, "from_stage": from, "to_stage": to}),
            )
        };
        let events = json!([
            ev(1, "run.started", json!({"stage_id": "check"})),
            moved(2, "check", "push"),
            moved(3, "push", "check"),
            moved(4, "check", "push"),
            ev(
                5,
                "run.awaiting_human",
                json!({"stage_id": "push", "reason_code": "change_unverified"})
            ),
        ]);
        let rec = Recording::parse(&events.to_string()).expect("recording");
        let mut a = rec.answers(&pack);
        assert_eq!(a.unsure, []);
        let wf = &pack.workflows["ship"];
        let push = &wf.stages[1];
        assert!(push.revises_delivery);
        // The route back from push to check: only revise goes there.
        assert_eq!(
            outcomes_to(wf, 1, |t| t == Target::Goto(0)),
            [outcome::REVISE]
        );
        for _ in 0..2 {
            match a.script.step("ship", push) {
                Some(Answer::Receipt(r)) => assert_eq!(r.status, ReceiptStatus::NeedsRevision),
                _ => panic!("expected a revise receipt at push"),
            }
        }
        assert!(a.script.step("ship", push).is_none());
    }

    #[test]
    fn what_is_not_one_runs_whole_history_is_refused() {
        for bad in ["", "{}", "[]", "not json", r#"{"schema":"other.v1"}"#] {
            assert!(Recording::parse(bad).is_err(), "{bad:?}");
        }
        let ev = |seq: u32, kind: &str, version: &str| json!({"seq": seq, "at_ms": 1, "kind": kind, "flow_version": version});
        let start = || ev(1, "run.started", "1.0.0");
        for (bad, why) in [
            // Only the newest events of a long run, or a later part of it.
            (json!([start(), ev(9, "stage.changed", "1.0.0")]), "whole"),
            (json!([ev(2, "stage.changed", "1.0.0")]), "whole"),
            (json!([start(), start()]), "whole"),
            (json!([ev(1, "stage.changed", "1.0.0")]), "run.started"),
            (json!([start(), ev(2, "stage.changed", "2.0.0")]), "mixes"),
        ] {
            let e = Recording::parse(&bad.to_string()).expect_err("refused");
            assert!(e.contains(why), "{e}");
        }
        let line = json!({"schema": SCHEMA, "type": "run.started", "run_id": "r"});
        let e = Recording::parse(&format!("{line}\n{line}")).expect_err("refused");
        assert!(e.contains("more than one run"), "{e}");
    }
}
