//! Tamma engine 24 (#892, #893) on the real cells: `approves` on a wait's
//! option, and a commit that had nothing to commit (`nothing_to_do`). Part
//! of `real_cell_disputes` (real_engine22.rs), on the store's second index
//! (tests/cell-contract/flows-next): `commit-notes`, whose commit has a route
//! for it (engine 24), and `commit-plain`, without one, which older cells run
//! too.
//!
//! Made-up runs only.

use super::real_engine22::*;
use super::*;

/// Its commit stage goes to `report` when there was nothing to commit.
const ROUTED: &str = "commit-notes";
/// The same flow without that route.
const PLAIN: &str = "commit-plain";
const CAPS: &str = "optional_max_turns, calls_and_fill";
const NOTHING_TO_DO: &str = "nothing_to_do";
const REASON: &str = "git_action.nothing_to_commit";

/// Cells that say which option approves, and which commit steps take
/// `nothing_to_do`: run.sh reads it from their source.
pub(super) fn engine_24_found() -> bool {
    required_or_found("ENGINE_24")
}

/// The options of `wait`: `approving` has `approves: true` and every other
/// one has no such key.
pub(super) fn check_approving(what: &str, wait: &Value, approving: Option<&str>) {
    let options = wait["options"].as_array().expect("options");
    eprintln!(">>> {CHECK}: {what}: options {}", shown(&wait["options"]));
    if let Some(id) = approving {
        assert!(options.iter().any(|o| o["id"] == id), "{what}: no {id}");
    }
    for o in options {
        let want = (o["id"].as_str() == approving).then_some(json!(true));
        assert_eq!(o.get("approves"), want.as_ref(), "{what}: {}", shown(o));
    }
}

/// `step`, at a commit stage, says that it takes `nothing_to_do`.
fn check_announced(what: &str, step: &Value) {
    eprintln!(
        ">>> {CHECK}: {what}: {} accepts_action_outcomes {}",
        step["stage_id"], step["accepts_action_outcomes"]
    );
    assert_eq!(step["stage_id"], "commit", "{what}: {}", shown(step));
    assert_eq!(
        step["accepts_action_outcomes"],
        json!([NOTHING_TO_DO]),
        "{what}: {}",
        shown(step)
    );
}

fn not_announced(what: &str, step: &Value) {
    assert!(
        step.get("accepts_action_outcomes").is_none(),
        "{what}: {}",
        shown(step)
    );
}

/// As Tamma Desktop sends it: `action_key` is optional, and it names none at
/// a commit.
fn nothing_to_do() -> Value {
    json!({"status": "failed", "documents": [],
           "action_outcome": NOTHING_TO_DO, "notes": REASON})
}

fn done(step: &Value) -> Value {
    as_role(json!({"status": "succeeded", "documents": []}), step)
}

/// A run of `flow` at its gate, and the wait. The step sent again gets the
/// same answer, byte for byte.
async fn at_gate(c: &Client<'_>, flow: &str) -> (Cursor, Value) {
    let start = start_declaring(c, flow, CAPS).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let draft = &start.body["directive"];
    not_announced("a step that commits nothing", draft);
    let asked = next_declaring(c, &cur, done(draft), CAPS).await;
    let again = next_declaring(c, &cur, done(draft), CAPS).await;
    assert!(again.raw == asked.raw, "{}", shown(&again.body));
    let kind = cur.apply(&asked);
    let wait = asked.body["decision"]["body"].clone();
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["stage_id"], "ask", "{}", shown(&wait));
    (cur, wait)
}

/// The person says `post`: the run is at its commit step.
async fn posted(c: &Client<'_>, cur: &mut Cursor, wait: &Value) -> Value {
    let (kind, step) = answered(c, cur, wait, ("post", Some("user")), CAPS).await;
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, "commit", "{}", shown(&step));
    step
}

async fn at_commit(c: &Client<'_>, flow: &str) -> (Cursor, Value) {
    let (mut cur, wait) = at_gate(c, flow).await;
    let step = posted(c, &mut cur, &wait).await;
    (cur, step)
}

/// From `step` on, every step done: the run completes.
async fn to_its_end(c: &Client<'_>, cur: &mut Cursor, mut step: Value, stages: &[&str]) {
    for (n, stage) in stages.iter().enumerate() {
        assert_eq!(cur.stage, *stage, "{}", shown(&step));
        let (kind, next) = step_as(c, cur, done(&step), CAPS).await;
        let last = n + 1 == stages.len();
        let want = if last { "complete" } else { "execute" };
        assert_eq!(kind, want, "{stage}: {}", shown(&next));
        step = next;
    }
}

/// The run's one event about its commit has the cell's reason.
async fn event_says_why(c: &Client<'_>, cur: &Cursor) {
    let events = run_events(c, CHECK, &cur.run_token).await;
    let of_commit: Vec<&Value> = events["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["kind"] == "action.outcome" && e["stage_id"] == "commit")
        .collect();
    assert_eq!(of_commit.len(), 1, "{}", shown(&events));
    assert_eq!(of_commit[0]["action_outcome"], NOTHING_TO_DO);
    assert_eq!(of_commit[0]["reason_code"], REASON);
}

/// `approves` reaches the client on the wait, on its replay and in the
/// active list: on the choice of a gate that goes on, on `approve` where a
/// step needs an approval, and on nothing else.
pub(super) async fn approvals_are_marked(c: &Client<'_>) {
    // A gate about an action.
    let (mut cur, wait) = at_gate(c, PLAIN).await;
    check_approving("a gate", &wait, Some("post"));
    let run = only_run(c, CAPS).await;
    check_approving("the gate, listed", &run["wait"], Some("post"));

    // The commit needs an approval.
    posted(c, &mut cur, &wait).await;
    let missing = call_receipt("commit", "needs_approval");
    let (kind, wait) = step_as(c, &mut cur, missing, CAPS).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["kind"], "action_approval", "{}", shown(&wait));
    check_approving("a missing approval", &wait, Some("approve"));
    cancelled(c, CHECK, &cur).await;

    // An ask after a failure is about no action.
    let start = start_declaring(c, "sort-out", CAPS).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let failed = json!({"status": "failed", "documents": []});
    let failed = as_role(failed, &start.body["directive"]);
    let (kind, wait) = step_as(c, &mut cur, failed, CAPS).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    check_approving("an ask after a failure", &wait, None);
    cancelled(c, CHECK, &cur).await;
}

/// A commit step says that it takes `nothing_to_do`, also when it is asked
/// for again. The receipt takes the stage's route for it, or is a failure
/// without one, and never counts as done.
pub(super) async fn nothing_to_commit(c: &Client<'_>) {
    let (mut cur, step) = at_commit(c, ROUTED).await;
    check_announced("a commit", &step);
    let again = resumed_as(c, &cur, CAPS).await;
    check_announced("the commit, asked again", &again.body["decision"]["body"]);
    cur.apply(&again);
    let before = Cursor {
        run_token: cur.run_token.clone(),
        step_seq: cur.step_seq,
        stage: cur.stage.clone(),
    };
    let took = next_declaring(c, &cur, nothing_to_do(), CAPS).await;
    let kind = cur.apply(&took);
    assert_eq!(kind, "execute", "{}", shown(&took.body));
    let report = took.body["decision"]["body"].clone();
    assert_eq!(cur.stage, "report", "{}", shown(&report));
    not_announced("after the commit", &report);
    let sent_again = next_declaring(c, &before, nothing_to_do(), CAPS).await;
    assert!(sent_again.raw == took.raw, "{}", shown(&sent_again.body));
    event_says_why(c, &cur).await;
    to_its_end(c, &mut cur, report, &["report"]).await;

    // Something was committed: the ordinary way.
    let (mut cur, _) = at_commit(c, ROUTED).await;
    let (_, step) = step_as(c, &mut cur, call_receipt("commit", "done"), CAPS).await;
    to_its_end(c, &mut cur, step, &["record", "report"]).await;

    // No route for it.
    let (mut cur, step) = at_commit(c, PLAIN).await;
    check_announced("a commit without the route", &step);
    let (kind, end) = step_as(c, &mut cur, nothing_to_do(), CAPS).await;
    assert_eq!(kind, "escalate", "{}", shown(&end));
    assert_eq!(end["reason_code"], REASON, "{}", shown(&end));
    event_says_why(c, &cur).await;
}

/// The rollback cells do not know `nothing_to_do`: the cell's own `400`.
fn not_a_receipt_there(what: &str, r: &Resp) {
    eprintln!(
        ">>> {RB}: {what}: nothing_to_do on the rollback cells: HTTP {} {}",
        r.status.as_u16(),
        r.body["message"]
    );
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", shown(&r.body));
    assert_eq!(
        r.body["message"],
        "bad request: invalid_body",
        "{}",
        shown(&r.body)
    );
}

/// What the new cells leave for rollback cells before engine 24, each run on
/// a seat of its own.
pub(super) struct Engine24Left<'a> {
    /// `commit-plain`, at its gate: the stored options say `approves`.
    gate: (Client<'a>, Cursor, Value),
    /// `commit-plain`, at its commit: the stored step says
    /// `accepts_action_outcomes`.
    commit: (Client<'a>, Cursor),
    /// `commit-notes`, at its commit: the rollback cells do not run it.
    routed: (Client<'a>, Cursor),
}

impl<'a> Engine24Left<'a> {
    pub(super) async fn leave(h: &'a Harness) -> Self {
        let seat = |name| h.client_on("disputes", name, CellPool::Desktop);
        let (gate, commit, routed) = (
            seat("e24-gate").await,
            seat("e24-commit").await,
            seat("e24-routed").await,
        );
        let (cur, wait) = at_gate(&gate, PLAIN).await;
        let (at_plain, _) = at_commit(&commit, PLAIN).await;
        let (at_routed, _) = at_commit(&routed, ROUTED).await;
        Self {
            gate: (gate, cur, wait),
            commit: (commit, at_plain),
            routed: (routed, at_routed),
        }
    }

    /// The older cells read what the new ones stored, and carry on the runs
    /// whose flow they can run.
    pub(super) async fn on_rollback_cells(&mut self) {
        let (c, cur, wait) = &mut self.gate;
        let list = after_swap(RB, "the seat's runs", || list_as(c, CAPS)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let run = &list.body["runs"][0];
        assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(run));
        check_approving("the gate on the rollback cells", &run["wait"], None);
        let step = posted(c, cur, wait).await;
        not_announced("a commit step of the rollback cells", &step);

        // The client had the step from the new cells, so it may send the
        // outcome. It is refused, and the step is still open.
        let (c, cur) = &mut self.commit;
        let list = after_swap(RB, "the seat's runs", || list_as(c, CAPS)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let r = next_declaring(c, cur, nothing_to_do(), CAPS).await;
        not_a_receipt_there("the plain commit", &r);
        let again = resumed_as(c, cur, CAPS).await;
        assert_eq!(again.status, StatusCode::OK, "{}", shown(&again.body));
        let step = &again.body["decision"]["body"];
        assert_eq!(step["stage_id"], "commit", "{}", shown(step));
        not_announced("the commit, asked again on the rollback cells", step);
        cur.apply(&again);

        // They read the receipt before they look at the run.
        let (c, cur) = &self.routed;
        let r = after_swap(RB, "a step", || {
            next_declaring(c, cur, nothing_to_do(), CAPS)
        })
        .await;
        not_a_receipt_there("the commit with a route", &r);
        let r = next_declaring(c, cur, call_receipt("commit", "done"), CAPS).await;
        too_new("the run at its commit", "done", &r);
        let r = resumed_as(c, cur, CAPS).await;
        too_new("the run at its commit", "asked where it is", &r);
    }

    /// Every run goes on to its end.
    pub(super) async fn on_new_cells_again(self) {
        let (c, mut cur, _) = self.gate;
        let step = after_swap(RB, "the commit", || {
            next_declaring(&c, &cur, call_receipt("commit", "done"), CAPS)
        })
        .await;
        cur.apply(&step);
        let step = step.body["decision"]["body"].clone();
        to_its_end(&c, &mut cur, step, &["record", "report"]).await;

        let (c, mut cur) = self.commit;
        let (kind, end) = step_as(&c, &mut cur, nothing_to_do(), CAPS).await;
        assert_eq!(kind, "escalate", "{}", shown(&end));

        let (c, mut cur) = self.routed;
        let (kind, step) = step_as(&c, &mut cur, nothing_to_do(), CAPS).await;
        assert_eq!(kind, "execute", "{}", shown(&step));
        to_its_end(&c, &mut cur, step, &["report"]).await;
        eprintln!(">>> {RB}: engine 24: every run left is at its end on the new cells again");
    }
}
