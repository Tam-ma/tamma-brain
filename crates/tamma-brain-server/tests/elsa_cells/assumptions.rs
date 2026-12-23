//! Tamma engine 20 (#862): `assumptions`, what Tamma chose where nobody
//! stated a preference. From the client (a start's or an evaluate's
//! `issue`, a step's or an evaluate's receipt) it reaches the cell as sent,
//! whatever its shape: the cell normalises it and never refuses over it, so
//! neither does the gateway. Only a list over the size cap is trimmed, the
//! items that keep existing behaviour first, and ends with a note of how
//! many were left out. From the cell (a wait, `/active`, a `complete` body)
//! it is read typed and within the cell's caps, else the cell's fault
//! (`502`); keys it does not know are trimmed to a bound, never refused. It sits
//! on the issue, the receipt, the wait and the body, never inside a question
//! object. Without the field the wire is as before. "Unchanged" is by
//! value: key order is not kept. And the client capability `marked_answers`
//! (#861) reaches the cell on a start, body or header, without being kept in
//! the token.
//!
//! Made-up text only.

use tamma_brain_protocol::internal::{
    InternalAwaitHuman, InternalCompleteBody, PATH_WORKFLOW_CATALOG,
};
use tamma_brain_protocol::{
    limits::MAX_CLIENT_ASSUMPTIONS_BYTES, CAPABILITY_MARKED_ANSWERS, CAPABILITY_OPTIONAL_MAX_TURNS,
    CLIENT_CAPABILITIES_HEADER, SEALED_STEP_CAPABILITIES,
};

use super::*;

/// One made-up assumption, with a key the gateway does not know.
fn item(n: usize) -> Value {
    json!({
        "description": format!("Widget {n} gets a round corner."),
        "about": format!("widget {n} corner"),
        "chose": "round",
        "keeps_existing": n % 2 == 0,
        "why": "the other widgets are round",
        "ask_id": format!("q{n}"),
        "changes": "widgets were square",
        "x_future_key": {"nested": [1, true, "kept"]},
    })
}

fn list(n: usize) -> Value {
    Value::Array((0..n).map(item).collect())
}

async fn start_with_issue<'a>(owner: &Client<'a>, issue: Value) -> Resp {
    owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue, "protocol_version": "v2"}),
        )
        .await
}

fn the_wait(assumptions: Option<Value>) -> InternalAwaitHuman {
    let mut w = json!({
        "wait_id": "wait-made-up",
        "stage_id": "approve",
        "kind": "plan_decision",
        "question": "Approve the made-up widget plan?",
        "options": [{"id": "approve", "label": "Approve"}, {"id": "change", "label": "Change"}],
        "questions": [{"id": "q1", "text": "Which corner?", "options": ["round", "square"]}],
        "expires_at_ms": 0,
    });
    if let Some(a) = assumptions {
        w["assumptions"] = a;
    }
    serde_json::from_value(w).expect("wait")
}

#[tokio::test]
async fn a_starts_issue_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-as", "seat-as").await;
    let mut with = issue();
    with["assumptions"] = list(2);
    let r = start_with_issue(&owner, with).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert_eq!(hit.body["issue"]["assumptions"], list(2), "{}", hit.body);

    // Without it, no key at all.
    let r = start_with_issue(&owner, issue()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        hit.body["issue"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

#[tokio::test]
async fn a_receipts_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ar", "seat-ar").await;
    let mut cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let mut r = receipt(&["plan"]);
    r["assumptions"] = list(3);
    let (kind, resp) = cur.step(&owner, r).await;
    assert_eq!(kind, "execute", "{}", resp.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
    assert_eq!(hit.body["receipt"]["assumptions"], list(3), "{}", hit.body);

    // Without it, no key at all.
    let (_, resp) = cur.step(&owner, receipt(&["patch"])).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
    assert!(
        hit.body["receipt"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

/// What Tamma's reader (#862) takes without refusing, as its own tests
/// send it: wrong types, items that are not objects, a non-list, texts and
/// counts over the cell's caps.
fn odd_shapes() -> Vec<Value> {
    let mut over = item(0);
    over["about"] = json!("a".repeat(121));
    over["why"] = json!("w".repeat(301));
    let mut many_extra = item(0);
    for k in 0..9 {
        many_extra[format!("x_{k}")] = json!(k);
    }
    vec![
        json!([{"description": "A made-up choice.", "ask_id": 7, "keeps_existing": "yes"}]),
        json!([{}, null, 3, "", {"description": "Another made-up choice."}]),
        json!("none"),
        json!(["A made-up choice, as a string."]),
        json!({"description": "Not a list."}),
        json!([over]),
        json!([many_extra]),
        list(17),
    ]
}

/// Each odd shape reaches the cell as sent, on a start and on a step.
#[tokio::test]
async fn a_clients_odd_shapes_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ao", "seat-ao").await;
    for shape in odd_shapes() {
        let mut i = issue();
        i["assumptions"] = shape.clone();
        let r = start_with_issue(&owner, i).await;
        assert_eq!(r.status, StatusCode::OK, "{shape}: {}", r.body);
        let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
        assert_eq!(hit.body["issue"]["assumptions"], shape);

        let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
        let mut r = receipt(&["plan"]);
        r["assumptions"] = shape.clone();
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::OK, "{shape}: {}", resp.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
        assert_eq!(hit.body["receipt"]["assumptions"], shape);
    }
}

/// A made-up item of about `bytes` bytes, with `keeps_existing` as given
/// (left out when `None`).
fn big(n: usize, bytes: usize, keeps: Option<Value>) -> Value {
    let mut i = json!({"description": format!("Made-up choice {n}."), "why": "w".repeat(bytes)});
    if let Some(k) = keeps {
        i["keeps_existing"] = k;
    }
    i
}

fn size(v: &Value) -> usize {
    serde_json::to_vec(v).expect("json").len()
}

fn note(n: usize) -> Value {
    let description = if n == 1 {
        "1 more assumption was left out because the list was too long.".to_owned()
    } else {
        format!("{n} more assumptions were left out because the list was too long.")
    };
    json!({"about": "assumptions left out", "description": description, "keeps_existing": false})
}

/// What the gateway sends for `sent` over the cap: each item that cannot
/// fit alone with the largest closing note goes first; then the items whose
/// `keeps_existing` is exactly `true`, last first, then the others, last
/// first, until what is left and the closing note fit.
fn expected_trim(sent: &[Value]) -> Value {
    let cap = MAX_CLIENT_ASSUMPTIONS_BYTES;
    let keeps = |i: &Value| i.get("keeps_existing") == Some(&json!(true));
    let alone = |i: &Value| size(&json!([i, note(sent.len())])) <= cap;
    let too_large: Vec<usize> = (0..sent.len()).filter(|&i| !alone(&sent[i])).collect();
    let order: Vec<usize> = (0..sent.len())
        .rev()
        .filter(|&i| alone(&sent[i]) && keeps(&sent[i]))
        .chain(
            (0..sent.len())
                .rev()
                .filter(|&i| alone(&sent[i]) && !keeps(&sent[i])),
        )
        .collect();
    for k in 0..=order.len() {
        let gone: Vec<usize> = too_large.iter().chain(&order[..k]).copied().collect();
        if gone.is_empty() {
            continue;
        }
        let mut out: Vec<Value> = (0..sent.len())
            .filter(|i| !gone.contains(i))
            .map(|i| sent[i].clone())
            .collect();
        out.push(note(gone.len()));
        let out = Value::Array(out);
        if size(&out) <= cap {
            return out;
        }
    }
    panic!("the note alone always fits")
}

/// How many items the closing note of a trimmed list says were left out.
fn left_out_of(trimmed: &Value) -> usize {
    let items = trimmed.as_array().expect("a list");
    let last = items.last().expect("the note");
    (1..=4096)
        .find(|&n| *last == note(n))
        .unwrap_or_else(|| panic!("not a closing note: {last}"))
}

/// Sends `sent` on a start's issue and on a step's receipt, and returns what
/// the cell got on each.
async fn sent_to_cell(t: &Topology, owner: &Client<'_>, sent: &Value) -> (Value, Value) {
    let mut i = issue();
    i["assumptions"] = sent.clone();
    let r = start_with_issue(owner, i).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let on_start =
        t.desktop[0].hits_on(PATH_START).pop().expect("start").body["issue"]["assumptions"].clone();
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let mut r = receipt(&["plan"]);
    r["assumptions"] = sent.clone();
    let resp = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, r)
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
    let on_step = t.desktop[0]
        .hits_on(PATH_NEXT_STEP)
        .pop()
        .expect("next")
        .body["receipt"]["assumptions"]
        .clone();
    (on_start, on_step)
}

/// Each list reaches the cell as the reference trim says, on a start and on
/// a step, within the cap.
async fn trims_as_expected(t: &Topology, owner: &Client<'_>, sent: &[Value], what: &str) {
    let sent_list = Value::Array(sent.to_vec());
    assert!(size(&sent_list) > MAX_CLIENT_ASSUMPTIONS_BYTES, "{what}");
    let want = expected_trim(sent);
    assert!(size(&want) <= MAX_CLIENT_ASSUMPTIONS_BYTES, "{what}");
    let (on_start, on_step) = sent_to_cell(t, owner, &sent_list).await;
    assert_eq!(on_start, want, "{what}: start");
    assert_eq!(on_step, want, "{what}: step");
}

/// Over the size cap a list first loses the items that keep existing
/// behaviour (`keeps_existing` exactly `true`), then the others, each last
/// first, and ends with a note of how many were left out, within the cap.
/// A non-list over it is dropped. Never a refusal.
#[tokio::test]
async fn a_clients_list_over_the_size_cap_is_trimmed_not_refused() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-at", "seat-at").await;
    // Half keep existing behaviour; the rest say otherwise, or say it in a
    // shape the cell reads as "may change it".
    let mixed: Vec<Value> = (0..16)
        .map(|n| {
            let k = match (n % 2, n / 2 % 4) {
                (0, _) => Some(json!(true)),
                (_, 0) => Some(json!(false)),
                (_, 1) => Some(json!("yes")),
                (_, 2) => Some(json!(1)),
                _ => None,
            };
            big(n, MAX_CLIENT_ASSUMPTIONS_BYTES / 12, k)
        })
        .collect();
    // Few keep existing behaviour: those go, then the others from the end.
    let few: Vec<Value> = (0..16)
        .map(|n| {
            big(
                n,
                MAX_CLIENT_ASSUMPTIONS_BYTES / 12,
                (n == 3 || n == 9).then_some(json!(true)),
            )
        })
        .collect();
    for sent in [mixed.clone(), few] {
        assert!(size(&Value::Array(sent.clone())) > MAX_CLIENT_ASSUMPTIONS_BYTES);
        let want = expected_trim(&sent);
        let mut i = issue();
        i["assumptions"] = Value::Array(sent.clone());
        let r = start_with_issue(&owner, i).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
        let got = &hit.body["issue"]["assumptions"];
        assert_eq!(*got, want);
        assert!(size(got) <= MAX_CLIENT_ASSUMPTIONS_BYTES);
        let got = got.as_array().expect("a list");
        let left_out = sent.len() - (got.len() - 1);
        assert!(left_out > 0);
        assert_eq!(got.last(), Some(&note(left_out)));

        let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
        let mut r = receipt(&["plan"]);
        r["assumptions"] = Value::Array(sent.clone());
        let resp = owner
            .next(&cur.run_token, cur.step_seq, &cur.stage, r)
            .await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.body);
        let hit = t.desktop[0].hits_on(PATH_NEXT_STEP).pop().expect("next");
        assert_eq!(hit.body["receipt"]["assumptions"], want);
    }

    // `mixed`: only items that keep existing behaviour were left out, the
    // last of them first.
    let kept: Vec<String> = expected_trim(&mixed)
        .as_array()
        .expect("list")
        .iter()
        .map(|i| i["description"].as_str().expect("description").to_owned())
        .collect();
    for n in (1..16).step_by(2) {
        assert!(
            kept.contains(&format!("Made-up choice {n}.")),
            "{n} may change behaviour: kept"
        );
    }
    assert!(
        kept.contains(&"Made-up choice 0.".to_owned()),
        "the first to keep stays longest"
    );
    assert!(
        !kept.contains(&"Made-up choice 14.".to_owned()),
        "the last to keep goes first"
    );

    // A non-list over the cap is dropped.
    let mut i = issue();
    i["assumptions"] = json!("n".repeat(MAX_CLIENT_ASSUMPTIONS_BYTES + 1));
    let r = start_with_issue(&owner, i).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let hit = t.desktop[0].hits_on(PATH_START).pop().expect("start");
    assert!(
        hit.body["issue"].get("assumptions").is_none(),
        "{}",
        hit.body["issue"]
    );
}

/// An item too large to fit even alone goes first, and counts in the note;
/// the small items, even one that keeps existing behaviour, stay.
#[tokio::test]
async fn an_item_too_large_for_the_cap_goes_and_the_small_ones_stay() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-at2", "seat-at2").await;
    let sent = vec![
        big(0, 10, None),
        big(1, MAX_CLIENT_ASSUMPTIONS_BYTES, None),
        big(2, 10, Some(json!(true))),
        big(3, 10, Some(json!(false))),
    ];
    let want = Value::Array(vec![
        sent[0].clone(),
        sent[2].clone(),
        sent[3].clone(),
        note(1),
    ]);
    assert_eq!(expected_trim(&sent), want);
    trims_as_expected(&t, &owner, &sent, "one too large").await;
}

/// Exactly at the cap a list passes untouched; one byte over, it is trimmed.
#[tokio::test]
async fn a_list_at_the_cap_passes_and_one_byte_over_is_trimmed() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ab", "seat-ab").await;
    let cap = MAX_CLIENT_ASSUMPTIONS_BYTES;
    let mut sent: Vec<Value> = (0..4).map(|n| big(n, cap / 8, None)).collect();
    let base = size(&Value::Array(sent.clone()));
    sent[3] = big(3, cap / 8 + (cap - base), None);
    let at_cap = Value::Array(sent.clone());
    assert_eq!(size(&at_cap), cap);
    let (on_start, on_step) = sent_to_cell(&t, &owner, &at_cap).await;
    assert_eq!(on_start, at_cap, "at the cap: start");
    assert_eq!(on_step, at_cap, "at the cap: step");

    sent[3] = big(3, cap / 8 + (cap - base) + 1, None);
    assert_eq!(size(&Value::Array(sent.clone())), cap + 1);
    let want = expected_trim(&sent);
    assert_eq!(
        want,
        Value::Array(vec![
            sent[0].clone(),
            sent[1].clone(),
            sent[2].clone(),
            note(1)
        ])
    );
    trims_as_expected(&t, &owner, &sent, "one byte over").await;
}

/// Many small items: the count in the note goes from one digit to two
/// (9 left out, then 10), and the list still fits.
#[tokio::test]
async fn the_notes_count_may_grow_a_digit() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ad", "seat-ad").await;
    let small = |n: usize| big(n, MAX_CLIENT_ASSUMPTIONS_BYTES / 100, None);
    let of = |len: usize| (0..len).map(small).collect::<Vec<Value>>();
    let ten = (1..400)
        .find(|&len| {
            size(&Value::Array(of(len))) > MAX_CLIENT_ASSUMPTIONS_BYTES
                && left_out_of(&expected_trim(&of(len))) == 10
        })
        .expect("a length that leaves ten out");
    let nine = (1..ten)
        .rev()
        .find(|&len| left_out_of(&expected_trim(&of(len))) == 9)
        .expect("a length that leaves nine out");
    for len in [nine, ten] {
        let sent = of(len);
        trims_as_expected(&t, &owner, &sent, &format!("{len} items")).await;
    }
    assert_eq!(left_out_of(&expected_trim(&of(ten))), 10);
    let got = expected_trim(&of(ten));
    assert_eq!(
        got.as_array().expect("list").last().expect("note")["description"],
        "10 more assumptions were left out because the list was too long."
    );
}

/// Text in other scripts counts in bytes: a full list at the cell's
/// character caps in CJK (three bytes a character) passes untouched, and a
/// longer one, in CJK or Arabic, is trimmed within the cap.
#[tokio::test]
async fn non_ascii_text_counts_in_bytes() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-an", "seat-an").await;
    let full: Vec<Value> = (0..16)
        .map(|n| {
            json!({
                "description": "字".repeat(300),
                "about": "字".repeat(120),
                "chose": "字".repeat(300),
                "keeps_existing": n % 2 == 0,
                "why": "字".repeat(300),
                "ask_id": "字".repeat(300),
                "changes": "字".repeat(300),
            })
        })
        .collect();
    let full = Value::Array(full);
    assert!(
        size(&full) <= MAX_CLIENT_ASSUMPTIONS_BYTES,
        "{}",
        size(&full)
    );
    let (on_start, on_step) = sent_to_cell(&t, &owner, &full).await;
    assert_eq!(on_start, full);
    assert_eq!(on_step, full);

    for (what, ch, width) in [("CJK", "字", 3), ("Arabic", "ب", 2)] {
        let sent: Vec<Value> = (0..16)
            .map(|n| {
                let mut i = big(n, 0, Some(json!(n % 3 == 0)));
                i["why"] = json!(ch.repeat(MAX_CLIENT_ASSUMPTIONS_BYTES / 12 / width));
                i
            })
            .collect();
        trims_as_expected(&t, &owner, &sent, what).await;
    }
}

/// Strings, nulls, numbers and lists in an over-cap list are items like any
/// other: none keeps existing behaviour, so they go last first.
#[tokio::test]
async fn non_object_items_in_an_over_cap_list_are_trimmed_too() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ax", "seat-ax").await;
    let mut sent: Vec<Value> = (0..12)
        .map(|n| {
            json!(format!(
                "A made-up choice {n}: {}",
                "s".repeat(MAX_CLIENT_ASSUMPTIONS_BYTES / 10)
            ))
        })
        .collect();
    sent.insert(3, Value::Null);
    sent.insert(5, json!(3));
    sent.insert(7, json!(["A made-up choice in a list."]));
    sent.push(big(99, 10, Some(json!(true))));
    let want = expected_trim(&sent);
    let kept = want.as_array().expect("list");
    assert!(
        !kept.contains(&sent[sent.len() - 1]),
        "the one that keeps goes first"
    );
    assert!(kept.contains(&Value::Null) && kept.contains(&json!(3)));
    trims_as_expected(&t, &owner, &sent, "non-objects").await;
}

/// An evaluate's `issue` and `receipt` over the cap are trimmed the same
/// way, never refused.
#[tokio::test]
async fn an_evaluates_lists_over_the_cap_are_trimmed() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-aev", "seat-aev").await;
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let token = &started.body["run_token"];
    let sent: Vec<Value> = (0..16)
        .map(|n| {
            big(
                n,
                MAX_CLIENT_ASSUMPTIONS_BYTES / 15,
                Some(json!(n % 2 == 0)),
            )
        })
        .collect();
    assert!(size(&Value::Array(sent.clone())) > MAX_CLIENT_ASSUMPTIONS_BYTES);
    let want = expected_trim(&sent);
    let mut i = issue();
    i["assumptions"] = Value::Array(sent.clone());
    let mut r = receipt(&["plan"]);
    r["assumptions"] = Value::Array(sent);
    let ev = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided",
                   "issue": i, "receipt": r}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    let hit = t.desktop[0].hits_on(PATH_EVALUATE).pop().expect("evaluate");
    assert_eq!(hit.body["issue"]["assumptions"], want);
    assert_eq!(hit.body["receipt"]["assumptions"], want);
}

/// An evaluate's `issue` and `receipt` carry the field to the cell as sent;
/// without it, no key at all.
#[tokio::test]
async fn an_evaluates_assumptions_reach_the_cell_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ae", "seat-ae").await;
    let started = owner.start_v2("single-issue-cycle").await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let token = &started.body["run_token"];
    let shape = json!([{}, "A made-up choice, as a string.", {"ask_id": 7}]);
    let mut i = issue();
    i["assumptions"] = shape.clone();
    let mut r = receipt(&["plan"]);
    r["assumptions"] = list(2);
    let ev = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided",
                   "issue": i, "receipt": r}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    let hit = t.desktop[0].hits_on(PATH_EVALUATE).pop().expect("evaluate");
    assert_eq!(hit.body["issue"]["assumptions"], shape, "{}", hit.body);
    assert_eq!(hit.body["receipt"]["assumptions"], list(2), "{}", hit.body);

    let ev = owner
        .post(
            "/v1/workflows/evaluate",
            json!({"run_token": token, "kind": "ambiguity", "autonomy": "guided",
                   "issue": issue(), "receipt": receipt(&["plan"])}),
        )
        .await;
    assert_eq!(ev.status, StatusCode::OK, "{}", ev.body);
    let hit = t.desktop[0].hits_on(PATH_EVALUATE).pop().expect("evaluate");
    assert!(
        hit.body["issue"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
    assert!(
        hit.body["receipt"].get("assumptions").is_none(),
        "{}",
        hit.body
    );
}

/// A wait the cell gives in answer to a `respond` reaches the client with
/// its list, and so does the replay of that answer. (On Full a resume never
/// gets a new wait: it re-emits the step or answers `409`.)
#[tokio::test]
async fn a_respond_wait_and_its_replay_carry_assumptions() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ar2", "seat-ar2").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(2)))));
    let first = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    assert_eq!(first.body["decision"]["body"]["assumptions"], list(2));

    // An answer to the wait that the cell answers with another wait.
    let mut next = the_wait(Some(list(3)));
    next.wait_id = "wait-made-up-2".into();
    t.desktop[0].respond_with(InternalCellDecision::AwaitHuman(next));
    let answer = json!({"run_token": first.body["run_token"], "wait_id": "wait-made-up",
        "choice": "approve", "answered_by": "user", "client_request_id": "answer-ar2-1"});
    let answered = owner.respond(answer.clone()).await;
    assert_eq!(answered.status, StatusCode::OK, "{}", answered.body);
    assert_eq!(
        answered.body["decision"]["kind"], "await_human",
        "{}",
        answered.body
    );
    assert_eq!(answered.body["decision"]["body"]["assumptions"], list(3));

    // The same answer again is its replay, as it was.
    let again = owner.respond(answer).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    assert_eq!(again.body["decision"]["body"]["assumptions"], list(3));
    assert_eq!(again.body["decision"], answered.body["decision"]);
}

/// On a wait the list reaches the client as the cell sent it, at the level
/// of the wait, beside `question` and `questions`; each question object
/// keeps only `id`, `text` and `options`. Its replay and
/// `/v1/workflows/active` carry it too.
#[tokio::test]
async fn a_waits_assumptions_reach_the_client_beside_the_questions() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-aw", "seat-aw").await;
    let started = owner
        .post(
            "/v1/workflows/start",
            json!({
                "workflow_id": "desktop-requirements", "issue": issue(), "protocol_version": "v2",
                "run_context": {"device_id": "dev-1", "thread_id": "thread-aw", "origin": "chat"}
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::OK, "{}", started.body);
    let cur = Cursor::from_start(&started);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(2)))));
    let first = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let body = &first.body["decision"]["body"];
    assert_eq!(body["assumptions"], list(2), "{}", first.body);
    for q in body["questions"].as_array().expect("questions") {
        let keys: Vec<&str> = q
            .as_object()
            .expect("q")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["id", "options", "text"], "{q}");
    }

    let again = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert!(replayed(&again), "a replay");
    assert!(again.raw == first.raw, "the cached answer");

    let active = owner
        .post(
            "/v1/workflows/active",
            json!({"device_id": "dev-1", "thread_id": "thread-aw"}),
        )
        .await;
    assert_eq!(active.status, StatusCode::OK, "{}", active.body);
    assert_eq!(
        active.body["runs"][0]["wait"]["assumptions"],
        list(2),
        "{}",
        active.body
    );
}

/// A wait without the field is on the wire as before: no key at all.
#[tokio::test]
async fn a_wait_without_assumptions_is_unchanged() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-an", "seat-an").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(None)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("assumptions"), "{raw}");
}

/// A cell's list over the caps on a wait is the cell's fault (`502`), as an
/// oversized question is.
#[tokio::test]
async fn a_cells_wait_list_over_the_caps_is_the_cells_fault() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ac", "seat-ac").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(list(17)))));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(
        !raw.contains("round corner"),
        "the text is not echoed: {raw}"
    );
}

/// Keys a newer cell adds to an item never make it the cell's fault: many
/// or large ones are trimmed to the bound, and the item reaches the client
/// with every key the gateway knows.
#[tokio::test]
async fn a_cells_unknown_keys_are_trimmed_never_refused() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ak", "seat-ak").await;
    let mut many = item(0);
    for k in 0..20 {
        many[format!("x_{k:02}")] = json!(k);
    }
    let mut large = item(1);
    large["x_large"] = json!("e".repeat(5000));
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    t.desktop[0].next_step_with(InternalCellDecision::AwaitHuman(the_wait(Some(json!([
        many, large
    ])))));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let got = r.body["decision"]["body"]["assumptions"]
        .as_array()
        .expect("list")
        .clone();
    assert_eq!(got.len(), 2);
    let known = [
        "description",
        "about",
        "chose",
        "keeps_existing",
        "why",
        "ask_id",
        "changes",
    ];
    for (n, i) in got.iter().enumerate() {
        let i = i.as_object().expect("item");
        for k in known {
            assert_eq!(i[k], item(n)[k], "{k}");
        }
        let extra: serde_json::Map<String, Value> = i
            .iter()
            .filter(|(k, _)| !known.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert!(extra.len() <= 8, "{extra:?}");
        assert!(size(&Value::Object(extra)) <= 2048);
    }

    // On a `complete` body too.
    let mut many = item(0);
    for k in 0..20 {
        many[format!("x_{k:02}")] = json!(k);
    }
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": [many]})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["assumptions"][0]["description"],
        item(0)["description"]
    );
}

/// On a `complete` body the run's list reaches the client unchanged, so it
/// can hand it to the next flow.
#[tokio::test]
async fn a_complete_bodys_assumptions_reach_the_client() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-ad", "seat-ad").await;
    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(2)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "complete", "{}", r.body);
    assert_eq!(
        r.body["decision"]["body"]["assumptions"],
        list(2),
        "{}",
        r.body
    );

    let cur = Cursor::from_start(&owner.start_v2("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(17)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::BAD_GATEWAY, "{}", r.body);
}

/// A v1 client gets no `complete` body, so no `assumptions` either.
#[tokio::test]
async fn a_v1_client_gets_no_assumptions_on_complete() {
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-a1", "seat-a1").await;
    let cur = Cursor::from_start(&owner.start("single-issue-cycle").await);
    let body: InternalCompleteBody =
        serde_json::from_value(json!({"stage_id": "done", "assumptions": list(2)})).expect("body");
    t.desktop[0].next_step_with(InternalCellDecision::Complete(Some(body)));
    let r = owner
        .next(&cur.run_token, cur.step_seq, &cur.stage, receipt(&["plan"]))
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["protocol_version"], "v1", "{}", r.body);
    assert_eq!(r.body["decision"]["kind"], "complete", "{}", r.body);
    let raw = String::from_utf8_lossy(&r.raw).into_owned();
    assert!(!raw.contains("assumptions"), "{raw}");
}

/// `marked_answers` reaches the cell on a start, from the body or the
/// header, and on the catalog. The cell enforces it from engine 20 and
/// reads it at start only (Tam-ma/tamma#867); an older cell ignores it. So
/// it is not kept in the run token: later calls need no header for it.
#[tokio::test]
async fn marked_answers_reaches_the_cell_and_is_not_sealed() {
    assert!(!SEALED_STEP_CAPABILITIES.contains(&CAPABILITY_MARKED_ANSWERS));
    let t = topology(&["d-1"], &["s-1"]).await;
    let owner = t.h.client("tenant-am", "seat-am").await;
    let declared = |hit: &Hit| {
        hit.body["capabilities"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| c == CAPABILITY_MARKED_ANSWERS))
    };

    let r = owner
        .post(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2",
                   "capabilities": [CAPABILITY_OPTIONAL_MAX_TURNS, CAPABILITY_MARKED_ANSWERS]}),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(declared(
        &t.desktop[0].hits_on(PATH_START).pop().expect("start")
    ));
    let mut cur = Cursor::from_start(&r);
    let claims =
        t.h.state
            .engine
            .tokens()
            .open_unchecked_expiry(cur.run_token.as_str().expect("token"))
            .expect("claims");
    assert_eq!(claims.sealed_capabilities, 0, "nothing kept");
    let next = owner
        .post(
            "/v1/workflows/next-step",
            json!({"run_token": cur.run_token, "step_seq": cur.step_seq,
                   "stage_id": cur.stage, "receipt": receipt(&["plan"])}),
        )
        .await;
    assert_eq!(
        next.status,
        StatusCode::OK,
        "no header needed: {}",
        next.body
    );
    cur.apply(&next);

    let header = format!("{CAPABILITY_OPTIONAL_MAX_TURNS}, {CAPABILITY_MARKED_ANSWERS}");
    let r = owner
        .post_with_headers(
            "/v1/workflows/start",
            json!({"workflow_id": "single-issue-cycle", "issue": issue(), "protocol_version": "v2"}),
            &[(CLIENT_CAPABILITIES_HEADER, &header)],
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(declared(
        &t.desktop[0].hits_on(PATH_START).pop().expect("start")
    ));

    let c = owner
        .catalog_with(&[(CLIENT_CAPABILITIES_HEADER, &header)])
        .await;
    assert_eq!(c.status, StatusCode::OK, "{}", c.body);
    let hit = t.desktop[0]
        .hits_on(PATH_WORKFLOW_CATALOG)
        .pop()
        .expect("catalog");
    assert!(declared(&hit), "{}", hit.body);
}
