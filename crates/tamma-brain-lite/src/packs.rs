//! The packs a seat runs, read from the flow store
//! ([`tamma_brain_core::flow_store`]) as they are needed.
//!
//! * New runs start on the newest version of each pack that is not newer than
//!   its active one, whose requirements this gateway meets, and that loads.
//! * A run stays on the version it started on, whatever is active by then.
//! * A version that cannot be loaded is skipped. A file that is not the one
//!   the index lists is a bad download, and never skipped for an older one:
//!   a reader that was serving keeps its last good set until it can be read,
//!   and one that was not starts nothing of that pack.
//! * When the index cannot be read or trusted, the last good one stays.
//! * What failed is tried again after a few seconds, not at every request.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    rc::Rc,
    sync::Arc,
};

use serde::Serialize;
use tamma_brain_core::{
    catalog::ENGINE_VERSION,
    engine::Engine,
    flow_holds::{verify_holds, Hold, TrustedHolds, HOLDS_FILE, MAX_HOLDS_FILE_BYTES},
    flow_store::{
        verify_index, IndexedVersion, Seen, Trusted, INDEX_FILE, MAX_INDEX_BYTES, MAX_VERSION_BYTES,
    },
    pack::{CompiledPack, PlaybookRegistry},
    requires::GATEWAY_VERSION,
    CoreError, CoreResult,
};
use tamma_brain_protocol::{LITE_FLOWS_PATH, LITE_START_PATH, LITE_WORKFLOW_CATALOG_PATH};

use crate::{
    http::{LiteRequest, LiteResponse},
    settings::LiteSettings,
    storage::SeatStorage,
};

/// This store's `target`.
pub const TARGET: &str = "lite";
const REFRESH_MS: u64 = 60_000;
const RETRY_MS: u64 = 10_000;
pub(crate) const UNAVAILABLE: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 30_000,
};
/// What a start of a workflow the index turns off answers, and why the
/// catalog lists it as unavailable. Names nothing about the flow.
pub const WORKFLOW_DISABLED: &str = "This workflow is not available right now.";

/// Reads a store: an R2 bucket, or a folder or map in tests and tools.
/// The error a [`StoreReader`] gives for an object over its size limit.
pub fn too_large(key: &str, max: usize) -> String {
    format!("{key}{TOO_LARGE} {max} bytes")
}

/// What [`too_large`] errors contain.
pub const TOO_LARGE: &str = " is larger than";

pub trait StoreReader {
    /// The object at `key`, or `None` if there is none. One over `max` bytes
    /// is an error, found before reading it where possible.
    fn get(&self, key: &str, max: usize) -> impl Future<Output = Result<Option<Vec<u8>>, String>>;
}

/// What a request needs from the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// Nothing: it only reads or writes the seat.
    Nothing,
    /// The versions new runs start on.
    NewRun,
    /// The version a run is pinned to, `pack_id@version`.
    Run(String),
}

impl Need {
    /// What `req` needs. Its run token is only opened to find the version;
    /// the seat service checks it as ever.
    pub fn of(req: &LiteRequest, settings: &LiteSettings) -> Self {
        #[derive(serde::Deserialize)]
        struct Body {
            run_token: String,
        }
        match req.path.as_str() {
            "/v1/workflows/start"
            | LITE_START_PATH
            | LITE_FLOWS_PATH
            | LITE_WORKFLOW_CATALOG_PATH => Self::NewRun,
            // Read from the seat's storage alone.
            "/v1/workflows/events" => Self::Nothing,
            p if p.starts_with("/v1/workflows/") || p == "/v1/orc/decide" => {
                // Only a body the seat service will take: one that names a
                // key twice is refused there, and picks no version here.
                let body: Option<Body> = tamma_brain_protocol::refuse_duplicate_keys(&req.body)
                    .ok()
                    .and_then(|()| serde_json::from_slice(&req.body).ok());
                let claims = body.and_then(|b| {
                    let codec = settings.token_codec().ok()?;
                    codec.open_unchecked_expiry(&b.run_token).ok()
                });
                claims.map_or(Self::Nothing, |c| Self::Run(c.pack_version))
            }
            _ => Self::Nothing,
        }
    }
}

/// The engine for one request.
pub struct LitePacks {
    pub engine: Engine,
    /// A pack could not be read: a workflow that is not here may be in it.
    pub incomplete: bool,
    /// The last trusted holds document, if one has ever been read.
    pub holds: Option<Rc<TrustedHolds>>,
    /// `(pack_id, workflow_id)` that the trusted index turns off for new
    /// runs (`workflows.<id>.enabled: false`).
    pub disabled: BTreeSet<(String, String)>,
}

impl LitePacks {
    /// Whether the index turns `workflow_id` off in `pack_id`.
    pub fn is_disabled(&self, pack_id: &str, workflow_id: &str) -> bool {
        self.disabled
            .contains(&(pack_id.to_string(), workflow_id.to_string()))
    }
}

/// A listed version, read and checked.
#[derive(Clone)]
enum Loaded {
    Runs(CompiledPack),
    /// It needs a newer gateway (`>=X.Y.Z`): its runs wait for an upgrade.
    Waits(String),
    /// It serves protocol v1, which Lite never does: no run is on it.
    OtherProtocol,
    /// This gateway cannot load it at all.
    Broken,
}

/// The versions new runs start on.
#[derive(Clone, Default)]
struct Chosen {
    /// The index they were chosen from.
    index: String,
    channel: String,
    seq: u64,
    commit: String,
    /// A pack could not be read, and is not in `active`.
    incomplete: bool,
    /// `pack_id@version`, one for each pack that has any.
    active: Vec<String>,
    /// The active version of a pack of which no version runs here yet.
    waiting: Option<String>,
}

/// What new runs start on now, as `GET /v1/lite/flows` answers it: always
/// the versions chosen from the index named here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlowsStatus {
    pub channel: String,
    pub seq: u64,
    pub commit: String,
    /// The version each pack's new runs start on.
    pub packs: BTreeMap<String, String>,
    /// Flow ids new runs may not start on, by tier (`brain`, `lite`), from
    /// the signed holds document. Omitted when none are held.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub held: BTreeMap<String, BTreeMap<String, Hold>>,
}

/// One seat object's (or isolate's) view of the store.
#[derive(Default)]
pub struct PackCache {
    trusted: RefCell<Option<Rc<Trusted>>>,
    checked_at: Cell<u64>,
    /// By tag and file hash, which is why an entry is always good.
    loaded: RefCell<HashMap<(String, String), Loaded>>,
    /// When to try an object again that could not be read, by its path.
    failed: RefCell<HashMap<String, u64>>,
    chosen: RefCell<Option<Chosen>>,
    built: RefCell<Option<Rc<LitePacks>>>,
    holds: RefCell<Option<Rc<TrustedHolds>>>,
    holds_checked_at: Cell<Option<u64>>,
}

impl PackCache {
    /// The engine with what `need` takes. `log` gets one line for each thing
    /// that is wrong: ids, versions and reasons, never content.
    pub async fn get(
        &self,
        reader: &impl StoreReader,
        settings: &LiteSettings,
        store: &dyn SeatStorage,
        need: &Need,
        now: u64,
        log: &dyn Fn(&str),
    ) -> CoreResult<Rc<LitePacks>> {
        if *need != Need::Nothing {
            let from = Source {
                reader,
                settings,
                store,
                now,
                log,
            };
            let trusted = self.index(&from).await?;
            match need {
                Need::Run(tag) => {
                    // Not listed: the seat service says that it is not there.
                    if let Some(v) = trusted.index.find(tag) {
                        self.load(&from, tag, v).await.ok_or(UNAVAILABLE)?;
                    }
                }
                _ => {
                    self.choose(&from, trusted).await?;
                    self.refresh_holds(&from).await;
                }
            }
        }
        self.engine(settings, now)
    }

    /// Whether `path` failed a moment ago.
    fn waits(&self, path: &str, now: u64) -> bool {
        self.failed.borrow().get(path).is_some_and(|t| now < *t)
    }

    /// The trusted index, read again at most once a minute.
    async fn index<R: StoreReader>(&self, from: &Source<'_, R>) -> CoreResult<Rc<Trusted>> {
        let (path, now) = (from.path(INDEX_FILE), from.now);
        let current = self.trusted.borrow().clone();
        if let Some(c) = current {
            if now.saturating_sub(self.checked_at.get()) < REFRESH_MS {
                return Ok(c);
            }
            // Set before waiting, so that one request reads it for all.
            self.checked_at.set(now);
        } else if self.waits(&path, now) {
            return Err(UNAVAILABLE);
        }
        let read = read_index(from, &path).await;
        // Another request may have trusted one meanwhile.
        let current = self.trusted.borrow().clone();
        match read {
            Ok(t) => {
                self.checked_at.set(now);
                if let Some(c) = current.filter(|c| c.sha256 == t.sha256) {
                    return Ok(c);
                }
                let t = Rc::new(t);
                *self.trusted.borrow_mut() = Some(t.clone());
                *self.built.borrow_mut() = None;
                Ok(t)
            }
            Err(e) => {
                (from.log)(&format!("flow index not refreshed: {e}"));
                self.failed.borrow_mut().insert(path, now + RETRY_MS);
                current.ok_or(UNAVAILABLE)
            }
        }
    }

    /// Read the holds document again, at most once a minute. If it cannot be
    /// read or trusted, the last trusted one stays; if there never was one,
    /// nothing is held (the Brain gateway refuses its own starts then).
    async fn refresh_holds<R: StoreReader>(&self, from: &Source<'_, R>) {
        let now = from.now;
        // Before any await: a fresh instance holds what the seat kept, so a
        // request that overtakes the first read cannot start a held flow.
        self.keep_holds(from);
        if self
            .holds_checked_at
            .get()
            .is_some_and(|t| now.saturating_sub(t) < REFRESH_MS)
        {
            return;
        }
        let path = from.path(HOLDS_FILE);
        let read = read_holds(from, &path).await;
        // Only once a read ended: until then each request reads for itself.
        self.holds_checked_at.set(Some(now));
        match read {
            Ok(Some(t)) => {
                let same = self
                    .holds
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.sha256 == t.sha256);
                if !same {
                    (from.log)(&format!("flow holds: seq {}", t.holds.seq));
                    *self.holds.borrow_mut() = Some(Rc::new(t));
                    *self.built.borrow_mut() = None;
                }
            }
            // No document is the usual case: nothing held. Gone after one
            // was trusted, the last stays; lifting takes a newer document.
            Ok(None) if self.holds.borrow().is_some() => (from.log)(&format!(
                "flow holds: {path} not found; the last trusted copy stays"
            )),
            Ok(None) => self.keep_holds(from),
            Err(e) => {
                (from.log)(&format!("flow holds not refreshed: {e}"));
                self.keep_holds(from);
            }
        }
    }

    /// With nothing trusted in memory, the seat's kept copy.
    fn keep_holds<R>(&self, from: &Source<'_, R>) {
        if self.holds.borrow().is_some() {
            return;
        }
        if let Some(t) = kept_holds(from) {
            (from.log)(&format!("flow holds: kept seq {}", t.holds.seq));
            *self.holds.borrow_mut() = Some(Rc::new(t));
            *self.built.borrow_mut() = None;
        }
    }

    /// Read and check one version, once. `None` when it cannot be read, or
    /// is not the file it has to be.
    async fn load<R: StoreReader>(
        &self,
        from: &Source<'_, R>,
        tag: &str,
        v: &IndexedVersion,
    ) -> Option<Loaded> {
        let key = (tag.to_string(), v.sha256.clone());
        if let Some(l) = self.loaded.borrow().get(&key) {
            return Some(l.clone());
        }
        let path = from.path(&v.path);
        if self.waits(&path, from.now) {
            return None;
        }
        let bytes = match read_version(from, &path, tag, v).await {
            Ok(b) => b,
            Err(e) => {
                (from.log)(&format!("{tag} not loaded: {e}"));
                let again = from.now + RETRY_MS;
                self.failed.borrow_mut().insert(path, again);
                return None;
            }
        };
        let (loaded, note) = match compile(tag, &bytes, from.settings.engine_cap) {
            Ok(Loaded::Waits(g)) => {
                let note = format!("needs gateway {g}; its runs wait for an upgrade");
                (Loaded::Waits(g), Some(note))
            }
            Ok(Loaded::OtherProtocol) => {
                let note = "skipped: Lite packs must be v2 only".to_string();
                (Loaded::OtherProtocol, Some(note))
            }
            Ok(l) => (l, None),
            Err(e) => (Loaded::Broken, Some(format!("skipped: {e}"))),
        };
        if let Some(n) = note {
            (from.log)(&format!("{tag} {n}"));
        }
        self.loaded.borrow_mut().insert(key, loaded.clone());
        *self.built.borrow_mut() = None;
        Some(loaded)
    }

    /// Choose what new runs start on, once for each index. While a file of it
    /// cannot be read, an earlier choice stays.
    async fn choose<R: StoreReader>(
        &self,
        from: &Source<'_, R>,
        mut trusted: Rc<Trusted>,
    ) -> CoreResult<()> {
        loop {
            let done = |c: &Chosen| c.index == trusted.sha256 && !c.incomplete;
            if self.chosen.borrow().as_ref().is_some_and(done) {
                return Ok(());
            }
            let c = self.choice(from, &trusted).await;
            // Another request may have trusted a newer index meanwhile. Its
            // choice must not be undone by one from this index.
            let newest = self.trusted.borrow().clone();
            match newest {
                Some(n) if n.sha256 != trusted.sha256 => trusted = n,
                _ => return self.take(from, c),
            }
        }
    }

    fn take<R: StoreReader>(&self, from: &Source<'_, R>, c: Chosen) -> CoreResult<()> {
        let before = self.chosen.borrow().clone();
        if c.incomplete && before.as_ref().is_some_and(|b| !b.incomplete) {
            return Ok(()); // The last good set stays.
        }
        if c.active.is_empty() && c.waiting.is_none() {
            return Err(UNAVAILABLE);
        }
        let same = |b: &Chosen| (&b.index, &b.active) == (&c.index, &c.active);
        if !before.as_ref().is_some_and(same) {
            let on = c.active.join(", ");
            (from.log)(&format!("flows: seq {}, new runs on {on}", c.seq));
        }
        *self.chosen.borrow_mut() = Some(c);
        *self.built.borrow_mut() = None;
        Ok(())
    }

    async fn choice<R: StoreReader>(&self, from: &Source<'_, R>, trusted: &Trusted) -> Chosen {
        let engine = from
            .settings
            .engine_cap
            .map_or(ENGINE_VERSION, |c| c.min(ENGINE_VERSION));
        let mut out = Chosen {
            index: trusted.sha256.clone(),
            channel: trusted.index.channel.clone(),
            seq: trusted.index.seq,
            commit: trusted.index.commit.clone(),
            ..Chosen::default()
        };
        'packs: for (id, flow) in &trusted.index.flows {
            for v in flow.candidates(engine, GATEWAY_VERSION) {
                let tag = format!("{id}@{v}");
                match self.load(from, &tag, &flow.versions[v]).await {
                    Some(Loaded::Runs(_)) => {
                        out.active.push(tag);
                        continue 'packs;
                    }
                    Some(_) => {}
                    None => {
                        out.incomplete = true;
                        continue 'packs;
                    }
                }
            }
            // What the active version waits for, to say it to clients.
            let tag = format!("{id}@{}", flow.active);
            match self.load(from, &tag, &flow.versions[&flow.active]).await {
                Some(Loaded::Waits(_)) => out.waiting = out.waiting.or(Some(tag)),
                Some(_) => (from.log)(&format!("{id}: no version can run here")),
                None => out.incomplete = true,
            }
        }
        out
    }

    fn engine(&self, settings: &LiteSettings, now: u64) -> CoreResult<Rc<LitePacks>> {
        if let Some(b) = &*self.built.borrow() {
            return Ok(b.clone());
        }
        let chosen = self.chosen.borrow().clone().unwrap_or_default();
        let trusted = self.trusted.borrow().clone();
        let (mut active, mut pinned) = (Vec::new(), Vec::new());
        let mut waits = BTreeMap::new();
        for ((tag, sha), l) in &*self.loaded.borrow() {
            // Only what the index lists: it alone vouches for a version.
            let listed = trusted.as_ref().and_then(|t| t.index.find(tag));
            if !listed.is_some_and(|v| v.sha256 == *sha) {
                continue;
            }
            match l {
                Loaded::Runs(p) if chosen.active.contains(tag) => active.push(p.clone()),
                Loaded::Runs(p) => pinned.push(p.clone()),
                Loaded::Waits(gateway) => {
                    waits.insert(tag.clone(), gateway.clone());
                }
                Loaded::OtherProtocol | Loaded::Broken => {}
            }
        }
        active.sort_by(|a, b| a.pack_id.cmp(&b.pack_id));
        let registry =
            PlaybookRegistry::with_unrunnable(active, pinned, waits, chosen.waiting, now);
        let built = Rc::new(LitePacks {
            engine: Engine::new(
                Arc::new(registry),
                settings.token_codec().map_err(CoreError::Internal)?,
                settings.watermarker().map_err(CoreError::Internal)?,
            ),
            incomplete: chosen.incomplete,
            holds: self.holds.borrow().clone(),
            disabled: trusted
                .as_ref()
                .map(|t| {
                    let flows = t.index.flows.iter();
                    flows
                        .flat_map(|(pack, f)| {
                            f.disabled_workflows()
                                .map(move |w| (pack.clone(), w.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default(),
        });
        *self.built.borrow_mut() = Some(built.clone());
        Ok(built)
    }

    /// What new runs start on, after a [`Need::NewRun`].
    pub fn status(&self) -> Option<FlowsStatus> {
        let c = self.chosen.borrow().clone()?;
        let tags = c.active.iter().filter_map(|t| t.split_once('@'));
        Some(FlowsStatus {
            channel: c.channel,
            seq: c.seq,
            commit: c.commit,
            packs: tags.map(|(id, v)| (id.into(), v.into())).collect(),
            held: self
                .holds
                .borrow()
                .as_ref()
                .map(|h| {
                    h.holds
                        .held
                        .iter()
                        .filter(|(_, ids)| !ids.is_empty())
                        .map(|(t, ids)| (t.clone(), ids.clone()))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    /// What was loaded that a deploy must not go out with: versions that this
    /// build cannot load, whose runs would be lost, and workflows that
    /// more than one pack starts.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for ((tag, _), l) in &*self.loaded.borrow() {
            if matches!(l, Loaded::Broken) {
                out.push(format!("{tag}: this build cannot load it"));
            }
        }
        let chosen = self.chosen.borrow().clone().unwrap_or_default();
        let mut starts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for ((tag, _), l) in &*self.loaded.borrow() {
            if let (Loaded::Runs(p), true) = (l, chosen.active.contains(tag)) {
                for w in p.workflows.values().filter(|w| !w.child_only) {
                    let by = starts.entry(w.workflow_id.clone()).or_default();
                    by.push(tag.clone());
                }
            }
        }
        for (workflow, mut by) in starts {
            if by.len() > 1 {
                by.sort();
                out.push(format!("{workflow} is started by {}", by.join(" and ")));
            }
        }
        out.sort();
        out
    }
}

/// Where one request reads the store from.
struct Source<'a, R> {
    reader: &'a R,
    settings: &'a LiteSettings,
    store: &'a dyn SeatStorage,
    now: u64,
    log: &'a dyn Fn(&str),
}

impl<R> Source<'_, R> {
    fn path(&self, under: &str) -> String {
        format!("{}/{under}", self.settings.flow_channel)
    }
}

/// `GET /v1/lite/flows/holds`: the channel's signed holds document as
/// stored, for the Full gateway, which verifies it with the same keys.
/// Unsigned bytes are no use to it, so the relay passes them on unread.
pub async fn relay_holds<R: StoreReader>(
    reader: &R,
    settings: &LiteSettings,
    log: &dyn Fn(&str),
) -> LiteResponse {
    let key = format!("{}/{HOLDS_FILE}", settings.flow_channel);
    match reader.get(&key, MAX_HOLDS_FILE_BYTES).await {
        Ok(Some(body)) => {
            let mut r = LiteResponse::json_bytes(200, body);
            r.headers.push(("cache-control".into(), "no-store".into()));
            r
        }
        Ok(None) => LiteResponse::from(CoreError::NotFound("no holds document".into())),
        Err(e) => {
            log(&format!("flow holds relay: {e}"));
            LiteResponse::from(UNAVAILABLE)
        }
    }
}

/// Where a seat keeps the newest index it has trusted. Apart from the
/// `channel_seq` of the signed channel files Lite read before: that counted
/// something else.
fn seen_key(channel: &str) -> String {
    format!("flow_index:{TARGET}:{channel}")
}

async fn read_index<R: StoreReader>(from: &Source<'_, R>, path: &str) -> Result<Trusted, String> {
    let channel = &from.settings.flow_channel;
    let bytes = from.reader.get(path, MAX_INDEX_BYTES).await?;
    let bytes = bytes.ok_or_else(|| format!("{path} not found"))?;
    let t = verify_index(&bytes, &from.settings.flow_keys, TARGET, channel)?;
    // No await from here on: two requests at once cannot both pass with
    // different indexes. An unreadable record must not let an old one in.
    let key = seen_key(channel);
    let seen = from.store.meta_get(&key);
    let seen = seen.map_err(|_| "the last seq is unreadable")?;
    let now = t.seen();
    if let Some(seen) = seen {
        let seen: Seen = serde_json::from_str(&seen).map_err(|_| "the last seq is unreadable")?;
        t.check_seen(&seen)?;
        if seen == now {
            return Ok(t);
        }
    }
    let record = serde_json::to_string(&now).map_err(|e| e.to_string())?;
    if !from.store.meta_put(&key, &record) {
        return Err("the new seq could not be recorded".into());
    }
    Ok(t)
}

/// Where a seat keeps the newest holds document it has trusted.
fn holds_seen_key(channel: &str) -> String {
    format!("flow_holds:{channel}")
}

/// The holds document, checked and newer than or the same as the last one
/// trusted; `None` when the store has none.
async fn read_holds<R: StoreReader>(
    from: &Source<'_, R>,
    path: &str,
) -> Result<Option<TrustedHolds>, String> {
    let channel = &from.settings.flow_channel;
    let Some(bytes) = from.reader.get(path, MAX_HOLDS_FILE_BYTES).await? else {
        return Ok(None);
    };
    let t = verify_holds(&bytes, &from.settings.flow_keys, channel)?;
    let text = String::from_utf8(bytes).map_err(|_| "the holds document is not text")?;
    // No await from here on, as for the index.
    let key = holds_seen_key(channel);
    let seen = from.store.meta_get(&key);
    let seen = seen.map_err(|_| "the last holds seq is unreadable")?;
    let now = t.seen();
    // The kept copy counts too: it is written before the seq record, so a
    // record that failed after it must not let an older document in.
    let copy_key = holds_copy_key(channel);
    let kept = from.store.meta_get(&copy_key).ok().flatten();
    if let Some(k) = kept
        .as_deref()
        .and_then(|k| verify_holds(k.as_bytes(), &from.settings.flow_keys, channel).ok())
    {
        t.check_seen(&k.seen())?;
    }
    let mut recorded = false;
    if let Some(seen) = seen {
        let seen: Seen =
            serde_json::from_str(&seen).map_err(|_| "the last holds seq is unreadable")?;
        t.check_seen(&seen)?;
        recorded = seen == now;
    }
    // The copy first: a seq recorded without it could leave a fresh
    // instance with neither a newer document nor the last one. The same
    // payload signed again (a new key) is kept too, so the copy outlives a
    // retired key.
    if kept.as_deref() != Some(text.as_str()) && !from.store.meta_put(&copy_key, &text) {
        return Err("the holds document could not be kept".into());
    }
    if recorded {
        return Ok(Some(t));
    }
    let record = serde_json::to_string(&now).map_err(|e| e.to_string())?;
    if !from.store.meta_put(&key, &record) {
        return Err("the new holds seq could not be recorded".into());
    }
    Ok(Some(t))
}

/// Where a seat keeps the holds document it last trusted, as signed.
fn holds_copy_key(channel: &str) -> String {
    format!("flow_holds_copy:{channel}")
}

/// The seat's kept copy, checked again with today's keys; for an instance
/// that cannot trust what the store has now (older, forged, away).
fn kept_holds<R>(from: &Source<'_, R>) -> Option<TrustedHolds> {
    let channel = &from.settings.flow_channel;
    let text = from.store.meta_get(&holds_copy_key(channel)).ok()??;
    match verify_holds(text.as_bytes(), &from.settings.flow_keys, channel) {
        Ok(t) => Some(t),
        Err(e) => {
            (from.log)(&format!("flow holds: the kept copy is not trusted: {e}"));
            None
        }
    }
}

/// The bytes of a listed version. A published version never changes, so a
/// seat also records the hash it first had for one: its runs never go on with
/// other content, even if a signed index says so.
async fn read_version<R: StoreReader>(
    from: &Source<'_, R>,
    path: &str,
    tag: &str,
    v: &IndexedVersion,
) -> Result<Vec<u8>, String> {
    let key = format!("flow_version:{TARGET}:{}:{tag}", from.settings.flow_channel);
    let known = || {
        let known = from.store.meta_get(&key);
        match known.map_err(|_| "its recorded hash is unreadable")? {
            Some(k) if k != v.sha256 => Err("the index lists another file than before"),
            k => Ok(k.is_some()),
        }
    };
    known()?;
    let bytes = from.reader.get(path, MAX_VERSION_BYTES).await?;
    let bytes = bytes.ok_or_else(|| format!("{path} not found"))?;
    v.check(&bytes)?;
    // Asked again: another request may have recorded it meanwhile.
    if !known()? && !from.store.meta_put(&key, &v.sha256) {
        return Err("its hash could not be recorded".into());
    }
    Ok(bytes)
}

/// The error names no content: the compiler's own messages can.
fn compile(tag: &str, bytes: &[u8], engine_cap: Option<u32>) -> Result<Loaded, &'static str> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let p = match CompiledPack::compile(text, &|_| None) {
        Ok(p) => p,
        Err(CoreError::NeedsGateway {
            version_tag,
            gateway,
        }) if version_tag == tag => return Ok(Loaded::Waits(gateway)),
        Err(_) => return Err("it does not compile"),
    };
    if p.version_tag != tag {
        return Err("the file is another version");
    }
    if check_lite_pack(&p).is_err() {
        return Ok(Loaded::OtherProtocol);
    }
    Ok(match p.needs_above(engine_cap) {
        Some(gateway) => Loaded::Waits(gateway),
        None => Loaded::Runs(p),
    })
}

/// Lite is protocol v2 only: a v1 client must get "update required", never a
/// run on an older pack. Every pack Lite loads must pass this.
pub fn check_lite_pack(p: &CompiledPack) -> CoreResult<()> {
    if let Some(w) = p.workflows.values().find(|w| w.supports_protocol(1)) {
        return Err(CoreError::Pack(format!(
            "{} serves {} to protocol v1; Lite packs must be v2 only",
            p.version_tag, w.workflow_id
        )));
    }
    Ok(())
}

/// A store whose objects are all here, for tests and tools.
impl StoreReader for BTreeMap<String, Vec<u8>> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        match BTreeMap::get(self, key) {
            Some(b) if b.len() > max => Err(too_large(key, max)),
            b => Ok(b.cloned()),
        }
    }
}

/// Run a future over a reader that never waits, as the one above.
pub fn now_or_never<T>(f: impl Future<Output = T>) -> Option<T> {
    struct Idle;
    impl std::task::Wake for Idle {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Arc::new(Idle).into();
    let mut cx = std::task::Context::from_waker(&waker);
    match std::pin::pin!(f).poll(&mut cx) {
        std::task::Poll::Ready(v) => Some(v),
        std::task::Poll::Pending => None,
    }
}
