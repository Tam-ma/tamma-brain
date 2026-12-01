# Backups and restore

The Hetzner host keeps three stateful stores. They are backed up off the box
every night.

| Store | What it holds | Backup object |
|---|---|---|
| `elsa-desktop-db` (PostgreSQL 16) | Desktop-pool Elsa cell: workflow definitions, instances, bookmarks | `elsa-desktop.pgdump.gz.age` |
| `elsa-saas-db` (PostgreSQL 16) | SaaS-pool Elsa cell | `elsa-saas.pgdump.gz.age` |
| `redis` (7.4) | Gateway state: devices, seats, revocations, run state | `redis.rdb.gz.age` |

## How it works

- **`.github/workflows/backup.yml`** runs nightly at 02:30 UTC, and can also be
  run by hand. Over SSH it does three things:
  - Runs `pg_dump -Fc` in each cell's database container.
  - Runs Redis `BGSAVE`, waits for it, then copies `dump.rdb`.
  - Gzips each dump and encrypts it with [age](https://age-encryption.org) to the
    public key `age1jkek6e7ud4kg6xw26lz778ph464ca935r3h6fxvuh5jg58wmwfusqzzp6r`.
    This happens **on the server**, so plaintext never leaves the host. The
    server never holds the private key.

  The runner then copies the encrypted files and checks each one's size and
  SHA-256 against the server's. It uploads them to R2 and reads each one back
  to compare. Any mismatch, a missing store, or a file that is too small fails
  the run.
- **Where:** R2 bucket `tamma-backups` on the Tamma Cloudflare account, EU
  jurisdiction, at `brain/<YYYY-MM-DD>/<object>`. A bucket lifecycle rule deletes
  objects after **30 days**.
- **Key:** the age private key exists only as the GitHub secret
  `BACKUP_AGE_PRIVATE_KEY` (tamma-brain, environment `production`). Never put it
  on the server.
- **`.github/workflows/backup-restore-test.yml`** runs weekly (Sunday 04:00 UTC),
  and can also be run by hand with an optional `date`. It downloads the newest
  backup, decrypts it, and restores it into throwaway Postgres and Redis
  containers on the runner (`--network none`). It then checks that:
  - the Elsa tables exist;
  - Redis loaded the RDB.

  It never contacts production. It also checks that `pg_restore --clean` works
  over a populated database, and that Redis keeps the same keys after an
  AOF-on restart.
- **Size limit:** each backup is one R2 upload, so it is limited to about 300 MB.
  If a dump grows near that, switch to multipart uploads (`rclone` or the S3 API).

## Restoring production

Pick the backup date first. A restore brings back data **up to 30 days old**,
so see "After a restore" below.

1. **Download and decrypt** on a trusted machine (not the server). Use the
   private key from the secret's owner, never a copy on disk that outlives this.
   ```sh
   for o in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do
     wrangler r2 object get "tamma-backups/brain/<date>/$o.gz.age" --file "$o.gz.age" --jurisdiction eu --remote
     age -d -i <key-file> "$o.gz.age" | gunzip > "$o"
   done
   ```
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
5. **Start everything** with the normal deploy (**Deploy Hetzner Docker
   Compose**), or with `docker compose ... up -d`. Check `/healthz` and run a
   Desktop probe.

## After a restore

The restored data can be up to 30 days old, which is older than the retention
the host normally enforces. So re-run the sweeps right after a restore:

- the **48-hour Elsa run-data sweep**, in each cell. Finished runs older than
  48 hours must go again.
- the **30-day log retention** (#16).

Until they run, the host holds data past policy. Run them before reopening
traffic if you can.

Seats and devices revoked after the backup was taken come back as active in
Redis. Re-apply recent revocations from the sign-in service after a Redis
restore.
