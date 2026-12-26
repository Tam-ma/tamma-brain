//! Redis key namespace.
//!
//! Every key starts with the configured prefix (default `tamma:brain:v1`).
//! Keys that a single Lua script touches together share a Redis Cluster hash
//! tag (`{...}`), so the scripts stay valid on a sharded deployment:
//!
//! | Key | Type | Purpose |
//! |---|---|---|
//! | `<p>:dpop:<hex proof id>` | string | single-use DPoP proof id (`PX` TTL) |
//! | `<p>:idem:{<hex scope>}:<op>:<step_seq>` | string | `fingerprint(32) ‖ response body` (`PX` TTL) |
//! | `<p>:hwm:{<hex scope>}` | string | per-run high-water step (`PX` TTL) |
//! | `<p>:pos:{<hex scope>}` | string | a child run's position (`RunPosition`), no TTL: deleted when the run ends |
//! | `<p>:dev:{<tenant>/<seat>}:active` | hash | `device_id → 32-byte public key` |
//! | `<p>:head:{<hex scope>}` | string | `<since ms>|<newest sealed token>` of a run (`RunHead`), no TTL: deleted when the run ends |
//! | `<p>:dev:{<tenant>/<seat>}:revoked` | set | revoked device-id tombstones (`PX` TTL once the seat is erased) |
//! | `<p>:pin:{<pool>}:<tenant>` | string | tenant → pinned cell id |
//! | `<p>:cell_cnt:{<pool>}` | hash | `cell_id → pinned tenant count` |
//! | `<p>:cells:{cells}:map` | hash | `cell_id → JSON CellInfo` (both pools) |
//! | `<p>:cells:{cells}:ver` | string | cell registry version (`INCR` on every write) |
//!
//! Tenant, seat, device and cell ids are validated with
//! [`tamma_brain_core::util::is_valid_id`] (`[A-Za-z0-9._:-]`), which excludes
//! `/`, `{` and `}`, so the composed keys are unambiguous.

use tamma_brain_core::{store::Op, util::is_valid_id};
use tamma_brain_protocol::CellPool;

use crate::pool::ConfigError;

/// Default key prefix.
pub const DEFAULT_PREFIX: &str = "tamma:brain:v1";
const MAX_PREFIX_CHARS: usize = 64;

#[derive(Debug, Clone)]
pub struct KeySpace {
    prefix: String,
}

fn op_name(op: Op) -> &'static str {
    match op {
        Op::Start => "start",
        Op::NextStep => "next",
        Op::Respond => "respond",
        Op::Cancel => "cancel",
    }
}

impl KeySpace {
    /// Validate a prefix: non-empty, ≤ 64 chars, printable ASCII without
    /// whitespace or hash-tag braces.
    pub fn new(prefix: &str) -> Result<Self, ConfigError> {
        let ok = !prefix.is_empty()
            && prefix.len() <= MAX_PREFIX_CHARS
            && prefix
                .bytes()
                .all(|b| b.is_ascii_graphic() && b != b'{' && b != b'}');
        if !ok {
            return Err(ConfigError(
                "TAMMA_BRAIN_REDIS_PREFIX must be 1-64 printable ASCII chars without braces",
            ));
        }
        Ok(Self {
            prefix: prefix.trim_end_matches(':').to_string(),
        })
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn dpop(&self, id: &[u8; 32]) -> String {
        format!("{}:dpop:{}", self.prefix, hex::encode(id))
    }

    pub fn idem(&self, scope: &[u8; 16], op: Op, step_seq: u32) -> String {
        format!(
            "{}:idem:{{{}}}:{}:{}",
            self.prefix,
            hex::encode(scope),
            op_name(op),
            step_seq
        )
    }

    /// A run's terminal record: its ending and proof as first sealed. No
    /// TTL; it outlives the position and the mark, so a run ends once.
    pub fn term(&self, scope: &[u8; 16]) -> String {
        format!("{}:term:{{{}}}", self.prefix, hex::encode(scope))
    }

    pub fn hwm(&self, scope: &[u8; 16]) -> String {
        format!("{}:hwm:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// A run's position, kept with its high-water mark (same hash slot).
    pub fn pos(&self, scope: &[u8; 16]) -> String {
        format!("{}:pos:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// A run's newest token and since when the older ones are refused
    /// (`RunHead`), no TTL: deleted when the run ends.
    pub fn head(&self, scope: &[u8; 16]) -> String {
        format!("{}:head:{{{}}}", self.prefix, hex::encode(scope))
    }

    pub fn head_pattern(&self) -> String {
        format!("{}:head:*", self.prefix)
    }

    pub fn term_pattern(&self) -> String {
        format!("{}:term:*", self.prefix)
    }

    /// Extracts the 16-byte run scope from `<prefix>:(head|term):{<32-hex>}`.
    pub fn parse_run_scope(key: &str) -> Option<[u8; 16]> {
        let start = key.rfind('{')?;
        let end = key.rfind('}')?;
        if end <= start + 1 {
            return None;
        }
        let hex_str = &key[start + 1..end];
        if hex_str.len() != 32 {
            return None;
        }
        let bytes = hex::decode(hex_str).ok()?;
        let mut scope = [0u8; 16];
        scope.copy_from_slice(&bytes);
        Some(scope)
    }

    /// `(active, revoked)` keys of a seat; `None` for ids that fail
    /// validation.
    pub fn devices(&self, tenant: &str, seat: &str) -> Option<(String, String)> {
        if !is_valid_id(tenant) || !is_valid_id(seat) {
            return None;
        }
        let base = format!("{}:dev:{{{tenant}/{seat}}}", self.prefix);
        Some((format!("{base}:active"), format!("{base}:revoked")))
    }

    /// `(pin, cell_cnt)` keys; `None` for an invalid tenant id.
    pub fn pin(&self, pool: CellPool, tenant: &str) -> Option<(String, String)> {
        if !is_valid_id(tenant) {
            return None;
        }
        Some((
            format!("{}:pin:{{{}}}:{tenant}", self.prefix, pool.as_str()),
            self.cell_count(pool),
        ))
    }

    pub fn cell_count(&self, pool: CellPool) -> String {
        format!("{}:cell_cnt:{{{}}}", self.prefix, pool.as_str())
    }

    /// `(map, ver)` keys of the shared cell registry. Both pools share one
    /// hash so a cell id stays unique across pools in a single atomic check.
    pub fn cell_registry(&self) -> (String, String) {
        let base = format!("{}:cells:{{cells}}", self.prefix);
        (format!("{base}:map"), format!("{base}:ver"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_and_validation() {
        let k = KeySpace::new("tamma:brain:v1:").expect("prefix");
        assert_eq!(k.prefix(), "tamma:brain:v1");
        assert_eq!(
            k.idem(&[0xab; 16], Op::NextStep, 7),
            format!("tamma:brain:v1:idem:{{{}}}:next:7", "ab".repeat(16))
        );
        assert_eq!(
            k.pin(CellPool::Saas, "t-1").expect("pin").0,
            "tamma:brain:v1:pin:{saas}:t-1"
        );
        assert_eq!(
            k.devices("t", "s").expect("dev").1,
            "tamma:brain:v1:dev:{t/s}:revoked"
        );
        assert_eq!(
            k.cell_registry(),
            (
                "tamma:brain:v1:cells:{cells}:map".to_string(),
                "tamma:brain:v1:cells:{cells}:ver".to_string()
            )
        );
        assert!(k.devices("t/x", "s").is_none());
        assert!(k.pin(CellPool::Desktop, "a}b").is_none());
        for bad in ["", "a b", "a{b", &"x".repeat(65)] {
            assert!(KeySpace::new(bad).is_err());
        }
    }
}
