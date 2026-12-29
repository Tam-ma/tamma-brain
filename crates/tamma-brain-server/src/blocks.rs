//! Runs of `blocks.v1`: `/v1/runs/{start,report,where,end,copy}`, and what
//! the list of flows and the list of open runs say about them.
//!
//! The gateway keeps nothing about such a run. It reads a message strictly,
//! looks the run up at the cells by its id and its owner, and passes on only
//! what a cell says clearly: an answer that has the whole form, or one of the
//! codes the message can get. Anything else is `503`, never a yes or a no,
//! and the app sends the same message again. `500` without a code: a cell
//! can't read what it keeps of a run; then only `end` helps.
//!
//! Only the cell knows a flow's fields, so it checks `inputs` and `state`.
//! What can't be a name or a value of a flow by its form is replaced first:
//! no free text leaves the gateway, and none is logged.

use std::collections::BTreeSet;

use axum::{
    body::Bytes,
    extract::{Extension, FromRequest, Request, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::{json, Map, Value};
use tamma_brain_core::{auth::AuthContext, cells::PoolNeed, limits::Signal, CoreError, CoreResult};
use tamma_brain_protocol::{
    admin::CellInfo, internal::InternalCaller, limits::MAX_ACTIVE_RUNS, refuse_duplicate_keys,
    CellPool, ErrorCode, Role, WorkflowCatalogEntry, WorkflowCatalogResponse, WorkflowTier,
    CLIENT_CAPABILITIES_HEADER, WORKFLOW_UNAVAILABLE_REASON,
};

use crate::{
    backend::{listed_text_ok, unavailable, upstream, ElsaCellBackend},
    client_version::{self, PlainVersion},
    error::ApiError,
    extract::{is_json, RunAuthed},
    routes::{cell_failure, check_after_wait, json_bytes, signal, wait_pool, WaitTokenCheck},
    state::{AppState, WaitDeadline},
};

/// The name in both lists of capabilities.
pub const CAPABILITY: &str = "blocks_v1";

const UNKNOWN_RUN: &str = "unknown_run";
const NOT_PAID: &str = "ENTITLEMENT.TAMMA_AI_REQUIRED";
const INVALID: &str = "invalid_state";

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

    /// The refusals a cell can give to this message.
    fn refusal(self, status: u16, code: &str) -> Option<&'static str> {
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
    }
}

// ---- Reading a message ----------------------------------------------------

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
            if !entries.iter().all(|(k, _)| names.insert(k.as_str())) {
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
    let Ok(Node::Object(entries)) = serde_json::from_slice(body) else {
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

/// The fields of an answer: `run_id`, `flow`, `version`, `number`, `state`
/// and `ended`, or the first five and the ten of an open block.
const ENDED_FIELDS: usize = 6;
const OPEN_FIELDS: usize = 15;

impl Answer {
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
                    Value::Number(n) => n.is_i64(),
                    Value::String(s) => is_name(s) || is_id(s),
                    _ => false,
                }
        });
        // `null` reads as "not there", so the count settles the rest.
        let form_ok = match (&a.ended, &a.block) {
            (Some(end), None) => is_name(end) && count == ENDED_FIELDS,
            (None, Some(block)) => {
                is_name(block)
                    && count == OPEN_FIELDS
                    && a.definition.as_ref()?.get("stage_id")? == block.as_str()
                    && is_form_version(a.form_version.as_ref()?)
                    && a.piece? > 0
                    && a.ends_as_done.as_ref()?.iter().all(|w| is_name(w))
                    && a.at_limit.as_ref()?.iter().all(|w| is_name(w))
                    && [&a.app_parts, &a.parts, &a.settings, &a.texts]
                        .iter()
                        .all(|p| p.is_some())
            }
            _ => false,
        };
        let same = |k: &str, v: &str| sent.get(k).is_some_and(|s| s == v);
        let fits = match what {
            What::Start => same("flow", &a.flow),
            What::Report => {
                let reported = sent.get("number").and_then(Value::as_i64)?;
                same("flow", &a.flow)
                    && same("version", &a.version)
                    && a.number >= reported
                    && (a.ended.is_some() || a.number > reported)
            }
            What::Where | What::End => true,
        };
        (state_ok
            && form_ok
            && fits
            && same("run_id", &a.run_id)
            && is_flow(&a.flow)
            && is_version(&a.version)
            && a.number > 0)
            .then_some(a)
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

/// What a cell said clearly.
enum Said {
    /// The cell's own bytes, checked.
    Yes(Vec<u8>, Box<Answer>),
    /// The answer to `end`: the run is over, with this end.
    Over(Vec<u8>, String),
    No(u16, &'static str),
    /// `500`: what it keeps of a run can't be read. That may be this one, so
    /// nothing is guessed. The app asks again, and can still end the run.
    CantRead,
    /// `404` with no code: a cell from before these messages.
    NoSuchPath,
}

impl Said {
    fn is_unknown(&self) -> bool {
        matches!(self, Said::No(_, UNKNOWN_RUN))
    }
}

#[derive(Serialize)]
struct Hop<'a> {
    caller: InternalCaller,
    #[serde(skip_serializing_if = "Option::is_none")]
    paid: Option<bool>,
    #[serde(flatten)]
    message: &'a Object,
}

/// Who asks, for one request.
struct Asker<'a> {
    ctx: &'a AuthContext,
    paid: bool,
    now_ms: u64,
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
            message,
        };
        let bytes = serde_json::to_vec(&hop).map_err(|e| CoreError::Internal(e.to_string()))?;
        let path = what.cell_path();
        let resp = self
            .send(cell, path, &by.ctx.tenant_id, bytes, by.now_ms, None)
            .await?;
        let status = resp.status().as_u16();
        let body = self.read_body(resp).await?;
        // Who doesn't pay never gets a block, and who pays is never told
        // otherwise.
        let unpaid = what.paid_only() && !by.paid;
        let said = if status == 500 {
            Some(Said::CantRead)
        } else if status == 200 && what == What::End {
            read_over(message, &body).map(|ended| Said::Over(body, ended))
        } else if status == 200 {
            Answer::read(what, message, &body)
                .filter(|_| !unpaid)
                .map(|a| Said::Yes(body, Box::new(a)))
        } else {
            let code = serde_json::from_slice::<Object>(&body).ok().and_then(|b| {
                b.get("error")?
                    .as_str()
                    .and_then(|c| what.refusal(status, c))
            });
            match code {
                Some(NOT_PAID) if !unpaid => None,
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
    /// says which. Nobody knows it only if each of them says so. A cell from
    /// before these messages has no such run if `old_cells_too`; else it
    /// can't say. What a cell can't read may be this run, so that is the
    /// answer if no other cell knows it.
    async fn find(
        &self,
        what: What,
        by: &Asker<'_>,
        message: &Object,
        cells: Vec<CellInfo>,
        old_cells_too: bool,
    ) -> CoreResult<Option<(CellInfo, Said)>> {
        let (mut unclear, mut cant_read) = (false, None);
        for cell in cells {
            match self.ask(&cell, what, by, message).await {
                Ok(said) if said.is_unknown() => {}
                Ok(Said::NoSuchPath) if old_cells_too => {}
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
        let found = self.find(what, by, message, cells, false).await?;
        Ok(found.map_or(Said::No(404, UNKNOWN_RUN), |(_, said)| said))
    }

    /// What a cell says to a start whose id something there names; `None` if
    /// the id is free at every one of them.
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

    /// A start. With `begin` it goes to the tenant's cell, after no other
    /// cell knew the run; without, only to a cell that has the run already.
    /// `None`: there is no such run, and none was begun.
    async fn run_start(
        &self,
        by: &Asker<'_>,
        message: &Object,
        begin: bool,
        old_cells_too: bool,
    ) -> CoreResult<Option<Said>> {
        let mut cells = self.cells_of(by.ctx.pool);
        let own = match begin {
            true => {
                let own = self.cells.assign_tenant(by.ctx.pool, &by.ctx.tenant_id)?;
                cells.retain(|c| c.cell_id != own.cell_id);
                Some(own)
            }
            false if cells.is_empty() => return Err(unavailable()),
            false => None,
        };
        let look: Object = message
            .iter()
            .filter(|(k, _)| *k == "run_id")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let found = self
            .find(What::Where, by, &look, cells.clone(), old_cells_too)
            .await?;
        // To `where` an id is unknown too if it is somebody else's, or if
        // nobody can tell whose. Only what a cell says to a start tells them
        // from a free one, so each is asked as for somebody who doesn't pay:
        // that never begins a run. Switched off, no start goes out.
        if found.is_none() && !old_cells_too {
            if let Some(said) = self.named(by, message, cells).await? {
                return Ok(Some(said));
            }
        }
        if matches!(found, Some((_, Said::CantRead))) {
            return Ok(Some(Said::CantRead));
        }
        let Some(cell) = found.map(|(cell, _)| cell).or(own) else {
            return Ok(None);
        };
        match self.ask(&cell, What::Start, by, message).await? {
            Said::NoSuchPath => Err(unavailable()),
            said => Ok(Some(said)),
        }
    }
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

type Deadline = Option<Extension<WaitDeadline>>;

pub(crate) async fn start(
    State(st): State<AppState>,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Start, st, auth, deadline, headers, req).await
}

pub(crate) async fn report(
    State(st): State<AppState>,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Report, st, auth, deadline, headers, req).await
}

pub(crate) async fn where_is(
    State(st): State<AppState>,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::Where, st, auth, deadline, headers, req).await
}

pub(crate) async fn end(
    State(st): State<AppState>,
    auth: RunAuthed,
    deadline: Deadline,
    headers: HeaderMap,
    req: Request,
) -> Result<Response, ApiError> {
    message(What::End, st, auth, deadline, headers, req).await
}

/// A copy of a flow for the computer: a later piece. No cell is asked.
pub(crate) async fn copy(
    State(st): State<AppState>,
    auth: RunAuthed,
    req: Request,
) -> Result<Response, ApiError> {
    desktop_only(&auth.auth.ctx)?;
    let body = body_of(req, &st).await.unwrap_or_default();
    Ok(match read(&body, &[("flow", Kind::Flow)]) {
        Ok(_) => refusal(StatusCode::CONFLICT, "not_built_yet"),
        Err(code) => invalid(code),
    })
}

async fn message(
    what: What,
    st: AppState,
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
    let need = if begin {
        PoolNeed::Active
    } else {
        PoolNeed::Reachable
    };
    let seat = ctx.seat_key();
    let deadline = deadline.as_ref().map(|Extension(d)| d);
    let waited = wait_pool(&st, ctx.pool, need, &seat, deadline).await?;
    let now_ms = st.now();
    if waited {
        check_after_wait(&st, &auth, WaitTokenCheck::None, now_ms)?;
    }
    let by = Asker { ctx, paid, now_ms };
    let said = if what == What::Start {
        if begin {
            signal(&st, &seat, Signal::RunStarted, now_ms)?;
        }
        st.backend.run_start(&by, &sent, begin, !st.blocks_v1).await
    } else {
        st.backend.run_message(what, &by, &sent).await.map(Some)
    };
    // Whatever went wrong on the way, it isn't known what the cell did.
    let said = said.map_err(|_| unavailable()).inspect_err(|e| {
        cell_failure(&st, e);
    })?;
    let (status, code) = match said {
        Some(Said::Yes(bytes, answer)) => {
            log_answer(what, &sent, &answer);
            return Ok(json_bytes(bytes.into(), false));
        }
        Some(Said::Over(bytes, ended)) => {
            tracing::info!(
                what = what.name(),
                run_id = text(&sent, "run_id"),
                ended,
                "run message answered"
            );
            return Ok(json_bytes(bytes.into(), false));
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
        None if !st.blocks_v1 => (StatusCode::NOT_FOUND, "no_block_version"),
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
fn log_answer(what: What, sent: &Object, a: &Answer) {
    // A run ended by a person takes no result, so nobody has checked it.
    let checked = a.ended.as_deref() != Some("cancelled");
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
/// that can't be read, never a shorter or an empty one. No answer stays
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

impl NewVersions {
    /// Both lists right, each version named once and not in both, or both
    /// not there (`None`: a cell from before them).
    /// With one fault the whole answer fails: an app must not take a version
    /// for one that is not withdrawn.
    pub(crate) fn read(flows: Option<Value>, gone: Option<Value>) -> CoreResult<Option<Self>> {
        if flows.is_none() && gone.is_none() {
            return Ok(None);
        }
        let wrong = || upstream("cell returned an invalid workflow catalog");
        let list = |v: Option<Value>| v.filter(Value::is_array).ok_or_else(wrong);
        let flows: Vec<NewVersion> = serde_json::from_value(list(flows)?).map_err(|_| wrong())?;
        let withdrawn: Vec<Withdrawn> = serde_json::from_value(list(gone)?).map_err(|_| wrong())?;
        let mut seen: BTreeSet<_> = withdrawn.iter().map(|w| (&w.flow, &w.version)).collect();
        let ok = flows.iter().all(|f| {
            is_flow(&f.flow)
                && seen.insert((&f.flow, &f.version))
                && is_version(&f.version)
                && is_form_version(&f.form_version)
                && f.piece > 0
                && listed_text_ok(&f.title, &f.roles)
        }) && withdrawn
            .iter()
            .all(|w| is_flow(&w.flow) && is_version(&w.version));
        if !ok {
            return Err(wrong());
        }
        Ok(Some(Self { flows, withdrawn }))
    }

    /// The list of today with an entry for each of these versions beside it.
    /// Today's entries stay as they are; one of these has no
    /// `workflow_version`, so nobody starts it the old way.
    pub(crate) fn join(self, today: &WorkflowCatalogResponse) -> CoreResult<Value> {
        let failed = |e: serde_json::Error| CoreError::Internal(e.to_string());
        let mut out = serde_json::to_value(today).map_err(failed)?;
        let mut listed = Vec::with_capacity(today.workflows.len() + self.flows.len());
        for w in &today.workflows {
            listed.push((w.id.clone(), serde_json::to_value(w).map_err(failed)?));
        }
        for f in self.flows {
            let entry = WorkflowCatalogEntry {
                id: f.flow.clone(),
                title: f.title,
                workflow_version: None,
                tier: WorkflowTier::Full,
                delivers_changes: f.delivers_changes,
                roles: f.roles,
                available: f.available,
                unavailable_reason: (!f.available).then(|| WORKFLOW_UNAVAILABLE_REASON.into()),
            };
            let mut entry = serde_json::to_value(entry).map_err(failed)?;
            entry["flow"] = json!(f.flow);
            entry["version"] = json!(f.version);
            entry["form_version"] = json!(f.form_version);
            entry["piece"] = json!(f.piece);
            listed.push((f.flow, entry));
        }
        // By flow: today's entry first, then the versions as the cell has them.
        listed.sort_by(|a, b| a.0.cmp(&b.0));
        out["workflows"] = listed.into_iter().map(|(_, entry)| entry).collect();
        out["withdrawn_versions"] = serde_json::to_value(&self.withdrawn).map_err(failed)?;
        Ok(out)
    }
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
    /// a run that isn't in the list for one that is over.
    pub(crate) fn read(body: &[u8]) -> CoreResult<Self> {
        #[derive(Deserialize)]
        struct Wire {
            blocks_v1_runs: Vec<Value>,
            blocks_v1_more: bool,
        }
        let wrong = || upstream("cell did not list the runs of blocks.v1");
        let wire: Wire = serde_json::from_slice(body).map_err(|_| wrong())?;
        let runs = wire.blocks_v1_runs.into_iter().map(|v| {
            let id = v.get("run_id").and_then(Value::as_str);
            let id = id.filter(|s| is_id(s)).ok_or_else(wrong)?.to_string();
            let whole = serde_json::from_value::<OpenRun>(v)
                .ok()
                .filter(|r| is_flow(&r.flow) && is_version(&r.version) && is_name(&r.block));
            Ok((id, whole))
        });
        Ok(Self {
            runs: runs.collect::<CoreResult<_>>()?,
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
