//! What the runner answers for each step: scripted receipts, or stubs.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tamma_brain_core::{
    engine::{Outcome, PREMERGE_FAILED},
    pack::{CompiledPack, CompiledStage, StageKind},
};
use tamma_brain_protocol::{AwaitHumanDirective, StepReceipt};

pub const RECEIPTS_SCHEMA: &str = "tamma.flow-receipts.v1";

/// Outcomes an entry may name. `exhausted` fails the stage until its retries
/// are used up; `cancel` cancels the run there.
pub const OUTCOMES: &[&str] = &[
    "pass",
    "fail",
    "revise",
    "blocked",
    "exhausted",
    "review_approval_unknown",
    "needs_approval",
    "denied",
    "checks_failed",
    "cancel",
];

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageEntry {
    /// A receipt is made that has this outcome.
    Outcome(String),
    /// Sent as it is.
    Receipt(Box<StepReceipt>),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WaitAnswer {
    pub choice: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema: String,
    #[serde(default)]
    stages: BTreeMap<String, VecDeque<StageEntry>>,
    #[serde(default)]
    waits: BTreeMap<String, VecDeque<WaitAnswer>>,
}

/// Answers by stage, used in order: the nth visit to a stage takes its nth
/// entry. Keys are `stage` or, for one playbook only, `flow/stage`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Script {
    stages: BTreeMap<String, VecDeque<StageEntry>>,
    waits: BTreeMap<String, VecDeque<WaitAnswer>>,
}

/// The next step's answer.
pub enum Answer {
    Receipt(Box<StepReceipt>),
    Cancel,
}

fn take<T>(m: &mut BTreeMap<String, VecDeque<T>>, flow: &str, stage: &str) -> Option<T> {
    let own = format!("{flow}/{stage}");
    let found = m.get_mut(&own).and_then(VecDeque::pop_front);
    found.or_else(|| m.get_mut(stage).and_then(VecDeque::pop_front))
}

impl Script {
    /// Read a receipts file written for `pack`: a name the pack does not have
    /// is a mistake, not something to skip.
    pub fn parse(text: &str, pack: &CompiledPack) -> Result<Self, String> {
        let f: File = serde_json::from_str(text).map_err(|e| format!("receipts: {e}"))?;
        if f.schema != RECEIPTS_SCHEMA {
            return Err(format!("receipts: schema must be {RECEIPTS_SCHEMA}"));
        }
        for key in f.stages.keys().chain(f.waits.keys()) {
            if stages_named(pack, key).is_empty() {
                return Err(format!("receipts: no stage {key} in {}", pack.version_tag));
            }
        }
        for (key, entries) in &f.stages {
            for e in entries {
                let StageEntry::Outcome(o) = e else { continue };
                if !stages_named(pack, key).iter().any(|s| applies(s, o)) {
                    return Err(format!("receipts: {key} cannot have the outcome {o}"));
                }
            }
        }
        Ok(Self {
            stages: f.stages,
            waits: f.waits,
        })
    }

    pub fn push_stage(&mut self, flow: &str, stage: &str, entry: StageEntry) {
        let key = format!("{flow}/{stage}");
        self.stages.entry(key).or_default().push_back(entry);
    }

    pub fn push_wait(&mut self, flow: &str, stage: &str, answer: WaitAnswer) {
        let key = format!("{flow}/{stage}");
        self.waits.entry(key).or_default().push_back(answer);
    }

    /// The scripted answer for this visit, if there is one.
    pub fn step(&mut self, flow: &str, stage: &CompiledStage) -> Option<Answer> {
        match take(&mut self.stages, flow, &stage.stage_id)? {
            StageEntry::Receipt(r) => Some(Answer::Receipt(r)),
            StageEntry::Outcome(o) if o == "cancel" => Some(Answer::Cancel),
            StageEntry::Outcome(o) => {
                if o == "exhausted" {
                    let key = format!("{flow}/{}", stage.stage_id);
                    let q = self.stages.entry(key).or_default();
                    for _ in 0..stage.max_retries {
                        q.push_front(StageEntry::Outcome("fail".into()));
                    }
                }
                Some(Answer::Receipt(Box::new(receipt_for(stage, &o))))
            }
        }
    }

    pub fn wait(&mut self, flow: &str, stage: &str) -> Option<WaitAnswer> {
        take(&mut self.waits, flow, stage)
    }

    /// Entries no step or wait asked for, as `(kind, key, count)`.
    pub fn unused(&self) -> Vec<(&'static str, String, usize)> {
        let stages = self.stages.iter().map(|(k, q)| ("stage", k, q.len()));
        let waits = self.waits.iter().map(|(k, q)| ("wait", k, q.len()));
        stages
            .chain(waits)
            .filter(|(_, _, n)| *n > 0)
            .map(|(kind, k, n)| (kind, k.clone(), n))
            .collect()
    }
}

/// The stages `stage` or `flow/stage` names.
pub fn stages_named<'a>(pack: &'a CompiledPack, key: &str) -> Vec<&'a CompiledStage> {
    let (flow, stage) = match key.split_once('/') {
        Some((f, s)) => (Some(f), s),
        None => (None, key),
    };
    pack.workflows
        .values()
        .filter(|w| flow.map_or(true, |f| f == w.workflow_id))
        .flat_map(|w| &w.stages)
        .filter(|s| s.stage_id == stage)
        .collect()
}

fn applies(stage: &CompiledStage, outcome: &str) -> bool {
    match outcome {
        "cancel" => true,
        "pass" | "fail" | "blocked" | "revise" | "exhausted" => stage.kind != StageKind::Fanout,
        "review_approval_unknown" => stage.kind == StageKind::Review,
        "needs_approval" | "denied" | "checks_failed" => stage.kind == StageKind::Deliver,
        _ => false,
    }
}

/// The catalog's name of an outcome.
pub fn outcome_name(o: Outcome) -> &'static str {
    match o {
        Outcome::Pass => "pass",
        Outcome::Fail => "fail",
        Outcome::Revise => "revise",
        Outcome::Blocked => "blocked",
        Outcome::ReviewApprovalUnknown => "review_approval_unknown",
        Outcome::ActionNeedsApproval => "needs_approval",
        Outcome::DeliveryDenied => "denied",
        Outcome::ChecksFailed => "checks_failed",
    }
}

/// A receipt the engine classifies as `outcome` at `stage`.
pub fn receipt_for(stage: &CompiledStage, outcome: &str) -> StepReceipt {
    let action = stage.delivery_action.map(|a| a.action_key());
    let mut v = match outcome {
        "fail" | "exhausted" => json!({"status": "failed"}),
        "revise" => json!({"status": "needs_revision"}),
        "blocked" => json!({"status": "blocked"}),
        "checks_failed" => json!({"status": "failed", "notes": PREMERGE_FAILED}),
        _ => json!({"status": "succeeded"}),
    };
    if v["status"] == "succeeded" {
        let docs = stage.requires.documents.iter().map(|k| {
            let digest = tamma_brain_core::util::sha256(&[stage.stage_id.as_bytes()]);
            json!({
                "kind": k, "sha256": hex::encode(digest), "byte_len": 1,
                "summary": format!("stub output of {}", stage.stage_id),
            })
        });
        v["documents"] = docs.collect();
        v["tests_passed"] = true.into();
        v["lint_passed"] = true.into();
        if outcome != "review_approval_unknown" {
            v["review_approved"] = true.into();
        }
        if let Some(a) = action {
            v["action_key"] = a.into();
            v["action_outcome"] = match outcome {
                "needs_approval" => "needs_approval",
                "denied" => "denied",
                _ => "done",
            }
            .into();
        }
    }
    serde_json::from_value(v).expect("receipt shape")
}

/// The answer to a wait nothing is scripted for: go on, if that is offered.
pub fn default_answer(w: &AwaitHumanDirective) -> WaitAnswer {
    let has = |id: &&str| w.options.iter().any(|o| o.id == **id);
    let choice = ["approve", "resume", "repair", "retry"]
        .iter()
        .find(|id| has(id))
        .map(|s| s.to_string())
        .or_else(|| w.options.first().map(|o| o.id.clone()))
        .unwrap_or_default();
    WaitAnswer {
        choice,
        answer: None,
    }
}

#[cfg(test)]
mod tests {
    use tamma_brain_core::{engine::classify, pack::REFERENCE_PACK_JSON};

    use super::*;

    fn pack() -> CompiledPack {
        CompiledPack::compile(REFERENCE_PACK_JSON, &|_| None).expect("pack")
    }

    #[test]
    fn every_outcome_has_a_receipt_the_engine_reads_as_that_outcome() {
        let p = pack();
        let mut seen = std::collections::BTreeSet::new();
        for s in p.workflows.values().flat_map(|w| &w.stages) {
            for o in OUTCOMES.iter().filter(|o| applies(s, o)) {
                let want = match *o {
                    "cancel" => continue,
                    "exhausted" => "fail",
                    "revise" if s.on_revise.is_none() => "fail",
                    o => o,
                };
                let got = outcome_name(classify(s, &receipt_for(s, o), true));
                assert_eq!(got, want, "{} {o}", s.stage_id);
                seen.insert(*o);
            }
        }
        assert_eq!(seen.len(), OUTCOMES.len() - 1, "{seen:?}");
    }

    #[test]
    fn entries_are_used_in_order_and_a_playbooks_own_come_first() {
        let p = pack();
        let text = json!({
            "schema": RECEIPTS_SCHEMA,
            "stages": {
                "verify": [{"outcome": "fail"}],
                "issue-to-pr/verify": [{"outcome": "pass"}],
                "push": [{"outcome": "exhausted"}]
            },
            "waits": {"push": [{"choice": "abort"}]}
        });
        let mut s = Script::parse(&text.to_string(), &p).expect("script");
        let mut status = |stage: &str| {
            let def = stages_named(&p, &format!("issue-to-pr/{stage}"))[0];
            match s.step("issue-to-pr", def) {
                Some(Answer::Receipt(r)) => outcome_name(classify(def, &r, true)),
                Some(Answer::Cancel) => "cancel",
                None => "-",
            }
        };
        assert_eq!(
            [status("verify"), status("verify"), status("verify")],
            ["pass", "fail", "-"]
        );
        let retries = stages_named(&p, "issue-to-pr/push")[0].max_retries as usize;
        let fails: Vec<_> = (0..retries + 2).map(|_| status("push")).collect();
        assert_eq!(fails.iter().filter(|x| **x == "fail").count(), retries + 1);
        assert_eq!(s.unused(), [("wait", "push".to_string(), 1)]);
    }

    #[test]
    fn mistakes_in_a_receipts_file_are_refused() {
        let p = pack();
        for (bad, why) in [
            (json!({"schema": "other"}), "schema must be"),
            (
                json!({"schema": RECEIPTS_SCHEMA, "stages": {"nope": []}}),
                "no stage nope",
            ),
            (
                json!({"schema": RECEIPTS_SCHEMA, "stages": {"plan": [{"outcome": "denied"}]}}),
                "cannot have",
            ),
            (
                json!({"schema": RECEIPTS_SCHEMA, "stage": {}}),
                "unknown field",
            ),
        ] {
            let e = Script::parse(&bad.to_string(), &p).expect_err("refused");
            assert!(e.contains(why), "{e}");
        }
    }
}
