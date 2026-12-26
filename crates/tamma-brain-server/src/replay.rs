//! `tamma-brain-server erase-seats`: repeat, after a backup restore, every
//! seat erasure made since the backup was taken (`docs/BACKUPS.md`).
//!
//! Input (stdin) is the seat-erasure log as `wrangler kv key list` prints it:
//! a JSON array of `{"name": "erase/<ms>/<tenant_id>/<seat_id>", ...}` (see
//! `tamma_brain_protocol::erasure_log`). Each entry at or after the backup
//! time, less [`REPLAY_MARGIN_MS`], is erased again through the gateway's own
//! device registry, the same call `POST /v1/seats/erase` makes. Erasing is
//! idempotent, so the replay can be run again after any failure.
//!
//! A `github-disconnect/<ms>/<tenant_id>/<seat_id>` entry repeats a GitHub
//! disconnect: only the seat's GitHub state goes.
//!
//! It runs before the gateway takes traffic, against the restored Redis
//! (`TAMMA_BRAIN_REDIS_URL`). It prints counts only, never ids.

use std::collections::HashSet;

use tamma_brain_core::{auth::DeviceRegistry, auth::SEAT_ERASE_GRACE_MS};
use tamma_brain_protocol::erasure_log::{self, Entry, Kind};

/// Entries this much older than the backup time are replayed too, to absorb
/// clock skew between the Worker that logged the erase and the host that took
/// the backup. It is shorter than [`SEAT_ERASE_GRACE_MS`]: a seat erased this
/// recently before the backup could not have enrolled a device since, so
/// erasing it again removes nothing the backup legitimately holds.
pub const REPLAY_MARGIN_MS: u64 = 60 * 60 * 1000;

const _: () = assert!(REPLAY_MARGIN_MS < SEAT_ERASE_GRACE_MS);

/// A backup must be younger than the log's retention less this, or erasures
/// made just after it may already have expired from the log. It is larger
/// than [`REPLAY_MARGIN_MS`]: the oldest entry the replay reads (written
/// `REPLAY_MARGIN_MS` before the backup) must still be in the log, with an
/// hour to spare for listing and running the replay.
pub const COVERAGE_MARGIN_MS: u64 = 2 * 60 * 60 * 1000;

const _: () = assert!(COVERAGE_MARGIN_MS >= REPLAY_MARGIN_MS + 60 * 60 * 1000);

/// Refuse a backup the log no longer covers, or one from the future.
pub fn check_coverage(backup_taken_at_ms: u64, now_ms: u64) -> Result<(), String> {
    if backup_taken_at_ms > now_ms {
        return Err("the backup time is in the future".into());
    }
    let retention_ms = erasure_log::RETENTION_S * 1000;
    if now_ms - backup_taken_at_ms + COVERAGE_MARGIN_MS > retention_ms {
        return Err(format!(
            "the backup is older than the erasure log keeps ({} days, less {} min); \
             restore a newer backup",
            erasure_log::RETENTION_S / 86_400,
            COVERAGE_MARGIN_MS / 60_000
        ));
    }
    Ok(())
}

/// Parse the key list and pick the seats to erase again: one entry per seat
/// and kind, for every erasure at or after `backup_taken_at_ms -
/// REPLAY_MARGIN_MS`, oldest first. Of a seat's disconnects the last counts:
/// a connection made between two of them was disconnected too. Any key that is not a well-formed log entry is an error:
/// the log has exactly one writer, so a stray key means the wrong input.
pub fn select(kv_list_json: &str, backup_taken_at_ms: u64) -> Result<Selection, String> {
    #[derive(serde::Deserialize)]
    struct Key {
        name: String,
    }
    let keys: Vec<Key> = serde_json::from_str(kv_list_json)
        .map_err(|e| format!("input is not a `wrangler kv key list` JSON array: {e}"))?;
    let mut entries = Vec::with_capacity(keys.len());
    for (i, k) in keys.iter().enumerate() {
        let e = erasure_log::parse_key(&k.name)
            .ok_or_else(|| format!("key #{i} is not an erasure-log entry"))?;
        entries.push(e);
    }
    let since = backup_taken_at_ms.saturating_sub(REPLAY_MARGIN_MS);
    entries.sort_by_key(|e| e.erased_at_ms);
    let mut seen = HashSet::new();
    let mut once = |e: &&Entry| seen.insert((e.kind, e.tenant_id.clone(), e.seat_id.clone()));
    let recent = || entries.iter().filter(|e| e.erased_at_ms >= since);
    let mut selected: Vec<Entry> = recent()
        .filter(|e| e.kind != Kind::GitHubDisconnect)
        .filter(&mut once)
        .cloned()
        .collect();
    selected.extend(
        recent()
            .rev()
            .filter(|e| e.kind == Kind::GitHubDisconnect)
            .filter(&mut once)
            .cloned(),
    );
    selected.sort_by_key(|e| e.erased_at_ms);
    Ok(Selection {
        logged: entries.len(),
        selected,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// Entries in the log.
    pub logged: usize,
    /// Seats to erase again, oldest erasure first.
    pub selected: Vec<Entry>,
}

/// Counts of a replay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct Report {
    pub logged: usize,
    pub selected: usize,
    pub erased: usize,
    pub failed: usize,
    pub devices_removed: usize,
    /// GitHub disconnects repeated.
    pub disconnected: usize,
}

/// Erase every selected seat again: its devices and, when given, its GitHub
/// App state (queue, bindings, installation link) and its tenant's cell pins
/// in both pools. A failure does not stop
/// the others; the report counts it, and the caller must run the replay
/// again.
pub fn replay(
    devices: &dyn DeviceRegistry,
    github: Option<&dyn tamma_brain_core::github::GitHubStore>,
    pins: Option<&dyn tamma_brain_core::cells::TenantCellStore>,
    idempotency: Option<&dyn tamma_brain_core::store::IdempotencyStore>,
    sel: &Selection,
    now_ms: u64,
) -> Report {
    let mut r = Report {
        logged: sel.logged,
        selected: sel.selected.len(),
        ..Report::default()
    };
    for e in &sel.selected {
        let gh_ok = match (
            github,
            tamma_brain_core::github::SeatRef::new(&e.tenant_id, &e.seat_id),
        ) {
            // GitHub connected again after the disconnect stays connected.
            (Some(g), Ok(seat)) if e.kind == Kind::GitHubDisconnect => {
                g.erase_seat_until(&seat, e.erased_at_ms).is_ok()
            }
            (Some(g), Ok(seat)) => g.erase_seat(&seat).is_ok(),
            _ => true,
        };
        if e.kind == Kind::GitHubDisconnect {
            if gh_ok {
                r.disconnected += 1;
            } else {
                r.failed += 1;
            }
            continue;
        }
        let pins_ok = pins.map_or(true, |p| {
            [
                tamma_brain_protocol::CellPool::Desktop,
                tamma_brain_protocol::CellPool::Saas,
            ]
            .into_iter()
            .all(|pool| p.forget(pool, &e.tenant_id).is_ok())
        });
        let runs_ok = idempotency.map_or(true, |i| {
            i.erase_seat_runs(&e.tenant_id, &e.seat_id).is_ok()
        });
        if !gh_ok || !pins_ok || !runs_ok {
            r.failed += 1;
            continue;
        }
        match devices.erase_seat(&e.tenant_id, &e.seat_id, now_ms) {
            Ok(n) => {
                r.erased += 1;
                r.devices_removed += n;
            }
            Err(_) => r.failed += 1,
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use tamma_brain_core::auth::InMemoryDeviceRegistry;

    const DAY_MS: u64 = 86_400_000;
    const T0: u64 = 1_800_000_000_000;

    fn list(keys: &[String]) -> String {
        serde_json::to_string(
            &keys
                .iter()
                .map(|k| serde_json::json!({"name": k, "expiration": 1}))
                .collect::<Vec<_>>(),
        )
        .expect("json")
    }

    fn k(ms: u64, t: &str, s: &str) -> String {
        erasure_log::key(ms, t, s).expect("key")
    }

    fn ids(sel: &Selection) -> Vec<(&str, &str)> {
        sel.selected
            .iter()
            .map(|e| (e.tenant_id.as_str(), e.seat_id.as_str()))
            .collect()
    }

    #[test]
    fn replays_erasures_since_the_backup_once_each_oldest_first() {
        let input = list(&[
            k(T0 + 5_000, "t", "late"),
            k(T0 - 2 * REPLAY_MARGIN_MS, "t", "before"),
            k(T0 + 1_000, "t", "after"),
            k(T0 - REPLAY_MARGIN_MS / 2, "t", "skew"),
            k(T0 + 9_000, "t", "after"),
        ]);
        let sel = select(&input, T0).expect("select");
        assert_eq!(sel.logged, 5);
        assert_eq!(
            ids(&sel),
            vec![("t", "skew"), ("t", "after"), ("t", "late")]
        );
        assert_eq!(select("[]", T0).expect("empty").selected, vec![]);
    }

    #[test]
    fn stray_keys_and_bad_input_are_refused() {
        for bad in [
            "",
            "{}",
            r#"[{"key":"x"}]"#,
            r#"[{"name":"erase/1/t/s"}]"#,
            r#"[{"name":"other"}]"#,
        ] {
            assert!(select(bad, T0).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_log_must_still_cover_the_backup() {
        let retention = erasure_log::RETENTION_S * 1000;
        assert!(check_coverage(T0, T0).is_ok());
        assert!(check_coverage(T0, T0 + 29 * DAY_MS).is_ok());
        assert!(check_coverage(T0, T0 + retention - COVERAGE_MARGIN_MS).is_ok());
        assert!(check_coverage(T0, T0 + retention - COVERAGE_MARGIN_MS + 1).is_err());
        assert!(check_coverage(T0, T0 + 31 * DAY_MS).is_err());
        assert!(check_coverage(T0 + 1, T0).is_err());
    }

    #[test]
    fn at_the_coverage_boundary_every_replayed_entry_is_still_in_the_log() {
        let retention = erasure_log::RETENTION_S * 1000;
        // The latest moment a replay of a backup taken at T0 is allowed.
        let last = T0 + retention - COVERAGE_MARGIN_MS;
        assert!(check_coverage(T0, last).is_ok());
        // The oldest entry it reads was written at T0 - REPLAY_MARGIN_MS and
        // expires `retention` later: still there, with time to spare.
        let oldest_expires = T0 - REPLAY_MARGIN_MS + retention;
        assert!(
            oldest_expires > last,
            "an entry the replay needs has expired"
        );
        assert!(oldest_expires - last >= 60 * 60 * 1000);
    }

    #[test]
    fn replay_erases_restored_devices_and_leaves_others() {
        let reg = InMemoryDeviceRegistry::new(8);
        let key = SigningKey::from_bytes(&[7; 32]).verifying_key();
        // The restore brought back a seat erased after the backup, and holds
        // a seat erased long before it that has since enrolled again.
        reg.register("t", "erased", "d1", key, false).expect("reg");
        reg.register("t", "erased", "d2", key, false).expect("reg");
        reg.register("t", "old", "d1", key, false).expect("reg");
        let sel = select(
            &list(&[k(T0 + 1, "t", "erased"), k(T0 - 10 * DAY_MS, "t", "old")]),
            T0,
        )
        .expect("select");
        let r = replay(&reg, None, None, None, &sel, T0 + DAY_MS);
        assert_eq!(
            r,
            Report {
                logged: 2,
                selected: 1,
                erased: 1,
                failed: 0,
                devices_removed: 2,
                disconnected: 0,
            }
        );
        assert!(reg.get("t", "erased", "d1").is_none());
        assert!(reg.get("t", "old", "d1").is_some());
        // Idempotent: a second run removes nothing more and still succeeds.
        let again = replay(&reg, None, None, None, &sel, T0 + DAY_MS);
        assert_eq!((again.erased, again.devices_removed), (1, 0));
        // And the erased seat cannot enrol during the grace period.
        assert!(reg.register("t", "erased", "d3", key, false).is_err());

        // With the GitHub store, the seat's GitHub state goes too.
        let gh = tamma_brain_core::github::InMemoryGitHubStore::default();
        let seat = tamma_brain_core::github::SeatRef::new(
            &sel.selected[0].tenant_id,
            &sel.selected[0].seat_id,
        )
        .expect("seat");
        use tamma_brain_core::github::GitHubStore;
        gh.bind_repo(1, 2, &seat, T0).expect("bind");
        gh.push(&seat, "x", T0).expect("push");
        let r = replay(&reg, Some(&gh), None, None, &sel, T0 + DAY_MS);
        assert_eq!(r.failed, 0);
        assert!(gh.repo_seats(1, 2, T0).expect("seats").is_empty());
        assert!(gh.read(&seat, 0, 10, T0).expect("read").events.is_empty());

        // A disconnect takes the GitHub state alone.
        gh.bind_repo(1, 2, &seat, T0).expect("bind");
        reg.register("t", "stays", "d1", key, false).expect("reg");
        let stays = tamma_brain_core::github::SeatRef::new("t", "stays").expect("seat");
        gh.bind_repo(1, 2, &stays, T0).expect("bind");
        let off = erasure_log::entry_key(Kind::GitHubDisconnect, T0 + 1, "t", "stays");
        let only = select(&list(&[off.expect("key")]), T0).expect("select");
        let r = replay(&reg, Some(&gh), None, None, &only, T0 + DAY_MS);
        assert_eq!((r.disconnected, r.erased, r.failed), (1, 0, 0));
        assert_eq!(gh.repo_seats(1, 2, T0).expect("seats"), vec![seat.clone()]);
        assert!(reg.get("t", "stays", "d1").is_some());

        // Connected again after the last disconnect, before the backup: stays.
        let off = |ms| erasure_log::entry_key(Kind::GitHubDisconnect, ms, "t", "stays");
        let twice = [off(T0 - 90).expect("key"), off(T0 - 50).expect("key")];
        let last = select(&list(&twice), T0).expect("select");
        for (linked_at_ms, connected) in [(T0 - 10, true), (T0 - 70, false)] {
            let link = tamma_brain_core::github::InstallationLink {
                seat: stays.clone(),
                github_user_id: 1,
                linked_at_ms,
                repo_ids: vec![2],
                own_account: false,
            };
            gh.link_installation(1, &link).expect("link");
            gh.bind_repo(1, 2, &stays, T0).expect("bind");
            let r = replay(&reg, Some(&gh), None, None, &last, T0 + DAY_MS);
            assert_eq!((r.selected, r.disconnected, r.failed), (1, 1, 0));
            assert_eq!(gh.is_linked(1, "t").expect("linked"), connected);
            let bound = gh.repo_seats(1, 2, T0).expect("seats");
            assert_eq!(bound.contains(&stays), connected);
        }

        // With the pin store, the tenant's cell pins go too.
        use tamma_brain_core::cells::{InMemoryTenantCellStore, TenantCellStore};
        use tamma_brain_protocol::CellPool;
        let pins = InMemoryTenantCellStore::new();
        let tenant = sel.selected[0].tenant_id.as_str();
        for pool in [CellPool::Desktop, CellPool::Saas] {
            pins.compare_and_set(pool, tenant, None, "cell-1")
                .expect("pin");
        }
        let r = replay(&reg, None, Some(&pins), None, &sel, T0 + DAY_MS);
        assert_eq!(r.failed, 0);
        for pool in [CellPool::Desktop, CellPool::Saas] {
            assert_eq!(pins.get(pool, tenant), None);
            assert_eq!(pins.tenant_count(pool, "cell-1"), 0);
        }
    }
}
