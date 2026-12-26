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
            let c1 = first
                .assign_tenant_for_seat(CellPool::Desktop, &t, "s")
                .expect("place");
            let c2 = second
                .assign_tenant_for_seat(CellPool::Desktop, &t, "s")
                .expect("sticky");
            assert_eq!(c1.cell_id, c2.cell_id, "replicas agree for {t}");
            assert_eq!(
                second
                    .assign_tenant_for_seat(CellPool::Saas, &t, "s")
                    .expect("saas")
                    .pool,
                CellPool::Saas
            );
            *counts.entry(c1.cell_id).or_default() += 1;
        }
        // Shared counts mean the two replicas balance as one.
        assert_eq!(counts.len(), 2);
        assert!(counts.values().all(|n| *n == 20), "{counts:?}");

        // Draining a cell on both replicas moves new runs off it, identically.
        let t = format!("t-{sfx}-0");
        let before = ra
            .assign_tenant_for_seat(CellPool::Desktop, &t, "s")
            .expect("a")
            .cell_id;
        ra.drain_cell(&before).expect("drain a");
        rb.drain_cell(&before).expect("drain b");
        let after_a = ra
            .assign_tenant_for_seat(CellPool::Desktop, &t, "s")
            .expect("a2")
            .cell_id;
        let after_b = rb
            .assign_tenant_for_seat(CellPool::Desktop, &t, "s")
            .expect("b2")
            .cell_id;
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
            rb.assign_tenant_for_seat(CellPool::Desktop, &t, "s")
                .expect("place on B")
                .cell_id,
            cell
        );

        // 2. Drained on A → B stops placing new runs, pinned runs continue.
        ra.drain_cell(cell).expect("drain on A");
        assert!(rb.sync_from_registry().expect("sync B"));
        let fresh = format!("{t}-new");
        assert!(matches!(
            rb.assign_tenant_for_seat(CellPool::Desktop, &fresh, "s"),
            Err(CoreError::CellUnavailable { .. })
        ));
        assert!(matches!(
            rb.assign_tenant_for_seat(CellPool::Desktop, &t, "s"),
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
                d.assign_tenant_for_seat(CellPool::Saas, "hot-tenant", "s")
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
        dir.assign_tenant_for_seat(CellPool::Desktop, "new-tenant", "s"),
        Err(CoreError::Conflict(_) | CoreError::CellUnavailable { .. })
    ));

    // Recovery: state written before the outage is intact.
    m.set_failing(false);
    assert!(a.shared.ping());
    assert!(a.devices.get(tenant, "seat", "dev-1").is_some());
    assert_eq!(
        dir.assign_tenant_for_seat(CellPool::Desktop, tenant, "s")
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

fn seat_erase_run_keys_conformance(url: &str, prefix: &str, a: &RedisStores, b: &RedisStores) {
    use tamma_brain_core::store::{RunOwner, RunPosition};
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let mut conn = redis::Client::open(url)
        .expect("client")
        .get_connection()
        .expect("conn");

    // 1. Same seat id in two tenants ("tenant-a" vs "tenant-b"): erasing tenant-a/seat-1
    //    must leave tenant-b/seat-1 completely untouched.
    let root_a: [u8; 16] = rand::random();
    let child_a: [u8; 16] = rand::random();
    let start_cid_a: [u8; 16] = rand::random();
    let respond_cid_a: [u8; 16] = rand::random();
    let root_b: [u8; 16] = rand::random();
    let corrupt_other: [u8; 16] = rand::random();

    let own_a_root = RunOwner {
        tenant: "tenant-a",
        seat: "seat-1",
        root_scope: root_a,
        is_root: true,
    };
    let own_a_child = RunOwner {
        tenant: "tenant-a",
        seat: "seat-1",
        root_scope: root_a,
        is_root: false,
    };
    let own_b_root = RunOwner {
        tenant: "tenant-b",
        seat: "seat-1",
        root_scope: root_b,
        is_root: true,
    };

    // Unreadable / corrupt head belonging to nobody/another seat must never block erase.
    let _: () = redis::cmd("SET")
        .arg(keys.head(&corrupt_other))
        .arg("0|corrupt-unreadable-token")
        .query(&mut conn)
        .expect("set corrupt");

    // Open root + child + request-id START/RESPOND idem entries for tenant-a/seat-1.
    assert_eq!(
        a.idempotency
            .head_start_for_seat(&root_a, "tok-a-root", 0, own_a_root),
        Ok(true)
    );
    assert_eq!(
        a.idempotency
            .head_note_for_seat(&child_a, "tok-a-child", 0, own_a_child),
        Ok(true)
    );
    let pos = RunPosition {
        answered: 1,
        step_seq: 2,
        prev_receipt_hash: [3u8; 32],
        total_steps: 1,
        run_started_ms: 1_000,
        bookmark: [4u8; 16],
    };
    let fp = [9u8; 32];
    let body: Arc<[u8]> = Arc::from(&br#"{"ok":true}"#[..]);
    assert_eq!(
        a.idempotency.store_at_for_seat(
            IdemKey {
                scope: start_cid_a,
                step_seq: 0,
                op: Op::Start,
            },
            fp,
            body.clone(),
            PositionWrite::Keep,
            own_a_root,
            1_000,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        a.idempotency.store_at_for_seat(
            IdemKey {
                scope: respond_cid_a,
                step_seq: 0,
                op: Op::Respond,
            },
            fp,
            body.clone(),
            PositionWrite::Keep,
            own_a_root,
            1_000,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        a.idempotency.store_at_for_seat(
            IdemKey {
                scope: child_a,
                step_seq: 1,
                op: Op::NextStep,
            },
            fp,
            body.clone(),
            PositionWrite::Set(&pos),
            own_a_child,
            1_000,
        ),
        IdemOutcome::Miss
    );
    // Child finishes while root is still open: child's `term` must keep NO TTL (-1) until root ends!
    assert_eq!(
        a.idempotency.store_at_for_seat(
            IdemKey {
                scope: child_a,
                step_seq: 2,
                op: Op::NextStep,
            },
            fp,
            Arc::from(&br#"{"child":"done"}"#[..]),
            PositionWrite::End,
            own_a_child,
            1_000,
        ),
        IdemOutcome::Miss
    );
    let child_term_pttl: i64 = redis::cmd("PTTL")
        .arg(keys.term(&child_a))
        .query(&mut conn)
        .expect("pttl");
    assert_eq!(
        child_term_pttl, -1,
        "finished child's terminal record must stay without TTL while root is open"
    );

    // Same seat id in tenant-b: open root + finished child, then root ends -> both get 7-day TTL.
    let child_b: [u8; 16] = rand::random();
    let own_b_child = RunOwner {
        tenant: "tenant-b",
        seat: "seat-1",
        root_scope: root_b,
        is_root: false,
    };
    assert_eq!(
        b.idempotency
            .head_start_for_seat(&root_b, "tok-b-root", 0, own_b_root),
        Ok(true)
    );
    assert_eq!(
        b.idempotency.claim_terminal_for_seat(
            &child_b,
            Arc::from(&br#"{"child_b":"done"}"#[..]),
            own_b_child,
            1_000,
        ),
        Ok(Some(Arc::from(&br#"{"child_b":"done"}"#[..])))
    );
    let child_b_pttl_open: i64 = redis::cmd("PTTL")
        .arg(keys.term(&child_b))
        .query(&mut conn)
        .expect("pttl");
    assert_eq!(child_b_pttl_open, -1);

    // Now root_b ends: both root_b's term AND child_b's term AND root_keys + seat_runs get TTL!
    assert_eq!(
        b.idempotency.store_at_for_seat(
            IdemKey {
                scope: root_b,
                step_seq: 1,
                op: Op::NextStep,
            },
            fp,
            Arc::from(&br#"{"root_b":"done"}"#[..]),
            PositionWrite::End,
            own_b_root,
            1_000,
        ),
        IdemOutcome::Miss
    );
    for k in [
        keys.term(&root_b),
        keys.term(&child_b),
        keys.root_keys(&root_b),
        keys.seat_runs("tenant-b", "seat-1"),
    ] {
        let pttl: i64 = redis::cmd("PTTL").arg(&k).query(&mut conn).expect("pttl");
        assert!(
            pttl > 0,
            "expected positive TTL on {k} after root ended, got {pttl}"
        );
    }

    // Erase tenant-a/seat-1 on replica A.
    a.devices
        .erase_seat("tenant-a", "seat-1", 2_000)
        .expect("erase devices");
    let report = a
        .idempotency
        .erase_seat_runs("tenant-a", "seat-1")
        .expect("erase runs");
    assert_eq!(report.roots_deleted, 1);
    assert!(report.keys_deleted >= 5);

    // Every key of tenant-a/seat-1 is gone (heads, child term, pos, hwm, START/RESPOND idem, indexes).
    assert_eq!(b.idempotency.head(&root_a), Ok(None));
    assert_eq!(b.idempotency.head(&child_a), Ok(None));
    assert_eq!(b.idempotency.terminal(&child_a), Ok(None));
    assert_eq!(b.idempotency.high_water(&child_a, 2_000), Ok(None));
    assert_eq!(
        b.idempotency.lookup(
            &IdemKey {
                scope: start_cid_a,
                step_seq: 0,
                op: Op::Start,
            },
            &fp,
            2_000,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        b.idempotency.lookup(
            &IdemKey {
                scope: respond_cid_a,
                step_seq: 0,
                op: Op::Respond,
            },
            &fp,
            2_000,
        ),
        IdemOutcome::Miss
    );

    // tenant-b/seat-1 and the corrupt unrelated key are completely untouched.
    assert!(b.idempotency.terminal(&root_b).expect("term b").is_some());
    assert!(b.idempotency.terminal(&child_b).expect("term cb").is_some());
    assert!(b
        .idempotency
        .head(&corrupt_other)
        .expect("corrupt")
        .is_some());

    // Two gateways on one Redis: late writes from replica B after A erased are refused.
    assert_eq!(
        b.idempotency
            .head_note_for_seat(&root_a, "late", 0, own_a_root),
        Ok(false)
    );
    assert_eq!(
        b.idempotency
            .head_renew_for_seat(&root_a, "late", 10, own_a_root),
        Ok(false)
    );
    assert_eq!(
        b.idempotency
            .claim_terminal_for_seat(&root_a, body.clone(), own_a_root, 2_000),
        Ok(None)
    );
    assert_eq!(
        b.idempotency.store_at_for_seat(
            IdemKey {
                scope: root_a,
                step_seq: 1,
                op: Op::NextStep,
            },
            fp,
            body.clone(),
            PositionWrite::Keep,
            own_a_root,
            2_000,
        ),
        IdemOutcome::SeatErased
    );
    assert_eq!(b.idempotency.head(&root_a), Ok(None));
    assert_eq!(b.idempotency.terminal(&root_a), Ok(None));

    // clear_run_keys: dry-run counts without deleting; --delete removes only run keys
    // and preserves devices, pins, GitHub, DPoP and erasure markers.
    let dev_key = SigningKey::generate(&mut OsRng);
    b.devices
        .register(
            "tenant-b",
            "seat-1",
            "dev-keep",
            dev_key.verifying_key(),
            false,
        )
        .expect("register dev-keep");
    let dry = a.idempotency.clear_run_keys(false).expect("dry run");
    assert!(dry.dry_run);
    assert_eq!(dry.deleted, 0);
    assert!(dry.head >= 1 && dry.term >= 2);
    assert!(b
        .idempotency
        .terminal(&root_b)
        .expect("still there")
        .is_some());

    let cleared = a.idempotency.clear_run_keys(true).expect("delete");
    assert!(!cleared.dry_run);
    assert!(cleared.deleted >= 3);
    assert_eq!(b.idempotency.terminal(&root_b), Ok(None));
    assert_eq!(b.idempotency.head(&corrupt_other), Ok(None));
    // Devices and erasure marker survive clear_run_keys.
    assert!(b.devices.get("tenant-b", "seat-1", "dev-keep").is_some());
    assert!(b.devices.seat_erased("tenant-a", "seat-1"));
}

#[test]
fn seat_erase_run_keys_index_works_across_replicas() {
    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let (a, b) = pair(&m.url(), &prefix);
    seat_erase_run_keys_conformance(&m.url(), &prefix, &a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_seat_erase_run_keys() {
    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = unique_prefix();
    let (a, b) = pair(&url, &prefix);
    seat_erase_run_keys_conformance(&url, &prefix, &a, &b);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_github_push_refused_after_seat_erase() {
    use tamma_brain_core::github::{GitHubStore, QueueLimits, SeatRef};
    use tamma_brain_redis::RedisGitHubStore;

    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = unique_prefix();
    let stores = replica(&url, &prefix);
    let gh = RedisGitHubStore::new(stores.shared.clone(), QueueLimits::default());
    let now = 1_800_000_000_000;

    let erased = SeatRef::new("tenant-gh", "seat-gone").expect("seat");
    let active = SeatRef::new("tenant-gh", "seat-keep").expect("seat");

    stores
        .devices
        .erase_seat("tenant-gh", "seat-gone", now)
        .expect("erase seat");

    let seq_erased = gh
        .push(&erased, r#"{"delivery_id":"d-erased"}"#, now)
        .expect("push erased");
    assert_eq!(seq_erased, 0, "push for an erased seat must be refused");
    let read_erased = gh.read(&erased, 0, 10, now).expect("read erased");
    assert!(
        read_erased.events.is_empty(),
        "no queue entry may be created for an erased seat"
    );

    let seq_active = gh
        .push(&active, r#"{"delivery_id":"d-active"}"#, now)
        .expect("push active");
    assert!(seq_active > 0, "push for another seat must still work");
    let read_active = gh.read(&active, 0, 10, now).expect("read active");
    assert_eq!(read_active.events.len(), 1);
}

#[test]
fn erase_seat_runs_with_100k_other_keys_is_fast() {
    use std::time::Instant;
    use tamma_brain_core::store::RunOwner;

    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);
    let keys = tamma_brain_redis::KeySpace::new(&prefix).expect("keys");

    // Seed 100,000 unrelated keys directly into the mock DB.
    for i in 0..100_000u64 {
        let mut sc = [0u8; 16];
        sc[..8].copy_from_slice(&i.to_be_bytes());
        m.set_raw_no_ttl(&keys.head(&sc), b"0|other-tok".to_vec());
    }

    // Add 3 roots for the erased seat.
    let mut target_roots = Vec::new();
    for _ in 0..3 {
        let root: [u8; 16] = rand::random();
        let owner = RunOwner {
            tenant: "tenant-fast",
            seat: "seat-fast",
            root_scope: root,
            is_root: true,
        };
        stores
            .idempotency
            .head_start_for_seat(&root, "tok-fast", 0, owner)
            .expect("note");
        target_roots.push(root);
    }

    let started = Instant::now();
    let report = stores
        .idempotency
        .erase_seat_runs("tenant-fast", "seat-fast")
        .expect("erase");
    let elapsed = started.elapsed();
    assert_eq!(report.roots_deleted, 3);
    assert!(
        elapsed < Duration::from_secs(1),
        "indexed erase with 100k unrelated keys must finish well under 1s, took {elapsed:?}"
    );
    for r in target_roots {
        assert_eq!(stores.idempotency.head(&r), Ok(None));
    }
}

#[test]
fn erase_seat_runs_mid_failure_retries_cleanly() {
    use tamma_brain_core::store::RunOwner;

    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);

    let r1: [u8; 16] = rand::random();
    let r2: [u8; 16] = rand::random();
    for r in [r1, r2] {
        let owner = RunOwner {
            tenant: "tenant-retry",
            seat: "seat-retry",
            root_scope: r,
            is_root: true,
        };
        stores
            .idempotency
            .head_start_for_seat(&r, "tok", 0, owner)
            .expect("note");
    }

    // Fail after 2 commands (mid-erase, before DEL of seat_runs).
    m.fail_after_commands(2);
    assert!(stores
        .idempotency
        .erase_seat_runs("tenant-retry", "seat-retry")
        .is_err());

    // Recover and retry: all remaining keys are deleted.
    m.set_failing(false);
    stores
        .idempotency
        .erase_seat_runs("tenant-retry", "seat-retry")
        .expect("retry succeeds");
    assert_eq!(stores.idempotency.head(&r1), Ok(None));
    assert_eq!(stores.idempotency.head(&r2), Ok(None));
}

#[test]
fn guarded_writes_add_zero_redis_round_trips() {
    use tamma_brain_core::store::RunOwner;

    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);
    let fp = [5u8; 32];
    let body: Arc<[u8]> = Arc::from(&br#"{"ok":true}"#[..]);

    // Warm scripts once (SCRIPT LOAD happens on first call only).
    let warm: [u8; 16] = rand::random();
    let warm_own = RunOwner {
        tenant: "t-rt",
        seat: "s-rt",
        root_scope: warm,
        is_root: true,
    };
    let _ = stores
        .idempotency
        .head_start_for_seat(&warm, "t", 0, warm_own);
    let _ = stores.idempotency.store_at_for_seat(
        IdemKey {
            scope: warm,
            step_seq: 1,
            op: Op::NextStep,
        },
        fp,
        body.clone(),
        PositionWrite::Keep,
        warm_own,
        1_000,
    );
    let _ = stores
        .idempotency
        .claim_terminal_for_seat(&warm, body.clone(), warm_own, 1_000);

    // Measure round trips on a fresh run: each guarded write is exactly 1 Redis command (EVALSHA).
    let s1: [u8; 16] = rand::random();
    let own = RunOwner {
        tenant: "t-rt",
        seat: "s-rt",
        root_scope: s1,
        is_root: true,
    };
    let c0 = m.command_count();
    assert_eq!(
        stores.idempotency.head_start_for_seat(&s1, "t1", 0, own),
        Ok(true)
    );
    let c1 = m.command_count();
    assert_eq!(c1 - c0, 1, "head_note_for_seat must be 1 Redis round trip");

    assert_eq!(
        stores.idempotency.store_at_for_seat(
            IdemKey {
                scope: s1,
                step_seq: 1,
                op: Op::NextStep,
            },
            fp,
            body.clone(),
            PositionWrite::Keep,
            own,
            1_000,
        ),
        IdemOutcome::Miss
    );
    let c2 = m.command_count();
    assert_eq!(c2 - c1, 1, "store_at_for_seat must be 1 Redis round trip");

    assert!(stores
        .idempotency
        .claim_terminal_for_seat(&s1, body, own, 1_000)
        .expect("claim")
        .is_some());
    let c3 = m.command_count();
    assert_eq!(
        c3 - c2,
        1,
        "claim_terminal_for_seat must be 1 Redis round trip"
    );
}

#[test]
fn clear_run_keys_escapes_glob_and_matches_exact_shapes() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test[*?]:v1";
    let stores = replica(&m.url(), prefix);

    let sc: [u8; 16] = rand::random();
    let owner = tamma_brain_core::store::RunOwner {
        tenant: "t-glob",
        seat: "s-glob",
        root_scope: sc,
        is_root: true,
    };
    stores
        .idempotency
        .head_start_for_seat(&sc, "tok", 0, owner)
        .expect("note");
    // Unrelated key with matching prefix + non-run shape must NOT be touched.
    let bad_shape = format!("{prefix}:head:not-a-valid-hex-scope");
    m.set_raw_no_ttl(&bad_shape, b"keep".to_vec());

    let dry = stores.idempotency.clear_run_keys(false).expect("dry");
    assert_eq!(dry.head, 1);
    assert_eq!(dry.seat_runs, 1);
    assert_eq!(dry.seat_open, 1);
    assert_eq!(dry.root_keys, 1);
    assert_eq!(dry.deleted, 0);

    let del = stores.idempotency.clear_run_keys(true).expect("delete");
    assert_eq!(del.total(), 4);
    assert_eq!(del.deleted, 4);
    let after = stores.idempotency.clear_run_keys(false).expect("after");
    assert_eq!(after.total(), 0);
    assert!(
        m.key_names().contains(&bad_shape),
        "non-matching key shape must not be deleted"
    );
}

#[test]
fn in_memory_github_bind_and_link_refused_after_seat_erase() {
    use tamma_brain_core::{
        auth::{DeviceRegistry, InMemoryDeviceRegistry},
        github::{GitHubStore, InMemoryGitHubStore, InstallationLink, QueueLimits, SeatRef},
    };
    let devices = Arc::new(InMemoryDeviceRegistry::new(4));
    let gh = InMemoryGitHubStore::new(QueueLimits::default()).with_devices(devices.clone());
    let seat = SeatRef::new("tenant-gh-mem", "seat-gone").expect("seat");
    let now = 1_800_000_000_000;

    devices
        .erase_seat("tenant-gh-mem", "seat-gone", now)
        .expect("erase");
    assert!(gh.bind_repo(42, 100, &seat, now).is_err());
    assert!(gh.repo_seats(42, 100, now).expect("seats").is_empty());
    let link = InstallationLink {
        seat: seat.clone(),
        github_user_id: 7,
        linked_at_ms: now,
        repo_ids: vec![100],
        own_account: false,
    };
    assert!(gh.link_installation(42, &link).is_err());
    assert!(!gh.is_linked(42, "tenant-gh-mem").expect("linked"));
    assert_eq!(
        gh.push(&seat, r#"{"delivery_id":"d1"}"#, now)
            .expect("push"),
        0
    );
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_github_bind_and_link_refused_after_seat_erase() {
    use tamma_brain_core::github::{GitHubStore, InstallationLink, QueueLimits, SeatRef};
    use tamma_brain_redis::RedisGitHubStore;

    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = unique_prefix();
    let stores = replica(&url, &prefix);
    let gh = RedisGitHubStore::new(stores.shared.clone(), QueueLimits::default());
    let now = 1_800_000_000_000;

    let erased = SeatRef::new("tenant-gh-bl", "seat-gone").expect("seat");
    let active = SeatRef::new("tenant-gh-bl", "seat-keep").expect("seat");

    stores
        .devices
        .erase_seat("tenant-gh-bl", "seat-gone", now)
        .expect("erase seat");

    assert!(gh.bind_repo(99, 101, &erased, now).is_err());
    assert!(gh.repo_seats(99, 101, now).expect("seats").is_empty());
    let link_erased = InstallationLink {
        seat: erased.clone(),
        github_user_id: 1,
        linked_at_ms: now,
        repo_ids: vec![101],
        own_account: false,
    };
    assert!(gh.link_installation(99, &link_erased).is_err());
    assert!(!gh.is_linked(99, "tenant-gh-bl").expect("linked"));

    let link_active = InstallationLink {
        seat: active.clone(),
        github_user_id: 2,
        linked_at_ms: now,
        repo_ids: vec![101],
        own_account: false,
    };
    gh.link_installation(99, &link_active).expect("active link");
    gh.bind_repo(99, 101, &active, now).expect("active bind");
    assert_eq!(gh.repo_seats(99, 101, now).expect("seats").len(), 1);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_completion_latency_with_many_ended_roots() {
    use std::time::Instant;
    use tamma_brain_core::store::RunOwner;

    let Ok(url) = std::env::var("TEST_REDIS_URL") else {
        return;
    };
    let prefix = unique_prefix();
    let stores = replica(&url, &prefix);
    let body: Arc<[u8]> = Arc::from(&br#"{"ended":true}"#[..]);
    let tenant = "tenant-bench";
    let seat = "seat-bench";

    let mut total = 0usize;
    for target in [10usize, 1_000, 5_000] {
        while total < target {
            let sc: [u8; 16] = rand::random();
            let own = RunOwner {
                tenant,
                seat,
                root_scope: sc,
                is_root: true,
            };
            let _ = stores.idempotency.head_start_for_seat(&sc, "t", 0, own);
            let _ = stores
                .idempotency
                .claim_terminal_for_seat(&sc, body.clone(), own, 1_000);
            total += 1;
        }
        // Measure one more completion on top of `target` ended roots.
        let sc: [u8; 16] = rand::random();
        let own = RunOwner {
            tenant,
            seat,
            root_scope: sc,
            is_root: true,
        };
        stores
            .idempotency
            .head_start_for_seat(&sc, "t", 0, own)
            .expect("note");
        let t0 = Instant::now();
        stores
            .idempotency
            .claim_terminal_for_seat(&sc, body.clone(), own, 1_000)
            .expect("claim");
        let elapsed = t0.elapsed();
        eprintln!(
            "completion latency with {target} ended roots: {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(5),
            "completion with {target} ended roots took {elapsed:?} (>= 5 ms)"
        );
        total += 1;
    }
    let _ = stores.idempotency.clear_run_keys(true);
}

#[test]
fn completion_latency_with_many_ended_roots_mock() {
    use std::time::Instant;
    use tamma_brain_core::store::RunOwner;

    let m = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&m.url(), &prefix);
    let body: Arc<[u8]> = Arc::from(&br#"{"ended":true}"#[..]);
    let tenant = "tenant-bench-m";
    let seat = "seat-bench-m";

    let mut total = 0usize;
    for target in [10usize, 1_000, 5_000] {
        while total < target {
            let sc: [u8; 16] = rand::random();
            let own = RunOwner {
                tenant,
                seat,
                root_scope: sc,
                is_root: true,
            };
            let _ = stores.idempotency.head_start_for_seat(&sc, "t", 0, own);
            let _ = stores
                .idempotency
                .claim_terminal_for_seat(&sc, body.clone(), own, 1_000);
            total += 1;
        }
        let sc: [u8; 16] = rand::random();
        let own = RunOwner {
            tenant,
            seat,
            root_scope: sc,
            is_root: true,
        };
        stores
            .idempotency
            .head_start_for_seat(&sc, "t", 0, own)
            .expect("note");
        let t0 = Instant::now();
        stores
            .idempotency
            .claim_terminal_for_seat(&sc, body.clone(), own, 1_000)
            .expect("claim");
        let elapsed = t0.elapsed();
        eprintln!(
            "mock completion latency with {target} ended roots: {:.3} ms",
            elapsed.as_secs_f64() * 1000.0
        );
        assert!(
            elapsed < Duration::from_millis(5),
            "completion with {target} ended roots took {elapsed:?} (>= 5 ms)"
        );
        total += 1;
    }
}

#[test]
fn erase_seat_runs_unions_seat_open_and_fails_on_unreadable_root_index() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:g1";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // Root present ONLY in seat_open (missing from seat_runs) must still be erased.
    let sc_open: [u8; 16] = rand::random();
    let head_open = keys.head(&sc_open);
    let rk_open = keys.root_keys(&sc_open);
    let seat_open = keys.seat_open("t-union", "s-union");
    let _: () = redis::cmd("SET")
        .arg(&head_open)
        .arg("0|tok")
        .query(&mut conn)
        .expect("ok");
    let _: () = redis::cmd("SADD")
        .arg(&rk_open)
        .arg(&head_open)
        .query(&mut conn)
        .expect("ok");
    let _: () = redis::cmd("SADD")
        .arg(&seat_open)
        .arg(hex::encode(sc_open))
        .query(&mut conn)
        .expect("ok");

    let rep = stores
        .idempotency
        .erase_seat_runs("t-union", "s-union")
        .expect("erase union");
    assert_eq!(
        rep.roots_deleted, 1,
        "root only in seat_open must be erased"
    );
    assert_eq!(stores.idempotency.head(&sc_open), Ok(None));

    // Unreadable (wrong-type) root_keys named by seat_runs must fail with StoreUnavailable.
    let sc_bad: [u8; 16] = rand::random();
    let rk_bad = keys.root_keys(&sc_bad);
    let seat_runs_bad = keys.seat_runs("t-badidx", "s-badidx");
    let _: () = redis::cmd("SET")
        .arg(&rk_bad)
        .arg("not-a-set")
        .query(&mut conn)
        .expect("ok");
    let _: () = redis::cmd("SADD")
        .arg(&seat_runs_bad)
        .arg(hex::encode(sc_bad))
        .query(&mut conn)
        .expect("ok");
    assert!(
        stores
            .idempotency
            .erase_seat_runs("t-badidx", "s-badidx")
            .is_err(),
        "unreadable root_keys must fail closed"
    );
}

#[test]
fn child_write_crossing_root_deadline_is_refused_redis() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:g4";
    let mut cfg = RedisConfig::new(m.url());
    cfg.prefix = prefix.to_string();
    let stores = RedisStores::connect(
        &cfg,
        tamma_brain_redis::StoreSettings {
            terminal_ttl_ms: 150,
            ..Default::default()
        },
    )
    .expect("stores");
    let root: [u8; 16] = rand::random();
    let child: [u8; 16] = rand::random();
    let root_owner = tamma_brain_core::store::RunOwner {
        tenant: "t-g4",
        seat: "s-g4",
        root_scope: root,
        is_root: true,
    };
    let child_owner = tamma_brain_core::store::RunOwner {
        tenant: "t-g4",
        seat: "s-g4",
        root_scope: root,
        is_root: false,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root, "tok-root", 0, root_owner),
        Ok(true)
    );
    stores
        .idempotency
        .close_root(root_owner, 1_000)
        .expect("close");
    std::thread::sleep(Duration::from_millis(220));

    // After the root's closing deadline has expired, a late child write must
    // be refused and must NOT recreate root_keys/seat_runs/seat_open.
    assert_eq!(
        stores
            .idempotency
            .head_note_for_seat(&child, "tok-child", 0, child_owner),
        Ok(false),
        "child head write after expired root must be refused"
    );
    let k = tamma_brain_core::store::IdemKey {
        scope: child,
        step_seq: 1,
        op: tamma_brain_core::store::Op::NextStep,
    };
    let res = stores.idempotency.store_at_for_seat(
        k,
        [1u8; 32],
        Arc::from(&b"{}"[..]),
        tamma_brain_core::store::PositionWrite::Keep,
        child_owner,
        2_000,
    );
    assert!(
        !matches!(res, tamma_brain_core::store::IdemOutcome::Miss),
        "child store write after expired root must be refused, got {res:?}"
    );
    assert!(
        m.key_names()
            .into_iter()
            .all(|n| !n.contains(":root_keys:") && !n.contains(":seat_runs:")),
        "expired root index must not be recreated by a late child write: {:?}",
        m.key_names()
    );
}

#[test]
fn github_link_cleanup_preserves_relinked_seat_and_unbind_is_atomic() {
    use tamma_brain_core::github::{GitHubStore, InstallationLink, SeatRef};
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:g5";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    let seat_a = SeatRef::new("t-gh", "seat-a").expect("ok");
    let seat_b = SeatRef::new("t-gh", "seat-b").expect("ok");

    // B links installation 42.
    stores
        .github
        .link_installation(
            42,
            &InstallationLink {
                seat: seat_b.clone(),
                github_user_id: 100,
                linked_at_ms: 1_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("B links");

    // Simulate: A replaces B's link, and BEFORE A's cleanup runs, B re-links.
    // Specifically, B's link is currently active in inst:42:links, and A calls
    // erase_seat / cleanup; B's reverse index seat:B:links must NOT be removed.
    stores
        .github
        .link_installation(
            42,
            &InstallationLink {
                seat: seat_a.clone(),
                github_user_id: 200,
                linked_at_ms: 2_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("A replaces B");
    // B links again; inst:42:links now points to B.
    stores
        .github
        .link_installation(
            42,
            &InstallationLink {
                seat: seat_b.clone(),
                github_user_id: 100,
                linked_at_ms: 3_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("B re-links");
    // A's stale reverse entry or erase_seat must NOT drop B's link.
    let seat_b_links = format!("{prefix}:gh:seat:{{t-gh/seat-b}}:links");
    let _: () = redis::cmd("SADD")
        .arg(format!("{prefix}:gh:seat:{{t-gh/seat-a}}:links"))
        .arg(42)
        .query(&mut conn)
        .expect("ok");
    stores.github.erase_seat(&seat_a).expect("erase A");
    let b_members: Vec<u64> = redis::cmd("SMEMBERS")
        .arg(&seat_b_links)
        .query(&mut conn)
        .expect("ok");
    assert_eq!(
        b_members,
        vec![42],
        "B's reverse link must survive A's erase"
    );

    // Atomic unbind_repo: bind then unbind removes both forward and reverse.
    stores
        .github
        .bind_repo(42, 77, &seat_b, 4_000)
        .expect("bind");
    assert!(stores.github.unbind_repo(42, 77, &seat_b).expect("unbind"));
    let seat_b_binds = format!("{prefix}:gh:seat:{{t-gh/seat-b}}:binds");
    let fwd: Vec<String> = redis::cmd("ZRANGE")
        .arg(format!("{prefix}:gh:inst:{{42}}:repo:77"))
        .arg(0)
        .arg(-1)
        .query(&mut conn)
        .expect("ok");
    let rev: Vec<String> = redis::cmd("ZRANGE")
        .arg(&seat_b_binds)
        .arg(0)
        .arg(-1)
        .query(&mut conn)
        .expect("ok");
    assert!(
        fwd.is_empty() && rev.is_empty(),
        "forward and reverse must both be empty"
    );

    // Retry after failure at each deletion step in erase_seat_until.
    stores
        .github
        .bind_repo(42, 78, &seat_b, 5_000)
        .expect("bind2");
    for fail_at in 1..=6u64 {
        m.set_failing(false);
        m.fail_after_commands(fail_at);
        let _ = stores.github.erase_seat(&seat_b);
    }
    m.set_failing(false);
    stores.github.erase_seat(&seat_b).expect("final retry");
    let _ = keys;
}

#[test]
fn clear_run_keys_refuses_when_client_list_fails_and_rejects_noncanonical_seq() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:g6";
    let stores = replica(&m.url(), prefix);
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // Non-canonical u32 sequence numbers (leading zero, leading plus) must not
    // be treated as valid gateway idem keys.
    let scope_hex = hex::encode([0xabu8; 16]);
    let bad_zero = format!("{prefix}:idem:{{{scope_hex}}}:next:01");
    let bad_plus = format!("{prefix}:idem:{{{scope_hex}}}:next:+1");
    let good = format!("{prefix}:idem:{{{scope_hex}}}:next:1");
    for k in [&bad_zero, &bad_plus, &good] {
        let _: () = redis::cmd("SET")
            .arg(k)
            .arg("v")
            .query(&mut conn)
            .expect("ok");
    }
    let rep = stores.idempotency.clear_run_keys(true).expect("clear");
    assert_eq!(rep.idem, 1, "only canonical u32 sequence key should match");
    let remaining = m.key_names();
    assert!(remaining.contains(&bad_zero), "leading-zero key must stay");
    assert!(remaining.contains(&bad_plus), "plus-prefixed key must stay");
    assert!(!remaining.contains(&good), "canonical key must be deleted");

    // When CLIENT LIST fails (Redis error / unsupported), no_other_connected_clients
    // must fail closed (Err), never Ok(true).
    m.set_failing(true);
    assert!(
        stores.idempotency.no_other_connected_clients().is_err(),
        "CLIENT LIST error must refuse --delete (Err, not Ok(true))"
    );
    m.set_failing(false);
}

#[test]
fn erase_seat_runs_rejects_foreign_member_in_root_keys_and_checks_index_types() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:g9";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // Inject a foreign key (not a run key shape) into root_keys.
    let sc: [u8; 16] = rand::random();
    let rk = keys.root_keys(&sc);
    let sr = keys.seat_runs("t-g9", "s-g9");
    let foreign = "other:prefix:important";
    let _: () = redis::cmd("SET")
        .arg(foreign)
        .arg("keep-me")
        .query(&mut conn)
        .expect("ok");
    let _: () = redis::cmd("SADD")
        .arg(&rk)
        .arg(foreign)
        .query(&mut conn)
        .expect("ok");
    let _: () = redis::cmd("SADD")
        .arg(&sr)
        .arg(hex::encode(sc))
        .query(&mut conn)
        .expect("ok");

    assert!(
        stores.idempotency.erase_seat_runs("t-g9", "s-g9").is_err(),
        "foreign member in root_keys must fail closed (503)"
    );
    let still: Option<String> = redis::cmd("GET").arg(foreign).query(&mut conn).expect("ok");
    assert_eq!(
        still.as_deref(),
        Some("keep-me"),
        "foreign key must not be deleted"
    );

    // Wrong-type seat_runs index must fail BEFORE the script writes head.
    let sc2: [u8; 16] = rand::random();
    let bad_sr = keys.seat_runs("t-g9-type", "s-g9-type");
    let _: () = redis::cmd("SET")
        .arg(&bad_sr)
        .arg("string-not-set")
        .query(&mut conn)
        .expect("ok");
    let own2 = tamma_brain_core::store::RunOwner {
        tenant: "t-g9-type",
        seat: "s-g9-type",
        root_scope: sc2,
        is_root: true,
    };
    assert!(
        stores
            .idempotency
            .head_start_for_seat(&sc2, "tok", 0, own2)
            .is_err(),
        "wrong-type index must fail script"
    );
    assert_eq!(
        stores.idempotency.head(&sc2),
        Ok(None),
        "head must not be written when index type check fails"
    );
}

#[test]
fn github_unbind_checks_current_link_owner_and_rejects_malformed_members() {
    use tamma_brain_core::github::{GitHubStore, InstallationLink, SeatRef};
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:h5";
    let stores = replica(&m.url(), prefix);
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    let seat_a = SeatRef::new("t-h5", "seat-a").expect("a");
    let seat_b = SeatRef::new("t-h5", "seat-b").expect("b");

    // Malformed member in seat:binds must return an error, never silently skip.
    let a_binds = format!("{prefix}:gh:seat:{{t-h5/seat-a}}:binds");
    let _: () = redis::cmd("ZADD")
        .arg(&a_binds)
        .arg(1000)
        .arg("not-a-valid-inst-repo")
        .query(&mut conn)
        .expect("zadd malformed");
    assert!(
        stores.github.erase_seat(&seat_a).is_err(),
        "malformed seat:binds member must return an error, not skip"
    );
    let _: () = redis::cmd("DEL")
        .arg(&a_binds)
        .query(&mut conn)
        .expect("del malformed");

    // Seat A links inst 55 and binds repo 9; then seat B links inst 55 and
    // binds repo 9. Using a conditional unbind must leave B's binding intact
    // when inst:55:links now belongs to B.
    stores
        .github
        .link_installation(
            55,
            &InstallationLink {
                seat: seat_a.clone(),
                github_user_id: 1,
                linked_at_ms: 1_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("a link");
    stores
        .github
        .bind_repo(55, 9, &seat_a, 1_000)
        .expect("a bind");
    stores
        .github
        .link_installation(
            55,
            &InstallationLink {
                seat: seat_b.clone(),
                github_user_id: 2,
                linked_at_ms: 2_000,
                repo_ids: vec![],
                own_account: true,
            },
        )
        .expect("b link");
    stores
        .github
        .bind_repo(55, 9, &seat_b, 2_000)
        .expect("b bind");

    // Seat A erasing after B took over inst 55 must leave B's installation
    // link AND repo binding completely intact.
    stores
        .github
        .erase_seat(&seat_a)
        .expect("erase seat_a after B takeover");
    let links_after = stores.github.installation_links(55).expect("read links");
    assert!(
        links_after.iter().any(|l| l.seat == seat_b),
        "B's link must survive A's erase: {links_after:?}"
    );
    assert_eq!(
        stores.github.bound_repos(55).expect("bound_repos"),
        vec![9],
        "B's bound repo must survive A's erase"
    );
    let members: Vec<String> = redis::cmd("ZRANGE")
        .arg(format!("{prefix}:gh:inst:{{55}}:repo:9"))
        .arg(0)
        .arg(-1)
        .query(&mut conn)
        .expect("zrange");
    assert!(
        members.iter().any(|m| m == "t-h5/seat-b"),
        "B's repo binding member must survive A's erase: {members:?}"
    );

    // Malformed member in inst:55:repo:9 must error on unbind_tenant (when B is erased).
    let fwd_key = format!("{prefix}:gh:inst:{{55}}:repo:9");
    let _: () = redis::cmd("ZADD")
        .arg(&fwd_key)
        .arg(999999999999i64)
        .arg("malformed-no-slash")
        .query(&mut conn)
        .expect("zadd bad fwd");
    assert!(
        stores.github.erase_seat(&seat_b).is_err(),
        "malformed inst:repo member must return error, not skip"
    );
}

#[test]
fn erase_seat_runs_validates_hex_handles_missing_open_root_keys_and_partial_retry() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:k1";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // 1. Malformed root id in seat_runs must return Err (503).
    let sr_bad = keys.seat_runs("t-k1-bad", "s-k1-bad");
    let _: () = redis::cmd("SADD")
        .arg(&sr_bad)
        .arg("NOT-HEX-32")
        .query(&mut conn)
        .expect("sadd bad id");
    assert!(
        stores
            .idempotency
            .erase_seat_runs("t-k1-bad", "s-k1-bad")
            .is_err(),
        "malformed root id in seat_runs must fail with 503"
    );

    // 2. seat_open contains R, root_keys:R is missing while child head and
    // cached answer still exist: MUST keep R in seat_open/seat_runs and return
    // Err (503) on EVERY attempt until repaired.
    let sc_inc: [u8; 16] = rand::random();
    let child_inc: [u8; 16] = rand::random();
    let own_inc = tamma_brain_core::store::RunOwner {
        tenant: "t-k1-inc",
        seat: "s-k1-inc",
        root_scope: sc_inc,
        is_root: true,
    };
    let own_inc_child = tamma_brain_core::store::RunOwner {
        tenant: "t-k1-inc",
        seat: "s-k1-inc",
        root_scope: sc_inc,
        is_root: false,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&sc_inc, "tok-root", 0, own_inc),
        Ok(true)
    );
    assert_eq!(
        stores
            .idempotency
            .head_note_for_seat(&child_inc, "tok-child", 0, own_inc_child),
        Ok(true)
    );
    let cid_key = IdemKey {
        scope: sc_inc,
        step_seq: 1,
        op: Op::NextStep,
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            cid_key,
            [9u8; 32],
            Arc::from(&b"{\"ok\":true}"[..]),
            PositionWrite::Keep,
            own_inc,
            1_000,
        ),
        IdemOutcome::Miss
    );
    // Delete root_keys:R while R is still open in seat_open.
    let rk_inc = keys.root_keys(&sc_inc);
    let _: () = redis::cmd("DEL")
        .arg(&rk_inc)
        .query(&mut conn)
        .expect("del rk_inc");
    assert!(
        stores
            .idempotency
            .erase_seat_runs("t-k1-inc", "s-k1-inc")
            .is_err(),
        "first erase of open root without root_keys must fail with 503"
    );
    assert!(
        stores
            .idempotency
            .erase_seat_runs("t-k1-inc", "s-k1-inc")
            .is_err(),
        "second erase of open root without root_keys must STILL fail with 503"
    );
    let so_inc = keys.seat_open("t-k1-inc", "s-k1-inc");
    let still_open: i64 = redis::cmd("SISMEMBER")
        .arg(&so_inc)
        .arg(hex::encode(sc_inc))
        .query(&mut conn)
        .expect("sismember");
    assert_eq!(
        still_open, 1,
        "inconsistent open root must stay in seat_open until repaired"
    );

    // 3. Partial erase failing AFTER the first root's deletion: r1 is deleted,
    // r2 fails on its head key (during ERASE_ROOT), then retry deletes r2 and succeeds.
    let mut pair = [rand::random::<[u8; 16]>(), rand::random::<[u8; 16]>()];
    pair.sort_by_key(|r| hex::encode(r));
    let [r1, r2] = pair;
    for r in [r1, r2] {
        let own = tamma_brain_core::store::RunOwner {
            tenant: "t-k1-two",
            seat: "s-k1-two",
            root_scope: r,
            is_root: true,
        };
        assert_eq!(
            stores.idempotency.head_start_for_seat(&r, "tok", 0, own),
            Ok(true)
        );
    }
    let head2 = keys.head(&r2);
    let hits = m.fail_matching(Some(&head2));
    assert!(stores
        .idempotency
        .erase_seat_runs("t-k1-two", "s-k1-two")
        .is_err());
    assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    m.fail_matching(None);
    // r1 was deleted BEFORE the failure on r2; r2 is still present!
    assert_eq!(
        stores.idempotency.head(&r1),
        Ok(None),
        "r1 must already be deleted before r2 failed"
    );
    assert!(
        stores.idempotency.head(&r2).expect("read r2").is_some(),
        "r2 must remain after failing mid-erase"
    );
    assert!(stores
        .idempotency
        .erase_seat_runs("t-k1-two", "s-k1-two")
        .is_ok());
    assert_eq!(stores.idempotency.head(&r1), Ok(None));
    assert_eq!(stores.idempotency.head(&r2), Ok(None));
}

#[test]
fn close_root_on_absent_or_expired_root_is_noop_and_rejects_foreign_member() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:k2k3";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // Closing an absent root must create NO keys and NO set members.
    let absent: [u8; 16] = rand::random();
    let own_absent = tamma_brain_core::store::RunOwner {
        tenant: "t-k2",
        seat: "s-k2",
        root_scope: absent,
        is_root: true,
    };
    stores
        .idempotency
        .close_root(own_absent, 1_000)
        .expect("close absent");
    assert!(
        m.key_names().is_empty(),
        "closing an absent root must not create any keys: {:?}",
        m.key_names()
    );

    // Foreign member in root_keys causes close_root to error WITHOUT
    // changing the expiry of any live member.
    let sc: [u8; 16] = rand::random();
    let own = tamma_brain_core::store::RunOwner {
        tenant: "t-k3",
        seat: "s-k3",
        root_scope: sc,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&sc, "tok", 0, own),
        Ok(true)
    );
    let rk = keys.root_keys(&sc);
    let head = keys.head(&sc);
    let _: () = redis::cmd("SADD")
        .arg(&rk)
        .arg("foreign:prefix:key")
        .query(&mut conn)
        .expect("sadd foreign");
    assert!(
        stores.idempotency.close_root(own, 1_000).is_err(),
        "foreign member in root_keys must fail close_root"
    );
    assert!(
        m.pttl(&head).is_none(),
        "live head expiry must not be modified when close_root rejects a foreign member"
    );
}

#[test]
fn seat_runs_shrinks_expired_members_while_one_root_stays_open() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:k4";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    let open_root: [u8; 16] = rand::random();
    let open_own = tamma_brain_core::store::RunOwner {
        tenant: "t-k4",
        seat: "s-k4",
        root_scope: open_root,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&open_root, "tok-open", 0, open_own),
        Ok(true)
    );

    // Seed 1,000 expired root ids (no root_keys exist for them) into seat_runs.
    let sr = keys.seat_runs("t-k4", "s-k4");
    for _ in 0..1_000 {
        let dead: [u8; 16] = rand::random();
        let _: () = redis::cmd("SADD")
            .arg(&sr)
            .arg(hex::encode(dead))
            .query(&mut conn)
            .expect("sadd dead");
    }
    let before: usize = redis::cmd("SCARD")
        .arg(&sr)
        .query(&mut conn)
        .expect("scard");
    assert_eq!(before, 1_001);

    // Starting a new root prunes a bounded batch of expired members from seat_runs.
    let r_new: [u8; 16] = rand::random();
    let new_own = tamma_brain_core::store::RunOwner {
        tenant: "t-k4",
        seat: "s-k4",
        root_scope: r_new,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&r_new, "tok-new", 0, new_own),
        Ok(true)
    );
    let after: usize = redis::cmd("SCARD")
        .arg(&sr)
        .query(&mut conn)
        .expect("scard");
    assert!(
        after < before,
        "seat_runs must shrink expired members on start (before={before}, after={after})"
    );

    // Closing a root while another root stays open ALSO prunes expired members.
    stores
        .idempotency
        .close_root(new_own, 2_000)
        .expect("close new_own");
    let after_close: usize = redis::cmd("SCARD")
        .arg(&sr)
        .query(&mut conn)
        .expect("scard");
    assert!(
        after_close < after,
        "seat_runs must shrink expired members on close too (after_start={after}, after_close={after_close})"
    );
}

#[test]
fn in_memory_store_never_serves_expired_entries_before_purge() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use tamma_brain_core::store::{IdempotencyStore, InMemoryIdempotencyStore, RunOwner};
    let clock = Arc::new(AtomicU64::new(1_000));
    let clk = clock.clone();
    let store = InMemoryIdempotencyStore::new(60_000)
        .with_terminal_ttl(5_000)
        .with_clock(Arc::new(move || clk.load(Ordering::Relaxed)));
    let root: [u8; 16] = rand::random();
    let own = RunOwner {
        tenant: "t-k5-im",
        seat: "s-k5-im",
        root_scope: root,
        is_root: true,
    };
    assert_eq!(store.head_start_for_seat(&root, "tok", 0, own), Ok(true));
    assert_eq!(
        store.claim_terminal_for_seat(&root, Arc::from(&b"{\"ok\":true}"[..]), own, 1_000),
        Ok(Some(Arc::from(&b"{\"ok\":true}"[..])))
    );
    // Advance ONLY the clock past deadline (1_000 + 5_000) WITHOUT calling
    // purge_expired or any write/observed_now method.
    clock.store(6_000, Ordering::Relaxed);
    assert_eq!(
        store.head(&root),
        Ok(None),
        "expired head must not be served when current time advances"
    );
    assert_eq!(
        store.terminal(&root),
        Ok(None),
        "expired term must not be served when current time advances"
    );
    assert_eq!(store.head_and_terminal(&root), Ok((None, None)));
}

#[test]
fn ending_scripts_validate_root_members_before_any_write_and_recover_after_repair() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:prewrite";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // 1. idem_store_script (ending a root): malformed member in root_keys must
    // fail BEFORE writing idem, hwm, term, or deleting pos.
    let r1: [u8; 16] = rand::random();
    let own1 = tamma_brain_core::store::RunOwner {
        tenant: "t-pw",
        seat: "s-pw",
        root_scope: r1,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&r1, "tok1", 0, own1),
        Ok(true)
    );
    let pos1 = tamma_brain_core::store::RunPosition {
        answered: 1,
        step_seq: 2,
        prev_receipt_hash: [1u8; 32],
        total_steps: 1,
        run_started_ms: 1_000,
        bookmark: [2u8; 16],
    };
    let k1_step1 = IdemKey {
        scope: r1,
        step_seq: 1,
        op: Op::NextStep,
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            k1_step1,
            [1u8; 32],
            Arc::from(&b"{\"s\":1}"[..]),
            PositionWrite::Set(&pos1),
            own1,
            1_000,
        ),
        IdemOutcome::Miss
    );
    let rk1 = keys.root_keys(&r1);
    let _: () = redis::cmd("SADD")
        .arg(&rk1)
        .arg("malformed:foreign:key")
        .query(&mut conn)
        .expect("sadd bad");
    let k1_end = IdemKey {
        scope: r1,
        step_seq: 2,
        op: Op::NextStep,
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            k1_end,
            [2u8; 32],
            Arc::from(&b"{\"done\":true}"[..]),
            PositionWrite::End,
            own1,
            2_000,
        ),
        IdemOutcome::Unavailable
    );
    // Nothing written: idem(step 2) absent, term absent, pos still present, root_keys still persistent.
    assert_eq!(
        stores.idempotency.lookup(&k1_end, &[2u8; 32], 2_000),
        IdemOutcome::Miss
    );
    assert_eq!(stores.idempotency.terminal(&r1), Ok(None));
    assert!(stores
        .idempotency
        .run_mark(&r1, 2_000)
        .expect("mark")
        .position
        .is_some());
    assert!(m.pttl(&rk1).is_none());
    // Repair root_keys and repeat -> succeeds!
    let _: () = redis::cmd("SREM")
        .arg(&rk1)
        .arg("malformed:foreign:key")
        .query(&mut conn)
        .expect("srem bad");
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            k1_end,
            [2u8; 32],
            Arc::from(&b"{\"done\":true}"[..]),
            PositionWrite::End,
            own1,
            2_000,
        ),
        IdemOutcome::Miss
    );
    assert!(stores.idempotency.terminal(&r1).expect("term").is_some());

    // 2. terminal_claim_script: malformed member in root_keys must fail BEFORE
    // writing term or deleting pos.
    let r2: [u8; 16] = rand::random();
    let own2 = tamma_brain_core::store::RunOwner {
        tenant: "t-pw",
        seat: "s-pw",
        root_scope: r2,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&r2, "tok2", 0, own2),
        Ok(true)
    );
    let rk2 = keys.root_keys(&r2);
    let _: () = redis::cmd("SADD")
        .arg(&rk2)
        .arg("malformed:foreign:key")
        .query(&mut conn)
        .expect("sadd bad");
    assert!(stores
        .idempotency
        .claim_terminal_for_seat(&r2, Arc::from(&b"{\"ended\":true}"[..]), own2, 2_000)
        .is_err());
    assert_eq!(stores.idempotency.terminal(&r2), Ok(None));
    assert!(m.pttl(&rk2).is_none());
    // Repair and repeat -> succeeds!
    let _: () = redis::cmd("SREM")
        .arg(&rk2)
        .arg("malformed:foreign:key")
        .query(&mut conn)
        .expect("srem bad");
    assert!(stores
        .idempotency
        .claim_terminal_for_seat(&r2, Arc::from(&b"{\"ended\":true}"[..]), own2, 2_000)
        .expect("claim after repair")
        .is_some());
}

#[test]
fn client_list_requires_matching_numeric_client_id() {
    let m = MockRedis::start().expect("mock");
    let stores = replica(&m.url(), "tamma:test:clid");

    // Default mock returns CLIENT ID = 1 and CLIENT LIST = "id=1 addr=127.0.0.1:1\n".
    assert_eq!(stores.idempotency.no_other_connected_clients(), Ok(true));

    // Wrong client id (does not match CLIENT ID = 1) -> Ok(false).
    m.set_client_list_reply(Some(b"id=99 addr=127.0.0.1:99\n".to_vec()));
    assert_eq!(stores.idempotency.no_other_connected_clients(), Ok(false));

    // Non-numeric id=, leading-zero id=01, duplicate id=, or malformed token without '=' -> Err.
    for bad in [
        &b"id=abc addr=127.0.0.1:1\n"[..],
        &b"id=01 addr=127.0.0.1:1\n"[..],
        &b"id=1 id=2 addr=127.0.0.1:1\n"[..],
        &b"id=1 id=1 addr=127.0.0.1:1\n"[..],
        &b"id=1 addr=127.0.0.1:1 broken_token\n"[..],
        &b"id=1 addr=\n"[..],
    ] {
        m.set_client_list_reply(Some(bad.to_vec()));
        assert!(
            stores.idempotency.no_other_connected_clients().is_err(),
            "expected error for {:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

#[test]
fn foreign_other_root_member_never_expired_or_deleted() {
    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:otherroot";
    let stores = replica(&m.url(), prefix);
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");

    let root_a: [u8; 16] = rand::random();
    let root_b: [u8; 16] = rand::random();
    let child_b: [u8; 16] = rand::random();
    let unknown_sc: [u8; 16] = rand::random();
    let own_a = tamma_brain_core::store::RunOwner {
        tenant: "t-or",
        seat: "seat-a",
        root_scope: root_a,
        is_root: true,
    };
    let own_b = tamma_brain_core::store::RunOwner {
        tenant: "t-or",
        seat: "seat-b",
        root_scope: root_b,
        is_root: true,
    };
    let own_child_b = tamma_brain_core::store::RunOwner {
        tenant: "t-or",
        seat: "seat-b",
        root_scope: root_b,
        is_root: false,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root_a, "tok-a", 0, own_a),
        Ok(true)
    );
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root_b, "tok-b", 0, own_b),
        Ok(true)
    );
    assert_eq!(
        stores
            .idempotency
            .head_note_for_seat(&child_b, "tok-cb", 0, own_child_b),
        Ok(true)
    );
    let head_unknown = keys.head(&unknown_sc);
    let _: () = redis::cmd("SET")
        .arg(&head_unknown)
        .arg("0|tok-u")
        .query(&mut conn)
        .expect("set unknown");

    let rk_a = keys.root_keys(&root_a);
    let head_b = keys.head(&root_b);
    let head_cb = keys.head(&child_b);

    // Every foreign/unowned member (another root, another root's child, or an
    // unknown scope) must fail both close_root and erase_seat_runs with 503
    // and never expire or delete the target key.
    for (label, foreign_key, check_scope) in [
        ("other root", &head_b, root_b),
        ("other root child", &head_cb, child_b),
        ("unknown scope", &head_unknown, unknown_sc),
    ] {
        let _: () = redis::cmd("SADD")
            .arg(&rk_a)
            .arg(foreign_key)
            .query(&mut conn)
            .expect("sadd foreign");
        assert!(
            stores.idempotency.close_root(own_a, 1_000).is_err(),
            "{label}: close_root must fail"
        );
        assert!(
            m.pttl(foreign_key).is_none(),
            "{label}: foreign key must not gain an expiry"
        );
        assert!(
            stores
                .idempotency
                .erase_seat_runs("t-or", "seat-a")
                .is_err(),
            "{label}: erase_seat_runs must fail"
        );
        assert!(
            stores
                .idempotency
                .head(&check_scope)
                .expect("head")
                .is_some(),
            "{label}: foreign key must not be deleted"
        );
        let _: () = redis::cmd("SREM")
            .arg(&rk_a)
            .arg(foreign_key)
            .query(&mut conn)
            .expect("srem foreign");
    }
}

#[test]
fn pin_cas_for_seat_refuses_erased_seat_in_redis_and_memory() {
    use tamma_brain_core::auth::InMemoryDeviceRegistry;
    use tamma_brain_core::cells::{InMemoryTenantCellStore, PinCasError, TenantCellStore};

    // 1. Redis
    let m = MockRedis::start().expect("mock");
    let stores = replica(&m.url(), "tamma:test:pincas");
    stores
        .devices
        .erase_seat("t-pin", "s-pin", 1_000)
        .expect("erase");
    assert_eq!(
        stores
            .pins
            .compare_and_set_for_seat(CellPool::Desktop, "t-pin", "s-pin", None, "cell-1"),
        Err(PinCasError::SeatErased)
    );
    assert_eq!(stores.pins.get(CellPool::Desktop, "t-pin"), None);

    // 2. In-memory
    let dev = Arc::new(InMemoryDeviceRegistry::new(4));
    let pins = InMemoryTenantCellStore::new().with_devices(dev.clone());
    dev.erase_seat("t-pin", "s-pin", 1_000).expect("erase");
    assert_eq!(
        pins.compare_and_set_for_seat(CellPool::Desktop, "t-pin", "s-pin", None, "cell-1"),
        Err(PinCasError::SeatErased)
    );
    assert_eq!(pins.get(CellPool::Desktop, "t-pin"), None);
}

#[test]
fn commit_continue_is_atomic_on_second_head_conflict_in_redis_and_memory() {
    use tamma_brain_core::store::{
        ContinueCommitOutcome, ContinueHeadRaise, ContinueHeadRenew, ContinuePosition,
        InMemoryIdempotencyStore, RunOwner, RunPosition,
    };

    let run_case = |store: &dyn IdempotencyStore| {
        let root: [u8; 16] = rand::random();
        let child: [u8; 16] = rand::random();
        let grand: [u8; 16] = rand::random();
        let own_r = RunOwner {
            tenant: "t-cc",
            seat: "s-cc",
            root_scope: root,
            is_root: true,
        };
        let own_c = RunOwner {
            tenant: "t-cc",
            seat: "s-cc",
            root_scope: root,
            is_root: false,
        };
        assert_eq!(store.head_start_for_seat(&root, "p0", 0, own_r), Ok(true));
        assert_eq!(store.head_note_for_seat(&child, "c0", 0, own_c), Ok(true));
        assert_eq!(store.head_note_for_seat(&grand, "g0", 0, own_c), Ok(true));
        // Advance child head to since_ms = 500 so renewing both at 400 fails on the 2nd head.
        assert_eq!(
            store.head_renew_for_seat(&child, "c500", 500, own_c),
            Ok(true)
        );
        let pos = RunPosition {
            answered: 1,
            step_seq: 2,
            prev_receipt_hash: [3u8; 32],
            total_steps: 1,
            run_started_ms: 100,
            bookmark: [4u8; 16],
        };
        let pos_key = IdemKey {
            scope: root,
            step_seq: 1,
            op: Op::Respond,
        };
        let renews = [
            ContinueHeadRenew {
                scope: root,
                token: "p400",
            },
            ContinueHeadRenew {
                scope: child,
                token: "c400",
            },
        ];
        let raises = [ContinueHeadRaise {
            scope: grand,
            since_ms: 900,
        }];
        let out = store
            .commit_continue(
                own_r,
                400,
                Some(ContinuePosition {
                    key: pos_key,
                    fingerprint: [5u8; 32],
                    body: Arc::from(&b"{}"[..]),
                    position: &pos,
                }),
                &renews,
                &raises,
                400,
            )
            .expect("commit");
        assert_eq!(out, ContinueCommitOutcome::TokenReplaced);
        // Neither position, parent head, nor raised grandchild head may have changed!
        assert_eq!(store.head(&root).expect("head").expect("some").token, "p0");
        assert_eq!(
            store.head(&grand).expect("grand").expect("some").since_ms,
            0
        );
        assert!(store.run_mark(&root, 400).expect("mark").position.is_none());
        assert_eq!(store.lookup(&pos_key, &[5u8; 32], 400), IdemOutcome::Miss);

        // Now succeed with since_ms = 600 and per-raise grandchild since_ms = 900 (> 600).
        let out_ok = store
            .commit_continue(
                own_r,
                600,
                Some(ContinuePosition {
                    key: pos_key,
                    fingerprint: [5u8; 32],
                    body: Arc::from(&b"{}"[..]),
                    position: &pos,
                }),
                &renews,
                &raises,
                600,
            )
            .expect("commit ok");
        assert_eq!(out_ok, ContinueCommitOutcome::Committed);
        assert_eq!(
            store.head(&root).expect("head").expect("some").since_ms,
            600
        );
        assert_eq!(
            store.head(&grand).expect("grand").expect("some").since_ms,
            900,
            "per-descendant raised since_ms must be preserved, not clamped to parent since_ms"
        );
    };

    let mem = InMemoryIdempotencyStore::new(60_000);
    run_case(&mem);

    let m = MockRedis::start().expect("mock");
    let prefix = "tamma:test:cc";
    let stores = replica(&m.url(), prefix);
    run_case(stores.idempotency.as_ref());

    // Wrong-type raised head key must fail BEFORE the first write in Redis.
    let keys = tamma_brain_redis::KeySpace::new(prefix).expect("keys");
    let client = redis::Client::open(m.url()).expect("client");
    let mut conn = client.get_connection().expect("conn");
    let r_wt: [u8; 16] = rand::random();
    let bad_raise: [u8; 16] = rand::random();
    let own_wt = RunOwner {
        tenant: "t-cc-wt",
        seat: "s-cc-wt",
        root_scope: r_wt,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&r_wt, "p0", 0, own_wt),
        Ok(true)
    );
    let _: () = redis::cmd("SADD")
        .arg(keys.head(&bad_raise))
        .arg("not-a-string")
        .query(&mut conn)
        .expect("sadd wrong type");
    assert!(
        stores
            .idempotency
            .commit_continue(
                own_wt,
                100,
                None,
                &[ContinueHeadRenew {
                    scope: r_wt,
                    token: "p100",
                }],
                &[ContinueHeadRaise {
                    scope: bad_raise,
                    since_ms: 200,
                }],
                100,
            )
            .is_err(),
        "wrong-type raised head must fail before any write"
    );
    assert_eq!(
        stores
            .idempotency
            .head(&r_wt)
            .expect("head")
            .expect("some")
            .token,
        "p0",
        "parent head must remain untouched when raised head type check fails"
    );
}

#[test]
fn in_memory_and_redis_root_lifecycle_parity() {
    use std::sync::atomic::{AtomicU64, Ordering};
    use tamma_brain_core::store::{InMemoryIdempotencyStore, RunOwner};

    fn exercise(
        store: &dyn IdempotencyStore,
        now_ms: u64,
        advance_past_ttl: impl FnOnce(),
    ) -> Vec<bool> {
        let mut results = Vec::new();
        let absent: [u8; 16] = rand::random();
        let own_abs = RunOwner {
            tenant: "t-par",
            seat: "s-par",
            root_scope: absent,
            is_root: true,
        };
        store.close_root(own_abs, now_ms).expect("close absent");
        results.push(store.head(&absent).expect("abs").is_none());

        let root: [u8; 16] = rand::random();
        let child: [u8; 16] = rand::random();
        let own_r = RunOwner {
            tenant: "t-par",
            seat: "s-par",
            root_scope: root,
            is_root: true,
        };
        let own_c = RunOwner {
            tenant: "t-par",
            seat: "s-par",
            root_scope: root,
            is_root: false,
        };
        results.push(store.head_start_for_seat(&root, "rt", 0, own_r).expect("r"));
        results.push(store.head_note_for_seat(&child, "ct", 0, own_c).expect("c"));
        store.close_root(own_r, now_ms).expect("close");
        // Head stays until deadline; new head write is refused.
        results.push(store.head(&root).expect("head").is_some());
        results.push(
            store
                .head_note_for_seat(&child, "ct2", 0, own_c)
                .expect("refused"),
        );
        advance_past_ttl();
        // Past deadline (without purge): head gone, child write refused.
        results.push(store.head(&root).expect("expired").is_none());
        results.push(
            store
                .head_note_for_seat(&child, "ct3", 0, own_c)
                .expect("after exp"),
        );
        results
    }

    let clk = Arc::new(AtomicU64::new(1_000));
    let clk_c = clk.clone();
    let mem = InMemoryIdempotencyStore::new(60_000)
        .with_terminal_ttl(150)
        .with_clock(Arc::new(move || clk_c.load(Ordering::Relaxed)));
    let mem_res = exercise(&mem, 1_000, || clk.store(1_300, Ordering::Relaxed));

    let m = MockRedis::start().expect("mock");
    let mut cfg = RedisConfig::new(m.url());
    cfg.prefix = "tamma:test:par".into();
    let red = RedisStores::connect(
        &cfg,
        tamma_brain_redis::StoreSettings {
            terminal_ttl_ms: 150,
            ..Default::default()
        },
    )
    .expect("redis");
    let red_res = exercise(red.idempotency.as_ref(), 1_000, || {
        std::thread::sleep(Duration::from_millis(220));
    });

    assert_eq!(
        mem_res, red_res,
        "in-memory and Redis lifecycle outcomes must match step for step"
    );
    assert_eq!(mem_res, vec![true, true, true, true, false, true, false]);
}

#[test]
#[ignore = "requires TEST_REDIS_URL"]
fn live_root_lifecycle_and_erase_parity() {
    let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL");
    let prefix = format!("tamma:live:parity:{}", rand::random::<u32>());
    let mut cfg = RedisConfig::new(&url);
    cfg.prefix = prefix.clone();
    let stores = RedisStores::connect(
        &cfg,
        tamma_brain_redis::StoreSettings {
            terminal_ttl_ms: 200,
            ..Default::default()
        },
    )
    .expect("connect");
    let keys = tamma_brain_redis::KeySpace::new(&prefix).expect("keys");
    let client = redis::Client::open(url).expect("client");
    let mut conn = client.get_connection().expect("conn");

    // 1. Closing an absent root does nothing.
    let absent: [u8; 16] = rand::random();
    let own_absent = tamma_brain_core::store::RunOwner {
        tenant: "t-live-k2",
        seat: "s-live-k2",
        root_scope: absent,
        is_root: true,
    };
    stores
        .idempotency
        .close_root(own_absent, 1_000)
        .expect("close absent");
    let exists: i64 = redis::cmd("EXISTS")
        .arg(keys.root_keys(&absent))
        .query(&mut conn)
        .expect("exists");
    assert_eq!(exists, 0);

    // 2. Child write after root deadline expires is refused.
    let root: [u8; 16] = rand::random();
    let child: [u8; 16] = rand::random();
    let own_r = tamma_brain_core::store::RunOwner {
        tenant: "t-live-k5",
        seat: "s-live-k5",
        root_scope: root,
        is_root: true,
    };
    let own_c = tamma_brain_core::store::RunOwner {
        tenant: "t-live-k5",
        seat: "s-live-k5",
        root_scope: root,
        is_root: false,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&root, "t", 0, own_r),
        Ok(true)
    );
    stores.idempotency.close_root(own_r, 1_000).expect("close");
    std::thread::sleep(Duration::from_millis(260));
    assert_eq!(
        stores
            .idempotency
            .head_note_for_seat(&child, "tc", 0, own_c),
        Ok(false)
    );

    // 3. Malformed root id in seat_runs fails closed.
    let sr_bad = keys.seat_runs("t-live-k1", "s-live-k1");
    let _: () = redis::cmd("SADD")
        .arg(&sr_bad)
        .arg("BAD")
        .query(&mut conn)
        .expect("sadd");
    assert!(stores
        .idempotency
        .erase_seat_runs("t-live-k1", "s-live-k1")
        .is_err());
    let _: () = redis::cmd("DEL")
        .arg(&sr_bad)
        .query(&mut conn)
        .expect("del");

    // 4. seat_runs shrinks expired members while one root stays open.
    let open_r: [u8; 16] = rand::random();
    let own_open = tamma_brain_core::store::RunOwner {
        tenant: "t-live-k4",
        seat: "s-live-k4",
        root_scope: open_r,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&open_r, "t", 0, own_open),
        Ok(true)
    );
    let sr4 = keys.seat_runs("t-live-k4", "s-live-k4");
    for _ in 0..100 {
        let dead: [u8; 16] = rand::random();
        let _: () = redis::cmd("SADD")
            .arg(&sr4)
            .arg(hex::encode(dead))
            .query(&mut conn)
            .expect("sadd");
    }
    let before: usize = redis::cmd("SCARD")
        .arg(&sr4)
        .query(&mut conn)
        .expect("scard");
    let r2: [u8; 16] = rand::random();
    let own2 = tamma_brain_core::store::RunOwner {
        tenant: "t-live-k4",
        seat: "s-live-k4",
        root_scope: r2,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&r2, "t", 0, own2),
        Ok(true)
    );
    let after: usize = redis::cmd("SCARD")
        .arg(&sr4)
        .query(&mut conn)
        .expect("scard");
    assert!(after < before);
    stores.idempotency.close_root(own2, 2_000).expect("close");
    let after_close: usize = redis::cmd("SCARD")
        .arg(&sr4)
        .query(&mut conn)
        .expect("scard");
    assert!(after_close < after);
    stores
        .idempotency
        .erase_seat_runs("t-live-k4", "s-live-k4")
        .expect("cleanup");

    // 5. Real Lua pre-write validation in terminal_claim_script: malformed member
    // leaves term unwritten until repaired.
    let r5: [u8; 16] = rand::random();
    let own5 = tamma_brain_core::store::RunOwner {
        tenant: "t-live-l6",
        seat: "s-live-l6",
        root_scope: r5,
        is_root: true,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&r5, "t5", 0, own5),
        Ok(true)
    );
    let rk5 = keys.root_keys(&r5);
    let _: () = redis::cmd("SADD")
        .arg(&rk5)
        .arg("bad:foreign:member")
        .query(&mut conn)
        .expect("sadd bad");
    assert!(stores
        .idempotency
        .claim_terminal_for_seat(&r5, Arc::from(&b"{\"ok\":true}"[..]), own5, 1_000)
        .is_err());
    assert_eq!(stores.idempotency.terminal(&r5), Ok(None));
    let _: () = redis::cmd("SREM")
        .arg(&rk5)
        .arg("bad:foreign:member")
        .query(&mut conn)
        .expect("srem bad");
    assert!(stores
        .idempotency
        .claim_terminal_for_seat(&r5, Arc::from(&b"{\"ok\":true}"[..]), own5, 1_000)
        .expect("claim after repair")
        .is_some());
    stores
        .idempotency
        .erase_seat_runs("t-live-l6", "s-live-l6")
        .expect("cleanup");

    // Wrong-type cancel_meta key must be refused before any write in terminal_claim_script.
    let r5b: [u8; 16] = rand::random();
    let own5b = tamma_brain_core::store::RunOwner {
        tenant: "t-live-cm",
        seat: "s-live-cm",
        root_scope: r5b,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&r5b, "t5b", 0, own5b),
        Ok(true)
    );
    let cm5b = keys.cancel_meta(&r5b);
    let _: () = redis::cmd("SADD")
        .arg(&cm5b)
        .arg("wrong-type")
        .query(&mut conn)
        .expect("sadd bad cm");
    assert!(stores
        .idempotency
        .claim_terminal_with_cancel_meta(
            &r5b,
            Arc::from(&b"{\"ok\":true}"[..]),
            Some(Arc::from(&b"{\"outcome\":\"cancelled\"}"[..])),
            own5b,
            1_000,
        )
        .is_err());
    assert_eq!(stores.idempotency.terminal(&r5b), Ok(None));
    let _: () = redis::cmd("DEL")
        .arg(&cm5b)
        .query(&mut conn)
        .expect("del bad cm");
    stores
        .idempotency
        .erase_seat_runs("t-live-cm", "s-live-cm")
        .expect("cleanup");

    // 6. Real Redis commits head renewals and a separate descendant timestamp.
    // Also covers ContinuePosition persistence and wrong-type raised head refusal.
    let r6: [u8; 16] = rand::random();
    let c6: [u8; 16] = rand::random();
    let g6: [u8; 16] = rand::random();
    let bad_g6: [u8; 16] = rand::random();
    let own6 = tamma_brain_core::store::RunOwner {
        tenant: "t-live-cc",
        seat: "s-live-cc",
        root_scope: r6,
        is_root: true,
    };
    let own6_c = tamma_brain_core::store::RunOwner {
        tenant: "t-live-cc",
        seat: "s-live-cc",
        root_scope: r6,
        is_root: false,
    };
    assert_eq!(
        stores.idempotency.head_start_for_seat(&r6, "p0", 0, own6),
        Ok(true)
    );
    assert_eq!(
        stores.idempotency.head_note_for_seat(&c6, "c0", 0, own6_c),
        Ok(true)
    );
    assert_eq!(
        stores.idempotency.head_note_for_seat(&g6, "g0", 0, own6_c),
        Ok(true)
    );
    let pos6 = tamma_brain_core::store::RunPosition {
        answered: 3,
        step_seq: 4,
        prev_receipt_hash: rand::random(),
        total_steps: 3,
        run_started_ms: 1_800_000_000_000,
        bookmark: tamma_brain_core::store::bookmark_tag("live-bookmark-6"),
    };
    let pos6_key = IdemKey {
        scope: r6,
        step_seq: 3,
        op: Op::NextStep,
    };
    let pos6_fp: [u8; 32] = rand::random();
    let pos6_body: Arc<[u8]> = Arc::from(&br#"{"step":3}"#[..]);
    let out6 = stores
        .idempotency
        .commit_continue(
            own6,
            600,
            Some(tamma_brain_core::store::ContinuePosition {
                key: pos6_key,
                fingerprint: pos6_fp,
                body: pos6_body,
                position: &pos6,
            }),
            &[
                tamma_brain_core::store::ContinueHeadRenew {
                    scope: r6,
                    token: "p600",
                },
                tamma_brain_core::store::ContinueHeadRenew {
                    scope: c6,
                    token: "c600",
                },
            ],
            &[tamma_brain_core::store::ContinueHeadRaise {
                scope: g6,
                since_ms: 900,
            }],
            600,
        )
        .expect("live commit_continue");
    assert_eq!(
        out6,
        tamma_brain_core::store::ContinueCommitOutcome::Committed
    );
    assert_eq!(
        stores
            .idempotency
            .head(&g6)
            .expect("g6")
            .expect("some")
            .since_ms,
        900
    );
    assert_eq!(
        stores.idempotency.run_mark(&r6, 0),
        Ok(tamma_brain_core::store::RunMark {
            high_water: Some(3),
            position: Some(pos6),
        })
    );
    // Wrong-type raised head must be refused before any head renewal is written.
    let bad_head_key = keys.head(&bad_g6);
    let _: () = redis::cmd("SADD")
        .arg(&bad_head_key)
        .arg("not-a-head-string")
        .query(&mut conn)
        .expect("sadd wrong type");
    assert!(
        stores
            .idempotency
            .commit_continue(
                own6,
                700,
                None,
                &[tamma_brain_core::store::ContinueHeadRenew {
                    scope: r6,
                    token: "p700",
                }],
                &[tamma_brain_core::store::ContinueHeadRaise {
                    scope: bad_g6,
                    since_ms: 1_000,
                }],
                700,
            )
            .is_err(),
        "wrong-type raised head must fail commit_continue"
    );
    assert_eq!(
        stores
            .idempotency
            .head(&r6)
            .expect("r6")
            .expect("some")
            .token,
        "p600",
        "parent head must be unchanged when wrong-type raised head fails"
    );
    let _: () = redis::cmd("DEL")
        .arg(&bad_head_key)
        .query(&mut conn)
        .expect("del wrong type");
    stores
        .idempotency
        .erase_seat_runs("t-live-cc", "s-live-cc")
        .expect("cleanup");
}

#[test]
fn request_id_reuse_after_expiry_keeps_new_root_answer_and_erases_cleanly_in_both_stores() {
    use tamma_brain_core::store::{InMemoryIdempotencyStore, RunOwner};

    let cid_scope: [u8; 16] = rand::random();
    let root1: [u8; 16] = rand::random();
    let root2: [u8; 16] = rand::random();
    let fp1: [u8; 32] = rand::random();
    let fp2: [u8; 32] = rand::random();
    let body1: Arc<[u8]> = Arc::from(&br#"{"run":"first"}"#[..]);
    let body2: Arc<[u8]> = Arc::from(&br#"{"run":"second"}"#[..]);

    let own1 = RunOwner {
        tenant: "t-reuse",
        seat: "s-reuse",
        root_scope: root1,
        is_root: true,
    };
    let own2 = RunOwner {
        tenant: "t-reuse",
        seat: "s-reuse",
        root_scope: root2,
        is_root: true,
    };
    let key = IdemKey {
        scope: cid_scope,
        step_seq: 0,
        op: Op::Start,
    };

    // 1. InMemoryIdempotencyStore: reuse the request-id shortly BEFORE root 1's
    // 7-day deadline so root 2's cached entry is still live right AFTER root 1
    // is purged (proves the ownership guard protects root 2's entry).
    let mem = InMemoryIdempotencyStore::new(1_000);
    assert_eq!(mem.head_start_for_seat(&root1, "tok1", 100, own1), Ok(true));
    assert_eq!(
        mem.store_at_for_seat(key, fp1, body1.clone(), PositionWrite::Keep, own1, 100),
        IdemOutcome::Miss
    );
    assert_eq!(mem.lookup(&key, &fp1, 500), IdemOutcome::Hit(body1.clone()));
    assert_eq!(mem.close_root(own1, 200), Ok(()));

    let root1_deadline = 200 + tamma_brain_core::store::DEFAULT_TERMINAL_TTL_MS;
    let t_reuse = root1_deadline - 100;
    assert_eq!(
        mem.head_start_for_seat(&root2, "tok2", t_reuse, own2),
        Ok(true)
    );
    assert_eq!(
        mem.store_at_for_seat(key, fp2, body2.clone(), PositionWrite::Keep, own2, t_reuse),
        IdemOutcome::Miss
    );
    assert_eq!(
        mem.lookup(&key, &fp2, t_reuse + 10),
        IdemOutcome::Hit(body2.clone())
    );

    // Purge root 1 right after its deadline while root 2's entry is still valid.
    let t_after_root1 = root1_deadline + 1;
    mem.purge_expired(t_after_root1);
    assert_eq!(mem.head(&root1), Ok(None));
    assert!(mem.head(&root2).expect("r2").is_some());
    assert_eq!(
        mem.lookup(&key, &fp2, t_after_root1),
        IdemOutcome::Hit(body2.clone()),
        "purging expired root1 must leave root2's live cached answer intact"
    );

    // Erasing the seat removes both roots and the cached entry.
    mem.erase_seat_runs("t-reuse", "s-reuse")
        .expect("erase mem");
    assert_eq!(mem.head(&root2), Ok(None));
    assert_eq!(mem.lookup(&key, &fp2, t_after_root1 + 1), IdemOutcome::Miss);

    // 2. RedisIdempotencyStore (MockRedis)
    let mock = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&mock.url(), &prefix);
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root1, "tok1", 100, own1),
        Ok(true)
    );
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            key,
            fp1,
            body1.clone(),
            PositionWrite::Keep,
            own1,
            100,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        stores.idempotency.lookup(&key, &fp1, 100),
        IdemOutcome::Hit(body1.clone())
    );
    // Request-id entry must NOT create a separate scope_owner key.
    let cid_owner_key = format!("{prefix}:scope_owner:{{{}}}", hex::encode(cid_scope));
    assert!(
        !mock.key_names().contains(&cid_owner_key),
        "request-id entry must not create a long-lived scope_owner key"
    );

    // Simulate 15-minute expiry of the cached request-id entry.
    let idem_key = format!("{prefix}:idem:{{{}}}:start:0", hex::encode(cid_scope));
    mock.expire_now(&idem_key);

    // Reusing the same request-id for root2 succeeds with no 503.
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root2, "tok2", 200, own2),
        Ok(true)
    );
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            key,
            fp2,
            body2.clone(),
            PositionWrite::Keep,
            own2,
            200,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        stores.idempotency.lookup(&key, &fp2, 200),
        IdemOutcome::Hit(body2.clone())
    );

    // Closing root1 leaves root2's cached answer intact and does not alter its TTL.
    assert_eq!(stores.idempotency.close_root(own1, 300), Ok(()));
    assert_eq!(
        stores.idempotency.lookup(&key, &fp2, 300),
        IdemOutcome::Hit(body2.clone())
    );

    // Erasing the seat removes both roots and the cached request-id entry.
    stores
        .idempotency
        .erase_seat_runs("t-reuse", "s-reuse")
        .expect("erase redis");
    assert_eq!(stores.idempotency.head(&root1), Ok(None));
    assert_eq!(stores.idempotency.head(&root2), Ok(None));
    assert_eq!(
        stores.idempotency.lookup(&key, &fp2, 400),
        IdemOutcome::Miss
    );
    assert!(
        mock.key_names().is_empty(),
        "seat erase must remove both roots and the cached request-id entry: {:?}",
        mock.key_names()
    );
}

#[test]
fn erase_seat_runs_with_501_scope_owners_survives_failures_at_every_stage() {
    use tamma_brain_core::store::RunOwner;

    let mock = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&mock.url(), &prefix);
    let root: [u8; 16] = rand::random();
    let own_root = RunOwner {
        tenant: "t-501",
        seat: "s-501",
        root_scope: root,
        is_root: true,
    };
    let own_child = RunOwner {
        tenant: "t-501",
        seat: "s-501",
        root_scope: root,
        is_root: false,
    };

    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root, "root-tok", 100, own_root),
        Ok(true)
    );
    for i in 0..501u32 {
        let mut child = [0u8; 16];
        child[..4].copy_from_slice(&i.to_be_bytes());
        child[4..].copy_from_slice(&root[4..]);
        child[15] ^= 0x55;
        assert_eq!(
            stores
                .idempotency
                .head_note_for_seat(&child, &format!("child-{i}"), 100, own_child),
            Ok(true)
        );
    }

    let owner_count = || {
        mock.key_names()
            .iter()
            .filter(|k| k.contains(":scope_owner:"))
            .count()
    };
    let head_count = || {
        mock.key_names()
            .iter()
            .filter(|k| k.contains(":head:"))
            .count()
    };
    assert_eq!(owner_count(), 501);
    assert_eq!(head_count(), 502);

    // Stage 1 failure: after SMEMBERS seat_runs, SMEMBERS seat_open, SMEMBERS root_keys,
    // initial NOSCRIPT + SCRIPT LOAD for erase_chunk, and the first Phase 1 chunk
    // (500 non-owner keys), fail on the second Phase 1 chunk (7th command).
    mock.fail_after_commands(7);
    assert!(stores
        .idempotency
        .erase_seat_runs("t-501", "s-501")
        .is_err());
    mock.set_failing(false);
    // 500 non-owner keys gone, 2 left; all 501 scope_owner keys still present.
    assert_eq!(head_count(), 2);
    assert_eq!(owner_count(), 501);

    // Stage 2 failure: retry finishes remaining Phase 1 non-owner chunk, then fails
    // before Phase 2 deletes any scope_owner keys (5th command).
    mock.fail_after_commands(5);
    assert!(stores
        .idempotency
        .erase_seat_runs("t-501", "s-501")
        .is_err());
    mock.set_failing(false);
    assert_eq!(head_count(), 0);
    assert_eq!(owner_count(), 501);

    // Stage 3 failure: retry runs Phase 2 (deletes 1 excess scope_owner key, leaving
    // 500 for erase_root), then fails on Phase 3 (erase_root, 5th command).
    mock.fail_after_commands(5);
    assert!(stores
        .idempotency
        .erase_seat_runs("t-501", "s-501")
        .is_err());
    mock.set_failing(false);
    assert_eq!(head_count(), 0);
    assert_eq!(owner_count(), 500);

    // Final retry completes and leaves nothing behind.
    stores
        .idempotency
        .erase_seat_runs("t-501", "s-501")
        .expect("final erase retry");
    assert!(
        mock.key_names().is_empty(),
        "all keys must be removed after final retry: {:?}",
        mock.key_names()
    );
}

#[test]
fn erase_seat_runs_with_501_non_owner_entries_and_no_owners_survives_stop_before_erase_root() {
    use tamma_brain_core::store::RunOwner;

    let mock = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&mock.url(), &prefix);
    // Fixed IDs so root1 always sorts before root2 in the BTreeSet.
    let root1 = [0u8; 16];
    let root2 = [0xffu8; 16];
    let own1 = RunOwner {
        tenant: "t-no-own",
        seat: "s-no-own",
        root_scope: root1,
        is_root: true,
    };
    let own2 = RunOwner {
        tenant: "t-no-own",
        seat: "s-no-own",
        root_scope: root2,
        is_root: true,
    };

    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root1, "root1-tok", 100, own1),
        Ok(true)
    );
    // Add 490 step entries on root1 itself (no child scope_owner keys) plus
    // 10 request-id entries that expire before erase (still counted in root_keys).
    // Total indexed members in root_keys: 1 head + 1 hwm + 490 idem + 10 expired idem = 502 > 500.
    let fp: [u8; 32] = rand::random();
    let body: Arc<[u8]> = Arc::from(&br#"{"ok":true}"#[..]);
    for seq in 1..=490u32 {
        assert_eq!(
            stores.idempotency.store_at_for_seat(
                IdemKey {
                    scope: root1,
                    step_seq: seq,
                    op: Op::NextStep,
                },
                fp,
                body.clone(),
                PositionWrite::Keep,
                own1,
                100,
            ),
            IdemOutcome::Miss
        );
    }
    for _ in 0..10 {
        let cid: [u8; 16] = rand::random();
        assert_eq!(
            stores.idempotency.store_at_for_seat(
                IdemKey {
                    scope: cid,
                    step_seq: 0,
                    op: Op::Start,
                },
                fp,
                body.clone(),
                PositionWrite::Keep,
                own1,
                100,
            ),
            IdemOutcome::Miss
        );
        let ik = format!("{prefix}:idem:{{{}}}:start:0", hex::encode(cid));
        mock.expire_now(&ik);
    }
    // Second open root of the same seat must also be erased cleanly on retry.
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root2, "root2-tok", 100, own2),
        Ok(true)
    );
    assert!(
        !mock.key_names().iter().any(|k| k.contains(":scope_owner:")),
        "test requires zero scope_owner keys"
    );

    // Stop right before `erase_root` on the first attempt.
    let erase_root_sha = stores.shared.erase_root_script_hash().to_string();
    let hits = mock.fail_matching(Some(&erase_root_sha));
    assert!(stores
        .idempotency
        .erase_seat_runs("t-no-own", "s-no-own")
        .is_err());
    mock.fail_matching(None);
    assert!(
        hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "erase_root must be reached after Phase 1 chunk"
    );

    // `root_keys` for root1 must still have 1..=500 members so retry does not 503.
    let rk1 = format!("{prefix}:root_keys:{}", hex::encode(root1));
    let rem_card: usize = stores
        .shared
        .pool()
        .with_conn(|c| redis::cmd("SCARD").arg(&rk1).query(c))
        .expect("scard rk1");
    assert!(
        (1..=500).contains(&rem_card),
        "root_keys must keep 1..=500 reserved members until erase_root runs, got {rem_card}"
    );

    // Retry succeeds and erases BOTH root1 and root2.
    stores
        .idempotency
        .erase_seat_runs("t-no-own", "s-no-own")
        .expect("retry erase must succeed");
    assert!(
        mock.key_names().is_empty(),
        "both roots must be fully erased on retry: {:?}",
        mock.key_names()
    );
}

#[test]
fn erase_seat_runs_chunking_boundaries_and_mixed_owners() {
    use tamma_brain_core::store::RunOwner;

    let fp: [u8; 32] = rand::random();
    let body: Arc<[u8]> = Arc::from(&br#"{"ok":true}"#[..]);

    // 1. >= 1001 non-owner entries (1,001 step entries + 1 head + 1 hwm = 1,003),
    //    0 owners: stop between Phase 1 chunks (second erase_chunk fails), then retry.
    {
        let mock = MockRedis::start().expect("mock");
        let prefix = unique_prefix();
        let stores = replica(&mock.url(), &prefix);
        let root = [0x11u8; 16];
        let own = RunOwner {
            tenant: "t-1001",
            seat: "s-1001",
            root_scope: root,
            is_root: true,
        };
        assert_eq!(
            stores
                .idempotency
                .head_start_for_seat(&root, "tok", 100, own),
            Ok(true)
        );
        for seq in 1..=1001u32 {
            assert_eq!(
                stores.idempotency.store_at_for_seat(
                    IdemKey {
                        scope: root,
                        step_seq: seq,
                        op: Op::NextStep,
                    },
                    fp,
                    body.clone(),
                    PositionWrite::Keep,
                    own,
                    100,
                ),
                IdemOutcome::Miss
            );
        }
        // SMEMBERS seat_runs, SMEMBERS seat_open, SMEMBERS root_keys, NOSCRIPT,
        // SCRIPT LOAD, EVALSHA erase_chunk #1 (500 members) -> fail on 7th command
        // (EVALSHA erase_chunk #2).
        mock.fail_after_commands(7);
        assert!(stores
            .idempotency
            .erase_seat_runs("t-1001", "s-1001")
            .is_err());
        mock.set_failing(false);
        let rk = format!("{prefix}:root_keys:{}", hex::encode(root));
        let rem: usize = stores
            .shared
            .pool()
            .with_conn(|c| redis::cmd("SCARD").arg(&rk).query(c))
            .expect("scard");
        assert_eq!(rem, 503, "500 members deleted in chunk 1, 503 remaining");
        // Now stop right before `erase_root` so the second Phase 1 chunk runs
        // (leaving 1..=500 reserved members in root_keys, never 0).
        let erase_root_sha = stores.shared.erase_root_script_hash().to_string();
        let hits = mock.fail_matching(Some(&erase_root_sha));
        assert!(stores
            .idempotency
            .erase_seat_runs("t-1001", "s-1001")
            .is_err());
        mock.fail_matching(None);
        assert!(
            hits.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "erase_root must be reached after second Phase 1 chunk"
        );
        let rem_before_root: usize = stores
            .shared
            .pool()
            .with_conn(|c| redis::cmd("SCARD").arg(&rk).query(c))
            .expect("scard before erase_root");
        assert!(
            (1..=500).contains(&rem_before_root),
            "root_keys must keep 1..=500 reserved members before erase_root, got {rem_before_root}"
        );
        stores
            .idempotency
            .erase_seat_runs("t-1001", "s-1001")
            .expect("retry after stop before erase_root");
        assert!(mock.key_names().is_empty());
    }

    // 2. Exactly 500 entries (498 step entries + 1 head + 1 hwm = 500), 0 owners.
    {
        let mock = MockRedis::start().expect("mock");
        let prefix = unique_prefix();
        let stores = replica(&mock.url(), &prefix);
        let root = [0x22u8; 16];
        let own = RunOwner {
            tenant: "t-500",
            seat: "s-500",
            root_scope: root,
            is_root: true,
        };
        assert_eq!(
            stores
                .idempotency
                .head_start_for_seat(&root, "tok", 100, own),
            Ok(true)
        );
        for seq in 1..=498u32 {
            assert_eq!(
                stores.idempotency.store_at_for_seat(
                    IdemKey {
                        scope: root,
                        step_seq: seq,
                        op: Op::NextStep,
                    },
                    fp,
                    body.clone(),
                    PositionWrite::Keep,
                    own,
                    100,
                ),
                IdemOutcome::Miss
            );
        }
        let rk = format!("{prefix}:root_keys:{}", hex::encode(root));
        let card: usize = stores
            .shared
            .pool()
            .with_conn(|c| redis::cmd("SCARD").arg(&rk).query(c))
            .expect("scard");
        assert_eq!(card, 500);
        stores
            .idempotency
            .erase_seat_runs("t-500", "s-500")
            .expect("erase exactly 500");
        assert!(mock.key_names().is_empty());
    }

    // 3. Mixed owners + non-owners (501 non-owner entries + 2 child scope_owner
    //    keys): stop right after Phase 1 (before erase_root), then retry.
    {
        let mock = MockRedis::start().expect("mock");
        let prefix = unique_prefix();
        let stores = replica(&mock.url(), &prefix);
        let root = [0x33u8; 16];
        let own_root = RunOwner {
            tenant: "t-mix",
            seat: "s-mix",
            root_scope: root,
            is_root: true,
        };
        let own_child = RunOwner {
            tenant: "t-mix",
            seat: "s-mix",
            root_scope: root,
            is_root: false,
        };
        assert_eq!(
            stores
                .idempotency
                .head_start_for_seat(&root, "tok", 100, own_root),
            Ok(true)
        );
        for seq in 1..=499u32 {
            assert_eq!(
                stores.idempotency.store_at_for_seat(
                    IdemKey {
                        scope: root,
                        step_seq: seq,
                        op: Op::NextStep,
                    },
                    fp,
                    body.clone(),
                    PositionWrite::Keep,
                    own_root,
                    100,
                ),
                IdemOutcome::Miss
            );
        }
        for i in 1..=2u8 {
            let child = [0x40 + i; 16];
            assert_eq!(
                stores.idempotency.head_note_for_seat(
                    &child,
                    &format!("child-{i}"),
                    100,
                    own_child,
                ),
                Ok(true)
            );
        }
        let erase_root_sha = stores.shared.erase_root_script_hash().to_string();
        let hits = mock.fail_matching(Some(&erase_root_sha));
        assert!(stores
            .idempotency
            .erase_seat_runs("t-mix", "s-mix")
            .is_err());
        mock.fail_matching(None);
        assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let rk = format!("{prefix}:root_keys:{}", hex::encode(root));
        let rem: usize = stores
            .shared
            .pool()
            .with_conn(|c| redis::cmd("SCARD").arg(&rk).query(c))
            .expect("scard");
        assert_eq!(
            rem, 2,
            "2 scope_owner keys remain in root_keys after Phase 1"
        );
        stores
            .idempotency
            .erase_seat_runs("t-mix", "s-mix")
            .expect("retry mixed owners");
        assert!(mock.key_names().is_empty());
    }
}

#[test]
fn terminal_claim_wrong_type_cancel_meta_refused_before_any_write() {
    use tamma_brain_core::store::RunOwner;

    let mock = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&mock.url(), &prefix);
    let root: [u8; 16] = rand::random();
    let own = RunOwner {
        tenant: "t-wt-cm",
        seat: "s-wt-cm",
        root_scope: root,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root, "tok0", 100, own),
        Ok(true)
    );
    let pos = tamma_brain_core::store::RunPosition {
        answered: 1,
        step_seq: 2,
        prev_receipt_hash: rand::random(),
        total_steps: 1,
        run_started_ms: 100,
        bookmark: tamma_brain_core::store::bookmark_tag("bm-1"),
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            IdemKey {
                scope: root,
                step_seq: 1,
                op: Op::NextStep,
            },
            rand::random(),
            Arc::from(&br#"{"step":1}"#[..]),
            PositionWrite::Set(&pos),
            own,
            100,
        ),
        IdemOutcome::Miss
    );

    // Corrupt cancel_meta with a wrong Redis type (SET instead of STRING).
    let cm_key = format!("{prefix}:cancel_meta:{{{}}}", hex::encode(root));
    stores
        .shared
        .pool()
        .with_conn(|c| redis::cmd("SADD").arg(&cm_key).arg("bad").query::<i64>(c))
        .expect("sadd wrong type");

    let err = stores.idempotency.claim_terminal_with_cancel_meta(
        &root,
        Arc::from(&br#"{"ended":true}"#[..]),
        Some(Arc::from(&br#"{"outcome":"cancelled"}"#[..])),
        own,
        200,
    );
    assert!(err.is_err(), "wrong-type cancel_meta must fail");
    // Nothing written: term is still absent, pos is still intact, root_keys stays persistent.
    assert_eq!(stores.idempotency.terminal(&root), Ok(None));
    assert_eq!(
        stores
            .idempotency
            .run_mark(&root, 200)
            .expect("mark")
            .position,
        Some(pos)
    );
    let rk = format!("{prefix}:root_keys:{}", hex::encode(root));
    assert!(
        mock.pttl(&rk).is_none(),
        "root_keys must remain open/persistent when terminal_claim fails"
    );
}

#[test]
fn idem_classify_explicit_tag_preserves_arbitrary_bytes_and_legacy_untagged() {
    use tamma_brain_core::store::RunOwner;

    let mock = MockRedis::start().expect("mock");
    let prefix = unique_prefix();
    let stores = replica(&mock.url(), &prefix);
    let root: [u8; 16] = rand::random();
    let own = RunOwner {
        tenant: "t-tag",
        seat: "s-tag",
        root_scope: root,
        is_root: true,
    };
    assert_eq!(
        stores
            .idempotency
            .head_start_for_seat(&root, "tok0", 100, own),
        Ok(true)
    );

    // Body that starts with 32 lowercase hex characters followed by `{`.
    let tricky: Arc<[u8]> = Arc::from(&b"0123456789abcdef0123456789abcdef{\"arbitrary\":true}"[..]);
    let fp: [u8; 32] = rand::random();

    // 1. Step-advancing key (step_seq == 1): never tagged, returned unchanged.
    let step_key = IdemKey {
        scope: root,
        step_seq: 1,
        op: Op::NextStep,
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            step_key,
            fp,
            tricky.clone(),
            PositionWrite::Keep,
            own,
            100,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        stores.idempotency.lookup(&step_key, &fp, 100),
        IdemOutcome::Hit(tricky.clone())
    );

    // 2. Legacy untagged request-id key (written without seat owner): returned unchanged.
    let legacy_key = IdemKey {
        scope: rand::random(),
        step_seq: 0,
        op: Op::Start,
    };
    assert_eq!(
        stores
            .idempotency
            .store_at(legacy_key, fp, tricky.clone(), PositionWrite::Keep, 100),
        IdemOutcome::Miss
    );
    assert_eq!(
        stores.idempotency.lookup(&legacy_key, &fp, 100),
        IdemOutcome::Hit(tricky.clone())
    );

    // 3. Tagged seat-indexed request-id key (step_seq == 0): decoded via explicit tag,
    //    body starting with 32 hex + `{` is still returned unchanged.
    let tagged_key = IdemKey {
        scope: rand::random(),
        step_seq: 0,
        op: Op::Start,
    };
    assert_eq!(
        stores.idempotency.store_at_for_seat(
            tagged_key,
            fp,
            tricky.clone(),
            PositionWrite::Keep,
            own,
            100,
        ),
        IdemOutcome::Miss
    );
    assert_eq!(
        stores.idempotency.lookup(&tagged_key, &fp, 100),
        IdemOutcome::Hit(tricky)
    );
}
