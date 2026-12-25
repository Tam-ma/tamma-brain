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
//! * Stage prompts (engine 6): a new run starts with the texts the trusted
//!   index lists, and pins their hashes in the seat's storage; every later
//!   step of the run, and of each child it spawns, reads exactly those
//!   objects. A flow whose prompt cannot be read is not offered. Neither a
//!   prompt's text nor its name is ever logged.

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
    flow_store::{
        check_prompt, prompt_path, verify_index, IndexedVersion, Seen, Trusted, INDEX_FILE,
        MAX_INDEX_BYTES, MAX_PROMPT_BYTES, MAX_VERSION_BYTES,
    },
    pack::{CompiledPack, PlaybookRegistry},
    requires::GATEWAY_VERSION,
    stage_prompt::{method_text, PromptTexts},
    CoreError, CoreResult,
};
use tamma_brain_protocol::{
    LITE_CONTINUE_PATH, LITE_FLOWS_PATH, LITE_START_PATH, LITE_WORKFLOW_CATALOG_PATH,
};

use crate::{http::LiteRequest, settings::LiteSettings, storage::SeatStorage};

/// This store's `target`.
pub const TARGET: &str = "lite";
const REFRESH_MS: u64 = 60_000;
const RETRY_MS: u64 = 10_000;
pub(crate) const UNAVAILABLE: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 30_000,
};
/// What a start of a workflow the index turns off answers, and why the
/// catalog lists it as unavailable. Names nothing about the flow.
pub const WORKFLOW_DISABLED: &str = tamma_brain_protocol::WORKFLOW_UNAVAILABLE_REASON;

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
    /// The version a run is pinned to, `pack_id@version`, and the run's id,
    /// for the stage prompts it pinned.
    Run(String, String),
}

impl Need {
    /// What `req` needs. Its run token (of a run that goes on, the one kept in
    /// `store`) is only opened to find the version; the seat service checks it
    /// as ever.
    pub fn of<S: SeatStorage + ?Sized>(
        req: &LiteRequest,
        settings: &LiteSettings,
        store: &S,
    ) -> Self {
        use tamma_brain_protocol::{
            CancelRunRequest, ContinueRunRequest, EvaluateRequest, NextStepRequest,
            OrcDecideRequest, RespondRequest,
        };
        // Exactly the parse the seat service makes of the same body, so
        // that both read the same run from it.
        let body = &req.body;
        let token = |path: &str| -> Option<String> {
            match path {
                "/v1/workflows/next-step" => crate::seat::parse_body::<NextStepRequest>(body)
                    .ok()
                    .map(|b| b.run_token),
                "/v1/workflows/respond" => crate::seat::parse_body::<RespondRequest>(body)
                    .ok()
                    .map(|b| b.run_token),
                "/v1/workflows/cancel" => crate::seat::parse_body::<CancelRunRequest>(body)
                    .ok()
                    .map(|b| b.run_token),
                "/v1/workflows/evaluate" => crate::seat::parse_body::<EvaluateRequest>(body)
                    .ok()
                    .map(|b| b.run_token),
                "/v1/orc/decide" => crate::seat::parse_body::<OrcDecideRequest>(body)
                    .ok()
                    .map(|b| b.run_token),
                "/v1/workflows/continue" | LITE_CONTINUE_PATH => {
                    let b = crate::seat::parse_body::<ContinueRunRequest>(body).ok()?;
                    let id = uuid::Uuid::parse_str(&b.run_id).ok()?.to_string();
                    store.head_get(&id).ok().flatten().map(|h| h.token)
                }
                _ => None,
            }
        };
        match req.path.as_str() {
            "/v1/workflows/start"
            | LITE_START_PATH
            | LITE_FLOWS_PATH
            | LITE_WORKFLOW_CATALOG_PATH => Self::NewRun,
            // Read from the seat's storage alone.
            "/v1/workflows/events" => Self::Nothing,
            p if p.starts_with("/v1/workflows/")
                || p == LITE_CONTINUE_PATH
                || p == "/v1/orc/decide" =>
            {
                // Only a body the seat service will take: anything else is
                // refused there, and picks no version here.
                let claims = token(p).and_then(|t| {
                    let codec = settings.token_codec().ok()?;
                    codec.open_unchecked_expiry(&t).ok()
                });
                claims.map_or(Self::Nothing, |c| {
                    Self::Run(c.pack_version, c.run_id.to_string())
                })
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
    /// `(pack_id, workflow_id)` that the trusted index turns off for new
    /// runs (`workflows.<id>.enabled: false`).
    pub disabled: BTreeSet<(String, String)>,
    /// `(pack_id, workflow_id)` of the new-run packs whose spawn tree, at
    /// any depth, reaches a workflow [`Self::disabled`] turns off in the
    /// same pack, with the first such workflow. New runs of it are refused
    /// as the off workflow's would be; runs already going still spawn it.
    pub off_in_tree: Arc<OffInTree>,
    /// The hash of each stage prompt the engine's texts are, by index key:
    /// what a new run pins. Empty but for [`Need::NewRun`].
    pub prompt_pins: Arc<BTreeMap<String, String>>,
    /// Whose stage prompt texts the engine sends.
    pub prompt_scope: PromptScope,
}

/// Whose stage prompt texts a [`LitePacks`]' engine has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum PromptScope {
    /// None: its steps send no prompt, and one that needs some is refused.
    #[default]
    None,
    /// The trusted index's, for new runs.
    NewRuns,
    /// Those the run `run_id` pinned; `pinned` is whether it pinned any.
    Run { run_id: String, pinned: bool },
}

impl LitePacks {
    /// Whether the index turns `workflow_id` off in `pack_id`.
    pub fn is_disabled(&self, pack_id: &str, workflow_id: &str) -> bool {
        self.disabled
            .contains(&(pack_id.to_string(), workflow_id.to_string()))
    }

    /// The workflow, turned off in `pack_id`, that a run of `workflow_id`
    /// there can spawn at any depth; `None` when it spawns none that is off.
    pub fn off_in_tree(&self, pack_id: &str, workflow_id: &str) -> Option<&str> {
        self.off_in_tree
            .get(pack_id)?
            .get(workflow_id)
            .map(String::as_str)
    }

    /// What a new run of `workflow_id` in `pack` pins: the hash of every
    /// prompt it can need, as [`encode_pins`] writes them. `None` when it
    /// needs none; an error when one is not here (never started then).
    pub fn pins_for(&self, pack: &CompiledPack, workflow_id: &str) -> CoreResult<Option<String>> {
        let keys = pack.prompts_from(workflow_id);
        if keys.is_empty() {
            return Ok(None);
        }
        let pins = keys
            .into_iter()
            .map(|k| {
                let sha = self.prompt_pins.get(&k).cloned();
                sha.map(|sha| (k, sha))
                    .ok_or_else(tamma_brain_core::stage_prompt::unavailable)
            })
            .collect::<CoreResult<BTreeMap<_, _>>>()?;
        Ok(Some(encode_pins(&pins)))
    }
}

/// A run's pins as its storage keeps them: a JSON object of hashes by key.
pub fn encode_pins(pins: &BTreeMap<String, String>) -> String {
    serde_json::to_string(pins).unwrap_or_default()
}

/// [`encode_pins`] read back: `None` when it is not what that writes.
pub fn decode_pins(stored: &str) -> Option<BTreeMap<String, String>> {
    let pins: BTreeMap<String, String> = serde_json::from_str(stored).ok()?;
    let ok = pins.iter().all(|(k, sha)| {
        k.split_once('/').is_some_and(|(r, a)| {
            tamma_brain_protocol::prompt_name_ok(r) && tamma_brain_protocol::prompt_name_ok(a)
        }) && tamma_brain_core::util::is_hex_sha256(sha)
    });
    ok.then_some(pins)
}

/// The stage prompts of the trusted index that the active packs name.
#[derive(Clone, Default)]
struct CurrentPrompts {
    /// The index they were read from.
    index: String,
    /// The packs whose prompts they are, as chosen from it.
    active: Vec<String>,
    /// Every key the active packs name, read or not.
    named: BTreeSet<String>,
    texts: Arc<PromptTexts>,
    pins: Arc<BTreeMap<String, String>>,
    /// One could not be read: read the set again at the next request.
    incomplete: bool,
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
}

/// A prompt file read once: its length, and its text when any is left.
type PromptObject = (u64, Option<Arc<str>>);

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
    /// Prompt texts by the hash of their file, with the file's length, cut
    /// ([`method_text`]); `None` when nothing was left. An entry is always
    /// good for its hash; its length is checked against the index's at
    /// every use.
    prompt_objects: RefCell<HashMap<String, PromptObject>>,
    current_prompts: RefCell<Option<CurrentPrompts>>,
    /// The off-tree map last logged, so that a rebuild with the same one
    /// logs nothing.
    logged_off: RefCell<Option<Arc<OffInTree>>>,
}

/// By pack id, then by workflow id: the first workflow turned off in that
/// pack that a new run of the workflow would spawn ([`off_in_trees`]).
pub type OffInTree = BTreeMap<String, BTreeMap<String, String>>;

/// For each workflow a client could start in the new-run packs `active`
/// (on, and not child-only) whose spawn tree reaches one that `disabled`
/// turns off in the same pack: the first such workflow. A workflow that is
/// itself off or child-only is refused anyway and left out.
fn off_in_trees(active: &[CompiledPack], disabled: &BTreeSet<(String, String)>) -> OffInTree {
    let mut out = OffInTree::new();
    if disabled.is_empty() {
        return out;
    }
    let is_off = |pack: &str, id: &str| disabled.contains(&(pack.to_string(), id.to_string()));
    for pack in active {
        for (id, wf) in &pack.workflows {
            if wf.child_only || is_off(&pack.pack_id, id) {
                continue;
            }
            if let Some(off) = pack
                .spawned_from(id)
                .into_iter()
                .find(|c| is_off(&pack.pack_id, c))
            {
                out.entry(pack.pack_id.clone())
                    .or_default()
                    .insert(id.clone(), off.to_string());
            }
        }
    }
    out
}

/// One line for each entry, by pack and workflow id: ids only.
fn log_off_in_trees(map: &OffInTree, log: &dyn Fn(&str)) {
    for (pack, by_id) in map {
        for (id, off) in by_id {
            log(&format!(
                "{pack}: new runs of {id} refused: it spawns {off}, which is off"
            ));
        }
    }
}

impl PackCache {
    /// Log `map` ([`log_off_in_trees`]) when it is not the one this cache
    /// logged last: once per seat object for each change, not at every
    /// rebuild (a newer index, a version loaded, a new choice).
    fn log_off_if_changed(&self, map: &Arc<OffInTree>, log: &dyn Fn(&str)) {
        if self.logged_off.borrow().as_deref() == Some(&**map) {
            return;
        }
        log_off_in_trees(map, log);
        *self.logged_off.borrow_mut() = Some(map.clone());
    }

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
                Need::Run(tag, run_id) => {
                    // Not listed: the seat service says that it is not there.
                    if let Some(v) = trusted.index.find(tag) {
                        self.load(&from, tag, v).await.ok_or(UNAVAILABLE)?;
                    }
                    let pinned = self.pinned(&from, run_id).await?;
                    let base = self.engine(settings, now, log)?;
                    // Exactly what the run pinned, never the index's.
                    return Ok(Rc::new(LitePacks {
                        engine: base.engine.with_prompts(pinned.clone().unwrap_or_default()),
                        incomplete: base.incomplete,
                        disabled: base.disabled.clone(),
                        off_in_tree: base.off_in_tree.clone(),
                        prompt_pins: Arc::default(),
                        prompt_scope: PromptScope::Run {
                            run_id: run_id.clone(),
                            pinned: pinned.is_some(),
                        },
                    }));
                }
                _ => {
                    self.choose(&from, trusted.clone()).await?;
                    self.current(&from, &trusted).await;
                    let base = self.engine(settings, now, log)?;
                    let current = self.current_for(&trusted).unwrap_or_default();
                    return Ok(Rc::new(LitePacks {
                        engine: base.engine.with_prompts(current.texts),
                        incomplete: base.incomplete,
                        disabled: base.disabled.clone(),
                        off_in_tree: base.off_in_tree.clone(),
                        prompt_pins: current.pins,
                        prompt_scope: PromptScope::NewRuns,
                    }));
                }
            }
        }
        self.engine(settings, now, log)
    }

    /// The current prompts, when they are those of `trusted` and of the
    /// packs chosen from it now.
    fn current_for(&self, trusted: &Trusted) -> Option<CurrentPrompts> {
        let active = self.chosen.borrow().as_ref().map(|c| c.active.clone());
        let current = self.current_prompts.borrow().clone()?;
        let same = current.index == trusted.sha256 && Some(&current.active) == active.as_ref();
        same.then_some(current)
    }

    /// Every stage prompt key the packs new runs start on name, after a
    /// [`Need::NewRun`].
    pub fn named_prompts(&self) -> BTreeSet<String> {
        let current = self.current_prompts.borrow();
        current
            .as_ref()
            .map(|c| c.named.clone())
            .unwrap_or_default()
    }

    /// The text of the prompt file at `path` with hash `sha256` (and `size`,
    /// when the index says it), read once per hash. `Err` when it cannot be
    /// read now; `Ok(None)` when nothing is left of it to send.
    async fn prompt<R: StoreReader>(
        &self,
        from: &Source<'_, R>,
        path: &str,
        sha256: &str,
        size: Option<u64>,
    ) -> Result<Option<Arc<str>>, ()> {
        let cached = self.prompt_objects.borrow().get(sha256).cloned();
        if let Some((len, t)) = cached {
            // The same file under another listed size is not the file.
            if size.is_some_and(|n| n != len) {
                (from.log)("a stage prompt is not the file the index lists");
                return Err(());
            }
            return Ok(t);
        }
        let path = from.path(path);
        if self.waits(&path, from.now) {
            return Err(());
        }
        let read = from.reader.get(&path, MAX_PROMPT_BYTES).await;
        let checked = match read {
            Ok(Some(bytes)) => check_prompt(&bytes, sha256, size).map(|()| bytes),
            Ok(None) | Err(_) => Err(String::new()),
        };
        let Ok(bytes) = checked else {
            // A fixed line: the path names the prompt.
            (from.log)("a stage prompt could not be read");
            self.failed.borrow_mut().insert(path, from.now + RETRY_MS);
            return Err(());
        };
        let text: Option<Arc<str>> = method_text(&bytes).map(Arc::from);
        if text.is_none() {
            (from.log)("a stage prompt has no text to send");
        }
        let len = bytes.len() as u64;
        let mut objects = self.prompt_objects.borrow_mut();
        let entry = objects.entry(sha256.to_string()).or_insert((len, text));
        Ok(entry.1.clone())
    }

    /// The texts a run pinned, read from the objects by their hashes.
    async fn pinned<R: StoreReader>(
        &self,
        from: &Source<'_, R>,
        run_id: &str,
    ) -> CoreResult<Option<Arc<PromptTexts>>> {
        let stored = from.store.run_prompts_get(run_id);
        let Some(stored) = stored.map_err(|_| UNAVAILABLE)? else {
            return Ok(None);
        };
        let Some(pins) = decode_pins(&stored) else {
            (from.log)("a run's stage prompt pins are unreadable");
            return Err(UNAVAILABLE);
        };
        let mut texts = PromptTexts::default();
        for (key, sha) in pins {
            let path = prompt_path(&key, &sha);
            // Unreadable: the step waits, as for a pack version.
            if let Some(t) = self
                .prompt(from, &path, &sha, None)
                .await
                .map_err(|()| UNAVAILABLE)?
            {
                texts.insert(key, t);
            }
        }
        Ok(Some(Arc::new(texts)))
    }

    /// Read the prompts the active packs name from `trusted`, once for
    /// each index, and again while one could not be read. A prompt that is
    /// not listed, cannot be read or has nothing left is left out: the
    /// flows that need it are not offered.
    async fn current<R: StoreReader>(&self, from: &Source<'_, R>, trusted: &Trusted) {
        // Of this index and of the packs chosen from it now: a pack read
        // again after a failure brings its own prompts.
        let active = self.chosen.borrow().clone().unwrap_or_default().active;
        let done =
            |c: &CurrentPrompts| c.index == trusted.sha256 && c.active == active && !c.incomplete;
        if self.current_prompts.borrow().as_ref().is_some_and(done) {
            return;
        }
        let mut keys = BTreeSet::new();
        for ((tag, _), l) in &*self.loaded.borrow() {
            if let (Loaded::Runs(p), true) = (l, active.contains(tag)) {
                for w in p.workflows.keys() {
                    keys.extend(p.prompts_from(w));
                }
            }
        }
        let mut out = CurrentPrompts {
            index: trusted.sha256.clone(),
            active,
            named: keys.clone(),
            ..CurrentPrompts::default()
        };
        let (mut texts, mut pins) = (PromptTexts::default(), BTreeMap::new());
        for key in keys {
            let Some(entry) = trusted.index.prompts.get(&key) else {
                continue;
            };
            match self
                .prompt(from, &entry.path, &entry.sha256, Some(entry.size))
                .await
            {
                Ok(Some(t)) => {
                    texts.insert(key.clone(), t);
                    pins.insert(key, entry.sha256.clone());
                }
                Ok(None) => {}
                Err(()) => out.incomplete = true,
            }
        }
        out.texts = Arc::new(texts);
        out.pins = Arc::new(pins);
        // Another request may have read a newer index's meanwhile.
        let newest = self.trusted.borrow().as_ref().map(|t| t.sha256.clone());
        if newest.as_deref() != Some(trusted.sha256.as_str()) {
            return;
        }
        *self.current_prompts.borrow_mut() = Some(out);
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

    fn engine(
        &self,
        settings: &LiteSettings,
        now: u64,
        log: &dyn Fn(&str),
    ) -> CoreResult<Rc<LitePacks>> {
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
        let disabled: BTreeSet<(String, String)> = trusted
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
            .unwrap_or_default();
        let off_in_tree = Arc::new(off_in_trees(&active, &disabled));
        self.log_off_if_changed(&off_in_tree, log);
        let registry =
            PlaybookRegistry::with_unrunnable(active, pinned, waits, chosen.waiting, now);
        // No prompt texts: a request gets those it may send, by its need.
        let built = Rc::new(LitePacks {
            engine: Engine::new(
                Arc::new(registry),
                settings.token_codec().map_err(CoreError::Internal)?,
                settings.watermarker().map_err(CoreError::Internal)?,
            ),
            prompt_pins: Arc::default(),
            prompt_scope: PromptScope::None,
            incomplete: chosen.incomplete,
            disabled,
            off_in_tree,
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

#[cfg(test)]
mod off_in_tree_tests {
    use std::cell::RefCell;

    use super::*;

    fn pack() -> CompiledPack {
        let mut v: serde_json::Value =
            serde_json::from_str(tamma_brain_core::sample::V1_0_0).expect("json");
        v["pack_id"] = "made".into();
        CompiledPack::compile(&v.to_string(), &|_| None).expect("pack")
    }

    fn off(ids: &[(&str, &str)]) -> BTreeSet<(String, String)> {
        ids.iter()
            .map(|(p, w)| (p.to_string(), w.to_string()))
            .collect()
    }

    /// A parent that spawns an off workflow is listed with it; the log line
    /// names only ids: the pack, the parent and the off child.
    #[test]
    fn a_parent_of_an_off_child_is_listed_and_logged_by_id() {
        let out = off_in_trees(&[pack()], &off(&[("made", "sample-part")]));
        let expected: OffInTree = [(
            "made".to_string(),
            [("sample-fanout".to_string(), "sample-part".to_string())].into(),
        )]
        .into();
        assert_eq!(out, expected);
        let lines = RefCell::new(Vec::new());
        log_off_in_trees(&out, &|l: &str| lines.borrow_mut().push(l.to_string()));
        assert_eq!(
            lines.into_inner(),
            ["made: new runs of sample-fanout refused: it spawns sample-part, which is off"]
        );
    }

    /// A parent that is itself off is refused for that alone: left out.
    #[test]
    fn an_off_parent_is_left_out() {
        let both = off(&[("made", "sample-part"), ("made", "sample-fanout")]);
        assert!(off_in_trees(&[pack()], &both).is_empty());
    }

    /// A rebuild with the same map logs nothing; a changed map logs again.
    #[test]
    fn the_same_map_is_logged_once() {
        let cache = PackCache::default();
        let lines = RefCell::new(Vec::new());
        let log = |l: &str| lines.borrow_mut().push(l.to_string());
        let one = Arc::new(off_in_trees(&[pack()], &off(&[("made", "sample-part")])));
        cache.log_off_if_changed(&one, &log);
        cache.log_off_if_changed(&Arc::new((*one).clone()), &log);
        assert_eq!(lines.borrow().len(), 1);
        let nested = Arc::new(off_in_trees(
            &[pack()],
            &off(&[("made", "sample-part"), ("made", "sample-nested")]),
        ));
        // `sample-nested` is itself off, and spawns only itself: same map.
        cache.log_off_if_changed(&nested, &log);
        assert_eq!(lines.borrow().len(), 1);
        cache.log_off_if_changed(&Arc::new(OffInTree::new()), &log);
        cache.log_off_if_changed(&one, &log);
        assert_eq!(lines.borrow().len(), 2);
    }

    /// Off in another pack, or nothing off: no entry.
    #[test]
    fn another_packs_flag_does_not_count() {
        let other = off(&[("other", "sample-part")]);
        assert!(off_in_trees(&[pack()], &other).is_empty());
        assert!(off_in_trees(&[pack()], &BTreeSet::new()).is_empty());
    }
}
