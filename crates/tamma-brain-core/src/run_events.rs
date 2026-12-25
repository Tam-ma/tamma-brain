//! Per-run lifecycle events for pack-engine runs (`POST /v1/workflows/events`).
//!
//! These functions only *derive* events from a request and the engine's
//! decision. Where events are kept is the host's choice: the Lite Worker
//! writes them to the seat's Durable Object, so any number of Worker
//! instances see one ordered log. Each event is paired with the run it belongs
//! to (a fan-out also starts child runs). `seq` is assigned by the store.

use tamma_brain_protocol::{
    ActionOutcome, Decision, HaltCode, NextStepRequest, RespondRequest, ResumeState, RunEnding,
    RunEvent, RunOutcome, StartRunResponse,
};

use crate::engine::Advanced;

/// Every event kind a pack-engine run can record. The flow catalog exports
/// this list; `event` refuses any other kind in debug builds.
pub const EVENT_KINDS: &[&str] = &[
    "run.started",
    "stage.changed",
    "action.outcome",
    "run.resumed",
    "run.continued",
    "run.awaiting_human",
    "run.human_wait_expired",
    "run.finished",
];

/// An event and the run id it is recorded under.
pub type RunScopedEvent = (String, RunEvent);

/// The flow version a run is pinned to; stamped on each of its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowRef {
    pub flow_id: String,
    pub flow_version: String,
    pub pack_version: String,
}

impl FlowRef {
    pub fn of(claims: &crate::token::RunClaims) -> Self {
        Self {
            flow_id: claims.workflow_id.clone(),
            flow_version: claims.workflow_version.clone(),
            pack_version: claims.pack_version.clone(),
        }
    }

    fn stamp(&self, ev: &mut RunEvent) {
        ev.flow_id = Some(self.flow_id.clone());
        ev.flow_version = Some(self.flow_version.clone());
        ev.pack_version = Some(self.pack_version.clone());
    }
}

fn event(kind: &str, now_ms: u64, f: impl FnOnce(&mut RunEvent)) -> RunEvent {
    debug_assert!(EVENT_KINDS.contains(&kind), "unlisted event kind {kind}");
    let mut ev = RunEvent {
        flow_id: None,
        flow_version: None,
        pack_version: None,
        acceptance: None,
        origin: None,
        seq: 0,
        at_ms: now_ms,
        kind: kind.into(),
        stage_id: None,
        from_stage: None,
        to_stage: None,
        action_key: None,
        action_outcome: None,
        wait_id: None,
        choice: None,
        answered_by: None,
        outcome: None,
        reason_code: None,
    };
    f(&mut ev);
    ev
}

pub fn outcome_str(o: RunOutcome) -> &'static str {
    match o {
        RunOutcome::Succeeded => "succeeded",
        RunOutcome::NotDelivered => "not_delivered",
        RunOutcome::Escalated => "escalated",
        RunOutcome::Halted => "halted",
        RunOutcome::WaitExpired => "wait_expired",
    }
}

pub fn halt_code_str(c: HaltCode) -> &'static str {
    match c {
        HaltCode::StepBudgetExhausted => "step_budget_exhausted",
        HaltCode::RunExpired => "run_expired",
        HaltCode::PolicyViolation => "policy_violation",
        HaltCode::WaitExpired => "wait_expired",
        HaltCode::Cancelled => "cancelled",
    }
}

pub fn action_outcome_str(o: ActionOutcome) -> &'static str {
    match o {
        ActionOutcome::Done => "done",
        ActionOutcome::NeedsApproval => "needs_approval",
        ActionOutcome::Denied => "denied",
        ActionOutcome::NothingToDo => "nothing_to_do",
    }
}

/// How a run ended, for a caller that gets no token: `None` for a decision
/// that ends nothing.
pub fn how_it_ended(d: &Decision) -> (Option<RunEnding>, Option<String>) {
    match d {
        Decision::Complete(s) if s.outcome == Some(RunOutcome::NotDelivered) => {
            (Some(RunEnding::NotDelivered), None)
        }
        Decision::Complete(_) => (Some(RunEnding::Complete), None),
        Decision::Escalate(e) => (Some(RunEnding::Escalate), Some(e.reason_code.clone())),
        Decision::Halt(h) => (Some(RunEnding::Halt), Some(halt_code_str(h.code).into())),
        _ => (None, None),
    }
}

/// The seat went on with the run after its computer lost the last answer.
pub fn on_continue(run_id: &str, flow: &FlowRef, stage: &str, now_ms: u64) -> Vec<RunScopedEvent> {
    let ev = event("run.continued", now_ms, |e| {
        e.stage_id = Some(stage.to_string());
    });
    stamped(flow, vec![(run_id.to_string(), ev)])
}

/// `run.started` and the first `stage.changed` of a new run of `flow_id`.
pub fn on_start(resp: &StartRunResponse, flow_id: &str, now_ms: u64) -> Vec<RunScopedEvent> {
    let flow = FlowRef {
        flow_id: flow_id.to_string(),
        flow_version: resp.workflow_version.clone(),
        pack_version: resp.pack_version.clone(),
    };
    let stage = resp.directive.stage_id.clone();
    stamped(
        &flow,
        vec![
            (
                resp.run_id.clone(),
                event("run.started", now_ms, |e| e.stage_id = Some(stage.clone())),
            ),
            (
                resp.run_id.clone(),
                event("stage.changed", now_ms, |e| {
                    e.stage_id = Some(stage.clone());
                    e.to_stage = Some(stage);
                }),
            ),
        ],
    )
}

/// Stamp `flow` on the events of its own run; children carry their own.
fn stamped(flow: &FlowRef, mut events: Vec<RunScopedEvent>) -> Vec<RunScopedEvent> {
    for (_, ev) in &mut events {
        if ev.flow_id.is_none() {
            flow.stamp(ev);
        }
    }
    events
}

/// Events for a successful `next-step`: the reported action outcome (deliver
/// stages) and what the decision implies.
pub fn on_advance(
    run_id: &str,
    flow: &FlowRef,
    from_stage: &str,
    req: &NextStepRequest,
    adv: &Advanced,
    now_ms: u64,
) -> Vec<RunScopedEvent> {
    let mut out = Vec::new();
    if let (Some(o), Some(k)) = (req.receipt.action_outcome, &req.receipt.action_key) {
        out.push((
            run_id.to_string(),
            event("action.outcome", now_ms, |e| {
                e.stage_id = Some(req.stage_id.clone());
                e.action_key = Some(k.clone());
                e.action_outcome = Some(action_outcome_str(o).into());
            }),
        ));
    }
    decision_events(&mut out, run_id, from_stage, adv, now_ms);
    stamped(flow, out)
}

/// Events for a successful `respond`. `wait_id` is the wait that was pending
/// before the call (if any).
pub fn on_respond(
    run_id: &str,
    flow: &FlowRef,
    from_stage: &str,
    wait_id: Option<String>,
    req: &RespondRequest,
    adv: &Advanced,
    now_ms: u64,
) -> Vec<RunScopedEvent> {
    let mut out = Vec::new();
    if !matches!(adv.response.decision, Decision::Halt(_)) {
        out.push((
            run_id.to_string(),
            event("run.resumed", now_ms, |e| {
                e.stage_id = Some(from_stage.to_string());
                e.wait_id = wait_id;
                e.choice = req.choice.clone();
                // As the client sent it: never filled in.
                e.answered_by = req.answered_by;
                e.reason_code = req.resume_state.map(|r| {
                    match r {
                        ResumeState::Suspended => "resume_suspended",
                        ResumeState::Interrupted => "resume_interrupted",
                    }
                    .into()
                });
            }),
        ));
    }
    decision_events(&mut out, run_id, from_stage, adv, now_ms);
    stamped(flow, out)
}

/// Events for a successful `cancel`.
pub fn on_cancel(
    run_id: &str,
    flow: &FlowRef,
    from_stage: &str,
    adv: &Advanced,
    now_ms: u64,
) -> Vec<RunScopedEvent> {
    let mut out = Vec::new();
    decision_events(&mut out, run_id, from_stage, adv, now_ms);
    stamped(flow, out)
}

fn stage_changed(out: &mut Vec<RunScopedEvent>, run_id: &str, from: &str, to: &str, now_ms: u64) {
    if from != to {
        out.push((
            run_id.to_string(),
            event("stage.changed", now_ms, |e| {
                e.stage_id = Some(to.to_string());
                e.from_stage = Some(from.to_string());
                e.to_stage = Some(to.to_string());
            }),
        ));
    }
}

fn decision_events(
    out: &mut Vec<RunScopedEvent>,
    run_id: &str,
    from_stage: &str,
    adv: &Advanced,
    now_ms: u64,
) {
    let finished = |outcome: RunOutcome, stage: Option<String>, reason: Option<String>| {
        (
            run_id.to_string(),
            event("run.finished", now_ms, |e| {
                e.stage_id = stage;
                e.outcome = Some(outcome_str(outcome).into());
                e.reason_code = reason;
            }),
        )
    };
    match &adv.response.decision {
        Decision::Execute(d) => stage_changed(out, run_id, from_stage, &d.stage_id, now_ms),
        Decision::SpawnSubWorkflows(sp) => {
            stage_changed(out, run_id, from_stage, &sp.stage_id, now_ms);
            for ch in &sp.children {
                out.push((
                    ch.child_run_id.clone(),
                    event("run.started", now_ms, |e| {
                        e.stage_id = Some(ch.directive.stage_id.clone());
                        FlowRef {
                            flow_id: ch.workflow_id.clone(),
                            flow_version: ch.directive.workflow_version.clone(),
                            pack_version: ch.directive.pack_version.clone(),
                        }
                        .stamp(e);
                    }),
                ));
            }
        }
        Decision::AwaitHuman(w) => out.push((
            run_id.to_string(),
            event("run.awaiting_human", now_ms, |e| {
                e.stage_id = Some(w.stage_id.clone());
                e.wait_id = Some(w.wait_id.clone());
                e.action_key = w.action_key.clone();
                e.reason_code = w.reason_code.clone();
            }),
        )),
        Decision::Complete(sum) => out.push(finished(
            sum.outcome.unwrap_or(RunOutcome::Succeeded),
            Some(from_stage.to_string()),
            None,
        )),
        Decision::Escalate(esc) => out.push(finished(
            RunOutcome::Escalated,
            Some(esc.stage_id.clone()),
            Some(esc.reason_code.clone()),
        )),
        Decision::Halt(h) => {
            if h.code == HaltCode::WaitExpired {
                out.push((
                    run_id.to_string(),
                    event("run.human_wait_expired", now_ms, |e| {
                        e.stage_id = Some(from_stage.to_string());
                        e.reason_code = Some("human_wait_expired".into());
                    }),
                ));
            }
            let outcome = if h.code == HaltCode::WaitExpired {
                RunOutcome::WaitExpired
            } else {
                RunOutcome::Halted
            };
            out.push(finished(outcome, None, Some(halt_code_str(h.code).into())));
        }
    }
}

#[cfg(test)]
mod flow_ref_tests {
    use crate::sample;
    use std::sync::Arc;

    use tamma_brain_protocol::{IssueContext, StartRunRequest};

    use super::*;
    use crate::{auth::AuthContext, engine::Engine, token::TokenCodec, watermark::Watermarker};

    #[test]
    fn every_event_carries_the_flow_and_version_its_run_is_pinned_to() {
        let reg = Arc::new(sample::registry(1).expect("packs"));
        let e = Engine::new(reg, TokenCodec::generate(1), Watermarker::generate());
        let auth = AuthContext {
            tenant_id: "t".into(),
            seat_id: "s".into(),
            device_id: "d".into(),
            pool: tamma_brain_protocol::CellPool::Desktop,
            seat_tier: tamma_brain_protocol::SeatTier::Pro,
            test_seat: false,
        };
        let req = StartRunRequest {
            capabilities: Some(vec![
                tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS.into()
            ]),
            run_context: None,
            workflow_id: "sample-main".into(),
            issue: IssueContext {
                assumptions: None,
                title: "Fix the login timeout bug".into(),
                summary: String::new(),
                labels: vec![],
                language: None,
            },
            client_request_id: None,
            protocol_version: Some("v2".into()),
            inputs: None,
            measured_failure: None,
        };
        let resp = e.start_run(&auth, &req, 1).expect("start");
        let evs = on_start(&resp, "sample-main", 1);
        assert_eq!(evs.len(), 2);
        for (_, ev) in &evs {
            assert_eq!(ev.flow_id.as_deref(), Some("sample-main"));
            assert_eq!(
                ev.flow_version.as_deref(),
                Some(resp.workflow_version.as_str())
            );
            assert_eq!(ev.pack_version.as_deref(), Some(resp.pack_version.as_str()));
        }
        // From a run's claims, for later events.
        let claims = e.open_bound(&auth, &resp.run_token, 2).expect("open");
        let flow = FlowRef::of(&claims);
        assert_eq!(flow.flow_id, "sample-main");
        assert_eq!(flow.flow_version, resp.workflow_version);
        assert_eq!(flow.pack_version, resp.pack_version);
        let adv = e.cancel(claims, 3).expect("cancel");
        let evs = on_cancel(&resp.run_id, &flow, "outline", &adv, 3);
        assert!(!evs.is_empty());
        assert!(evs
            .iter()
            .all(|(_, ev)| ev.flow_id.as_deref() == Some("sample-main")));
    }
}
