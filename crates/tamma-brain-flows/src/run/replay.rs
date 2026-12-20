//! Replaying a recorded run: the answers it gave, and where a new run of them
//! went a different way.

use serde_json::{json, Value};
use tamma_brain_core::pack::{CompiledPack, CompiledStage, CompiledWorkflow, StageKind, Target};
use tamma_brain_protocol::RunEvent;

use super::{
    script::{Script, StageEntry, WaitAnswer},
    SCHEMA,
};

/// One run's events, as the gateway recorded them.
#[derive(Debug, Clone)]
pub struct RecordedRun {
    pub flow_id: String,
    pub events: Vec<RunEvent>,
}

/// A recording: the root run first, then its children in order.
#[derive(Debug, Default)]
pub struct Recording {
    pub runs: Vec<RecordedRun>,
    /// `pack_id@version` the run was pinned to.
    pub pack_version: Option<String>,
    /// The receipts sent, when the recording is this runner's own output. The
    /// gateway's events do not hold them.
    script: Option<Script>,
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
        if rec.runs.first().map_or(true, |r| r.events.is_empty()) {
            return Err("the recording has no run events".into());
        }
        Ok(rec)
    }

    fn from_gateway(lines: Vec<Value>) -> Result<Self, String> {
        let events = lines
            .into_iter()
            .map(|l| serde_json::from_value::<RunEvent>(l).map_err(|e| format!("events: {e}")))
            .collect::<Result<Vec<_>, _>>()?;
        let first = events.first();
        Ok(Self {
            pack_version: first.and_then(|e| e.pack_version.clone()),
            runs: vec![RecordedRun {
                flow_id: first.and_then(|e| e.flow_id.clone()).unwrap_or_default(),
                events,
            }],
            script: None,
        })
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
            match l["type"].as_str().unwrap_or_default() {
                "engine.event" => {
                    let ev: RunEvent = serde_json::from_value(l["event"].clone())
                        .map_err(|e| format!("events: {e}"))?;
                    if rec.pack_version.is_none() {
                        rec.pack_version = ev.pack_version.clone();
                    }
                    let i = ids.iter().position(|x| *x == run).unwrap_or_else(|| {
                        ids.push(run);
                        rec.runs.push(RecordedRun {
                            flow_id: flow,
                            events: Vec::new(),
                        });
                        ids.len() - 1
                    });
                    rec.runs[i].events.push(ev);
                }
                "stage.finished" if l["outcome"] == "cancel" => {
                    script.push_stage(&flow, &stage, StageEntry::Outcome("cancel".into()));
                }
                "stage.finished" if l["receipt"].is_object() => {
                    let r = serde_json::from_value(l["receipt"].clone())
                        .map_err(|e| format!("events: receipt: {e}"))?;
                    script.push_stage(&flow, &stage, StageEntry::Receipt(Box::new(r)));
                }
                "wait.answered" => script.push_wait(
                    &flow,
                    &stage,
                    WaitAnswer {
                        choice: text("choice"),
                        answer: l["answer"].as_str().map(String::from),
                    },
                ),
                _ => {}
            }
        }
        rec.script = Some(script);
        Ok(rec)
    }

    /// The answers that lead a run of `recorded` (the version the recording is
    /// from) the way the recording went.
    pub fn script(&self, recorded: &CompiledPack) -> Script {
        if let Some(s) = &self.script {
            return s.clone();
        }
        let mut out = Script::default();
        for run in &self.runs {
            if let Some(wf) = recorded.workflows.get(&run.flow_id) {
                infer(run, wf, &mut out);
            }
        }
        out
    }
}

/// Whether answering `choice` routes the run on at once (otherwise the same
/// stage is done again).
fn choice_moves_on(reason: &str, choice: &str) -> bool {
    matches!(
        (reason, choice),
        ("action_needs_approval", "deny")
            | (_, "use_fallback")
            | ("done_checks_failed", "repair")
            | ("review_approval_unknown", "approve" | "request_changes")
    )
}

/// The outcome that sends `stage` to `to`.
fn outcome_to(wf: &CompiledWorkflow, stage: &CompiledStage, to: &str) -> Option<&'static str> {
    let goes = |t: Target| matches!(t, Target::Goto(i) if wf.stages[i as usize].stage_id == to);
    let checks = stage.kind == StageKind::Deliver
        && wf
            .stages
            .iter()
            .take_while(|s| s.stage_id != stage.stage_id)
            .filter(|s| s.kind == StageKind::Verify)
            .last()
            .is_some_and(|s| goes(s.on_fail));
    [
        ("pass", goes(stage.on_pass)),
        ("revise", stage.on_revise.is_some_and(goes)),
        ("fail", goes(stage.on_fail)),
        ("denied", goes(stage.on_denied)),
        ("checks_failed", checks),
        ("exhausted", goes(stage.on_exhausted)),
    ]
    .into_iter()
    .find_map(|(o, yes)| yes.then_some(o))
}

/// Work the answers out of the events. Attempts that were retried at the same
/// stage leave no event, so they are not replayed.
fn infer(run: &RecordedRun, wf: &CompiledWorkflow, out: &mut Script) {
    let stage_of = |id: &str| wf.stages.iter().find(|s| s.stage_id == id);
    let mut push = |stage: &str, outcome: &str| {
        // Children are runs of their own.
        if stage_of(stage).is_some_and(|s| s.kind != StageKind::Fanout) {
            let e = StageEntry::Outcome(outcome.into());
            out.push_stage(&run.flow_id, stage, e);
        }
    };
    let mut waits = Vec::new();
    let mut at = String::new();
    let mut reason = String::new();
    // The current stage's answer is already known: the next event follows it.
    let mut answered = false;
    for ev in &run.events {
        let stage = ev.stage_id.clone().unwrap_or_default();
        match ev.kind.as_str() {
            "run.started" => at = stage,
            "action.outcome" => {
                let o = match ev.action_outcome.as_deref() {
                    Some("needs_approval") => "needs_approval",
                    Some("denied") => "denied",
                    _ => "pass",
                };
                push(&stage, o);
                answered = true;
            }
            "stage.changed" => {
                let to = ev.to_stage.clone().unwrap_or_default();
                if let (false, Some(s)) = (answered, stage_of(&at)) {
                    if let Some(o) = outcome_to(wf, s, &to) {
                        push(&at, o);
                    }
                }
                answered = false;
                at = to;
            }
            "run.awaiting_human" => {
                reason = ev.reason_code.clone().unwrap_or_default();
                if !answered {
                    let revises = stage_of(&stage).is_some_and(|s| s.on_revise.is_some());
                    let o = match reason.as_str() {
                        "blocked" => "blocked",
                        "review_approval_unknown" => "review_approval_unknown",
                        "action_needs_approval" => "needs_approval",
                        "done_checks_failed" => "checks_failed",
                        "retries_exhausted" => "exhausted",
                        _ if revises => "revise",
                        _ => "fail",
                    };
                    push(&stage, o);
                }
                at = stage;
                answered = false;
            }
            "run.resumed" => {
                let Some(choice) = ev.choice.clone() else {
                    continue;
                };
                answered = choice == "abort" || choice_moves_on(&reason, &choice);
                waits.push((at.clone(), choice));
            }
            "run.finished" if !answered => {
                let o = match (ev.outcome.as_deref(), ev.reason_code.as_deref()) {
                    (Some("succeeded"), _) => "pass",
                    (Some("halted"), Some("cancelled")) => "cancel",
                    (Some("not_delivered"), _) => "denied",
                    _ => "fail",
                };
                push(&at, o);
            }
            _ => {}
        }
    }
    for (stage, choice) in waits {
        let a = WaitAnswer {
            choice,
            answer: None,
        };
        out.push_wait(&run.flow_id, &stage, a);
    }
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

/// Compare run by run. A recording that stops before its run finished is
/// compared as far as it goes.
pub fn compare(recorded: &[RecordedRun], replayed: &[RecordedRun]) -> Vec<Difference> {
    let mut out = Vec::new();
    let empty = Vec::new();
    for run in 0..recorded.len().max(replayed.len()) {
        let a = recorded.get(run).map_or(&empty, |r| &r.events);
        let b = replayed.get(run).map_or(&empty, |r| &r.events);
        // A gateway's log holds one run: its children are not differences.
        if recorded.len() == 1 && run > 0 {
            break;
        }
        let whole = a.last().is_some_and(|e| e.kind == "run.finished");
        let mut d = diff(run, a, b);
        // What the replay did after the recording stopped is no difference.
        let mut left = b.iter().rev();
        while !whole
            && d.last().is_some_and(|x| {
                x.only_in == "replayed" && left.next().is_some_and(|e| e.seq == x.seq)
            })
        {
            d.pop();
        }
        out.extend(d);
    }
    out
}

/// The longest common sequence is what the runs share; the rest differs.
fn diff(run: usize, a: &[RunEvent], b: &[RunEvent]) -> Vec<Difference> {
    let ka: Vec<Value> = a.iter().map(comparable).collect();
    let kb: Vec<Value> = b.iter().map(comparable).collect();
    let mut len = vec![vec![0u32; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            len[i][j] = if ka[i] == kb[j] {
                len[i + 1][j + 1] + 1
            } else {
                len[i + 1][j].max(len[i][j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && ka[i] == kb[j] {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        let from_a = j == b.len() || (i < a.len() && len[i + 1][j] >= len[i][j + 1]);
        let (only_in, seq, event) = if from_a {
            i += 1;
            ("recorded", a[i - 1].seq, ka[i - 1].clone())
        } else {
            j += 1;
            ("replayed", b[j - 1].seq, kb[j - 1].clone())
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
    use std::slice::from_ref;

    use super::*;

    fn run(kinds: &[(&str, &str)]) -> RecordedRun {
        let ev = |(i, (kind, stage)): (usize, &(&str, &str))| {
            serde_json::from_value(json!({
                "seq": i + 1, "at_ms": i, "kind": kind, "stage_id": stage,
                "flow_version": format!("1.0.{i}"),
            }))
            .expect("event")
        };
        RecordedRun {
            flow_id: "f".into(),
            events: kinds.iter().enumerate().map(ev).collect(),
        }
    }

    #[test]
    fn runs_differ_only_where_they_went_another_way() {
        let a = run(&[
            ("run.started", "a"),
            ("stage.changed", "b"),
            ("stage.changed", "c"),
            ("run.finished", "c"),
        ]);
        assert!(compare(from_ref(&a), from_ref(&a)).is_empty());
        let b = run(&[
            ("run.started", "a"),
            ("stage.changed", "x"),
            ("stage.changed", "c"),
            ("run.finished", "c"),
        ]);
        let d = compare(from_ref(&a), from_ref(&b));
        let sides: Vec<_> = d.iter().map(|x| (x.only_in, x.seq)).collect();
        assert_eq!(sides, [("recorded", 2), ("replayed", 2)]);

        // A recording that stopped early: what follows is not a difference.
        let cut = |r: &RecordedRun, n: usize| RecordedRun {
            flow_id: r.flow_id.clone(),
            events: r.events[..n].to_vec(),
        };
        assert!(compare(&[cut(&a, 2)], from_ref(&a)).is_empty());
        let d = compare(&[cut(&a, 2)], &[b]);
        assert!(d.iter().any(|x| x.only_in == "recorded" && x.seq == 2));
    }

    #[test]
    fn unreadable_recordings_are_refused() {
        for bad in ["", "{}", "[]", "not json", r#"{"schema":"other.v1"}"#] {
            assert!(Recording::parse(bad).is_err(), "{bad:?}");
        }
    }
}
