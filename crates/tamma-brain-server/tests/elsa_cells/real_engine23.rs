//! Tamma engine 23 (#889), and `409 run_unreadable` (#888), on the real
//! cells. The cases and the runs left for the rollback cells are part of
//! `real_cell_disputes` (real_engine22.rs), on the store's second index
//! (tests/cell-contract/flows-next): its `desktop-coding` 1.2.0,
//! `tool-availability` 1.1.0 and `accept-findings` need engine 23.
//!
//! Made-up runs only. The walks are those of Tamma's own
//! DesktopCodingDisputeBridgeTests and BrainCellAcceptsOpenFindingsTests.

use super::real_engine22::*;
use super::*;

const FINDINGS_FLOW: &str = "accept-findings";
const DIRECTIVE_PROPERTY: &str = "Tamma:BrainCell:Directive";
/// The unreadable run's row as the cell wrote it.
const SAVED: &str = "contract_saved_run";

/// Cells with the engine 23 rules about a missing tool and with
/// `accepts_open_findings`: run.sh reads it from their source.
pub(super) fn engine_23_found() -> bool {
    required_or_found("ENGINE_23")
}

/// Cells that refuse a run they cannot read with `409 run_unreadable`
/// (#888): run.sh reads it from their source.
pub(super) fn run_unreadable_found() -> bool {
    required_or_found("RUN_UNREADABLE")
}

/// The `complete`, `halt`... answer `r` with the stages `list`, or none.
fn ending(what: &str, r: &Resp, kind: &str, list: Option<&[&str]>) {
    eprintln!(
        ">>> {CHECK}: {what}: HTTP {} {} accepted_open_findings {}",
        r.status.as_u16(),
        r.body["decision"]["kind"],
        r.body["accepted_open_findings"]
    );
    assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
    assert_eq!(
        r.body["decision"]["kind"],
        kind,
        "{what}: {}",
        shown(&r.body)
    );
    assert_eq!(
        r.body.get("accepted_open_findings"),
        list.map(|l| json!(l)).as_ref(),
        "{what}: {}",
        shown(&r.body)
    );
}

/// A run of `accept-findings` whose check failed: at its ask. Only the
/// choice that accepts nothing is marked for the Orchestrator.
async fn at_findings(c: &Client<'_>) -> (Cursor, Value) {
    let start = start_in_context(c, FINDINGS_FLOW, None, BOTH).await;
    assert_eq!(start.status, StatusCode::OK, "{}", shown(&start.body));
    let mut cur = Cursor::from_start(&start);
    let failed = json!({"status": "failed", "documents": []});
    let failed = as_role(failed, &start.body["directive"]);
    let (kind, wait) = step_as(c, &mut cur, failed, BOTH).await;
    check_options(
        &kind,
        &wait,
        &[("leave", false), ("finish", false), ("skip", true)],
    );
    (cur, wait)
}

/// The receipt that ends `accept-findings` at `report`.
fn reported(step: &Value) -> Value {
    as_role(json!({"status": "succeeded", "documents": []}), step)
}

/// The run's one ending, on every later request: the same bytes.
async fn ending_again(c: &Client<'_>, what: &str, cur: &Cursor, ended: &Resp) {
    for (how, r) in [
        ("a resume", resumed_as(c, cur, BOTH).await),
        ("a cancel", cancel(c, &cur.run_token).await),
        ("a second resume", resumed_as(c, cur, BOTH).await),
    ] {
        assert_eq!(
            r.status,
            StatusCode::OK,
            "{what}, {how}: {}",
            shown(&r.body)
        );
        assert!(r.raw == ended.raw, "{what}, {how}: {}", shown(&r.body));
    }
}

/// `accepted_open_findings`: the stage where the person went on, or
/// finished, with something found still open is on the run's ending,
/// whatever the ending, and on every replay of it. Nobody but the person
/// can make that choice.
pub(super) async fn accepted_findings(c: &Client<'_>) {
    let check: Option<&[&str]> = Some(&["check"]);
    // Goes on, and the run ends at a later receipt.
    let (mut cur, wait) = at_findings(c).await;
    for choice in [
        ("leave", Some("auto")),
        ("leave", None),
        ("finish", Some("auto")),
        ("finish", None),
    ] {
        let r = answer_as(c, &cur, &wait, choice, BOTH).await;
        let what = format!("'{}' by {:?}", choice.0, choice.1);
        refused_with(&what, &r, "approval_requires_user");
    }
    still_asks(c, &wait).await;
    let r = answer_as(c, &cur, &wait, ("leave", Some("user")), BOTH).await;
    ending("a step has no list", &r, "execute", None);
    cur.apply(&r);
    assert_eq!(cur.stage, "report", "{}", shown(&r.body));
    let step = r.body["decision"]["body"].clone();
    let ended = next_declaring(c, &cur, reported(&step), BOTH).await;
    ending("left, then finished", &ended, "complete", check);
    let again = next_declaring(c, &cur, reported(&step), BOTH).await;
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    ending_again(c, "left, then finished", &cur, &ended).await;

    // The answer itself ends the run.
    let (cur, wait) = at_findings(c).await;
    let finish = ("finish", Some("user"));
    let ended = answer_as(c, &cur, &wait, finish, BOTH).await;
    ending("finished", &ended, "complete", check);
    let again = answer_as(c, &cur, &wait, finish, BOTH).await;
    assert!(again.raw == ended.raw, "{}", shown(&again.body));
    ending_again(c, "finished", &cur, &ended).await;

    // A cancel's ending has it too.
    let (mut cur, wait) = at_findings(c).await;
    answered(c, &mut cur, &wait, ("leave", Some("user")), BOTH).await;
    let ended = cancel(c, &cur.run_token).await;
    ending("left, then cancelled", &ended, "halt", check);
    ending_again(c, "left, then cancelled", &cur, &ended).await;

    // Nothing was accepted: no list.
    let (mut cur, wait) = at_findings(c).await;
    let (_, step) = answered(c, &mut cur, &wait, ("skip", Some("auto")), BOTH).await;
    let ended = next_declaring(c, &cur, reported(&step), BOTH).await;
    ending("skipped by the Orchestrator", &ended, "complete", None);
}

/// The check of `refusal` that could not run, naming the tool by `hash`.
fn tool_missing(refusal: &Value, (dispute_id, seq): (&str, u32), hash: &str) -> Value {
    let mut r = dispute(refusal, "tool_missing", Some(no_tool(refusal)));
    r["dispute"]["dispute_id"] = json!(dispute_id);
    r["verification"]["dispute_id"] = json!(dispute_id);
    r["verification"]["measured_seq"] = json!(seq);
    r["verification"]["facts"][0]["tool_sha256"] = json!(hash);
    r
}

/// A run in which an agent said that the missing tool `first` can be used,
/// and in which then, at the next stage, `second` is missing: the wait.
async fn missing_again(c: &Client<'_>, first: &str, second: &str) -> (Cursor, Value) {
    let (mut cur, refusal) = root_refused(c, BOTH).await;
    let receipt = tool_missing(&refusal, (DISPUTE_ID, 20), first);
    let (kind, wait) = step_as(c, &mut cur, receipt, BOTH).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let (kind, step) = flow_ended(c, &mut cur, &spawn, "available").await;
    back_at_green("available", &cur, &kind, &step);
    let (_, step) = step_as(c, &mut cur, passing("green", 41), BOTH).await;
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));

    // Refused for something else: the stage's checklist is missing.
    let mut bare = passing("refactor", 42);
    bare["coding"]
        .as_object_mut()
        .expect("coding")
        .remove("checks");
    let (kind, step) = step_as(c, &mut cur, bare, BOTH).await;
    let refusal = step["refusal"].clone();
    eprintln!(">>> {CHECK}: refactor refused: {}", shown(&refusal));
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(refusal["stage"], "refactor", "{}", shown(&step));
    assert_ne!(refusal["code"], "red_tests_edited", "{}", shown(&step));
    assert_eq!(refusal["dispute_allowed"], true, "{}", shown(&step));
    let receipt = tool_missing(&refusal, ("dp-00000000000000e3", 50), second);
    let (kind, wait) = step_as(c, &mut cur, receipt, BOTH).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    assert_eq!(wait["reason_code"], "refusal_disputed", "{}", shown(&wait));
    (cur, wait)
}

/// `tool_sha256` reaches the cell: a tool an agent said can be used, missing
/// again in the same run, is the person's to decide, and the flow does not
/// start again. Another tool starts it, and so does the same hash in a shape
/// the cell counts as absent, whose receipts it takes.
pub(super) async fn the_same_tool_again(c: &Client<'_>) {
    let (tool, other, upper) = ("1a".repeat(32), "2b".repeat(32), "1A".repeat(32));
    hash_is_listed(&list_as(c, BOTH).await);
    let (mut cur, wait) = missing_again(c, &tool, &tool).await;
    check_disputed_wait(
        "await_human",
        &wait,
        &[
            ("refusal_agreed", false),
            ("tool_missing", false),
            ("unsettled", false),
            ("abort", false),
        ],
    );
    for by in [Some("auto"), None] {
        let r = answer_as(c, &cur, &wait, ("tool_missing", by), BOTH).await;
        let what = format!("the same tool again, by {by:?}");
        refused_with(&what, &r, "approval_requires_user");
    }
    let kinds = event_kinds(&run_events(c, CHECK, &cur.run_token).await);
    assert!(
        kinds.iter().any(|k| k == "refusal.flow_skipped"),
        "{kinds:?}"
    );
    let (kind, step) = answered(c, &mut cur, &wait, ("unsettled", Some("user")), BOTH).await;
    assert_eq!(kind, "execute", "{}", shown(&step));
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));
    cancelled(c, CHECK, &cur).await;

    let flow = (
        "tool-availability",
        &[("needed_for", "refactor"), ("missing_code", "exit_127")][..],
    );
    for (first, second, counted) in [(&tool, &other, true), (&upper, &upper, false)] {
        let (mut cur, wait) = missing_again(c, first, second).await;
        let kinds = event_kinds(&run_events(c, CHECK, &cur.run_token).await);
        let has = |kind: &str| kinds.iter().any(|k| k == kind);
        assert!(!has("refusal.flow_skipped"), "{kinds:?}");
        assert_eq!(has("refusal.tool_sha256_invalid"), !counted, "{kinds:?}");
        flow_started(c, &mut cur, &wait, "tool_missing", flow).await;
        cancelled(c, CHECK, &cur).await;
    }
}

/// `tool-availability`, started and at its question to the person.
async fn at_install(c: &Client<'_>) -> (Cursor, Resp, Cursor, Value) {
    let (mut cur, wait) = root_asked(c, BOTH, "tool_missing", no_tool).await;
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let (_, mut child) = child_of(&spawn);
    let look = &spawn.body["decision"]["body"]["children"][0]["directive"];
    let mut ask = reported(look);
    ask["result"] = json!("ask_person");
    let (kind, wait) = step_as(c, &mut child, ask, BOTH).await;
    check_options(&kind, &wait, &[("install", false), ("stop", false)]);
    (cur, spawn, child, wait)
}

/// The person's `install`: the flow ends, and the coding run is back at the
/// stage it was at, told to install the tool.
async fn install_chosen(
    c: &Client<'_>,
    cur: &mut Cursor,
    (spawn, child, wait): (&Resp, &mut Cursor, &Value),
) {
    let install = ("install", Some("user"));
    let (kind, end) = answered(c, child, wait, install, BOTH).await;
    assert_eq!(kind, "complete", "{}", shown(&end));
    let (kind, step) = flow_joined(c, cur, spawn, child, "install_requested").await;
    back_at_green("install_requested", cur, &kind, &step);
    assert!(told_to_install(&step), "{}", shown(&step));
}

fn told_to_install(step: &Value) -> bool {
    let brief = step["compiled_brief"].as_str().unwrap_or_default();
    brief.contains("install_requested") && brief.contains("action levels")
}

/// `install_requested`: the person's own choice in the flow, and only that,
/// tells the coding run to install the tool.
pub(super) async fn an_install(c: &Client<'_>) {
    let (mut cur, spawn, mut child, wait) = at_install(c).await;
    for by in [Some("auto"), None] {
        let r = answer_as(c, &child, &wait, ("install", by), BOTH).await;
        let what = format!("'install' by {by:?}");
        refused_with(&what, &r, "approval_requires_user");
    }
    install_chosen(c, &mut cur, (&spawn, &mut child, &wait)).await;
    let (_, step) = step_as(c, &mut cur, passing("green", 41), BOTH).await;
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));
    cancelled(c, CHECK, &cur).await;

    // A step's own result with that code is nobody's choice.
    let (mut cur, wait) = root_asked(c, BOTH, "tool_missing", no_tool).await;
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let (kind, step) = flow_ended(c, &mut cur, &spawn, "install_requested").await;
    back_at_green("install_requested by a step", &cur, &kind, &step);
    assert!(!told_to_install(&step), "{}", shown(&step));
    cancelled(c, CHECK, &cur).await;
}

/// A run whose stored directive this test changed so that no cell can read
/// it. `row` is the row now, and `restore` puts back what the cell wrote.
struct Unreadable {
    instance: String,
    table: String,
}

impl Unreadable {
    /// `step`: a call of a type no cell knows, in the stored step (what an
    /// older cell meets after a rollback); else the whole directive is not
    /// JSON.
    fn make(c: &Client<'_>, token: &Value, step: bool) -> Self {
        let instance = elsa_instance_of(c, token);
        let table = instances_table(CHECK);
        let key = format!("\"{DIRECTIVE_PROPERTY}\":\"");
        let at = format!("strpos(\"Data\", '{key}')");
        let (changed, only) = if step {
            const CALL: &str = "provider_turn";
            let call = format!("strpos(substr(\"Data\", {at}), '{CALL}')");
            (
                format!(
                    "overlay(\"Data\" placing 'made_up_call' from {at} + {call} - 1 for {})",
                    CALL.len()
                ),
                format!("{at} > 0 and {call} > 0"),
            )
        } else {
            (
                format!("regexp_replace(\"Data\", '{key}(\\\\.|[^\"\\\\])*\"', '{key}not json\"')"),
                format!("{at} > 0"),
            )
        };
        let updated = desktop_db(&format!(
            "DROP TABLE IF EXISTS {SAVED}; \
             CREATE TABLE {SAVED} AS SELECT \"Id\", \"Data\" FROM {table} WHERE \"Id\" = '{instance}'; \
             UPDATE {table} SET \"Data\" = {changed} WHERE \"Id\" = '{instance}' AND {only} RETURNING \"Id\""
        ));
        let rows = updated.lines().filter(|l| l.trim() == instance).count();
        assert_eq!(rows, 1, "{CHECK}: the run's directive is not where it was");
        Self { instance, table }
    }

    fn row(&self) -> String {
        let (table, instance) = (&self.table, &self.instance);
        desktop_db(&format!(
            "SELECT md5(\"Data\") FROM {table} WHERE \"Id\" = '{instance}'"
        ))
    }

    fn restore(&self) {
        let (table, instance) = (&self.table, &self.instance);
        let back = desktop_db(&format!(
            "UPDATE {table} r SET \"Data\" = s.\"Data\" FROM {SAVED} s \
             WHERE r.\"Id\" = s.\"Id\" AND r.\"Id\" = '{instance}' RETURNING r.\"Id\""
        ));
        assert_eq!(back.trim(), instance, "{CHECK}: the run was not restored");
    }
}

/// This gateway lists what it takes beside the cell's answer `r`: a client
/// may send `tool_sha256` (`Harness::send` checks every other answer).
fn hash_is_listed(r: &Resp) {
    let list = &r.headers[tamma_brain_protocol::GATEWAY_CAPABILITIES_HEADER];
    eprintln!(">>> {CHECK}: the gateway's capabilities: {list:?}");
    assert_eq!(
        list,
        "refusal_tool_hash,requirements_settled_by,open_runs,step_waits_for_person,continue_run,approval_changes"
    );
}

/// `409 run_unreadable`, with the cell's reason and nothing else.
fn unreadable(what: &str, r: &Resp) {
    eprintln!(
        ">>> {CHECK}: unreadable: {what}: HTTP {} {}",
        r.status.as_u16(),
        shown(&r.body)
    );
    assert_eq!(r.status, StatusCode::CONFLICT, "{what}");
    assert_eq!(
        r.body,
        json!({"code": "conflict", "message": "conflict: run_unreadable",
               "reason": "not_decodable"}),
        "{what}"
    );
}

/// A run the cell cannot read (#888): every request that needs its step or
/// its wait is refused by name and changes nothing; the same requests go
/// through once it can be read again; and a cancel ends it.
pub(super) async fn unreadable_runs(c: &Client<'_>) {
    // At a step.
    let mut cur = started(c, "desktop-coding", BOTH).await;
    let run = Unreadable::make(c, &cur.run_token, true);
    let before = run.row();
    let orc = json!({"run_token": cur.run_token, "providers": []});
    let decide = || c.post_run("/v1/orc/decide", orc.clone());
    unreadable("orc/decide", &decide().await);
    let step = || next_declaring(c, &cur, coding_receipt("design"), BOTH);
    unreadable("a step", &step().await);
    unreadable("a resume", &resumed_as(c, &cur, BOTH).await);
    let run_now = only_run(c, BOTH).await;
    assert_eq!(run_now["decision_unreadable"], true, "{}", shown(&run_now));
    assert_eq!(
        run_now["decision_unreadable_reason"],
        "not_decodable",
        "{}",
        shown(&run_now)
    );
    assert_eq!(run.row(), before, "a refused request changed the run");
    run.restore();
    let r = decide().await;
    assert_eq!(r.status, StatusCode::OK, "{}", shown(&r.body));
    let r = step().await;
    let kind = cur.apply(&r);
    assert_eq!(kind, "execute", "{}", shown(&r.body));
    assert_eq!(cur.stage, "red", "{}", shown(&r.body));
    cancelled(c, CHECK, &cur).await;

    // At a wait.
    let (mut cur, wait) = root_asked(c, BOTH, "not_edited", upheld).await;
    let run = Unreadable::make(c, &cur.run_token, false);
    let before = run.row();
    let agreed = ("refusal_agreed", Some("auto"));
    unreadable("an answer", &answer_as(c, &cur, &wait, agreed, BOTH).await);
    unreadable("a resume at a wait", &resumed_as(c, &cur, BOTH).await);
    assert_eq!(run.row(), before, "a refused request changed the run");
    run.restore();
    let (kind, step) = answered(c, &mut cur, &wait, agreed, BOTH).await;
    back_at_green("the answer, readable again", &cur, &kind, &step);
    cancelled(c, CHECK, &cur).await;

    // Never readable again: the person can still end it.
    let cur = started(c, "desktop-coding", BOTH).await;
    Unreadable::make(c, &cur.run_token, true);
    let ended = cancel(c, &cur.run_token).await;
    ending("an unreadable run, cancelled", &ended, "halt", None);
    let list = list_as(c, BOTH).await;
    assert_eq!(listed(&list), 0, "{}", shown(&list.body));
    desktop_db(&format!("DROP TABLE {SAVED}"));
}

/// Where a run is left for the rollback cells.
enum LeftAt {
    /// `accept-findings`, at its ask.
    Findings,
    /// A coding run, whose `tool-availability` asks the person.
    Install { spawn: Box<Resp>, child: Cursor },
}

/// A run left by a seat of its own.
struct RunLeft<'a> {
    seat: Client<'a>,
    at: LeftAt,
    cur: Cursor,
    wait: Value,
    /// On the new cells again: cancelled where it is, or carried on.
    cancel: bool,
}

impl RunLeft<'_> {
    fn who(&self) -> String {
        let at = match self.at {
            LeftAt::Findings => "its open findings",
            LeftAt::Install { .. } => "its question to install a tool",
        };
        let then = if self.cancel { "cancel" } else { "finish" };
        format!("the run at {at} (to {then})")
    }

    /// Nothing is taken, the choices only a person may make included.
    async fn on_rollback_cells(&self) {
        let (c, who) = (&self.seat, self.who());
        let list = after_swap(RB, "the seat's runs", || list_as(c, BOTH)).await;
        assert_eq!(listed(&list), 1, "{who}: {}", shown(&list.body));
        let (asks, choices) = match &self.at {
            LeftAt::Findings => (&self.cur, ["leave", "finish", "skip"]),
            LeftAt::Install { child, .. } => (child, ["install", "stop", "install"]),
        };
        for choice in choices {
            for by in [Some("user"), Some("auto"), None] {
                let r = answer_as(c, asks, &self.wait, (choice, by), BOTH).await;
                too_new(&who, &format!("'{choice}' by {by:?}"), &r);
            }
        }
        let r = resumed_as(c, asks, BOTH).await;
        too_new(&who, "asked where it is, at its wait", &r);
        if let LeftAt::Install { child, .. } = &self.at {
            // A client that gave up on the flows ends nothing there.
            let r = answer_as(c, child, &self.wait, ("stop", Some("user")), NONE).await;
            too_new(&who, "an answer, the flows given up", &r);
            let r = resumed_as(c, &self.cur, BOTH).await;
            too_new(&who, "asked where it is", &r);
        }
        let r = cancel(c, &self.cur.run_token).await;
        too_new(&who, "its cancel", &r);
        let list = list_as(c, BOTH).await;
        assert_eq!(listed(&list), 1, "{who}: {}", shown(&list.body));
    }

    /// Where it was left, and it goes on.
    async fn on_new_cells_again(mut self) {
        let who = self.who();
        let c = &self.seat;
        let list = after_swap(RB, "the seat's runs", || list_as(c, BOTH)).await;
        assert_eq!(listed(&list), 1, "{who}: {}", shown(&list.body));
        let run = &list.body["runs"][0];
        match self.at {
            LeftAt::Findings => {
                assert_eq!(
                    run["wait"]["wait_id"],
                    self.wait["wait_id"],
                    "{}",
                    shown(run)
                );
            }
            LeftAt::Install { .. } => {
                assert_eq!(
                    run["stage_id"],
                    tamma_brain_protocol::STAGE_REFUSAL_FLOW,
                    "{}",
                    shown(run)
                );
            }
        }
        if self.cancel {
            let ended = cancel(c, &self.cur.run_token).await;
            ending(&who, &ended, "halt", None);
        } else {
            match &mut self.at {
                LeftAt::Findings => {
                    let finish = ("finish", Some("user"));
                    let ended = answer_as(c, &self.cur, &self.wait, finish, BOTH).await;
                    ending(&who, &ended, "complete", Some(&["check"]));
                }
                LeftAt::Install { spawn, child } => {
                    install_chosen(c, &mut self.cur, (spawn, child, &self.wait)).await;
                    cancelled(c, RB, &self.cur).await;
                }
            }
        }
        let list = list_as(c, BOTH).await;
        assert_eq!(listed(&list), 0, "{who}: {}", shown(&list.body));
        eprintln!(">>> {RB}: {who} on the new cells again: ended, its seat has no active run");
    }
}

/// What the new cells leave for rollback cells before engine 23.
pub(super) struct Engine23Left<'a> {
    runs: Vec<RunLeft<'a>>,
    /// A run that ended with open findings accepted, and its ending.
    ended: (Client<'a>, Cursor, Resp),
}

impl<'a> Engine23Left<'a> {
    pub(super) async fn leave(h: &'a Harness) -> Self {
        let mut runs = Vec::new();
        for install in [false, true] {
            for cancel in [false, true] {
                let name = format!("e23-{install}-{cancel}");
                let seat = h.client_on("disputes", &name, CellPool::Desktop).await;
                let (cur, at, wait) = if install {
                    let (cur, spawn, child, wait) = at_install(&seat).await;
                    let spawn = Box::new(spawn);
                    (cur, LeftAt::Install { spawn, child }, wait)
                } else {
                    let (cur, wait) = at_findings(&seat).await;
                    (cur, LeftAt::Findings, wait)
                };
                runs.push(RunLeft {
                    seat,
                    at,
                    cur,
                    wait,
                    cancel,
                });
            }
        }
        let seat = h
            .client_on("disputes", "e23-ended", CellPool::Desktop)
            .await;
        let (cur, wait) = at_findings(&seat).await;
        let ended = answer_as(&seat, &cur, &wait, ("finish", Some("user")), BOTH).await;
        ending(
            "ended before the rollback",
            &ended,
            "complete",
            Some(&["check"]),
        );
        Self {
            runs,
            ended: (seat, cur, ended),
        }
    }

    pub(super) async fn on_rollback_cells(&self) {
        for run in &self.runs {
            run.on_rollback_cells().await;
        }
        let (seat, cur, ended) = &self.ended;
        ending_again(seat, "ended, on the rollback cells", cur, ended).await;
    }

    pub(super) async fn on_new_cells_again(self) {
        for run in self.runs {
            run.on_new_cells_again().await;
        }
        let (seat, cur, ended) = &self.ended;
        ending_again(seat, "ended, on the new cells again", cur, ended).await;
    }
}

/// On engine 22 rollback cells: a `desktop-coding` run of the version they
/// can run, whose client already sends `tool_sha256`. They take the receipt
/// and settle the dispute as before.
pub(super) async fn started_on_engine_22(c: &Client<'_>) -> Cursor {
    let (mut cur, refusal) = root_refused(c, BOTH).await;
    let receipt = tool_missing(&refusal, (DISPUTE_ID, 20), &"1a".repeat(32));
    let (kind, wait) = step_as(c, &mut cur, receipt, BOTH).await;
    assert_eq!(kind, "await_human", "{}", shown(&wait));
    let spawn = flow_started(c, &mut cur, &wait, "tool_missing", TOOL_FLOW).await;
    let (kind, step) = flow_ended(c, &mut cur, &spawn, "available").await;
    back_at_green("engine 22 with tool_sha256", &cur, &kind, &step);
    cur
}

/// The run of started_on_engine_22 goes on on the new cells.
pub(super) async fn from_engine_22(c: &Client<'_>, mut cur: Cursor) {
    let (_, step) = step_as(c, &mut cur, passing("green", 41), BOTH).await;
    assert_eq!(cur.stage, "refactor", "{}", shown(&step));
    cancelled(c, RB, &cur).await;
}
