//! A published flow version is taken back while cells run and runs of it are
//! open: `desktop-requirements` 1.1.0, in the two ways a cell knows. The end
//! of `real_cell_disputes` (real_engine22.rs), on the store's indexes 3
//! to 5; the cells take each one by themselves, without a restart.
//!
//! - Index 3 has 1.0.0 as the active version again.
//! - Index 4 has 1.1.0 active as before, so that the next one replaces it.
//! - Index 5 has 1.1.1 (tests/cell-contract/flows-back), a copy of 1.0.0 with
//!   `tamma:rollbackOf`: what the flows repo publishes to take a version back.
//!
//! After 3 and 5, a start gets what 1.0.0 does, whatever the client declares. A
//! run of 1.1.0 stays on it: it goes on and finishes, or is cancelled.
//!
//! Made-up runs only, each on a seat of its own.

use super::real_engine22::*;
use super::real_engine25::*;
use super::*;

const WAY: &str = "way back";

fn question(round: u32) -> Value {
    said_by_step(json!({"questions": [
        {"text": format!("Made-up question {round}?"), "options": ["The default"]}]}))
}

/// A run of 1.1.0, and the wait it is at; none while it is at `ask`.
struct Open<'a> {
    seat: Client<'a>,
    cur: Cursor,
    wait: Option<Value>,
    round: u32,
}

impl<'a> Open<'a> {
    async fn start(h: &'a Harness, name: &str, waits: bool) -> Self {
        let seat = h.client_on("disputes", name, CellPool::Desktop).await;
        let cur = at_ask(&seat, CAPS).await;
        let mut run = Self {
            seat,
            cur,
            wait: None,
            round: 1,
        };
        if waits {
            run.ask().await;
        }
        run
    }

    async fn ask(&mut self) {
        let wait = to_wait(&self.seat, &mut self.cur, question(self.round), CAPS).await;
        assert_eq!(wait["reason_code"], "clarifying_questions");
        assert_eq!(wait["questions"][0]["id"], format!("r{}q1", self.round));
        self.wait = Some(wait);
    }

    /// Rounds of questions up to `last`, with answers, and at `ask` again.
    /// 1.0.0 has a limit of three rounds.
    async fn rounds_to(&mut self, last: u32) {
        while self.round <= last {
            if self.wait.is_none() {
                self.ask().await;
            }
            let wait = self.wait.take().expect("a wait");
            answered_by_the_person(&self.seat, &mut self.cur, &wait, CAPS).await;
            clarify(&self.seat, &mut self.cur, CAPS).await;
            self.round += 1;
        }
    }

    /// Written on the person's answers, which only 1.1.0 takes from
    /// `settled_by`, and approved.
    async fn finish(mut self) {
        let (c, cur) = (&self.seat, &mut self.cur);
        to_stage(c, cur, nothing_asked(Some("answers")), "write", CAPS).await;
        let wait = at_approval(c, cur, None, CAPS).await;
        approved(c, cur, &wait, CAPS).await;
    }

    async fn cancel(self) {
        cancelled(&self.seat, WAY, &self.cur).await;
        let list = list_as(&self.seat, CAPS).await;
        assert_eq!(listed(&list), 0, "{}", shown(&list.body));
    }
}

async fn approved(c: &Client<'_>, cur: &mut Cursor, wait: &Value, caps: &str) {
    let (kind, end) = answered(c, cur, wait, ("approve", Some("user")), caps).await;
    assert_eq!(kind, "complete", "{}", shown(&end));
}

/// The running cells take index `seq`.
async fn taken(files: &str, seq: u64) {
    publish_index(seq);
    index_in_use(WAY, files, Some(seq)).await;
    none_skipped(WAY, files);
}

/// A new start is of `version`, which does what 1.0.0 does. At its approval.
async fn starts_on<'a>(
    h: &'a Harness,
    name: &str,
    caps: &str,
    version: &str,
) -> (Client<'a>, Cursor, Value) {
    let c = h.client_on("disputes", name, CellPool::Desktop).await;
    let r = start_in_context(&c, FLOW, None, caps).await;
    assert_eq!(r.status, StatusCode::OK, "{name}: {}", shown(&r.body));
    assert_eq!(r.body["workflow_version"], version, "{name}");
    let mut cur = Cursor::from_start(&r);
    clarify(&c, &mut cur, caps).await;
    let wait = written_on_assumptions(&c, &mut cur, caps).await;
    (c, cur, wait)
}

pub(super) async fn a_version_is_taken_back(h: &Harness, files: &str) {
    let lists = h
        .client_on("disputes", "back-lists", CellPool::Desktop)
        .await;
    let (before, taken_back) = (
        listed_version(&lists, OLDER).await,
        listed_version(&lists, CAPS).await,
    );
    assert_ne!(before, taken_back, "1.1.0 is not there to take back");

    let mut asked = Open::start(h, "back-asked", true).await;
    let mut working = Open::start(h, "back-working", false).await;
    let stops = Open::start(h, "back-stops", true).await;
    let stops_working = Open::start(h, "back-stops-working", false).await;

    taken(files, 3).await;
    for caps in [OLDER, CAPS] {
        assert_eq!(listed_version(&lists, caps).await, before);
    }
    let (held, mut held_at, held_wait) = starts_on(h, "back-held", CAPS, &before).await;
    asked.rounds_to(2).await;
    asked.ask().await;
    stops.cancel().await;
    eprintln!(">>> {WAY}: with 1.0.0 active again: passed");

    taken(files, 4).await;
    assert_eq!(listed_version(&lists, OLDER).await, before);
    assert_eq!(listed_version(&lists, CAPS).await, taken_back);

    taken(files, 5).await;
    let copy = listed_version(&lists, OLDER).await;
    assert_eq!(listed_version(&lists, CAPS).await, copy);
    assert!(copy != before && copy != taken_back, "{copy}");
    for (name, caps) in [("back-copy", CAPS), ("back-copy-older", OLDER)] {
        let (c, mut cur, wait) = starts_on(h, name, caps, &copy).await;
        approved(&c, &mut cur, &wait, caps).await;
    }
    approved(&held, &mut held_at, &held_wait, CAPS).await;
    asked.rounds_to(4).await;
    asked.finish().await;
    working.rounds_to(4).await;
    working.finish().await;
    stops_working.cancel().await;
    eprintln!(">>> {WAY}: with a copy of 1.0.0 as 1.1.1: passed");
}
