//! Runs of `blocks.v1`: `/v1/runs/{start,report,where,end,copy}`, and what
//! the list of flows and the list of open runs say about them.
//!
//! The gateway keeps nothing about such a run. It reads a message strictly,
//! looks the run up at the cells by its id and its owner, and passes on only
//! what a cell says clearly: an answer that has the whole form, or one of the
//! codes the message can get, alone in its body. Anything else is `503`,
//! never a yes or a no, and the app sends the same message again. The plain
//! `500`, with no body or `{}`: a cell can't read what it keeps of a run;
//! then only `end` helps.
//!
//! The id of another person's run is `unknown_run` in every message, and to
//! `where`, `end` and `report` that is also the answer for an id nobody has.
//! `start` can't hide that an id is taken, since a free one begins a run: it
//! says `unknown_run` and nothing about whose run it is or what it does. The
//! ids are random UUIDs that the app makes.
//!
//! `no_block_version`, `unknown_run`, an end and a list are what an app may
//! act on for good. Each rests on a clear answer: that there is no run, on
//! one of every cell of the pool that can be asked. A path that isn't there,
//! no answer, an unclear one and one that contradicts another are `503`.
//! Switched off, the gateway never says `no_block_version`: an earlier start
//! of the same run may still be on its way through another gateway.
//!
//! Where this ends: the gateway checks the form of an answer and whether it
//! fits what this same request already knows (what was sent, and what
//! `where` just said). What has to be equal is compared; nothing is worked
//! out from a flow. Whether the engine tells the truth otherwise is the
//! engine's part, with its own tests and review.
//!
//! Only the cell knows a flow's fields, so it checks `inputs` and `state`.
//! What can't be a name or a value of a flow by its form is replaced first:
//! no free text leaves the gateway, and none is logged.
//!
//! One gateway works on a limited number of these messages at once
//! ([`crate::state::RunPlaces`]). One takes its place after the sign-in and
//! the limit on requests and before any of its body is read, and has it until
//! the answer is out. Without a place it is `503`, and the app sends it again.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    fmt,
    marker::PhantomData,
};

use axum::{
    body::Bytes,
    extract::{Extension, FromRequest, FromRequestParts, Request, State},
    http::{header::CONTENT_TYPE, request::Parts, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{
    de::{value::MapAccessDeserializer, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, Map, Value};
use tamma_brain_core::{auth::AuthContext, cells::PoolNeed, CoreError, CoreResult};
use tamma_brain_protocol::{
    admin::{CellInfo, CellStatus},
    internal::InternalCaller,
    json_keys::MAX_JSON_DEPTH,
    limits::{MAX_ACTIVE_RUNS, MAX_TITLE_CHARS},
    refuse_duplicate_keys, CellPool, ErrorCode, Role, WorkflowCatalogEntry,
    WorkflowCatalogResponse, WorkflowTier, CLIENT_CAPABILITIES_HEADER, WORKFLOW_UNAVAILABLE_REASON,
};

use crate::{
    backend::{roles_ok, unavailable, upstream, ElsaCellBackend},
    client_version::{self, PlainVersion},
    error::ApiError,
    extract::{is_json, RunAuthed},
    routes::{cell_failure, check_after_wait, wait_pool, WaitTokenCheck},
    state::{AppState, RunPlace, WaitDeadline},
};

/// The name in both lists of capabilities.
pub const CAPABILITY: &str = "blocks_v1";

const UNKNOWN_RUN: &str = "unknown_run";
/// The result every block has: it ends the run, and nothing else.
const STOPPED: &str = "stopped";
/// How a run ends that a person ended. No block has it as a result.
const CANCELLED: &str = "cancelled";
const NOT_PAID: &str = "ENTITLEMENT.TAMMA_AI_REQUIRED";
pub(crate) const INVALID: &str = "invalid_state";

/// How long after the gateway took a start it can still go to a cell. When a
/// flow gets its first version of this form, a cell begins no run of it for
/// 5 minutes: until every start is over that was on its way while the
/// answer still was `no_block_version`.
const START_LIMIT_MS: u64 = 2 * 60 * 1000;

type Object = Map<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum What {
    Start,
    Report,
    Where,
    End,
}

impl What {
    fn name(self) -> &'static str {
        match self {
            What::Start => "start",
            What::Report => "report",
            What::Where => "where",
            What::End => "end",
        }
    }

    fn cell_path(self) -> &'static str {
        match self {
            What::Start => "/internal/brain/v1/runs/start",
            What::Report => "/internal/brain/v1/runs/report",
            What::Where => "/internal/brain/v1/runs/where",
            What::End => "/internal/brain/v1/runs/end",
        }
    }

    fn fields(self) -> &'static [(&'static str, Kind)] {
        match self {
            What::Start => &[
                ("run_id", Kind::Id),
                ("computer", Kind::Id),
                ("flow", Kind::Flow),
                ("inputs", Kind::Values),
            ],
            What::Report => &[
                ("run_id", Kind::Id),
                ("computer", Kind::Id),
                ("flow", Kind::Flow),
                ("version", Kind::Version),
                ("block", Kind::Name),
                ("number", Kind::Number),
                ("result", Kind::Name),
                ("state", Kind::Values),
            ],
            What::Where | What::End => &[("run_id", Kind::Id)],
        }
    }

    /// Only these need a subscription, so only these say if there is one.
    fn paid_only(self) -> bool {
        matches!(self, What::Start | What::Report)
    }

    /// The refusals a cell can give to this message. For somebody who doesn't
    /// pay the subscription is refused before anything else is looked at but
    /// whose run it is and on which computer: what can only come after that
    /// is no answer.
    fn refusal(self, paid: bool, status: u16, code: &str) -> Option<&'static str> {
        use What::{End, Report, Start, Where};
        const ALL: &[What] = &[Start, Report, Where, End];
        const OPEN: &[What] = &[Start, Report, Where];
        const PAID: &[What] = &[Start, Report];
        [
            (404, UNKNOWN_RUN, ALL),
            (409, "other_way", ALL),
            (409, "other_form_version", OPEN),
            (409, "not_built_yet", OPEN),
            (400, "unknown_field", PAID),
            (400, INVALID, PAID),
            (409, "other_computer", PAID),
            (403, NOT_PAID, PAID),
            (409, "run_id_taken", &[Start]),
            (404, "no_block_version", &[Start]),
            (409, "withdrawn", &[Start]),
            (409, "not_this_step", &[Report]),
            (409, "already_answered", &[Report]),
            (400, "invalid_result", &[Report]),
        ]
        .into_iter()
        .find(|(s, c, by)| *s == status && *c == code && by.contains(&self))
        .map(|(_, c, _)| c)
        .filter(|c| match paid || !self.paid_only() {
            true => *c != NOT_PAID,
            false => [UNKNOWN_RUN, "other_computer", NOT_PAID].contains(c),
        })
    }
}

// ---- Reading a message ----------------------------------------------------

/// The JSON text of a message, or `None` if it is nested deeper than the
/// protocol allows. A whole number `-0` is written as `0`: the parser reads
/// it as the float `-0.0`, which is no whole number.
fn plain(body: &[u8]) -> Option<Cow<'_, [u8]>> {
    let mut out = Cow::Borrowed(body);
    let (mut inside, mut escaped, mut depth) = (false, false, 0_usize);
    for (i, b) in body.iter().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if inside => escaped = true,
            b'"' => inside = !inside,
            b'{' | b'[' if !inside => {
                depth += 1;
                if depth > MAX_JSON_DEPTH {
                    return None;
                }
            }
            b'}' | b']' if !inside => depth = depth.saturating_sub(1),
            b'-' if !inside && body.get(i + 1) == Some(&b'0') => {
                // Not `-0.5`, `-0e1`, `-01` or the end of `1e-0`.
                let more = body
                    .get(i + 2)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'.');
                let exponent = i > 0 && matches!(body[i - 1], b'e' | b'E');
                if !more && !exponent {
                    out.to_mut()[i] = b' ';
                }
            }
            _ => {}
        }
    }
    Some(out)
}

/// A JSON value as it was written: names in order and with repeats, which a
/// map would drop, and a number only if it is a whole one.
enum Node {
    Null,
    Bool(bool),
    Int(i64),
    Text(String),
    Object(Vec<(String, Node)>),
    /// A list, or a number that is no `i64`: no field takes one.
    Other,
}

impl<'de> Deserialize<'de> for Node {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Node;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> Result<Node, E> {
                Ok(Node::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<Node, E> {
                Ok(Node::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Node, E> {
                Ok(Node::Int(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Node, E> {
                Ok(i64::try_from(v).map_or(Node::Other, Node::Int))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Node, E> {
                Ok(Node::Other)
            }
            fn visit_str<E>(self, v: &str) -> Result<Node, E> {
                Ok(Node::Text(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                while a.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Node::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Node, A::Error> {
                let mut out = Vec::new();
                while let Some(e) = a.next_entry()? {
                    out.push(e);
                }
                Ok(Node::Object(out))
            }
        }
        d.deserialize_any(V)
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Id,
    Flow,
    Version,
    Name,
    Number,
    Values,
}

/// An id as the app makes it: a UUID in small letters.
fn is_id(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// A name inside a flow: a block, a result, a field or a word.
fn is_name(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
}

fn is_flow(s: &str) -> bool {
    s.len() <= 100
        && !s.is_empty()
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

fn is_version(s: &str) -> bool {
    PlainVersion::parse(s).is_some()
}

/// `4.0`, `3.9.2`.
fn is_form_version(s: &str) -> bool {
    s.len() <= 20
        && s.split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// `s`, or a text that is never a name if `s` can't be one.
fn or_blank(s: String, ok: bool) -> Value {
    Value::String(if ok { s } else { "?".into() })
}

/// A value of `inputs` or `state`, for the cell to judge. A text that can't
/// be a word or an id is blanked, and a value no field takes is a list: it
/// is refused at the same place in the order, and not told.
fn value(v: Node) -> Value {
    match v {
        Node::Null => Value::Null,
        Node::Bool(b) => b.into(),
        Node::Int(n) => n.into(),
        Node::Text(s) => {
            let ok = is_name(&s) || is_id(&s);
            or_blank(s, ok)
        }
        Node::Object(_) | Node::Other => json!([]),
    }
}

/// One field of a message as it goes to the cell; `None`: `invalid_state`.
fn field(kind: Kind, v: Node) -> Option<Value> {
    Some(match (kind, v) {
        (Kind::Id, Node::Text(s)) if is_id(&s) => s.into(),
        (Kind::Flow, Node::Text(s)) => {
            let ok = is_flow(&s);
            or_blank(s, ok)
        }
        (Kind::Version, Node::Text(s)) => {
            let ok = is_version(&s);
            or_blank(s, ok)
        }
        (Kind::Name, Node::Text(s)) => {
            let ok = is_name(&s);
            or_blank(s, ok)
        }
        (Kind::Number, Node::Int(n)) => i32::try_from(n).ok()?.into(),
        (Kind::Values, Node::Object(entries)) => {
            let mut names = BTreeSet::new();
            let once = |(k, _): &(String, Node)| names.insert(k.clone());
            if !entries.iter().all(once) {
                return None;
            }
            entries
                .into_iter()
                .map(|(k, v)| (if is_name(&k) { k } else { "?".into() }, value(v)))
                .collect::<Object>()
                .into()
        }
        _ => return None,
    })
}

/// The message with exactly `fields`, each once, or its code. An unknown
/// field comes before everything else.
fn read(body: &[u8], fields: &[(&str, Kind)]) -> Result<Object, &'static str> {
    let text = plain(body).ok_or(INVALID)?;
    let Ok(Node::Object(entries)) = serde_json::from_slice(&text) else {
        return Err(INVALID);
    };
    if entries.iter().any(|(k, _)| fields.iter().all(|f| f.0 != k)) {
        return Err("unknown_field");
    }
    // As many as there are fields, and below each of them is found.
    if entries.len() != fields.len() {
        return Err(INVALID);
    }
    let mut out = Object::new();
    for (k, v) in entries {
        let kind = fields.iter().find(|f| f.0 == k).ok_or(INVALID)?.1;
        if out.insert(k, field(kind, v).ok_or(INVALID)?).is_some() {
            return Err(INVALID);
        }
    }
    Ok(out)
}

// ---- What a cell says -----------------------------------------------------

/// A `200` of a cell, not to `end`. Which of the optional ones must be there: [`Answer::read`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    run_id: String,
    flow: String,
    version: String,
    number: i64,
    state: Object,
    ended: Option<String>,
    block: Option<String>,
    form_version: Option<String>,
    piece: Option<u32>,
    definition: Option<Object>,
    app_parts: Option<Object>,
    ends_as_done: Option<Vec<String>>,
    parts: Option<Object>,
    settings: Option<Object>,
    texts: Option<Object>,
    at_limit: Option<Vec<String>>,
}

/// A number a flow can declare: whole, not negative, 32 bit.
fn is_count(v: &Value) -> bool {
    v.as_i64()
        .is_some_and(|n| (0..=i64::from(i32::MAX)).contains(&n))
}

/// What kind of value a field has. A run id can be empty.
fn kind_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "id",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(s) if is_id(s) => "id",
        Value::String(_) => "word",
        Value::Array(_) | Value::Object(_) => "",
    }
}

/// Whether a field declared as `declared` can have the value. A type this
/// gateway doesn't know is a later form's: nothing can be said of it, and a
/// run must not stop here because of it.
fn can_have(declared: &Value, v: &Value) -> bool {
    let limit = |k: &str| declared.get(k).and_then(Value::as_i64);
    match declared.get("type").and_then(Value::as_str) {
        Some(t @ ("bool" | "id")) => kind_of(v) == t,
        Some("number") => match (v.as_i64(), limit("min"), limit("max")) {
            (Some(v), Some(min), Some(max)) => (min..=max).contains(&v),
            _ => false,
        },
        Some("word") => {
            let words = declared.get("values").and_then(Value::as_array);
            let name = |w: &Value| w.as_str().is_some_and(is_name);
            words.is_some_and(|w| w.iter().all(name) && w.contains(v))
        }
        Some(t) => is_name(t),
        None => false,
    }
}

/// The form whose names inside a block this gateway knows.
const KNOWN_FORM: &str = "4.0";

/// Everything that a field called `key` names in `v`, at any depth. Below
/// some fields the keys are words the flow chose, never fields.
fn named<'a>(v: &'a Value, key: &str, words: bool, out: &mut BTreeSet<&'a str>) {
    const WORDS: [&str; 10] = [
        "routes",
        "loops",
        "set",
        "means",
        "opens",
        "takes_words",
        "needs",
        "options",
        "words",
        "lines",
    ];
    match v {
        Value::Array(l) => l.iter().for_each(|v| named(v, key, false, out)),
        Value::Object(o) => {
            for (k, v) in o {
                match v {
                    Value::String(s) if !words && k == key => {
                        out.insert(s);
                    }
                    v => named(v, key, !words && WORDS.contains(&k.as_str()), out),
                }
            }
        }
        _ => {}
    }
}

/// Names, each once.
fn are_names<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    names.into_iter().all(|n| is_name(n) && seen.insert(n))
}

/// The results of a block, if it has the shape every block has: its name, its
/// results with a way for each, its fields and what is inside. Whether it is
/// the right block and a good one is the cell's to know, which has the flow.
fn results_of<'a>(definition: &'a Object, block: &str) -> Option<BTreeSet<&'a str>> {
    let object = |k: &str| definition.get(k).and_then(Value::as_object);
    let options = definition.get("options")?.as_array()?;
    let options: Vec<&str> = options.iter().map(Value::as_str).collect::<Option<_>>()?;
    let routes = object("routes")?;
    let state = object("state")?;
    let stages = object("inside")?.get("stages")?.as_array()?;
    let ok = definition.get("stage_id")? == block
        && !options.is_empty()
        && are_names(options.iter().copied())
        && routes.len() == options.len()
        && options.iter().all(|o| routes.contains_key(*o))
        && state.iter().all(|(k, d)| is_name(k) && d.is_object())
        && !stages.is_empty()
        && stages.iter().all(Value::is_object);
    ok.then(|| options.into_iter().collect())
}

/// The fields of an answer: `run_id`, `flow`, `version`, `number`, `state`
/// and `ended`, or the first five and the ten of an open block.
const ENDED_FIELDS: usize = 6;
const OPEN_FIELDS: usize = 15;

impl Answer {
    /// The values of an answer that was checked before.
    fn of(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }

    /// The answer to `sent`, if it has the whole form and can be its answer.
    fn read(what: What, sent: &Object, bytes: &[u8]) -> Option<Self> {
        refuse_duplicate_keys(bytes).ok()?;
        let all: Object = serde_json::from_slice(bytes).ok()?;
        let count = all.len();
        let a: Answer = serde_json::from_value(Value::Object(all)).ok()?;
        let state_ok = a.state.iter().all(|(k, v)| {
            is_name(k)
                && match v {
                    Value::Null | Value::Bool(_) => true,
                    Value::Number(_) => is_count(v),
                    Value::String(s) => is_name(s) || is_id(s),
                    _ => false,
                }
        });
        // `null` reads as "not there", so the count settles the rest.
        let form_ok = match (&a.ended, &a.block) {
            (Some(end), None) => is_name(end) && count == ENDED_FIELDS,
            (None, Some(block)) => {
                let results = results_of(a.definition.as_ref()?, block)?;
                let done = a.ends_as_done.as_ref()?;
                let known = a.form_version.as_deref() == Some(KNOWN_FORM);
                is_name(block)
                    // Every block can end the run, and only a person's end
                    // is called `cancelled`.
                    && (!known || results.contains(STOPPED) && !results.contains(CANCELLED))
                    && count == OPEN_FIELDS
                    && is_form_version(a.form_version.as_ref()?)
                    && a.piece? > 0
                    && are_names(done.iter().map(String::as_str))
                    && done
                        .iter()
                        .all(|w| w != STOPPED && results.contains(w.as_str()))
                    && are_names(a.at_limit.as_ref()?.iter().map(String::as_str))
                    && [&a.app_parts, &a.parts, &a.settings, &a.texts]
                        .iter()
                        .all(|p| p.is_some())
                    && a.has_values_for(&a)
                    && a.has_what_it_names()
            }
            _ => false,
        };
        let same = |k: &str, v: &str| sent.get(k).is_some_and(|s| s == v);
        let fits = match what {
            // An input and a field of the state never have the same name.
            What::Start => {
                let inputs = sent.get("inputs").and_then(Value::as_object)?;
                same("flow", &a.flow) && !inputs.keys().any(|k| a.state.contains_key(k))
            }
            What::Report => {
                let reported = sent.get("number").and_then(Value::as_i64)?;
                let stopped = same("result", STOPPED);
                let told = sent.get("state").and_then(Value::as_object)?;
                let kept = told.iter().all(|(k, v)| a.state.get(k) == Some(v));
                let goes_with = match a.ended.as_deref() {
                    // A person ended it before this report came, so nobody
                    // looked at what it says.
                    Some(CANCELLED) if a.number == reported => true,
                    // `stopped` ends the run there, and has no values.
                    Some(STOPPED) if stopped => a.number == reported && told.is_empty(),
                    // The other word is the server's own: no block has it as
                    // a result, so no report with it was taken.
                    _ if stopped || same("result", CANCELLED) => false,
                    // Over with this report, at the block right after it, or
                    // ended there by a person: the reported values are there.
                    None | Some(CANCELLED) if a.number == reported + 1 => kept,
                    Some(_) if a.number == reported => kept,
                    // Later blocks can have changed them. The state still has
                    // each of them, with a value of the same kind.
                    _ => {
                        let still = |(k, v)| {
                            let now = a.state.get(k);
                            now.is_some_and(|w| kind_of(w) == kind_of(v))
                        };
                        a.number > reported && told.iter().all(still)
                    }
                };
                // The first number is 1.
                same("flow", &a.flow)
                    && same("version", &a.version)
                    && reported > 0
                    && goes_with
                    && (a.ended.is_some() || a.can_follow_report(sent, told))
            }
            What::Where | What::End => true,
        };
        (state_ok
            && form_ok
            && fits
            && same("run_id", &a.run_id)
            && is_flow(&a.flow)
            && is_version(&a.version)
            && (1..=i64::from(i32::MAX)).contains(&a.number))
        .then_some(a)
    }

    /// The fields its block reports, as they are declared. No other block
    /// has one of them.
    fn declared(&self) -> Option<&Object> {
        self.definition.as_ref()?.get("state")?.as_object()
    }

    /// Whether a report of its block can let the run go on, and change its
    /// fields: it has a result besides `stopped`. That one only ends the
    /// run, and has no values.
    fn can_go_on(&self) -> bool {
        let options = self.definition.as_ref().and_then(|d| d.get("options"));
        let mut options = options.and_then(Value::as_array).into_iter().flatten();
        options.any(|o| o != STOPPED)
    }

    /// Whether its block can have reported since `before`, or its fields are
    /// as they were.
    fn can_have_reported_since(&self, before: &Answer) -> bool {
        let mut fields = self.declared().into_iter().flat_map(Object::keys);
        self.ended.is_some()
            || self.can_go_on()
            || fields.all(|k| self.state.get(k) == before.state.get(k))
    }

    /// Whether each field of its block has a value in the state of `other`
    /// that it can have.
    fn has_values_for(&self, other: &Answer) -> bool {
        self.declared().map_or(true, |fields| {
            let has = |(k, d)| other.state.get(k).is_some_and(|v| can_have(d, v));
            fields.iter().all(has)
        })
    }

    /// Whether the parts, settings and texts that the app needs for its block
    /// came with it: what `app_parts` and the block name, and what those
    /// parts name. Where a way leads doesn't matter for it. Of a later form
    /// only `app_parts` is known.
    fn has_what_it_names(&self) -> bool {
        let there = |all: &Option<Object>, k: &str| all.as_ref().is_some_and(|a| a.contains_key(k));
        // The form's own words for "no part of this flow".
        let part = |k: &str| ["beside", "none"].contains(&k) || there(&self.parts, k);
        let mut app_parts = self.app_parts.iter().flat_map(Object::values);
        if !app_parts.all(|p| p.as_str().is_some_and(part)) {
            return false;
        }
        if self.form_version.as_deref() != Some(KNOWN_FORM) {
            return true;
        }
        // Each part that came is needed, so all of them are looked through.
        let inside = self.definition.iter().filter_map(|d| d.get("inside"));
        let all = inside.chain(self.parts.iter().flat_map(Object::values));
        let [mut parts, mut settings, mut texts] = [(); 3].map(|()| BTreeSet::new());
        for v in all {
            named(v, "part", false, &mut parts);
            named(v, "on_failed", false, &mut parts);
            named(v, "setting", false, &mut settings);
            named(v, "question", false, &mut texts);
        }
        parts.into_iter().all(part)
            && settings.into_iter().all(|k| there(&self.settings, k))
            && texts.into_iter().all(|k| there(&self.texts, k))
    }

    /// Whether its block can come after this report. If it is the same block,
    /// it has the reported result and exactly the reported fields; if not,
    /// it has none of them.
    fn can_follow_report(&self, sent: &Object, told: &Object) -> bool {
        let (Some(definition), Some(fields)) = (&self.definition, self.declared()) else {
            return false;
        };
        if sent.get("block").and_then(Value::as_str) != self.block.as_deref() {
            return !told.keys().any(|k| fields.contains_key(k));
        }
        let options = definition.get("options").and_then(Value::as_array);
        let has = |(k, v)| fields.get(k).is_some_and(|d| can_have(d, v));
        options.is_some_and(|o| sent.get("result").is_some_and(|r| o.contains(r)))
            && told.len() == fields.len()
            && told.iter().all(has)
    }

    /// Whether only fields of the block of `before` have another value than
    /// there: one report changes no others.
    fn keeps_what_others_said(&self, before: &Answer) -> bool {
        let own = |k| before.declared().is_some_and(|d| d.contains_key(k));
        let mut state = self.state.iter();
        state.all(|(k, v)| own(k) || before.state.get(k) == Some(v))
    }

    /// The same for an open block two numbers on. The block of `before`
    /// reported, and one more: what else has changed is all of that one. If
    /// a field of the block handed out is among it, that one was this block.
    fn has_one_other_report_since(&self, before: &Answer) -> bool {
        let of = |a: &Answer, k: &str| a.declared().is_some_and(|d| d.contains_key(k));
        let state = self.state.iter();
        let mut others = state
            .filter(|(k, v)| before.state.get(*k) != Some(*v) && !of(before, k))
            .map(|(k, _)| of(self, k));
        others.next().map_or(true, |own| others.all(|o| o == own))
    }

    /// Whether two answers about one run agree in what never changes: flow
    /// and version, the names in the state and the kind of each value and, if
    /// both have a block, all that belongs to the version. A block that comes
    /// up again is the same block, and a part, a setting or a text of the
    /// same name is the same.
    fn same_version(&self, other: &Answer) -> bool {
        let mut state = self.state.iter();
        let kinds = self.state.len() == other.state.len()
            && state.all(|(k, v)| {
                let there = other.state.get(k);
                there.is_some_and(|w| kind_of(v) == kind_of(w))
            })
            && self.has_values_for(other)
            && other.has_values_for(self);
        let parts = [
            (&self.parts, &other.parts),
            (&self.settings, &other.settings),
            (&self.texts, &other.texts),
        ];
        let alike = |a: &Option<Object>, b: &Option<Object>| {
            let (Some(a), Some(b)) = (a, b) else {
                return false;
            };
            a.iter().all(|(k, v)| b.get(k).map_or(true, |w| w == v))
        };
        let block = self.ended.is_some()
            || other.ended.is_some()
            || (self.form_version == other.form_version
                && self.piece == other.piece
                && self.app_parts == other.app_parts
                && parts.iter().all(|(a, b)| alike(a, b))
                && if self.block == other.block {
                    self.definition == other.definition
                        && self.ends_as_done == other.ends_as_done
                        && parts.iter().all(|(a, b)| a == b)
                } else {
                    let (a, b) = (self.declared(), other.declared());
                    a.zip(b)
                        .is_some_and(|(a, b)| !a.keys().any(|k| b.contains_key(k)))
                });
        self.flow == other.flow && self.version == other.version && kinds && block
    }
}

/// The end in the answer to `end`: the run's id and how it ended, nothing
/// else. It is there also for a run nobody can read.
fn read_over(sent: &Object, bytes: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Over {
        run_id: String,
        ended: String,
    }
    refuse_duplicate_keys(bytes).ok()?;
    let all: Object = serde_json::from_slice(bytes).ok()?;
    let over: Over = serde_json::from_value(Value::Object(all)).ok()?;
    let ok = sent
        .get("run_id")
        .is_some_and(|id| id == over.run_id.as_str());
    (ok && is_name(&over.ended)).then_some(over.ended)
}

/// The code of a refusal: an object with the field `error`, once, and nothing
/// else.
fn read_code(bytes: &[u8]) -> Option<String> {
    let Ok(Node::Object(mut fields)) = serde_json::from_slice(bytes) else {
        return None;
    };
    match (fields.pop(), fields.is_empty()) {
        (Some((name, Node::Text(code))), true) if name == "error" => Some(code),
        _ => None,
    }
}

/// Whether a `500` is the plain one: no body at all, or an empty object.
pub(crate) fn is_plain(bytes: &[u8]) -> bool {
    bytes.is_empty()
        || matches!(serde_json::from_slice(bytes), Ok(Node::Object(fields)) if fields.is_empty())
}

/// Whether two answers say the same. The order of names doesn't matter.
fn same_json(a: &[u8], b: &[u8]) -> bool {
    let read = |x| serde_json::from_slice::<Value>(x).ok();
    read(a).is_some_and(|a| read(b) == Some(a))
}

/// What a cell said clearly.
enum Said {
    /// The cell's own bytes, checked by [`Answer::read`]. Only the bytes:
    /// as values they can take many times the memory, and a start waits for
    /// a cell with what `where` said in its hands.
    Yes(Vec<u8>),
    /// The answer to `end`: the run is over, with this end.
    Over(Vec<u8>, String),
    No(u16, &'static str),
    /// The plain `500`: what it keeps of a run can't be read. That may be
    /// this one, so nothing is guessed. The app asks again, and can still end
    /// the run.
    CantRead,
    /// `404` with no code: a cell from before these messages.
    NoSuchPath,
}

impl Said {
    fn is_unknown(&self) -> bool {
        matches!(self, Said::No(_, UNKNOWN_RUN))
    }

    /// Whether a cell can say this to a start after `before` to `where`. The
    /// run may have gone on or ended in between. It never goes back, changes
    /// its version or its end, and never becomes a new one, so what is only
    /// said to a new run can't be said of it.
    fn can_follow(&self, before: &Said) -> bool {
        match (before, self) {
            (_, Said::CantRead) => true,
            // Nothing has happened to it.
            (Said::Yes(was), Said::Yes(now)) if was == now => true,
            (Said::Yes(was), Said::Yes(now)) => {
                let (Some(before), Some(after)) = (Answer::of(was), Answer::of(now)) else {
                    return false;
                };
                let (b, a) = (&before, &after);
                let still = a.number == b.number;
                let ahead = a.number.saturating_sub(b.number);
                if b.ended.is_some() || (still && a.ended.is_none()) {
                    // Nor here, whatever order the names have. Never more
                    // than two answers are there as values at a time.
                    drop((before, after));
                    return same_json(was, now);
                }
                // How many reports came since: one for each number, and one
                // more if the last one ended the run. The first was the one
                // of the block of `before`. From three on, two or more are of
                // blocks nobody knows here, so any other field can be theirs.
                let on = match a.ended.as_deref() {
                    // A person ended it, without a report.
                    Some(CANCELLED) if still => a.state == b.state,
                    // The first one can only have been `stopped`.
                    Some(STOPPED) if still && !b.can_go_on() => a.state == b.state,
                    _ if !b.can_go_on() => false,
                    // One. A way of any result can end it as `stopped`.
                    Some(end) if still => {
                        let done = b.ends_as_done.as_ref().is_some_and(|w| !w.is_empty());
                        (done || end == STOPPED) && a.keeps_what_others_said(b)
                    }
                    None | Some(CANCELLED) if ahead == 1 => a.keeps_what_others_said(b),
                    // Two, and which block is open now is known.
                    None if ahead == 2 => a.has_one_other_report_since(b),
                    _ => ahead > 0,
                };
                on && a.can_have_reported_since(b) && a.same_version(b)
            }
            // Its block couldn't be handed out. Its end can. A run of the
            // other way never becomes one of this.
            (Said::No(_, was), Said::Yes(now)) => {
                Answer::of(now).is_some_and(|a| a.ended.is_some()) && *was != "other_way"
            }
            (_, Said::No(_, code)) => {
                ["other_computer", "run_id_taken", NOT_PAID].contains(code)
                    || matches!(before, Said::No(_, was) if was == code)
            }
            _ => false,
        }
    }
}

#[derive(Serialize)]
struct Hop<'a> {
    caller: InternalCaller,
    #[serde(skip_serializing_if = "Option::is_none")]
    paid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    may_begin: Option<bool>,
    #[serde(flatten)]
    message: &'a Object,
}

/// Who asks, for one request.
struct Asker<'a> {
    ctx: &'a AuthContext,
    paid: bool,
    /// Only for a start: whether the cell may begin a new run. `false`: it
    /// answers for a run that is there and never begins one.
    may_begin: bool,
    now_ms: u64,
    clock: &'a (dyn Fn() -> u64 + Send + Sync),
    /// No start goes to a cell after this.
    start_until_ms: u64,
}

impl ElsaCellBackend {
    /// Sends `message` to one cell. `Err`: it isn't clear what the cell did.
    async fn ask(
        &self,
        cell: &CellInfo,
        what: What,
        by: &Asker<'_>,
        message: &Object,
    ) -> CoreResult<Said> {
        let hop = Hop {
            caller: crate::backend::caller(by.ctx),
            paid: what.paid_only().then_some(by.paid),
            may_begin: (what == What::Start).then_some(by.may_begin),
            message,
        };
        let bytes = serde_json::to_vec(&hop).map_err(|e| CoreError::Internal(e.to_string()))?;
        let path = what.cell_path();
        if what == What::Start && (by.clock)() > by.start_until_ms {
            tracing::warn!(cell_id = %cell.cell_id, "a start took too long to go to a cell");
            return Err(unavailable());
        }
        let resp = self
            .send(cell, path, &by.ctx.tenant_id, bytes, by.now_ms, None)
            .await?;
        let status = resp.status().as_u16();
        let body = self.read_body(resp).await?;
        // Who doesn't pay never gets a block, and who pays is never told
        // otherwise.
        let unpaid = what.paid_only() && !by.paid;
        let said = if status == 500 {
            is_plain(&body).then_some(Said::CantRead)
        } else if status == 200 && what == What::End {
            read_over(message, &body).map(|ended| Said::Over(body, ended))
        } else if status == 200 {
            Answer::read(what, message, &body)
                .is_some_and(|_| !unpaid)
                .then_some(Said::Yes(body))
        } else {
            match read_code(&body).and_then(|c| what.refusal(by.paid, status, &c)) {
                Some(code) => Some(Said::No(status, code)),
                None if status == 404 && body.is_empty() => Some(Said::NoSuchPath),
                None => None,
            }
        };
        said.ok_or_else(|| {
            tracing::warn!(cell_id = %cell.cell_id, endpoint = path, status, "elsa cell gave no clear answer");
            unavailable()
        })
    }

    /// Asks every reachable cell of the pool until one knows the run, and
    /// says which. Nobody knows it only if each of them says so; a cell from
    /// before these messages can't say. What a cell can't read may be this
    /// run, so that is the answer if no other cell knows it.
    async fn find(
        &self,
        what: What,
        by: &Asker<'_>,
        message: &Object,
        cells: Vec<CellInfo>,
    ) -> CoreResult<Option<(CellInfo, Said)>> {
        let (mut unclear, mut cant_read) = (false, None);
        for cell in cells {
            match self.ask(&cell, what, by, message).await {
                Ok(said) if said.is_unknown() => {}
                Ok(Said::NoSuchPath) | Err(_) => unclear = true,
                Ok(Said::CantRead) => cant_read = Some((cell, Said::CantRead)),
                Ok(said) => return Ok(Some((cell, said))),
            }
        }
        if unclear {
            return Err(unavailable());
        }
        Ok(cant_read)
    }

    async fn run_message(&self, what: What, by: &Asker<'_>, message: &Object) -> CoreResult<Said> {
        let cells = self.cells_of(by.ctx.pool);
        if cells.is_empty() {
            return Err(unavailable());
        }
        let found = self.find(what, by, message, cells).await?;
        Ok(found.map_or(Said::No(404, UNKNOWN_RUN), |(_, said)| said))
    }

    /// What a cell says to a start whose id something there names; `None` if
    /// the id is free at every one of them.
    ///
    /// Nothing is reserved here, so this alone doesn't make an id unique: two
    /// starts at once can both hear that it is free. It is used only once
    /// because all cells of a pool share one database, and the cell that
    /// begins the run looks and saves there in one go. Cells with databases
    /// of their own would need a reservation they share.
    async fn named(
        &self,
        by: &Asker<'_>,
        message: &Object,
        cells: Vec<CellInfo>,
    ) -> CoreResult<Option<Said>> {
        let by = Asker { paid: false, ..*by };
        for cell in cells {
            match self.ask(&cell, What::Start, &by, message).await? {
                Said::No(_, NOT_PAID) => {}
                Said::NoSuchPath => return Err(unavailable()),
                said => return Ok(Some(said)),
            }
        }
        Ok(None)
    }

    /// The cell that knows the run of a start, and what it says of it. Every
    /// one that can be reached is asked, also one that takes no new runs.
    async fn look_for(
        &self,
        by: &Asker<'_>,
        message: &Object,
    ) -> CoreResult<Option<(CellInfo, Said)>> {
        let cells = self.cells_of(by.ctx.pool);
        if cells.is_empty() {
            return Err(unavailable());
        }
        let look: Object = message
            .iter()
            .filter(|(k, _)| *k == "run_id")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        self.find(What::Where, by, &look, cells).await
    }

    /// A start, after [`Self::look_for`]. With `begin` a new run begins at the
    /// tenant's cell, if no cell knows it yet; without, a start goes only to
    /// the cell that has the run. `None`: there is no such run, and none was
    /// begun. `on`: the way is switched on.
    async fn run_start(
        &self,
        by: &Asker<'_>,
        message: &Object,
        found: Option<(CellInfo, Said)>,
        begin: bool,
        on: bool,
    ) -> CoreResult<Option<Started>> {
        let only = |said| Some(Started { said, new: false });
        let (cell, before) = match found {
            Some((_, Said::CantRead)) => return Ok(only(Said::CantRead)),
            Some((cell, before)) => (cell, Some(before)),
            None => {
                let own = match begin {
                    true => Some(self.cells.assign_tenant(by.ctx.pool, &by.ctx.tenant_id)?),
                    false => None,
                };
                // To `where` an id is unknown too if it is somebody else's,
                // or if nobody can tell whose. Only what a cell says to a
                // start tells them from a free one, so each other cell is
                // asked with one that may begin nothing. Switched off, none
                // goes out.
                if on {
                    let mut others = self.cells_of(by.ctx.pool);
                    others.retain(|c| own.as_ref().map_or(true, |o| c.cell_id != o.cell_id));
                    if let Some(said) = self.named(by, message, others).await? {
                        return Ok(only(said));
                    }
                }
                let Some(own) = own else {
                    return Ok(None);
                };
                (own, None)
            }
        };
        let new = before.is_none();
        // It was chosen before the other cells were asked. If it takes no new
        // runs any more, the app's next start chooses again.
        let takes = |c: CellInfo| c.pool == by.ctx.pool && c.status == CellStatus::Active;
        if new && !self.cells.get(&cell.cell_id).is_some_and(takes) {
            return Err(unavailable());
        }
        let by = Asker {
            may_begin: new,
            ..*by
        };
        let said = self.ask(&cell, What::Start, &by, message).await?;
        if matches!(said, Said::NoSuchPath) {
            return Err(unavailable());
        }
        if before.is_some_and(|b| !said.can_follow(&b)) {
            tracing::warn!(cell_id = %cell.cell_id, "elsa cell contradicts what it said of a run");
            return Err(unavailable());
        }
        Ok(Some(Started {
            new: new && matches!(said, Said::Yes(..)),
            said,
        }))
    }
}

/// What a cell said to a start, and whether the run wasn't there before it:
/// two equal starts at once can both see that.
struct Started {
    said: Said,
    new: bool,
}

// ---- The routes -----------------------------------------------------------

/// Status and one word, nothing else.
fn refusal(status: StatusCode, code: &'static str) -> Response {
    (status, Json(json!({ "code": code }))).into_response()
}

pub(crate) fn invalid(code: &'static str) -> Response {
    refusal(StatusCode::BAD_REQUEST, code)
}

/// The body, or `None` if it is no JSON by its type or too large.
async fn body_of(req: Request, st: &AppState) -> Option<Bytes> {
    if !is_json(&req) {
        return None;
    }
    Bytes::from_request(req, st).await.ok()
}

fn desktop_only(ctx: &AuthContext) -> Result<(), ApiError> {
    if ctx.pool == CellPool::Desktop {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        ErrorCode::Forbidden,
        "only for Tamma Desktop",
    ))
}

/// A place for one message, or the `503` that lets the app send it again.
async fn place(what: &'static str, st: &AppState, seat: &str) -> Result<RunPlace, ApiError> {
    st.run_places.take(seat).await.ok_or_else(|| {
        tracing::warn!(what, "no place for a run message");
        unavailable().into()
    })
}

/// A cell's own bytes on their way to the app, with the place they keep.
struct Outgoing {
    bytes: Vec<u8>,
    _place: RunPlace,
}

impl AsRef<[u8]> for Outgoing {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Marks an answer that keeps a place: only the routes themselves compress it.
#[derive(Clone, Copy)]
pub(crate) struct OfRun;

/// The place is given back when the connection has let go of the bytes, not
/// already when the handler is done.
fn answered(bytes: Vec<u8>, place: RunPlace) -> Response {
    let out = Outgoing {
        bytes,
        _place: place,
    };
    let json = [(CONTENT_TYPE, "application/json")];
    (json, Extension(OfRun), Bytes::from_owner(out)).into_response()
}

type Deadline = Option<Extension<WaitDeadline>>;

/// When the gateway took a message. It stands first in a handler, so that
/// everything after it counts.
pub(crate) struct Taken(u64);

impl FromRequestParts<AppState> for Taken {
    type Rejection = Infallible;

    async fn from_request_parts(_: &mut Parts, st: &AppState) -> Result<Self, Infallible> {
        Ok(Self(st.now()))
    }
}

pub(crate) async fn start(
    State(st): State<AppState>,
    taken: Taken,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Start, st, taken, auth, deadline, headers, req).await
}

pub(crate) async fn report(
    State(st): State<AppState>,
    taken: Taken,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Report, st, taken, auth, deadline, headers, req).await
}

pub(crate) async fn where_is(
    State(st): State<AppState>,
    taken: Taken,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Where, st, taken, auth, deadline, headers, req).await
}

pub(crate) async fn end(
    State(st): State<AppState>,
    taken: Taken,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::End, st, taken, auth, deadline, headers, req).await
}

/// A copy of a flow for the computer: a later piece. No cell is asked.
pub(crate) async fn copy(
    State(st): State<AppState>,
    auth: RunAuthed,
    req: Request,
) -> Result<Response, ApiError> {
    let ctx = &auth.auth.ctx;
    desktop_only(ctx)?;
    let _place = place("copy", &st, &ctx.seat_key()).await?;
    let body = body_of(req, &st).await.unwrap_or_default();
    Ok(match read(&body, &[("flow", Kind::Flow)]) {
        Ok(_) => refusal(StatusCode::CONFLICT, "not_built_yet"),
        Err(code) => invalid(code),
    })
}

async fn message(
    what: What,
    st: AppState,
    Taken(taken_ms): Taken,
    RunAuthed { auth, paid }: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    let ctx = &auth.ctx;
    desktop_only(ctx)?;
    // After the sign-in, before the message is read. Only a start and a
    // report have it.
    if let Some(too_old) = req.extensions().get::<client_version::TooOld>().copied() {
        return Ok(too_old.refuse(&st));
    }
    let seat = ctx.seat_key();
    let place = place(what.name(), &st, &seat).await?;
    let body = body_of(req, &st).await.unwrap_or_default();
    let sent = match read(&body, what.fields()) {
        Ok(sent) => sent,
        Err(code) => return Ok(invalid(code)),
    };
    // Why a new run can't begin. One that is there goes on all the same, and
    // its repeated start is answered.
    let too_old = match what {
        What::Start => client_version::check_start(&st, &headers).err(),
        _ => None,
    };
    let begin = what == What::Start && paid && st.blocks_v1 && too_old.is_none();
    let deadline = deadline.as_ref().map(|Extension(d)| d);
    let waited = wait_pool(&st, ctx.pool, PoolNeed::Reachable, &seat, deadline).await?;
    let now_ms = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now_ms)?;
    }
    let clock = || st.now();
    let mut by = Asker {
        ctx,
        paid,
        may_begin: false,
        now_ms,
        clock: &clock,
        start_until_ms: taken_ms.saturating_add(START_LIMIT_MS),
    };
    let said = if what == What::Start {
        let mut found = st.backend.look_for(&by, &sent).await;
        // Only a run that has to begin needs a cell that takes new ones. It
        // can have begun while this waited.
        if begin
            && matches!(found, Ok(None))
            && wait_pool(&st, ctx.pool, PoolNeed::Active, &seat, deadline).await?
        {
            by.now_ms = st.now();
            check_after_wait(&st, &auth, WaitTokenCheck::None, by.now_ms)?;
            found = st.backend.look_for(&by, &sent).await;
        }
        let started = match found {
            Ok(found) => {
                let on = st.blocks_v1;
                st.backend.run_start(&by, &sent, found, begin, on).await
            }
            Err(e) => Err(e),
        };
        // This notices an app that runs away; it is no exact limit. A run
        // that began counts, once, and no repeat or refused start does: an
        // app repeats a start until it hears. One whose answer got lost
        // isn't counted, and starts already on their way can pass the
        // border. The answer goes out all the same; a block holds from the
        // next message on. The limit on requests is another one.
        if matches!(started, Ok(Some(Started { new: true, .. }))) {
            let run_id = text(&sent, "run_id").unwrap_or_default();
            if st.anomaly.record_run(&seat, run_id, by.now_ms).is_err() {
                st.metrics.anomaly_blocked();
            }
        }
        started.map(|s| s.map(|s| s.said))
    } else {
        st.backend.run_message(what, &by, &sent).await.map(Some)
    };
    // Whatever went wrong on the way, it isn't known what the cell did.
    let said = said.map_err(|_| unavailable()).inspect_err(|e| {
        cell_failure(&st, e);
    })?;
    let (status, code) = match said {
        Some(Said::Yes(bytes)) => {
            log_answer(what, &sent, &bytes);
            return Ok(answered(bytes, place));
        }
        Some(Said::Over(bytes, ended)) => {
            tracing::info!(
                what = what.name(),
                run_id = text(&sent, "run_id"),
                ended,
                "run message answered"
            );
            return Ok(answered(bytes, place));
        }
        Some(Said::CantRead) => {
            st.metrics.cell_failure();
            tracing::warn!(
                what = what.name(),
                run_id = text(&sent, "run_id"),
                "elsa cell can't read a run"
            );
            return Ok(cannot_read());
        }
        Some(Said::No(status, code)) => (
            StatusCode::from_u16(status).map_err(|e| CoreError::Internal(e.to_string()))?,
            code,
        ),
        Some(Said::NoSuchPath) => return Err(unavailable().into()),
        None if !paid => (StatusCode::FORBIDDEN, NOT_PAID),
        // A start of the same run may still be on its way through a gateway
        // where it is switched on, so this never lets it begin the old way.
        None if !st.blocks_v1 => return Err(unavailable().into()),
        None => return Err(too_old.unwrap_or_else(|| unavailable().into())),
    };
    if code == NOT_PAID {
        st.metrics.entitlement_denied();
    }
    tracing::info!(
        what = what.name(),
        run_id = text(&sent, "run_id"),
        code,
        "run message refused"
    );
    Ok(refusal(status, code))
}

fn text<'a>(m: &'a Object, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// Run, block, number and result; never the state or the computer.
fn log_answer(what: What, sent: &Object, answer: &[u8]) {
    let Some(a) = Answer::of(answer) else { return };
    // A run ended by a person takes no result, so nobody has checked it.
    let checked = a.ended.as_deref() != Some(CANCELLED);
    let number = sent.get("number").and_then(Value::as_i64);
    tracing::info!(
        what = what.name(),
        run_id = %a.run_id,
        flow = %a.flow,
        version = %a.version,
        block = text(sent, "block"),
        number,
        result = text(sent, "result").filter(|_| checked),
        next_block = a.block.as_deref(),
        next_number = a.number,
        ended = a.ended.as_deref(),
        "run message answered"
    );
}

/// Something a cell keeps can't be read, and nothing is guessed.
fn cannot_read() -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({}))).into_response()
}

/// A list with the fields of the form that failed: `500` if a cell gave one
/// that can't be read, never a shorter or an empty one. What isn't clear is
/// `503`.
pub(crate) fn list_failed(e: CoreError) -> Result<Response, ApiError> {
    match e {
        CoreError::CellUpstream(_) => Ok(cannot_read()),
        e => Err(e.into()),
    }
}

// ---- The list of flows ----------------------------------------------------

/// Whether this app says it knows the form.
pub(crate) fn app_knows(headers: &HeaderMap) -> bool {
    headers
        .get_all(CLIENT_CAPABILITIES_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|name| name.trim() == CAPABILITY)
}

/// A request of today, with the fields of the form only if they are set.
#[derive(Serialize)]
pub(crate) struct WithBlocks<'a, T> {
    #[serde(flatten)]
    pub today: T,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks_v1: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub computer: Option<&'a str>,
}

/// One version of a flow. `available`: a start would take this one now.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewVersion {
    flow: String,
    version: String,
    form_version: String,
    piece: u32,
    title: String,
    delivers_changes: bool,
    #[serde(deserialize_with = "role_names")]
    roles: Vec<Role>,
    available: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Withdrawn {
    flow: String,
    version: String,
}

/// What a cell lists of the form.
pub(crate) struct NewVersions {
    flows: Vec<NewVersion>,
    withdrawn: Vec<Withdrawn>,
}

/// The most versions of the form one list of a cell can name: no more are
/// kept, all flows together. That is checked where they are published.
pub const MAX_LISTED_VERSIONS: usize = 4_096;

/// A list of objects, each read straight into a `T`: as JSON values first,
/// many small ones would take many times their size.
pub(crate) struct Listed<T> {
    entries: Vec<T>,
    /// There are more than [`MAX_LISTED_VERSIONS`]. Then none is kept, and
    /// the others aren't read, only passed over.
    too_many: bool,
}

/// A `T` from an object. By itself a struct is also read from a list of its
/// values.
struct FromObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for FromObject<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Of<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Of<T> {
            type Value = FromObject<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(FromObject)
            }
        }
        d.deserialize_map(Of(PhantomData))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Listed<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Of<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Of<T> {
            type Value = Listed<T>;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a list")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while entries.len() < MAX_LISTED_VERSIONS {
                    let Some(FromObject(entry)) = seq.next_element()? else {
                        return Ok(Listed {
                            entries,
                            too_many: false,
                        });
                    };
                    entries.push(entry);
                }
                let too_many = seq.next_element::<IgnoredAny>()?.is_some();
                if too_many {
                    entries = Vec::new();
                    while seq.next_element::<IgnoredAny>()?.is_some() {}
                }
                Ok(Listed { entries, too_many })
            }
        }
        d.deserialize_seq(Of(PhantomData))
    }
}

/// A field that is there. `null` is no list.
fn there<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// The two lists of the form in a cell's list of flows. Everything else in it
/// is passed over here.
#[derive(Deserialize)]
struct NewLists {
    #[serde(default, deserialize_with = "there")]
    blocks_v1_workflows: Option<Listed<NewVersion>>,
    #[serde(default, deserialize_with = "there")]
    withdrawn_versions: Option<Listed<Withdrawn>>,
}

/// Roles are texts; an enum is also read from `{"developer": null}`.
fn role_names<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Role>, D::Error> {
    let names = Vec::<String>::deserialize(d)?;
    let read = |n: String| serde_json::from_value(Value::String(n));
    let roles: Result<_, _> = names.into_iter().map(read).collect();
    roles.map_err(serde::de::Error::custom)
}

fn wrong() -> CoreError {
    upstream("cell returned an invalid workflow catalog")
}

/// The title a list shows for a flow. A longer one is cut, with "…" at the
/// end, and each control character is a space; if nothing to read is left, it
/// is the flow's name. No title hides the list.
fn shown_title(flow: &str, title: &str) -> String {
    let long = title.chars().nth(MAX_TITLE_CHARS).is_some();
    let most = MAX_TITLE_CHARS - usize::from(long);
    let plain = |c: char| if c.is_control() { ' ' } else { c };
    let mut shown: String = title.chars().take(most).map(plain).collect();
    if shown.trim().is_empty() {
        shown = flow.into();
    } else if long {
        shown.push('…');
    }
    if shown != title {
        tracing::warn!(
            flow,
            fault = "title",
            "a listed flow is shown with another title"
        );
    }
    shown
}

impl NewVersions {
    /// Both lists right, each version named once and not in both, and of a
    /// flow at most the newest one listed available: a start takes no other.
    /// None is if anything of the flow is damaged or it is switched off.
    /// With one fault the whole answer fails: an app must not take a version
    /// for one that is not withdrawn. Only a title is put right instead:
    /// [`shown_title`].
    /// Neither there: a cell from before them, which can't say. More than
    /// [`MAX_LISTED_VERSIONS`] in one: not clear either.
    pub(crate) fn read(body: &[u8]) -> CoreResult<Self> {
        let FromObject(lists) =
            serde_json::from_slice::<FromObject<NewLists>>(body).map_err(|e| {
                // Where, never what: the text of the error can repeat a name.
                tracing::warn!(
                    line = e.line(),
                    column = e.column(),
                    "elsa cell's list of the form did not decode"
                );
                wrong()
            })?;
        let (flows, withdrawn) = match (lists.blocks_v1_workflows, lists.withdrawn_versions) {
            (None, None) => return Err(unavailable()),
            (Some(flows), Some(withdrawn)) => (flows, withdrawn),
            _ => return Err(wrong()),
        };
        if flows.too_many || withdrawn.too_many {
            tracing::warn!("elsa cell listed too many versions");
            return Err(unavailable());
        }
        let (mut flows, withdrawn) = (flows.entries, withdrawn.entries);
        let mut seen = BTreeSet::new();
        let mut newest: BTreeMap<&str, (PlainVersion, bool)> = BTreeMap::new();
        for w in &withdrawn {
            if !(is_flow(&w.flow) && is_version(&w.version) && seen.insert((&w.flow, &w.version))) {
                return Err(wrong());
            }
        }
        for f in &flows {
            let version = PlainVersion::parse(&f.version).ok_or_else(wrong)?;
            let ok = is_flow(&f.flow)
                && seen.insert((&f.flow, &f.version))
                && is_form_version(&f.form_version)
                && f.piece > 0
                && roles_ok(&f.roles);
            if !ok {
                return Err(wrong());
            }
            let best = newest.entry(&f.flow).or_insert((version, f.available));
            if best.0 < version {
                *best = (version, f.available);
            }
        }
        let available = flows.iter().filter(|f| f.available).count();
        if available != newest.values().filter(|n| n.1).count() {
            return Err(wrong());
        }
        for f in &mut flows {
            f.title = shown_title(&f.flow, &f.title);
        }
        Ok(Self { flows, withdrawn })
    }

    /// The list of today with an entry for each of these versions beside it.
    /// Today's entries stay as they are; one of these has no
    /// `workflow_version`, so nobody starts it the old way.
    pub(crate) fn join(self, today: WorkflowCatalogResponse) -> JoinedList {
        // Each field by name, so that a new one can't be forgotten here.
        let WorkflowCatalogResponse {
            protocol_version,
            pack_version,
            workflows,
            start_without_text,
        } = today;
        let of_today = workflows.into_iter().map(|entry| JoinedEntry {
            entry,
            version: None,
        });
        let new = self.flows.into_iter().map(|f| JoinedEntry {
            entry: WorkflowCatalogEntry {
                id: f.flow.clone(),
                title: f.title,
                workflow_version: None,
                tier: WorkflowTier::Full,
                delivers_changes: f.delivers_changes,
                roles: f.roles,
                available: f.available,
                unavailable_reason: (!f.available).then(|| WORKFLOW_UNAVAILABLE_REASON.into()),
            },
            version: Some(JoinedVersion {
                flow: f.flow,
                version: f.version,
                form_version: f.form_version,
                piece: f.piece,
            }),
        });
        // By flow: today's entry first, then the versions as the cell has them.
        let mut workflows: Vec<_> = of_today.chain(new).collect();
        workflows.sort_by(|a, b| a.entry.id.cmp(&b.entry.id));
        JoinedList {
            protocol_version,
            pack_version,
            workflows,
            start_without_text,
            withdrawn_versions: self.withdrawn,
        }
    }
}

/// [`WorkflowCatalogResponse`] with the versions of the form, as it is
/// written to the app.
#[derive(Serialize)]
pub(crate) struct JoinedList {
    protocol_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pack_version: Option<String>,
    workflows: Vec<JoinedEntry>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    start_without_text: bool,
    withdrawn_versions: Vec<Withdrawn>,
}

#[derive(Serialize)]
struct JoinedEntry {
    #[serde(flatten)]
    entry: WorkflowCatalogEntry,
    /// Only an entry of the form.
    #[serde(flatten)]
    version: Option<JoinedVersion>,
}

#[derive(Serialize)]
struct JoinedVersion {
    flow: String,
    version: String,
    form_version: String,
    piece: u32,
}

// ---- The list of open runs ------------------------------------------------

/// Takes the two new fields out of a request for the open runs: the computer
/// and the request of today without them. Both or neither; what is wrong
/// with today's fields stays today's refusal. For an app that doesn't name
/// the form (`knows`) they aren't looked at.
pub(crate) fn split_active(
    body: Bytes,
    knows: bool,
) -> Result<(Bytes, Option<String>), &'static str> {
    let Ok(Node::Object(entries)) = serde_json::from_slice(&body) else {
        return Ok((body, None));
    };
    let new = |k: &str| ["blocks_v1", "computer"].contains(&k);
    let any = entries.iter().any(|(k, _)| new(k));
    let (mut on, mut computer, mut wrong) = (false, None, false);
    for (k, v) in entries.into_iter().filter(|_| knows) {
        match (k.as_str(), v) {
            ("blocks_v1", Node::Bool(true)) if !on => on = true,
            ("computer", Node::Text(s)) if computer.is_none() && is_id(&s) => computer = Some(s),
            ("blocks_v1" | "computer", _) => wrong = true,
            _ => {}
        }
    }
    if wrong || on != computer.is_some() {
        return Err(INVALID);
    }
    // A name of today that is there twice is refused as today.
    if !any || refuse_duplicate_keys(&body).is_err() {
        return Ok((body, computer));
    }
    let mut rest: Object = serde_json::from_slice(&body).map_err(|_| INVALID)?;
    rest.remove("blocks_v1");
    rest.remove("computer");
    Ok((Value::Object(rest).to_string().into(), computer))
}

/// An app asks for the open runs of the form too.
#[derive(Clone, Copy)]
pub(crate) struct NewList<'a> {
    pub computer: &'a str,
    /// Only these are listed, not today's runs: no subscription, or an app
    /// below the minimum version.
    pub alone: bool,
}

/// One open run as a list names it.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OpenRun {
    run_id: String,
    flow: String,
    version: String,
    block: String,
    on_this_computer: bool,
}

/// The open runs of the form at one or more cells.
#[derive(Default)]
pub(crate) struct OpenRuns {
    runs: Vec<(String, Option<OpenRun>)>,
    more: bool,
}

impl OpenRuns {
    /// From a cell's answer, or an error if a run could be missing. One that
    /// can't be read whole keeps its place, with its id alone: the app takes
    /// a run that isn't in the list for one that is over. Neither field there:
    /// a cell from before them, which can't say.
    pub(crate) fn read(body: &[u8]) -> CoreResult<Self> {
        #[derive(Deserialize)]
        struct Wire {
            blocks_v1_runs: Vec<Value>,
            blocks_v1_more: bool,
        }
        let wrong = || upstream("cell did not list the runs of blocks.v1");
        // From an object: a struct is also read from a list of its values.
        let all: Object = serde_json::from_slice(body).map_err(|_| wrong())?;
        if !all.contains_key("blocks_v1_runs") && !all.contains_key("blocks_v1_more") {
            return Err(unavailable());
        }
        let wire: Wire = serde_json::from_value(Value::Object(all)).map_err(|_| wrong())?;
        // Before anything is merged: more than a cell lists, or more to come
        // after nothing, isn't clear.
        let listed = wire.blocks_v1_runs.len();
        if listed > MAX_ACTIVE_RUNS || (wire.blocks_v1_more && listed == 0) {
            return Err(unavailable());
        }
        let runs = wire.blocks_v1_runs.into_iter().map(|v| {
            let id = v.get("run_id").and_then(Value::as_str);
            let id = id.filter(|s| is_id(s)).ok_or_else(wrong)?.to_string();
            let whole = serde_json::from_value::<OpenRun>(v)
                .ok()
                .filter(|r| is_flow(&r.flow) && is_version(&r.version) && is_name(&r.block));
            Ok((id, whole))
        });
        let runs: Vec<(String, Option<OpenRun>)> = runs.collect::<CoreResult<_>>()?;
        // Nor is one run twice.
        let mut seen = BTreeSet::new();
        if !runs.iter().all(|(id, _)| seen.insert(id)) {
            return Err(unavailable());
        }
        Ok(Self {
            runs,
            more: wire.blocks_v1_more,
        })
    }

    /// Cells on one database each name every run: it is listed once, whole
    /// if one of them could read it.
    pub(crate) fn add(&mut self, other: Self) {
        self.more |= other.more;
        for (id, run) in other.runs {
            match self.runs.iter_mut().find(|r| r.0 == id) {
                Some(known) => known.1 = known.1.take().or(run),
                None => self.runs.push((id, run)),
            }
        }
    }

    /// Puts the list into today's answer. `more` stands for both lists.
    pub(crate) fn put_into(mut self, answer: &mut Value) {
        self.more |= self.runs.len() > MAX_ACTIVE_RUNS;
        self.runs.truncate(MAX_ACTIVE_RUNS);
        answer["blocks_v1_runs"] = self
            .runs
            .into_iter()
            .map(|(id, run)| run.map_or_else(|| json!({ "run_id": id }), |r| json!(r)))
            .collect();
        if self.more {
            answer["more"] = true.into();
        }
    }
}
