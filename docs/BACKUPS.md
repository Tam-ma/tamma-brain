# Backups and restore

The Hetzner host keeps three stateful stores. They are backed up off the box
every night.

| Store | What it holds | Backup object |
|---|---|---|
| `elsa-desktop-db` (PostgreSQL 16) | Desktop-pool Elsa cell: workflow definitions, instances, bookmarks | `elsa-desktop.pgdump.gz.age` |
| `elsa-saas-db` (PostgreSQL 16) | SaaS-pool Elsa cell | `elsa-saas.pgdump.gz.age` |
| `redis` (7.4) | Gateway state: devices, seats, revocations, run state | `redis.rdb.gz.age` |

Each night's set also has `manifest.json`: plain JSON with `taken_at_ms` (the
Unix time in milliseconds just before the first dump started) and each object's
size and SHA-256. It holds no personal data. A restore uses `taken_at_ms` to
replay seat erasures made after the backup (step 5 of "Restoring production").

## How it works

- **`.github/workflows/backup.yml`** runs nightly at 02:30 UTC, and can also be
  run by hand. Over SSH it does three things:
  - Runs `pg_dump -Fc` in each cell's database container.
  - Runs Redis `BGSAVE`, waits for it, then copies `dump.rdb`.
  - Gzips each dump and encrypts it with [age](https://age-encryption.org) to the
    public key `age1jkek6e7ud4kg6xw26lz778ph464ca935r3h6fxvuh5jg58wmwfusqzzp6r`.
    This happens **on the server**: the nightly job never moves plaintext off
    the host, and the server never holds the private key. (The weekly restore
    test, below, does decrypt backups, on a GitHub-hosted runner.)

  The runner then copies the encrypted files and checks each one's size and
  SHA-256 against the server's. It uploads them to R2 and reads each one back
  to compare. Last, it uploads `manifest.json`. Any mismatch, a missing store, or a
  file that is too small fails the run. So does a start time from the server that,
  once the dumps are done, is more than 10 minutes ahead of the runner's clock or
  more than 60 minutes behind it.
- **Where:** R2 bucket `tamma-backups` on the Tamma Cloudflare account, EU
  jurisdiction, at `brain/<name>/<object>`. A bucket lifecycle rule deletes
  objects after **30 days**.
- **Names:** each successful run ends with the name of its set, in the log and in the summary.
  Both forms start with the UTC time the dumps started.
  - `<YYYY-MM-DD>-nightly`: the nightly run.
  - `<YYYY-MM-DDTHHMMZ>-<run id>-<attempt>`, for example `2026-12-29T0230Z-52435394053-1`:
    every other run (by hand, after a merge that changes the workflow, or a re-run of a
    nightly run). No two runs share such a name.
  - `<YYYY-MM-DD>`: a set from before these names.

  Before the upload, a run asks Cloudflare for the list of its name and goes on only
  if that is clearly empty. It asks up to three times when there is no answer. If it
  fails there, start a new one by hand; if access was refused (HTTP 401 or 403 in the
  log), repair that first.

- **The change to these names.** A run from before it writes to the plain date of the day
  it runs. So merge it between 00:00 and 02:00 UTC, as early as possible, not before
  31 December 2026, with no backup running or waiting. Check right before that no backup
  has run since midnight, so that no set with that day's plain date exists. If one has,
  wait for the next night. Then every plain-date set is from an earlier day, and no older
  run can reach it. Nobody starts or repeats a backup from the check until the merge's own
  backup is done. Check again right after the merge: only that one may show. The pull
  request has the command. It reads the runs, not the bucket.

  **Never repeat a run from before the merge.** Start a new one. If the backup after the
  merge fails, delete and rename nothing.
- **`.github/workflows/backup-watch.yml`** opens an issue when the nightly backup failed,
  when none has succeeded 4 hours after it was due, or when it can't read the result. One that is still running then is
  late, not missing, if the night before was good. Only the nightly run itself counts: a
  backup by hand, after a merge or by a re-run is looked at by whoever starts it. A night
  that was missed while the watch did not run either, and was followed by a good one, is
  not reported.
- **Keys:** a backup opens with either of two age private keys:
  - the nightly key, GitHub secret `BACKUP_AGE_PRIVATE_KEY` (tamma-brain,
    environment `production`), which the restore test uses;
  - the recovery key, which its owner keeps outside GitHub. Its public half is the
    variable `BACKUP_RECOVERY_RECIPIENT` of the same environment. While that is
    empty, backups are made for the nightly key only.

  Backups made before the recovery key was added open with the nightly key only,
  so never delete or replace that secret while such a backup is kept. Never put a
  private key on the server. The nightly run checks that each file has as many keys
  as there should be.
- **`.github/workflows/backup-restore-test.yml`** runs weekly (Sunday 04:00 UTC),
  and can also be run by hand with the name of any set as `date`. Without one it
  takes the newest nightly set of the last 4 days, or the newest plain date if there
  is none. It never takes a set without a manifest, and it fails if a manifest can't
  be read, isn't whole or has a field twice. It downloads the set, decrypts it, and restores it into throwaway Postgres
  and Redis containers on the runner, with no network route out. It then checks that:
  - the Elsa tables exist;
  - Redis loaded the RDB;
  - an erased seat stays erased: it seeds two synthetic seats into the restored
    Redis, feeds `tamma-brain-server erase-seats` (built from this repo) a
    synthetic erasure log, with one erasure after the backup's `taken_at_ms` and
    one well before it, and checks that only the first seat is erased, and that a
    second run changes nothing;
  - the real erasure log exists and can be listed. It only counts the entries.

  The backups are **decrypted on that GitHub-hosted runner**, with the private
  key from the `production` environment, and restored into throwaway containers
  with no network route out. Plaintext exists only on that runner, for the run,
  and is deleted at the end. The test never contacts production stores and never
  writes to the erasure log. It uses a synthetic log, not the real one, so the
  check does not depend on whether anyone deleted an account recently. The real
  log's ids pass through the runner only to be counted; they are never stored,
  printed or replayed there. It also checks that `pg_restore --clean` works
  over a populated database, and that Redis keeps the same keys after an AOF-on
  restart.
- **Size limit:** each backup is one R2 upload, so it is limited to about 300 MB.
  If a dump grows near that, switch to multipart uploads (`rclone` or the S3 API).

## Backups of a cell move

Before a move, wait until a backup run is green and its named set is shown: neither a
deploy nor a move waits for the upload.

A whole-pool cell move writes a checked dump of the pool's database to
`/opt/tamma-brain/upgrade-state/elsa-<pool>-<move id>.pgdump.gz` on the server and
keeps it. While the move is unfinished it needs that file as it is. After the move,
run **`.github/workflows/move-backups.yml`** by hand on `main`:

- `list` shows names, sizes, dates, owner and mode and changes nothing.
- `encrypt` writes `<name>.age` beside each dump, for the nightly backup's public
  key and, once it is set, the recovery key (variable `BACKUP_RECOVERY_RECIPIENT` of
  the environment `production`). It never replaces a copy by one with fewer keys. It then proves each copy: decrypted on the runner, the same
  SHA-256 as the original, and restored into a throwaway database without a
  network. The originals stay.
- `encrypt_and_remove` does the same and then removes the originals, after hashing
  both files on the server once more. It needs the recovery key, and the variable
  `BACKUP_RECOVERY_PROVEN` with the same public key: set it once the key's owner has
  opened a test file with the private half.
- `expire` removes encrypted copies of dumps older than 14 days. It runs only when
  started by hand.

Moves never remove a finished move's dump. They need free space for a new one, so
remove checked originals this way before the disk gets short.

No original is removed before every copy of that run has passed. Encrypting and
removing each take the lock that deploys, nightly backups and moves use, and both
stop while a move is unfinished. The private key is never on the server.

## Restoring production

Pick the backup first, by its name (see "Names"). A restore brings back data **up
to 30 days old**, so see "After a restore" below. **Do not let the gateway take traffic
until step 5 (replay seat erasures) has succeeded.** The privacy policy promises that every
account deletion made since the backup is repeated before the service is used
again.

1. **Download, check and decrypt** on a trusted machine (not the server), in a new
   empty folder outside any repository. Use the recovery key from its owner, never
   a copy on disk that outlives this. All three files must be OK and open before you
   stop anything in step 2.

   First the manifest. The first line of `set.txt` is the backup time for step 5. The
   others are the hashes of the three files as they are in the bucket. If `set.txt` is
   empty, the manifest did not arrive or isn't good: download it again, and if that
   doesn't help, take another backup.
   ```sh
   wrangler r2 object get "tamma-backups/brain/<name>/manifest.json" --file manifest.json --jurisdiction eu --remote
   python3 -I <tamma-brain checkout>/deploy/hetzner/strict-json.py manifest manifest.json > set.txt
   head -n 1 set.txt
   ```
   Check the backup's age now, before any writer is stopped: step 5 refuses a backup
   older than 30 days less 2 hours, so leave enough time to get there.

   Then the files, checked before anything is decrypted:
   ```sh
   for o in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do
     wrangler r2 object get "tamma-backups/brain/<name>/$o.gz.age" --file "$o.gz.age" --jurisdiction eu --remote
   done
   tail -n +2 set.txt | shasum -a 256 -c   # all three must be OK
   ```
   Then decrypt them:
   ```sh
   for o in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do
     age -d -i <key-file> "$o.gz.age" | gunzip > "$o"
   done
   ```

   **A backup made for the nightly key only** (see "Keys") doesn't open with the recovery
   key. The nightly key is a secret of the environment `production`, so only a job on
   `main` in that environment can read it.

   First look at the variable `BACKUP_RECOVERY_RECIPIENT`. If it is empty, ask the owner of
   the recovery key for its public half (`age-keygen -y <key-file>` prints it), compare it
   with them over a second channel, and set the variable.

   Then add a job that encrypts the three files again for the recovery key. It
   starts like the restore test (checkout, Node 22, `age`) and has
   `CLOUDFLARE_API_TOKEN`, `CLOUDFLARE_ACCOUNT_ID` and `BACKUP_AGE_PRIVATE_KEY` from the
   secrets, `RECOVERY` from the variable `BACKUP_RECOVERY_RECIPIENT` and `SET`, the name
   of the backup. It stops before any download if `RECOVERY` is not a public key. It
   checks the originals against the manifest first, and prints the hashes of its own copies, which are other files. It never prints the key and writes
   no decrypted file:
   ```sh
   set -euo pipefail
   [[ "$RECOVERY" =~ ^age1[a-z0-9]{58}$ ]] || { echo "::error::set BACKUP_RECOVERY_RECIPIENT first"; exit 1; }
   object() { npx --yes wrangler@4.169.1 r2 object "$@" --jurisdiction eu --remote </dev/null >/dev/null; }
   files="elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age"
   mkdir old new
   for f in manifest.json $files; do object get "tamma-backups/brain/$SET/$f" --file "old/$f"; done
   python3 -I deploy/hetzner/strict-json.py manifest old/manifest.json > set.txt
   (cd old && tail -n +2 ../set.txt | shasum -a 256 -c)
   for f in $files; do
     age -d -i <(printf '%s\n' "$BACKUP_AGE_PRIVATE_KEY") "old/$f" | age -r "$RECOVERY" -o "new/$f"
     object put "tamma-backups/recovery/$SET/$f" --file "new/$f"
   done
   (cd new && shasum -a 256 $files)
   ```
   Do the steps above with these changes: the manifest still comes from `brain/<name>/`,
   and the time in `set.txt` stays the backup time for step 5. The three files come from
   `recovery/<name>/`. Check them against the three lines at the end of the job's log, not
   against `set.txt`: put those lines in `copies.txt` and run
   ```sh
   shasum -a 256 -c copies.txt   # all three must be OK
   ```
   Then decrypt them with the recovery key. Delete `recovery/<name>/` and the job once the
   restore is done.
2. **Stop the writers.** In `/opt/tamma-brain/deploy`, stop the gateway and the
   cells, and leave the databases and Redis running:
   ```sh
   cd /opt/tamma-brain/deploy
   dc="docker compose -f docker-compose.cells.yml --profile shared-stores"
   $dc stop gateway $($dc config --services | grep -E '^(desktop|saas)-cell-')
   $dc ps   # no gateway or *-cell-* may be running
   ```
3. **Restore each Postgres.** Copy the dump to the host, then:
   ```sh
   c=$($dc ps -q elsa-desktop-db)
   docker exec -i "$c" pg_restore -U elsa -d elsa --clean --if-exists --no-owner --exit-on-error < elsa-desktop.pgdump
   ```
   Repeat for `elsa-saas-db` with `elsa-saas.pgdump`.
4. **Restore Redis.** With AOF on, Redis ignores `dump.rdb` and starts empty.
   So load the snapshot with AOF **off**, turn AOF on live so Redis writes a
   fresh AOF from that data, then restart normally. The weekly restore test
   runs exactly these steps.
   ```sh
   $dc stop redis
   v=tamma-cells_redis-data
   docker run --rm -v "$v:/data" -v "$PWD:/in:ro" alpine sh -c \
     'rm -rf /data/appendonlydir && cp /in/redis.rdb /data/dump.rdb && chown 999:999 /data/dump.rdb'
   docker run -d --name redis-restore --user 999:999 -v "$v:/data" redis:7.4-alpine \
     redis-server --dir /data --appendonly no
   docker exec redis-restore redis-cli DBSIZE              # expect the restore test's key count
   docker exec redis-restore redis-cli CONFIG SET appendonly yes
   docker exec redis-restore redis-cli INFO persistence | grep -E 'aof_rewrite_in_progress|aof_last_bgrewrite_status'
   # repeat until aof_rewrite_in_progress:0 and aof_last_bgrewrite_status:ok
   docker rm -f redis-restore
   $dc up -d redis
   ```
   The one-off container has no password and no network ports. Its only
   network is Docker's default bridge, so remove it as soon as the rewrite is
   done.
5. **Replay seat erasures (required, before any traffic).** The restored Redis
   holds every seat erased after the backup. The router logged each of those
   erasures in the erasure log (`docs/LITE-CLOUDFLARE.md`, "Erasure log"). Replay
   them into the restored Redis with the gateway's own erase code, while the
   gateway is still stopped. Lite is not restored (it lives on Cloudflare), so
   only Redis needs it.

   On the trusted machine, with the backup time from step 1, **at least two
   minutes after the gateway stopped** (step 2). A KV listing can lag new writes
   by a minute or more, and an erase answered just before the stop must be in it.
   List it twice, a minute apart; if the counts differ, wait and list again until
   they match:
   ```sh
   ns=$(scripts/erasure-log-namespace.sh)        # from a tamma-brain checkout
   npx --yes wrangler@4.169.1 kv key list --namespace-id "$ns" --remote > erasure-log.json
   jq length erasure-log.json                    # count only; it holds seat ids
   scp erasure-log.json <host>:/opt/tamma-brain/deploy/
   ```
   On the host (Redis running, gateway stopped):
   ```sh
   $dc run --rm --no-deps -T gateway erase-seats --since-ms <taken_at_ms> < erasure-log.json
   # prints {"logged":…,"selected":…,"erased":…,"failed":0,"devices_removed":…,"disconnected":…}
   shred -u erasure-log.json                     # and delete the local copy
   $dc run --rm --no-deps -T gateway github-links --remove-gone
   # prints {"links":…,"idle":…,"gone":…,…,"unchecked":0,"removed":…}
   ```
   The log also holds GitHub disconnects; the replay repeats them (`disconnected`)
   and keeps a connection made after the disconnect. `github-links --remove-gone`
   then asks GitHub about the restored connections and removes those uninstalled
   since the backup. It does not remove idle ones: the times of last use are the
   backup's. It exits non-zero if GitHub could not be asked about some of them:
   run it again.

   With a gateway image from before the disconnect was added (after a rollback),
   `erase-seats` refuses the `github-disconnect/` keys. List with
   `--prefix erase/`, and repeat the disconnects with a current image later.

   It erases every seat logged at or after the backup time (less one hour, for
   clock skew), using the same registry calls as `POST /v1/seats/erase` (devices,
   GitHub App state, the tenant's cell pins). It does not call the Elsa cells:
   their databases are not in this Redis backup. It prints
   counts only. It exits non-zero, and you must run it again, if any seat failed,
   if Redis is unreachable, if the input is not the log, or if the backup is older
   than the log keeps (30 days less two hours: restore a newer backup). It is
   idempotent, so running it twice is safe.

   **Erasures not yet in the log.** The log holds every erase the router
   answered with `"logged":true`. Callers treat only that answer as complete
   (`docs/CELL-ARCHITECTURE.md`, "Seat erasure"). Any other erase, for example
   one made while the `brain.tamma.dev/*` route was off, is still pending in the
   sign-in service: tamma-desktop-web's D1 table `erasure_jobs WHERE brain_done = 0`.
   That table is outside the Hetzner backups. Its jobs keep retrying, and they
   reach both engines and the log once the gateway is back behind the router. If
   any are pending, the restored gateway must not serve those seats before the
   retries land. So start the gateway with `cloudflared` still stopped, send each
   pending job's `{tenant_id, seat_id}` to
   `POST http://127.0.0.1:8080/v1/seats/erase` on the host with the admin bearer,
   then open traffic. The jobs' own retries then also reach Lite and the log.
6. **Start the cells, then the gateway.** Start Redis, the databases and the
   cells. Before the gateway (or `cloudflared`) takes traffic, wait for
   the Desktop cell's run-data sweep (see "After a restore"). Then start the
   gateway with the normal deploy (**Deploy Hetzner Docker Compose**), or with
   `docker compose ... up -d`. Check `/healthz` and run a Desktop probe.

## After a restore

The restored data can be up to 30 days old, which is older than the retention
the host normally enforces.

- **Seat erasures (required before traffic):** step 5 above. Without it, a seat
  erased after the backup comes back with its devices.
- **The Desktop cell's 48-hour run-data sweep.** Only Desktop-pool cells run it
  (`DesktopCellRetentionService`, tamma #599); the SaaS cell has none. It deletes
  finished runs older than 48 hours, which a restore brings back. It runs on its
  own every 30 minutes once the cell starts. So start the Desktop cell and keep
  traffic off (gateway and `cloudflared` stopped) until one sweep has run, or run
  the sweep yourself before reopening.
- **The 30-day log retention** (#16) runs daily. Run it by hand if the restore
  brought back old logs.
- **Revocations.** Seats and devices revoked after the backup was taken come back
  as active in Redis. Re-apply recent revocations from the sign-in service after a
  Redis restore.
