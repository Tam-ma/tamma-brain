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

use hmac::{Hmac, Mac};
use sha2::Sha256;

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
/// for an Elsa parent waiting for children, so a child keeps the run id it
/// was given whatever key later derives new ones. Gateways from before v7
/// refuse it: every pod must run v7 before it seals one.
const PLAINTEXT_VERSION_V7: u8 = 7;
/// Trailing flags byte in v5 plaintext: bit 0 = `optional_max_turns`, bit 1 = `protocol_v3`.
const V5_FLAG_OPTIONAL_MAX_TURNS: u8 = 0x01;
const V5_FLAG_PROTOCOL_V3: u8 = 0x02;
/// v7 only: `ran_stages` follows (v6 always carries it).
const V5_FLAG_TRACKS_RAN: u8 = 0x04;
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
/// Maximum children a single fan-out may spawn.
pub const MAX_PENDING_CHILDREN: usize = 8;
/// Maximum human decisions retained in the compact run token.
pub const MAX_TOKEN_USER_ENTRIES: usize = 8;
/// Maximum options a sealed pending wait may carry.
pub const MAX_PENDING_WAIT_OPTIONS: usize = 8;

/// Pack engine: sealed metadata of the active human wait (`Some` iff
/// `FLAG_AWAITING_HUMAN` is set on a pack run).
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
    /// 0 for root runs; bounded by `MAX_WORKFLOW_DEPTH`.
    pub depth: u8,
    /// Children awaiting fan-in at the current (fan-out) stage.
    pub pending_children: Vec<Uuid>,
    /// Elsa cell runs: the `elsa_instance_id` of each of
    /// [`RunClaims::pending_children`], in the same order. Empty in tokens
    /// from before v7, whose children are named by run id only.
    pub pending_child_instances: Vec<String>,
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
    /// Pack engine: active human wait (never set for Elsa cell runs, whose
    /// waits live on the cell's bookmark).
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
}

impl RunClaims {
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
    }
}

type HmacSha256 = Hmac<Sha256>;

/// Label of the child-run-id key: its own purpose, derived from the token
/// key, never the token key itself.
const CHILD_RUN_ID_KEY_LABEL: &[u8] = b"tamma-brain:child-run-id-key:v1";
/// Domain prefix of every child run id input.
const CHILD_RUN_ID_DOMAIN: &str = "tamma-brain-child-run:v1\n";

/// The child-run-id key: HMAC-SHA256 of a fixed label under the token key.
fn child_run_id_key(token_key: &[u8]) -> [u8; 32] {
    let mut mac =
        <HmacSha256 as Mac>::new_from_slice(token_key).expect("HMAC takes any key length");
    mac.update(CHILD_RUN_ID_KEY_LABEL);
    mac.finalize().into_bytes().into()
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
    /// Derives child run ids ([`TokenCodec::child_run_id`]). From the active
    /// key's material by its own label; never logged.
    child_ids: [u8; 32],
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
        let mut child_ids = None;
        for (kid, bytes) in material {
            if bytes.len() != 32 {
                return Err(CoreError::Internal("token key must be 32 bytes".into()));
            }
            if keys.iter().any(|k: &TokenKey| k.kid == kid) {
                return Err(CoreError::Internal("duplicate token key id".into()));
            }
            if kid == active_kid {
                child_ids = Some(child_run_id_key(&bytes));
            }
            keys.push(TokenKey {
                kid,
                cipher: XChaCha20Poly1305::new(Key::from_slice(&bytes)),
            });
        }
        let Some(child_ids) = child_ids else {
            return Err(CoreError::Internal(
                "active token key id not configured".into(),
            ));
        };
        Ok(Self {
            active: active_kid,
            keys,
            child_ids,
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
            child_ids: child_run_id_key(generated.as_slice()),
        }
    }

    /// The run id a client gets for the Elsa child `instance` of the run
    /// `parent`: HMAC-SHA256, under a key of its own derived from the
    /// active token key, of `"tamma-brain-child-run:v1\n" + parent + "\n" +
    /// instance + "\n"` (`parent` as a lowercase hyphenated UUID). The first
    /// 16 bytes make a UUID with version 8 (custom) and the RFC 9562
    /// variant. The same child is named alike on every answer and every
    /// replica, so a re-ask or `/v1/workflows/active` keeps its id.
    pub fn child_run_id(&self, parent: &Uuid, instance: &str) -> Uuid {
        let mut mac = <HmacSha256 as Mac>::new_from_slice(&self.child_ids)
            .expect("HMAC takes any key length");
        mac.update(CHILD_RUN_ID_DOMAIN.as_bytes());
        mac.update(parent.hyphenated().to_string().as_bytes());
        mac.update(b"\n");
        mac.update(instance.as_bytes());
        mac.update(b"\n");
        let digest = mac.finalize().into_bytes();
        let mut b = [0u8; 16];
        b.copy_from_slice(&digest[..16]);
        b[6] = (b[6] & 0x0f) | 0x80;
        b[8] = (b[8] & 0x3f) | 0x80;
        Uuid::from_bytes(b)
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
    let needs_v7 = !c.pending_child_instances.is_empty()
        && c.pending_child_instances.len() == c.pending_children.len()
        && c.pending_children.len() <= MAX_PENDING_CHILDREN;
    let needs_v6 = c.tracks_ran && !needs_v7;
    let needs_v5 = c.optional_max_turns || c.protocol_v3 || needs_v6 || needs_v7;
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
        w.0[0] = if needs_v7 {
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
            let mut v5 = 0u8;
            if c.optional_max_turns {
                v5 |= V5_FLAG_OPTIONAL_MAX_TURNS;
            }
            if c.protocol_v3 {
                v5 |= V5_FLAG_PROTOCOL_V3;
            }
            if needs_v7 && c.tracks_ran {
                v5 |= V5_FLAG_TRACKS_RAN;
            }
            w.u8(v5);
        }
        if needs_v6 || (needs_v7 && c.tracks_ran) {
            w.u64(c.ran_stages);
        }
        if needs_v7 {
            w.u8(c.pending_child_instances.len() as u8);
            for i in &c.pending_child_instances {
                w.str(i);
            }
        }
    }
    w.0
}

fn decode_claims(b: &[u8]) -> Option<RunClaims> {
    let mut r = R(b);
    let version = r.u8()?;
    if !matches!(
        version,
        PLAINTEXT_VERSION_V7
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
    let mut tracks_ran = version == PLAINTEXT_VERSION_V6;
    if version >= PLAINTEXT_VERSION_V4 {
        total_steps = r.u32()?;
    }
    if version >= PLAINTEXT_VERSION_V5 {
        let v5 = r.u8()?;
        optional_max_turns = v5 & V5_FLAG_OPTIONAL_MAX_TURNS != 0;
        protocol_v3 = v5 & V5_FLAG_PROTOCOL_V3 != 0;
        if version == PLAINTEXT_VERSION_V7 {
            tracks_ran = v5 & V5_FLAG_TRACKS_RAN != 0;
        }
    }
    let mut ran_stages = 0;
    if tracks_ran {
        ran_stages = r.u64()?;
    }
    let mut pending_child_instances = Vec::new();
    if version == PLAINTEXT_VERSION_V7 {
        let n = r.u8()? as usize;
        if n == 0 || n != pending_children.len() {
            return None;
        }
        for _ in 0..n {
            pending_child_instances.push(r.string()?);
        }
    }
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
        depth,
        pending_children,
        pending_child_instances,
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
            depth: 1,
            pending_children: vec![Uuid::new_v4(), Uuid::new_v4()],
            pending_child_instances: Vec::new(),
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
        // The count, then two ids of 2 + 12 bytes each.
        let n_at = bad.len() - 2 * (2 + 12) - 1;
        assert_eq!(bad[n_at], 2);
        bad[n_at] = 1;
        assert!(decode_claims(&bad).is_none());
        // No map: not v7, and an old token decodes with an empty map.
        c.pending_child_instances.clear();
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
    }

    #[test]
    fn child_run_ids_are_derived_per_parent_and_instance() {
        let key = vec![7u8; 32];
        let codec = TokenCodec::new(vec![(1, key.clone())], 1).expect("codec");
        let parent = Uuid::new_v4();
        let a = codec.child_run_id(&parent, "elsa-child-a");
        assert_eq!(a, codec.child_run_id(&parent, "elsa-child-a"));
        assert_eq!(a.get_version_num(), 8);
        assert_eq!(a.get_variant(), uuid::Variant::RFC4122);
        assert_ne!(a, codec.child_run_id(&parent, "elsa-child-b"));
        assert_ne!(a, codec.child_run_id(&Uuid::new_v4(), "elsa-child-a"));
        // Another replica with the same keys names it alike.
        let again = TokenCodec::new(vec![(1, key.clone()), (2, vec![9u8; 32])], 1).expect("codec");
        assert_eq!(a, again.child_run_id(&parent, "elsa-child-a"));
        // Another active key derives another id.
        let other = TokenCodec::new(vec![(1, key.clone()), (2, vec![9u8; 32])], 2).expect("codec");
        assert_ne!(a, other.child_run_id(&parent, "elsa-child-a"));
        // The key has its own purpose: the token key used raw gives another id.
        let mut raw = <HmacSha256 as Mac>::new_from_slice(&key).expect("mac");
        raw.update(
            format!(
                "tamma-brain-child-run:v1\n{}\nelsa-child-a\n",
                parent.hyphenated()
            )
            .as_bytes(),
        );
        let raw = raw.finalize().into_bytes();
        let mut with_bits = [0u8; 16];
        with_bits.copy_from_slice(&raw[..16]);
        with_bits[6] = (with_bits[6] & 0x0f) | 0x80;
        with_bits[8] = (with_bits[8] & 0x3f) | 0x80;
        assert_ne!(a, Uuid::from_bytes(with_bits));
        // The derived key never shows in Debug.
        let shown = format!("{codec:?}");
        assert!(!shown.contains("child_ids"), "{shown}");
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
}
