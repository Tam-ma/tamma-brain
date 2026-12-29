#!/usr/bin/env bash
# Compares two nightly backups and the live stores (compare-backups.yml). Read-only
# everywhere: the backups are restored into throwaway containers without a network,
# the live stores are only counted, by count-stores.sh.
#
#   compare-backups.sh check      the inputs, before anything is read
#   compare-backups.sh download   both backups and the deletion log
#   compare-backups.sh read       decrypts, restores and reads both backups
#   compare-backups.sh live       counts the live stores over ssh
#   compare-backups.sh report     the encrypted report
#   compare-backups.sh clean      removes the containers and every file but that report
#
# Needs FROM_DATE, TO_DATE (YYYY-MM-DD), REPORT_KEY (an age public key) and
# COMPARE_DIR, a folder of its own. Everything read goes to its folder "work"; the
# encrypted report is out/report.md.age.
#
# The log of a run is public. So this prints fixed sentences without numbers, and the
# output of every other program goes to a file or nowhere. compare-backups.yml runs each
# step through quietly.sh, which lets only those sentences out. A part that cannot be read
# does not end the run: the report says so.
set -euo pipefail
umask 077
here="$(cd "$(dirname "$0")" && pwd)"

work="${COMPARE_DIR:?}/work" out="${COMPARE_DIR:?}/out"
redis_image=compare-backups-redis
# What the gateway's keys begin with (TAMMA_BRAIN_REDIS_PREFIX there). Both readers get it from here.
export COUNT_PREFIX="${COUNT_PREFIX:-tamma:brain:v1}"
quiet() { "$@" </dev/null >>"$work/log" 2>&1; }
missing() { echo "::warning::$1"; }
date_of() { if [ "$1" = from ]; then printf '%s' "$FROM_DATE"; else printf '%s' "$TO_DATE"; fi; }

check() {
  local d
  [[ "${REPORT_KEY:-}" =~ ^age1[a-z0-9]{58}$ ]] || { echo "::error::report_key must be an age public key"; exit 1; }
  # Its own checksum too: with a mistyped key nobody could open the report.
  age -r "$REPORT_KEY" </dev/null >/dev/null 2>&1 || { echo "::error::report_key is not a valid age public key"; exit 1; }
  for d in "${FROM_DATE:-}" "${TO_DATE:-}"; do
    [[ "$d" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || { echo "::error::from and to must be YYYY-MM-DD"; exit 1; }
  done
  [[ "$COUNT_PREFIX" =~ ^[A-Za-z0-9._:-]{1,64}$ ]] || { echo "::error::COUNT_PREFIX is not valid"; exit 1; }
  [[ "$FROM_DATE" < "$TO_DATE" ]] || { echo "::error::from must be before to"; exit 1; }
  echo "The inputs are valid."
}

download() {
  local side ns
  for side in from to; do
    mkdir -p "$work/$side"
    # Without its manifest here, nothing of a backup is used.
    if "$here/get-backup.sh" "$(date_of "$side")" "$work/$side/enc" "$work/log"; then
      mv "$work/$side/enc/manifest.json" "$work/$side/manifest.json"
    else
      missing "One of the backups is missing."
    fi
  done
  # Listed after the backups were made. It holds seat ids and stays in this folder.
  # shellcheck disable=SC2086 # WRANGLER is a command with its arguments
  if ns="$("$here/../../scripts/erasure-log-namespace.sh" 2>/dev/null)" \
    && $WRANGLER kv key list --namespace-id "$ns" --remote </dev/null >"$work/deletion-log.part" 2>>"$work/log"; then
    mv "$work/deletion-log.part" "$work/deletion-log.json"
  else
    missing "The deletion log could not be read."
  fi
  echo "Download finished."
}

# A throwaway store has the labels by which count-stores.sh finds the live one.
start() { # start <side> <service> <folder of its data> <docker run arguments...>
  local side="$1" service="$2" volume="$3"; shift 3
  # Its data is in a volume with its name, so clean can see that it is gone.
  quiet docker run -d --name "compare-$side-$service" --network none -v "compare-$side-$service:$volume" \
    --label "com.docker.compose.project=compare-$side" --label "com.docker.compose.service=$service" "$@"
}

# One row of each table: its table, primary key, run instance, and of a claim its time and number.
# Names come from the catalog and are quoted by format(); \gexec runs what it made.
# shellcheck disable=SC2016 # no shell variables: the dollars quote SQL
ROWS_SQL='BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
select format($f$select json_build_object($s$t$s$, %L::text, $s$k$s$, %s, $s$i$s$, %s, $s$a$s$, %s, $s$g$s$, %s)::text from %I.%I$f$,
  n.nspname || $f$.$f$ || c.relname,
  coalesce((select format($f$json_build_array(%s)::text$f$, string_agg(format($f$%I::text$f$, a.attname), $f$, $f$ order by a.attnum))
    from pg_index x join pg_attribute a on a.attrelid = x.indrelid and a.attnum = any(x.indkey)
    where x.indrelid = c.oid and x.indisprimary having count(*) > 0), $f$null::text$f$),
  coalesce((select format($f$%I::text$f$, a.attname) from pg_attribute a where a.attrelid = c.oid and not a.attisdropped
    and a.attname in ($f$WorkflowInstanceId$f$, $f$InstanceId$f$, $f$instance_id$f$) order by a.attname limit 1), $f$null::text$f$),
  case when c.relname = $f$tamma_brain_run_claims$f$
    then $f$floor(extract(epoch from updated_at) * 1000)::bigint$f$ else $f$null::text$f$ end,
  case when c.relname = $f$tamma_brain_run_claims$f$ then $f$generation$f$ else $f$null::text$f$ end,
  n.nspname, c.relname)
from pg_class c join pg_namespace n on n.oid = c.relnamespace
where c.relkind = $f$r$f$ and n.nspname <> $f$information_schema$f$ and n.nspname !~ $f$^pg_$f$ \gexec
COMMIT;'
# shellcheck disable=SC2016 # as above
INSTANCES_SQL='BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
select json_build_object($s$id$s$, "Id", $s$parent$s$, "ParentWorkflowInstanceId", $s$status$s$, "Status",
  $s$created$s$, floor(extract(epoch from "CreatedAt") * 1000)::bigint,
  $s$updated$s$, floor(extract(epoch from "UpdatedAt") * 1000)::bigint, $s$data$s$, "Data")::text
from "Elsa"."WorkflowInstances";
COMMIT;'

# export_sql <container> <SQL> <file>: the file is there only when it is whole.
export_sql() {
  docker exec -i "$1" psql -X -q -v ON_ERROR_STOP=1 -t -A -U elsa -d elsa <<<"$2" >"$3.part" 2>>"$work/log" || return 1
  echo end >>"$3.part"
  mv "$3.part" "$3"
}

read_database() { # read_database <side> <cell>
  local d="$work/$1" c="compare-$1-elsa-$2-db" up="" logs
  [ -s "$d/plain/elsa-$2.pgdump" ] || return 1
  start "$1" "elsa-$2-db" /var/lib/postgresql/data -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa \
    postgres:16-alpine || return 1
  # The image starts a temporary server for init, then restarts; wait for the real one.
  for _ in $(seq 1 90); do
    logs="$(docker logs "$c" 2>&1)" || return 1
    if grep -q 'PostgreSQL init process complete' <<<"$logs" && quiet docker exec "$c" pg_isready -U elsa -d elsa -q; then
      up=1
      break
    fi
    sleep 1
  done
  [ -n "$up" ] || return 1
  docker exec -i "$c" pg_restore -U elsa -d elsa --no-owner --no-acl --exit-on-error \
    <"$d/plain/elsa-$2.pgdump" >>"$work/log" 2>&1 || return 1
  export_sql "$c" "$INSTANCES_SQL" "$d/$2.instances" || return 1
  export_sql "$c" "$ROWS_SQL" "$d/$2.rows"
}

# Every key with its type and expiry, the fields of a hash (never a value), the members of
# a set, and the highest score of a sorted set. Runs on the throwaway Redis only.
KEYS_LUA='local out, seen, cur = {}, {}, "0"
repeat
  local r = redis.call("SCAN", cur, "COUNT", 1000)
  cur = r[1]
  for _, k in ipairs(r[2]) do
    if not seen[k] then
      seen[k] = true
      local t = redis.call("TYPE", k).ok
      local key = {k = k, t = t, e = redis.call("PEXPIRETIME", k)}
      if t == "hash" then key.fields = redis.call("HKEYS", k) end
      if t == "set" then key.members = redis.call("SMEMBERS", k) end
      if t == "zset" then key.score = redis.call("ZRANGE", k, -1, -1, "WITHSCORES")[2] end
      out[#out + 1] = cjson.encode(key)
    end
  end
until cur == "0"
return out'

count() { # count <side>
  COUNT_PROJECT="compare-$1" "$here/count-stores.sh" </dev/null >"$work/$1/counts" 2>>"$work/log"
}

# A load drops each key whose expiry has passed, and a file can have such keys from the
# start: Redis saves one that it did not get to remove. So Redis gets a clock from before
# there was a Redis: no expiry in a file can be older. It must also say itself that it dropped
# nothing, neither while loading nor while it was read, and the report holds the keys
# against the number that redis-check-rdb found.
clock=946684800 # 2000-01-01
read_redis() { # read_redis <side>
  local d="$work/$1" c="compare-$1-redis" rdb checked saved total now info up=""
  rdb="$d/plain/redis.rdb"
  [ -s "$rdb" ] || return 1
  chmod 644 "$rdb" # for the container's user; the folder is closed to others
  checked="$(docker run --rm --name "compare-$1-check" --network none -v "$rdb:/data/dump.rdb:ro" --entrypoint redis-check-rdb \
    "$redis_image" /data/dump.rdb </dev/null 2>>"$work/log")" || return 1
  saved="$(sed -n "s/^.*AUX FIELD ctime = '\([0-9]\{10\}\)'.*\$/\1/p" <<<"$checked")"
  total="$(sed -n 's/^\[info\] \([0-9]\{1,12\}\) keys read$/\1/p' <<<"$checked")"
  [[ "$saved" =~ ^[0-9]{10}$ && "$total" =~ ^[0-9]+$ ]] || return 1
  start "$1" redis /data --user 999:999 -v "$rdb:/data/dump.rdb:ro" --entrypoint env "$redis_image" TZ=UTC \
    LD_PRELOAD=/usr/local/lib/faketime.so FAKETIME="@2000-01-01 00:00:00" FAKETIME_DONT_FAKE_MONOTONIC=1 \
    redis-server --dir /data --save '' --appendonly no || return 1
  for _ in $(seq 1 60); do
    if [ "$(docker exec "$c" redis-cli PING 2>/dev/null </dev/null)" = PONG ]; then up=1; break; fi
    sleep 1
  done
  [ -n "$up" ] || return 1
  now="$(docker exec "$c" redis-cli TIME 2>/dev/null </dev/null)" || return 1
  now="${now%%$'\n'*}"
  [[ "$now" =~ ^[0-9]{9,10}$ ]] || return 1
  if [ "$now" -lt "$clock" ] || [ "$now" -ge $((clock + 3600)) ]; then return 1; fi
  docker exec "$c" redis-cli --raw EVAL "$KEYS_LUA" 0 </dev/null >"$d/redis.part" 2>>"$work/log" || return 1
  echo end >>"$d/redis.part"
  count "$1" || return 1
  # After the last read, so nothing expired under it.
  info="$(docker exec "$c" redis-cli INFO 2>/dev/null </dev/null | tr -d '\r')" || return 1
  grep -qx 'rdb_last_load_keys_expired:0' <<<"$info" || return 1
  grep -qx 'expired_keys:0' <<<"$info" || return 1
  printf '%s\n' "$total" >"$d/redis.total"
  printf '%s\n' "$saved" >"$d/redis.time"
  mv "$d/redis.part" "$d/redis.keys"
}

remove_containers() { # remove_containers <side>
  local s
  for s in elsa-desktop-db elsa-saas-db redis check; do
    quiet docker rm -fv "compare-$1-$s" || true
    quiet docker volume rm -f "compare-$1-$s" || true
  done
}

read_all() {
  local side cell f plain
  [ -n "${BACKUP_AGE_PRIVATE_KEY:-}" ] || { echo "::error::BACKUP_AGE_PRIVATE_KEY is missing"; exit 1; }
  mkdir -p "$work"
  for side in from to; do
    mkdir -p "$work/$side/plain"
    [ -e "$work/$side/manifest.json" ] || continue
    for f in "$work/$side"/enc/*.gz.age; do
      plain="$work/$side/plain/$(basename "$f" .gz.age)"
      # The key only ever goes through a pipe.
      if age -d -i <(printf '%s\n' "$BACKUP_AGE_PRIVATE_KEY") "$f" 2>>"$work/log" | gunzip >"$plain.part" 2>>"$work/log"; then
        mv "$plain.part" "$plain"
      else
        missing "A backup file could not be decrypted."
      fi
    done
  done
  unset BACKUP_AGE_PRIVATE_KEY
  printf '%s\n' 'FROM redis:7.4' \
    'RUN apt-get update -qq && apt-get install -y -qq faketime && ln -s /usr/lib/*/faketime/libfaketime.so.1 /usr/local/lib/faketime.so' \
    | docker build -q -t "$redis_image" - >>"$work/log" 2>&1 || missing "The Redis image could not be built."
  for side in from to; do
    for cell in desktop saas; do
      # A database that is only partly there must not be counted.
      read_database "$side" "$cell" || {
        quiet docker rm -fv "compare-$side-elsa-$cell-db" || true
        missing "A database backup could not be read."
      }
    done
    read_redis "$side" || {
      quiet docker rm -fv "compare-$side-redis" || true
      missing "A Redis backup could not be read."
      count "$side" || true
    }
    remove_containers "$side"
  done
  echo "Reading the backups finished."
}

live() {
  local s="$work/ssh" user="${HETZNER_SSH_USER:-root}" port="${HETZNER_SSH_PORT:-22}"
  [[ "$user" =~ ^[A-Za-z0-9._-]+$ && "$port" =~ ^[0-9]{1,5}$ && "${HETZNER_HOST:-}" =~ ^[A-Za-z0-9.:-]+$ ]] \
    || { echo "::error::the settings for ssh are not valid"; exit 1; }
  [[ "$COUNT_PREFIX" =~ ^[A-Za-z0-9._:-]{1,64}$ ]] || { echo "::error::COUNT_PREFIX is not valid"; exit 1; }
  mkdir -p "$s"
  printf '%s\n' "$HETZNER_SSH_PRIVATE_KEY" >"$s/id"
  printf '%s\n' "$HETZNER_SSH_HOST_KEY" >"$s/known_hosts"
  unset HETZNER_SSH_PRIVATE_KEY HETZNER_SSH_HOST_KEY
  # The remote end has a limit of its own, so it also ends when the connection is gone.
  # --foreground: in the same process group, so what stops this step stops ssh too.
  if timeout --foreground -k 5 200 ssh -i "$s/id" -p "$port" -o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=15 \
    -o ServerAliveInterval=10 -o ServerAliveCountMax=3 -o UserKnownHostsFile="$s/known_hosts" \
    "$user@$HETZNER_HOST" "COUNT_PREFIX=$COUNT_PREFIX timeout -k 5 180 bash -s" <"$here/count-stores.sh" >"$work/live.part" 2>>"$work/log"; then
    mv "$work/live.part" "$work/live"
    echo "Counting the live stores finished."
  else
    missing "The live stores could not be counted."
  fi
}

report() {
  mkdir -p "$out"
  python3 -I "$here/compare-backups.py" "$work" "$work/report.md"
  age -r "$REPORT_KEY" -o "$out/report.md.age" "$work/report.md" 2>/dev/null \
    || { echo "::error::The report could not be encrypted."; exit 1; }
  echo "The comparison is finished."
}

# Says "removed" only after it looked. The files go first, whatever Docker does.
clean() {
  local left rc=0
  rm -rf -- "${COMPARE_DIR:?}/work" || rc=1
  quiet() { "$@" </dev/null >/dev/null 2>&1; } # its log went with them
  remove_containers from
  remove_containers to
  quiet docker image rm "$redis_image" || true
  if [ "$rc" != 0 ] || [ -e "${COMPARE_DIR:?}/work" ]; then echo "::error::Not every file could be removed."; rc=1; fi
  if left="$(docker ps -aq --filter name=compare-from- --filter name=compare-to- 2>/dev/null)" \
    && left+="$(docker volume ls -q --filter name=compare-from- --filter name=compare-to- 2>/dev/null)" \
    && left+="$(docker image ls -q "$redis_image" 2>/dev/null)"; then
    if [ -n "$left" ]; then echo "::error::Not every container could be removed."; rc=1; fi
  else
    echo "::error::It could not be seen whether the containers are removed."
    rc=1
  fi
  if [ "$rc" = 0 ]; then echo "Everything but the encrypted report is removed."; fi
  return "$rc"
}

case "${1:-}" in
  check | download | live | report | clean) "$1" ;;
  read) read_all ;;
  *) echo "usage: compare-backups.sh check|download|read|live|report|clean" >&2; exit 2 ;;
esac
