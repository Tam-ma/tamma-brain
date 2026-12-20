//! Packs from R2, cached per Durable Object instance.
//!
//! The channel file is re-read at most once a minute. A channel whose `seq` is
//! lower than the highest this seat has seen is refused (rollback through
//! bucket access), and the seat keeps serving the packs it has.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use tamma_brain_core::CoreError;
use tamma_brain_lite::{
    channel::{
        bundle_key, channel_key, check_seq, load_bundle, verify_channel, ChannelHistory, LitePacks,
        MAX_BUNDLE_BYTES, MAX_CHANNEL_BYTES,
    },
    storage::SeatStorage,
    LiteSettings,
};
use worker::{console_error, console_log, Env};

pub const BUCKET: &str = "PACKS";
const REFRESH_MS: u64 = 60_000;
const UNAVAILABLE: CoreError = CoreError::CellUnavailable {
    retry_after_ms: 30_000,
};

#[derive(Default)]
pub struct PackCache {
    current: RefCell<Option<Rc<LitePacks>>>,
    checked_at: Cell<u64>,
}

async fn r2_get(env: &Env, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
    let bucket = env.bucket(BUCKET).map_err(|e| e.to_string())?;
    let Some(obj) = bucket.get(key).execute().await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    if obj.size() as usize > max {
        return Err(format!("{key} is larger than {max} bytes"));
    }
    let body = obj.body().ok_or_else(|| format!("{key} has no body"))?;
    body.bytes().await.map(Some).map_err(|e| e.to_string())
}

impl PackCache {
    pub async fn get(
        &self,
        env: &Env,
        channel: &str,
        settings: &LiteSettings,
        store: &dyn SeatStorage,
        now: u64,
    ) -> Result<Rc<LitePacks>, CoreError> {
        let current = self.current.borrow().clone();
        if let Some(c) = &current {
            if now.saturating_sub(self.checked_at.get()) < REFRESH_MS {
                return Ok(c.clone());
            }
        }
        match self
            .refresh(env, channel, settings, store, current.as_ref(), now)
            .await
        {
            Ok(p) => {
                self.checked_at.set(now);
                *self.current.borrow_mut() = Some(p.clone());
                Ok(p)
            }
            Err(e) => {
                console_error!("pack refresh failed: {e}");
                match current {
                    Some(c) => {
                        // Keep serving what we have; try again later.
                        self.checked_at.set(now);
                        Ok(c)
                    }
                    None => Err(UNAVAILABLE),
                }
            }
        }
    }

    async fn refresh(
        &self,
        env: &Env,
        channel: &str,
        settings: &LiteSettings,
        store: &dyn SeatStorage,
        current: Option<&Rc<LitePacks>>,
        now: u64,
    ) -> Result<Rc<LitePacks>, String> {
        let key = channel_key(channel).map_err(|e| e.to_string())?;
        let bytes = r2_get(env, &key, MAX_CHANNEL_BYTES)
            .await?
            .ok_or_else(|| format!("{key} not found"))?;
        let ch = verify_channel(&bytes, &settings.pack_keys, channel).map_err(|e| e.to_string())?;
        // An unreadable high-water mark must not let an older channel back in.
        let seen: u64 = match store.meta_get("channel_seq") {
            Ok(v) => v.and_then(|v| v.parse().ok()).unwrap_or(0),
            Err(_) => return Err("channel seq unreadable".into()),
        };
        check_seq(&ch, settings.min_channel_seq, seen).map_err(|e| e.to_string())?;
        if let Some(c) = current {
            if c.seq == ch.seq {
                return Ok(c.clone());
            }
        }
        // An unreadable history must not let a channel move a pack backward
        // or drop versions pinned runs still need.
        let history: ChannelHistory = match store.meta_get(ChannelHistory::META_KEY) {
            Ok(None) => ChannelHistory::default(),
            Ok(Some(v)) => serde_json::from_str(&v).map_err(|_| "channel history unreadable")?,
            Err(_) => return Err("channel history unreadable".into()),
        };
        history.check(&ch).map_err(|e| e.to_string())?;
        let mut packs = Vec::new();
        for v in ch.loaded_versions() {
            let k = bundle_key(&v).map_err(|e| e.to_string())?;
            let b = r2_get(env, &k, MAX_BUNDLE_BYTES)
                .await?
                .ok_or_else(|| format!("{k} not found"))?;
            packs.push(load_bundle(&ch, &v, &b, &settings.pack_keys));
        }
        let built = LitePacks::build(&ch, packs, settings, now).map_err(|e| e.to_string())?;
        // Record the high-water mark before serving the channel, so an older
        // one can never be loaded after it.
        let next = history.after(&ch);
        if next != history {
            let v = serde_json::to_string(&next).map_err(|e| e.to_string())?;
            if !store.meta_put(ChannelHistory::META_KEY, &v) {
                return Err("channel history not recorded".into());
            }
        }
        if ch.seq > seen && !store.meta_put("channel_seq", &ch.seq.to_string()) {
            return Err("channel seq not recorded".into());
        }
        console_log!(
            "lite packs loaded: channel seq {} active {}",
            ch.seq,
            ch.active
        );
        for (tag, gateway) in &built.unrunnable {
            console_error!("{tag} needs gateway {gateway}; its runs wait for an upgrade");
        }
        Ok(Rc::new(built))
    }
}
