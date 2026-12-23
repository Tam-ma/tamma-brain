//! What the runner answers for each step: scripted receipts, or stubs.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tamma_brain_core::{
    catalog::{outcome, stage_outcomes},
    engine::{has_non_terminal_retry_fallback, PREMERGE_FAILED},
    pack::{CompiledPack, CompiledStage, StageKind, Target},
};
use tamma_brain_protocol::{AwaitHumanDirective, StepReceipt};

pub const RECEIPTS_SCHEMA: &str = "tamma.flow-receipts.v1";

/// Entries besides the catalog's outcomes: cancel this run (a child's parent
/// goes on), or the whole run as the `abort` order does.
pub const CANCEL: &str = "cancel";
pub const ABORT: &str = "abort";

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
    /// An option's id, or `cancel` to cancel the run while it waits.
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
    /// The key whose first entry is an `exhausted` in use: it stays until the
    /// run leaves the stage.
    holding: Option<String>,
}

/// The next step's answer.
pub enum Answer {
    Receipt(Box<StepReceipt>),
    Cancel,
    Abort,
}

/// The key that answers `stage` of `flow` next.
fn key_of<T>(m: &BTreeMap<String, VecDeque<T>>, flow: &str, stage: &str) -> Option<String> {
    let own = format!("{flow}/{stage}");
    [own, stage.to_string()]
        .into_iter()
        .find(|k| m.get(k).is_some_and(|q| !q.is_empty()))
}

impl Script {
    /// Read a receipts file written for `pack`: a name the pack does not have
    /// is a mistake, not something to skip.
    pub fn parse(text: &str, pack: &CompiledPack) -> Result<Self, String> {
        let raw: Value = serde_json::from_str(text).map_err(|e| format!("receipts: {e}"))?;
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
            for (i, e) in entries.iter().enumerate() {
                let named = stages_named(pack, key);
                match e {
                    StageEntry::Outcome(o) if !named.iter().any(|s| applies(s, o)) => {
                        return Err(format!("receipts: {key} cannot have the outcome {o}"));
                    }
                    StageEntry::Receipt(_) if named.iter().all(|s| s.kind == StageKind::Fanout) => {
                        return Err(format!("receipts: {key} is answered by its children"));
                    }
                    StageEntry::Receipt(r) => {
                        let given = &raw["stages"][key][i]["receipt"];
                        if let Some(field) = ignored_field(given, &json!(r)) {
                            return Err(format!("receipts: {key}: unknown field {field}"));
                        }
                    }
                    StageEntry::Outcome(_) => {}
                }
            }
        }
        Ok(Self {
            stages: f.stages,
            waits: f.waits,
            holding: None,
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
        let key = key_of(&self.stages, flow, &stage.stage_id)?;
        let q = self.stages.get_mut(&key)?;
        if q.front() == Some(&StageEntry::Outcome(outcome::EXHAUSTED.into())) {
            self.holding = Some(key);
            return Some(Answer::Receipt(Box::new(receipt_for(stage, outcome::FAIL))));
        }
        Some(match q.pop_front()? {
            StageEntry::Receipt(r) => Answer::Receipt(r),
            StageEntry::Outcome(o) if o == CANCEL => Answer::Cancel,
            StageEntry::Outcome(o) if o == ABORT => Answer::Abort,
            StageEntry::Outcome(o) => Answer::Receipt(Box::new(receipt_for(stage, &o))),
        })
    }

    /// The run went on from the stage it was at: an `exhausted` there is done.
    pub fn left_stage(&mut self) {
        if let Some(q) = self.holding.take().and_then(|k| self.stages.get_mut(&k)) {
            q.pop_front();
        }
    }

    pub fn wait(&mut self, flow: &str, stage: &str) -> Option<WaitAnswer> {
        let key = key_of(&self.waits, flow, stage)?;
        self.waits.get_mut(&key)?.pop_front()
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
        .filter(|w| flow.is_none_or(|f| f == w.workflow_id))
        .flat_map(|w| &w.stages)
        .filter(|s| s.stage_id == stage)
        .collect()
}

/// Whether an entry naming `o` can be used at `stage`.
fn applies(stage: &CompiledStage, o: &str) -> bool {
    match o {
        CANCEL | ABORT => true,
        // Its children decide.
        _ if stage.kind == StageKind::Fanout => false,
        outcome::EXHAUSTED => exhausts(stage),
        // A deliver stage revises only when it follows on_revise (engine 7).
        outcome::REVISE if stage.kind == StageKind::Deliver => stage.revises_delivery,
        _ => stage_outcomes(stage.kind).contains(&o),
    }
}

/// Whether failing `stage` again and again ends by `on_exhausted`.
pub fn exhausts(stage: &CompiledStage) -> bool {
    stage.on_fail == Target::Retry && has_non_terminal_retry_fallback(stage, true)
}

/// The first field of `given` that reading it as a receipt lost: a misspelt
/// one would otherwise change the run without a word.
fn ignored_field(given: &Value, read: &Value) -> Option<String> {
    match (given, read) {
        (Value::Object(g), Value::Object(r)) => g.iter().find_map(|(k, v)| match r.get(k) {
            Some(x) => ignored_field(v, x).map(|f| format!("{k}.{f}")),
            // Left out when written again, because it says nothing.
            None if known_optional(k) && (v.is_null() || *v == json!([])) => None,
            None => Some(k.clone()),
        }),
        (Value::Array(g), Value::Array(r)) => {
            g.iter().zip(r).find_map(|(g, r)| ignored_field(g, r))
        }
        _ => None,
    }
}

/// Whether the receipt schema has `field` at its top level.
fn known_optional(field: &str) -> bool {
    let mut v = json!({"status": "succeeded"});
    v[field] = json!(0);
    // A field it has is read, and none of them is a number.
    serde_json::from_value::<StepReceipt>(v).is_err()
}

/// A receipt the engine classifies as `name` at `stage`.
pub fn receipt_for(stage: &CompiledStage, name: &str) -> StepReceipt {
    let action = stage.delivery_action.map(|a| a.action_key());
    let mut v = match name {
        outcome::FAIL => json!({"status": "failed"}),
        outcome::REVISE => json!({"status": "needs_revision"}),
        outcome::BLOCKED => json!({"status": "blocked"}),
        outcome::CHECKS_FAILED => json!({"status": "failed", "notes": PREMERGE_FAILED}),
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
        if name != outcome::REVIEW_APPROVAL_UNKNOWN {
            v["review_approved"] = true.into();
        }
        if let Some(a) = action {
            v["action_key"] = a.into();
            v["action_outcome"] = match name {
                outcome::NEEDS_APPROVAL => "needs_approval",
                outcome::DENIED => "denied",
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
    let choice = ["approve", "resume", "repair", "reverify", "retry"]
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

/// A made-up engine 7 pack: check → push, whose on_revise goes back to check.
#[cfg(test)]
pub(crate) fn revising_pack() -> CompiledPack {
    let stage = |id: &str, kind: &str, extra: Value| {
        let mut s = json!({"stage_id": id, "title": id, "role": "implementer",
            "tier": "fast", "kind": kind, "template": "x", "max_retries": 1});
        for (k, v) in extra.as_object().expect("object") {
            s[k] = v.clone();
        }
        s
    };
    let pack = json!({"pack_id": "made-up", "version": "1.0.0", "workflows": [{
    "workflow_id": "ship", "version": "1.0.0", "title": "Ship", "entry": "check",
    "min_protocol": 2,
    "requires": {"engine": ">=7", "gateway": ">=0.7.0"},
    "limits": {"max_total_steps": 0, "max_loops": 1, "run_ttl_ms": 0,
               "step_ttl_ms": 60000},
    "gates": {"ambiguity": {"pass_at": 0.7, "revise_at": 0.4},
              "plan": {"pass_at": 0.7, "revise_at": 0.4},
              "gate": {"pass_at": 0.7, "revise_at": 0.4},
              "autonomy": {"guided": 0.5, "autonomous": 0.8}},
    "stages": [
        stage("check", "verify", json!({"requires": {"tests_pass": true},
            "on_pass": {"goto": "push"}, "on_fail": "retry"})),
        stage("push", "deliver", json!({
            "exact_calls": [{"type": "git_action", "action_key": "merge"}],
            "on_pass": "complete", "on_fail": "retry",
            "on_revise": {"goto": "check"}})),
    ]}]});
    CompiledPack::compile(&pack.to_string(), &|_| None).expect("pack")
}

#[cfg(test)]
mod tests {
    use tamma_brain_core::sample;
    use tamma_brain_core::{catalog::outcome_name, engine::classify};

    use super::*;

    fn pack() -> CompiledPack {
        CompiledPack::compile(sample::LATEST, &|_| None).expect("pack")
    }

    fn named<'a>(p: &'a CompiledPack, stage: &str) -> &'a CompiledStage {
        stages_named(p, stage)[0]
    }

    #[test]
    fn every_outcome_has_a_receipt_the_engine_reads_as_that_outcome() {
        let p = pack();
        let mut seen = std::collections::BTreeSet::new();
        for s in p.workflows.values().flat_map(|w| &w.stages) {
            for o in stage_outcomes(s.kind) {
                let want = match o {
                    outcome::EXHAUSTED => continue,
                    // A deliver stage that does not revise cannot be given it.
                    outcome::REVISE if s.kind == StageKind::Deliver && !s.revises_delivery => {
                        continue
                    }
                    outcome::REVISE if s.on_revise.is_none() => outcome::FAIL,
                    o => o,
                };
                assert!(applies(s, o));
                let got = outcome_name(&classify(s, &receipt_for(s, o), true));
                assert_eq!(got, want, "{} {o}", s.stage_id);
                seen.insert(o);
            }
        }
        assert_eq!(seen.len(), 8, "{seen:?}");
    }

    fn parse(stages: Value) -> Result<Script, String> {
        let f = json!({"schema": RECEIPTS_SCHEMA, "stages": stages});
        Script::parse(&f.to_string(), &pack())
    }

    #[test]
    fn entries_are_used_in_order_and_a_playbooks_own_come_first() {
        let p = pack();
        let mut s = parse(json!({
            "probe": [{"outcome": "fail"}],
            "sample-main/probe": [{"outcome": "pass"}],
            "send": [{"outcome": "fail"}, {"outcome": "exhausted"}, {"outcome": "denied"}]
        }))
        .expect("script");
        let mut next = |stage: &str, left: bool| {
            let def = named(&p, &format!("sample-main/{stage}"));
            let got = match s.step("sample-main", def) {
                Some(Answer::Receipt(r)) => outcome_name(&classify(def, &r, true)),
                Some(_) => "cancel",
                None => "-",
            };
            if left {
                s.left_stage();
            }
            got
        };
        let verify = [(); 3].map(|()| next("probe", true));
        assert_eq!(verify, ["pass", "fail", "-"]);
        // `exhausted` fails for as long as the stage is tried again.
        let push = [false, false, false, true, true].map(|left| next("send", left));
        assert_eq!(push, ["fail", "fail", "fail", "fail", "denied"]);
        assert_eq!(s.unused(), []);
    }

    #[test]
    fn mistakes_in_a_receipts_file_are_refused() {
        for (bad, why) in [
            (json!({"nope": []}), "no stage nope"),
            (json!({"outline": [{"outcome": "denied"}]}), "cannot have"),
            (json!({"outline": [{"outcome": "nonsense"}]}), "cannot have"),
            // These never use their retries up: `outline` goes on trying, and
            // `probe` goes to `build` at once.
            (
                json!({"outline": [{"outcome": "exhausted"}]}),
                "cannot have",
            ),
            (json!({"probe": [{"outcome": "exhausted"}]}), "cannot have"),
            // `send` does not revise (no on_revise, engine below 7).
            (json!({"send": [{"outcome": "revise"}]}), "cannot have"),
            // A deliver stage never reports a review verdict.
            (
                json!({"send": [{"outcome": "review_approval_unknown"}]}),
                "cannot have",
            ),
            (
                json!({"probe": [{"receipt": {"status": "succeeded", "test_passed": true}}]}),
                "unknown field test_passed",
            ),
            (
                json!({"probe": [{"receipt": {"status": "succeeded", "test_passed": null}}]}),
                "unknown field test_passed",
            ),
            (
                json!({"outline": [{"receipt": {"status": "succeeded", "documents": [
                    {"kind": "plan", "sha256": "0".repeat(64), "byte_length": 1}
                ]}}]}),
                "byte_len",
            ),
        ] {
            let e = parse(bad).expect_err("refused");
            assert!(e.contains(why), "{e}");
        }
        for f in [
            json!({"schema": "other"}),
            json!({"schema": RECEIPTS_SCHEMA, "stage": {}}),
        ] {
            Script::parse(&f.to_string(), &pack()).expect_err("refused");
        }
        // A deliver stage that revises (engine 7) can be given it, and the
        // engine reads it as revise.
        let p = revising_pack();
        let f = json!({"schema": RECEIPTS_SCHEMA, "stages": {"push": [{"outcome": "revise"}]}});
        Script::parse(&f.to_string(), &p).expect("deliver revise");
        let push = named(&p, "push");
        assert!(push.revises_delivery);
        assert_eq!(
            outcome_name(&classify(push, &receipt_for(push, outcome::REVISE), true)),
            outcome::REVISE
        );
        let ok = json!({"probe": [{"receipt": {
            "status": "succeeded", "documents": [], "tests_passed": true,
            "notes": null, "child_summaries": []
        }}]});
        parse(ok).expect("empty fields are fine");
    }
}
