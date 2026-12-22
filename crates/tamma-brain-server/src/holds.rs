//! Flows held back from new Full runs.
//!
//! The flows repository signs a small holds document into the Lite flow store;
//! the Lite Worker relays it, byte for byte, at `GET /v1/lite/flows/holds`.
//! This gateway fetches it once a minute, checks the signature with the same
//! public keys as the flow index, never goes back to a lower `seq`, and keeps
//! the last verified copy on disk so a restart or a relay outage changes
//! nothing. A held id in `held.brain` is refused on `/v1/workflows/start`
//! with `WORKFLOW.NOT_AVAILABLE` and the document's neutral reason; no other
//! flow is chosen, and runs already going carry on.
//!
//! Enforcement is a switch: until it is on, the gateway only logs what it
//! would refuse. With it on, a gateway that has never verified a copy refuses
//! every Full start, since it cannot tell which are held.

use std::{
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use ed25519_dalek::VerifyingKey;
use tamma_brain_core::{
    flow_holds::{verify_holds, TrustedHolds, MAX_HOLDS_FILE_BYTES, TIER_BRAIN},
    CoreError, CoreResult,
};

/// How a new Full start is answered while no holds document was ever verified
/// and enforcement is on.
const NEVER_READ: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 30_000,
};

pub struct HoldsSettings {
    /// The relay, e.g. `https://brain.tamma.dev/v1/lite/flows/holds`.
    pub url: String,
    /// The flow store's signing keys (public).
    pub keys: Vec<(String, VerifyingKey)>,
    /// The channel the document must be signed for.
    pub channel: String,
    /// Where the last verified copy is kept.
    pub file: PathBuf,
    pub enforce: bool,
    pub every: Duration,
}

/// What `/readyz` shows. No ids, reasons or versions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HoldsStatus {
    pub enforce: bool,
    /// The `seq` of the copy in use; `None` when none was ever verified.
    pub seq: Option<u64>,
}

pub struct FlowHolds {
    settings: Option<HoldsSettings>,
    current: RwLock<Option<Arc<TrustedHolds>>>,
}

impl FlowHolds {
    /// Nothing configured: nothing is held and nothing is refused.
    pub fn off() -> Self {
        Self {
            settings: None,
            current: RwLock::new(None),
        }
    }

    /// Configured, with the kept copy loaded if it still verifies.
    pub fn new(settings: HoldsSettings) -> Self {
        let kept = match std::fs::read(&settings.file) {
            Ok(bytes) => match verify_holds(&bytes, &settings.keys, &settings.channel) {
                Ok(t) => {
                    tracing::info!(seq = t.holds.seq, "flow holds: kept copy loaded");
                    Some(Arc::new(t))
                }
                Err(e) => {
                    tracing::warn!(error = %e, "flow holds: kept copy not trusted");
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                tracing::warn!(error = %e, "flow holds: kept copy unreadable");
                None
            }
        };
        Self {
            settings: Some(settings),
            current: RwLock::new(kept),
        }
    }

    fn current(&self) -> Option<Arc<TrustedHolds>> {
        self.current.read().ok().and_then(|c| c.clone())
    }

    pub fn status(&self) -> Option<HoldsStatus> {
        let s = self.settings.as_ref()?;
        Some(HoldsStatus {
            enforce: s.enforce,
            seq: self.current().map(|t| t.holds.seq),
        })
    }

    /// May a new Full run of `workflow_id` start? Checked before the flow is
    /// looked up, so an unknown held id is refused as held, not as unknown.
    pub fn check_start(&self, workflow_id: &str) -> CoreResult<()> {
        let Some(s) = &self.settings else {
            return Ok(());
        };
        let Some(t) = self.current() else {
            if s.enforce {
                tracing::warn!("flow holds: none verified yet; refusing a Full start");
                return Err(NEVER_READ);
            }
            return Ok(());
        };
        let Some(reason) = t.refusal(TIER_BRAIN, workflow_id, None) else {
            return Ok(());
        };
        if s.enforce {
            return Err(CoreError::NotAvailable(reason.to_string()));
        }
        tracing::info!(
            workflow_id,
            seq = t.holds.seq,
            "flow holds: would refuse (enforcement off)"
        );
        Ok(())
    }

    /// Take a fetched document: verified, never older than the one in use,
    /// and kept on disk before it is used. `Ok(true)` when it is new.
    pub fn accept(&self, bytes: &[u8]) -> Result<bool, String> {
        let s = self.settings.as_ref().ok_or("flow holds are off")?;
        let t = verify_holds(bytes, &s.keys, &s.channel)?;
        let mut cur = self
            .current
            .write()
            .map_err(|_| "flow holds lock poisoned")?;
        if let Some(c) = cur.as_ref() {
            t.check_seen(&c.seen())?;
            if c.sha256 == t.sha256 {
                // The same payload signed again (a new key): keep the new
                // envelope, so the copy outlives the retired key.
                if std::fs::read(&s.file).ok().as_deref() != Some(bytes) {
                    keep(&s.file, bytes)?;
                }
                return Ok(false);
            }
        }
        keep(&s.file, bytes)?;
        tracing::info!(seq = t.holds.seq, "flow holds: new copy verified");
        *cur = Some(Arc::new(t));
        Ok(true)
    }

    /// Fetch from the relay once a minute. A failure is logged and the copy
    /// in use stays: an outage never refuses on its own.
    pub fn spawn_poll(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let s = self.settings.as_ref()?;
        let (url, every) = (s.url.clone(), s.every);
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(error = %e, "flow holds: no HTTP client");
                return None;
            }
        };
        let me = self.clone();
        Some(tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                match fetch(&client, &url).await {
                    Ok(Some(bytes)) => {
                        let me = me.clone();
                        match tokio::task::spawn_blocking(move || me.accept(&bytes)).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(e)) => tracing::warn!(error = %e, "flow holds: refused"),
                            Err(_) => tracing::warn!("flow holds: accept task aborted"),
                        }
                    }
                    Ok(None) => tracing::info!("flow holds: none published"),
                    Err(e) => tracing::warn!(error = %e, "flow holds: relay unreachable"),
                }
            }
        }))
    }
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<Option<Vec<u8>>, String> {
    let r = client
        .get(url)
        .header("cache-control", "no-store")
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    match r.status().as_u16() {
        200 => {}
        404 => return Ok(None),
        s => return Err(format!("relay answered {s}")),
    }
    if r.content_length().unwrap_or(0) > MAX_HOLDS_FILE_BYTES as u64 {
        return Err("document too large".into());
    }
    let mut r = r;
    let mut out = Vec::new();
    while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
        if out.len() + chunk.len() > MAX_HOLDS_FILE_BYTES {
            return Err("document too large".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Some(out))
}

/// Write `bytes` beside `file` and rename it into place.
fn keep(file: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let tmp = file.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, file)?;
        // The rename itself must survive a crash, or an older copy could
        // come back after a newer seq was enforced.
        if let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    };
    write().map_err(|e| format!("the copy could not be kept: {e}"))
}
