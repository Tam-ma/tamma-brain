#!/usr/bin/env bash
# Counts what the three stores hold: rows per table of both Elsa databases, keys
# per kind of the gateway's Redis. Read-only, and counts only: no name of a key and
# no id leaves this script. It runs on the server (compare-backups.sh sends it
# over ssh), and the same way on restored backups in throwaway containers, so the
# numbers are made alike.
#
# It finds each container by its Compose labels (COUNT_PROJECT, default
# tamma-cells). Output, one line each:
#
#   time <Unix ms>
#   table <desktop|saas> <schema.table> <rows>
#   keys <kind> <expiry|none|unread> <keys>
#   set <seats|devices|tenants> <count>
#   ok <desktop|saas|redis>        or: failed <desktop|saas|redis>
#   end
#
# A part that failed prints nothing but that word. An error of a store can quote
# its data, so none is printed. It exits 0 when it got to the end.
#
# It never stands in the way of the stores' own work: it waits half a second for a
# lock at most, gives up as soon as anybody waits for one of its own, and every
# session has a time limit inside the container, where it holds without us too.
# shellcheck disable=SC2329 # the functions are called through "part"
set -uo pipefail
export LC_ALL=C

project="${COUNT_PROJECT:-tamma-cells}"

ctr() {
  local id
  id="$(docker ps -q --filter "label=com.docker.compose.project=$project" \
    --filter "label=com.docker.compose.service=$1" </dev/null 2>/dev/null)" || return 1
  [[ "$id" =~ ^[0-9a-f]+$ ]] || return 1 # exactly one
  printf '%s' "$id"
}

# Names come from the catalog and are quoted by format(); \gexec runs two statements per
# table. The first counts. The second ends the session with an error when another one
# waits for a lock of ours: so a migration has to wait for one count, not for all.
# shellcheck disable=SC2016 # no shell variables: the dollars quote SQL
TABLES_SQL='BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
select format($f$select %L, count(*) from %I.%I$f$, n.nspname || $f$.$f$ || c.relname, n.nspname, c.relname),
  $f$select 1 / (count(*) * 0) from pg_locks w where not w.granted and pg_backend_pid() = any(pg_blocking_pids(w.pid)) having count(*) > 0$f$
from pg_class c join pg_namespace n on n.oid = c.relnamespace
where c.relkind = $f$r$f$ and n.nspname <> $f$information_schema$f$ and n.nspname !~ $f$^pg_$f$
order by n.nspname, c.relname \gexec
COMMIT;'
# lock_timeout is less than deadlock_timeout (1 s): if we and a migration ever wait for each
# other, we give up before PostgreSQL has to pick one. The last one notices a client that is gone.
PG_LIMITS='-c default_transaction_read_only=on -c lock_timeout=500 -c statement_timeout=15000'
PG_LIMITS+=' -c idle_in_transaction_session_timeout=5000 -c client_connection_check_interval=1000'

count_tables() { # count_tables <cell>
  local c out line form='^([A-Za-z0-9_]+[.][A-Za-z0-9_]+)[|]([0-9]+)$'
  c="$(ctr "elsa-$1-db")" || return 1
  # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
  out="$(docker exec -i -e PGOPTIONS="$PG_LIMITS" "$c" \
    sh -c 'exec timeout -k 5 60 psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
    <<<"$TABLES_SQL" 2>/dev/null)" || return 1
  [ -n "$out" ] || return 1
  while IFS= read -r line; do [[ "$line" =~ $form ]] || return 1; done <<<"$out"
  while IFS='|' read -r table rows; do echo "table $1 $table $rows"; done <<<"$out"
}

# rcli [redis-cli arguments]: without any, the commands come on stdin.
rcli() {
  local flags=()
  [ "$#" -gt 0 ] || flags=(-i)
  # shellcheck disable=SC2016 # expanded in the container
  docker exec ${flags[@]+"${flags[@]}"} "$redis" sh -c '
    p="$(sed -n "s/^requirepass //p" /run/redis/auth.conf 2>/dev/null)"
    if [ -n "$p" ]; then export REDISCLI_AUTH="$p"; fi
    exec timeout -k 5 30 redis-cli --no-auth-warning "$@"' rcli "$@" 2>/dev/null
}

# The kinds of key the gateway writes: crates/tamma-brain-redis/src/keys.rs and
# github.rs. compare-backups.py has the same list; the test holds them together.
id='[A-Za-z0-9._:-]+' h='[0-9a-f]'
KINDS=(
  "dpop ^dpop:$h{64}\$"
  "idem ^idem:\\{$h{32}\\}:(start|next|respond|cancel):[0-9]+\$"
  "term ^term:\\{$h{32}\\}\$"
  "hwm ^hwm:\\{$h{32}\\}\$"
  "pos ^pos:\\{$h{32}\\}\$"
  "head ^head:\\{$h{32}\\}\$"
  "dev-active ^dev:\\{$id/$id\\}:active\$"
  "dev-revoked ^dev:\\{$id/$id\\}:revoked\$"
  "pin ^pin:\\{(desktop|saas)\\}:$id\$"
  "cell-count ^cell_cnt:\\{(desktop|saas)\\}\$"
  "cells-map ^cells:\\{cells\\}:map\$"
  "cells-ver ^cells:\\{cells\\}:ver\$"
  "gh-delivery ^gh:dlv:$h{64}\$"
  "gh-state ^gh:state:$h{64}\$"
  "gh-pending ^gh:pending:$h{64}\$"
  "gh-inst-links ^gh:inst:\\{[0-9]+\\}:links\$"
  "gh-inst-seen ^gh:inst:\\{[0-9]+\\}:seen\$"
  "gh-inst-allow ^gh:inst:\\{[0-9]+\\}:allow:$id\$"
  "gh-inst-repos ^gh:inst:\\{[0-9]+\\}:repos\$"
  "gh-inst-repo ^gh:inst:\\{[0-9]+\\}:repo:[0-9]+\$"
  "gh-seat-binds ^gh:seat:\\{$id/$id\\}:binds\$"
  "gh-seat-links ^gh:seat:\\{$id/$id\\}:links\$"
  "gh-seat-queue ^gh:seat:\\{$id/$id\\}:q\$"
  "gh-seat-seq ^gh:seat:\\{$id/$id\\}:seq\$"
  "gh-seat-gap ^gh:seat:\\{$id/$id\\}:gap\$"
  "gh-seat-pushed ^gh:seat:\\{$id/$id\\}:pushed:$h+\$"
  "gh-tenant-insts ^gh:tenant:\\{$id\\}:insts\$"
)

kind_of() { # sets KIND
  local rest="${1#tamma:brain:v1:}" entry form
  KIND=other
  [ "$rest" != "$1" ] || return 0
  for entry in "${KINDS[@]}"; do
    form="${entry#* }"
    if [[ "$rest" =~ $form ]]; then KIND="${entry%% *}"; return 0; fi
  done
}

# ask <command> <key>...: one whole number per key, in order, into ANSWERS.
ask() {
  local command="$1" key commands="" out line; shift
  ANSWERS=()
  [ "$#" -gt 0 ] || return 0
  for key in "$@"; do commands+="$command $key"$'\n'; done
  out="$(rcli <<<"${commands%$'\n'}")" || return 1
  while IFS= read -r line; do
    [[ "$line" =~ ^-?[0-9]+$ ]] || return 1
    ANSWERS+=("$line")
  done <<<"$out"
  [ "${#ANSWERS[@]}" -eq "$#" ]
}

# Reads all keys once. FOUND is what to print, SEEN all it goes by. Returns 2 when
# something changed under it, 1 when something failed.
read_keys() {
  local names name odd=0 keys=() active=() lines="" tenants="" n=0 total=0 seats=0 devices=0 ttl
  FOUND="" SEEN="seen"
  names="$(rcli --scan)" || return 1
  names="$(sort -u <<<"$names")" || return 1
  while IFS= read -r name; do
    # Only a name of plain characters goes back into a command. The gateway writes no other.
    if [[ "$name" =~ ^[A-Za-z0-9._:{}/|-]+$ ]]; then keys+=("$name"); elif [ -n "$name" ]; then odd=$((odd + 1)); fi
  done <<<"$names"
  ask PTTL ${keys[@]+"${keys[@]}"} || return 1
  for name in ${keys[@]+"${keys[@]}"}; do
    ttl="${ANSWERS[n]}" n=$((n + 1))
    [ "$ttl" != -2 ] || return 2 # gone since the scan
    kind_of "$name"
    if [ "$ttl" -lt 0 ]; then ttl=none; else ttl=expiry; fi
    lines+="$KIND $ttl"$'\n' SEEN+=" $name $ttl"
    case "$KIND" in
      dev-active) active+=("$name") ;;
      pin) tenants+="${name##*\}:}"$'\n' ;;
    esac
  done
  ask HLEN ${active[@]+"${active[@]}"} || return 1
  for n in ${ANSWERS[@]+"${ANSWERS[@]}"}; do
    [ "$n" -gt 0 ] || return 2 # Redis has no empty hash: it went since
    seats=$((seats + 1)) devices=$((devices + n)) SEEN+=" $n"
  done
  SEEN+=" $odd"
  if [ -n "$lines" ]; then
    lines="$(printf '%s' "$lines" | sort | uniq -c)" || return 1
    while read -r n name ttl; do
      [[ "$n" =~ ^[0-9]+$ ]] || return 1
      FOUND+="keys $name $ttl $n"$'\n' total=$((total + n))
    done <<<"$lines"
  fi
  [ "$total" -eq "${#keys[@]}" ] || return 1
  n=0
  if [ -n "$tenants" ]; then
    tenants="$(printf '%s' "$tenants" | sort -u)" || return 1
    while IFS= read -r name; do [ -z "$name" ] || n=$((n + 1)); done <<<"$tenants"
    [ "$n" -gt 0 ] || return 1
  fi
  [ "$odd" -eq 0 ] || FOUND+="keys other unread $odd"$'\n'
  FOUND+="set seats $seats"$'\n'"set devices $devices"$'\n'"set tenants $n"
}

# A scan has no snapshot. So what counts is what two reads in a row have alike, name by
# name; when they differ, it reads again, twice at most. Then the part has failed.
count_keys() {
  local redis last="" rc
  redis="$(ctr redis)" || return 1
  [ "$(rcli PING)" = PONG ] || return 1
  for _ in 1 2 3 4; do
    rc=0
    read_keys || rc=$?
    case "$rc" in
      0)
        if [ "$SEEN" = "$last" ]; then printf '%s\n' "$FOUND"; return 0; fi
        last="$SEEN"
        ;;
      2) last="" ;;
      *) return 1 ;;
    esac
  done
  return 1
}

part() { # part <name> <command...>
  local name="$1" out; shift
  if out="$("$@" 2>/dev/null)"; then printf '%s\nok %s\n' "$out" "$name"; else echo "failed $name"; fi
}

# In a function: over ssh the script itself is on stdin, read whole before it starts.
main() {
  echo "time $(date +%s)000"
  part desktop count_tables desktop
  part saas count_tables saas
  part redis count_keys
  echo end
}
main </dev/null
exit 0
