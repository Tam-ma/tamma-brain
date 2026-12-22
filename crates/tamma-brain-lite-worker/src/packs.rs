//! The flow store in R2, read through a bucket binding.

use tamma_brain_lite::packs::StoreReader;
use worker::Env;

/// The bucket the flows repository's CI publishes Lite's packs to.
pub const LITE_FLOWS: &str = "FLOWS";
/// The brain flow store (Elsa cells' flows), served read-only by the relay.
pub const BRAIN_FLOWS: &str = "BRAIN_FLOWS";

/// One R2 binding of the Worker, by name.
pub struct R2Store<'a>(pub &'a Env, pub &'static str);

impl StoreReader for R2Store<'_> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        let failed = |e: worker::Error| format!("{key}: {e}");
        let bucket = self.0.bucket(self.1).map_err(failed)?;
        let Some(obj) = bucket.get(key).execute().await.map_err(failed)? else {
            return Ok(None);
        };
        if obj.size() > max as u64 {
            return Err(tamma_brain_lite::packs::too_large(key, max));
        }
        let body = obj.body().ok_or_else(|| format!("{key} has no body"))?;
        body.bytes().await.map(Some).map_err(failed)
    }
}
