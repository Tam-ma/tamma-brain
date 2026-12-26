//! Redis key namespace (standalone Redis).
//!
//! Every key starts with the configured prefix (default `tamma:brain:v1`).
//! Standalone Redis is the supported deployment; Lua scripts may touch keys
//! across different namespaces (for example a run's key, its ownership index,
//! and the seat's erasure marker):
//!
//! | Key | Type | Purpose |
//! |---|---|---|
//! | `<p>:dpop:<hex proof id>` | string | single-use DPoP proof id (`PX` TTL) |
//! | `<p>:idem:{<hex scope>}:<op>:<step_seq>` | string | `fingerprint(32) ‖ response body` (`PX` TTL) |
//! | `<p>:hwm:{<hex scope>}` | string | per-run high-water step (`PX` TTL) |
//! | `<p>:pos:{<hex scope>}` | string | a child run's position (`RunPosition`), deleted when the run ends |
//! | `<p>:term:{<hex scope>}` | string | terminal response record, kept until root ends + 7 days |
//! | `<p>:head:{<hex scope>}` | string | `<since ms>|<newest sealed token>` of a run (`RunHead`), deleted when the run ends |
//! | `<p>:seat_runs:<hex seat hash>` | set | root run scopes belonging to a seat (opaque SHA-256 of tenant + seat) |
//! | `<p>:root_keys:<hex root scope>` | set | exact Redis key names belonging to a root run and its children |
//! | `<p>:dev:{<tenant>/<seat>}:active` | hash | `device_id → 32-byte public key` |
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

    /// A run's terminal record: its ending and proof as first sealed.
    /// Kept until its root run ends plus the terminal TTL (7 days by default).
    pub fn term(&self, scope: &[u8; 16]) -> String {
        format!("{}:term:{{{}}}", self.prefix, hex::encode(scope))
    }

    pub fn hwm(&self, scope: &[u8; 16]) -> String {
        format!("{}:hwm:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// A run's position, kept while the child is open and deleted when it ends.
    pub fn pos(&self, scope: &[u8; 16]) -> String {
        format!("{}:pos:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// A run's newest token and since when the older ones are refused
    /// (`RunHead`), no TTL: kept until the root's closing deadline.
    pub fn head(&self, scope: &[u8; 16]) -> String {
        format!("{}:head:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// Root cancel-by-id metadata (`outcome`, `ended`, `ended_code`,
    /// `done_actions`, `open_actions`), kept until the root's closing deadline.
    pub fn cancel_meta(&self, root_scope: &[u8; 16]) -> String {
        format!(
            "{}:cancel_meta:{{{}}}",
            self.prefix,
            hex::encode(root_scope)
        )
    }

    /// Owning root scope hex for a non-root (child or request-id) scope.
    pub fn scope_owner(&self, scope: &[u8; 16]) -> String {
        format!("{}:scope_owner:{{{}}}", self.prefix, hex::encode(scope))
    }

    /// Per-seat index of open and kept root run scopes (opaque SHA-256 of
    /// tenant + seat, across all pools).
    pub fn seat_runs(&self, tenant: &str, seat: &str) -> String {
        let digest = tamma_brain_core::util::sha256(&[
            b"tamma-brain-seat-runs:v1\0",
            tenant.as_bytes(),
            b"\0",
            seat.as_bytes(),
        ]);
        format!("{}:seat_runs:{}", self.prefix, hex::encode(digest))
    }

    /// Per-seat set of currently open root run scopes (O(1) completion check).
    pub fn seat_open(&self, tenant: &str, seat: &str) -> String {
        let digest = tamma_brain_core::util::sha256(&[
            b"tamma-brain-seat-runs:v1\0",
            tenant.as_bytes(),
            b"\0",
            seat.as_bytes(),
        ]);
        format!("{}:seat_open:{}", self.prefix, hex::encode(digest))
    }

    /// Per-root index of exact Redis key names belonging to a root run and all
    /// of its children.
    pub fn root_keys(&self, root_scope: &[u8; 16]) -> String {
        format!("{}:root_keys:{}", self.prefix, hex::encode(root_scope))
    }

    /// Prefix for all `root_keys` set keys (used inside Lua scripts to bound
    /// `seat_runs` TTL by its longest live root).
    pub fn root_keys_prefix(&self) -> String {
        format!("{}:root_keys:", self.prefix)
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
