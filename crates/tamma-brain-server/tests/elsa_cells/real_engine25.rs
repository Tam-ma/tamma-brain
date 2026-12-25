//! Tamma engine 25 (#896) on the real cells: `desktop-requirements` without a
//! limit on question rounds (`untilAnswered`), for a client that declares
//! `requirements_settled_by`; every other client keeps the version before.
//! Part of `real_cell_disputes` (real_engine22.rs), on the store's second
//! index (tests/cell-contract/flows-next), which has the version that needs
//! engine 25. The versions of the other flows for the runs the rollback leg
//! leaves are there too.
//!
//! Made-up runs only. Each case has a seat of its own: the wait ids of two
//! runs of this flow are the same.

use super::real_engine22::*;
use super::*;

pub(super) const FLOW: &str = "desktop-requirements";
/// A client of before.
pub(super) const OLDER: &str = "optional_max_turns, reads_stages, marked_answers";
pub(super) const CAPS: &str =
    "optional_max_turns, reads_stages, marked_answers, requirements_settled_by";
/// What Desktop 0.1.74 to 0.1.76 declares on a requirements start, in the body
/// and in the header (tamma-brain-client, `requirements::start_request`).
const RELEASED_START: [&str; 2] = ["optional_max_turns", "reads_stages"];
/// What the same versions declare on the catalog (`HEADER_CLIENT_CAPABILITIES`).
const RELEASED_CATALOG: &str =
    "optional_max_turns,reads_stages,for_each,calls_and_fill,seats,stage_prompts";
/// A wait on questions that are still open after the answers so far.
const UNSETTLED: &str = "questions_unsettled";

/// Cells with `untilAnswered`: run.sh reads it from their source.
pub(super) fn engine_25_found() -> bool {
    required_or_found("ENGINE_25")
}

pub(super) fn said_by_step(requirements: Value) -> Value {
    json!({"status": "succeeded", "documents": [], "requirements": requirements})
}

/// `ask` that brings no question, and says `settled_by` when given.
pub(super) fn nothing_asked(settled_by: Option<&str>) -> Value {
    let mut r = json!({"questions": []});
    if let Some(by) = settled_by {
        r["settled_by"] = json!(by);
    }
    said_by_step(r)
}

fn written() -> Value {
    json!({"status": "succeeded", "documents": [
        {"kind": "plan", "sha256": digest("plan"), "byte_len": 10, "summary": "plan done"}]})
}

/// One step, which must lead to `stage`.
pub(super) async fn to_stage(
    c: &Client<'_>,
    cur: &mut Cursor,
    receipt: Value,
    stage: &str,
    caps: &str,
) -> Value {
    let from = cur.stage.clone();
    let (kind, step) = step_as(c, cur, receipt, caps).await;
    eprintln!(">>> {CHECK}: requirements: {from} -> {kind} {}", cur.stage);
    assert_eq!(kind, "execute", "after {from}: {}", shown(&step));
    assert_eq!(cur.stage, stage, "after {from}: {}", shown(&step));
    step
}

/// One step, which must lead to a wait.
pub(super) async fn to_wait(c: &Client<'_>, cur: &mut Cursor, receipt: Value, caps: &str) -> Value {
    let from = cur.stage.clone();
    let (kind, wait) = step_as(c, cur, receipt, caps).await;
    eprintln!(
        ">>> {CHECK}: requirements: {from} -> {kind} {} {}",
        wait["wait_id"], wait["reason_code"]
    );
    assert_eq!(kind, "await_human", "after {from}: {}", shown(&wait));
    wait
}

/// A run at its first `ask`: the assessment says that something is open.
pub(super) async fn at_ask(c: &Client<'_>, caps: &str) -> Cursor {
    let mut cur = started(c, FLOW, caps).await;
    clarify(c, &mut cur, caps).await;
    cur
}

pub(super) async fn clarify(c: &Client<'_>, cur: &mut Cursor, caps: &str) {
    assert_eq!(cur.stage, "assess");
    to_stage(
        c,
        cur,
        said_by_step(json!({"verdict": "clarify", "cause_unknown": false})),
        "ask",
        caps,
    )
    .await;
}

/// The person answers, and the answers are folded in: at `assess` again.
pub(super) async fn answered_by_the_person(
    c: &Client<'_>,
    cur: &mut Cursor,
    wait: &Value,
    caps: &str,
) {
    let (kind, step) = answered(c, cur, wait, ("answer", Some("user")), caps).await;
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, "incorporate", "{}", shown(&step));
    let folded = said_by_step(json!({"new_questions": false}));
    to_stage(c, cur, folded, "assess", caps).await;
}

/// The options of `wait` that the Orchestrator may pick.
fn marked(wait: &Value) -> Vec<&str> {
    wait["options"]
        .as_array()
        .expect("options")
        .iter()
        .filter(|o| o["orchestrator"] == true)
        .map(|o| o["id"].as_str().expect("id"))
        .collect()
}

/// `ask` brings nothing twice: the general question, for the person.
async fn at_the_general_question(c: &Client<'_>, cur: &mut Cursor, round: u32) -> Value {
    assert_eq!(cur.stage, "ask");
    let before = cur.step_seq;
    // A value nobody knows settles nothing.
    to_stage(c, cur, nothing_asked(Some("made_up")), "ask", CAPS).await;
    assert!(cur.step_seq > before, "a step of its own");
    let wait = to_wait(c, cur, nothing_asked(None), CAPS).await;
    assert_eq!(wait["reason_code"], UNSETTLED, "{}", shown(&wait));
    let questions = wait["questions"].as_array().expect("questions");
    assert_eq!(questions.len(), 1, "{}", shown(&wait));
    assert_eq!(questions[0]["id"], format!("r{round}q1"));
    assert_eq!(marked(&wait), ["escalate"], "{}", shown(&wait));
    wait
}

/// The approval after `write`: whether the document rests on assumptions,
/// and why.
pub(super) async fn at_approval(
    c: &Client<'_>,
    cur: &mut Cursor,
    assumed: Option<&str>,
    caps: &str,
) -> Value {
    assert_eq!(cur.stage, "write");
    let wait = to_wait(c, cur, written(), caps).await;
    assert_eq!(wait["reason_code"], "requirements_review");
    assert_eq!(
        wait["assumed"] == true,
        assumed.is_some(),
        "{}",
        shown(&wait)
    );
    assert_eq!(
        wait["assumption_reason"].as_str(),
        assumed,
        "{}",
        shown(&wait)
    );
    wait
}

/// A run of the version before: an `ask` with no question is the end of the
/// questions, whatever it says settled them (an older client says nothing).
/// Returns its approval.
async fn on_the_version_before(c: &Client<'_>, caps: &str) -> (Cursor, Value) {
    let mut cur = at_ask(c, caps).await;
    let wait = written_on_assumptions(c, &mut cur, caps).await;
    (cur, wait)
}

/// The same, for a run at its first `ask`.
pub(super) async fn written_on_assumptions(c: &Client<'_>, cur: &mut Cursor, caps: &str) -> Value {
    let settled_by = (caps == CAPS).then_some("answers");
    to_stage(c, cur, nothing_asked(settled_by), "write", caps).await;
    at_approval(c, cur, Some("no_new_questions"), caps).await
}

pub(super) async fn listed_version(c: &Client<'_>, caps: &str) -> String {
    let r = catalog_declaring(c, caps, &[]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    let version = r.body["workflows"]
        .as_array()
        .expect("workflows")
        .iter()
        .find(|w| w["id"] == FLOW)
        .unwrap_or_else(|| panic!("no {FLOW}: {}", shown(&r.body)))["workflow_version"]
        .as_str()
        .expect("version")
        .to_string();
    eprintln!(">>> {CHECK}: the catalog of a client with '{caps}': {version}");
    version
}

/// A client without the capability gets the version before, on the catalog
/// and on a start, and that version is as it was.
pub(super) async fn an_older_client_keeps_its_version(c: &Client<'_>) {
    assert_ne!(
        listed_version(c, OLDER).await,
        listed_version(c, CAPS).await
    );
    let (cur, _) = on_the_version_before(c, OLDER).await;
    cancelled(c, CHECK, &cur).await;
    a_released_desktop_keeps_its_version(c).await;
}

/// The exact declarations of the released Desktops: the version before, on the
/// catalog and on a start.
async fn a_released_desktop_keeps_its_version(c: &Client<'_>) {
    let before = listed_version(c, OLDER).await;
    assert_eq!(listed_version(c, RELEASED_CATALOG).await, before);
    let body = json!({"workflow_id": FLOW, "protocol_version": "v2",
        "issue": {"title": "Desktop request", "summary": "", "labels": []},
        "capabilities": RELEASED_START,
        "run_context": {"device_id": "dev-released", "thread_id": "thread-released", "origin": "chat"}});
    let header = RELEASED_START.join(",");
    let r = c
        .post_with_headers(
            START,
            body,
            &[(tamma_brain_protocol::CLIENT_CAPABILITIES_HEADER, &header)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    eprintln!(
        ">>> {CHECK}: a released Desktop's start of {FLOW}: {}",
        r.body["workflow_version"]
    );
    assert_eq!(r.body["workflow_version"], before);
    cancelled(c, CHECK, &Cursor::from_start(&r)).await;
}

/// More rounds than the old limit of three, the general question, which is
/// the person's, the document on the person's answers, and a change, which
/// uses up a number of its own.
pub(super) async fn asks_until_answered(c: &Client<'_>) {
    let mut cur = at_ask(c, CAPS).await;
    for round in 1..=4 {
        let question = json!({"questions": [
            {"text": format!("Made-up question {round}?"), "options": ["The default"]}]});
        let wait = to_wait(c, &mut cur, said_by_step(question), CAPS).await;
        assert_eq!(wait["reason_code"], "clarifying_questions", "round {round}");
        assert_eq!(wait["questions"][0]["id"], format!("r{round}q1"));
        answered_by_the_person(c, &mut cur, &wait, CAPS).await;
        clarify(c, &mut cur, CAPS).await;
    }
    let wait = at_the_general_question(c, &mut cur, 5).await;

    // Only the person answers it. The Orchestrator may leave it to them: the
    // same wait stays open.
    for (choice, by) in [("answer", Some("auto")), ("proceed", None)] {
        let r = answer_as(c, &cur, &wait, (choice, by), CAPS).await;
        refused_with(
            &format!("'{choice}' by {by:?} to the general question"),
            &r,
            "approval_requires_user",
        );
    }
    let token = cur.run_token.clone();
    let (kind, same) = answered(c, &mut cur, &wait, ("escalate", Some("auto")), CAPS).await;
    assert_eq!(kind, "await_human", "{}", shown(&same));
    assert_eq!(same["wait_id"], wait["wait_id"], "{}", shown(&same));
    assert_ne!(cur.run_token, token, "a run token of its own");
    assert_eq!(same["questions"], wait["questions"], "{}", shown(&same));
    let run = only_run(c, CAPS).await;
    assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(&run));
    answered_by_the_person(c, &mut cur, &same, CAPS).await;

    clarify(c, &mut cur, CAPS).await;
    to_stage(c, &mut cur, nothing_asked(Some("answers")), "write", CAPS).await;
    let wait = at_approval(c, &mut cur, None, CAPS).await;
    assert_eq!(marked(&wait), ["approve", "change"], "{}", shown(&wait));

    // One automatic change (`maxChangeRounds`), and the next is the person's.
    let (_, step) = answered(c, &mut cur, &wait, ("change", Some("auto")), CAPS).await;
    assert_eq!(cur.stage, "incorporate", "{}", shown(&step));
    let folded = said_by_step(json!({"new_questions": false}));
    to_stage(c, &mut cur, folded, "assess", CAPS).await;
    let clear = said_by_step(json!({"verdict": "proceed", "cause_unknown": false}));
    to_stage(c, &mut cur, clear, "write", CAPS).await;
    let wait = at_approval(c, &mut cur, None, CAPS).await;
    assert_eq!(marked(&wait), ["approve"], "{}", shown(&wait));
    let (kind, end) = answered(c, &mut cur, &wait, ("approve", Some("user")), CAPS).await;
    assert_eq!(kind, "complete", "{}", shown(&end));
}

/// The person left the open points to Tamma: written on assumptions, and the
/// approval says why.
pub(super) async fn left_to_tamma(c: &Client<'_>) {
    let mut cur = at_ask(c, CAPS).await;
    to_stage(
        c,
        &mut cur,
        nothing_asked(Some("left_to_tamma")),
        "write",
        CAPS,
    )
    .await;
    at_approval(c, &mut cur, Some("left_to_tamma"), CAPS).await;
    cancelled(c, CHECK, &cur).await;
}

/// What the new cells leave for rollback cells before engine 25, and what
/// those start themselves.
pub(super) struct Engine25Left<'a> {
    /// At the general question: the rollback cells do not run it.
    general: (Client<'a>, Cursor, Value),
    /// A run of the version before, by an older client, at its questions.
    older: (Client<'a>, Cursor, Value),
    /// Started on the rollback cells by a client that still declares the
    /// capability.
    before: (Client<'a>, Option<(Cursor, Value)>),
}

impl<'a> Engine25Left<'a> {
    pub(super) async fn leave(h: &'a Harness) -> Self {
        let general = h
            .client_on("disputes", "e25-general", CellPool::Desktop)
            .await;
        let before = h
            .client_on("disputes", "e25-before", CellPool::Desktop)
            .await;
        let older = h
            .client_on("disputes", "e25-older", CellPool::Desktop)
            .await;
        let mut at_questions = at_ask(&older, OLDER).await;
        let question = json!({"questions": [{"text": "Made-up question?", "options": []}]});
        let question = said_by_step(question);
        let asked = to_wait(&older, &mut at_questions, question, OLDER).await;
        let mut cur = at_ask(&general, CAPS).await;
        let wait = at_the_general_question(&general, &mut cur, 1).await;
        Self {
            general: (general, cur, wait),
            older: (older, at_questions, asked),
            before: (before, None),
        }
    }

    /// The older cells refuse the run and leave it as it is. They carry on the
    /// run of the version before, which the new cells wrote. A client that
    /// goes on sending what engine 25 takes gets the version they can run,
    /// and they ignore `settled_by`.
    pub(super) async fn on_rollback_cells(&mut self) {
        let (c, cur, wait) = &self.general;
        let list = after_swap(RB, "the seat's runs", || list_as(c, CAPS)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let r = answer_as(c, cur, wait, ("answer", Some("user")), CAPS).await;
        too_new("the run at the general question", "answered", &r);
        let r = resumed_as(c, cur, CAPS).await;
        too_new("the run at the general question", "asked where it is", &r);

        let (c, cur, wait) = &mut self.older;
        let list = after_swap(RB, "the seat's runs", || list_as(c, OLDER)).await;
        assert_eq!(listed(&list), 1, "{}", shown(&list.body));
        let run = &list.body["runs"][0];
        assert_eq!(run["wait"]["wait_id"], wait["wait_id"], "{}", shown(run));
        assert_eq!(run["wait"]["questions"], wait["questions"]);
        answered_by_the_person(c, cur, wait, OLDER).await;
        // Nothing new was opened: on assumptions, on this version.
        let open = said_by_step(json!({"verdict": "clarify", "cause_unknown": false}));
        to_stage(c, cur, open, "write", OLDER).await;
        *wait = at_approval(c, cur, Some("no_new_questions"), OLDER).await;

        let (c, run) = &mut self.before;
        let list = after_swap(RB, "the seat's runs", || list_as(c, CAPS)).await;
        assert_eq!(listed(&list), 0, "{}", shown(&list.body));
        *run = Some(on_the_version_before(c, CAPS).await);
    }

    /// All go on, each on the version it was started with.
    pub(super) async fn on_new_cells_again(self) {
        let (c, mut cur, wait) = self.general;
        after_swap(RB, "the seat's runs", || list_as(&c, CAPS)).await;
        answered_by_the_person(&c, &mut cur, &wait, CAPS).await;
        clarify(&c, &mut cur, CAPS).await;
        to_stage(&c, &mut cur, nothing_asked(Some("answers")), "write", CAPS).await;
        cancelled(&c, RB, &cur).await;

        let (c, mut cur, wait) = self.older;
        after_swap(RB, "the seat's runs", || list_as(&c, OLDER)).await;
        let (kind, end) = answered(&c, &mut cur, &wait, ("approve", Some("user")), OLDER).await;
        assert_eq!(kind, "complete", "{}", shown(&end));

        let (c, run) = self.before;
        after_swap(RB, "the seat's runs", || list_as(&c, CAPS)).await;
        let (mut cur, wait) = run.expect("started on the rollback cells");
        let (kind, end) = answered(&c, &mut cur, &wait, ("approve", Some("user")), CAPS).await;
        assert_eq!(kind, "complete", "{}", shown(&end));
        eprintln!(">>> {RB}: engine 25: every run left goes on on the new cells again");
    }
}
