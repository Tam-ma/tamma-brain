//! The headless flow runner: one playbook, start to finish, on a local Lite
//! gateway (`docs/FLOW-RUNNER.md`).
//!
//! The gateway is the Worker Lite runs in production, so routing, retries,
//! waits and limits are the engine's own. The runner plays the client. It
//! never carries out an action: each one is answered with a stub, a scripted
//! receipt or a recorded one.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{mpsc::Receiver, Arc},
};

use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tamma_brain_core::{
    catalog::{outcome, outcome_name},
    engine::{auto_may_answer, auto_may_choose, classify, WaitPlace},
    pack::{CompiledPack, CompiledStage, CompiledWorkflow},
    requires::GATEWAY_VERSION,
    run_events::{halt_code_str, outcome_str},
};
use tamma_brain_protocol::{
    AwaitHumanDirective, ChildOutcome, Decision, IssueContext, NextStepResponse, RunEventsResponse,
    SpawnSubWorkflows, StartRunResponse, StepDirective, StepReceipt, CAPABILITY_OPTIONAL_MAX_TURNS,
};

pub mod cli;
pub mod gateway;
pub mod replay;
pub mod script;
pub mod supervisor;

use replay::RecordedRun;
use script::{default_answer, receipt_for, Answer, Script, ABORT, CANCEL};

/// Schema of every output line. A change that breaks readers gets a new one.
pub const SCHEMA: &str = "tamma.flow-runner.v1";
pub const DEFAULT_MAX_STEPS: u32 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    DryRun,
    Sandbox,
    Replay,
}

impl Mode {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "dry-run" => Self::DryRun,
            "sandbox" => Self::Sandbox,
            "replay" => Self::Replay,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::DryRun => "dry-run",
            Self::Sandbox => "sandbox",
            Self::Replay => "replay",
        }
    }
}

/// Why a run stopped before the flow ended it.
#[derive(Debug, PartialEq)]
pub enum Stop {
    /// `abort`, or the control input closed while the run was paused.
    Aborted,
    /// The script aborted the run, as a recording of an aborted run does.
    Scripted,
    /// The pack needs a newer gateway, or engine, than it was to run on.
    NeedsGateway {
        tag: String,
        engine: u32,
        gateway: String,
    },
    Failed {
        code: String,
        message: String,
    },
}

impl Stop {
    pub fn failed(code: &str, message: impl Into<String>) -> Self {
        Self::Failed {
            code: code.into(),
            message: message.into(),
        }
    }
}

fn local(e: String) -> Stop {
    Stop::failed("RUNNER.GATEWAY", e)
}

/// Pausing before stages, steered by lines: `resume`, `step`, `pause`, `abort`
/// and `breakpoints [stage,...]`. Orders are kept in order, so it makes no
/// difference whether they come before or during a pause: `resume` and `step`
/// each end one pause. Only `abort` does not wait its turn.
#[derive(Default)]
pub struct Control {
    pub breakpoints: BTreeSet<String>,
    /// Pause before every stage.
    pub step: bool,
    pub input: Option<Receiver<String>>,
    /// Orders read but not yet carried out.
    pub queue: VecDeque<String>,
}

/// Whether a control line says to stop.
pub fn is_abort(line: &str) -> bool {
    matches!(Command::parse(line), Some(Command::Abort))
}

enum Command {
    Resume,
    Step,
    Pause,
    Abort,
    Breakpoints(BTreeSet<String>),
}

impl Command {
    fn parse(line: &str) -> Option<Self> {
        let (word, rest) = line.trim().split_once(' ').unwrap_or((line.trim(), ""));
        Some(match (word, rest.is_empty()) {
            ("resume", true) => Self::Resume,
            ("step", true) => Self::Step,
            ("pause", true) => Self::Pause,
            ("abort", true) => Self::Abort,
            ("breakpoints", _) => Self::Breakpoints(stage_list(rest)),
            _ => return None,
        })
    }
}

/// `a,b c` as a set.
pub fn stage_list(s: &str) -> BTreeSet<String> {
    s.split([',', ' '])
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

pub struct Options<'a> {
    pub mode: Mode,
    pub pack: &'a CompiledPack,
    pub workflow: &'a str,
    pub issue: IssueContext,
    pub script: Script,
    pub control: Control,
    /// The engine version the gateway runs as.
    pub engine: u32,
    pub max_steps: u32,
}

/// How the root run ended.
#[derive(Debug)]
pub struct Finished {
    pub outcome: String,
    /// Every run's events: the root first, then children as they started.
    pub runs: Vec<RecordedRun>,
}

/// Sends one signed-in request to the gateway: path and body in, status and
/// body out.
pub type Post<'a> = &'a mut dyn FnMut(&str, &Value) -> Result<(u16, Value), String>;
/// Takes each output line.
pub type Emit<'a> = &'a mut dyn FnMut(&Value) -> Result<(), Stop>;

/// The fields every line starts with.
pub fn envelope(flow: Option<(&str, &str)>, engine: u32) -> Value {
    let mut v = json!({"schema": SCHEMA, "engine": engine});
    if let Some((id, version)) = flow {
        v["flow_id"] = id.into();
        v["flow_version"] = version.into();
    }
    v
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(a), Value::Object(b)) = (into.as_object_mut(), from) {
        a.extend(b.into_iter().filter(|(_, v)| !v.is_null()));
    }
}

struct Run {
    index: usize,
    run_id: String,
    parent: Option<String>,
    flow: Arc<CompiledWorkflow>,
    token: String,
    last_seq: u32,
    steps: u32,
}

impl Run {
    fn stage(&self, id: &str) -> Result<&CompiledStage, Stop> {
        let found = self.flow.stages.iter().find(|s| s.stage_id == id);
        found.ok_or_else(|| local(format!("the gateway named an unknown stage {id}")))
    }
}

struct Runner<'a> {
    post: Post<'a>,
    emit: Emit<'a>,
    pack: &'a CompiledPack,
    mode: Mode,
    script: Script,
    control: Control,
    engine: u32,
    max_steps: u32,
    steps: u32,
    visits: BTreeMap<(usize, String), u32>,
    runs: Vec<RecordedRun>,
    /// The root run's latest token, to cancel it with.
    root_token: String,
}

/// Run `o.workflow` to its end, writing the event stream to `emit`.
pub fn run(o: Options<'_>, post: Post<'_>, emit: Emit<'_>) -> Result<Finished, Stop> {
    let flow = flow_of(o.pack, o.workflow)?;
    let mut r = Runner {
        post,
        emit,
        pack: o.pack,
        mode: o.mode,
        script: o.script,
        control: o.control,
        engine: o.engine,
        max_steps: o.max_steps,
        steps: 0,
        visits: BTreeMap::new(),
        runs: Vec::new(),
        root_token: String::new(),
    };
    let body = json!({
        "workflow_id": o.workflow, "issue": o.issue, "protocol_version": "v2",
        "capabilities": [CAPABILITY_OPTIONAL_MAX_TURNS],
    });
    let start: StartRunResponse = r.call("/v1/workflows/start", &body)?;
    r.root_token = start.run_token.clone();
    let mut root = Run {
        index: 0,
        run_id: start.run_id,
        parent: None,
        flow,
        token: start.run_token,
        last_seq: 0,
        steps: 0,
    };
    let end = r
        .begin(&mut root)
        .and_then(|()| r.drive(&mut root, Decision::Execute(start.directive)));
    match end {
        Ok(outcome) => Ok(Finished {
            outcome: outcome.1,
            runs: r.runs,
        }),
        Err(stop) => {
            // Say how the run ended, unless nobody is reading any more.
            let body = json!({"run_token": r.root_token});
            if let Ok(end) = r.call::<NextStepResponse>("/v1/workflows/cancel", &body) {
                root.token = end.run_token;
                let _ = r.relay(&mut root);
                let _ = r.finished(&root, "halted", Some("cancelled".into()));
                if stop == Stop::Scripted {
                    return Ok(Finished {
                        outcome: "halted".into(),
                        runs: r.runs,
                    });
                }
            }
            Err(stop)
        }
    }
}

fn flow_of(pack: &CompiledPack, id: &str) -> Result<Arc<CompiledWorkflow>, Stop> {
    let found = pack.workflows.get(id).cloned();
    found.ok_or_else(|| Stop::failed("RUNNER.USAGE", format!("no playbook {id} in the pack")))
}

impl Runner<'_> {
    fn call<T: DeserializeOwned>(&mut self, path: &str, body: &Value) -> Result<T, Stop> {
        let (status, v) = (self.post)(path, body).map_err(local)?;
        if status != 200 {
            let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            return Err(Stop::Failed {
                code: match text("code") {
                    c if c.is_empty() => format!("HTTP.{status}"),
                    c => c,
                },
                message: text("message"),
            });
        }
        serde_json::from_value(v).map_err(|e| local(format!("{path}: {e}")))
    }

    fn line(&mut self, run: &Run, kind: &str, body: Value) -> Result<(), Stop> {
        let flow = (run.flow.workflow_id.as_str(), run.flow.version.as_str());
        let mut v = envelope(Some(flow), self.engine);
        v["type"] = kind.into();
        v["run_id"] = run.run_id.as_str().into();
        merge(&mut v, json!({"parent_run_id": run.parent}));
        merge(&mut v, body);
        (self.emit)(&v)
    }

    fn begin(&mut self, run: &mut Run) -> Result<(), Stop> {
        run.index = self.runs.len();
        self.runs.push(RecordedRun::new(&run.flow.workflow_id));
        let about = json!({
            "mode": self.mode.name(),
            "title": run.flow.title,
            "pack_version": self.pack.version_tag,
            "gateway": GATEWAY_VERSION,
            "requires": run.flow.requires,
        });
        self.line(run, "run.started", about)?;
        self.relay(run)
    }

    fn finished(&mut self, run: &Run, outcome: &str, reason: Option<String>) -> Result<(), Stop> {
        let mut body = json!({"outcome": outcome, "reason_code": reason, "steps": run.steps});
        if run.parent.is_none() {
            let unused = self.script.unused().into_iter();
            body["unused_receipts"] = unused
                .map(|(kind, key, n)| json!({"kind": kind, "key": key, "count": n}))
                .collect();
        }
        self.line(run, "run.finished", body)
    }

    /// Pass the gateway's new events for this run on, as it recorded them.
    fn relay(&mut self, run: &mut Run) -> Result<(), Stop> {
        let body = json!({"run_token": run.token, "after_seq": run.last_seq});
        let r: RunEventsResponse = self.call("/v1/workflows/events", &body)?;
        for ev in r.events {
            run.last_seq = ev.seq;
            self.line(run, "engine.event", json!({"event": ev}))?;
            self.runs[run.index].push_event(ev);
        }
        Ok(())
    }

    /// Send a request that moves the run on, and pass its events on.
    fn advance(&mut self, run: &mut Run, path: &str, mut body: Value) -> Result<Decision, Stop> {
        body["run_token"] = run.token.as_str().into();
        let r: NextStepResponse = self.call(path, &body)?;
        run.token = r.run_token;
        if run.parent.is_none() {
            self.root_token = run.token.clone();
        }
        Ok(r.decision)
    }

    /// Follow the run's decisions until it ends.
    fn drive(&mut self, run: &mut Run, mut d: Decision) -> Result<(ChildOutcome, String), Stop> {
        loop {
            d = match d {
                Decision::Execute(x) => self.execute(run, x)?,
                Decision::SpawnSubWorkflows(x) => self.fan_out(run, x)?,
                Decision::AwaitHuman(w) => {
                    self.line(
                        run,
                        "wait.started",
                        json!({"stage_id": w.stage_id, "wait": w}),
                    )?;
                    let scripted = self.script.wait(&run.flow.workflow_id, &w.stage_id);
                    let source = self.source(scripted.is_some());
                    let a = scripted.unwrap_or_else(|| default_answer(&w));
                    let next = if a.choice == CANCEL {
                        self.advance(run, "/v1/workflows/cancel", json!({}))?
                    } else {
                        let by = answered_by(Some(&*run.flow), &w, &a.choice);
                        let mut body = json!({
                            "wait_id": w.wait_id, "choice": a.choice, "answer": a.answer,
                            "answered_by": by,
                        });
                        match self.advance(run, "/v1/workflows/respond", body.clone()) {
                            // Lite judged it the person's (the runner cannot see
                            // the run's loop count): the script stands for the
                            // person, so it answers once more as them. Only for
                            // that refusal, and only once.
                            Err(e) if by == "auto" && asks_for_a_person(&e) => {
                                body["answered_by"] = "user".into();
                                let next = self.advance(run, "/v1/workflows/respond", body)?;
                                let message = format!(
                                    "Lite asked for a person's answer at {} ({}); answered as user",
                                    w.stage_id, a.choice
                                );
                                self.line(
                                    run,
                                    "wait.answered_as_user",
                                    json!({"stage_id": w.stage_id, "choice": a.choice,
                                           "message": message}),
                                )?;
                                next
                            }
                            r => r?,
                        }
                    };
                    let mut line = json!({
                        "stage_id": w.stage_id, "choice": a.choice, "answer": a.answer,
                        "source": source,
                    });
                    merge(&mut line, decision_fields(&next));
                    self.line(run, "wait.answered", line)?;
                    self.relay(run)?;
                    next
                }
                Decision::Complete(x) => {
                    let name = x.outcome.map_or("succeeded", outcome_str);
                    self.finished(run, name, None)?;
                    return Ok((ChildOutcome::Completed, name.into()));
                }
                Decision::Escalate(x) => {
                    self.finished(run, "escalated", Some(x.reason_code))?;
                    return Ok((ChildOutcome::Escalated, "escalated".into()));
                }
                Decision::Halt(x) => {
                    self.finished(run, "halted", Some(halt_code_str(x.code).into()))?;
                    return Ok((ChildOutcome::Halted, "halted".into()));
                }
            };
        }
    }

    fn source(&self, scripted: bool) -> &'static str {
        match (scripted, self.mode) {
            (false, _) => "stub",
            (true, Mode::Replay) => "recorded",
            (true, _) => "scripted",
        }
    }

    /// Announce a stage, with what it was given, and pause there if asked to.
    fn enter(&mut self, run: &mut Run, stage: &CompiledStage, inputs: Value) -> Result<u32, Stop> {
        let key = (run.index, stage.stage_id.clone());
        let visit = self.visits.entry(key).or_default();
        *visit += 1;
        let visit = *visit;
        let mut body = json!({
            "stage_id": stage.stage_id, "title": stage.title, "kind": stage.kind, "visit": visit,
        });
        body["inputs"] = inputs;
        self.line(run, "stage.started", body)?;
        self.steps += 1;
        run.steps += 1;
        let (stop, source) = if self.steps > self.max_steps {
            let m = format!("stopped after {} stages (--max-steps)", self.max_steps);
            (Stop::failed("RUNNER.MAX_STEPS", m), "limit")
        } else {
            match self.pause(run, &stage.stage_id) {
                Ok(()) => return Ok(visit),
                Err(Stop::Aborted) => (Stop::Aborted, "control"),
                Err(e) => return Err(e),
            }
        };
        // The stage it ended at, so that a replay can end there too.
        let line = json!({"visit": visit, "source": source});
        self.stage_finished(run, &stage.stage_id, ABORT, line)?;
        Err(stop)
    }

    fn stage_finished(&mut self, run: &Run, stage: &str, o: &str, line: Value) -> Result<(), Stop> {
        self.runs[run.index].push_outcome(stage, o);
        let mut body = json!({"stage_id": stage, "outcome": o});
        merge(&mut body, line);
        self.line(run, "stage.finished", body)
    }

    fn pause(&mut self, run: &Run, stage: &str) -> Result<(), Stop> {
        while let Some(line) = self
            .control
            .input
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.take_order(line)?;
        }
        // What was sent up to the next order that ends a pause.
        while let Some(line) = self.control.queue.front().cloned() {
            match Command::parse(&line) {
                Some(Command::Resume | Command::Step) => break,
                other => self.obey(run, &line, other)?,
            }
            self.control.queue.pop_front();
        }
        let own = format!("{}/{stage}", run.flow.workflow_id);
        let at = |b: &BTreeSet<String>| b.contains(stage) || b.contains(&own);
        let reason = match (self.control.step, at(&self.control.breakpoints)) {
            (_, true) => "breakpoint",
            (true, _) => "step",
            _ => return Ok(()),
        };
        self.line(
            run,
            "stage.paused",
            json!({"stage_id": stage, "reason": reason}),
        )?;
        loop {
            while let Some(line) = self.control.queue.pop_front() {
                match Command::parse(&line) {
                    Some(Command::Resume) => {
                        self.control.step = false;
                        return Ok(());
                    }
                    Some(Command::Step) => {
                        self.control.step = true;
                        return Ok(());
                    }
                    other => self.obey(run, &line, other)?,
                }
            }
            let line = self.control.input.as_ref().and_then(|rx| rx.recv().ok());
            self.take_order(line.ok_or(Stop::Aborted)?)?;
        }
    }

    fn take_order(&mut self, line: String) -> Result<(), Stop> {
        if is_abort(&line) {
            return Err(Stop::Aborted);
        }
        self.control.queue.push_back(line);
        Ok(())
    }

    /// Carry out an order that does not end a pause.
    fn obey(&mut self, run: &Run, line: &str, order: Option<Command>) -> Result<(), Stop> {
        match order {
            Some(Command::Breakpoints(b)) => self.control.breakpoints = b,
            Some(Command::Pause) => self.control.step = true,
            Some(Command::Abort) => return Err(Stop::Aborted),
            Some(Command::Resume | Command::Step) => {}
            None => self.line(run, "control.rejected", json!({"line": line}))?,
        }
        Ok(())
    }

    fn execute(&mut self, run: &mut Run, d: StepDirective) -> Result<Decision, Stop> {
        let stage = run.stage(&d.stage_id)?.clone();
        let inputs = json!({
            "step_seq": d.step_seq, "role": d.role, "tier": d.recommended_tier,
            "brief": d.compiled_brief, "acceptance_checks": d.acceptance_checks,
            "exact_calls": d.exact_calls, "max_retries": d.max_retries,
        });
        let visit = self.enter(run, &stage, inputs)?;
        let scripted = self.script.step(&run.flow.workflow_id, &stage);
        let source = self.source(scripted.is_some());
        let answer =
            scripted.unwrap_or_else(|| Answer::Receipt(Box::new(receipt_for(&stage, "pass"))));
        let next = self.answer(run, &stage, d.step_seq, visit, source, answer)?;
        let again = matches!(&next, Decision::Execute(x) if x.stage_id == stage.stage_id);
        if !again {
            self.script.left_stage();
        }
        self.relay(run)?;
        Ok(next)
    }

    /// Send the answer to a stage, and say what came of it.
    fn answer(
        &mut self,
        run: &mut Run,
        stage: &CompiledStage,
        step_seq: u32,
        visit: u32,
        source: &str,
        answer: Answer,
    ) -> Result<Decision, Stop> {
        let mut line = json!({"visit": visit, "source": source});
        let (o, next) = match answer {
            Answer::Abort => {
                self.stage_finished(run, &stage.stage_id, ABORT, line)?;
                return Err(Stop::Scripted);
            }
            Answer::Cancel => {
                let next = self.advance(run, "/v1/workflows/cancel", json!({}))?;
                (CANCEL, next)
            }
            Answer::Receipt(r) => {
                line["receipt"] = json!(r);
                let r: &StepReceipt = &r;
                let body = json!({
                    "step_seq": step_seq, "stage_id": stage.stage_id, "receipt": r,
                });
                let next = self.advance(run, "/v1/workflows/next-step", body)?;
                (outcome_name(&classify(stage, r, true)), next)
            }
        };
        merge(&mut line, decision_fields(&next));
        self.stage_finished(run, &stage.stage_id, o, line)?;
        Ok(next)
    }

    /// Run the children one after the other, then report them to the parent.
    fn fan_out(&mut self, run: &mut Run, sp: SpawnSubWorkflows) -> Result<Decision, Stop> {
        let stage = run.stage(&sp.stage_id)?.clone();
        let children: Vec<Value> = sp
            .children
            .iter()
            .map(|c| {
                json!({
                    "run_id": c.child_run_id, "flow_id": c.workflow_id,
                    "flow_version": c.directive.workflow_version, "role": c.role,
                })
            })
            .collect();
        let inputs = json!({"await_all": sp.await_all, "children": children});
        let visit = self.enter(run, &stage, inputs)?;
        let scripted = self.script.step(&run.flow.workflow_id, &stage);
        if let Some(a @ (Answer::Cancel | Answer::Abort)) = scripted {
            let source = self.source(true);
            let next = self.answer(run, &stage, sp.step_seq, visit, source, a)?;
            self.relay(run)?;
            return Ok(next);
        }
        let mut done = Vec::new();
        let mut proofs = Vec::new();
        for c in sp.children {
            let mut child = Run {
                index: 0,
                run_id: c.child_run_id.clone(),
                parent: Some(run.run_id.clone()),
                flow: flow_of(self.pack, &c.workflow_id)?,
                token: c.child_run_token,
                last_seq: 0,
                steps: 0,
            };
            self.begin(&mut child)?;
            let (outcome, _) = self.drive(&mut child, Decision::Execute(c.directive))?;
            done.push(json!({"run_id": c.child_run_id, "outcome": outcome}));
            proofs.push(json!({
                "child_run_id": c.child_run_id, "outcome": outcome,
                "completion_proof": child.token,
            }));
        }
        let body = json!({
            "step_seq": sp.step_seq, "stage_id": sp.stage_id,
            "receipt": {"status": "succeeded", "child_summaries": proofs},
        });
        let next = self.advance(run, "/v1/workflows/next-step", body)?;
        let passed = done.iter().all(|c| c["outcome"] == "completed");
        let o = if passed { outcome::PASS } else { outcome::FAIL };
        let mut line = json!({"visit": visit, "source": "children", "children": done});
        merge(&mut line, decision_fields(&next));
        self.stage_finished(run, &sp.stage_id, o, line)?;
        self.relay(run)?;
        Ok(next)
    }
}

/// What the engine decided next.
fn decision_fields(d: &Decision) -> Value {
    let (kind, stage) = match d {
        Decision::Execute(x) => ("execute", Some(&x.stage_id)),
        Decision::SpawnSubWorkflows(x) => ("spawn_sub_workflows", Some(&x.stage_id)),
        Decision::AwaitHuman(x) => ("await_human", Some(&x.stage_id)),
        Decision::Complete(_) => ("complete", None),
        Decision::Escalate(_) => ("escalate", None),
        Decision::Halt(_) => ("halt", None),
    };
    json!({"decision": kind, "next_stage": stage})
}

/// Who the runner answers `choice` at wait `w` as. It plays the person:
/// where Lite refuses `answered_by: auto` ([`auto_may_answer`]) it answers as
/// `user`, and every other choice as the Desktop gives it on its own. The
/// run's loop and retry counts and its depth are in its sealed token, out of
/// the runner's sight, so they are taken as `0`: a route past `max_loops` or
/// `max_retries` is found by Lite's refusal instead ([`asks_for_a_person`]).
fn answered_by(
    flow: Option<&CompiledWorkflow>,
    w: &AwaitHumanDirective,
    choice: &str,
) -> &'static str {
    let reason = w.reason_code.as_deref().unwrap_or_default();
    let at = flow.and_then(|f| {
        let i = f.stages.iter().position(|s| s.stage_id == w.stage_id)?;
        Some((f, u16::try_from(i).ok()?))
    });
    let may = match at {
        Some((f, i)) => {
            let at = WaitPlace {
                stage_idx: i,
                loop_count: 0,
                retry_count: 0,
                depth: 0,
                is_v2: true,
            };
            auto_may_answer(f, at, w.kind, reason, choice)
        }
        None => auto_may_choose(w.kind, reason, choice),
    };
    if may {
        "auto"
    } else {
        "user"
    }
}

/// Whether Lite refused an answer as the person's (`approval_requires_user`).
fn asks_for_a_person(e: &Stop) -> bool {
    matches!(e, Stop::Failed { code, message }
        if code == "bad_request"
            && message.strip_prefix("bad request: ")
                == Some(tamma_brain_protocol::CELL_ERROR_APPROVAL_REQUIRES_USER))
}

#[cfg(test)]
mod answered_by_tests {
    use tamma_brain_protocol::HumanWaitKind;

    use super::*;

    fn wait(kind: HumanWaitKind, reason: &str) -> AwaitHumanDirective {
        serde_json::from_value(json!({
            "wait_id": "w", "step_seq": 1, "stage_id": "s", "kind": kind,
            "reason_code": reason, "question": "q?", "options": [], "expires_at_ms": 0,
        }))
        .expect("wait")
    }

    #[test]
    fn the_person_answers_what_lite_refuses_from_auto() {
        use HumanWaitKind::*;
        let unverified = wait(Escalation, "change_unverified");
        assert_eq!(answered_by(None, &unverified, "reverify"), "user");
        assert_eq!(answered_by(None, &unverified, "use_fallback"), "user");
        assert_eq!(answered_by(None, &unverified, "abort"), "user");
        let review = wait(Escalation, "review_approval_unknown");
        assert_eq!(answered_by(None, &review, "approve"), "user");
        assert_eq!(answered_by(None, &review, "request_changes"), "auto");
        let approval = wait(ActionApproval, "action_needs_approval");
        for c in ["approve", "deny", "abort"] {
            assert_eq!(answered_by(None, &approval, c), "user", "{c}");
        }
        let blocked = wait(Escalation, "blocked");
        for c in ["retry", "resume"] {
            assert_eq!(answered_by(None, &blocked, c), "auto", "{c}");
        }
        // An answer that resets or goes past a spent limit.
        for (reason, c) in [
            ("retries_exhausted", "retry"),
            ("loop_budget_exhausted", "retry"),
            ("done_checks_failed", "repair"),
        ] {
            assert_eq!(
                answered_by(None, &wait(Escalation, reason), c),
                "user",
                "{reason}"
            );
        }
    }

    /// With the flow, a choice whose route halts the run is the person's
    /// from the start; the same choice routed back a stage stays `auto`.
    #[test]
    fn a_halting_route_is_the_persons() {
        let mut v: Value = serde_json::from_str(tamma_brain_core::sample::LATEST).expect("json");
        let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
        let mut review = wait(HumanWaitKind::Escalation, "review_approval_unknown");
        review.stage_id = "look".into();
        let flow = &pack.workflows["sample-main"];
        assert_eq!(answered_by(Some(flow), &review, "request_changes"), "auto");
        let stages = v["workflows"][0]["stages"].as_array_mut().expect("stages");
        let look = stages.iter_mut().find(|s| s["stage_id"] == "look");
        look.expect("look")["on_revise"] = json!("halt");
        let pack = CompiledPack::compile(&v.to_string(), &|_| None).expect("pack");
        let flow = &pack.workflows["sample-main"];
        assert_eq!(answered_by(Some(flow), &review, "request_changes"), "user");
    }
}
