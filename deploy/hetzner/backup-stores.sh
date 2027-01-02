#!/usr/bin/env bash
# Server-side encrypted dump of both Elsa databases (desktop, saas) and Redis.
# Shares deploy.lock with deploys and whole-pool cell moves so a backup never overlaps
# a pool move or database restore: waits longer than the longest move deadline, then fails
# loudly if the lock is still held.
set -euo pipefail

# Public keys: the nightly key, and the recovery key once there is one.
# The caller checks their form.
recipients=(-r "$AGE_RECIPIENT")
[ -z "${AGE_RECOVERY_RECIPIENT:-}" ] || recipients+=(-r "$AGE_RECOVERY_RECIPIENT")

lock_dir="${TAMMA_STATE_DIR:-/opt/tamma-brain/upgrade-state}"
mkdir -p "$lock_dir" && chmod 700 "$lock_dir"
# Longer than upgrade-cell-pool.sh RUN_DEADLINE_SECONDS and its final report (11470s + 400s) plus reserve.
lock_wait="${BACKUP_LOCK_WAIT:-12180}"
exec 9>"${lock_dir}/deploy.lock"
if ! flock -w "$lock_wait" 9; then
  echo "::error::Backup could not acquire deploy.lock within ${lock_wait}s; another deploy or pool move is still running." >&2
  exit 1
fi

if ! command -v age >/dev/null 2>&1; then
  if [ "$(id -u)" -eq 0 ]; then
    apt-get update -qq </dev/null >/dev/null
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq age </dev/null >/dev/null
  else
    sudo apt-get update -qq </dev/null >/dev/null
    sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq age </dev/null >/dev/null
  fi
fi

# Leftovers of earlier failed runs (encrypted, but they use disk).
find /var/tmp -maxdepth 1 -user "$(id -un)" -name 'tamma-backup.*' -mmin +60 -exec rm -rf -- {} +

compose_project="${BACKUP_COMPOSE_PROJECT:-tamma-cells}"
ctr() {
  local id
  id="$(docker ps -q --filter "label=com.docker.compose.project=${compose_project}" \
       --filter "label=com.docker.compose.service=$1")"
  [ "$(printf '%s\n' "$id" | grep -c .)" = 1 ] || { echo "expected one running $1 container" >&2; exit 1; }
  printf '%s' "$id"
}

dir="$(mktemp -d /var/tmp/tamma-backup.XXXXXX)"
chmod 700 "$dir"
ok=0
trap '[ "$ok" = 1 ] || rm -rf -- "$dir"' EXIT

# Every change before this instant is in the dumps. A restore replays
# the erasure log from here (less a margin for clock skew).
echo "TAKEN_AT_MS $(date -u +%s%3N)"
for cell in desktop saas; do
  c="$(ctr "elsa-$cell-db")"
  docker exec "$c" pg_dump -U elsa -d elsa -Fc -Z0 \
    | gzip -6 | age "${recipients[@]}" > "$dir/elsa-$cell.pgdump.gz.age"
done

r="$(ctr redis)"
rcli() {
  # shellcheck disable=SC2016
  docker exec "$r" sh -c 'REDISCLI_AUTH="$(sed -n "s/^requirepass //p" /run/redis/auth.conf)" exec redis-cli --no-auth-warning "$@"' rcli "$@"
}
before="$(rcli LASTSAVE)"
sleep 1   # LASTSAVE has 1 s resolution; make our save strictly newer
rcli BGSAVE >/dev/null || true   # "already in progress" is fine; we wait for a newer save
for _ in $(seq 1 120); do
  if [ "$(rcli LASTSAVE)" -gt "$before" ]; then break; fi
  sleep 1
done
[ "$(rcli LASTSAVE)" -gt "$before" ] || { echo "redis BGSAVE did not finish in 120s" >&2; exit 1; }
info="$(rcli INFO persistence)"
grep -q '^rdb_last_bgsave_status:ok' <<<"$info" || { echo "redis BGSAVE failed" >&2; exit 1; }
docker exec "$r" cat /data/dump.rdb | gzip -6 | age "${recipients[@]}" > "$dir/redis.rdb.gz.age"

cd "$dir"
for f in *.age; do
  printf '%s %s %s\n' "$f" "$(wc -c < "$f" | tr -d ' ')" "$(sha256sum "$f" | cut -d' ' -f1)"
done
echo "DIR $dir"
ok=1
