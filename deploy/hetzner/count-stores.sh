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
# shellcheck disable=SC2329 # the functions are called through "part"
set -uo pipefail

project="${COUNT_PROJECT:-tamma-cells}"

ctr() {
  local id
  id="$(docker ps -q --filter "label=com.docker.compose.project=$project" \
    --filter "label=com.docker.compose.service=$1" </dev/null 2>/dev/null)" || return 1
  [[ "$id" =~ ^[0-9a-f]+$ ]] || return 1 # exactly one
  printf '%s' "$id"
}

# Names come from the catalog and are quoted by format(); \gexec runs one count each.
# shellcheck disable=SC2016 # no shell variables: the dollars quote SQL
TABLES_SQL='BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;
select format($f$select %L, count(*) from %I.%I$f$, n.nspname || $f$.$f$ || c.relname, n.nspname, c.relname)
from pg_class c join pg_namespace n on n.oid = c.relnamespace
where c.relkind = $f$r$f$ and n.nspname <> $f$information_schema$f$ and n.nspname !~ $f$^pg_$f$
order by n.nspname, c.relname \gexec
COMMIT;'

count_tables() { # count_tables <cell>
  local c out line form='^([A-Za-z0-9_]+[.][A-Za-z0-9_]+)[|]([0-9]+)$'
  c="$(ctr "elsa-$1-db")" || return 1
  # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
  out="$(docker exec -i -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=25000' "$c" \
    sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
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
    exec redis-cli --no-auth-warning "$@"' rcli "$@" 2>/dev/null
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

# answers <command> <keys, a line each>: one whole number per key, in order.
answers() {
  local out line
  [ -n "$2" ] || return 0
  # shellcheck disable=SC2001 # at the start of each line
  out="$(sed "s/^/$1 /" <<<"$2" | rcli)" || return 1
  [ "$(wc -l <<<"$out")" -eq "$(wc -l <<<"$2")" ] || return 1
  while IFS= read -r line; do [[ "$line" =~ ^-?[0-9]+$ ]] || return 1; done <<<"$out"
  printf '%s\n' "$out"
}

count_keys() {
  local redis names safe odd ttls key ttl lines="" active="" lens devices=0 seats=0 tenants="" n
  redis="$(ctr redis)" || return 1
  [ "$(rcli PING)" = PONG ] || return 1
  names="$(rcli --scan)" || return 1
  names="$(LC_ALL=C sort -u <<<"$names" | sed '/^$/d')"
  # Only a name of plain characters goes back into a command. The gateway writes no other.
  safe="$(LC_ALL=C grep -E '^[A-Za-z0-9._:{}/|-]+$' <<<"$names")"
  odd="$(LC_ALL=C grep -cvE '^[A-Za-z0-9._:{}/|-]*$' <<<"$names")"
  ttls="$(answers PTTL "$safe")" || return 1
  if [ -n "$safe" ]; then
    while IFS=' ' read -r key ttl; do
      [ "$ttl" != -2 ] || continue # gone since the scan
      kind_of "$key"
      if [ "$ttl" = -1 ]; then lines+="$KIND none"$'\n'; else lines+="$KIND expiry"$'\n'; fi
      case "$KIND" in
        dev-active) active+="$key"$'\n' ;;
        pin) tenants+="${key##*\}:}"$'\n' ;;
      esac
    done < <(paste -d ' ' <(printf '%s\n' "$safe") <(printf '%s\n' "$ttls"))
  fi
  lens="$(answers HLEN "${active%$'\n'}")" || return 1
  for n in $lens; do
    [ "$n" -gt 0 ] || continue
    seats=$((seats + 1)) devices=$((devices + n))
  done
  printf '%s' "$lines" | LC_ALL=C sort | uniq -c | while read -r n key ttl; do echo "keys $key $ttl $n"; done
  [ "$odd" -eq 0 ] || echo "keys other unread $odd"
  echo "set seats $seats"
  echo "set devices $devices"
  echo "set tenants $(printf '%s' "$tenants" | LC_ALL=C sort -u | grep -c .)"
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
