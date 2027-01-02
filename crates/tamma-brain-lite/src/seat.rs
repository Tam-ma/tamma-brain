//! One seat's request handler.
//!
//! [`SeatService`] is what runs inside the seat's Durable Object. It performs
//! the same steps, in the same order, as the gateway's axum handlers
//! (`tamma-brain-server/src/routes.rs` and `extract.rs`): seat bearer,
//! entitlement, anomaly block, rate limit, device proof, idempotency, the
//! high-water check, the engine call, then the idempotent store.
//!
//! Every piece of state that must survive between requests (devices, used
//! proof ids, idempotent responses, high-water marks, run events, counters)
//! lives in the seat's [`SeatStorage`]. A fresh `SeatService` over the same
//! storage carries on exactly where the last one stopped, which is what lets
//! any number of Worker isolates and Durable Object restarts serve one seat.
//! Only the rate limiter and anomaly counters are in memory; losing them on a
//! restart resets a seat's short-term budget and nothing else.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use serde::de::DeserializeOwned;
use tamma_brain_core::{
    auth::{
        bearer_from_header, seat_key, AuthContext, Authenticator, BootstrapPolicy, DpopVerifier,
        SeatClaims, SeatVerifier,
    },
    engine::{Advanced, Engine},
    limits::{AnomalyDetector, RateConfig, RateLimiter, Signal},
    run_events::{self, RunScopedEvent},
    store::{IdemKey, IdemOutcome, IdempotencyStore, Op},
    token::{CompactIssue, RunClaims},
    util::{ct_eq, is_valid_id, sha256},
    CoreError, CoreResult,
};
use tamma_brain_protocol::{
    limits::{MAX_BODY_BYTES, MAX_WORKFLOW_DEPTH},
    CancelRunRequest, ChildRunState, ChildState, ContinueRunOutcome, ContinueRunRequest,
    ContinueRunResponse, Decision, EraseSeatRequest, EraseSeatResponse, EvaluateRequest,
    IssueContext, NextStepRequest, NextStepResponse, ObjectOnly, OrcDecideRequest,
    RegisterDeviceRequest, RespondRequest, RevokeDeviceRequest, RevokeDeviceResponse,
    RunEventsRequest, RunEventsResponse, StartRunRequest, WorkflowCatalogEntry,
    WorkflowCatalogResponse, WorkflowTier, CLIENT_CAPABILITIES_HEADER, DPOP_AUTHORIZER_HEADER,
    DPOP_HEADER, LITE_CONTINUE_PATH, LITE_REGISTER_DEVICE_PATH, LITE_START_PATH,
    LITE_WORKFLOW_CATALOG_PATH, PROTOCOL_VERSION, PROTOCOL_VERSION_HEADER, PROTOCOL_VERSION_V2,
    PROTOCOL_VERSION_V3,
};

use crate::{
    adapters::{SeatDevices, SeatIdempotency, SeatReplay},
    http::{LiteRequest, LiteResponse},
    packs::{LitePacks, PromptScope, WORKFLOW_DISABLED},
    retention::RETENTION,
    settings::{LiteSettings, DPOP_MAX_SKEW_MS, IDEMPOTENCY_TTL_MS, RETENTION_MS},
    storage::{RunHeadRow, SeatStorage},
};

const DAY_MS: u64 = 86_400_000;
const STORAGE_UNAVAILABLE: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 5_000,
};
const PURGE_EVERY: u64 = 256;

type Res = Result<LiteResponse, CoreError>;

/// Admin seat erasure (account deletion).
pub const ERASE_PATH: &str = "/v1/seats/erase";

pub struct SeatService<S: SeatStorage> {
    store: Arc<S>,
    auth: Authenticator,
    idem: SeatIdempotency<S>,
    limiter: RateLimiter,
    /// Second, much smaller bucket that only owner-made test seats draw from.
    test_seat_limiter: RateLimiter,
    /// Requests refused only because the gateway is too old: these do not
    /// use the seat's own budget, up to this one.
    waiting_limiter: RateLimiter,
    /// `POST /v1/workflows/continue` ([`RateConfig::CONTINUE`]).
    continue_limiter: RateLimiter,
    anomaly: AnomalyDetector,
    admin_token_sha256: Option<[u8; 32]>,
    daily_run_starts: u32,
    requests: AtomicU64,
}

enum RevokeCaller {
    Admin,
    Seat(AuthContext),
}

/// A client body as `T`. A body that names an object key twice, at any
/// depth, is refused (`duplicate_key`): a map or `Value` would keep the last
/// one silently.
///
/// A receipt value the typed parse refuses for being outside a closed set
/// gets the cell's code ([`tamma_brain_protocol::malformed_receipt_code`]).
fn parse<T: DeserializeOwned>(body: &[u8]) -> CoreResult<T> {
    tamma_brain_protocol::refuse_duplicate_keys(body)
        .map_err(|m| CoreError::BadRequest(format!("invalid JSON body: {m}")))?;
    serde_json::from_slice(body).map_err(|e| {
        CoreError::BadRequest(match tamma_brain_protocol::malformed_receipt_code(body) {
            Some(code) => code.into(),
            None => format!("invalid JSON body: {e}"),
        })
    })
}

/// The parse every request body gets here, for [`crate::packs::Need::of`]
/// to read a run token exactly as this service will.
pub(crate) fn parse_body<T: DeserializeOwned>(body: &[u8]) -> CoreResult<T> {
    parse(body)
}

/// Before a run moves on: if its flow, or a child it can spawn, names a
/// stage prompt, the engine must hold the texts that run pinned. Texts
/// read for another run or for new runs are never used (`503`, as when they
/// cannot be read), and a run whose pins are gone stops (not available).
fn require_pinned_prompts(packs: &LitePacks, claims: &RunClaims) -> CoreResult<()> {
    let resolved = packs.engine.registry().resolve_pinned(
        &claims.pack_version,
        &claims.workflow_id,
        &claims.workflow_version,
    );
    // Not there: the engine refuses the request as before.
    let Ok((pack, _)) = resolved else {
        return Ok(());
    };
    if pack.prompts_from(&claims.workflow_id).is_empty() {
        return Ok(());
    }
    match &packs.prompt_scope {
        PromptScope::Run { run_id, pinned } if *run_id == claims.run_id.to_string() => {
            if *pinned {
                Ok(())
            } else {
                Err(tamma_brain_core::stage_prompt::unavailable())
            }
        }
        _ => Err(crate::packs::UNAVAILABLE),
    }
}

fn encode<T: serde::Serialize>(v: &T) -> CoreResult<Vec<u8>> {
    serde_json::to_vec(v).map_err(|e| CoreError::Internal(e.to_string()))
}

fn cid_scope(ctx: &AuthContext, sep: &[u8], cid: &str) -> CoreResult<[u8; 16]> {
    cid_scope_parts(ctx, sep, &[], cid)
}

fn cid_scope_parts(ctx: &AuthContext, sep: &[u8], extra: &[u8], cid: &str) -> CoreResult<[u8; 16]> {
    if cid.is_empty() || cid.len() > 128 {
        return Err(CoreError::BadRequest("invalid client_request_id".into()));
    }
    let full = if extra.is_empty() {
        sha256(&[
            ctx.tenant_id.as_bytes(),
            b"\0",
            ctx.seat_id.as_bytes(),
            sep,
            cid.as_bytes(),
        ])
    } else {
        sha256(&[
            ctx.tenant_id.as_bytes(),
            b"\0",
            ctx.seat_id.as_bytes(),
            sep,
            extra,
            b"\0",
            cid.as_bytes(),
        ])
    };
    let mut scope = [0u8; 16];
    scope.copy_from_slice(&full[..16]);
    Ok(scope)
}

fn token_error(e: &CoreError) -> bool {
    matches!(
        e,
        CoreError::InvalidRunToken | CoreError::Forbidden(_) | CoreError::PoolMismatch
    )
}

/// Read the protocol and capability headers into a start, as every start
/// does, then refuse a client below the floor (`426`).
fn negotiate(req: &LiteRequest, body: &mut StartRunRequest) -> CoreResult<()> {
    if let Some(hdr) = req.header(PROTOCOL_VERSION_HEADER) {
        if hdr != PROTOCOL_VERSION && hdr != PROTOCOL_VERSION_V2 && hdr != PROTOCOL_VERSION_V3 {
            return Err(CoreError::BadRequest(
                "unsupported x-tamma-protocol-version".into(),
            ));
        }
        match body.protocol_version.as_deref() {
            None => body.protocol_version = Some(hdr.to_string()),
            Some(v) if v == hdr => {}
            Some(_) => {
                return Err(CoreError::BadRequest(
                    "protocol_version in body disagrees with x-tamma-protocol-version header"
                        .into(),
                ))
            }
        }
    }
    if let Some(v) = body.protocol_version.as_deref() {
        if v != PROTOCOL_VERSION && v != PROTOCOL_VERSION_V2 && v != PROTOCOL_VERSION_V3 {
            return Err(CoreError::BadRequest(
                "protocol_version must be 'v1', 'v2', or 'v3'".into(),
            ));
        }
    }
    tamma_brain_protocol::merge_header_capabilities_all(
        body,
        req.headers_all(CLIENT_CAPABILITIES_HEADER),
    )
    .map_err(|m| CoreError::BadRequest(m.into()))?;
    tamma_brain_core::engine::require_current_client(body)
}

/// Whether a new run of `workflow_id` from this client would get past every
/// check a start makes of the workflow itself, once resolved as a start
/// resolves it: the engine's own ([`new_run_allowed`]) and the index's
/// flag. Seat-wide checks (limits, counts, a pack that could not
/// be read) are not part of it.
///
/// [`CoreError::NotAvailable`] means turned off for now; any other
/// error, that this client can never start it here.
///
/// [`new_run_allowed`]: tamma_brain_core::engine::new_run_allowed
fn workflow_gate(
    packs: &LitePacks,
    tenant: &str,
    workflow_id: &str,
    protocol_version: u8,
    capabilities: Option<&[String]>,
) -> CoreResult<()> {
    let resolved = packs
        .engine
        .registry()
        .resolve_new_for_protocol(tenant, workflow_id, protocol_version)
        .ok();
    if let Some((pack, wf)) = &resolved {
        tamma_brain_core::engine::new_run_allowed(pack, wf, capabilities)?;
        // A stage prompt it can need is not here (engine 6).
        packs.engine.prompts_ready(pack, wf)?;
    }
    // Turned off in the pack a new run would pin; the same id in another
    // pack is another flow.
    // So is one whose spawn tree, at any depth, reaches a workflow turned
    // off there: children run from the same pack. Only `spawn` counts; Lite
    // offers no workflow at the end of a run. Runs already going still
    // spawn it.
    if let Some((pack, wf)) = &resolved {
        if packs.is_disabled(&pack.pack_id, &wf.workflow_id)
            || packs.off_in_tree(&pack.pack_id, &wf.workflow_id).is_some()
        {
            return Err(CoreError::NotAvailable(WORKFLOW_DISABLED.into()));
        }
    }
    Ok(())
}

impl<S: SeatStorage> SeatService<S> {
    pub fn new(store: Arc<S>, settings: &LiteSettings) -> Self {
        let devices = Arc::new(SeatDevices::new(store.clone(), settings.max_devices));
        let replay = Arc::new(SeatReplay::new(store.clone()));
        Self {
            auth: Authenticator {
                seats: SeatVerifier::new(
                    settings.seat_issuer.clone(),
                    settings.seat_audience.clone(),
                    settings.seat_keys.clone(),
                ),
                devices,
                dpop: DpopVerifier::with_store(DPOP_MAX_SKEW_MS, replay),
                // Seat tokens are key-bound (`cnf.jkt`): a stolen bearer can
                // never enrol a device of its own.
                bootstrap: BootstrapPolicy::RequireCnf,
            },
            idem: SeatIdempotency::new(store.clone(), IDEMPOTENCY_TTL_MS),
            limiter: RateLimiter::new(settings.rate),
            test_seat_limiter: RateLimiter::new(RateConfig::TEST_SEAT),
            waiting_limiter: RateLimiter::new(settings.rate),
            continue_limiter: RateLimiter::new(RateConfig::CONTINUE),
            anomaly: AnomalyDetector::new(settings.anomaly),
            admin_token_sha256: settings.admin_token_sha256,
            daily_run_starts: settings.daily_run_starts,
            requests: AtomicU64::new(0),
            store,
        }
    }

    pub fn storage(&self) -> &Arc<S> {
        &self.store
    }

    /// Serve one request. `packs` is the engine with what the request needs
    /// ([`crate::packs::Need`]).
    pub fn handle(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> LiteResponse {
        if self.requests.fetch_add(1, Ordering::Relaxed) % PURGE_EVERY == PURGE_EVERY - 1 {
            // Opportunistic; the Durable Object's alarm is what bounds
            // retention (see `crate::retention`).
            self.store.purge(now, &RETENTION);
        }
        if req.body.len() > MAX_BODY_BYTES {
            return LiteResponse::payload_too_large();
        }
        // GET serves the catalog alone.
        let catalog = req.method == "GET" && req.path == LITE_WORKFLOW_CATALOG_PATH;
        if req.method != "POST" && !catalog {
            return CoreError::NotFound("route".into()).into();
        }
        let res = match req.path.as_str() {
            LITE_WORKFLOW_CATALOG_PATH if catalog => self.catalog(packs, req, now),
            "/v1/devices/register" | LITE_REGISTER_DEVICE_PATH => self.register_device(req, now),
            "/v1/devices/revoke" => self.revoke_device(req, now),
            ERASE_PATH => self.erase_seat(req, now),
            "/v1/workflows/start" | LITE_START_PATH => self.start_run(packs, req, now),
            "/v1/workflows/continue" | LITE_CONTINUE_PATH => self.continue_run(packs, req, now),
            "/v1/workflows/next-step" => self.next_step(packs, req, now),
            "/v1/workflows/respond" => self.respond(packs, req, now),
            "/v1/workflows/cancel" => self.cancel_run(packs, req, now),
            "/v1/workflows/events" => self.run_events(packs, req, now),
            "/v1/workflows/evaluate" => self.evaluate(packs, req, now),
            "/v1/orc/decide" => self.orc_decide(packs, req, now),
            _ => Err(CoreError::NotFound("route".into())),
        };
        if let Err(CoreError::NeedsGateway { .. }) = &res {
            self.refund_waiting(now);
        }
        // The catalog names no pack: waiting for a gateway, it asks to retry
        // as it does without an index.
        let res = match res {
            Err(CoreError::NeedsGateway { .. }) if catalog => Err(crate::packs::UNAVAILABLE),
            res => res,
        };
        res.unwrap_or_else(LiteResponse::from)
    }

    /// A run waiting for a gateway upgrade is not the seat's doing, so its
    /// refused (authenticated) requests leave the budget for the seat's other
    /// runs. Past a budget of their own they count as usual.
    fn refund_waiting(&self, now: u64) {
        if let Ok(Some(seat)) = self.store.bound_seat() {
            if self.waiting_limiter.check(&seat, now).is_ok() {
                self.limiter.refund(&seat);
                self.test_seat_limiter.refund(&seat);
            }
        }
    }

    /// Serve an admin seat erase ([`ERASE_PATH`]). It needs no packs, so the
    /// worker calls it before reading the flow store: an erase must not depend
    /// on R2, nor write the index's `seq` into the seat's storage.
    pub fn handle_erase(&self, req: &LiteRequest, now: u64) -> LiteResponse {
        if req.body.len() > MAX_BODY_BYTES {
            return LiteResponse::payload_too_large();
        }
        if req.method != "POST" || req.path != ERASE_PATH {
            return CoreError::NotFound("route".into()).into();
        }
        self.erase_seat(req, now).unwrap_or_else(LiteResponse::from)
    }

    // -- authentication ----------------------------------------------------

    fn signal(&self, seat: &str, s: Signal, now: u64) -> CoreResult<()> {
        self.anomaly
            .record(seat, s, now)
            .map_err(|ms| CoreError::RateLimited { retry_after_ms: ms })
    }

    /// The storage serves exactly one seat: the first one it sees.
    fn bind(&self, tenant: &str, seat: &str) -> CoreResult<()> {
        let key = seat_key(tenant, seat);
        match self.store.bound_seat() {
            Ok(None) if self.store.bind_seat(&key) => Ok(()),
            Ok(Some(b)) if b == key => Ok(()),
            Ok(Some(_)) => Err(CoreError::Forbidden("request routed to another seat")),
            // Unreadable or unwritable binding: refuse rather than guess.
            Ok(None) | Err(_) => Err(STORAGE_UNAVAILABLE),
        }
    }

    /// Seat bearer + Lite entitlement + anomaly block + rate limit.
    fn gate(&self, req: &LiteRequest, now: u64) -> CoreResult<(SeatClaims, String)> {
        let bearer = bearer_from_header(req.header("authorization"))?;
        let claims = self.auth.verify_seat(bearer, now)?;
        // Lite entitlement: the AI flag, any tier. A run started while free
        // can finish after an upgrade.
        if !claims.tamma_ai_enabled {
            return Err(CoreError::EntitlementRequired);
        }
        self.bind(&claims.tid, &claims.sub)?;
        let key = seat_key(&claims.tid, &claims.sub);
        self.anomaly
            .check(&key, now)
            .map_err(|ms| CoreError::RateLimited { retry_after_ms: ms })?;
        self.limiter
            .check(&key, now)
            .map_err(|ms| CoreError::RateLimited { retry_after_ms: ms })?;
        if claims.test_seat {
            self.test_seat_limiter
                .check(&key, now)
                .map_err(|ms| CoreError::RateLimited { retry_after_ms: ms })?;
        }
        Ok((claims, bearer.to_string()))
    }

    /// Full authentication: seat gate plus the device's DPoP proof.
    fn authed(&self, req: &LiteRequest, now: u64) -> CoreResult<AuthContext> {
        let (claims, bearer) = self.gate(req, now)?;
        match self.auth.verify_device(
            &claims,
            &bearer,
            req.header(DPOP_HEADER),
            &req.method,
            &req.path,
            now,
        ) {
            Ok(ctx) => Ok(ctx),
            Err(e) => {
                self.signal(
                    &seat_key(&claims.tid, &claims.sub),
                    Signal::AuthFailure,
                    now,
                )?;
                Err(e)
            }
        }
    }

    fn revoke_caller(&self, req: &LiteRequest, now: u64) -> CoreResult<RevokeCaller> {
        if let (Some(expected), Ok(presented)) = (
            self.admin_token_sha256,
            bearer_from_header(req.header("authorization")),
        ) {
            if ct_eq(&sha256(&[presented.as_bytes()]), &expected) {
                return Ok(RevokeCaller::Admin);
            }
        }
        let (claims, bearer) = self.gate(req, now)?;
        let proof = req.header(DPOP_HEADER);
        if let Some(ctx) = self.foreign_signer(&claims, &bearer, proof, req, now)? {
            return Ok(RevokeCaller::Seat(ctx));
        }
        match self
            .auth
            .verify_device(&claims, &bearer, proof, &req.method, &req.path, now)
        {
            Ok(ctx) => Ok(RevokeCaller::Seat(ctx)),
            Err(e) => {
                self.signal(
                    &seat_key(&claims.tid, &claims.sub),
                    Signal::AuthFailure,
                    now,
                )?;
                Err(e)
            }
        }
    }

    /// A seat revoke signed by a device this storage has never seen.
    ///
    /// The router sends every revoke to both engines, and a paid seat can
    /// have a device on each (`/v1/lite/devices/register`). A revoke signed
    /// by a device registered only on the full Brain must still remove the
    /// target from Lite, or leave a tombstone so it can never enrol here.
    /// Lite cannot check that signature (it does not hold the key), so it
    /// accepts the verified seat bearer plus a proof bound to this request.
    /// That authority can only revoke, never grant: the worst a stolen
    /// bearer can do with it is revoke the seat's own Lite devices.
    ///
    /// `None`: no proof, or the signer is known here (active or revoked), so
    /// the full check applies.
    fn foreign_signer(
        &self,
        claims: &SeatClaims,
        bearer: &str,
        proof: Option<&str>,
        req: &LiteRequest,
        now: u64,
    ) -> CoreResult<Option<AuthContext>> {
        let Some(proof) = proof else {
            return Ok(None);
        };
        let (parsed, _, _) = DpopVerifier::parse(proof)?;
        if self
            .auth
            .devices
            .get(&claims.tid, &claims.sub, &parsed.device_id)
            .is_some()
            || self.store.device_is_revoked(&parsed.device_id)
        {
            return Ok(None);
        }
        let checked =
            match self
                .auth
                .dpop
                .check_binding_unsigned(proof, &req.method, &req.path, bearer, now)
            {
                Ok(c) => c,
                Err(e) => {
                    self.signal(
                        &seat_key(&claims.tid, &claims.sub),
                        Signal::AuthFailure,
                        now,
                    )?;
                    return Err(e);
                }
            };
        Ok(Some(AuthContext {
            tenant_id: claims.tid.clone(),
            seat_id: claims.sub.clone(),
            device_id: checked.device_id,
            pool: claims.surface,
            seat_tier: claims.seat_tier,
            test_seat: claims.test_seat,
        }))
    }

    /// Open a run token for this seat and refuse foreign tokens.
    fn open(
        &self,
        packs: &LitePacks,
        ctx: &AuthContext,
        sealed: &str,
        now: u64,
        resume: bool,
    ) -> CoreResult<RunClaims> {
        let opened = if resume {
            packs
                .engine
                .open_bound_for_resume(ctx, sealed, now, RETENTION_MS)
        } else {
            packs.engine.open_bound(ctx, sealed, now)
        };
        let claims = match opened {
            Ok(c) => c,
            Err(e) => {
                // One that was left behind says so, however old it is: the
                // client must not take the run back by itself.
                if matches!(e, CoreError::RunTokenExpired) {
                    let old = packs.engine.open_bound_unchecked_expiry(ctx, sealed)?;
                    self.require_not_replaced(&old)?;
                }
                if token_error(&e) {
                    self.signal(&ctx.seat_key(), Signal::InvalidToken, now)?;
                }
                return Err(e);
            }
        };
        if claims.cell.is_some() {
            // A token from the Elsa backend cannot drive Lite.
            return Err(CoreError::InvalidRunToken);
        }
        self.require_not_replaced(&claims)?;
        Ok(claims)
    }

    // -- going on after a lost answer ---------------------------------------

    fn head(&self, run_id: &str) -> CoreResult<Option<RunHeadRow>> {
        self.store.head_get(run_id).map_err(|_| STORAGE_UNAVAILABLE)
    }

    /// Refuses a token the run left behind when it went on under a new one.
    fn require_not_replaced(&self, claims: &RunClaims) -> CoreResult<()> {
        match self.head(&claims.run_id.to_string())? {
            Some(h) if claims.continued_at_ms < h.since_ms => Err(CoreError::TokenReplaced),
            _ => Ok(()),
        }
    }

    /// Keeps what the run of this answer goes on with, and what each child it
    /// starts does. `since` is set when it went on under this very token.
    fn note_head(
        &self,
        engine: &Engine,
        answer: &NextStepResponse,
        since: Option<u64>,
        now: u64,
    ) -> CoreResult<()> {
        let mut claims = engine.tokens().open_unchecked_expiry(&answer.run_token)?;
        let ended = claims
            .is_terminal()
            .then(|| serde_json::to_string(&run_events::how_it_ended(&answer.decision)))
            .transpose()
            .map_err(|e| CoreError::Internal(e.to_string()))?;
        let mut token = answer.run_token.clone();
        if ended.is_some() {
            // Nothing of the request is kept of a run that is over.
            claims.issue = CompactIssue::default();
            claims.user_decisions.clear();
            token = engine.tokens().seal(&claims)?;
        }
        self.put_head(&claims, token, ended, since, now)?;
        if let Decision::SpawnSubWorkflows(s) = &answer.decision {
            for c in &s.children {
                let child = engine.tokens().open_unchecked_expiry(&c.child_run_token)?;
                self.put_head(&child, c.child_run_token.clone(), None, since, now)?;
            }
        }
        Ok(())
    }

    fn put_head(
        &self,
        claims: &RunClaims,
        token: String,
        ended: Option<String>,
        since: Option<u64>,
        now: u64,
    ) -> CoreResult<()> {
        let put = |id: &str, row: &RunHeadRow| {
            if self.store.head_put(id, row) {
                Ok(())
            } else {
                Err(STORAGE_UNAVAILABLE)
            }
        };
        let run_id = claims.run_id.to_string();
        let before = self.head(&run_id)?;
        let waits = ended.is_none() && claims.is_awaiting_human();
        // The time that ended with a person's answer counts for nothing.
        let answered = before.as_ref().is_some_and(|b| b.waits) && !waits;
        let row = RunHeadRow {
            token,
            since_ms: since
                .or(before.as_ref().map(|b| b.since_ms))
                .unwrap_or_default(),
            began_ms: match &before {
                Some(b) if !answered => b.began_ms,
                _ => now,
            },
            at_ms: now,
            waits,
            parent: claims.parent_run_id.map(|p| p.to_string()),
            ended,
        };
        let mut above = row.parent.clone();
        put(&run_id, &row)?;
        // The runs above it are as alive as it is.
        for _ in 0..MAX_WORKFLOW_DEPTH {
            let Some(id) = above.take() else { break };
            let Some(mut h) = self.head(&id)? else { break };
            h.at_ms = now;
            if answered {
                h.began_ms = now;
            }
            put(&id, &h)?;
            above = h.parent;
        }
        Ok(())
    }

    fn note_start(&self, engine: &Engine, run_token: &str, now: u64) -> CoreResult<()> {
        let claims = engine.tokens().open_unchecked_expiry(run_token)?;
        self.put_head(&claims, run_token.to_string(), None, None, now)
    }

    /// [`Self::note_head`] of an answer that is recorded: it is sent either
    /// way. Should the write fail, `continue` finds the step behind and says
    /// the run is unknown, never a step that was taken.
    fn note_head_of(&self, packs: &LitePacks, answer: &NextStepResponse, now: u64) {
        let _ = self.note_head(&packs.engine, answer, None, now);
    }

    /// The unfinished runs below `claims` that got no token with it: their
    /// older ones stop as well, and each goes on by its own id.
    fn replace_below(
        &self,
        engine: &Engine,
        claims: &RunClaims,
        given: &[uuid::Uuid],
        since: u64,
        depth: u8,
    ) -> CoreResult<()> {
        for id in &claims.pending_children {
            let run_id = id.to_string();
            let head = self.head(&run_id)?.filter(|h| h.ended.is_none());
            let Some(mut head) = head.filter(|_| !given.contains(id)) else {
                continue;
            };
            head.since_ms = since.max(head.since_ms.saturating_add(1));
            if !self.store.head_put(&run_id, &head) {
                return Err(STORAGE_UNAVAILABLE);
            }
            if depth < MAX_WORKFLOW_DEPTH {
                let child = engine.tokens().open_unchecked_expiry(&head.token)?;
                self.replace_below(engine, &child, given, since, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Whether the run, or one it started, waits for a person.
    fn waits_below(&self, engine: &Engine, row: &RunHeadRow, depth: u8) -> CoreResult<bool> {
        if row.waits {
            return Ok(true);
        }
        if depth == 0 || row.ended.is_some() {
            return Ok(false);
        }
        let claims = engine.tokens().open_unchecked_expiry(&row.token)?;
        for id in &claims.pending_children {
            if let Some(h) = self.head(&id.to_string())? {
                if self.waits_below(engine, &h, depth - 1)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The seat goes on with a run, root or child, after its computer lost
    /// the last answer: where the run stands, under a new token. It does not
    /// move, and no older token of it counts from here on.
    fn continue_run(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let body: ContinueRunRequest = parse(&req.body)?;
        let run_id = uuid::Uuid::parse_str(&body.run_id)
            .map_err(|_| CoreError::BadRequest("invalid run_id".into()))?
            .to_string();
        self.continue_limiter
            .check(&ctx.seat_key(), now)
            .map_err(|ms| CoreError::RateLimited { retry_after_ms: ms })?;
        let head = self.head(&run_id)?.ok_or(CoreError::UnknownInstance)?;
        let mut claims = packs.engine.open_for_seat(&ctx, &head.token)?;
        if let Some(ended) = &head.ended {
            let (ended, ended_code) =
                serde_json::from_str(ended).map_err(|_| STORAGE_UNAVAILABLE)?;
            return Ok(LiteResponse::json(
                200,
                &ContinueRunResponse {
                    protocol_version: PROTOCOL_VERSION_V2.into(),
                    run_id,
                    outcome: ContinueRunOutcome::AlreadyEnded,
                    next: None,
                    ended,
                    ended_code,
                },
            ));
        }
        tamma_brain_core::engine::require_current_run(&claims)?;
        if self
            .idem
            .high_water(claims.run_id.as_bytes(), now)
            .map_err(|_| STORAGE_UNAVAILABLE)?
            .is_some_and(|h| h >= claims.step_seq)
        {
            return Err(CoreError::UnknownInstance);
        }
        require_pinned_prompts(packs, &claims)?;

        let mut children = Vec::new();
        let mut states = Vec::new();
        // One millisecond is enough to tell the new tokens from every older.
        let mut since = now
            .max(head.since_ms.saturating_add(1))
            .max(claims.continued_at_ms.saturating_add(1));
        for id in &claims.pending_children {
            let child_run_id = id.to_string();
            let row = self.head(&child_run_id)?;
            if let Some(h) = row.as_ref().filter(|h| h.ended.is_some()) {
                let ended = packs.engine.open_for_seat(&ctx, &h.token)?;
                let mut state = ChildState::new(child_run_id, ChildRunState::Ended, None);
                state.outcome = Some(tamma_brain_core::engine::ended_as(&ended));
                state.completion_proof = Some(h.token.clone());
                states.push(state);
                continue;
            }
            let state = match row {
                // Deleted after nothing was heard of it.
                None => ChildRunState::Ended,
                Some(h) if self.waits_below(&packs.engine, &h, MAX_WORKFLOW_DEPTH)? => {
                    ChildRunState::WaitingForPerson
                }
                Some(h) => {
                    let child = packs.engine.open_for_seat(&ctx, &h.token)?;
                    // One that waits for children of its own goes on by its
                    // own id.
                    if child.pending_children.is_empty() {
                        since = since
                            .max(h.since_ms.saturating_add(1))
                            .max(child.continued_at_ms.saturating_add(1));
                        children.push(child);
                    }
                    ChildRunState::Running
                }
            };
            states.push(ChildState::new(child_run_id, state, None));
        }
        for c in children.iter_mut().chain([&mut claims]) {
            c.issued_at_ms = now;
            c.continued_at_ms = since;
            c.device_id = ctx.device_id.clone();
        }
        let flow = run_events::FlowRef::of(&claims);
        let stage = packs.engine.stage_id_of(&claims);
        let given: Vec<_> = children.iter().map(|c| c.run_id).collect();
        let parent = claims.clone();
        let next = packs.engine.stand(claims, children, states, now)?.response;
        self.note_head(&packs.engine, &next, Some(since), now)?;
        self.replace_below(&packs.engine, &parent, &given, since, parent.depth)?;
        self.record(run_events::on_continue(&run_id, &flow, &stage, now), now);
        Ok(LiteResponse::json(
            200,
            &ContinueRunResponse {
                protocol_version: PROTOCOL_VERSION_V2.into(),
                run_id,
                outcome: ContinueRunOutcome::Continued,
                next: Some(Box::new(next)),
                ended: None,
                ended_code: None,
            },
        ))
    }

    /// The children a step spawns pin what their parent pinned: they run on
    /// its pack version, and so on its stage prompts. Before the answer goes.
    fn pin_children(&self, run_id: &str, advanced: &Advanced, now: u64) -> CoreResult<()> {
        let Decision::SpawnSubWorkflows(spawn) = &advanced.response.decision else {
            return Ok(());
        };
        let pins = self.store.run_prompts_get(run_id);
        let Some(pins) = pins.map_err(|_| STORAGE_UNAVAILABLE)? else {
            return Ok(());
        };
        for child in &spawn.children {
            if !self.store.run_prompts_put(&child.child_run_id, &pins, now) {
                return Err(STORAGE_UNAVAILABLE);
            }
        }
        Ok(())
    }

    fn record(&self, events: Vec<RunScopedEvent>, now: u64) {
        for (run_id, ev) in events {
            let _ = self.store.event_append(&run_id, &ev, now);
        }
    }

    // -- devices -----------------------------------------------------------

    fn register_device(&self, req: &LiteRequest, now: u64) -> Res {
        let (claims, bearer) = self.gate(req, now)?;
        let body: RegisterDeviceRequest = parse(&req.body)?;
        let resp = self.auth.register_device(
            &claims,
            &bearer,
            req.header(DPOP_HEADER),
            req.header(DPOP_AUTHORIZER_HEADER),
            &req.method,
            &req.path,
            &body,
            now,
        )?;
        Ok(LiteResponse::json(201, &resp))
    }

    fn revoke_device(&self, req: &LiteRequest, now: u64) -> Res {
        let caller = self.revoke_caller(req, now)?;
        let body: RevokeDeviceRequest = parse(&req.body)?;
        if !is_valid_id(&body.device_id) {
            return Err(CoreError::BadRequest("invalid device_id".into()));
        }
        let (tenant, seat) = match caller {
            RevokeCaller::Admin => match (body.tenant_id, body.seat_id) {
                (Some(t), Some(s)) if is_valid_id(&t) && is_valid_id(&s) => (t, s),
                _ => {
                    return Err(CoreError::BadRequest(
                        "admin revocation requires tenant_id and seat_id".into(),
                    ))
                }
            },
            RevokeCaller::Seat(ctx) => {
                let foreign = body
                    .tenant_id
                    .as_deref()
                    .is_some_and(|t| t != ctx.tenant_id)
                    || body.seat_id.as_deref().is_some_and(|s| s != ctx.seat_id);
                if foreign {
                    return Err(CoreError::Forbidden(
                        "cannot revoke a device of another seat",
                    ));
                }
                (ctx.tenant_id, ctx.seat_id)
            }
        };
        // An admin call may be the first this seat's storage sees.
        self.bind(&tenant, &seat)?;
        let revoked = self.auth.devices.revoke(&tenant, &seat, &body.device_id);
        Ok(LiteResponse::json(200, &RevokeDeviceResponse { revoked }))
    }

    /// Admin seat erasure (account deletion). Only the admin bearer; a seat
    /// bearer is refused like a wrong admin token.
    fn erase_seat(&self, req: &LiteRequest, now: u64) -> Res {
        let Some(expected) = self.admin_token_sha256 else {
            return Err(CoreError::NotFound("route".into()));
        };
        let presented = bearer_from_header(req.header("authorization"))?;
        if !ct_eq(&sha256(&[presented.as_bytes()]), &expected) {
            return Err(CoreError::Unauthorized("invalid admin credential"));
        }
        let body: EraseSeatRequest = parse(&req.body)?;
        if !is_valid_id(&body.tenant_id) || !is_valid_id(&body.seat_id) {
            return Err(CoreError::BadRequest("invalid tenant_id or seat_id".into()));
        }
        // A never-used storage is bound to the seat first, so the erased-seat
        // marker is written there too (as on Hetzner): a bearer issued before
        // the erase cannot enrol a first device during the grace period. The
        // Durable Object's alarm deletes the binding and marker afterwards.
        self.bind(&body.tenant_id, &body.seat_id)?;
        let key = seat_key(&body.tenant_id, &body.seat_id);
        self.auth
            .devices
            .erase_seat(&body.tenant_id, &body.seat_id, now)?;
        self.limiter.forget(&key);
        self.test_seat_limiter.forget(&key);
        self.waiting_limiter.forget(&key);
        self.continue_limiter.forget(&key);
        self.anomaly.forget(&key);
        Ok(LiteResponse::json(
            200,
            &EraseSeatResponse {
                erased: true,
                logged: None,
            },
        ))
    }

    // -- runs --------------------------------------------------------------

    fn daily_starts(&self, now: u64) -> CoreResult<u32> {
        let day = now / DAY_MS;
        let stored = self
            .store
            .meta_get("day_starts")
            .map_err(|_| STORAGE_UNAVAILABLE)?;
        let Some(v) = stored else { return Ok(0) };
        // Only this code writes the value: unparseable means corrupt, and a
        // corrupt count must not reset the cap.
        let (d, n) = v.split_once(':').ok_or(STORAGE_UNAVAILABLE)?;
        let d: u64 = d.parse().map_err(|_| STORAGE_UNAVAILABLE)?;
        let n: u32 = n.parse().map_err(|_| STORAGE_UNAVAILABLE)?;
        Ok(if d == day { n } else { 0 })
    }

    fn start_run(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let seat = ctx.seat_key();
        let ObjectOnly(mut body): ObjectOnly<StartRunRequest> = parse(&req.body)?;
        // Before any replay, limit or count.
        negotiate(req, &mut body)?;
        tamma_brain_core::engine::require_title(&body.issue)?;
        let fp = sha256(&[&encode(&body)?]);
        let idem = match &body.client_request_id {
            Some(cid) => {
                let key = IdemKey {
                    scope: cid_scope(&ctx, b"\0", cid)?,
                    step_seq: 0,
                    op: Op::Start,
                };
                match self.idem.lookup(&key, &fp, now) {
                    IdemOutcome::Hit(b) => return Ok(LiteResponse::replay(b.to_vec())),
                    IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
                    IdemOutcome::SeatErased => {
                        return Err(CoreError::Unauthorized("device has been revoked"))
                    }
                    IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
                    IdemOutcome::Conflict => {
                        return Err(CoreError::Conflict(
                            "client_request_id reused with a different request",
                        ))
                    }
                    IdemOutcome::Miss => Some(key),
                }
            }
            None => None,
        };
        // A turned-off or (for this client) unrunnable workflow starts
        // nowhere: no other flow is chosen. Before any count; a replay above
        // answers a start made before the flag.
        let pv = tamma_brain_core::engine::parse_protocol_version(
            body.protocol_version.as_deref(),
            None,
        )?;
        workflow_gate(
            packs,
            &ctx.tenant_id,
            &body.workflow_id,
            pv,
            body.capabilities.as_deref(),
        )?;
        // Optional daily cap (UTC day); 0 (the default) means none. Replays
        // above do not count.
        let started_today = self.daily_starts(now)?;
        if self.daily_run_starts > 0 && started_today >= self.daily_run_starts {
            let next_day = (now / DAY_MS + 1) * DAY_MS;
            return Err(CoreError::RateLimited {
                retry_after_ms: next_day - now,
            });
        }
        // Before the start counts toward the seat's anomaly limit.
        packs.engine.registry().can_start()?;
        if packs.incomplete {
            let registry = packs.engine.registry();
            let found = registry.resolve_new(&ctx.tenant_id, &body.workflow_id);
            if matches!(found, Err(CoreError::NotFound(_))) {
                return Err(crate::packs::UNAVAILABLE);
            }
        }
        // What its stage prompts are, from the texts the engine sends.
        let pins = match packs.engine.registry().resolve_new_for_protocol(
            &ctx.tenant_id,
            &body.workflow_id,
            pv,
        ) {
            Ok((pack, wf)) => packs.pins_for(&pack, &wf.workflow_id)?,
            Err(_) => None,
        };
        self.signal(&seat, Signal::RunStarted, now)?;
        let resp = packs.engine.start_run(&ctx, &body, now)?;
        // Pinned before the run is handed out: every later step reads these.
        if let Some(pins) = &pins {
            if !self.store.run_prompts_put(&resp.run_id, pins, now) {
                return Err(STORAGE_UNAVAILABLE);
            }
        }
        self.note_start(&packs.engine, &resp.run_token, now)?;
        let out = encode(&resp)?;
        // Count the start before answering; an uncounted start is not sent.
        if !self.store.meta_put(
            "day_starts",
            &format!("{}:{}", now / DAY_MS, started_today + 1),
        ) {
            return Err(STORAGE_UNAVAILABLE);
        }
        if let Some(key) = idem {
            match self.idem.store(key, fp, Arc::from(out.clone()), now) {
                IdemOutcome::Miss => {}
                IdemOutcome::Hit(existing) => return Ok(LiteResponse::replay(existing.to_vec())),
                // The answer could not be cached: a retry would start a second
                // run, so do not hand this one out.
                IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
                IdemOutcome::SeatErased => {
                    return Err(CoreError::Unauthorized("device has been revoked"))
                }
                IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
                IdemOutcome::Conflict => return Err(STORAGE_UNAVAILABLE),
            }
        }
        self.record(run_events::on_start(&resp, &body.workflow_id, now), now);
        Ok(LiteResponse::json_bytes(200, out))
    }

    /// `GET` [`LITE_WORKFLOW_CATALOG_PATH`]: the workflows a start from this
    /// client would pin, in outline. Authenticated, limited and negotiated as
    /// a start, from the headers alone.
    fn catalog(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let mut probe = StartRunRequest {
            workflow_id: String::new(),
            issue: IssueContext {
                assumptions: None,
                title: String::new(),
                summary: String::new(),
                labels: Vec::new(),
                language: None,
            },
            client_request_id: None,
            protocol_version: None,
            run_context: None,
            capabilities: None,
            inputs: None,
            measured_failure: None,
        };
        negotiate(req, &mut probe)?;
        let pv = tamma_brain_core::engine::parse_protocol_version(
            probe.protocol_version.as_deref(),
            None,
        )?;
        let registry = packs.engine.registry();
        registry.can_start()?;
        // A pack could not be read: the list could be short. Never hand
        // one out (nor its tag), as a start would not refuse those flows.
        if packs.incomplete {
            return Err(crate::packs::UNAVAILABLE);
        }
        let mut workflows = Vec::new();
        let mut pinned = std::collections::BTreeSet::new();
        for id in registry.new_run_workflow_ids(&ctx.tenant_id) {
            let Ok((pack, wf)) = registry.resolve_new_for_protocol(&ctx.tenant_id, &id, pv) else {
                continue;
            };
            // As a start would answer: turned off for now is listed
            // as unavailable, in neutral words; never runnable by this
            // client is left out.
            let available = match workflow_gate(
                packs,
                &ctx.tenant_id,
                &id,
                pv,
                probe.capabilities.as_deref(),
            ) {
                Ok(()) => true,
                Err(CoreError::NotAvailable(_)) => false,
                Err(_) => continue,
            };
            pinned.insert(pack.version_tag.clone());
            workflows.push(WorkflowCatalogEntry {
                id: wf.workflow_id.clone(),
                title: wf.title.clone(),
                workflow_version: Some(wf.version.clone()),
                tier: WorkflowTier::Lite,
                delivers_changes: wf.delivers_changes(),
                roles: wf.roles(),
                available,
                unavailable_reason: (!available).then(|| WORKFLOW_DISABLED.to_string()),
            });
        }
        workflows.sort_by(|a, b| a.id.cmp(&b.id));
        let resp = WorkflowCatalogResponse {
            protocol_version: match pv {
                1 => PROTOCOL_VERSION,
                2 => PROTOCOL_VERSION_V2,
                _ => PROTOCOL_VERSION_V3,
            }
            .into(),
            pack_version: (pinned.len() == 1).then(|| pinned.pop_first()).flatten(),
            workflows,
            start_without_text: false,
        };
        let out = encode(&resp)?;
        let etag = format!("\"{}\"", hex::encode(sha256(&[&out])));
        let fresh = req
            .headers_all("if-none-match")
            .any(|h| tamma_brain_protocol::etag_matches(h, &etag));
        let mut r = if fresh {
            LiteResponse {
                status: 304,
                headers: Vec::new(),
                body: Vec::new(),
            }
        } else {
            LiteResponse::json_bytes(200, out)
        };
        r.headers.push(("etag".into(), etag));
        r.headers
            .push(("cache-control".into(), "private, no-cache".into()));
        Ok(r)
    }

    fn next_step(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let seat = ctx.seat_key();
        let body: NextStepRequest = parse(&req.body)?;
        let claims = self.open(packs, &ctx, &body.run_token, now, false)?;
        tamma_brain_core::engine::require_current_run(&claims)?;
        let key = IdemKey {
            scope: *claims.run_id.as_bytes(),
            step_seq: body.step_seq,
            op: Op::NextStep,
        };
        let fp = sha256(&[&encode(&body)?]);
        match self.idem.lookup(&key, &fp, now) {
            IdemOutcome::Hit(b) => return Ok(LiteResponse::replay(b.to_vec())),
            IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
            IdemOutcome::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"))
            }
            IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
            IdemOutcome::Conflict => {
                self.signal(&seat, Signal::OutOfOrder, now)?;
                return Err(CoreError::Conflict(
                    tamma_brain_core::error::DIFFERENT_RECEIPT,
                ));
            }
            IdemOutcome::Miss => {}
        }
        if self
            .idem
            .high_water(&key.scope, now)
            .map_err(|_| STORAGE_UNAVAILABLE)?
            .is_some_and(|h| h >= body.step_seq)
        {
            self.signal(&seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::StaleStep);
        }
        require_pinned_prompts(packs, &claims)?;
        let run_id = claims.run_id.to_string();
        let from = packs.engine.stage_id_of(&claims);
        let flow = run_events::FlowRef::of(&claims);
        let advanced = match packs.engine.advance(claims, &body, now) {
            Ok(a) => a,
            Err(e) => {
                if matches!(e, CoreError::StaleStep | CoreError::Conflict(_)) {
                    self.signal(&seat, Signal::OutOfOrder, now)?;
                }
                return Err(e);
            }
        };
        self.pin_children(&run_id, &advanced, now)?;
        let out = encode(&advanced.response)?;
        match self.idem.store(key, fp, Arc::from(out.clone()), now) {
            IdemOutcome::Miss => {}
            IdemOutcome::Hit(existing) => return Ok(LiteResponse::replay(existing.to_vec())),
            IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
            IdemOutcome::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"))
            }
            IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
            IdemOutcome::Conflict => {
                return Err(CoreError::Conflict(
                    tamma_brain_core::error::DIFFERENT_RECEIPT,
                ))
            }
        }
        self.note_head_of(packs, &advanced.response, now);
        self.record(
            run_events::on_advance(&run_id, &flow, &from, &body, &advanced, now),
            now,
        );
        Ok(LiteResponse::json_bytes(200, out))
    }

    fn respond(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let seat = ctx.seat_key();
        let body: RespondRequest = parse(&req.body)?;
        let fp = sha256(&[&encode(&body)?]);
        if let Some(cid) = &body.client_request_id {
            if cid.is_empty() || cid.len() > 128 {
                return Err(CoreError::BadRequest("invalid client_request_id".into()));
            }
        }
        let claims = match packs
            .engine
            .open_bound_unchecked_expiry(&ctx, &body.run_token)
        {
            Ok(c) => {
                if c.cell.is_some() {
                    return Err(CoreError::InvalidRunToken);
                }
                c
            }
            Err(e) => {
                if token_error(&e) {
                    self.signal(&seat, Signal::InvalidToken, now)?;
                }
                return Err(e);
            }
        };
        tamma_brain_core::engine::require_current_run(&claims)?;
        self.require_not_replaced(&claims)?;
        let mut cid_conflict = false;
        let cid_key = match &body.client_request_id {
            Some(cid) => {
                let key = IdemKey {
                    scope: cid_scope_parts(&ctx, b"\0respond\0", claims.run_id.as_bytes(), cid)?,
                    step_seq: 0,
                    op: Op::Respond,
                };
                match self.idem.lookup(&key, &fp, now) {
                    IdemOutcome::Hit(b) => return Ok(LiteResponse::replay(b.to_vec())),
                    IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
                    IdemOutcome::SeatErased => {
                        return Err(CoreError::Unauthorized("device has been revoked"))
                    }
                    IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
                    IdemOutcome::Conflict => {
                        cid_conflict = true;
                        None
                    }
                    IdemOutcome::Miss => Some(key),
                }
            }
            None => None,
        };
        let step_seq = claims.step_seq;
        let key = IdemKey {
            scope: *claims.run_id.as_bytes(),
            step_seq,
            op: Op::Respond,
        };
        // A resume at an open wait (the Desktop after a restart) is a read:
        // the engine shows the same wait again and nothing moves. It is never
        // cached, so the person's answer at this step is not taken for "a
        // different response". The high-water check below still applies: a
        // resume of a wait that was already answered is stale.
        // As the engine decides it (`Engine::respond`, Case 1).
        let reshow = body.resume_state.is_some()
            && claims.is_awaiting_human()
            && claims.pending_wait.is_some();
        let mut wait_conflict = false;
        if !reshow {
            match self.idem.lookup(&key, &fp, now) {
                IdemOutcome::Hit(b) => return Ok(LiteResponse::replay(b.to_vec())),
                IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
                IdemOutcome::SeatErased => {
                    return Err(CoreError::Unauthorized("device has been revoked"))
                }
                IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
                IdemOutcome::Conflict => {
                    wait_conflict = true;
                }
                IdemOutcome::Miss => {}
            }
        }
        // Anything that was not a cached replay must still pass the token expiry check.
        tamma_brain_core::engine::Engine::check_resume_expiry(&claims, now, RETENTION_MS)?;
        if cid_conflict {
            return Err(CoreError::Conflict(
                "client_request_id reused with a different request",
            ));
        }
        if wait_conflict {
            self.signal(&seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::Conflict(
                "a different response was already submitted for this wait",
            ));
        }
        if self
            .idem
            .high_water(&key.scope, now)
            .map_err(|_| STORAGE_UNAVAILABLE)?
            .is_some_and(|h| h >= step_seq)
        {
            self.signal(&seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::StaleStep);
        }
        require_pinned_prompts(packs, &claims)?;
        let run_id = claims.run_id.to_string();
        let from = packs.engine.stage_id_of(&claims);
        let flow = run_events::FlowRef::of(&claims);
        let wait_id = claims.pending_wait.as_ref().map(|w| w.wait_id.clone());
        let mut advanced = match packs.engine.respond(claims, &body, now) {
            Ok(a) => a,
            Err(e) => {
                if matches!(e, CoreError::StaleStep | CoreError::Conflict(_)) {
                    self.signal(&seat, Signal::OutOfOrder, now)?;
                }
                return Err(e);
            }
        };
        if reshow {
            // Only the same wait may go back under the client's own token
            // without a high-water mark, cache entry or event: anything else
            // moved the run, so it is never sent this way.
            let same_wait = matches!(
                &advanced.response.decision,
                Decision::AwaitHuman(w) if Some(&w.wait_id) == wait_id.as_ref()
            );
            if !same_wait {
                return Err(CoreError::Internal(
                    "a resume at a wait did not show the same wait".into(),
                ));
            }
            // The same wait, under the client's own token: no step, no
            // cache entry and no event (the wait was recorded when it opened).
            advanced.response.run_token = body.run_token.clone();
            return Ok(LiteResponse::json_bytes(200, encode(&advanced.response)?));
        }
        self.pin_children(&run_id, &advanced, now)?;
        let out = encode(&advanced.response)?;
        let shared: Arc<[u8]> = Arc::from(out.clone());
        match self.idem.store(key, fp, shared.clone(), now) {
            IdemOutcome::Miss => {}
            IdemOutcome::Hit(existing) => return Ok(LiteResponse::replay(existing.to_vec())),
            IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
            IdemOutcome::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"))
            }
            IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
            IdemOutcome::Conflict => {
                return Err(CoreError::Conflict(
                    "a different response was already submitted for this wait",
                ))
            }
        }
        if let Some(k) = cid_key {
            let _ = self.idem.store(k, fp, shared, now);
        }
        self.note_head_of(packs, &advanced.response, now);
        self.record(
            run_events::on_respond(&run_id, &flow, &from, wait_id, &body, &advanced, now),
            now,
        );
        Ok(LiteResponse::json_bytes(200, out))
    }

    fn cancel_run(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let seat = ctx.seat_key();
        let body: CancelRunRequest = parse(&req.body)?;
        let claims = self.open(packs, &ctx, &body.run_token, now, true)?;
        if claims.is_terminal() {
            return Err(CoreError::InstanceFinished);
        }
        let step_seq = claims.step_seq;
        let key = IdemKey {
            scope: *claims.run_id.as_bytes(),
            step_seq,
            op: Op::Cancel,
        };
        let fp = sha256(&[&encode(&body)?]);
        match self.idem.lookup(&key, &fp, now) {
            IdemOutcome::Hit(b) => return Ok(LiteResponse::replay(b.to_vec())),
            IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
            IdemOutcome::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"))
            }
            IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
            IdemOutcome::Conflict => {
                self.signal(&seat, Signal::OutOfOrder, now)?;
                return Err(CoreError::Conflict("cancel request conflict"));
            }
            IdemOutcome::Miss => {}
        }
        if self
            .idem
            .high_water(&key.scope, now)
            .map_err(|_| STORAGE_UNAVAILABLE)?
            .is_some_and(|h| h >= step_seq)
        {
            self.signal(&seat, Signal::OutOfOrder, now)?;
            return Err(CoreError::StaleStep);
        }
        let run_id = claims.run_id.to_string();
        let from = packs.engine.stage_id_of(&claims);
        let flow = run_events::FlowRef::of(&claims);
        let advanced = packs.engine.cancel(claims, now)?;
        let out = encode(&advanced.response)?;
        match self.idem.store(key, fp, Arc::from(out.clone()), now) {
            IdemOutcome::Miss => {}
            IdemOutcome::Hit(existing) => return Ok(LiteResponse::replay(existing.to_vec())),
            IdemOutcome::Unavailable => return Err(STORAGE_UNAVAILABLE),
            IdemOutcome::SeatErased => {
                return Err(CoreError::Unauthorized("device has been revoked"))
            }
            IdemOutcome::RootClosed => return Err(CoreError::InstanceFinished),
            IdemOutcome::Conflict => return Err(CoreError::Conflict("cancel request conflict")),
        }
        self.note_head_of(packs, &advanced.response, now);
        self.record(
            run_events::on_cancel(&run_id, &flow, &from, &advanced, now),
            now,
        );
        Ok(LiteResponse::json_bytes(200, out))
    }

    fn run_events(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let body: RunEventsRequest = parse(&req.body)?;
        let claims = self.open(packs, &ctx, &body.run_token, now, true)?;
        let run_id = claims.run_id.to_string();
        Ok(LiteResponse::json(
            200,
            &RunEventsResponse {
                history_incomplete: false,
                run_context: None,
                protocol_version: claims.protocol_version().into(),
                events: self.store.events_after(&run_id, body.after_seq),
                run_id,
                workflow_version: claims.workflow_version.clone(),
            },
        ))
    }

    fn evaluate(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let body: EvaluateRequest = parse(&req.body)?;
        let claims = self.open(packs, &ctx, &body.run_token, now, false)?;
        Ok(LiteResponse::json(
            200,
            &packs.engine.evaluate(&claims, &body)?,
        ))
    }

    fn orc_decide(&self, packs: &LitePacks, req: &LiteRequest, now: u64) -> Res {
        let ctx = self.authed(req, now)?;
        let body: OrcDecideRequest = parse(&req.body)?;
        let claims = self.open(packs, &ctx, &body.run_token, now, false)?;
        Ok(LiteResponse::json(
            200,
            &packs.engine.orc_decide(&claims, &body)?,
        ))
    }
}
