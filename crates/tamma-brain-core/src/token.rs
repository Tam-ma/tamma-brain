//! Stateless run cursor: an XChaCha20-Poly1305 sealed, compact binary token.
//!
//! The token is *encrypted*, not just signed, so clients cannot inspect stage
//! indices, retry/loop counters or which pack version they are running. Any
//! replica holding the key set can open it in microseconds — no sticky
//! sessions, no database round-trip.
//!
//! Wire format: `v1.` + base64url( kid:u8 || nonce:24 || ciphertext+tag ).
//! The AAD binds the format version and key id so ciphertexts cannot be
//! transplanted between key generations.

use tamma_brain_protocol::{CellPool, HumanWaitKind};

use chacha20poly1305::{
    aead::{Aead, AeadCore, KeyInit, OsRng, Payload},
    Key, XChaCha20Poly1305, XNonce,
};
use uuid::Uuid;

use crate::{
    util::{b64d, b64e},
    CoreError, CoreResult,
};

const PREFIX: &str = "v1.";
const AAD_DOMAIN: &[u8] = b"tamma-brain:run-token:v1";
/// v2 appends `pool`, `cell_id` and the Elsa cell cursor; v3 appends the pack
/// engine's pending human wait and decision ledger; v4 appends a full `u32`
/// `total_steps` counter when `total_steps > u16::MAX`. v1, v2 and v3 tokens
/// still decode so a rolling deploy does not strand in-flight runs.
///
/// v5 appends a `u8` client-capability flag (`optional_max_turns`) after v4's
/// `total_steps`. v1–v4 tokens decode with `optional_max_turns = false`:
/// runs from older Desktop clients, which gateways refuse to move on (they
/// can still be read and cancelled).
///
/// Tokens are sealed as v5 whenever the client declared `optional_max_turns`
/// (any run, normal or not), as v4 when `total_steps > u16::MAX`, and as v3
/// when the v3 section is non-empty (a pack v2 run with a pending wait or
/// recorded decisions). Everything else is sealed as v2.
///
/// Gateways from before v5 reject v5 tokens, so deploy order matters: every
/// gateway pod must run this version before any Desktop client sends the
/// `optional_max_turns` capability.
const PLAINTEXT_VERSION_V5: u8 = 5;
/// v5 plus `ran_stages` (u64). Sealed only for a run whose workflow reads a
/// stage that comes later in it, so other runs stay readable by v5 gateways.
const PLAINTEXT_VERSION_V6: u8 = 6;
/// v5 plus, in order: `ran_stages` (u64) when the v5 flags byte has
/// [`V5_FLAG_TRACKS_RAN`], and the Elsa instance id of each pending child
/// (`u8` count, equal to the pending children's, then the ids). Sealed only
/// only for an Elsa parent waiting for children whose instances it knows
/// (each child's run id derived from it, or kept from the token before), so
/// a child keeps the run id it was given whatever key later derives ids.
/// Every other token is sealed exactly as before v7. Gateways from before
/// v7 refuse it; no Full flow runs children until every replica reads v7,
/// so a rolling deploy never meets one on an old pod.
const PLAINTEXT_VERSION_V7: u8 = 7;
/// Trailing flags byte in v5 plaintext: bit 0 = `optional_max_turns`, bit 1 = `protocol_v3`.
const V5_FLAG_OPTIONAL_MAX_TURNS: u8 = 0x01;
const V5_FLAG_PROTOCOL_V3: u8 = 0x02;
/// v7 only: `ran_stages` follows (v6 always carries it).
const V5_FLAG_TRACKS_RAN: u8 = 0x04;
/// Bits 3-6 of the v5 flags byte: [`RunClaims::sealed_capabilities`], bit
/// `i` for [`tamma_brain_protocol::SEALED_STEP_CAPABILITIES`]`[i]`. Gateways
/// from before them read the byte by its own bits and ignore these, so no
/// version is needed; a token that keeps none is the same bytes as before.
const V5_SEALED_SHIFT: u32 = 3;
const V5_SEALED_MASK: u8 = 0b0111_1000;
/// Bit 7 of the v5 flags byte: [`RunClaims::continued_at_ms`] (u64) is the
/// last thing in the token. Only a run that went on under a new token has
/// it, so every other token is the same bytes as before. A gateway from
/// before it refuses such a token until it is updated.
const V5_FLAG_CONTINUED: u8 = 0x80;
/// v5 plus, in order: `ran_stages` (u64) when [`V5_FLAG_TRACKS_RAN`] is set,
/// `continued_at_ms` (u64) when [`V5_FLAG_CONTINUED`] is set, and a 1-byte
/// bitmask of [`RunClaims::step_accepts_checks_absent`]. Sealed only on Lite
/// steps that announce `accepts_checks_absent`, so every other token stays
/// byte-for-byte identical to v2–v7 and older tokens decode with an empty list.
const PLAINTEXT_VERSION_V8: u8 = 8;
/// v5 plus, in order: `ran_stages` (u64) when [`V5_FLAG_TRACKS_RAN`] is set,
/// pending child instances/spawns (`u8` count, may be 0), `continued_at_ms`
/// (u64) when [`V5_FLAG_CONTINUED`] is set, `step_accepts_checks_absent` (`u8`
/// bitmask, may be 0), and a 16-byte `root_run_id` trailer when `depth >= 2`.
const PLAINTEXT_VERSION_V9: u8 = 9;
const ABSENT_MASK_BUILD: u8 = 0x01;
const ABSENT_MASK_LINT: u8 = 0x02;
const ABSENT_MASK_TYPECHECK: u8 = 0x04;
const ABSENT_MASK_ALL: u8 = ABSENT_MASK_BUILD | ABSENT_MASK_LINT | ABSENT_MASK_TYPECHECK;
const PLAINTEXT_VERSION_V4: u8 = 4;
const PLAINTEXT_VERSION: u8 = 3;
const PLAINTEXT_VERSION_V2: u8 = 2;
const PLAINTEXT_VERSION_V1: u8 = 1;
const NONCE_LEN: usize = 24;
/// Upper bound on accepted token length (pre-decode) to bound work per request.
pub const MAX_TOKEN_CHARS: usize = 16 * 1024;

/// Terminal runs accept no further `next-step` calls.
pub const FLAG_TERMINAL: u8 = 0b0000_0001;
/// Terminal outcome markers (exactly one is set together with `FLAG_TERMINAL`).
pub const FLAG_COMPLETED: u8 = 0b0000_0010;
pub const FLAG_ESCALATED: u8 = 0b0000_0100;
pub const FLAG_HALTED: u8 = 0b0000_1000;
/// Non-terminal pause waiting for human input via `POST /v1/workflows/respond`.
pub const FLAG_AWAITING_HUMAN: u8 = 0b0001_0000;
/// Protocol v2 negotiated at run start (enables `await_human`, v2 delivery
/// stages, `not_delivered`, and `wait_expired`).
pub const FLAG_PROTOCOL_V2: u8 = 0b0010_0000;
/// Set with `FLAG_COMPLETED` when the run finished with every delivery option
/// denied (`RunOutcome::NotDelivered`).
pub const FLAG_NOT_DELIVERED: u8 = 0b0100_0000;
/// Set with `FLAG_HALTED` when a human wait or suspension expired.
pub const FLAG_WAIT_EXPIRED: u8 = 0b1000_0000;
/// Non-terminal only (`FLAG_TERMINAL` unset): the run opted into
/// `approval_changes` (inherited by children). Shares bit 6 with
/// terminal-only `FLAG_NOT_DELIVERED`.
pub const FLAG_APPROVAL_CHANGES: u8 = 0b0100_0000;
/// Non-terminal only (`FLAG_TERMINAL` unset): the current step carries
/// `rework` metadata and may report `changed` on a work stage. Shares bit 7
/// with terminal-only `FLAG_WAIT_EXPIRED`.
pub const FLAG_REWORK_STEP: u8 = 0b1000_0000;
/// Maximum children a single fan-out may spawn.
pub const MAX_PENDING_CHILDREN: usize = 8;
/// Maximum human decisions retained in the compact run token.
pub const MAX_TOKEN_USER_ENTRIES: usize = 8;
/// Maximum options a sealed pending wait may carry.
pub const MAX_PENDING_WAIT_OPTIONS: usize = 8;

/// Sealed metadata of the active human wait. Pack engine: `Some` iff
/// `FLAG_AWAITING_HUMAN` is set. Elsa cell runs: see [`PendingWait::of_cell`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingWait {
    pub wait_id: String,
    pub kind: HumanWaitKind,
    pub reason_code: String,
    /// Delivery action awaiting approval (`kind == ActionApproval`).
    pub action_key: Option<String>,
    pub wait_expires_at_ms: u64,
    /// Allowed option ids.
    pub options: Vec<String>,
}

impl PendingWait {
    /// What an Elsa cell run keeps of a wait whose answers the gateway itself
    /// limits to the person: its id and why it was raised, so the gateway
    /// knows at the answer what was asked. No other wait is kept.
    /// The rest lives on the cell's bookmark and stays empty here. A gateway
    /// from before this reads the token and may carry the wait along to a
    /// later step, so it counts only for the wait with this id.
    pub fn of_cell(wait_id: String, kind: HumanWaitKind, reason_code: String) -> Self {
        Self {
            wait_id,
            kind,
            reason_code,
            action_key: None,
            wait_expires_at_ms: 0,
            options: Vec::new(),
        }
    }
}

/// Issue context carried (encrypted) in the token so any replica can compile
/// follow-up briefs without storage.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompactIssue {
    pub title: String,
    pub summary: String,
    pub labels: Vec<String>,
    pub language: Option<String>,
}

/// Opaque Elsa cell state for a run served by the `elsa_cells` backend.
/// Sealed inside the run token so clients never see Elsa internals.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CellCursor {
    pub elsa_instance_id: String,
    pub bookmark_token: String,
    /// Stage the client must report against next.
    pub stage_id: String,
}

/// Everything the brain needs to resume a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunClaims {
    pub run_id: Uuid,
    pub tenant_id: String,
    pub seat_id: String,
    pub device_id: String,
    pub workflow_id: String,
    pub workflow_version: String,
    pub pack_version: String,
    pub stage_idx: u16,
    pub step_seq: u32,
    pub retry_count: u8,
    pub loop_count: u8,
    pub total_steps: u32,
    pub flags: u8,
    pub prev_receipt_hash: [u8; 32],
    /// Parent run for sub-workflow children.
    pub parent_run_id: Option<Uuid>,
    /// Root run id for nested children (`depth >= 2`), so every run in a tree
    /// maps to its root without extra lookups. `None` for depth 0 and 1.
    pub root_run_id: Option<Uuid>,
    /// 0 for root runs; bounded by `MAX_WORKFLOW_DEPTH`.
    pub depth: u8,
    /// Children awaiting fan-in at the current (fan-out) stage.
    pub pending_children: Vec<Uuid>,
    /// Elsa cell runs: the `elsa_instance_id` of each of
    /// [`RunClaims::pending_children`], in the same order. Empty in tokens
    /// from before v7, whose children are named by run id only.
    pub pending_child_instances: Vec<String>,
    /// Elsa cell runs: [`crate::store::bookmark_tag`] of the bookmark each
    /// of [`RunClaims::pending_children`] was spawned at, in the same order
    /// (all zeros when the gateway never saw one). A re-ask mints a child's
    /// first token only while the cell still reports that bookmark. Present
    /// exactly when `pending_child_instances` is.
    pub pending_child_spawns: Vec<[u8; 16]>,
    pub run_started_ms: u64,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
    pub issue: CompactIssue,
    /// Pool the run was started in (pin-on-start). Resuming from another
    /// surface fails with `CELL.POOL_MISMATCH`.
    pub pool: CellPool,
    /// Elsa cell the run is pinned to (`None` for the pack engine). Children
    /// inherit it, so a whole run tree stays on one cell.
    pub cell_id: Option<String>,
    /// Elsa instance cursor (`None` for the pack engine).
    pub cell: Option<CellCursor>,
    /// The active human wait. Elsa cell runs keep only what
    /// [`PendingWait::of_cell`] says, and `None` at any other wait and in
    /// their tokens from before that.
    pub pending_wait: Option<PendingWait>,
    /// Pack engine: bounded ledger of human decisions, echoed into later briefs.
    pub user_decisions: Vec<String>,
    /// True when the client declared [`tamma_brain_protocol::CAPABILITY_OPTIONAL_MAX_TURNS`]
    /// at run start (or inherited from a parent run). `false` for older clients
    /// and v1–v4 tokens: such a run gets `426 PROTOCOL.UPDATE_REQUIRED` on
    /// next-step and respond.
    pub optional_max_turns: bool,
    /// True when protocol v3 was negotiated at run start (inherited by children).
    /// `FLAG_PROTOCOL_V2` is also set on v3 runs so all v2+ features stay active.
    pub protocol_v3: bool,
    /// Stages (bit = index) issued at least once in this run, kept only for
    /// stages that an earlier stage reads (`reads_stages`): a later stage is
    /// named to the client only once the run has looped back from it.
    pub ran_stages: u64,
    /// True when the run keeps `ran_stages` (its workflow reads a stage that
    /// comes later): v6 tokens. A run whose token predates it has no history,
    /// so it names every declared stage, as before.
    pub tracks_ran: bool,
    /// The gated capabilities the start declared and the run keeps: bit `i`
    /// for [`tamma_brain_protocol::SEALED_STEP_CAPABILITIES`]`[i]`. Children
    /// inherit them. 0 in every token from before them, and for a run whose
    /// start declared none: such a run is moved on by any client, as before.
    pub sealed_capabilities: u8,
    /// When the run last went on under a new token
    /// ([`crate::store::RunHead::since_ms`]); `0` when it never did. A token
    /// with an earlier one than the run's is of a computer that lost it. Not
    /// `issued_at_ms`: a gateway's clock may be set back.
    pub continued_at_ms: u64,
    /// Lite: absent-check names announced on the current issued step. Empty on
    /// non-verify steps, waits, terminal tokens, Elsa cell runs, and older
    /// tokens sealed before this field existed.
    pub step_accepts_checks_absent: Vec<tamma_brain_protocol::AbsentCheck>,
}

fn absent_checks_to_mask(checks: &[tamma_brain_protocol::AbsentCheck]) -> u8 {
    use tamma_brain_protocol::AbsentCheck;
    let mut mask = 0u8;
    for check in checks {
        mask |= match check {
            AbsentCheck::Build => ABSENT_MASK_BUILD,
            AbsentCheck::Lint => ABSENT_MASK_LINT,
            AbsentCheck::Typecheck => ABSENT_MASK_TYPECHECK,
        };
    }
    mask
}

fn absent_checks_from_mask(mask: u8) -> Vec<tamma_brain_protocol::AbsentCheck> {
    use tamma_brain_protocol::AbsentCheck;
    let mut out = Vec::new();
    if mask & ABSENT_MASK_BUILD != 0 {
        out.push(AbsentCheck::Build);
    }
    if mask & ABSENT_MASK_LINT != 0 {
        out.push(AbsentCheck::Lint);
    }
    if mask & ABSENT_MASK_TYPECHECK != 0 {
        out.push(AbsentCheck::Typecheck);
    }
    out
}

/// The [`RunClaims::sealed_capabilities`] of a start that declared these.
pub fn seal_capabilities(declared: Option<&[String]>) -> u8 {
    let declared = declared.unwrap_or_default();
    tamma_brain_protocol::SEALED_STEP_CAPABILITIES
        .iter()
        .enumerate()
        .filter(|(_, c)| declared.iter().any(|d| d == *c))
        .fold(0, |bits, (i, _)| bits | (1 << i))
}

impl RunClaims {
    /// The first capability the run keeps that `declared` lacks.
    pub fn sealed_capability_lacking(&self, declared: &[String]) -> Option<&'static str> {
        tamma_brain_protocol::SEALED_STEP_CAPABILITIES
            .iter()
            .enumerate()
            .find(|(i, c)| {
                self.sealed_capabilities & (1u8 << *i) != 0 && !declared.iter().any(|d| d == *c)
            })
            .map(|(_, c)| *c)
    }

    pub fn is_terminal(&self) -> bool {
        self.flags & FLAG_TERMINAL != 0
    }

    pub fn is_awaiting_human(&self) -> bool {
        self.flags & FLAG_AWAITING_HUMAN != 0
    }

    pub fn is_v2(&self) -> bool {
        self.flags & FLAG_PROTOCOL_V2 != 0
    }

    pub fn is_v3(&self) -> bool {
        self.protocol_v3
    }

    /// The root run id for this run (self for roots, `parent_run_id` for
    /// depth-1 children, or the explicit `root_run_id` for deeper children).
    pub fn root_run_id(&self) -> Uuid {
        self.root_run_id
            .or(self.parent_run_id)
            .unwrap_or(self.run_id)
    }

    /// Returns the root run id when unambiguous, or `Err(CoreError::UnknownInstance)`
    /// for a nested (depth >= 2) token that lacks an explicit `root_run_id`.
    pub fn require_known_root(&self) -> CoreResult<Uuid> {
        if self.depth >= 2 && self.root_run_id.is_none() {
            return Err(CoreError::UnknownInstance);
        }
        Ok(self.root_run_id())
    }

    /// True when this non-terminal run opted into `approval_changes`.
    pub fn has_approval_changes(&self) -> bool {
        !self.is_terminal() && self.flags & FLAG_APPROVAL_CHANGES != 0
    }

    /// True when this non-terminal step carries `rework` metadata.
    pub fn is_rework_step(&self) -> bool {
        !self.is_terminal() && !self.is_awaiting_human() && self.flags & FLAG_REWORK_STEP != 0
    }

    pub fn protocol_version(&self) -> &'static str {
        if self.is_v3() {
            tamma_brain_protocol::PROTOCOL_VERSION_V3
        } else if self.is_v2() {
            tamma_brain_protocol::PROTOCOL_VERSION_V2
        } else {
            tamma_brain_protocol::PROTOCOL_VERSION
        }
    }

    pub fn run_id_string(&self) -> String {
        self.run_id.to_string()
    }

    /// No children pending any more (fan-in, or a new stage).
    pub fn clear_pending_children(&mut self) {
        self.pending_children.clear();
        self.pending_child_instances.clear();
        self.pending_child_spawns.clear();
    }
}

struct TokenKey {
    kid: u8,
    cipher: XChaCha20Poly1305,
}

/// Seals and opens run tokens. Supports key rotation: tokens are sealed with
/// the active key and opened with whichever configured key matches `kid`.
pub struct TokenCodec {
    active: u8,
    keys: Vec<TokenKey>,
}

impl std::fmt::Debug for TokenCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenCodec")
            .field("active_kid", &self.active)
            .field("key_count", &self.keys.len())
            .finish_non_exhaustive()
    }
}

impl TokenCodec {
    /// Build from `(kid, 32-byte key material)` pairs.
    pub fn new(material: Vec<(u8, Vec<u8>)>, active_kid: u8) -> CoreResult<Self> {
        let mut keys = Vec::with_capacity(material.len());
        for (kid, bytes) in material {
            if bytes.len() != 32 {
                return Err(CoreError::Internal("token key must be 32 bytes".into()));
            }
            if keys.iter().any(|k: &TokenKey| k.kid == kid) {
                return Err(CoreError::Internal("duplicate token key id".into()));
            }
            keys.push(TokenKey {
                kid,
                cipher: XChaCha20Poly1305::new(Key::from_slice(&bytes)),
            });
        }
        if !keys.iter().any(|k| k.kid == active_kid) {
            return Err(CoreError::Internal(
                "active token key id not configured".into(),
            ));
        }
        Ok(Self {
            active: active_kid,
            keys,
        })
    }

    /// Random single-key codec (development and tests).
    pub fn generate(kid: u8) -> Self {
        let generated = XChaCha20Poly1305::generate_key(&mut OsRng);
        Self {
            active: kid,
            keys: vec![TokenKey {
                kid,
                cipher: XChaCha20Poly1305::new(&generated),
            }],
        }
    }

    fn aad(kid: u8) -> Vec<u8> {
        let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + 1);
        aad.extend_from_slice(AAD_DOMAIN);
        aad.push(kid);
        aad
    }

    pub fn seal(&self, claims: &RunClaims) -> CoreResult<String> {
        let k = self
            .keys
            .iter()
            .find(|k| k.kid == self.active)
            .ok_or_else(|| CoreError::Internal("active key missing".into()))?;
        let plaintext = encode_claims(claims);
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let aad = Self::aad(k.kid);
        let ct = k
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| CoreError::Internal("seal failed".into()))?;
        let mut raw = Vec::with_capacity(1 + NONCE_LEN + ct.len());
        raw.push(k.kid);
        raw.extend_from_slice(nonce.as_slice());
        raw.extend_from_slice(&ct);
        let mut out = String::with_capacity(PREFIX.len() + raw.len() * 4 / 3 + 4);
        out.push_str(PREFIX);
        out.push_str(&b64e(&raw));
        Ok(out)
    }

    /// Decrypt, authenticate and check expiry (`expires_at_ms == 0` means no
    /// expiry deadline). Any tampering yields [`CoreError::InvalidRunToken`]
    /// without detail.
    pub fn open(&self, sealed: &str, now_ms: u64) -> CoreResult<RunClaims> {
        let claims = self.open_unchecked_expiry(sealed)?;
        if claims.expires_at_ms != 0 && now_ms >= claims.expires_at_ms {
            return Err(CoreError::RunTokenExpired);
        }
        Ok(claims)
    }

    /// Decrypt and authenticate without checking `expires_at_ms`. Callers MUST
    /// enforce their own deadline (e.g. `run_ttl_ms` for late `resume_state`
    /// expiry so the parked workflow instance can be terminated cleanly).
    pub fn open_unchecked_expiry(&self, sealed: &str) -> CoreResult<RunClaims> {
        if sealed.len() > MAX_TOKEN_CHARS {
            return Err(CoreError::InvalidRunToken);
        }
        let body = sealed
            .strip_prefix(PREFIX)
            .ok_or(CoreError::InvalidRunToken)?;
        let raw = b64d(body).ok_or(CoreError::InvalidRunToken)?;
        if raw.len() < 1 + NONCE_LEN + 16 {
            return Err(CoreError::InvalidRunToken);
        }
        let kid = raw[0];
        let k = self
            .keys
            .iter()
            .find(|k| k.kid == kid)
            .ok_or(CoreError::InvalidRunToken)?;
        let nonce = XNonce::from_slice(&raw[1..1 + NONCE_LEN]);
        let aad = Self::aad(kid);
        let pt = k
            .cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &raw[1 + NONCE_LEN..],
                    aad: &aad,
                },
            )
            .map_err(|_| CoreError::InvalidRunToken)?;
        decode_claims(&pt).ok_or(CoreError::InvalidRunToken)
    }
}

// ---------------------------------------------------------------------------
// Compact binary encoding (length-prefixed, versioned).
// ---------------------------------------------------------------------------

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        let len = b.len().min(u16::MAX as usize);
        self.u16(len as u16);
        self.0.extend_from_slice(&b[..len]);
    }
    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (h, t) = self.0.split_at(n);
        self.0 = t;
        Some(h)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_le_bytes)
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }
    fn string(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?.to_vec()).ok()
    }
}

fn encode_claims(c: &RunClaims) -> Vec<u8> {
    let mut w = W(Vec::with_capacity(256 + c.issue.summary.len()));
    w.u8(PLAINTEXT_VERSION);
    w.0.extend_from_slice(c.run_id.as_bytes());
    w.str(&c.tenant_id);
    w.str(&c.seat_id);
    w.str(&c.device_id);
    w.str(&c.workflow_id);
    w.str(&c.workflow_version);
    w.str(&c.pack_version);
    w.u16(c.stage_idx);
    w.u32(c.step_seq);
    w.u8(c.retry_count);
    w.u8(c.loop_count);
    w.u16(c.total_steps.min(u16::MAX as u32) as u16);
    w.u8(c.flags);
    w.0.extend_from_slice(&c.prev_receipt_hash);
    match &c.parent_run_id {
        Some(p) => {
            w.u8(1);
            w.0.extend_from_slice(p.as_bytes());
        }
        None => w.u8(0),
    }
    w.u8(c.depth);
    let n = c.pending_children.len().min(MAX_PENDING_CHILDREN);
    w.u8(n as u8);
    for id in &c.pending_children[..n] {
        w.0.extend_from_slice(id.as_bytes());
    }
    w.u64(c.run_started_ms);
    w.u64(c.issued_at_ms);
    w.u64(c.expires_at_ms);
    w.str(&c.issue.title);
    w.str(&c.issue.summary);
    w.u8(c.issue.labels.len().min(u8::MAX as usize) as u8);
    for l in c.issue.labels.iter().take(u8::MAX as usize) {
        w.str(l);
    }
    match &c.issue.language {
        Some(l) => {
            w.u8(1);
            w.str(l);
        }
        None => w.u8(0),
    }
    // v2 extension.
    w.u8(match c.pool {
        CellPool::Desktop => 0,
        CellPool::Saas => 1,
    });
    match &c.cell_id {
        Some(id) => {
            w.u8(1);
            w.str(id);
        }
        None => w.u8(0),
    }
    match &c.cell {
        Some(cur) => {
            w.u8(1);
            w.str(&cur.elsa_instance_id);
            w.str(&cur.bookmark_token);
            w.str(&cur.stage_id);
        }
        None => w.u8(0),
    }
    // v3/v4/v5 extensions, only when there is something to carry.
    let needs_v4 = c.total_steps > u16::MAX as u32;
    // Only a full, matching list: anything else would pair a child with
    // another child's instance.
    let needs_v9 = c.root_run_id.is_some();
    let needs_v7 = !c.pending_child_instances.is_empty()
        && c.pending_child_instances.len() == c.pending_children.len()
        && c.pending_child_spawns.len() == c.pending_children.len()
        && c.pending_children.len() <= MAX_PENDING_CHILDREN;
    let accepts_mask = if needs_v7 {
        0
    } else {
        absent_checks_to_mask(&c.step_accepts_checks_absent)
    };
    let needs_v8 = accepts_mask != 0 && !needs_v9;
    let needs_v6 = c.tracks_ran && !needs_v7 && !needs_v8 && !needs_v9;
    let sealed = (c.sealed_capabilities << V5_SEALED_SHIFT) & V5_SEALED_MASK;
    let needs_v5 = c.optional_max_turns
        || c.protocol_v3
        || sealed != 0
        || needs_v6
        || needs_v7
        || needs_v8
        || needs_v9
        || c.continued_at_ms != 0;
    if !needs_v4 && !needs_v5 && c.pending_wait.is_none() && c.user_decisions.is_empty() {
        w.0[0] = PLAINTEXT_VERSION_V2;
        return w.0;
    }
    match &c.pending_wait {
        Some(pw) => {
            w.u8(1);
            w.str(&pw.wait_id);
            w.u8(match pw.kind {
                HumanWaitKind::Question => 0,
                HumanWaitKind::PlanDecision => 1,
                HumanWaitKind::ActionApproval => 2,
                HumanWaitKind::Escalation => 3,
            });
            w.str(&pw.reason_code);
            match &pw.action_key {
                Some(k) => {
                    w.u8(1);
                    w.str(k);
                }
                None => w.u8(0),
            }
            w.u64(pw.wait_expires_at_ms);
            let n = pw.options.len().min(MAX_PENDING_WAIT_OPTIONS);
            w.u8(n as u8);
            for o in pw.options.iter().take(n) {
                w.str(o);
            }
        }
        None => w.u8(0),
    }
    let n = c.user_decisions.len().min(MAX_TOKEN_USER_ENTRIES);
    w.u8(n as u8);
    for d in c.user_decisions.iter().take(n) {
        w.str(d);
    }
    if needs_v4 || needs_v5 {
        w.0[0] = if needs_v9 {
            PLAINTEXT_VERSION_V9
        } else if needs_v8 {
            PLAINTEXT_VERSION_V8
        } else if needs_v7 {
            PLAINTEXT_VERSION_V7
        } else if needs_v6 {
            PLAINTEXT_VERSION_V6
        } else if needs_v5 {
            PLAINTEXT_VERSION_V5
        } else {
            PLAINTEXT_VERSION_V4
        };
        w.u32(c.total_steps);
        if needs_v5 {
            let mut v5 = sealed;
            if c.continued_at_ms != 0 {
                v5 |= V5_FLAG_CONTINUED;
            }
            if c.optional_max_turns {
                v5 |= V5_FLAG_OPTIONAL_MAX_TURNS;
            }
            if c.protocol_v3 {
                v5 |= V5_FLAG_PROTOCOL_V3;
            }
            if (needs_v7 || needs_v8 || needs_v9) && c.tracks_ran {
                v5 |= V5_FLAG_TRACKS_RAN;
            }
            w.u8(v5);
        }
        if needs_v6 || ((needs_v7 || needs_v8 || needs_v9) && c.tracks_ran) {
            w.u64(c.ran_stages);
        }
        if needs_v7 || needs_v9 {
            let n = if needs_v7 {
                c.pending_child_instances.len()
            } else {
                0
            };
            w.u8(n as u8);
            for i in c.pending_child_instances.iter().take(n) {
                w.str(i);
            }
            for t in c.pending_child_spawns.iter().take(n) {
                w.0.extend_from_slice(t);
            }
        }
        if c.continued_at_ms != 0 {
            w.u64(c.continued_at_ms);
        }
        if needs_v8 || needs_v9 {
            w.u8(accepts_mask);
        }
        if let Some(root) = c.root_run_id {
            w.0.extend_from_slice(root.as_bytes());
        }
    }
    w.0
}

fn decode_claims(b: &[u8]) -> Option<RunClaims> {
    let mut r = R(b);
    let version = r.u8()?;
    if !matches!(
        version,
        PLAINTEXT_VERSION_V9
            | PLAINTEXT_VERSION_V8
            | PLAINTEXT_VERSION_V7
            | PLAINTEXT_VERSION_V6
            | PLAINTEXT_VERSION_V5
            | PLAINTEXT_VERSION_V4
            | PLAINTEXT_VERSION
            | PLAINTEXT_VERSION_V2
            | PLAINTEXT_VERSION_V1
    ) {
        return None;
    }
    let run_id = Uuid::from_slice(r.take(16)?).ok()?;
    let tenant_id = r.string()?;
    let seat_id = r.string()?;
    let device_id = r.string()?;
    let workflow_id = r.string()?;
    let workflow_version = r.string()?;
    let pack_version = r.string()?;
    let stage_idx = r.u16()?;
    let step_seq = r.u32()?;
    let retry_count = r.u8()?;
    let loop_count = r.u8()?;
    let mut total_steps = u32::from(r.u16()?);
    let flags = r.u8()?;
    let prev_receipt_hash: [u8; 32] = r.take(32)?.try_into().ok()?;
    let parent_run_id = match r.u8()? {
        0 => None,
        1 => Some(Uuid::from_slice(r.take(16)?).ok()?),
        _ => return None,
    };
    let depth = r.u8()?;
    let n = r.u8()? as usize;
    if n > MAX_PENDING_CHILDREN {
        return None;
    }
    let mut pending_children = Vec::with_capacity(n);
    for _ in 0..n {
        pending_children.push(Uuid::from_slice(r.take(16)?).ok()?);
    }
    let run_started_ms = r.u64()?;
    let issued_at_ms = r.u64()?;
    let expires_at_ms = r.u64()?;
    let title = r.string()?;
    let summary = r.string()?;
    let n = r.u8()? as usize;
    let mut labels = Vec::with_capacity(n);
    for _ in 0..n {
        labels.push(r.string()?);
    }
    let language = match r.u8()? {
        0 => None,
        1 => Some(r.string()?),
        _ => return None,
    };
    let (pool, cell_id, cell) = if version == PLAINTEXT_VERSION_V1 {
        (CellPool::Desktop, None, None)
    } else {
        let pool = match r.u8()? {
            0 => CellPool::Desktop,
            1 => CellPool::Saas,
            _ => return None,
        };
        let cell_id = match r.u8()? {
            0 => None,
            1 => Some(r.string()?),
            _ => return None,
        };
        let cell = match r.u8()? {
            0 => None,
            1 => Some(CellCursor {
                elsa_instance_id: r.string()?,
                bookmark_token: r.string()?,
                stage_id: r.string()?,
            }),
            _ => return None,
        };
        (pool, cell_id, cell)
    };
    let (pending_wait, user_decisions) = if version < PLAINTEXT_VERSION {
        (None, Vec::new())
    } else {
        let pw = match r.u8()? {
            0 => None,
            1 => {
                let wait_id = r.string()?;
                let kind = match r.u8()? {
                    0 => HumanWaitKind::Question,
                    1 => HumanWaitKind::PlanDecision,
                    2 => HumanWaitKind::ActionApproval,
                    3 => HumanWaitKind::Escalation,
                    _ => return None,
                };
                let reason_code = r.string()?;
                let action_key = match r.u8()? {
                    0 => None,
                    1 => Some(r.string()?),
                    _ => return None,
                };
                let wait_expires_at_ms = r.u64()?;
                let n = r.u8()? as usize;
                if n > MAX_PENDING_WAIT_OPTIONS {
                    return None;
                }
                let mut options = Vec::with_capacity(n);
                for _ in 0..n {
                    options.push(r.string()?);
                }
                Some(PendingWait {
                    wait_id,
                    kind,
                    reason_code,
                    action_key,
                    wait_expires_at_ms,
                    options,
                })
            }
            _ => return None,
        };
        let n = r.u8()? as usize;
        if n > MAX_TOKEN_USER_ENTRIES {
            return None;
        }
        let mut decisions = Vec::with_capacity(n);
        for _ in 0..n {
            decisions.push(r.string()?);
        }
        (pw, decisions)
    };
    let mut optional_max_turns = false;
    let mut protocol_v3 = false;
    let mut sealed_capabilities = 0;
    let mut tracks_ran = version == PLAINTEXT_VERSION_V6;
    let mut continued = false;
    if version >= PLAINTEXT_VERSION_V4 {
        total_steps = r.u32()?;
    }
    if version >= PLAINTEXT_VERSION_V5 {
        let v5 = r.u8()?;
        optional_max_turns = v5 & V5_FLAG_OPTIONAL_MAX_TURNS != 0;
        protocol_v3 = v5 & V5_FLAG_PROTOCOL_V3 != 0;
        sealed_capabilities = (v5 & V5_SEALED_MASK) >> V5_SEALED_SHIFT;
        continued = v5 & V5_FLAG_CONTINUED != 0;
        if version >= PLAINTEXT_VERSION_V7 {
            tracks_ran = v5 & V5_FLAG_TRACKS_RAN != 0;
        }
    }
    let mut ran_stages = 0;
    if tracks_ran {
        ran_stages = r.u64()?;
    }
    let mut pending_child_instances = Vec::new();
    let mut pending_child_spawns = Vec::new();
    if version == PLAINTEXT_VERSION_V7 || version == PLAINTEXT_VERSION_V9 {
        let n = r.u8()? as usize;
        if (version == PLAINTEXT_VERSION_V7 && n == 0) || (n > 0 && n != pending_children.len()) {
            return None;
        }
        for _ in 0..n {
            pending_child_instances.push(r.string()?);
        }
        for _ in 0..n {
            pending_child_spawns.push(r.take(16)?.try_into().ok()?);
        }
    }
    let mut continued_at_ms = 0;
    if continued {
        continued_at_ms = r.u64()?;
    }
    let step_accepts_checks_absent = if version >= PLAINTEXT_VERSION_V8 {
        let mask = r.u8()?;
        if (version == PLAINTEXT_VERSION_V8 && mask == 0) || (mask & !ABSENT_MASK_ALL) != 0 {
            return None;
        }
        absent_checks_from_mask(mask)
    } else {
        Vec::new()
    };
    let root_run_id = if version >= PLAINTEXT_VERSION_V9 {
        Some(Uuid::from_slice(r.take(16)?).ok()?)
    } else {
        None
    };
    if !r.0.is_empty() {
        return None;
    }
    Some(RunClaims {
        run_id,
        tenant_id,
        seat_id,
        device_id,
        workflow_id,
        workflow_version,
        pack_version,
        stage_idx,
        step_seq,
        retry_count,
        loop_count,
        total_steps,
        flags,
        prev_receipt_hash,
        parent_run_id,
        root_run_id,
        depth,
        pending_children,
        pending_child_instances,
        pending_child_spawns,
        run_started_ms,
        issued_at_ms,
        expires_at_ms,
        issue: CompactIssue {
            title,
            summary,
            labels,
            language,
        },
        pool,
        cell_id,
        cell,
        pending_wait,
        user_decisions,
        optional_max_turns,
        protocol_v3,
        ran_stages,
        tracks_ran,
        sealed_capabilities,
        continued_at_ms,
        step_accepts_checks_absent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claims(now: u64) -> RunClaims {
        RunClaims {
            run_id: Uuid::new_v4(),
            tenant_id: "t1".into(),
            seat_id: "s1".into(),
            device_id: "d1".into(),
            workflow_id: "sample-main".into(),
            workflow_version: "1.0.0".into(),
            pack_version: "sample@1.0.0".into(),
            stage_idx: 2,
            step_seq: 3,
            retry_count: 1,
            loop_count: 0,
            total_steps: 3,
            flags: 0,
            prev_receipt_hash: crate::util::sha256(&[b"genesis"]),
            parent_run_id: Some(Uuid::new_v4()),
            root_run_id: None,
            depth: 1,
            pending_children: vec![Uuid::new_v4(), Uuid::new_v4()],
            pending_child_instances: Vec::new(),
            pending_child_spawns: Vec::new(),
            run_started_ms: now,
            issued_at_ms: now,
            expires_at_ms: now + 60_000,
            issue: CompactIssue {
                title: "Fix login".into(),
                summary: "Users cannot log in".into(),
                labels: vec!["bug".into()],
                language: Some("rust".into()),
            },
            pool: CellPool::Saas,
            cell_id: Some("saas-cell-1".into()),
            cell: Some(CellCursor {
                elsa_instance_id: "elsa-instance-abc".into(),
                bookmark_token: "bookmark-xyz".into(),
                stage_id: "plan".into(),
            }),
            pending_wait: Some(PendingWait {
                wait_id: "wait_abc".into(),
                kind: HumanWaitKind::ActionApproval,
                reason_code: "action_needs_approval".into(),
                action_key: Some("push".into()),
                wait_expires_at_ms: now + 30_000,
                options: vec!["approve".into(), "deny".into(), "abort".into()],
            }),
            user_decisions: vec!["push:approve".into()],
            optional_max_turns: false,
            protocol_v3: false,
            ran_stages: 0,
            tracks_ran: false,
            sealed_capabilities: 0,
            continued_at_ms: 0,
            step_accepts_checks_absent: Vec::new(),
        }
    }

    #[test]
    fn roundtrip() {
        let codec = TokenCodec::generate(1);
        let c = claims(1_000);
        let sealed = codec.seal(&c).expect("seal");
        let opened = codec.open(&sealed, 2_000).expect("open");
        assert!(opened == c);
    }

    #[test]
    fn v1_and_v2_plaintext_decode_with_defaults() {
        let mut c = claims(1_000);
        c.pool = CellPool::Desktop;
        c.cell_id = None;
        c.cell = None;
        c.pending_wait = None;
        c.user_decisions.clear();
        // Nothing in the v3 section: sealed as v2, readable by older gateways.
        let v2 = encode_claims(&c);
        assert_eq!(v2[0], PLAINTEXT_VERSION_V2);
        assert!(decode_claims(&v2) == Some(c.clone()));
        // Strip the three v2 extension bytes (pool, no cell_id, no cursor).
        let mut v1 = v2[..v2.len() - 3].to_vec();
        v1[0] = PLAINTEXT_VERSION_V1;
        assert!(decode_claims(&v1) == Some(c.clone()));
        // A v2 body labelled v1 (trailing bytes) is rejected.
        let mut bad = v2;
        bad[0] = PLAINTEXT_VERSION_V1;
        assert!(decode_claims(&bad).is_none());
    }

    /// A cell run at a wait keeps the wait's id and reason. The bytes are
    /// ones a gateway from before reads too, and at their largest they
    /// leave the token far below its bound.
    #[test]
    fn a_cell_run_keeps_its_waits_reason() {
        let mut c = claims(1_000);
        c.user_decisions.clear();
        c.optional_max_turns = true;
        c.pending_wait = None;
        let without = encode_claims(&c);
        assert_eq!(without[0], PLAINTEXT_VERSION_V5);
        assert_eq!(
            decode_claims(&without).expect("decode").pending_wait,
            None,
            "a token without the field"
        );
        let id = |ch: &str| ch.repeat(tamma_brain_protocol::limits::MAX_ID_CHARS);
        c.pending_wait = Some(PendingWait::of_cell(
            id("w"),
            HumanWaitKind::Escalation,
            id("r"),
        ));
        let with = encode_claims(&c);
        assert_eq!(with[0], PLAINTEXT_VERSION_V5);
        assert_eq!(decode_claims(&with), Some(c.clone()));
        let more = with.len() - without.len();
        assert!(more <= 2 * id("w").len() + 16, "{more} bytes more");
        let codec = TokenCodec::generate(1);
        let sealed = codec.seal(&c).expect("seal");
        assert!(sealed.len() < MAX_TOKEN_CHARS / 8, "{}", sealed.len());
    }

    #[test]
    fn v3_is_used_only_when_the_v3_section_is_needed() {
        let mut c = claims(1_000);
        c.pending_wait = None;
        c.user_decisions = vec!["push:approve".into()];
        let b = encode_claims(&c);
        assert_eq!(b[0], PLAINTEXT_VERSION);
        assert!(decode_claims(&b) == Some(c.clone()));
        c.user_decisions.clear();
        c.pending_wait = Some(PendingWait {
            wait_id: "wait_1".into(),
            kind: HumanWaitKind::ActionApproval,
            reason_code: "action_needs_approval".into(),
            action_key: Some("push".into()),
            wait_expires_at_ms: 9_000,
            options: vec!["approve".into(), "deny".into(), "abort".into()],
        });
        let b = encode_claims(&c);
        assert_eq!(b[0], PLAINTEXT_VERSION);
        assert!(decode_claims(&b) == Some(c));
    }

    #[test]
    fn v4_round_trips_total_steps_past_u16_max_and_keeps_v2_v3_otherwise() {
        let mut c = claims(1_000);
        c.pending_wait = None;
        c.user_decisions.clear();
        c.total_steps = u32::from(u16::MAX);
        let b_max_u16 = encode_claims(&c);
        assert_eq!(b_max_u16[0], PLAINTEXT_VERSION_V2);
        assert_eq!(decode_claims(&b_max_u16), Some(c.clone()));

        c.total_steps = 70_123;
        let b_v4 = encode_claims(&c);
        assert_eq!(b_v4[0], PLAINTEXT_VERSION_V4);
        assert_eq!(decode_claims(&b_v4), Some(c.clone()));

        let codec = TokenCodec::generate(1);
        let sealed = codec.seal(&c).expect("seal v4");
        let opened = codec.open(&sealed, 2_000).expect("open v4");
        assert_eq!(opened.total_steps, 70_123);
    }

    #[test]
    fn v6_only_for_runs_that_keep_ran_stages() {
        let mut c = claims(1_000);
        c.tracks_ran = true;
        c.ran_stages = (1 << 3) | (1 << 63);
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V6);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        c.ran_stages = 0;
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V6);
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c.clone()));
        c.tracks_ran = false;
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION);
        c.optional_max_turns = true;
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V5);
    }

    /// A parent waiting for Elsa children keeps which instance each child
    /// id names (v7). Older tokens decode without the map.
    #[test]
    fn v7_keeps_the_instance_of_each_pending_child() {
        let mut c = claims(1_000);
        c.pending_child_instances = vec!["elsa-child-a".into(), "elsa-child-b".into()];
        c.pending_child_spawns = vec![[0xa1; 16], [0xb2; 16]];
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V7);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        // With ran_stages and the other v5 flags too.
        c.tracks_ran = true;
        c.ran_stages = 1 << 5;
        c.optional_max_turns = true;
        c.protocol_v3 = true;
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V7);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        // A count that does not match the children is refused.
        let mut bad = bytes.clone();
        // The count, two ids of 2 + 12 bytes each, then two tags.
        let n_at = bad.len() - 2 * (2 + 12) - 2 * 16 - 1;
        assert_eq!(bad[n_at], 2);
        bad[n_at] = 1;
        assert!(decode_claims(&bad).is_none());
        // Cut short in the tags: refused.
        assert!(decode_claims(&bytes[..bytes.len() - 1]).is_none());
        // Tags that do not match the children: never sealed as v7.
        let mut short = c.clone();
        short.pending_child_spawns.pop();
        let back = decode_claims(&encode_claims(&short)).expect("decode");
        assert!(back.pending_child_instances.is_empty() && back.pending_child_spawns.is_empty());
        // No map: not v7, and an old token decodes with an empty map.
        c.pending_child_instances.clear();
        c.pending_child_spawns.clear();
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V6);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        // A map that does not match the children is never sealed.
        c.pending_child_instances = vec!["only-one".into()];
        let back = decode_claims(&encode_claims(&c)).expect("decode");
        assert!(back.pending_child_instances.is_empty());
        let mut cleared = c.clone();
        cleared.clear_pending_children();
        assert!(cleared.pending_children.is_empty() && cleared.pending_child_instances.is_empty());
        assert!(cleared.pending_child_spawns.is_empty());
    }

    /// v7 is sealed only for a parent whose pending children it can name by
    /// instance. Any other token, with or without children, is sealed as
    /// before v7, byte for byte, so replicas from before v7 still read it
    /// during a rolling deploy.
    #[test]
    fn only_a_parent_with_mapped_children_is_sealed_as_v7() {
        let mut c = claims(1_000);
        c.pending_wait = None;
        c.user_decisions.clear();
        // No children at all, with each older extension in turn.
        c.pending_children.clear();
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V2);
        c.protocol_v3 = true;
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V5);
        c.tracks_ran = true;
        c.ran_stages = 3;
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V6);
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c.clone()));
        // Children named by run id only (a pack run, or a token from before
        // v7): as before too.
        let mut legacy = claims(1_000);
        legacy.pending_wait = None;
        legacy.user_decisions.clear();
        assert_eq!(legacy.pending_children.len(), 2);
        assert!(legacy.pending_child_instances.is_empty());
        assert_eq!(encode_claims(&legacy)[0], PLAINTEXT_VERSION_V2);
        legacy.tracks_ran = true;
        assert_eq!(encode_claims(&legacy)[0], PLAINTEXT_VERSION_V6);
        // Only a full map makes it v7.
        legacy.pending_child_instances = vec!["elsa-a".into(), "elsa-b".into()];
        assert_eq!(encode_claims(&legacy)[0], PLAINTEXT_VERSION_V6);
        legacy.pending_child_spawns = vec![[1; 16], [2; 16]];
        assert_eq!(encode_claims(&legacy)[0], PLAINTEXT_VERSION_V7);
    }

    #[test]
    fn elsa_internals_are_not_visible_in_token() {
        let codec = TokenCodec::generate(1);
        let sealed = codec.seal(&claims(1_000)).expect("seal");
        for needle in ["elsa-instance", "bookmark", "saas-cell"] {
            assert!(!sealed.contains(needle));
        }
    }

    #[test]
    fn ciphertext_is_opaque_and_randomised() {
        let codec = TokenCodec::generate(1);
        let c = claims(1_000);
        let a = codec.seal(&c).expect("seal");
        let b = codec.seal(&c).expect("seal");
        assert!(a != b, "nonce must randomise output");
        // Whole plaintext values: a 3-letter needle turns up in random
        // base64 about once in 500 tokens.
        for needle in ["sample-main", "Fix login", "Users cannot log in"] {
            assert!(!a.contains(needle), "{needle}");
        }
    }

    #[test]
    fn tamper_is_rejected() {
        let codec = TokenCodec::generate(1);
        let sealed = codec.seal(&claims(1_000)).expect("seal");
        let mut raw = b64d(&sealed[3..]).expect("b64");
        for i in [0usize, 5, raw.len() / 2, raw.len() - 1] {
            let mut t = raw.clone();
            t[i] ^= 0x01;
            let forged = format!("v1.{}", b64e(&t));
            assert!(codec.open(&forged, 2_000).is_err());
        }
        raw.truncate(raw.len() - 1);
        assert!(codec.open(&format!("v1.{}", b64e(&raw)), 2_000).is_err());
        assert!(codec.open("v2.abc", 2_000).is_err());
        assert!(codec.open(&"v1.".repeat(4000), 2_000).is_err());
    }

    #[test]
    fn expiry_is_enforced() {
        let codec = TokenCodec::generate(1);
        let sealed = codec.seal(&claims(1_000)).expect("seal");
        assert!(codec.open(&sealed, 61_000) == Err(CoreError::RunTokenExpired));
    }

    #[test]
    fn foreign_key_cannot_open() {
        let a = TokenCodec::generate(1);
        let b = TokenCodec::generate(1);
        let sealed = a.seal(&claims(1_000)).expect("seal");
        assert!(b.open(&sealed, 2_000) == Err(CoreError::InvalidRunToken));
    }

    #[test]
    fn key_rotation_opens_old_kid() {
        let old_material = rand::random::<[u8; 32]>().to_vec();
        let new_material = rand::random::<[u8; 32]>().to_vec();
        let old = TokenCodec::new(vec![(1, old_material.clone())], 1).expect("codec");
        let rotated =
            TokenCodec::new(vec![(1, old_material), (2, new_material)], 2).expect("codec");
        let c = claims(1_000);
        let sealed_old = old.seal(&c).expect("seal");
        assert!(rotated.open(&sealed_old, 2_000).is_ok());
        let sealed_new = rotated.seal(&c).expect("seal");
        assert!(old.open(&sealed_new, 2_000).is_err());
    }

    /// The claims of [`TODAYS_GATEWAY_TOKEN`], fixed so their bytes are.
    fn fixed_claims() -> RunClaims {
        let mut c = claims(1_000);
        c.run_id = Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
        c.parent_run_id = None;
        c.depth = 0;
        c.pending_children.clear();
        c.pending_wait = None;
        c.user_decisions.clear();
        c.optional_max_turns = true;
        c
    }

    /// [`fixed_claims`]'s plaintext (base64url) as origin/main's
    /// `encode_claims` writes it (19102b7, before sealed capabilities): a v5 token of a current
    /// client's run.
    const TODAYS_GATEWAY_TOKEN: &str =
        "BQEjRWeJq83vASNFZ4mrze8CAHQxAgBzMQIAZDELAHNhbXBsZS1tYWluBQAxLjAuMAwAc2FtcGxlQDEuMC4wAgADAAAAAQADAACu661KeW_MLhXcTGBhtF7Zs3Pyat_HmMp9LYzFgYJxjgAAAOgDAAAAAAAA6AMAAAAAAABI7gAAAAAAAAkARml4IGxvZ2luEwBVc2VycyBjYW5ub3QgbG9nIGluAQMAYnVnAQQAcnVzdAEBCwBzYWFzLWNlbGwtMQERAGVsc2EtaW5zdGFuY2UtYWJjDABib29rbWFyay14eXoEAHBsYW4AAAMAAAAB";

    /// A token from today's gateway reads as a run that keeps no
    /// capability, and a run that keeps none is written as the same bytes:
    /// nothing changes for runs, or gateways, that know nothing of them.
    #[test]
    fn a_token_from_before_sealed_capabilities_keeps_none() {
        let golden = crate::util::b64d(TODAYS_GATEWAY_TOKEN).expect("base64url");
        let c = decode_claims(&golden).expect("decodes");
        assert_eq!(c.sealed_capabilities, 0);
        assert_eq!(c, fixed_claims());
        assert_eq!(encode_claims(&c), golden);
        assert_eq!(c.sealed_capability_lacking(&[]), None);
    }

    /// The gated capabilities a start declared ride in bits 3-6 of the v5
    /// flags byte, in [`tamma_brain_protocol::SEALED_STEP_CAPABILITIES`]
    /// order, without a new version; every other byte is as it was.
    #[test]
    fn sealed_capabilities_ride_in_the_v5_flags_byte() {
        let all: Vec<String> = [
            "optional_max_turns",
            "read_only_steps",
            "pr_delivery",
            "preview_teardown",
            "local_flows",
            "sample_future_capability",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(seal_capabilities(Some(all.as_slice())), 0b1111);
        assert_eq!(seal_capabilities(None), 0);
        assert_eq!(
            seal_capabilities(Some(
                ["pr_delivery".to_string(), "READ_ONLY_STEPS".to_string()].as_slice()
            )),
            0b0010
        );
        let base = fixed_claims();
        let before = encode_claims(&base);
        for (i, cap) in tamma_brain_protocol::SEALED_STEP_CAPABILITIES
            .iter()
            .enumerate()
        {
            let mut c = base.clone();
            c.sealed_capabilities = 1 << i;
            let bytes = encode_claims(&c);
            assert_eq!(bytes[0], PLAINTEXT_VERSION_V5);
            assert_eq!(bytes.len(), before.len());
            let at = bytes.len() - 1;
            assert_eq!(bytes[at], before[at] | (0x08 << i), "{cap}");
            assert_eq!(bytes[..at], before[..at]);
            assert_eq!(decode_claims(&bytes), Some(c.clone()));
            assert_eq!(c.sealed_capability_lacking(&[]), Some(*cap));
            assert_eq!(c.sealed_capability_lacking(&[cap.to_string()]), None);
        }
        // A run of a client without `optional_max_turns` keeps them too.
        let mut c = base.clone();
        c.optional_max_turns = false;
        c.sealed_capabilities = 0b1001;
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V5);
        assert_eq!(decode_claims(&bytes), Some(c));
    }

    /// A run that went on under a new token says when, at the end and
    /// without a new version, whatever else its token carries. The token of
    /// any other run is the same bytes as before.
    #[test]
    fn the_time_a_run_went_on_is_the_last_thing_in_its_token() {
        let before = encode_claims(&fixed_claims());
        let mut c = fixed_claims();
        c.continued_at_ms = 0x0102_0304_0506_0708;
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V5);
        let at = before.len() - 1;
        assert_eq!(bytes[..at], before[..at]);
        assert_eq!(bytes[at], before[at] | V5_FLAG_CONTINUED);
        assert_eq!(bytes[at + 1..], c.continued_at_ms.to_le_bytes());
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        assert_eq!(decode_claims(&bytes[..bytes.len() - 1]), None);

        // Without `optional_max_turns`, with stages kept, and with children.
        c.optional_max_turns = false;
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c.clone()));
        c.tracks_ran = true;
        c.ran_stages = 5;
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c.clone()));
        c.pending_children = vec![Uuid::from_u128(7)];
        c.pending_child_instances = vec!["inst".into()];
        c.pending_child_spawns = vec![[3; 16]];
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c));
    }

    /// Sealed capabilities are as tamper-proof as the rest of the claims:
    /// a token whose bits were changed, or one sealed with another key, is
    /// refused.
    #[test]
    fn sealed_capabilities_cannot_be_changed_without_the_key() {
        let codec = TokenCodec::generate(1);
        let mut c = fixed_claims();
        c.sealed_capabilities = 0b0001;
        let token = codec.seal(&c).expect("seal");
        assert_eq!(codec.open(&token, 2_000).expect("open"), c);
        // Every character of the sealed part but the last (whose low bits
        // may be unused), changed.
        let body_at = token.rfind('.').expect("dot") + 1;
        for i in body_at..token.len() - 1 {
            let mut b = token.clone().into_bytes();
            b[i] = if b[i] == b'A' { b'B' } else { b'A' };
            let t = String::from_utf8(b).expect("ascii");
            assert!(codec.open(&t, 2_000).is_err(), "{i}");
        }
        // Another key's token claiming every capability, or none.
        let other = TokenCodec::generate(1);
        for bits in [0, 0b1111] {
            c.sealed_capabilities = bits;
            let forged = other.seal(&c).expect("seal");
            assert_eq!(codec.open(&forged, 2_000), Err(CoreError::InvalidRunToken));
        }
    }

    #[test]
    fn v8_keeps_step_accepts_checks_absent_only_when_non_empty() {
        use tamma_brain_protocol::AbsentCheck;
        let mut c = fixed_claims();
        c.step_accepts_checks_absent = vec![AbsentCheck::Lint];
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V8);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));

        c.tracks_ran = true;
        c.ran_stages = 1 << 2;
        c.continued_at_ms = 5_000;
        c.step_accepts_checks_absent = vec![AbsentCheck::Build, AbsentCheck::Lint];
        let bytes_all = encode_claims(&c);
        assert_eq!(bytes_all[0], PLAINTEXT_VERSION_V8);
        assert_eq!(decode_claims(&bytes_all), Some(c.clone()));

        // Invalid bitmask bytes are rejected.
        let mut bad_zero = bytes_all.clone();
        *bad_zero.last_mut().expect("mask") = 0;
        assert!(decode_claims(&bad_zero).is_none());
        let mut bad_extra = bytes_all;
        *bad_extra.last_mut().expect("mask") = 0x08;
        assert!(decode_claims(&bad_extra).is_none());

        // Empty list stays on v6 (not v8).
        c.step_accepts_checks_absent.clear();
        assert_eq!(encode_claims(&c)[0], PLAINTEXT_VERSION_V6);
        assert_eq!(decode_claims(&encode_claims(&c)), Some(c));
    }

    #[test]
    fn v9_round_trips_root_run_id_with_and_without_v7_v8_fields() {
        use tamma_brain_protocol::AbsentCheck;
        let codec = TokenCodec::generate(0);
        let root = Uuid::new_v4();
        let parent = Uuid::new_v4();

        // 1. Minimal v9 (root_run_id only, no step_accepts_checks_absent, no pending children).
        let mut c = fixed_claims();
        c.parent_run_id = Some(parent);
        c.root_run_id = Some(root);
        c.depth = 2;
        let bytes = encode_claims(&c);
        assert_eq!(bytes[0], PLAINTEXT_VERSION_V9);
        assert_eq!(decode_claims(&bytes), Some(c.clone()));
        let sealed = codec.seal(&c).expect("seal");
        assert_eq!(codec.open(&sealed, 2_000).expect("open"), c);

        // 2. v9 combined with step_accepts_checks_absent, tracks_ran, continued_at_ms.
        c.tracks_ran = true;
        c.ran_stages = 0b101;
        c.continued_at_ms = 9_999;
        c.step_accepts_checks_absent = vec![AbsentCheck::Typecheck];
        let bytes_full = encode_claims(&c);
        assert_eq!(bytes_full[0], PLAINTEXT_VERSION_V9);
        assert_eq!(decode_claims(&bytes_full), Some(c.clone()));

        // 3. v9 with pending children (v7 fields + root_run_id).
        c.step_accepts_checks_absent.clear();
        let child = Uuid::new_v4();
        c.pending_children = vec![child];
        c.pending_child_instances = vec!["elsa-child-1".into()];
        c.pending_child_spawns = vec![[0x42u8; 16]];
        let bytes_children = encode_claims(&c);
        assert_eq!(bytes_children[0], PLAINTEXT_VERSION_V9);
        assert_eq!(decode_claims(&bytes_children), Some(c.clone()));

        // 4. Truncated v9 trailer is rejected.
        let truncated = &bytes[..bytes.len() - 1];
        assert!(decode_claims(truncated).is_none());
    }
}
