//! A made-up pack for tests: three versions of `sample`, which between them
//! use every kind of stage. Real flows live in Tam-ma/flows.

use crate::{
    error::CoreResult,
    pack::{CompiledPack, PlaybookRegistry},
};

/// `sample@1.0.0`: serves protocol v1, and has the flows with sub-flows.
pub const V1_0_0: &str = include_str!("../tests/sample-packs/sample/1.0.0.json");
/// `sample@1.1.0`: v2 only, with delivery steps and fixed turn budgets.
pub const V1_1_0: &str = include_str!("../tests/sample-packs/sample/1.1.0.json");
/// `sample@1.1.1`: 1.1.0 without the budgets.
pub const V1_1_1: &str = include_str!("../tests/sample-packs/sample/1.1.1.json");
/// The newest version.
pub const LATEST: &str = V1_1_1;

/// Every version, newest first.
pub fn all() -> CoreResult<Vec<CompiledPack>> {
    [V1_1_1, V1_1_0, V1_0_0]
        .into_iter()
        .map(|p| CompiledPack::compile(p, &|_| None))
        .collect()
}

pub fn latest() -> CoreResult<CompiledPack> {
    CompiledPack::compile(LATEST, &|_| None)
}

pub fn v1_0_0() -> CoreResult<CompiledPack> {
    CompiledPack::compile(V1_0_0, &|_| None)
}

/// The newest version active and the others draining.
pub fn registry(now_ms: u64) -> CoreResult<PlaybookRegistry> {
    let mut packs = all()?;
    let active = packs.remove(0);
    Ok(PlaybookRegistry::with_draining(active, packs, now_ms))
}
