//! State for the Tamma Desktop GitHub App: webhook replay ids, install
//! `state` nonces, installation → tenant bindings, repo → seat bindings and
//! the per-seat event queue.
//!
//! Only identifiers are stored: numeric GitHub ids, tenant/seat ids, and
//! queued events already reduced to ids
//! ([`tamma_brain_protocol::github::GitHubEvent`]). Never a payload body, a
//! title, a login or a token.
//!
//! [`InMemoryGitHubStore`] is correct for one replica; the Redis store in
//! `tamma-brain-redis` is shared by every replica. Both must pass
//! [`conformance`].
//!
//! # Queue
//!
//! Each seat has one queue of at most `cap` events, kept `ttl_ms`. Every
//! event gets a sequence number that only grows: `max(previous + 1, now_ms *
//! 1000)`, so it stays monotonic even after an idle queue expired and its
//! counter with it. A read with `cursor = c` first deletes every event with
//! `seq <= c` (the acknowledgement), then returns the oldest events after
//! it. When unacknowledged events are dropped (queue full, or older than
//! `ttl_ms`) the queue remembers the highest dropped `seq` (the gap marker)
//! until a cursor at or beyond it acknowledges it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

use crate::{util::is_valid_id, CoreError, CoreResult};

/// Install `state` nonces live this long.
pub const STATE_TTL_MS: u64 = 10 * 60_000;
/// A verified install waits this long for Desktop to confirm it.
pub const PENDING_TTL_MS: u64 = 10 * 60_000;
/// Webhook delivery ids are remembered this long (GitHub can redeliver a
/// delivery by hand for 3 days).
pub const DELIVERY_TTL_MS: u64 = 7 * 24 * 3_600_000;
/// A repo binding lapses this long after it was last made. Desktop renews
/// its bindings at start-up and daily, so an abandoned seat stops receiving
/// (and storing) events on its own.
pub const BINDING_TTL_MS: u64 = 30 * 24 * 3_600_000;
/// An installation link nobody used this long is removed: no Desktop made or
/// renewed a binding through it. Connecting again brings it back.
pub const LINK_IDLE_MS: u64 = 30 * 24 * 3_600_000;

/// A seat: tenant id + seat id (both pass [`is_valid_id`]).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SeatRef {
    pub tenant_id: String,
    pub seat_id: String,
}

impl SeatRef {
    pub fn new(tenant_id: &str, seat_id: &str) -> CoreResult<Self> {
        if !is_valid_id(tenant_id) || !is_valid_id(seat_id) {
            return Err(CoreError::BadRequest("invalid tenant or seat id".into()));
        }
        Ok(Self {
            tenant_id: tenant_id.into(),
            seat_id: seat_id.into(),
        })
    }

    /// `tenant/seat` (ids never contain `/`).
    pub fn key(&self) -> String {
        format!("{}/{}", self.tenant_id, self.seat_id)
    }

    pub fn parse(key: &str) -> Option<Self> {
        let (t, s) = key.split_once('/')?;
        Self::new(t, s).ok()
    }
}

/// Who linked an installation to a tenant (proved through GitHub at install
/// time). Kept so the binding can be audited and removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationLink {
    pub seat: SeatRef,
    /// Numeric GitHub user id of the installer.
    pub github_user_id: u64,
    pub linked_at_ms: u64,
    /// Repos of the installation that GitHub user could access when linking
    /// (or at the last "Redirect on update"). Seats of the tenant can bind
    /// only these: an outside collaborator on one repo of an org installation
    /// does not get the org's other repos. Empty with `own_account`.
    pub repo_ids: Vec<u64>,
    /// The installation is on the linking user's own personal account: they
    /// can access every repo in it, so no list is kept.
    pub own_account: bool,
}

/// When a tenant's link was last used, for the clean-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkUse {
    pub installation_id: u64,
    /// Who made the link.
    pub seat: SeatRef,
    pub linked_at_ms: u64,
    /// The last binding made or renewed through the link, once recorded.
    pub seen_ms: Option<u64>,
    /// The latest of linking, `seen_ms` and the renewal of a live binding.
    pub last_used_ms: u64,
}

impl LinkUse {
    pub fn is_idle(&self, now_ms: u64) -> bool {
        self.last_used_ms.saturating_add(LINK_IDLE_MS) <= now_ms
    }
}

/// What an install `state` was minted for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallState {
    pub seat: SeatRef,
    /// Desktop's loopback port, to hand the confirmation ticket back to it.
    pub return_port: Option<u16>,
}

/// A verified install waiting for the seat that started it to confirm it
/// (with the ticket only that Desktop received).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingLink {
    pub seat: SeatRef,
    pub installation_id: u64,
    pub github_user_id: u64,
    pub repo_ids: Vec<u64>,
    #[serde(default)]
    pub own_account: bool,
}

/// One queued event: its sequence number and the reduced event (JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub seq: u64,
    pub payload: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueRead {
    pub events: Vec<Queued>,
    /// Highest dropped, unacknowledged `seq` (0 = no gap).
    pub gap_seq: u64,
}

/// Queue limits.
#[derive(Debug, Clone, Copy)]
pub struct QueueLimits {
    pub cap: usize,
    pub ttl_ms: u64,
}

impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            cap: tamma_brain_protocol::github::QUEUE_CAP,
            ttl_ms: tamma_brain_protocol::github::QUEUE_TTL_MS,
        }
    }
}

/// The next sequence number after `prev` at `now_ms`.
pub fn next_seq(prev: u64, now_ms: u64) -> u64 {
    (prev + 1).max(now_ms.saturating_mul(1000))
}

/// Shared GitHub App state. Every method fails closed: an `Err` means the
/// operation may not have happened, and the caller answers `5xx`.
pub trait GitHubStore: Send + Sync {
    /// Record a webhook delivery id. `true` the first time, `false` for a
    /// replay.
    fn first_delivery(&self, delivery_id: &str, now_ms: u64) -> CoreResult<bool>;
    /// Forget a delivery id (processing failed; let GitHub redeliver it).
    fn forget_delivery(&self, delivery_id: &str) -> CoreResult<()>;

    /// Store an install `state` (by its SHA-256) for [`STATE_TTL_MS`].
    fn put_state(
        &self,
        state_sha256: &[u8; 32],
        state: &InstallState,
        now_ms: u64,
    ) -> CoreResult<()>;
    /// Consume an install `state`, once. Safe to retry after an ambiguous
    /// failure (the same call still gets it).
    fn take_state(&self, state_sha256: &[u8; 32], now_ms: u64) -> CoreResult<Option<InstallState>>;

    /// Store a verified install (by its ticket's SHA-256) for
    /// [`PENDING_TTL_MS`].
    fn put_pending(
        &self,
        ticket_sha256: &[u8; 32],
        pending: &PendingLink,
        now_ms: u64,
    ) -> CoreResult<()>;
    /// Consume a pending install, once (retry-safe like [`Self::take_state`]).
    fn take_pending(
        &self,
        ticket_sha256: &[u8; 32],
        now_ms: u64,
    ) -> CoreResult<Option<PendingLink>>;

    /// Whether any tenant linked the installation (a cheap check).
    fn has_links(&self, installation_id: u64) -> CoreResult<bool>;
    /// Link an installation to a tenant (replaces that tenant's earlier link,
    /// including its repo list). Repos that leave the tenant's list are
    /// unbound from the tenant's seats.
    fn link_installation(&self, installation_id: u64, link: &InstallationLink) -> CoreResult<()>;
    /// Whether `tenant_id` linked `installation_id`.
    fn is_linked(&self, installation_id: u64, tenant_id: &str) -> CoreResult<bool>;
    /// Whether the tenant's link to the installation allows `repo_id`.
    fn link_allows(&self, installation_id: u64, tenant_id: &str, repo_id: u64) -> CoreResult<bool>;
    /// Every tenant's link to the installation.
    fn installation_links(&self, installation_id: u64) -> CoreResult<Vec<InstallationLink>>;
    /// Installations linked to a tenant, ascending.
    fn tenant_installations(&self, tenant_id: &str) -> CoreResult<Vec<u64>>;

    /// Bind a repo of an installation to a seat, or renew the binding, for
    /// [`BINDING_TTL_MS`].
    fn bind_repo(
        &self,
        installation_id: u64,
        repo_id: u64,
        seat: &SeatRef,
        now_ms: u64,
    ) -> CoreResult<()>;
    /// Remove one seat's binding of a repo. `true` if it existed.
    fn unbind_repo(&self, installation_id: u64, repo_id: u64, seat: &SeatRef) -> CoreResult<bool>;
    /// Seats with a live binding to a repo of an installation.
    fn repo_seats(
        &self,
        installation_id: u64,
        repo_id: u64,
        now_ms: u64,
    ) -> CoreResult<Vec<SeatRef>>;
    /// Repos of the installation with a binding, ascending.
    fn bound_repos(&self, installation_id: u64) -> CoreResult<Vec<u64>>;
    /// Every seat with a live binding to any repo of the installation, plus
    /// every seat that linked it.
    fn installation_seats(&self, installation_id: u64, now_ms: u64) -> CoreResult<Vec<SeatRef>>;
    /// Remove every binding of these repos, and drop them from every link's
    /// repo list (they left the installation).
    fn remove_repos(&self, installation_id: u64, repo_ids: &[u64]) -> CoreResult<()>;
    /// Remove the installation: its tenant links and every repo binding.
    fn remove_installation(&self, installation_id: u64) -> CoreResult<()>;

    /// Append a reduced event to a seat's queue. Returns its `seq`.
    fn push(&self, seat: &SeatRef, payload: &str, now_ms: u64) -> CoreResult<u64>;
    /// Acknowledge everything up to `cursor`, then read up to `limit` events
    /// after it.
    fn read(&self, seat: &SeatRef, cursor: u64, limit: usize, now_ms: u64)
        -> CoreResult<QueueRead>;

    /// Account deletion, or disconnecting GitHub: drop the seat's queue, its
    /// repo bindings and any installation link it made. Other seats of the
    /// tenant were bound through that link, so their bindings to that
    /// installation go too. Idempotent.
    fn erase_seat(&self, seat: &SeatRef) -> CoreResult<()> {
        self.erase_seat_until(seat, u64::MAX)
    }
    /// [`Self::erase_seat`] as it was at `at_ms`: a link made later stays,
    /// with the bindings to its installation, and then the queue too.
    fn erase_seat_until(&self, seat: &SeatRef, at_ms: u64) -> CoreResult<()>;

    /// Every link, with when it was last used.
    fn link_uses(&self, now_ms: u64) -> CoreResult<Vec<LinkUse>>;
    /// Remove a link, and the tenant's bindings made through it, unless it was
    /// made again or used since `link` was read. Returns whether it was removed.
    fn remove_unused_link(&self, link: &LinkUse) -> CoreResult<bool>;
    /// Delete what no key expiry covers: queued events past their time in
    /// queues nobody reads, the numbers of repos nobody is bound to, and use
    /// times whose link is gone.
    fn sweep(&self, now_ms: u64) -> CoreResult<()>;

    /// Drop expired entries. Stores that expire them natively return 0.
    fn purge_expired(&self, _now_ms: u64) -> usize {
        0
    }
}

// ---------------------------------------------------------------------------
// In-memory store (single replica)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SeatQueue {
    /// `(seq, at_ms, payload)`, oldest first.
    items: VecDeque<(u64, u64, String)>,
    last_seq: u64,
    gap_seq: u64,
    touched_ms: u64,
}

impl SeatQueue {
    fn drop_expired(&mut self, now_ms: u64, ttl_ms: u64) {
        let cutoff = now_ms.saturating_sub(ttl_ms);
        while self.items.front().is_some_and(|(_, at, _)| *at < cutoff) {
            if let Some((seq, _, _)) = self.items.pop_front() {
                self.gap_seq = self.gap_seq.max(seq);
            }
        }
    }
}

#[derive(Default)]
struct Mem {
    deliveries: HashMap<String, u64>,
    states: HashMap<[u8; 32], (InstallState, u64)>,
    pendings: HashMap<[u8; 32], (PendingLink, u64)>,
    /// installation → tenant → link
    links: HashMap<u64, HashMap<String, InstallationLink>>,
    /// installation → tenant → last binding made or renewed
    seen: HashMap<u64, HashMap<String, u64>>,
    /// installation → repo → seat → binding expiry
    repos: HashMap<u64, HashMap<u64, BTreeMap<SeatRef, u64>>>,
    queues: HashMap<SeatRef, SeatQueue>,
}

/// Single-replica store.
pub struct InMemoryGitHubStore {
    inner: Mutex<Mem>,
    limits: QueueLimits,
    devices: Option<std::sync::Arc<dyn crate::auth::DeviceRegistry>>,
}

impl Default for InMemoryGitHubStore {
    fn default() -> Self {
        Self::new(QueueLimits::default())
    }
}

impl InMemoryGitHubStore {
    pub fn new(limits: QueueLimits) -> Self {
        Self {
            inner: Mutex::new(Mem::default()),
            limits,
            devices: None,
        }
    }

    pub fn with_devices(
        mut self,
        devices: std::sync::Arc<dyn crate::auth::DeviceRegistry>,
    ) -> Self {
        self.devices = Some(devices);
        self
    }

    fn is_seat_erased(&self, seat: &SeatRef) -> bool {
        self.devices
            .as_ref()
            .is_some_and(|d| d.seat_erased(&seat.tenant_id, &seat.seat_id))
    }

    fn mem(&self) -> std::sync::MutexGuard<'_, Mem> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl Mem {
    /// Remove a tenant's link and what was made through it.
    fn drop_link(&mut self, inst: u64, tenant: &str) {
        if let Some(repos) = self.repos.get_mut(&inst) {
            for seats in repos.values_mut() {
                seats.retain(|s, _| s.tenant_id != tenant);
            }
            repos.retain(|_, s| !s.is_empty());
        }
        self.repos.retain(|_, r| !r.is_empty());
        if let Some(l) = self.links.get_mut(&inst) {
            l.remove(tenant);
        }
        self.links.retain(|_, l| !l.is_empty());
        if let Some(s) = self.seen.get_mut(&inst) {
            s.remove(tenant);
        }
        self.seen.retain(|_, s| !s.is_empty());
    }
}

impl GitHubStore for InMemoryGitHubStore {
    fn first_delivery(&self, delivery_id: &str, now_ms: u64) -> CoreResult<bool> {
        let mut m = self.mem();
        if m.deliveries
            .get(delivery_id)
            .is_some_and(|exp| *exp > now_ms)
        {
            return Ok(false);
        }
        m.deliveries
            .insert(delivery_id.to_string(), now_ms + DELIVERY_TTL_MS);
        Ok(true)
    }

    fn forget_delivery(&self, delivery_id: &str) -> CoreResult<()> {
        self.mem().deliveries.remove(delivery_id);
        Ok(())
    }

    fn put_state(
        &self,
        state_sha256: &[u8; 32],
        state: &InstallState,
        now_ms: u64,
    ) -> CoreResult<()> {
        self.mem()
            .states
            .insert(*state_sha256, (state.clone(), now_ms + STATE_TTL_MS));
        Ok(())
    }

    fn take_state(&self, state_sha256: &[u8; 32], now_ms: u64) -> CoreResult<Option<InstallState>> {
        Ok(self
            .mem()
            .states
            .remove(state_sha256)
            .filter(|(_, exp)| *exp > now_ms)
            .map(|(s, _)| s))
    }

    fn put_pending(
        &self,
        ticket_sha256: &[u8; 32],
        pending: &PendingLink,
        now_ms: u64,
    ) -> CoreResult<()> {
        self.mem()
            .pendings
            .insert(*ticket_sha256, (pending.clone(), now_ms + PENDING_TTL_MS));
        Ok(())
    }

    fn take_pending(
        &self,
        ticket_sha256: &[u8; 32],
        now_ms: u64,
    ) -> CoreResult<Option<PendingLink>> {
        Ok(self
            .mem()
            .pendings
            .remove(ticket_sha256)
            .filter(|(_, exp)| *exp > now_ms)
            .map(|(p, _)| p))
    }

    fn has_links(&self, installation_id: u64) -> CoreResult<bool> {
        Ok(self
            .mem()
            .links
            .get(&installation_id)
            .is_some_and(|l| !l.is_empty()))
    }

    fn link_installation(&self, installation_id: u64, link: &InstallationLink) -> CoreResult<()> {
        let mut link = link.clone();
        link.repo_ids.sort_unstable();
        link.repo_ids.dedup();
        if link.own_account {
            link.repo_ids.clear();
        }
        let tenant = link.seat.tenant_id.clone();
        let mut m = self.mem();
        if self.is_seat_erased(&link.seat) {
            return Err(CoreError::Unauthorized("device has been revoked"));
        }
        if let Some(repos) = m.repos.get_mut(&installation_id) {
            // Repos the new link does not allow: unbind the tenant's seats.
            for (r, seats) in repos.iter_mut() {
                if !link.own_account && link.repo_ids.binary_search(r).is_err() {
                    seats.retain(|s, _| s.tenant_id != tenant);
                }
            }
            repos.retain(|_, s| !s.is_empty());
        }
        m.links
            .entry(installation_id)
            .or_default()
            .insert(tenant, link);
        Ok(())
    }

    fn link_allows(&self, installation_id: u64, tenant_id: &str, repo_id: u64) -> CoreResult<bool> {
        Ok(self
            .mem()
            .links
            .get(&installation_id)
            .and_then(|l| l.get(tenant_id))
            .is_some_and(|l| l.own_account || l.repo_ids.binary_search(&repo_id).is_ok()))
    }

    fn tenant_installations(&self, tenant_id: &str) -> CoreResult<Vec<u64>> {
        let mut v: Vec<u64> = self
            .mem()
            .links
            .iter()
            .filter(|(_, l)| l.contains_key(tenant_id))
            .map(|(i, _)| *i)
            .collect();
        v.sort_unstable();
        Ok(v)
    }

    fn installation_links(&self, installation_id: u64) -> CoreResult<Vec<InstallationLink>> {
        let mut v: Vec<InstallationLink> = self
            .mem()
            .links
            .get(&installation_id)
            .map(|l| l.values().cloned().collect())
            .unwrap_or_default();
        v.sort_by(|a, b| a.seat.cmp(&b.seat));
        Ok(v)
    }

    fn is_linked(&self, installation_id: u64, tenant_id: &str) -> CoreResult<bool> {
        Ok(self
            .mem()
            .links
            .get(&installation_id)
            .is_some_and(|t| t.contains_key(tenant_id)))
    }

    fn bind_repo(
        &self,
        installation_id: u64,
        repo_id: u64,
        seat: &SeatRef,
        now_ms: u64,
    ) -> CoreResult<()> {
        let mut m = self.mem();
        if self.is_seat_erased(seat) {
            return Err(CoreError::Unauthorized("device has been revoked"));
        }
        m.repos
            .entry(installation_id)
            .or_default()
            .entry(repo_id)
            .or_default()
            .insert(seat.clone(), now_ms + BINDING_TTL_MS);
        let linked = m
            .links
            .get(&installation_id)
            .is_some_and(|l| l.contains_key(&seat.tenant_id));
        if linked {
            m.seen
                .entry(installation_id)
                .or_default()
                .insert(seat.tenant_id.clone(), now_ms);
        }
        Ok(())
    }

    fn unbind_repo(&self, installation_id: u64, repo_id: u64, seat: &SeatRef) -> CoreResult<bool> {
        let mut m = self.mem();
        let Some(repos) = m.repos.get_mut(&installation_id) else {
            return Ok(false);
        };
        let removed = repos
            .get_mut(&repo_id)
            .is_some_and(|s| s.remove(seat).is_some());
        repos.retain(|_, s| !s.is_empty());
        if repos.is_empty() {
            m.repos.remove(&installation_id);
        }
        Ok(removed)
    }

    fn repo_seats(
        &self,
        installation_id: u64,
        repo_id: u64,
        now_ms: u64,
    ) -> CoreResult<Vec<SeatRef>> {
        Ok(self
            .mem()
            .repos
            .get(&installation_id)
            .and_then(|r| r.get(&repo_id))
            .map(|s| {
                s.iter()
                    .filter(|(_, exp)| **exp > now_ms)
                    .map(|(seat, _)| seat.clone())
                    .collect()
            })
            .unwrap_or_default())
    }

    fn bound_repos(&self, installation_id: u64) -> CoreResult<Vec<u64>> {
        let m = self.mem();
        let mut v: Vec<u64> = m
            .repos
            .get(&installation_id)
            .map(|r| r.keys().copied().collect())
            .unwrap_or_default();
        v.sort_unstable();
        Ok(v)
    }

    fn installation_seats(&self, installation_id: u64, now_ms: u64) -> CoreResult<Vec<SeatRef>> {
        let m = self.mem();
        let mut all = BTreeSet::new();
        if let Some(r) = m.repos.get(&installation_id) {
            all.extend(
                r.values()
                    .flatten()
                    .filter(|(_, exp)| **exp > now_ms)
                    .map(|(seat, _)| seat.clone()),
            );
        }
        if let Some(l) = m.links.get(&installation_id) {
            all.extend(l.values().map(|l| l.seat.clone()));
        }
        Ok(all.into_iter().collect())
    }

    fn remove_repos(&self, installation_id: u64, repo_ids: &[u64]) -> CoreResult<()> {
        let mut m = self.mem();
        if let Some(r) = m.repos.get_mut(&installation_id) {
            for id in repo_ids {
                r.remove(id);
            }
            if r.is_empty() {
                m.repos.remove(&installation_id);
            }
        }
        if let Some(links) = m.links.get_mut(&installation_id) {
            for l in links.values_mut() {
                l.repo_ids.retain(|r| !repo_ids.contains(r));
            }
        }
        Ok(())
    }

    fn remove_installation(&self, installation_id: u64) -> CoreResult<()> {
        let mut m = self.mem();
        m.repos.remove(&installation_id);
        m.links.remove(&installation_id);
        m.seen.remove(&installation_id);
        Ok(())
    }

    fn push(&self, seat: &SeatRef, payload: &str, now_ms: u64) -> CoreResult<u64> {
        let limits = self.limits;
        let mut m = self.mem();
        if self.is_seat_erased(seat) {
            return Ok(0);
        }
        let q = m.queues.entry(seat.clone()).or_default();
        let seq = next_seq(q.last_seq, now_ms);
        q.last_seq = seq;
        q.touched_ms = now_ms;
        q.items.push_back((seq, now_ms, payload.to_string()));
        q.drop_expired(now_ms, limits.ttl_ms);
        while q.items.len() > limits.cap {
            if let Some((s, _, _)) = q.items.pop_front() {
                q.gap_seq = q.gap_seq.max(s);
            }
        }
        Ok(seq)
    }

    fn read(
        &self,
        seat: &SeatRef,
        cursor: u64,
        limit: usize,
        now_ms: u64,
    ) -> CoreResult<QueueRead> {
        let ttl = self.limits.ttl_ms;
        let mut m = self.mem();
        let Some(q) = m.queues.get_mut(seat) else {
            return Ok(QueueRead::default());
        };
        while q.items.front().is_some_and(|(s, _, _)| *s <= cursor) {
            q.items.pop_front();
        }
        q.drop_expired(now_ms, ttl);
        if q.gap_seq != 0 && q.gap_seq <= cursor {
            q.gap_seq = 0;
        }
        Ok(QueueRead {
            events: q
                .items
                .iter()
                .take(limit)
                .map(|(seq, _, p)| Queued {
                    seq: *seq,
                    payload: p.clone(),
                })
                .collect(),
            gap_seq: q.gap_seq,
        })
    }

    fn erase_seat_until(&self, seat: &SeatRef, at_ms: u64) -> CoreResult<()> {
        let mut m = self.mem();
        let links = |m: &Mem, keep: bool| -> Vec<u64> {
            m.links
                .iter()
                .filter(|(_, l)| {
                    l.get(&seat.tenant_id).is_some_and(|l| {
                        (l.linked_at_ms > at_ms) == keep && (keep || &l.seat == seat)
                    })
                })
                .map(|(i, _)| *i)
                .collect()
        };
        let kept = links(&m, true);
        for inst in links(&m, false) {
            m.drop_link(inst, &seat.tenant_id);
        }
        for (inst, repos) in &mut m.repos {
            if kept.contains(inst) {
                continue;
            }
            for seats in repos.values_mut() {
                seats.remove(seat);
            }
            repos.retain(|_, s| !s.is_empty());
        }
        m.repos.retain(|_, r| !r.is_empty());
        if kept.is_empty() {
            m.queues.remove(seat);
        }
        m.states.retain(|_, (s, _)| &s.seat != seat);
        m.pendings.retain(|_, (p, _)| &p.seat != seat);
        Ok(())
    }

    fn link_uses(&self, now_ms: u64) -> CoreResult<Vec<LinkUse>> {
        let m = self.mem();
        let mut v = Vec::new();
        for (inst, links) in &m.links {
            for (tenant, l) in links {
                let seen_ms = m.seen.get(inst).and_then(|s| s.get(tenant)).copied();
                let renewed = m
                    .repos
                    .get(inst)
                    .into_iter()
                    .flat_map(|r| r.values().flatten())
                    .filter(|(s, exp)| &s.tenant_id == tenant && **exp > now_ms)
                    .map(|(_, exp)| exp.saturating_sub(BINDING_TTL_MS))
                    .max();
                v.push(LinkUse {
                    installation_id: *inst,
                    seat: l.seat.clone(),
                    linked_at_ms: l.linked_at_ms,
                    seen_ms,
                    last_used_ms: l
                        .linked_at_ms
                        .max(seen_ms.unwrap_or(0))
                        .max(renewed.unwrap_or(0)),
                });
            }
        }
        v.sort_by(|a, b| (a.installation_id, &a.seat).cmp(&(b.installation_id, &b.seat)));
        Ok(v)
    }

    fn remove_unused_link(&self, link: &LinkUse) -> CoreResult<bool> {
        let mut m = self.mem();
        let (inst, tenant) = (link.installation_id, link.seat.tenant_id.as_str());
        let seen = m.seen.get(&inst).and_then(|s| s.get(tenant));
        if seen.copied() != link.seen_ms
            || m.links
                .get(&inst)
                .and_then(|l| l.get(tenant))
                .map_or(true, |l| l.linked_at_ms != link.linked_at_ms)
        {
            return Ok(false);
        }
        m.drop_link(inst, tenant);
        Ok(true)
    }

    fn sweep(&self, now_ms: u64) -> CoreResult<()> {
        let ttl = self.limits.ttl_ms;
        for q in self.mem().queues.values_mut() {
            q.drop_expired(now_ms, ttl);
        }
        self.purge_expired(now_ms);
        Ok(())
    }

    fn purge_expired(&self, now_ms: u64) -> usize {
        let ttl = self.limits.ttl_ms;
        let mut m = self.mem();
        let before = m.deliveries.len() + m.states.len() + m.pendings.len() + m.queues.len();
        m.deliveries.retain(|_, exp| *exp > now_ms);
        m.states.retain(|_, (_, exp)| *exp > now_ms);
        m.pendings.retain(|_, (_, exp)| *exp > now_ms);
        // An idle queue expires whole, as its Redis keys do.
        m.queues
            .retain(|_, q| q.touched_ms.saturating_add(ttl) > now_ms);
        for repos in m.repos.values_mut() {
            for seats in repos.values_mut() {
                seats.retain(|_, exp| *exp > now_ms);
            }
            repos.retain(|_, s| !s.is_empty());
        }
        m.repos.retain(|_, r| !r.is_empty());
        before - (m.deliveries.len() + m.states.len() + m.pendings.len() + m.queues.len())
    }
}

/// Behaviour every [`GitHubStore`] must have. `now` is a realistic Unix ms
/// time; the store must use `limits` (cap ≤ 10 keeps this fast).
///
/// `advance(ms)` must move the store's notion of time forward for stores
/// that expire entries natively (Redis); in-memory stores ignore it and are
/// driven by the `now_ms` arguments alone.
pub fn conformance(store: &dyn GitHubStore, limits: QueueLimits, now: u64, advance: &dyn Fn(u64)) {
    let s1 = SeatRef::new("t-conf", "s-1").expect("seat");
    let s2 = SeatRef::new("t-conf", "s-2").expect("seat");
    let other = SeatRef::new("t-other", "s-9").expect("seat");

    // Deliveries are single-use until forgotten.
    let d = format!("conf-{now}");
    assert!(store.first_delivery(&d, now).expect("delivery"));
    assert!(!store.first_delivery(&d, now + 1).expect("delivery"));
    store.forget_delivery(&d).expect("forget");
    assert!(store.first_delivery(&d, now + 2).expect("delivery"));

    // States and pending links are single-use.
    let st = [7u8; 32];
    let state = InstallState {
        seat: s1.clone(),
        return_port: Some(43_210),
    };
    store.put_state(&st, &state, now).expect("state");
    assert_eq!(store.take_state(&st, now).expect("take"), Some(state));
    assert_eq!(store.take_state(&st, now).expect("take"), None);
    assert_eq!(store.take_state(&[8u8; 32], now).expect("take"), None);
    let pending = PendingLink {
        seat: s1.clone(),
        installation_id: 1,
        github_user_id: 2,
        repo_ids: vec![3, 4],
        own_account: false,
    };
    store.put_pending(&st, &pending, now).expect("pending");
    assert_eq!(store.take_pending(&st, now).expect("take"), Some(pending));
    assert_eq!(store.take_pending(&st, now).expect("take"), None);

    // Links are per tenant.
    let inst = 4_242;
    assert!(!store.is_linked(inst, "t-conf").expect("linked"));
    store
        .link_installation(
            inst,
            &InstallationLink {
                seat: s1.clone(),
                github_user_id: 99,
                linked_at_ms: now,
                repo_ids: vec![2, 1, 9, 1],
                own_account: false,
            },
        )
        .expect("link");
    assert!(store.is_linked(inst, "t-conf").expect("linked"));
    assert!(!store.is_linked(inst, "t-other").expect("linked"));
    assert_eq!(
        store.installation_links(inst).expect("links"),
        vec![InstallationLink {
            seat: s1.clone(),
            github_user_id: 99,
            linked_at_ms: now,
            repo_ids: vec![1, 2, 9],
            own_account: false,
        }]
    );
    assert!(store
        .installation_links(inst + 1)
        .expect("links")
        .is_empty());
    assert_eq!(
        store.tenant_installations("t-conf").expect("insts"),
        vec![inst]
    );
    assert!(store
        .tenant_installations("t-other")
        .expect("insts")
        .is_empty());
    // The link's repo list (sorted, deduplicated) decides what may be bound.
    assert!(store.link_allows(inst, "t-conf", 9).expect("allows"));
    assert!(!store.link_allows(inst, "t-conf", 3).expect("allows"));
    assert!(!store.link_allows(inst, "t-other", 9).expect("allows"));

    // Repo bindings.
    store.bind_repo(inst, 1, &s1, now).expect("bind");
    store.bind_repo(inst, 1, &s2, now).expect("bind");
    store.bind_repo(inst, 1, &s2, now).expect("bind again");
    store.bind_repo(inst, 2, &s2, now).expect("bind");
    let mut seats = store.repo_seats(inst, 1, now).expect("seats");
    seats.sort();
    assert_eq!(seats, vec![s1.clone(), s2.clone()]);
    assert!(store.repo_seats(inst, 3, now).expect("seats").is_empty());
    // A binding lapses after BINDING_TTL_MS unless renewed.
    assert!(store
        .repo_seats(inst, 2, now + BINDING_TTL_MS + 1)
        .expect("seats")
        .is_empty());
    store
        .bind_repo(inst, 2, &s2, now + BINDING_TTL_MS)
        .expect("renew");
    assert_eq!(
        store
            .repo_seats(inst, 2, now + BINDING_TTL_MS + 1)
            .expect("seats"),
        vec![s2.clone()]
    );
    assert!(store.unbind_repo(inst, 1, &s1).expect("unbind"));
    assert!(!store.unbind_repo(inst, 1, &s1).expect("unbind"));
    assert_eq!(
        store.repo_seats(inst, 1, now).expect("seats"),
        vec![s2.clone()]
    );
    let mut all = store.installation_seats(inst, now).expect("seats");
    all.sort();
    assert_eq!(all, vec![s1.clone(), s2.clone()]);
    store.remove_repos(inst, &[2]).expect("remove");
    assert!(!store.link_allows(inst, "t-conf", 2).expect("allows"));
    assert!(store.link_allows(inst, "t-conf", 1).expect("allows"));
    assert!(store.has_links(inst).expect("has"));
    assert!(!store.has_links(inst + 1).expect("has"));
    // A shorter repo list on re-link unbinds the tenant's seats from the
    // dropped repos (the other tenant's binding stays).
    store.bind_repo(inst, 9, &s2, now).expect("bind");
    store.bind_repo(inst, 9, &other, now).expect("bind");
    store
        .link_installation(
            inst,
            &InstallationLink {
                seat: s1.clone(),
                github_user_id: 99,
                linked_at_ms: now,
                repo_ids: vec![1],
                own_account: false,
            },
        )
        .expect("relink");
    assert!(!store.link_allows(inst, "t-conf", 9).expect("allows"));
    assert_eq!(
        store.repo_seats(inst, 9, now).expect("seats"),
        vec![other.clone()]
    );
    assert_eq!(
        store.repo_seats(inst, 1, now).expect("seats"),
        vec![s2.clone()]
    );
    assert!(store.unbind_repo(inst, 9, &other).expect("unbind"));
    assert!(store.repo_seats(inst, 2, now).expect("seats").is_empty());
    assert_eq!(
        store.repo_seats(inst, 1, now).expect("seats"),
        vec![s2.clone()]
    );
    store.remove_installation(inst).expect("remove");
    assert!(store.repo_seats(inst, 1, now).expect("seats").is_empty());
    assert!(!store.is_linked(inst, "t-conf").expect("linked"));
    assert!(store
        .tenant_installations("t-conf")
        .expect("insts")
        .is_empty());
    assert!(store
        .installation_seats(inst, now)
        .expect("seats")
        .is_empty());

    // Queue: order, monotonic seq, ack by cursor, isolation.
    let a = store.push(&s1, r#"{"n":1}"#, now).expect("push");
    let b = store.push(&s1, r#"{"n":2}"#, now).expect("push");
    assert!(b > a && a >= now * 1000);
    store.push(&other, r#"{"n":"x"}"#, now).expect("push");
    let r = store.read(&s1, 0, 10, now).expect("read");
    assert_eq!(r.gap_seq, 0);
    assert_eq!(
        r.events
            .iter()
            .map(|e| e.payload.as_str())
            .collect::<Vec<_>>(),
        vec![r#"{"n":1}"#, r#"{"n":2}"#]
    );
    let r = store.read(&s1, a, 10, now).expect("read");
    assert_eq!(r.events.len(), 1);
    assert_eq!(r.events[0].seq, b);
    // Acknowledged events are gone even for an older cursor.
    assert_eq!(store.read(&s1, 0, 10, now).expect("read").events.len(), 1);
    assert!(store.read(&s1, b, 10, now).expect("read").events.is_empty());
    assert_eq!(
        store.read(&other, 0, 10, now).expect("read").events.len(),
        1
    );
    assert!(store.read(&s2, 0, 10, now).expect("read").events.is_empty());
    // `limit` bounds a read.
    for i in 0..3 {
        store.push(&s2, &format!("{i}"), now).expect("push");
    }
    assert_eq!(store.read(&s2, 0, 2, now).expect("read").events.len(), 2);

    // Cap: the oldest are dropped and a gap is reported until acknowledged.
    let mut seqs = Vec::new();
    for i in 0..limits.cap + 2 {
        seqs.push(store.push(&s1, &format!("c{i}"), now + 1).expect("push"));
    }
    let r = store.read(&s1, b, limits.cap + 10, now + 1).expect("read");
    assert_eq!(r.events.len(), limits.cap);
    assert_eq!(r.gap_seq, seqs[1]);
    assert_eq!(r.events[0].seq, seqs[2]);
    let r = store.read(&s1, seqs[1], 1, now + 1).expect("read");
    assert_eq!(r.gap_seq, 0, "a cursor at the gap acknowledges it");
    let last = *seqs.last().expect("seqs");
    assert!(store
        .read(&s1, last, 10, now + 1)
        .expect("read")
        .events
        .is_empty());

    // Age: events older than ttl are dropped (with a gap).
    let old = store.push(&s2, "old", now + 2).expect("push");
    advance(limits.ttl_ms / 2);
    let fresh = store
        .push(&s2, "fresh", now + 2 + limits.ttl_ms / 2)
        .expect("push");
    advance(limits.ttl_ms / 2 + 10);
    let later = now + 2 + limits.ttl_ms + 10;
    let r = store.read(&s2, 0, 10, later).expect("read");
    assert_eq!(
        r.events
            .iter()
            .map(|e| e.payload.as_str())
            .collect::<Vec<_>>(),
        vec!["fresh"]
    );
    assert!(r.gap_seq >= old && r.gap_seq < fresh);
    // A later push still gets a larger seq.
    assert!(store.push(&s2, "next", later).expect("push") > fresh);

    // Erase removes the seat's queue, bindings and links, and what its tenant
    // bound through those links.
    store.bind_repo(inst, 5, &s1, now).expect("bind");
    store.bind_repo(inst, 5, &s2, now).expect("bind");
    store.bind_repo(inst, 5, &other, now).expect("bind");
    store
        .link_installation(
            inst,
            &InstallationLink {
                seat: s1.clone(),
                github_user_id: 99,
                linked_at_ms: later,
                repo_ids: vec![5],
                own_account: false,
            },
        )
        .expect("link");
    store.push(&s1, "bye", later).expect("push");
    // As of a time before the link was made: it stays, and all through it.
    store.erase_seat_until(&s1, later - 1).expect("erase");
    assert!(store.is_linked(inst, "t-conf").expect("linked"));
    assert_eq!(store.repo_seats(inst, 5, now).expect("seats").len(), 3);
    assert_eq!(store.read(&s1, 0, 1, later).expect("read").events.len(), 1);
    store.erase_seat(&s1).expect("erase");
    store.erase_seat(&s1).expect("erase is idempotent");
    assert!(store
        .read(&s1, 0, 10, later)
        .expect("read")
        .events
        .is_empty());
    // The colleague was bound through the erased link; the other tenant has
    // its own.
    assert_eq!(
        store.repo_seats(inst, 5, now).expect("seats"),
        vec![other.clone()]
    );
    assert_eq!(store.bound_repos(inst).expect("bound"), vec![5]);
    assert!(store.unbind_repo(inst, 5, &other).expect("unbind"));
    assert!(store.bound_repos(inst).expect("bound").is_empty());
    assert!(!store.is_linked(inst, "t-conf").expect("linked"));
    assert!(store
        .tenant_installations("t-conf")
        .expect("insts")
        .is_empty());
    assert!(!store
        .read(&s2, 0, 10, later)
        .expect("read")
        .events
        .is_empty());

    // On the linking user's own account no repo list is kept, and every
    // repo may be bound. A list afterwards unbinds what it leaves out.
    let own = InstallationLink {
        seat: s1.clone(),
        github_user_id: 99,
        linked_at_ms: now,
        repo_ids: vec![5, 6],
        own_account: true,
    };
    store.erase_seat(&s2).expect("erase");
    store.link_installation(inst, &own).expect("link");
    let links = store.installation_links(inst).expect("links");
    assert!(links[0].own_account && links[0].repo_ids.is_empty());
    assert!(store.link_allows(inst, "t-conf", 77).expect("allows"));
    assert!(!store.link_allows(inst, "t-other", 77).expect("allows"));
    store.bind_repo(inst, 77, &s2, now).expect("bind");
    store.link_installation(inst, &own).expect("link again");
    assert_eq!(store.repo_seats(inst, 77, now).expect("seats").len(), 1);
    let listed = InstallationLink {
        own_account: false,
        ..own.clone()
    };
    store.link_installation(inst, &listed).expect("link");
    assert!(store.repo_seats(inst, 77, now).expect("seats").is_empty());
    assert!(!store.link_allows(inst, "t-conf", 77).expect("allows"));

    // A link is idle LINK_IDLE_MS after it was made or last bound through.
    let uses = |at: u64| -> LinkUse {
        store
            .link_uses(at)
            .expect("uses")
            .into_iter()
            .find(|u| u.installation_id == inst && u.seat.tenant_id == "t-conf")
            .expect("link")
    };
    let day = 24 * 3_600_000;
    let used = now + 3 * day;
    store.bind_repo(inst, 5, &s2, used).expect("bind");
    let stale = uses(used);
    assert_eq!((stale.linked_at_ms, stale.last_used_ms), (now, used));
    // Unbinding the last repo (a project was closed) does not age the link.
    assert!(store.unbind_repo(inst, 5, &s2).expect("unbind"));
    assert_eq!(uses(used).last_used_ms, used);
    assert!(!uses(used).is_idle(used + LINK_IDLE_MS - 1));
    assert!(uses(used).is_idle(used + LINK_IDLE_MS));
    // Used again since it was read: it stays.
    store.bind_repo(inst, 5, &s2, used + 1).expect("bind");
    assert!(!store.remove_unused_link(&stale).expect("kept"));
    assert!(store.is_linked(inst, "t-conf").expect("linked"));
    // Made again since it was read: it stays.
    let stale = uses(used);
    store
        .link_installation(
            inst,
            &InstallationLink {
                linked_at_ms: used + 2,
                ..listed.clone()
            },
        )
        .expect("link");
    assert!(!store.remove_unused_link(&stale).expect("kept"));
    let current = uses(used);
    assert_eq!(store.repo_seats(inst, 5, used).expect("seats").len(), 1);
    assert!(store.remove_unused_link(&current).expect("removed"));
    assert!(store.repo_seats(inst, 5, used).expect("seats").is_empty());
    assert!(!store.remove_unused_link(&current).expect("already gone"));
    assert!(!store.is_linked(inst, "t-conf").expect("linked"));
    assert!(!store.link_allows(inst, "t-conf", 5).expect("allows"));
    assert!(store
        .tenant_installations("t-conf")
        .expect("insts")
        .is_empty());

    // A sweep drops expired events of a queue nobody reads, with a gap.
    let s3 = SeatRef::new("t-conf", "s-3").expect("seat");
    let old = store.push(&s3, "old", later).expect("push");
    advance(limits.ttl_ms / 2);
    let mid = later + limits.ttl_ms / 2;
    let fresh = store.push(&s3, "fresh", mid).expect("push");
    store.sweep(mid).expect("sweep");
    assert_eq!(store.read(&s3, 0, 10, mid).expect("read").events.len(), 2);
    advance(limits.ttl_ms / 2 + 10);
    let at = later + limits.ttl_ms + 10;
    store.sweep(at).expect("sweep");
    // Read as of the earlier time: only the sweep can have dropped it.
    let r = store.read(&s3, 0, 10, mid).expect("read");
    assert_eq!(
        r.events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![fresh]
    );
    assert_eq!(r.gap_seq, old);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000_000;

    #[test]
    fn in_memory_store_conforms() {
        let limits = QueueLimits {
            cap: 5,
            ttl_ms: 60_000,
        };
        conformance(&InMemoryGitHubStore::new(limits), limits, NOW, &|_| {});
    }

    #[test]
    fn states_and_deliveries_expire() {
        let s = InMemoryGitHubStore::default();
        let seat = SeatRef::new("t", "s").expect("seat");
        s.put_state(
            &[1; 32],
            &InstallState {
                seat,
                return_port: None,
            },
            NOW,
        )
        .expect("put");
        assert_eq!(
            s.take_state(&[1; 32], NOW + STATE_TTL_MS).expect("take"),
            None
        );
        assert!(s.first_delivery("d", NOW).expect("d"));
        assert!(s.first_delivery("d", NOW + DELIVERY_TTL_MS).expect("d"));
        assert!(s.purge_expired(NOW + 2 * DELIVERY_TTL_MS) >= 1);
    }

    #[test]
    fn seat_refs_are_validated() {
        assert!(SeatRef::new("t/x", "s").is_err());
        assert!(SeatRef::new("t", "").is_err());
        let s = SeatRef::new("t-1", "s:2").expect("seat");
        assert_eq!(SeatRef::parse(&s.key()), Some(s));
        assert_eq!(SeatRef::parse("nope"), None);
    }

    #[test]
    fn seq_is_monotonic_and_time_based() {
        assert_eq!(next_seq(0, NOW), NOW * 1000);
        assert_eq!(next_seq(NOW * 1000, NOW), NOW * 1000 + 1);
        assert_eq!(next_seq(NOW * 1000 + 5, NOW - 1), NOW * 1000 + 6);
        // Fits a double exactly (Redis Lua numbers) for centuries.
        assert!(next_seq(0, 9_000_000_000_000) < (1u64 << 53));
    }
}
