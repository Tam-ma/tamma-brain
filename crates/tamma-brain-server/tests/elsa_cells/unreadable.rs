//! Tamma #888, on the stand-in cell: a run whose stored step or wait the
//! cell cannot read is refused with `409 run_unreadable`. The client is told
//! that code, the run did not end, and nothing is used up: the same request
//! goes through once the cell can read the run again. Made-up runs only.

use super::*;

const ERROR: &str = "run_unreadable";
/// After a rollback: the cells are too old for the run.
const TOO_OLD: &str = "needs_newer_cell";
const OPEN_WAIT: &str = "run is awaiting human response; supply wait_id and choice";

/// More than the out-of-order signals that block a seat (15 in a minute).
const REFUSALS: usize = 20;

fn refused(r: &Resp, message: &str, what: &str) {
    assert_eq!(r.status, StatusCode::CONFLICT, "{what}: {}", shown(&r.body));
    // The whole body: no `retry_after_ms`.
    assert_eq!(
        r.body,
        json!({"code": "conflict", "message": format!("conflict: {message}")}),
        "{what}"
    );
    assert!(r.headers.get("retry-after").is_none(), "{what}");
}

/// What the gateway keeps of the run `token` is for: the last step
/// answered, and whether it has a recorded ending.
fn kept(t: &Topology, store: &ScriptedStore, token: &Value) -> (Option<u32>, bool) {
    let claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(token.as_str().expect("token"))
            .expect("claims");
    let scope = claims.run_id.as_bytes();
    (
        store.high_water(scope, BASE_MS).expect("high water"),
        store.terminal(scope).expect("terminal").is_some(),
    )
}

/// A step, an answer, a resume of a step, a resume at a wait and a cancel.
/// (#888's cell cancels such a run and never says this to a cancel; if one
/// did, the run would not have ended.) However often it is refused, the
/// seat is not blocked and the cell not counted as failing.
#[tokio::test]
async fn an_unreadable_run_is_refused_by_name_and_nothing_is_used_up() {
    refused_and_nothing_is_used_up(ERROR, ERROR).await;
}

/// The same for a run the cell is too old for: the client did nothing wrong,
/// so it never gets a `429` for asking. A resume at a wait keeps its answer.
#[tokio::test]
async fn a_run_the_cell_is_too_old_for_never_blocks_the_seat() {
    refused_and_nothing_is_used_up(TOO_OLD, OPEN_WAIT).await;
}

/// Any other conflict still counts against the seat, a resume at a wait that
/// is open included.
#[tokio::test]
async fn other_conflicts_still_block_the_seat() {
    for (what, code) in [("step", "stale_bookmark"), ("wait", "not_resumable")] {
        let t = topology(&["desktop-cell-1"], &["saas-cell-1"]).await;
        let owner =
            t.h.client_on("tenant-ub", "seat-ub", CellPool::Desktop)
                .await;
        let start = owner.start_v2("single-issue-cycle").await;
        let mut cur = Cursor::from_start(&start);
        if what == "wait" {
            cur = at_a_wait(&t, &owner).await;
        }
        let mut last = StatusCode::OK;
        for _ in 0..REFUSALS {
            t.desktop[0].fail_next_with_error(409, code);
            last = owner.respond(resume_of(&cur)).await.status;
            if last != StatusCode::CONFLICT {
                break;
            }
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS, "{what}");
    }
}

/// `error` to every request of a run, and `at_wait` as the message of the
/// answer to a resume at a wait.
async fn refused_and_nothing_is_used_up(error: &str, at_wait: &str) {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-un", "seat-un", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let step = Cursor::from_start(&start);
    let start = owner.start_v2("single-issue-cycle").await;
    let resumed = Cursor::from_start(&start);
    let start = owner.start_v2("single-issue-cycle").await;
    let cancelled = Cursor::from_start(&start);
    let wait = at_a_wait(&t, &owner).await;
    let answer = json!({"run_token": wait.run_token, "wait_id": "wait-1", "choice": "go",
                        "answered_by": "user", "client_request_id": "cid-unreadable"});
    let next = json!({"run_token": step.run_token, "step_seq": step.step_seq,
                      "stage_id": step.stage, "receipt": receipt(&["plan"])});
    // The resume at the wait before the answer, which moves the run on.
    let requests = [
        ("a step", "next-step", PATH_NEXT_STEP, next),
        (
            "a resume of a step",
            "respond",
            PATH_RESPOND,
            resume_of(&resumed),
        ),
        (
            "a resume at a wait",
            "respond",
            PATH_RESPOND,
            resume_of(&wait),
        ),
        ("an answer", "respond", PATH_RESPOND, answer),
        (
            "a cancel",
            "cancel",
            PATH_CANCEL,
            json!({"run_token": cancelled.run_token}),
        ),
    ];
    for (what, route, path, body) in requests {
        let route = format!("/v1/workflows/{route}");
        let before = kept(&t, &store, &body["run_token"]);
        assert!(!before.1, "{what}");
        let asked = t.desktop[0].hits_on(path).len();
        for n in 0..REFUSALS {
            t.desktop[0].fail_next_with_error(409, error);
            let r = owner.post(&route, body.clone()).await;
            let message = if what == "a resume at a wait" {
                at_wait
            } else {
                error
            };
            refused(&r, message, &format!("{what}, refusal {n}"));
        }
        assert_eq!(t.desktop[0].hits_on(path).len(), asked + REFUSALS, "{what}");
        assert_eq!(kept(&t, &store, &body["run_token"]), before, "{what}");

        // The cell can read the run again: the same request, byte for byte.
        let r = owner.post(&route, body).await;
        assert!(!replayed(&r), "{what}: {}", shown(&r.body));
        if what == "a resume at a wait" {
            // The wait is open: refused as ever, until it is answered.
            assert_eq!(r.status, StatusCode::CONFLICT, "{}", shown(&r.body));
            assert_eq!(
                r.body["message"],
                "conflict: run is awaiting human response; supply wait_id and choice"
            );
        } else {
            assert_eq!(r.status, StatusCode::OK, "{what}: {}", shown(&r.body));
        }
    }
    let m = t.h.get("/v1/metrics").await.raw;
    assert!(
        metrics_has(&m, "tamma_brain_cell_failures_total 0"),
        "{}",
        String::from_utf8_lossy(&m)
    );
}

/// The run has ended and the gateway has its record: a resume, an answer
/// and a cancel get that ending, whatever the cell can read.
#[tokio::test]
async fn an_unreadable_run_with_a_recorded_ending_answers_with_it() {
    let store = ScriptedStore::new();
    let t = scripted_topology(&store, None).await;
    t.desktop[0].bridge_conflicts(true);
    let owner =
        t.h.client_on("tenant-ue", "seat-ue", CellPool::Desktop)
            .await;
    let start = owner.start_v2("single-issue-cycle").await;
    let step = Cursor::from_start(&start);
    let wait = at_a_wait(&t, &owner).await;
    let answer = json!({"run_token": wait.run_token, "wait_id": "wait-1",
                        "choice": "go", "answered_by": "user"});
    let cancel_of = |c: &Cursor| json!({"run_token": c.run_token});
    for (what, cur, requests) in [
        (
            "at a step",
            &step,
            vec![
                ("respond", PATH_RESPOND, resume_of(&step)),
                ("cancel", PATH_CANCEL, cancel_of(&step)),
            ],
        ),
        (
            "at a wait",
            &wait,
            vec![
                ("respond", PATH_RESPOND, resume_of(&wait)),
                ("respond", PATH_RESPOND, answer),
                ("cancel", PATH_CANCEL, cancel_of(&wait)),
            ],
        ),
    ] {
        let ended = cancel(&owner, &cur.run_token).await;
        is_ending(&ended, "halt");
        for (n, (route, path, body)) in requests.into_iter().enumerate() {
            // A resume at a wait reads the record before it asks the cell:
            // here that read ran just before the ending landed.
            let late = what == "at a wait" && n == 0;
            store.miss_terminal_once.store(late, Relaxed);
            let asked = t.desktop[0].hits_on(path).len();
            t.desktop[0].fail_next_with_error(409, ERROR);
            let r = owner.post(&format!("/v1/workflows/{route}"), body).await;
            assert_eq!(
                t.desktop[0].hits_on(path).len(),
                asked + 1,
                "{what}, {route}"
            );
            assert!(r.raw == ended.raw, "{what}, {route}: {}", shown(&r.body));
        }
    }
}
