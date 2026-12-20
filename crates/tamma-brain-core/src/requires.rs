//! What a playbook version needs from the gateway that runs it.
//!
//! A playbook declares `requires: {"engine": ">=3", "gateway": ">=0.2.0"}`.
//! A gateway older than that (after a rollback, say) may not even know the
//! pack's fields, so the requirement is read from a lenient header before
//! the strict parse: the pack is then refused as "needs gateway ≥ X", not as
//! invalid, and runs pinned to it are left untouched.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{catalog::ENGINE_VERSION, semver::Version};

/// This build's gateway version (the workspace version).
pub const GATEWAY_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Minimum versions a playbook needs. CI works out the lowest allowed values
/// from the features the playbook uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequiresDef {
    /// Minimum engine version, `>=N`.
    pub engine: String,
    /// Minimum gateway version, `>=major.minor.patch`.
    pub gateway: String,
}

impl RequiresDef {
    pub fn at_least(engine: u32, gateway: &Version) -> Self {
        Self {
            engine: format!(">={engine}"),
            gateway: format!(">={gateway}"),
        }
    }

    /// The minimums, or `None` when either is not a `>=` range.
    pub fn parse(&self) -> Option<(u32, Version)> {
        Some((min_engine(&self.engine)?, min_gateway(&self.gateway)?))
    }
}

fn min_engine(s: &str) -> Option<u32> {
    let n = s.strip_prefix(">=")?;
    if n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

fn min_gateway(s: &str) -> Option<Version> {
    Version::parse(s.strip_prefix(">=")?)
}

/// The part of a pack every gateway can read. Unknown fields are ignored.
#[derive(Deserialize)]
struct Header {
    pack_id: String,
    version: String,
    workflows: Vec<HeaderWorkflow>,
}

#[derive(Deserialize)]
struct HeaderWorkflow {
    requires: Option<HeaderRequires>,
}

#[derive(Deserialize)]
struct HeaderRequires {
    engine: Option<String>,
    gateway: Option<String>,
}

/// A pack this gateway cannot run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unmet {
    /// `pack_id@version`.
    pub version_tag: String,
    /// The gateway it needs, `>=X.Y.Z`.
    pub gateway: String,
}

/// The requirement of `pack_json` this build does not meet, if any.
pub fn unmet(pack_json: &str) -> Option<Unmet> {
    unmet_by(pack_json, ENGINE_VERSION, &Version::parse(GATEWAY_VERSION)?)
}

/// [`unmet`] for a given engine and gateway version.
pub fn unmet_by(pack_json: &str, engine: u32, gateway: &Version) -> Option<Unmet> {
    let h: Header = serde_json::from_str(pack_json).ok()?;
    let mut blocked = false;
    let mut needs: Option<Version> = None;
    for r in h.workflows.iter().filter_map(|w| w.requires.as_ref()) {
        let g = r.gateway.as_deref().and_then(min_gateway);
        blocked |= r
            .engine
            .as_deref()
            .and_then(min_engine)
            .is_some_and(|e| e > engine);
        blocked |= g.as_ref().is_some_and(|g| g > gateway);
        needs = needs.max(g);
    }
    // Without a readable gateway minimum there is nothing typed to say; the
    // strict parse reports the pack.
    let needs = needs.filter(|_| blocked)?;
    Some(Unmet {
        version_tag: format!("{}@{}", h.pack_id, h.version),
        gateway: format!(">={needs}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pack::{CompiledPack, PlaybookRegistry, REFERENCE_PACK_JSON},
        CoreError,
    };

    /// The newest reference pack as `version`, needing `gateway`, with a
    /// field this build does not know.
    fn future(version: &str, gateway: &str) -> String {
        let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
        v["version"] = version.into();
        v["workflows"][0]["requires"] = serde_json::json!({"engine": ">=9999", "gateway": gateway});
        v["workflows"][0]["field_from_the_future"] = true.into();
        v.to_string()
    }

    #[test]
    fn ranges_are_minimums_only() {
        let r = |e: &str, g: &str| {
            RequiresDef {
                engine: e.into(),
                gateway: g.into(),
            }
            .parse()
        };
        assert_eq!(r(">=3", ">=0.2.0"), Some((3, Version::new(0, 2, 0))));
        for (e, g) in [
            ("3", ">=0.2.0"),
            (">=0", ">=0.2.0"),
            (">=+3", ">=0.2.0"),
            ("^3", ">=0.2.0"),
            (">=", ">=0.2.0"),
            (">=3", "0.2.0"),
            (">=3", ">=0.2"),
        ] {
            assert_eq!(r(e, g), None, "{e} {g}");
        }
    }

    #[test]
    fn a_pack_from_a_newer_gateway_is_refused_by_name_not_as_invalid() {
        let e = CompiledPack::compile(&future("9.0.0", ">=9.1.0"), &|_| None).expect_err("newer");
        match &e {
            CoreError::NeedsGateway {
                version_tag,
                gateway,
            } => {
                assert_eq!(version_tag, "reference@9.0.0");
                assert_eq!(gateway, ">=9.1.0");
            }
            other => panic!("{other}"),
        }
        let wire = e.to_wire(None);
        assert_eq!(wire.needs_gateway.as_deref(), Some(">=9.1.0"));
        assert_eq!(wire.message, "reference@9.0.0 needs gateway ≥ 9.1.0");
        assert_eq!(
            serde_json::to_value(wire.code).expect("code"),
            "WORKFLOW.NEEDS_GATEWAY"
        );
        assert!(wire.retry_after_ms.is_some());
    }

    #[test]
    fn a_met_requirement_compiles_and_a_malformed_one_is_an_error() {
        let with = |r: serde_json::Value| {
            let mut v: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
            v["workflows"][0]["requires"] = r;
            CompiledPack::compile(&v.to_string(), &|_| None)
        };
        let here = RequiresDef::at_least(
            ENGINE_VERSION,
            &Version::parse(GATEWAY_VERSION).expect("version"),
        );
        with(serde_json::to_value(here).expect("json")).expect("met");
        assert!(matches!(
            with(serde_json::json!({"engine": "3", "gateway": ">=0.1.0"})),
            Err(CoreError::Pack(_))
        ));
    }

    #[test]
    fn pinned_runs_wait_for_the_gateway_and_new_runs_use_what_it_can_run() {
        let needs = [("reference@9.0.0".to_string(), ">=9.1.0".to_string())];
        let newest = CompiledPack::reference().expect("reference");
        let tag = newest.version_tag.clone();
        let reg =
            PlaybookRegistry::with_unrunnable(vec![newest], vec![], needs.clone().into(), None, 1);
        assert!(matches!(
            reg.resolve_pinned("reference@9.0.0", "issue-to-pr", "9.0.0"),
            Err(CoreError::NeedsGateway { gateway, .. }) if gateway == ">=9.1.0"
        ));
        let (p, _) = reg.resolve_new("t", "issue-to-pr").expect("runnable");
        assert_eq!(p.version_tag, tag);
        // Nothing of the active pack runs here: a new run gets that pack's
        // need, whatever else is listed.
        let mut other: serde_json::Value = serde_json::from_str(REFERENCE_PACK_JSON).expect("json");
        other["pack_id"] = "acme".into();
        other["workflows"][0]["workflow_id"] = "acme-flow".into();
        let other = CompiledPack::compile(&other.to_string(), &|_| None).expect("acme");
        let needs = [
            ("reference@10.0.0".to_string(), ">=9.2.0".to_string()),
            ("reference@9.0.0".to_string(), ">=9.1.0".to_string()),
            ("zeta@1.0.0".to_string(), ">=99.0.0".to_string()),
        ];
        let reg = PlaybookRegistry::with_unrunnable(
            vec![],
            vec![other],
            needs.into(),
            Some("reference@10.0.0".into()),
            1,
        );
        assert!(matches!(
            reg.resolve_new("t", "issue-to-pr"),
            Err(CoreError::NeedsGateway { version_tag, gateway })
                if version_tag == "reference@10.0.0" && gateway == ">=9.2.0"
        ));
        assert!(reg.can_start().is_err());
    }
}
