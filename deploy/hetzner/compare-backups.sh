#!/usr/bin/env bash
# Puts facts about two nightly backups side by side (compare-backups.yml). Read-only: the
# backups are restored into throwaway containers without a network.
#
#   compare-backups.sh check|download|read_all|report|clean
#
# Reads "from", "to" (YYYY-MM-DD) and "report_key" (an age public key) from the event of the run,
# because the log shows the environment of a step. COMPARE_DIR is a folder of its own. What is read goes to its folder "work"; the report is out/report.md.age.
#
# The log of a run is public. So this prints fixed sentences without numbers, and the output of
# every other program goes to a file. quietly.sh lets only those sentences out. A part that
# cannot be read does not end the run: the report says so.
set -euo pipefail
umask 077
here="$(cd "$(dirname "$0")" && pwd)"
work="${COMPARE_DIR:?}/work" out="${COMPARE_DIR:?}/out"
redis_image=compare-backups-redis
quiet() { "$@" </dev/null >>"$work/log" 2>&1; }
input() { jq -r --arg name "$1" '.inputs[$name] // ""' "${GITHUB_EVENT_PATH:?}"; }
missing() { echo "::warning::$1"; }

check() {
  local d key from to
  key="$(input report_key)" from="$(input from)" to="$(input to)"
  if ! [[ "$key" =~ ^age1[a-z0-9]{58}$ ]] || ! age -r "$key" </dev/null >/dev/null 2>&1; then
    echo "::error::report_key must be an age public key"; exit 1 # age checks its checksum too
  fi
  for d in "$from" "$to"; do
    [[ "$d" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || { echo "::error::from and to must be YYYY-MM-DD"; exit 1; }
  done
  [[ "$from" < "$to" ]] || { echo "::error::from must be before to"; exit 1; }
  echo "The inputs are valid."
}

download() {
  local side ns date
  export WRANGLER_WRITE_LOGS=false # else it keeps a copy of what it prints
  for side in from to; do
    date="$(input "$side")"
    mkdir -p "$work/$side"
    # Without its manifest here, nothing of a backup is used.
    if "$here/get-backup.sh" "$date" "$work/$side/enc" "$work/log"; then
      mv "$work/$side/enc/manifest.json" "$work/$side/manifest.json"
    else
      missing "One of the backups is missing."
    fi
  done
  echo "$(date +%s)000" >"$work/deletion-log.time" # when the listing starts
  # shellcheck disable=SC2086 # WRANGLER is a command with its arguments
  if ns="$("$here/../../scripts/erasure-log-namespace.sh" 2>/dev/null)" \
    && $WRANGLER kv key list --namespace-id "$ns" --remote </dev/null >"$work/deletion-log.part" 2>>"$work/log"; then
    mv "$work/deletion-log.part" "$work/deletion-log.json"
  else
    missing "The deletion log could not be read."
  fi
  echo "Download finished."
}

# wait_for <command...>: until it succeeds
wait_for() { for _ in $(seq 1 90); do if "$@"; then return 0; fi; sleep 1; done; return 1; }

# For each table one line with its number of rows, then one for each row: its primary key, the
# instance it names, and of two tables all columns. One snapshot. Names come from the catalog
# and are quoted by format(); \gexec runs what it made, and leaves out a null.
rows_sql() {
  cat <<'SQL'
begin transaction isolation level repeatable read read only;
with tables as (select n.nspname || '.' || c.relname as name, n.nspname, c.relname,
    (select string_agg(format('%I::text', a.attname), ', ' order by i) from pg_index x
      cross join lateral generate_series(0, x.indnkeyatts - 1) i -- after them come columns that are only included
      join pg_attribute a on a.attrelid = x.indrelid and a.attnum = x.indkey[i] where x.indrelid = c.oid and x.indisprimary) as key,
    (select format('%I::text', a.attname) from pg_attribute a where a.attrelid = c.oid and not a.attisdropped
      and a.attname in ('WorkflowInstanceId', 'InstanceId', 'instance_id') order by a.attname limit 1) as instance
  from pg_class c join pg_namespace n on n.oid = c.relnamespace
  where c.relkind = 'r' and n.nspname <> 'information_schema' and n.nspname !~ '^pg_')
select format('select json_build_object(''t'', %L::text, ''n'', count(*), ''key'', %L::boolean, ''names'', %L::boolean) from %I.%I',
    name, key is not null, instance is not null, nspname, relname),
  case when key is not null then format('select json_build_object(''t'', %L::text, ''k'', json_build_array(%s), ''i'', %s, ''row'', %s) from %I.%I r',
    name, key, coalesce(instance, 'null::text'),
    case when name in ('Elsa.WorkflowInstances', 'Elsa.tamma_brain_run_claims') then 'to_json(r)' else 'null::text' end, nspname, relname) end
from tables \gexec
commit;
SQL
}

# The image starts a temporary server for init, then restarts; wait for the real one.
database_is_up() { grep -q 'PostgreSQL init process complete' <<<"$(docker logs "$1" 2>&1)" && quiet docker exec "$1" pg_isready -U elsa -d elsa -q; }

# The data of each container is in a volume with its name, so clean can see that it is gone.
read_database() { # read_database <side> <pool>
  local d="$work/$1" c="compare-$1-elsa-$2-db"
  [ -s "$d/plain/elsa-$2.pgdump" ] || return 1
  quiet docker run -d --name "$c" --network none -v "$c:/var/lib/postgresql/data" -e POSTGRES_HOST_AUTH_METHOD=trust \
    -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa postgres:16-alpine || return 1
  wait_for database_is_up "$c" || return 1
  docker exec -i "$c" pg_restore -U elsa -d elsa --no-owner --no-acl --exit-on-error <"$d/plain/elsa-$2.pgdump" >>"$work/log" 2>&1 || return 1
  rows_sql | docker exec -i "$c" psql -X -q -v ON_ERROR_STOP=1 -t -A -U elsa -d elsa >"$d/$2.part" 2>>"$work/log" || return 1
  echo end >>"$d/$2.part"
  mv "$d/$2.part" "$d/$2.rows"
}

# Every key with its type and expiry, and the fields of a hash or the members of a set. No value.
KEYS_LUA='local out = {}
for i, k in ipairs(redis.call("KEYS", "*")) do
  local t = redis.call("TYPE", k).ok
  local list = ({hash = "HKEYS", set = "SMEMBERS"})[t]
  out[i] = cjson.encode({k = k, t = t, e = redis.call("PEXPIRETIME", k), m = list and redis.call(list, k)})
end
return out'

redis_is_up() { [ "$(docker exec "$1" redis-cli PING 2>/dev/null </dev/null)" = PONG ]; } # while it loads, it says so

# A load drops each key whose expiry has passed, and a file can have such keys: Redis saves one
# that it did not get to remove. So Redis gets the clock of 2000-01-01. It must say itself that
# it dropped nothing, so a file with an earlier expiry is not used.
read_redis() { # read_redis <side>
  local d="$work/$1" c="compare-$1-redis" rdb="$work/$1/plain/redis.rdb" checked saved total now info
  [ -s "$rdb" ] || return 1
  chmod 644 "$rdb" # for the container's user; the folder is closed to others
  checked="$(docker run --rm --name "compare-$1-check" --network none -v "$rdb:/data/dump.rdb:ro" --entrypoint redis-check-rdb \
    "$redis_image" /data/dump.rdb </dev/null 2>>"$work/log")" || return 1
  saved="$(sed -n "s/^.*AUX FIELD ctime = '\([0-9]\{10\}\)'.*\$/\1/p" <<<"$checked")"
  total="$(sed -n 's/^\[info\] \([0-9]\{1,12\}\) keys read$/\1/p' <<<"$checked")"
  [[ "$saved" =~ ^[0-9]{10}$ && "$total" =~ ^[0-9]+$ ]] || return 1
  echo "$saved" >"$d/redis.time"
  quiet docker run -d --name "$c" --network none --user 999:999 -v "$c:/data" -v "$rdb:/data/dump.rdb:ro" --entrypoint env "$redis_image" TZ=UTC \
    LD_PRELOAD=/usr/local/lib/faketime.so FAKETIME="@2000-01-01 00:00:00" FAKETIME_DONT_FAKE_MONOTONIC=1 \
    redis-server --dir /data --save '' --appendonly no || return 1
  wait_for redis_is_up "$c" || return 1
  now="$(docker exec "$c" redis-cli TIME 2>/dev/null </dev/null)" || return 1
  [[ "${now%%$'\n'*}" =~ ^94668[4-8][0-9]{3}$ ]] || return 1 # the first hour of 2000
  echo "{\"n\": $total}" >"$d/redis.part"
  docker exec "$c" redis-cli --raw EVAL "$KEYS_LUA" 0 </dev/null >>"$d/redis.part" 2>>"$work/log" || return 1
  # After the last read, so nothing expired under it.
  info="$(docker exec "$c" redis-cli INFO 2>/dev/null </dev/null | tr -d '\r')" || return 1
  grep -qx 'rdb_last_load_keys_expired:0' <<<"$info" && grep -qx 'expired_keys:0' <<<"$info" || return 1
  echo end >>"$d/redis.part"
  mv "$d/redis.part" "$d/redis.keys"
}

remove_containers() {
  local name
  for name in compare-{from,to}-{elsa-desktop-db,elsa-saas-db,redis,check}; do
    quiet docker rm -fv "$name" || true
    quiet docker volume rm -f "$name" || true
  done
}

read_all() {
  local side pool f plain
  [ -n "${BACKUP_AGE_PRIVATE_KEY:-}" ] || { echo "::error::BACKUP_AGE_PRIVATE_KEY is missing"; exit 1; }
  for side in from to; do
    mkdir -p "$work/$side/plain"
    for f in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do
      plain="$work/$side/plain/$f"
      [ -e "$work/$side/manifest.json" ] || continue
      # The key only ever goes through a pipe.
      if age -d -i <(printf '%s\n' "$BACKUP_AGE_PRIVATE_KEY") "$work/$side/enc/$f.gz.age" 2>>"$work/log" | gunzip >"$plain.part" 2>>"$work/log"
      then mv "$plain.part" "$plain"; else missing "A backup file could not be decrypted."; fi
    done
  done
  unset BACKUP_AGE_PRIVATE_KEY
  printf '%s\n' 'FROM redis:7.4' \
    'RUN apt-get update -qq && apt-get install -y -qq faketime && ln -s /usr/lib/*/faketime/libfaketime.so.1 /usr/local/lib/faketime.so' \
    | docker build -q -t "$redis_image" - >>"$work/log" 2>&1 || missing "The Redis image could not be built."
  for side in from to; do
    for pool in desktop saas; do read_database "$side" "$pool" || missing "A database backup could not be read."; done
    read_redis "$side" || missing "A Redis backup could not be read."
    remove_containers
  done
  echo "Reading the backups finished."
}

report() {
  mkdir -p "$out"
  python3 -I "$here/compare-backups.py" "$work" "$work/report.md"
  age -r "$(input report_key)" -o "$out/report.md.age" "$work/report.md" 2>/dev/null || { echo "::error::The report could not be encrypted."; exit 1; }
  echo "The comparison is finished."
}

# Says "removed" only after it looked. The files go first, whatever Docker does.
clean() {
  local left rc=0
  rm -rf -- "${COMPARE_DIR:?}/work" || true
  if [ -e "${COMPARE_DIR:?}/work" ]; then echo "::error::Not every file could be removed."; rc=1; fi
  quiet() { "$@" </dev/null >/dev/null 2>&1; } # its log went with them
  remove_containers
  quiet docker image rm "$redis_image" || true
  if left="$(docker ps -aq --filter name=compare-from- --filter name=compare-to- 2>/dev/null)" \
    && left+="$(docker volume ls -q --filter name=compare-from- --filter name=compare-to- 2>/dev/null)" \
    && left+="$(docker image ls -q "$redis_image" 2>/dev/null)"; then
    if [ -n "$left" ]; then echo "::error::Not every container could be removed."; rc=1; fi
  else
    echo "::error::It could not be seen whether the containers are removed."; rc=1
  fi
  [ "$rc" = 0 ] || exit 1
  echo "Everything but the encrypted report is removed."
}

case "${1:-}" in check | download | read_all | report | clean) "$1" ;; *) exit 2 ;; esac
