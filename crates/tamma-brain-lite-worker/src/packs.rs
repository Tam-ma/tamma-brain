//! The flow store in R2, read through a bucket binding.

use tamma_brain_lite::packs::StoreReader;
use worker::Env;

/// The bucket the flows repository's CI publishes Lite's packs to.
const BUCKET: &str = "FLOWS";

pub struct R2Store<'a>(pub &'a Env);

impl StoreReader for R2Store<'_> {
    async fn get(&self, key: &str, max: usize) -> Result<Option<Vec<u8>>, String> {
        let failed = |e: worker::Error| format!("{key}: {e}");
        let bucket = self.0.bucket(BUCKET).map_err(failed)?;
        let Some(obj) = bucket.get(key).execute().await.map_err(failed)? else {
            return Ok(None);
        };
        if obj.size() as usize > max {
            return Err(format!("{key} is larger than {max} bytes"));
        }
        let body = obj.body().ok_or_else(|| format!("{key} has no body"))?;
        body.bytes().await.map(Some).map_err(failed)
    }
}
