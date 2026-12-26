//! Shared-store behaviour across two independent gateway "replicas".
//!
//! Each replica owns its own connection pool (its own `RedisShared`), exactly
//! as two gateway processes would. By default the tests run against the
//! in-process RESP2 mock; the `live_*` variants run the same suite against a
//! real Redis when `TEST_REDIS_URL` is set (`cargo test -- --ignored`).

use std::{sync::Arc, time::Duration};

use ed25519_dalek::SigningKey;
use rand::rngs::OsRng;
use tamma_brain_core::{
    auth::{DeviceRegistry, ReplayStore, SEAT_ERASE_GRACE_MS},
    cells::{CellDirectory, CellRegistryStore, TenantCellStore},
    store::{IdemKey, IdemOutcome, IdempotencyStore, Op, PositionWrite},
    CoreError,
};
use tamma_brain_protocol::{
    admin::{AdminRegisterCellRequest, CellStatus},
    CellPool,
};
use tamma_brain_redis::{mock::MockRedis, RedisConfig, RedisStores, StoreSettings};

fn settings() -> StoreSettings {
    StoreSettings {
        idempotency_ttl_ms: 60_000,
        high_water_ttl_ms: 120_000,
        max_devices_per_seat: 3,
        ..StoreSettings::default()
    }
}

fn replica(url: &str, prefix: &str) -> RedisStores {
    let cfg = RedisConfig::new(url)
        .with_prefix(prefix)
        .with_pool_size(4)
        .with_timeout(Duration::from_millis(2_000));
    RedisStores::connect(&cfg, settings()).expect("connect")
}

fn pair(url: &str, prefix: &str) -> (RedisStores, RedisStores) {
    (replica(url, prefix), replica(url, prefix))
}

fn unique_prefix() -> String {
    format!(
        "tamma:brain:test:{}",
        hex::encode(rand::random::<[u8; 6]>())
    )
}

// ---------------------------------------------------------------------------
// Suite (backend-agnostic)
// ---------------------------------------------------------------------------

mod suite {
    use super::*;

    pub fn replay(a: &RedisStores, b: &RedisStores) {
        let id: [u8; 32] = rand::random();
        assert!(a.replay.check_and_insert(id, 61_000, 1_000), "first use");
        assert!(
            !b.replay.check_and_insert(id, 61_000, 1_000),
            "replayed on B"
        );
        assert!(
            !a.replay.check_and_insert(id, 61_000, 2_000),
            "replayed on A"
        );
        let other: [u8; 32] = rand::random();
        assert!(b.replay.check_and_insert(other, 61_000, 1_000));
        assert_eq!(a.replay.purge(10_000_000), 0);
    }

    fn k(scope: [u8; 16], seq: u32, op: Op) -> IdemKey {
        IdemKey {
            scope,
            step_seq: seq,
            op,
        }
    }

    pub fn idempotency(a: &RedisStores, b: &RedisStores) {
        let scope: [u8; 16] = rand::random();
        let fp: [u8; 32] = rand::random();
        let other_fp: [u8; 32] = rand::random();
        let body: Arc<[u8]> = Arc::from(&br#"{"step":1}"#[..]);

        assert_eq!(b.idempotency.high_water(&scope, 0), Ok(None));
        assert_eq!(
            a.idempotency.lookup(&k(scope, 1, Op::NextStep), &fp, 0),
            IdemOutcome::Miss
        );
        assert_eq!(
            a.idempotency
                .store(k(scope, 1, Op::NextStep), fp, body.clone(), 0),
            IdemOutcome::Miss
        );
        // Replica B sees A's answer, high-water mark and conflicts.
        assert_eq!(
            b.idempotency.lookup(&k(scope, 1, Op::NextStep), &fp, 0),
            IdemOutcome::Hit(body.clone())
        );
        assert_eq!(
            b.idempotency
                .lookup(&k(scope, 1, Op::NextStep), &other_fp, 0),
            IdemOutcome::Conflict
        );
        assert_eq!(b.idempotency.high_water(&scope, 0), Ok(Some(1)));
        // A position is written with the mark it follows, and read on B.
        let pos_scope: [u8; 16] = rand::random();
        let position = tamma_brain_core::store::RunPosition {
            answered: 3,
            step_seq: 4,
            prev_receipt_hash: rand::random(),
            total_steps: 3,
            run_started_ms: 1_800_000_000_000,
            bookmark: tamma_brain_core::store::bookmark_tag("bookmark-made-up"),
        };
        assert_eq!(
            b.idempotency.run_mark(&pos_scope, 0),
            Ok(tamma_brain_core::store::RunMark::default())
        );
        assert_eq!(
            a.idempotency.store_at(
                k(pos_scope, 3, Op::NextStep),
                fp,
                body.clone(),
                PositionWrite::Set(&position),
                0
            ),
            IdemOutcome::Miss
        );
        assert_eq!(
            b.idempotency.run_mark(&pos_scope, 0),
            Ok(tamma_brain_core::store::RunMark {
                high_water: Some(3),
                position: Some(position.clone()),
            })
        );
        // A losing store leaves it.
        let other = tamma_brain_core::store::RunPosition {
            step_seq: 9,
            ..position.clone()
        };
        assert_eq!(
            b.idempotency.store_at(
                k(pos_scope, 3, Op::NextStep),
                other_fp,
                body.clone(),
                PositionWrite::Set(&other),
                0
            ),
            IdemOutcome::Conflict
        );
        assert_eq!(
            a.idempotency
                .run_mark(&pos_scope, 0)
                .expect("mark")
                .position,
            Some(position.clone())
        );
        // The run's end deletes it, in the same write.
        assert_eq!(
            b.idempotency.store_at(
                k(pos_scope, 4, Op::NextStep),
                fp,
                body.clone(),
                PositionWrite::Clear,
                0
            ),
            IdemOutcome::Miss
        );
        assert_eq!(
            a.idempotency.run_mark(&pos_scope, 0),
            Ok(tamma_brain_core::store::RunMark {
                high_water: Some(4),
                position: None,
            })
        );
        // And so does clearing it (a cancelled parent's child).
        a.idempotency.store_at(
            k(pos_scope, 5, Op::NextStep),
            fp,
            body.clone(),
            PositionWrite::Set(&position),
            0,
        );
        assert_eq!(b.idempotency.clear_positions(&[pos_scope]), Ok(()));
        assert_eq!(
            a.idempotency
                .run_mark(&pos_scope, 0)
                .expect("mark")
                .position,
            None
        );
        // Concurrent duplicate store on B returns A's bytes, not a second Miss.
        assert_eq!(
            b.idempotency
                .store(k(scope, 1, Op::NextStep), fp, Arc::from(&b"other"[..]), 0),
            IdemOutcome::Hit(body.clone())
        );
        assert_eq!(
            b.idempotency
                .store(k(scope, 1, Op::NextStep), other_fp, body.clone(), 0),
            IdemOutcome::Conflict
        );
        // High-water is a max, and only next-step ops move it.
        b.idempotency
            .store(k(scope, 5, Op::NextStep), fp, body.clone(), 0);
        a.idempotency
            .store(k(scope, 3, Op::NextStep), fp, body.clone(), 0);
        assert_eq!(a.idempotency.high_water(&scope, 0), Ok(Some(5)));
        let start_scope: [u8; 16] = rand::random();
        assert_eq!(
            a.idempotency
                .store(k(start_scope, 0, Op::Start), fp, body.clone(), 0),
            IdemOutcome::Miss
        );
        assert_eq!(b.idempotency.high_water(&start_scope, 0), Ok(None));
        // Start and next-step keys never collide.
        assert_eq!(
            b.idempotency
                .lookup(&k(start_scope, 0, Op::NextStep), &fp, 0),
            IdemOutcome::Miss
        );
        // Empty and binary bodies round-trip exactly.
        let bin: Arc<[u8]> = Arc::from((0u8..=255).collect::<Vec<_>>());
        a.idempotency
            .store(k(scope, 9, Op::NextStep), fp, bin.clone(), 0);
        assert_eq!(
            b.idempotency.lookup(&k(scope, 9, Op::NextStep), &fp, 0),
            IdemOutcome::Hit(bin)
        );
        let empty: Arc<[u8]> = Arc::from(&b""[..]);
        a.idempotency
            .store(k(scope, 10, Op::NextStep), fp, empty.clone(), 0);
        assert_eq!(
            b.idempotency.lookup(&k(scope, 10, Op::NextStep), &fp, 0),
            IdemOutcome::Hit(empty)
        );
        // Atomic cross-op claim: cancelling locks the run (`u32::MAX`) so a
        // racing respond or next-step on the same step_seq fails with Conflict,
        // while an identical cancel replays idempotently.
        let race_scope: [u8; 16] = rand::random();
        assert_eq!(
            a.idempotency
                .store(k(race_scope, 5, Op::Cancel), fp, body.clone(), 0),
            IdemOutcome::Miss
        );
        assert_eq!(
            b.idempotency
                .store(k(race_scope, 5, Op::Cancel), fp, body.clone(), 0),
            IdemOutcome::Hit(body.clone())
        );
        assert_eq!(
            b.idempotency
                .store(k(race_scope, 5, Op::Respond), other_fp, body.clone(), 0),
            IdemOutcome::Conflict
        );
        assert_eq!(
            b.idempotency
                .store(k(race_scope, 6, Op::NextStep), other_fp, body.clone(), 0),
            IdemOutcome::Conflict
        );
        assert_eq!(a.idempotency.high_water(&race_scope, 0), Ok(Some(u32::MAX)));
        assert_eq!(a.idempotency.purge_expired(u64::MAX), 0);
    }

    pub fn devices(a: &RedisStores, b: &RedisStores) {
        let tenant = format!("tenant-{}", hex::encode(rand::random::<[u8; 4]>()));
        let seat = "seat-1";
        let d1 = SigningKey::generate(&mut OsRng).verifying_key();
        let d2 = SigningKey::generate(&mut OsRng).verifying_key();
        let intruder = SigningKey::generate(&mut OsRng).verifying_key();

        // Bootstrap: first device on A.
        a.devices
            .register(&tenant, seat, "dev-1", d1, true)
            .expect("bootstrap");
        assert_eq!(
            b.devices.get(&tenant, seat, "dev-1").map(|v| v.to_bytes()),
            Some(d1.to_bytes())
        );
        // Idempotent re-register on B; different key conflicts.
        b.devices
            .register(&tenant, seat, "dev-1", d1, true)
            .expect("idempotent");
        assert!(matches!(
            b.devices.register(&tenant, seat, "dev-1", intruder, false),
            Err(CoreError::Conflict(_))
        ));
        // A second bootstrap-only device is refused once the seat has one.
        assert!(matches!(
            b.devices.register(&tenant, seat, "dev-2", d2, true),
            Err(CoreError::Unauthorized(_))
        ));
        b.devices
            .register(&tenant, seat, "dev-2", d2, false)
            .expect("authorized second device");

        // Revocation on B is immediately visible on A.
        assert!(b.devices.revoke(&tenant, seat, "dev-1"));
        assert!(a.devices.get(&tenant, seat, "dev-1").is_none());
        assert!(!a.devices.revoke(&tenant, seat, "dev-1"), "already revoked");
        assert!(matches!(
            a.devices.register(&tenant, seat, "dev-1", d1, false),
            Err(CoreError::Forbidden(_))
        ));
        // Losing the last device does not reopen bootstrap.
        assert!(a.devices.revoke(&tenant, seat, "dev-2"));
        assert!(matches!(
            b.devices.register(&tenant, seat, "dev-3", intruder, true),
            Err(CoreError::Unauthorized(_))
        ));

        // Per-seat cap (3) counts only active devices.
        let seat2 = "seat-2";
        for i in 0..3 {
            let vk = SigningKey::generate(&mut OsRng).verifying_key();
            let r = if i % 2 == 0 { a } else { b };
            r.devices
                .register(&tenant, seat2, &format!("d{i}"), vk, false)
                .expect("under cap");
        }
        let extra = SigningKey::generate(&mut OsRng).verifying_key();
        assert!(matches!(
            b.devices.register(&tenant, seat2, "d3", extra, false),
            Err(CoreError::Forbidden(_))
        ));
        // Same device id on another seat / tenant is independent.
        assert!(a.devices.get(&tenant, "seat-x", "dev-2").is_none());
        assert!(a.devices.get("other-tenant", seat, "dev-2").is_none());
        // Invalid ids never reach Redis key space.
        assert!(a.devices.get(&tenant, "bad/seat", "d0").is_none());
        assert!(matches!(
            a.devices.register(&tenant, seat2, "bad id", extra, false),
            Err(CoreError::BadRequest(_))
        ));
    }

    /// Seat erasure on one replica is seen by the other; the seat's
    /// tombstones remain (with a TTL) so nothing can be re-enrolled.
    pub fn erase_seat(a: &RedisStores, b: &RedisStores) {
        let tenant = format!("t-{}", hex::encode(rand::random::<[u8; 4]>()));
        let (seat, other) = ("seat-e", "seat-keep");
        let d1 = SigningKey::generate(&mut OsRng).verifying_key();
        let d2 = SigningKey::generate(&mut OsRng).verifying_key();
        a.devices
            .register(&tenant, seat, "dev-1", d1, true)
            .expect("bootstrap");
        a.devices
            .register(&tenant, seat, "dev-2", d2, false)
            .expect("second");
        b.devices
            .register(&tenant, other, "dev-1", d1, true)
            .expect("other seat");
        assert_eq!(b.devices.erase_seat(&tenant, seat, 0).expect("erase"), 2);
        assert!(a.devices.get(&tenant, seat, "dev-1").is_none());
        assert!(a.devices.get(&tenant, seat, "dev-2").is_none());
        assert!(a.devices.get(&tenant, other, "dev-1").is_some());
        assert!(matches!(
            a.devices.register(&tenant, seat, "dev-1", d1, false),
            Err(CoreError::Forbidden(_))
        ));
        // No registration at all while erased, bootstrap or not.
        for bootstrap in [true, false] {
            assert!(matches!(
                a.devices.register(&tenant, seat, "dev-3", d2, bootstrap),
                Err(CoreError::Forbidden(_))
            ));
        }
        assert!(!a.devices.revoke(&tenant, seat, "dev-1"));
        // Idempotent, and a seat that never had devices is closed too.
        assert_eq!(a.devices.erase_seat(&tenant, seat, 0).expect("again"), 0);
        assert_eq!(a.devices.erase_seat(&tenant, "never", 0).expect("empty"), 0);
        assert!(matches!(
            b.devices.register(&tenant, "never", "dev-1", d1, false),
            Err(CoreError::Forbidden(_))
        ));
        assert!(matches!(
            a.devices.erase_seat(&tenant, "bad/seat", 0),
            Err(CoreError::BadRequest(_))
        ));
    }

    fn reg(id: &str, pool: CellPool) -> AdminRegisterCellRequest {
        AdminRegisterCellRequest {
            cell_id: id.into(),
            pool,
            base_url: format!("http://{id}.cells.internal:8080"),
            region: "eu-1".into(),
            weight: 100,
            max_tenants: 0,
        }
    }

    pub fn pins(a: &RedisStores, b: &RedisStores) {
        let t = format!("tenant-{}", hex::encode(rand::random::<[u8; 4]>()));
        let p = CellPool::Desktop;
        assert_eq!(a.pins.get(p, &t), None);
        assert_eq!(a.pins.compare_and_set(p, &t, Some("c1"), "c2"), Err(None));
        assert_eq!(a.pins.compare_and_set(p, &t, None, "c1"), Ok(()));
        // B loses the race for the first pin and learns the winner.
        assert_eq!(
            b.pins.compare_and_set(p, &t, None, "c2"),
            Err(Some("c1".into()))
        );
        assert_eq!(b.pins.get(p, &t).as_deref(), Some("c1"));
        assert_eq!(
            b.pins.compare_and_set(p, &t, Some("c9"), "c2"),
            Err(Some("c1".into()))
        );
        assert_eq!(b.pins.compare_and_set(p, &t, Some("c1"), "c2"), Ok(()));
        assert_eq!(a.pins.tenant_count(p, "c1"), 0);
        assert_eq!(a.pins.tenant_count(p, "c2"), 1);
        // Same tenant id in the other pool is pinned independently.
        assert_eq!(a.pins.get(CellPool::Saas, &t), None);

        // Account deletion: B deletes the pin, A sees it gone and the cell's
        // count drops; a second delete finds nothing.
        let t2 = format!("{t}-2");
        assert_eq!(a.pins.compare_and_set(p, &t2, None, "c2"), Ok(()));
        assert_eq!(a.pins.tenant_count(p, "c2"), 2);
        assert_eq!(b.pins.forget(p, &t), Ok(true));
        assert_eq!(a.pins.get(p, &t), None);
        assert_eq!(a.pins.tenant_count(p, "c2"), 1);
        assert_eq!(b.pins.forget(p, &t), Ok(false));
        assert_eq!(b.pins.forget(p, &t2), Ok(true));
        assert_eq!(a.pins.tenant_count(p, "c2"), 0);
    }

    /// Two `CellDirectory` replicas over the same Redis converge on identical
    /// sticky, least-loaded placement.
    pub fn placement_converges(a: &RedisStores, b: &RedisStores) {
        let sfx = hex::encode(rand::random::<[u8; 3]>());
        let ra = CellDirectory::new(a.pins.clone());
        let rb = CellDirectory::new(b.pins.clone());
        for d in [&ra, &rb] {
            d.register_cell(&reg(&format!("desk-{sfx}-1"), CellPool::Desktop))
                .expect("c1");
            d.register_cell(&reg(&format!("desk-{sfx}-2"), CellPool::Desktop))
                .expect("c2");
            d.register_cell(&reg(&format!("saas-{sfx}-1"), CellPool::Saas))
                .expect("s1");
        }
        let mut counts = std::collections::HashMap::<String, u32>::new();
        for i in 0..40 {
            let t = format!("t-{sfx}-{i}");
            // Alternate which replica places the tenant first.
            let (first, second) = if i % 2 == 0 { (&ra, &rb) } else { (&rb, &ra) };
            let c1 = first.assign_tenant(CellPool::Desktop, &t).expect("place");
            let c2 = second.assign_tenant(CellPool::Desktop, &t).expect("sticky");
            assert_eq!(c1.cell_id, c2.cell_id, "replicas agree for {t}");
            assert_eq!(
                second.assign_tenant(CellPool::Saas, &t).expect("saas").pool,
                CellPool::Saas
            );
            *counts.entry(c1.cell_id).or_default() += 1;
        }
        // Shared counts mean the two replicas balance as one.
        assert_eq!(counts.len(), 2);
        assert!(counts.values().all(|n| *n == 20), "{counts:?}");

        // Draining a cell on both replicas moves new runs off it, identically.
        let t = format!("t-{sfx}-0");
        let before = ra.assign_tenant(CellPool::Desktop, &t).expect("a").cell_id;
        ra.drain_cell(&before).expect("drain a");
        rb.drain_cell(&before).expect("drain b");
        let after_a = ra.assign_tenant(CellPool::Desktop, &t).expect("a2").cell_id;
        let after_b = rb.assign_tenant(CellPool::Desktop, &t).expect("b2").cell_id;
        assert_ne!(before, after_a);
        assert_eq!(after_a, after_b);
    }

    /// A gateway replica's cell directory backed by the shared registry.
    pub fn cell_replica(s: &RedisStores) -> CellDirectory {
        let d = CellDirectory::with_registry(s.pins.clone(), s.cells.clone());
        d.sync_from_registry().expect("initial sync");
        d
    }

    /// Cell lifecycle changes made on any replica reach every replica.
    pub fn cell_registry(a: &RedisStores, b: &RedisStores, c: &RedisStores) {
        let (ra, rb) = (cell_replica(a), cell_replica(b));
        let cell = "desktop-cell-1";

        // 1. Registered on A → B syncs and routes new runs there.
        ra.register_cell(&reg(cell, CellPool::Desktop))
            .expect("register on A");
        assert_eq!(
            ra.get(cell).expect("A sees its write").status,
            CellStatus::Active
        );
        assert!(rb.sync_from_registry().expect("sync B"), "B reloads");
        assert!(
            !rb.sync_from_registry().expect("sync B"),
            "unchanged → no reload"
        );
        assert_eq!(rb.synced_version(), ra.synced_version());
        let t = format!("tenant-{}", hex::encode(rand::random::<[u8; 4]>()));
        assert_eq!(
            rb.assign_tenant(CellPool::Desktop, &t)
                .expect("place on B")
                .cell_id,
            cell
        );

        // 2. Drained on A → B stops placing new runs, pinned runs continue.
        ra.drain_cell(cell).expect("drain on A");
        assert!(rb.sync_from_registry().expect("sync B"));
        let fresh = format!("{t}-new");
        assert!(matches!(
            rb.assign_tenant(CellPool::Desktop, &fresh),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert!(matches!(
            rb.assign_tenant(CellPool::Desktop, &t),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert_eq!(
            rb.route_pinned(CellPool::Desktop, cell)
                .expect("in-flight continues")
                .status,
            CellStatus::Draining
        );

        // 5. A new replica C boots and seeds its static list while the cell
        //    drains: the cell stays draining (never re-activated).
        let rc = cell_replica(c);
        assert!(!rc
            .seed_cell(&reg(cell, CellPool::Desktop))
            .expect("seed on C"));
        assert_eq!(rc.get(cell).expect("C synced").status, CellStatus::Draining);
        let (all, _) = c.cells.load_all().expect("load");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].status, CellStatus::Draining);
        assert_eq!(c.cells.seed_if_absent(&all[0]).expect("seed"), None);

        // 3. Marked offline on B → A syncs and returns 503 CELL.UNAVAILABLE.
        let (info, _) = b
            .cells
            .set_status(cell, CellStatus::Offline)
            .expect("offline");
        assert_eq!(info.status, CellStatus::Offline);
        assert_eq!(info.base_url, format!("http://{cell}.cells.internal:8080"));
        rb.sync_from_registry().expect("sync B");
        rb.set_offline(cell).expect("offline on B (idempotent)");
        assert!(ra.sync_from_registry().expect("sync A"));
        assert!(matches!(
            ra.route_pinned(CellPool::Desktop, cell),
            Err(CoreError::CellUnavailable { retry_after_ms }) if retry_after_ms > 0
        ));
        assert!(matches!(
            ra.drain_cell("never-registered"),
            Err(CoreError::NotFound(_))
        ));

        // 4. The same id in the SaaS pool is rejected atomically, from any
        //    replica, synced or not — and nothing is written.
        let before = a.cells.version().expect("version");
        for d in [&ra, &rb, &rc] {
            assert!(matches!(
                d.register_cell(&reg(cell, CellPool::Saas)),
                Err(CoreError::Conflict(_))
            ));
            assert!(matches!(
                d.seed_cell(&reg(cell, CellPool::Saas)),
                Err(CoreError::Conflict(_))
            ));
        }
        assert_eq!(a.cells.version().expect("version"), before, "no write");
        for d in [&ra, &rb, &rc] {
            d.sync_from_registry().expect("sync");
            assert!(d.list_pool(CellPool::Saas).is_empty());
            assert_eq!(d.get(cell).expect("cell").pool, CellPool::Desktop);
        }
    }
}

// ---------------------------------------------------------------------------
// Mock-backed (always run)
// ---------------------------------------------------------------------------

fn mock_pair() -> (MockRedis, RedisStores, RedisStores) {
    let m = MockRedis::start().expect("mock");
    let (a, b) = pair(&m.url(), "tamma:brain:v1");
    (m, a, b)
}

#[test]
fn replay_is_shared_across_replicas() {
    let (m, a, b) = mock_pair();
    suite::replay(&a, &b);
    // Keys are namespaced and carry a TTL.
    let names = m.key_names();
    assert!(names.iter().all(|k| k.starts_with("tamma:brain:v1:dpop:")));
    assert!(names.iter().all(|k| m.pttl(k).is_some_and(|t| t <= 60_000)));
}

#[test]
fn replay_entry_expiry_allows_reuse_after_ttl() {
    let (m, a, b) = mock_pair();
    let id: [u8; 32] = rand::random();
    assert!(a.replay.check_and_insert(id, 2_000, 1_000));
    let k = m.key_names().pop().expect("key");
    assert!(m.pttl(&k).is_some_and(|t| t <= 1_000));
    m.expire_now(&k);
    assert!(b.replay.check_and_insert(id, 2_000, 1_000));
}

#[test]
fn idempotency_is_shared_across_replicas() {
    let (m, a, b) = mock_pair();
    suite::idempotency(&a, &b);
    let names = m.key_names();
    assert!(names.iter().any(|k| k.starts_with("tamma:brain:v1:idem:{")));
    let hwm = names
        .iter()
        .find(|k| k.starts_with("tamma:brain:v1:hwm:{"))
        .expect("hwm key");
    assert!(m.pttl(hwm).is_some_and(|t| t > 60_000 && t <= 120_000));
}

#[test]
fn devices_are_shared_and_revocation_is_immediate() {
    let (_m, a, b) = mock_pair();
    suite::devices(&a, &b);
}

#[test]
fn seat_erasure_is_shared_and_its_tombstones_expire() {
    let (m, a, b) = mock_pair();
    suite::erase_seat(&a, &b);
    let names = m.key_names();
    // No active hash survives for an erased seat; tombstones carry the grace TTL.
    assert!(!names.iter().any(|k| k.contains("/seat-e}:active")));
    let tomb = names
        .iter()
        .find(|k| k.ends_with("/seat-e}:revoked"))
        .expect("tombstones");
    assert!(m
        .pttl(tomb)
        .is_some_and(|t| t > SEAT_ERASE_GRACE_MS - 60_000 && t <= SEAT_ERASE_GRACE_MS));
    // The untouched seat keeps a persistent active hash.
    let kept = names
        .iter()
        .find(|k| k.ends_with("/seat-keep}:active"))
        .expect("kept");
    assert_eq!(m.pttl(kept), None);
    // After the grace period nothing of the erased seat remains.
    m.expire_now(tomb);
    assert!(!m.key_names().iter().any(|k| k.contains("/seat-e}")));
}

#[test]
fn seat_erasure_fails_loudly_when_redis_is_down() {
    let (m, a, _b) = mock_pair();
    m.set_failing(true);
    assert!(matches!(
        a.devices.erase_seat("t", "s", 0),
        Err(CoreError::Internal(_))
    ));
}

#[test]
fn tenant_pins_are_shared() {
    let (_m, a, b) = mock_pair();
    suite::pins(&a, &b);
}

#[test]
fn placement_converges_across_replicas() {
    let (_m, a, b) = mock_pair();
    suite::placement_converges(&a, &b);
}

#[test]
fn concurrent_first_placement_from_many_threads_pins_once() {
    let (_m, a, b) = mock_pair();
    let dirs: Vec<Arc<CellDirectory>> = [&a, &b]
        .iter()
        .map(|s| {
            let d = CellDirectory::new(s.pins.clone());
            for i in 1..=4 {
                d.register_cell(&AdminRegisterCellRequest {
                    cell_id: format!("cell-{i}"),
                    pool: CellPool::Saas,
                    base_url: format!("http://cell-{i}:8080"),
                    region: String::new(),
                    weight: 100,
                    max_tenants: 0,
                })
                .expect("cell");
            }
            Arc::new(d)
        })
        .collect();
    let handles: Vec<_> = (0..16)
        .map(|i| {
            let d = dirs[i % 2].clone();
            std::thread::spawn(move || {
                d.assign_tenant(CellPool::Saas, "hot-tenant")
                    .map(|c| c.cell_id)
            })
        })
        .collect();
    let chosen: Vec<String> = handles
        .into_iter()
        .map(|h| h.join().expect("join").expect("placed"))
        .collect();
    assert!(chosen.windows(2).all(|w| w[0] == w[1]), "{chosen:?}");
    let total: u64 = (1..=4)
        .map(|i| a.pins.tenant_count(CellPool::Saas, &format!("cell-{i}")))
        .sum();
    assert_eq!(total, 1, "exactly one pin counted");
}

#[test]
fn scripts_reload_after_redis_restart() {
    let (m, a, b) = mock_pair();
    let scope: [u8; 16] = rand::random();
    let fp: [u8; 32] = rand::random();
    let body: Arc<[u8]> = Arc::from(&b"x"[..]);
    let ik = |seq| IdemKey {
        scope,
        step_seq: seq,
        op: Op::NextStep,
    };
    assert_eq!(
        a.idempotency.store(ik(1), fp, body.clone(), 0),
        IdemOutcome::Miss
    );
    m.flush_scripts();
    assert_eq!(
        b.idempotency.store(ik(2), fp, body.clone(), 0),
        IdemOutcome::Miss
    );
    assert_eq!(a.idempotency.high_water(&scope, 0), Ok(Some(2)));
}

/// A kept position never goes back: after the mark expires, the step the
/// position follows still bounds the read and the claim script.
#[test]
fn a_kept_position_is_a_floor_after_its_mark_expires() {
    let (m, a, b) = mock_pair();
    let scope: [u8; 16] = rand::random();
    let p = tamma_brain_core::store::RunPosition {
        answered: 3,
        step_seq: 4,
        prev_receipt_hash: rand::random(),
        total_steps: 3,
        run_started_ms: 1_800_000_000_000,
        bookmark: tamma_brain_core::store::bookmark_tag("bookmark-made-up"),
    };
    let ik = |seq| IdemKey {
        scope,
        step_seq: seq,
        op: Op::NextStep,
    };
    let body: Arc<[u8]> = Arc::from(&b"{}"[..]);
    assert_eq!(
        a.idempotency.store_at(
            ik(3),
            rand::random(),
            body.clone(),
            PositionWrite::Set(&p),
            0
        ),
        IdemOutcome::Miss
    );
    // The mark and the cached answer both expire: only the position is
    // left, so the floor alone refuses the old steps below.
    let keys = tamma_brain_redis::KeySpace::new(tamma_brain_redis::DEFAULT_PREFIX).expect("keys");
    m.expire_now(&keys.hwm(&scope));
    m.expire_now(&keys.idem(&scope, Op::NextStep, 3));
    assert_eq!(a.idempotency.lookup(&ik(3), &[0; 32], 0), IdemOutcome::Miss);
    assert_eq!(b.idempotency.high_water(&scope, 0), Ok(Some(3)));
    for seq in [1, 2, 3] {
        let old = tamma_brain_core::store::RunPosition {
            answered: seq,
            step_seq: seq + 1,
            ..p.clone()
        };
        assert_eq!(
            b.idempotency.store_at(
                ik(seq),
                rand::random(),
                body.clone(),
                PositionWrite::Set(&old),
                0
            ),
            IdemOutcome::Conflict,
            "step {seq}"
        );
    }
    assert_eq!(
        a.idempotency.run_mark(&scope, 0).expect("mark").position,
        Some(p)
    );
    assert_eq!(
        b.idempotency.store(ik(4), rand::random(), body, 0),
        IdemOutcome::Miss
    );
}

/// A run's mark and position are read in one command, so a read never
/// sees half of a write. The position has no TTL (a child can wait on a
/// person for as long as it takes) and outlives its mark, which still
/// expires; such a position is reported as it is, never as a fresh run.
#[test]
fn a_mark_and_its_position_are_one_read_and_the_position_has_no_ttl() {
    let (m, a, b) = mock_pair();
    let scope: [u8; 16] = rand::random();
    let position = tamma_brain_core::store::RunPosition {
        answered: 1,
        step_seq: 2,
        prev_receipt_hash: rand::random(),
        total_steps: 1,
        run_started_ms: 1_800_000_000_000,
        bookmark: tamma_brain_core::store::bookmark_tag("bookmark-made-up"),
    };
    let ik = IdemKey {
        scope,
        step_seq: 1,
        op: Op::NextStep,
    };
    assert_eq!(
        a.idempotency.store_at(
            ik,
            rand::random(),
            Arc::from(&b"{}"[..]),
            PositionWrite::Set(&position),
            0
        ),
        IdemOutcome::Miss
    );
    let before = m.command_count();
    let mark = b.idempotency.run_mark(&scope, 0).expect("mark");
    assert_eq!(m.command_count() - before, 1, "one MGET");
    assert_eq!(mark.high_water, Some(1));
    assert_eq!(mark.position, Some(position.clone()));
    let hex = hex::encode(scope);
    let pos_key = format!("tamma:brain:v1:pos:{{{hex}}}");
    let hwm_key = format!("tamma:brain:v1:hwm:{{{hex}}}");
    assert!(m.key_names().contains(&pos_key), "{pos_key}");
    assert_eq!(m.pttl(&pos_key), None, "no TTL on the position");
    assert!(m.pttl(&hwm_key).is_some(), "the mark keeps its TTL");
    m.expire_now(&hwm_key);
    assert_eq!(
        b.idempotency.run_mark(&scope, 0),
        Ok(tamma_brain_core::store::RunMark {
            high_water: None,
            position: Some(position),
        })
    );
    // An unreadable position is never guessed at.
    let raw = redis::Client::open(m.url()).expect("client");
    let mut c = raw.get_connection().expect("conn");
    redis::cmd("SET")
        .arg(&pos_key)
        .arg(&b"\x01short"[..])
        .query::<()>(&mut c)
        .expect("set");
    assert_eq!(
        b.idempotency.run_mark(&scope, 0),
        Err(tamma_brain_core::store::StoreUnavailable)
    );
}

#[test]
fn outage_fails_closed_everywhere() {
    let (m, a, _b) = mock_pair();
    let tenant = "tenant-outage";
    let d1 = SigningKey::generate(&mut OsRng).verifying_key();
    a.devices
        .register(tenant, "seat", "dev-1", d1, true)
        .expect("register");
    a.pins
        .compare_and_set(CellPool::Desktop, tenant, None, "c1")
        .expect("pin");
    let dir = CellDirectory::new(a.pins.clone());
    dir.register_cell(&AdminRegisterCellRequest {
        cell_id: "c1".into(),
        pool: CellPool::Desktop,
        base_url: "http://c1:8080".into(),
        region: String::new(),
        weight: 100,
        max_tenants: 0,
    })
    .expect("cell");

    m.set_failing(true);
    assert!(!a.shared.ping());
    assert!(
        !a.replay.check_and_insert(rand::random(), 10_000, 0),
        "replay"
    );
    let ik = IdemKey {
        scope: rand::random(),
        step_seq: 1,
        op: Op::NextStep,
    };
    // Not a conflict: nothing is known, so the caller answers 503.
    assert_eq!(
        a.idempotency.lookup(&ik, &[0; 32], 0),
        IdemOutcome::Unavailable
    );
    assert_eq!(
        a.idempotency.store(ik, [0; 32], Arc::from(&b"{}"[..]), 0),
        IdemOutcome::Unavailable
    );
    assert_eq!(
        a.idempotency.run_mark(&ik.scope, 0),
        Err(tamma_brain_core::store::StoreUnavailable)
    );
    assert_eq!(
        a.idempotency.clear_positions(&[ik.scope]),
        Err(tamma_brain_core::store::StoreUnavailable)
    );
    // Not a stale step either: the store cannot say (503).
    assert_eq!(
        a.idempotency.high_water(&ik.scope, 0),
        Err(tamma_brain_core::store::StoreUnavailable)
    );
    assert!(a.devices.get(tenant, "seat", "dev-1").is_none());
    assert!(matches!(
        a.devices.register(tenant, "seat", "dev-2", d1, false),
        Err(CoreError::Internal(_))
    ));
    assert!(!a.devices.revoke(tenant, "seat", "dev-1"));
    assert_eq!(a.pins.get(CellPool::Desktop, tenant), None);
    assert_eq!(a.pins.tenant_count(CellPool::Desktop, "c1"), u64::MAX);
    assert!(matches!(
        a.pins.forget(CellPool::Desktop, tenant),
        Err(CoreError::Internal(_))
    ));
    assert!(matches!(
        dir.assign_tenant(CellPool::Desktop, "new-tenant"),
        Err(CoreError::Conflict(_) | CoreError::CellUnavailable { .. })
    ));

    // Recovery: state written before the outage is intact.
    m.set_failing(false);
    assert!(a.shared.ping());
    assert!(a.devices.get(tenant, "seat", "dev-1").is_some());
    assert_eq!(
        dir.assign_tenant(CellPool::Desktop, tenant)
            .expect("pinned")
            .cell_id,
        "c1"
    );
}

#[test]
fn cell_registry_is_shared_across_replicas() {
    let (m, a, b) = mock_pair();
    let c = replica(&m.url(), "tamma:brain:v1");
    suite::cell_registry(&a, &b, &c);
    let names = m.key_names();
    assert!(names.contains(&"tamma:brain:v1:cells:{cells}:map".to_string()));
    assert!(names.contains(&"tamma:brain:v1:cells:{cells}:ver".to_string()));
    assert_eq!(
        m.pttl("tamma:brain:v1:cells:{cells}:map"),
        None,
        "persistent"
    );
}

#[test]
fn cell_sync_is_one_get_when_unchanged() {
    let (m, a, b) = mock_pair();
    let ra = suite::cell_replica(&a);
    let rb = suite::cell_replica(&b);
    ra.register_cell(&AdminRegisterCellRequest {
        cell_id: "desktop-cell-1".into(),
        pool: CellPool::Desktop,
        base_url: "http://c1:8080".into(),
        region: String::new(),
        weight: 100,
        max_tenants: 0,
    })
    .expect("register");
    rb.sync_from_registry().expect("sync");
    let before = m.command_count();
    for _ in 0..10 {
        assert!(!rb.sync_from_registry().expect("sync"));
    }
    assert_eq!(m.command_count() - before, 10, "one GET per idle sync");
}

#[test]
fn cell_registry_outage_keeps_last_snapshot_and_rejects_writes() {
    let (m, a, _b) = mock_pair();
    let dir = suite::cell_replica(&a);
    let req = |id: &str| AdminRegisterCellRequest {
        cell_id: id.into(),
        pool: CellPool::Desktop,
        base_url: format!("http://{id}:8080"),
        region: String::new(),
        weight: 100,
        max_tenants: 0,
    };
    dir.register_cell(&req("c1")).expect("register");

    m.set_failing(true);
    assert!(matches!(
        dir.sync_from_registry(),
        Err(CoreError::Internal(_))
    ));
    assert!(matches!(
        dir.register_cell(&req("c2")),
        Err(CoreError::Internal(_))
    ));
    assert!(matches!(dir.drain_cell("c1"), Err(CoreError::Internal(_))));
    assert!(matches!(
        dir.seed_cell(&req("c3")),
        Err(CoreError::Internal(_))
    ));
    // In-flight routing continues on the last known snapshot.
    assert_eq!(
        dir.route_pinned(CellPool::Desktop, "c1")
            .expect("pinned")
            .status,
        CellStatus::Active
    );

    m.set_failing(false);
    dir.sync_from_registry().expect("recovered");
    assert_eq!(dir.list_cells().len(), 1, "failed writes left no trace");
}

#[test]
fn corrupt_cell_entry_fails_closed() {
    let (m, a, b) = mock_pair();
    let ra = suite::cell_replica(&a);
    ra.register_cell(&AdminRegisterCellRequest {
        cell_id: "c1".into(),
        pool: CellPool::Desktop,
        base_url: "http://c1:8080".into(),
        region: String::new(),
        weight: 100,
        max_tenants: 0,
    })
    .expect("register");
    let rb = suite::cell_replica(&b);
    // Hand-written garbage under the registry hash.
    a.shared
        .pool()
        .with_conn(|c| {
            redis::cmd("HSET")
                .arg("tamma:brain:v1:cells:{cells}:map")
                .arg("c2")
                .arg("not json")
                .query::<i64>(c)?;
            redis::cmd("SET")
                .arg("tamma:brain:v1:cells:{cells}:ver")
                .arg(99)
                .query::<()>(c)
        })
        .expect("corrupt");
    assert!(matches!(
        rb.sync_from_registry(),
        Err(CoreError::Internal(_))
    ));
    assert_eq!(rb.list_cells().len(), 1, "last good snapshot kept");
    assert!(matches!(rb.drain_cell("c2"), Err(CoreError::Internal(_))));
    drop(m);
}

#[test]
fn connect_fails_closed_when_unreachable() {
    let m = MockRedis::start().expect("mock");
    let url = m.url();
    drop(m);
    // Give the accept loop a moment to observe the stop flag.
    std::thread::sleep(Duration::from_millis(50));
    let cfg = RedisConfig::new(url).with_timeout(Duration::from_millis(200));
    // Either the port is closed (refused) or the stopped mock drops us.
    let r = RedisStores::connect(&cfg, settings());
    assert!(r.is_err());

    for bad in ["http://x", "", "redis://"] {
        let cfg = RedisConfig::new(bad);
        assert!(RedisStores::connect(&cfg, settings()).is_err());
    }
    let cfg = RedisConfig::new("redis://127.0.0.1:1/").with_prefix("bad prefix");
    assert!(RedisStores::connect(&cfg, settings()).is_err());
    let cfg = RedisConfig::new("redis://127.0.0.1:1/").with_pool_size(0);
    assert!(RedisStores::connect(&cfg, settings()).is_err());
}

#[test]
fn config_debug_redacts_url() {
    let marker = hex::encode(rand::random::<[u8; 8]>());
    let cfg = RedisConfig::new(format!("rediss://u:{marker}@redis.internal:6380/"));
    let shown = format!("{cfg:?}");
    assert!(!shown.contains(marker.as_str()));
    assert!(shown.contains("redacted"));
    assert!(cfg.is_tls());
}

#[test]
fn pool_reuses_connections_and_is_bounded() {
    let m = MockRedis::start().expect("mock");
    let cfg = RedisConfig::new(m.url())
        .with_pool_size(2)
        .with_timeout(Duration::from_millis(2_000));
    let s = Arc::new(RedisStores::connect(&cfg, settings()).expect("connect"));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let s = s.clone();
            std::thread::spawn(move || {
                for _ in 0..25 {
                    assert!(s.replay.check_and_insert(rand::random(), 10_000, 0));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().expect("join");
    }
    assert!(s.shared.pool().idle_connections() <= 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn works_inside_multithreaded_tokio_handlers() {
    let (_m, a, b) = mock_pair();
    let a = Arc::new(a);
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let a = a.clone();
            tokio::spawn(async move { a.replay.check_and_insert(rand::random(), 10_000, 0) })
        })
        .collect();
    for t in tasks {
        assert!(t.await.expect("task"));
    }
    suite::pins(&a, &b);
}

#[tokio::test]
async fn works_inside_current_thread_tokio_runtime() {
    let (_m, a, b) = mock_pair();
    suite::replay(&a, &b);
}

// ---------------------------------------------------------------------------
// Live Redis (opt-in): TEST_REDIS_URL=redis://127.0.0.1:6379/ cargo test -- --ignored
// ---------------------------------------------------------------------------

fn live() -> Option<(RedisStores, RedisStores)> {
    let url = std::env::var("TEST_REDIS_URL").ok()?;
    Some(pair(&url, &unique_prefix()))
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_replay() {
    let (a, b) = live().expect("TEST_REDIS_URL");
    suite::replay(&a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_idempotency() {
    let (a, b) = live().expect("TEST_REDIS_URL");
    suite::idempotency(&a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_devices() {
    let (a, b) = live().expect("TEST_REDIS_URL");
    suite::devices(&a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_erase_seat() {
    let (a, b) = live().expect("TEST_REDIS_URL");
    suite::erase_seat(&a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_pins_and_placement() {
    let (a, b) = live().expect("TEST_REDIS_URL");
    suite::pins(&a, &b);
    suite::placement_converges(&a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_cell_registry() {
    let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL");
    let prefix = unique_prefix();
    let (a, b) = pair(&url, &prefix);
    let c = replica(&url, &prefix);
    suite::cell_registry(&a, &b, &c);
}

/// `rediss://` builds a rustls client (ring provider) and fails closed — no
/// panic — when the peer does not speak TLS.
#[test]
fn rediss_uses_rustls_and_fails_closed_on_non_tls_peer() {
    let m = MockRedis::start().expect("mock");
    let url = m.url().replacen("redis://", "rediss://", 1);
    let cfg = RedisConfig::new(url).with_timeout(Duration::from_millis(500));
    assert!(cfg.is_tls());
    assert!(RedisStores::connect(&cfg, settings()).is_err());
}

// ---------------------------------------------------------------------------
// GitHub App store (real Redis only: its Lua scripts are not emulated by the
// mock). CI runs these against a Redis service container.
// ---------------------------------------------------------------------------

#[test]
#[ignore = "needs TEST_REDIS_URL"]
fn live_github_store_conforms() {
    use tamma_brain_core::github::{conformance, QueueLimits};
    use tamma_brain_redis::RedisGitHubStore;
    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = format!("test:gh:{}", rand::random::<u64>());
    let stores = replica(&url, &prefix);
    let limits = QueueLimits {
        cap: 5,
        ttl_ms: 60_000,
    };
    let store = RedisGitHubStore::new(stores.shared.clone(), limits);
    conformance(&store, limits, 1_800_000_000_000, &|_| {});
}

/// The pool retries once after a transport error, so a write that landed
/// may run again. The GitHub store's writes must give the same answer then.
#[test]
#[ignore = "needs TEST_REDIS_URL"]
fn live_github_store_writes_are_retry_safe() {
    use tamma_brain_core::github::{GitHubStore, QueueLimits, SeatRef};
    use tamma_brain_redis::{github::TAKE_ONCE, RedisGitHubStore};
    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = format!("test:gh:{}", rand::random::<u64>());
    let stores = replica(&url, &prefix);
    let store = RedisGitHubStore::new(stores.shared.clone(), QueueLimits::default());
    let seat = SeatRef::new("t", "s").expect("seat");
    let now = 1_800_000_000_000;

    // A replayed push of the same payload (it names its delivery) is not
    // queued twice.
    let a = store
        .push(&seat, r#"{"delivery_id":"d1"}"#, now)
        .expect("push");
    let b = store
        .push(&seat, r#"{"delivery_id":"d1"}"#, now)
        .expect("push");
    assert_eq!(a, b);
    assert_eq!(store.read(&seat, 0, 10, now).expect("read").events.len(), 1);

    // Take-once: the same nonce gets the value again, another nonce nothing.
    let key = format!("{prefix}:take-test");
    stores
        .shared
        .pool()
        .with_conn(|c| redis::cmd("SET").arg(&key).arg(r#"{"v":1}"#).query::<()>(c))
        .expect("set");
    let take = |nonce: &str| {
        stores
            .shared
            .pool()
            .with_conn(|c| {
                redis::Script::new(TAKE_ONCE)
                    .key(&key)
                    .arg(nonce)
                    .invoke::<Option<String>>(c)
            })
            .expect("take")
    };
    assert_eq!(take("n1").as_deref(), Some(r#"{"v":1}"#));
    assert_eq!(
        take("n1").as_deref(),
        Some(r#"{"v":1}"#),
        "the same caller's retry"
    );
    assert_eq!(take("n2"), None, "anyone else");
}

/// A run's terminal record is claimed once across replicas: by the
/// answer that ended it (an ending step write) or by a claim of the cell's
/// own ending, whichever is first. Later claims and ending writes get that
/// one record. It has no TTL, deletes the position, and stays when
/// positions are cleared.
#[test]
fn a_terminal_record_is_claimed_once_across_replicas() {
    let (m, a, b) = mock_pair();
    let scope: [u8; 16] = rand::random();
    let ik = |seq| IdemKey {
        scope,
        step_seq: seq,
        op: Op::NextStep,
    };
    let p = tamma_brain_core::store::RunPosition {
        answered: 1,
        step_seq: 2,
        prev_receipt_hash: rand::random(),
        total_steps: 1,
        run_started_ms: 1_800_000_000_000,
        bookmark: tamma_brain_core::store::bookmark_tag("bookmark-made-up"),
    };
    let first: Arc<[u8]> = Arc::from(&b"{\"ending\":1}"[..]);
    let second: Arc<[u8]> = Arc::from(&b"{\"ending\":2}"[..]);
    assert_eq!(
        a.idempotency.store_at(
            ik(1),
            rand::random(),
            first.clone(),
            PositionWrite::Set(&p),
            0
        ),
        IdemOutcome::Miss
    );
    assert_eq!(b.idempotency.terminal(&scope), Ok(None));
    assert_eq!(
        a.idempotency.claim_terminal(&scope, first.clone()),
        Ok(first.clone())
    );
    assert_eq!(
        b.idempotency.claim_terminal(&scope, second.clone()),
        Ok(first.clone())
    );
    assert_eq!(
        b.idempotency.run_mark(&scope, 0).expect("mark").position,
        None
    );
    assert_eq!(
        b.idempotency
            .store_at(ik(2), rand::random(), second.clone(), PositionWrite::End, 0),
        IdemOutcome::Hit(first.clone())
    );
    assert_eq!(b.idempotency.high_water(&scope, 0), Ok(Some(1)));
    // A step write that lands late never brings back a position.
    assert_eq!(
        a.idempotency.store_at(
            ik(3),
            rand::random(),
            second.clone(),
            PositionWrite::Set(&p),
            0
        ),
        IdemOutcome::Hit(first.clone())
    );
    assert_eq!(
        b.idempotency.run_mark(&scope, 0).expect("mark").position,
        None
    );
    assert_eq!(b.idempotency.high_water(&scope, 0), Ok(Some(1)));
    a.idempotency.clear_positions(&[scope]).expect("clear");
    let keys = tamma_brain_redis::KeySpace::new(tamma_brain_redis::DEFAULT_PREFIX).expect("keys");
    let term_ttl = m.pttl(&keys.term(&scope)).expect("7-day TTL");
    assert!(
        term_ttl > 0 && term_ttl <= tamma_brain_core::store::DEFAULT_TERMINAL_TTL_MS,
        "unexpected terminal TTL: {term_ttl}"
    );
    assert_eq!(b.idempotency.terminal(&scope), Ok(Some(first)));

    // An answer's ending first: claimed with its step, once.
    let other: [u8; 16] = rand::random();
    let ok = IdemKey {
        scope: other,
        ..ik(1)
    };
    assert_eq!(
        a.idempotency
            .store_at(ok, rand::random(), second.clone(), PositionWrite::End, 0),
        IdemOutcome::Miss
    );
    assert_eq!(
        b.idempotency
            .claim_terminal(&other, Arc::from(&b"late"[..])),
        Ok(second)
    );
}

/// The token a run goes on with: replaced by each later one, and what older
/// tokens are measured against only ever moves up, whichever replica asks.
fn head_conformance(a: &RedisStores, b: &RedisStores) {
    let scope: [u8; 16] = rand::random();
    let (a, b) = (&a.idempotency, &b.idempotency);
    let is = |token: &str, since_ms| {
        Ok(Some(tamma_brain_core::store::RunHead {
            token: token.to_string(),
            since_ms,
        }))
    };
    assert_eq!(a.head(&scope), Ok(None));
    a.head_raise(&scope, 5).expect("raise");
    assert_eq!(b.head(&scope), Ok(None), "nothing to raise");
    assert_eq!(a.head_note(&scope, "one", 0), Ok(true));
    assert_eq!(b.head(&scope), is("one", 0));
    let at = 1_800_000_000_000;
    assert_eq!(b.head_renew(&scope, "two", at), Ok(true));
    assert_eq!(a.head_renew(&scope, "late", at), Ok(false));
    assert_eq!(a.head_renew(&scope, "later", at - 1), Ok(false));
    assert_eq!(a.head(&scope), is("two", at));
    assert_eq!(b.head_note(&scope, "old", at - 1), Ok(false));
    assert_eq!(a.head_note(&scope, "three", at), Ok(true));
    assert_eq!(b.head(&scope), is("three", at));
    b.head_raise(&scope, at - 1).expect("raise");
    assert_eq!(a.head(&scope), is("three", at));
    b.head_raise(&scope, at + 1).expect("raise");
    assert_eq!(a.head(&scope), is("three", at + 1));
    a.head_drop(&scope).expect("drop");
    assert_eq!(b.head(&scope), Ok(None));
}

#[test]
fn a_head_is_shared_across_replicas() {
    let (_m, a, b) = mock_pair();
    head_conformance(&a, &b);
}

#[test]
fn live_head() {
    let Some((a, b)) = live() else { return };
    head_conformance(&a, &b);
}

#[test]
fn erase_seat_runs_scans_ten_thousand_keys_and_backfills_term_ttl() {
    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);

    let total = 10_000usize;
    let erased_count = 37usize;
    let mut erased_heads = Vec::new();
    let mut erased_terms = Vec::new();
    let mut other_head = [0u8; 16];
    let mut other_pre_ttl_term = [0u8; 16];

    let keys = tamma_brain_redis::KeySpace::new(&prefix).expect("keys");
    for i in 0..total {
        let mut scope = [0u8; 16];
        scope[..8].copy_from_slice(&(i as u64).to_be_bytes());
        let is_erased = i < erased_count;
        let seat = if is_erased { "seat-gone" } else { "seat-keep" };
        if i % 2 == 0 {
            let tok = format!("tok:{seat}:{i}");
            let raw = format!("0|{tok}");
            let key = keys.head(&scope);
            m.set_raw_no_ttl(&key, raw.into_bytes());
            if is_erased {
                erased_heads.push(scope);
            } else if other_head == [0u8; 16] {
                other_head = scope;
            }
        } else {
            let tok = format!("tok:{seat}:{i}");
            let body = format!(r#"{{"run_token":"{tok}"}}"#);
            let key = keys.term(&scope);
            m.set_raw_no_ttl(&key, body.into_bytes());
            if is_erased {
                erased_terms.push(scope);
            } else if other_pre_ttl_term == [0u8; 16] {
                other_pre_ttl_term = scope;
            }
        }
    }

    let classify = |tok: &str| -> Result<(String, String), ()> {
        let mut parts = tok.split(':');
        if parts.next() != Some("tok") {
            return Err(());
        }
        let seat = parts.next().ok_or(())?;
        Ok(("tenant-a".to_string(), seat.to_string()))
    };

    let report = stores
        .idempotency
        .erase_seat_runs("tenant-a", "seat-gone", 1_000, &classify)
        .expect("erase_seat_runs");
    assert_eq!(report.heads_deleted, erased_heads.len());
    assert_eq!(report.terminals_deleted, erased_terms.len());
    assert!(
        report.terminals_ttl_set > 0,
        "pre-TTL term keys of other seats must be backfilled"
    );

    for scope in &erased_heads {
        assert_eq!(stores.idempotency.head(scope), Ok(None));
    }
    for scope in &erased_terms {
        assert_eq!(stores.idempotency.terminal(scope), Ok(None));
    }
    assert!(stores
        .idempotency
        .head(&other_head)
        .expect("head")
        .is_some());
    assert!(stores
        .idempotency
        .terminal(&other_pre_ttl_term)
        .expect("term")
        .is_some());

    // Verify PTTL directly: other seat's pre-TTL term now has a TTL; other seat's head still has none (-1).
    let mut conn = redis::Client::open(m.url())
        .expect("client")
        .get_connection()
        .expect("conn");
    let term_pttl: i64 = redis::cmd("PTTL")
        .arg(keys.term(&other_pre_ttl_term))
        .query(&mut conn)
        .expect("pttl");
    assert!(
        term_pttl > 0,
        "expected positive PTTL on backfilled term, got {term_pttl}"
    );
    let head_pttl: i64 = redis::cmd("PTTL")
        .arg(keys.head(&other_head))
        .query(&mut conn)
        .expect("pttl");
    assert_eq!(head_pttl, -1, "heads of open runs must keep no TTL");
}

#[test]
fn erase_seat_runs_fails_closed_on_unreadable_key_and_retries_after_redis_failure() {
    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);

    let s1: [u8; 16] = [1; 16];
    let s2: [u8; 16] = [2; 16];
    let bad: [u8; 16] = [3; 16];

    stores
        .idempotency
        .head_note(&s1, "tok:gone:1", 10)
        .expect("head 1");
    stores
        .idempotency
        .claim_terminal(&s2, Arc::from(&br#"{"run_token":"tok:gone:2"}"#[..]))
        .expect("term 2");
    stores
        .idempotency
        .head_note(&bad, "corrupt-token", 10)
        .expect("head bad");

    let classify = |tok: &str| -> Result<(String, String), ()> {
        let mut parts = tok.split(':');
        if parts.next() != Some("tok") {
            return Err(());
        }
        let seat = parts.next().ok_or(())?;
        Ok(("tenant-a".to_string(), seat.to_string()))
    };

    // Unreadable token: must fail closed and never delete the unreadable key.
    assert!(stores
        .idempotency
        .erase_seat_runs("tenant-a", "gone", 1_000, &classify)
        .is_err());
    assert!(stores.idempotency.head(&bad).expect("head").is_some());

    // Remove the corrupt key, then simulate Redis failing halfway through the erase.
    stores.idempotency.head_drop(&bad).expect("drop bad");
    m.fail_after_commands(2);
    assert!(stores
        .idempotency
        .erase_seat_runs("tenant-a", "gone", 1_000, &classify)
        .is_err());

    // Recover and retry: remaining keys are deleted cleanly.
    m.set_failing(false);
    let report = stores
        .idempotency
        .erase_seat_runs("tenant-a", "gone", 1_000, &classify)
        .expect("retry succeeds");
    assert_eq!(stores.idempotency.head(&s1), Ok(None));
    assert_eq!(stores.idempotency.terminal(&s2), Ok(None));
    assert!(report.heads_deleted + report.terminals_deleted >= 1);
}

#[test]
fn late_writes_after_seat_erase_are_refused_in_redis() {
    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);

    let scope: [u8; 16] = rand::random();
    let fp: [u8; 32] = rand::random();
    stores
        .devices
        .erase_seat("tenant-a", "seat-gone", 1_000)
        .expect("erase seat");

    assert_eq!(
        stores
            .idempotency
            .head_note_for_seat(&scope, "tok", 0, ("tenant-a", "seat-gone")),
        Ok(false)
    );
    assert_eq!(stores.idempotency.head(&scope), Ok(None));

    assert_eq!(
        stores
            .idempotency
            .head_renew_for_seat(&scope, "tok", 10, ("tenant-a", "seat-gone")),
        Ok(false)
    );
    assert_eq!(stores.idempotency.head(&scope), Ok(None));

    assert_eq!(
        stores.idempotency.claim_terminal_for_seat(
            &scope,
            Arc::from(&br#"{"run_token":"tok"}"#[..]),
            ("tenant-a", "seat-gone"),
            1_000,
        ),
        Ok(None)
    );
    assert_eq!(stores.idempotency.terminal(&scope), Ok(None));

    assert_eq!(
        stores.idempotency.store_at_for_seat(
            IdemKey {
                scope,
                step_seq: 1,
                op: Op::NextStep,
            },
            fp,
            Arc::from(&br#"{"ok":true}"#[..]),
            PositionWrite::Keep,
            ("tenant-a", "seat-gone"),
            1_000,
        ),
        IdemOutcome::SeatErased
    );
    assert_eq!(stores.idempotency.high_water(&scope, 1_000), Ok(None));
}
