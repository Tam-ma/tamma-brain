//! The packs a seat runs, read from the flow store
//! ([`tamma_brain_core::flow_store`]) as they are needed.
//!
//! * New runs start on the newest version of each pack that is not newer than
//!   its active one, whose requirements this gateway meets, and that loads.
//! * A run stays on the version it started on, whatever is active by then.
//! * A version that cannot be loaded is skipped. A file that is not the one
//!   the index lists is a bad download: nothing starts on it.
//! * When the index cannot be read or trusted, the last good one stays.

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    future::Future,
    rc::Rc,
    sync::Arc,
};

use serde::Serialize;
use tamma_brain_core::{
    catalog::ENGINE_VERSION,
    engine::Engine,
    flow_store::{
        verify_index, FlowIndex, IndexedVersion, Seen, Trusted, INDEX_FILE, MAX_INDEX_BYTES,
        MAX_VERSION_BYTES,
    },
    pack::{CompiledPack, PlaybookRegistry},
    requires::GATEWAY_VERSION,
    CoreError, CoreResult,
};
use tamma_brain_protocol::{LITE_FLOWS_PATH, LITE_START_PATH};

use crate::{http::LiteRequest, settings::LiteSettings, storage::SeatStorage};

/// This store's `target`.
pub const TARGET: &str = "lite";
const REFRESH_MS: u64 = 60_000;
const UNAVAILABLE: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 30_000,
};

/// Reads a store: an R2 bucket, or a folder or map in tests and tools.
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
            "/v1/workflows/start" | LITE_START_PATH | LITE_FLOWS_PATH => Self::NewRun,
            p if p.starts_with("/v1/workflows/") || p == "/v1/orc/decide" => {
                let body: Option<Body> = serde_json::from_slice(&req.body).ok();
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
}

/// A listed version, read and checked.
#[derive(Clone)]
enum Loaded {
    Runs(CompiledPack),
    /// It needs a newer gateway (`>=X.Y.Z`): its runs wait for an upgrade.
    Waits(String),
    /// This gateway cannot load it at all.
    Broken,
}

/// The versions new runs start on.
#[derive(Clone, Default)]
struct Chosen {
    /// The index they were chosen from.
    index: String,
    /// `pack_id@version`, one for each pack that has any.
    active: Vec<String>,
    /// The active version of a pack of which no version runs here yet.
    waiting: Option<String>,
}

/// What new runs start on now, as `GET /v1/lite/flows` answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FlowsStatus {
    pub channel: String,
    pub seq: u64,
    pub commit: String,
    /// The version each pack's new runs start on.
    pub packs: BTreeMap<String, String>,
}

/// One seat object's (or isolate's) view of the store.
#[derive(Default)]
pub struct PackCache {
    trusted: RefCell<Option<Rc<Trusted>>>,
    checked_at: Cell<u64>,
    /// By tag and file hash, which is why an entry is always good.
    loaded: RefCell<HashMap<(String, String), Loaded>>,
    chosen: RefCell<Option<Chosen>>,
    built: RefCell<Option<Rc<LitePacks>>>,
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
            let trusted = self.index(reader, settings, store, now, log).await?;
            let done = match need {
                Need::Run(tag) => match trusted.index.find(tag) {
                    Some(v) => self.load(reader, settings, tag, v, log).await.map(|_| ()),
                    // The seat service says that the version is not there.
                    None => Ok(()),
                },
                _ => self.choose(reader, settings, &trusted, log).await,
            };
            if let Err(e) = done {
                log(&format!("flows not loaded: {e}"));
                return Err(UNAVAILABLE);
            }
        }
        self.engine(settings, now)
    }

    /// The trusted index, read again at most once a minute.
    async fn index(
        &self,
        reader: &impl StoreReader,
        settings: &LiteSettings,
        store: &dyn SeatStorage,
        now: u64,
        log: &dyn Fn(&str),
    ) -> CoreResult<Rc<Trusted>> {
        let current = self.trusted.borrow().clone();
        if let Some(c) = &current {
            if now.saturating_sub(self.checked_at.get()) < REFRESH_MS {
                return Ok(c.clone());
            }
        }
        match read_index(reader, settings, store).await {
            Ok(t) => {
                self.checked_at.set(now);
                if current.as_ref().is_some_and(|c| c.sha256 == t.sha256) {
                    return Ok(current.unwrap_or_else(|| Rc::new(t)));
                }
                let t = Rc::new(t);
                *self.trusted.borrow_mut() = Some(t.clone());
                *self.built.borrow_mut() = None;
                Ok(t)
            }
            Err(e) => {
                log(&format!("flow index not refreshed: {e}"));
                let kept = current.ok_or(UNAVAILABLE)?;
                self.checked_at.set(now);
                Ok(kept)
            }
        }
    }

    /// Read and check one version, once. `Err` is a bad download.
    async fn load(
        &self,
        reader: &impl StoreReader,
        settings: &LiteSettings,
        tag: &str,
        v: &IndexedVersion,
        log: &dyn Fn(&str),
    ) -> Result<Loaded, String> {
        let key = (tag.to_string(), v.sha256.clone());
        if let Some(l) = self.loaded.borrow().get(&key) {
            return Ok(l.clone());
        }
        let path = format!("{}/{}", settings.flow_channel, v.path);
        let bytes = reader.get(&path, MAX_VERSION_BYTES).await;
        let bytes = bytes?.ok_or_else(|| format!("{tag}: {path} not found"))?;
        v.check(&bytes).map_err(|e| format!("{tag}: {e}"))?;
        let loaded = match compile(tag, &bytes, settings.engine_cap) {
            Ok(l) => l,
            Err(e) => {
                log(&format!("{tag} skipped: {e}"));
                Loaded::Broken
            }
        };
        if let Loaded::Waits(gateway) = &loaded {
            log(&format!(
                "{tag} needs gateway {gateway}; its runs wait for an upgrade"
            ));
        }
        self.loaded.borrow_mut().insert(key, loaded.clone());
        *self.built.borrow_mut() = None;
        Ok(loaded)
    }

    /// Choose what new runs start on, once for each index. If that fails, an
    /// earlier choice stays.
    async fn choose(
        &self,
        reader: &impl StoreReader,
        settings: &LiteSettings,
        trusted: &Trusted,
        log: &dyn Fn(&str),
    ) -> Result<(), String> {
        let before = self.chosen.borrow().clone();
        if before.as_ref().is_some_and(|c| c.index == trusted.sha256) {
            return Ok(());
        }
        match self.choice(reader, settings, trusted, log).await {
            Ok(c) => {
                log(&format!(
                    "flows: seq {}, new runs on {}",
                    trusted.index.seq,
                    c.active.join(", ")
                ));
                *self.chosen.borrow_mut() = Some(c);
                *self.built.borrow_mut() = None;
                Ok(())
            }
            Err(e) if before.is_some() => {
                log(&format!("flows: keeping the last good versions: {e}"));
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    async fn choice(
        &self,
        reader: &impl StoreReader,
        settings: &LiteSettings,
        trusted: &Trusted,
        log: &dyn Fn(&str),
    ) -> Result<Chosen, String> {
        let engine = settings
            .engine_cap
            .map_or(ENGINE_VERSION, |c| c.min(ENGINE_VERSION));
        let mut out = Chosen {
            index: trusted.sha256.clone(),
            ..Chosen::default()
        };
        for (id, flow) in &trusted.index.flows {
            let mut found = false;
            for v in flow.candidates(engine, GATEWAY_VERSION) {
                let tag = format!("{id}@{v}");
                let listed = &flow.versions[v];
                if let Loaded::Runs(_) = self.load(reader, settings, &tag, listed, log).await? {
                    out.active.push(tag);
                    found = true;
                    break;
                }
            }
            if !found {
                // What the active version waits for, to say it to clients.
                let tag = format!("{id}@{}", flow.active);
                let listed = &flow.versions[&flow.active];
                match self.load(reader, settings, &tag, listed, log).await? {
                    Loaded::Waits(_) => out.waiting = out.waiting.or(Some(tag)),
                    _ => log(&format!("{id}: no version can run here")),
                }
            }
        }
        if out.active.is_empty() && out.waiting.is_none() {
            return Err("no pack can run here".into());
        }
        Ok(out)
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
                Loaded::Broken => {}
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
        });
        *self.built.borrow_mut() = Some(built.clone());
        Ok(built)
    }

    /// What new runs start on, after a [`Need::NewRun`].
    pub fn status(&self) -> Option<FlowsStatus> {
        let FlowIndex {
            channel,
            seq,
            commit,
            ..
        } = self.trusted.borrow().as_ref()?.index.clone();
        let chosen = self.chosen.borrow();
        let tags = chosen.as_ref()?.active.iter();
        Some(FlowsStatus {
            channel,
            seq,
            commit,
            packs: tags
                .filter_map(|t| t.split_once('@'))
                .map(|(id, v)| (id.to_string(), v.to_string()))
                .collect(),
        })
    }
}

/// Where a seat keeps the newest index it has trusted. Apart from the
/// `channel_seq` of the signed channel files Lite read before: that counted
/// something else.
fn seen_key(channel: &str) -> String {
    format!("flow_index:{TARGET}:{channel}")
}

async fn read_index(
    reader: &impl StoreReader,
    settings: &LiteSettings,
    store: &dyn SeatStorage,
) -> Result<Trusted, String> {
    let channel = &settings.flow_channel;
    let path = format!("{channel}/{INDEX_FILE}");
    let bytes = reader.get(&path, MAX_INDEX_BYTES).await?;
    let bytes = bytes.ok_or_else(|| format!("{path} not found"))?;
    let t = verify_index(&bytes, &settings.flow_keys, TARGET, channel)?;
    // No await from here on: two requests at once cannot both pass with
    // different indexes. An unreadable record must not let an old one in.
    let key = seen_key(channel);
    let seen = store
        .meta_get(&key)
        .map_err(|_| "the last seq is unreadable")?;
    let now = t.seen();
    if let Some(seen) = seen {
        let seen: Seen = serde_json::from_str(&seen).map_err(|_| "the last seq is unreadable")?;
        t.check_seen(&seen)?;
        if seen == now {
            return Ok(t);
        }
    }
    let record = serde_json::to_string(&now).map_err(|e| e.to_string())?;
    if !store.meta_put(&key, &record) {
        return Err("the new seq could not be recorded".into());
    }
    Ok(t)
}

fn compile(tag: &str, bytes: &[u8], engine_cap: Option<u32>) -> Result<Loaded, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "not UTF-8")?;
    let p = match CompiledPack::compile(text, &|_| None) {
        Ok(p) => p,
        Err(CoreError::NeedsGateway {
            version_tag,
            gateway,
        }) if version_tag == tag => return Ok(Loaded::Waits(gateway)),
        Err(e) => return Err(e.to_string()),
    };
    if p.version_tag != tag {
        return Err(format!("the file is {}", p.version_tag));
    }
    check_lite_pack(&p).map_err(|e| e.to_string())?;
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
            Some(b) if b.len() > max => Err(format!("{key} is larger than {max} bytes")),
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
