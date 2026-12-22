#!/usr/bin/env bash
# Prints how many runs each Elsa cell pool holds, before a deploy recreates
# its cells. Counts only: never an id, a name or a payload.
#
#   paused-runs.sh <compose file> <pool>...
#
# For each pool, two lines:
#
#   paused runs: <pool> <N>     runs waiting on a bookmark (a client step, a
#                               person, a timer or their children)
#   running runs: <pool> <N>    runs Elsa has not suspended (executing or pending)
#
# or "unknown" in place of both numbers when the pool's database cannot be
# read (no container yet, a timeout, an unexpected answer). It always exits 0:
# a count never stops a deploy. Each pool gets at most 30s: SIGTERM after 25s,
# SIGKILL 5s later (PAUSED_RUNS_TIMEOUT and PAUSED_RUNS_KILL_AFTER, as <N>s,
# change them for tests).
#
# A run is a root workflow instance: sub-flows and fan-out children are
# instances under it, and a run that waits for them is counted once. The
# table is Elsa 3.5.3's "Elsa"."WorkflowInstances", the same in sha-65fa001 and
# sha-dff2ab5 (both on Elsa 3.5.3 with no migration of their own): "Status" and
# "SubStatus" are the WorkflowStatus / WorkflowSubStatus enums stored as text.
#
# psql runs inside the pool's Postgres container over its local socket, as the
# container's own POSTGRES_USER on POSTGRES_DB: no password anywhere, and the
# query goes in on stdin, in a read-only transaction.
set -uo pipefail

compose_file="${1:?usage: paused-runs.sh <compose file> <pool>...}"
shift

# Kept on one line: the test compares it.
limit="${PAUSED_RUNS_TIMEOUT:-25s}" kill_after="${PAUSED_RUNS_KILL_AFTER:-5s}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=25s
[[ "$kill_after" =~ ^[0-9]{1,3}s$ ]] || kill_after=5s
# One line, one count per field; spaces, tabs and CRs only around a field.
answer=$'^[ \t\r]*([0-9]{1,9})[ \t\r]*[|][ \t\r]*([0-9]{1,9})[ \t\r]*$'

SQL='select count(*) filter (where "SubStatus" = '\''Suspended'\''), count(*) filter (where "SubStatus" <> '\''Suspended'\'') from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null;'

for pool in "$@"; do
  paused=unknown running=unknown
  if [[ "$pool" =~ ^[a-z0-9]+$ ]]; then
    # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
    out="$(printf '%s\n' "$SQL" | timeout --kill-after="$kill_after" "$limit" docker compose -f "$compose_file" exec -T \
      -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=15000' \
      "elsa-$pool-db" sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
      2>/dev/null)" || out=""
    if [[ "$out" =~ $answer ]]; then
      paused="${BASH_REMATCH[1]}" running="${BASH_REMATCH[2]}"
    fi
  else
    pool="<invalid>"
  fi
  echo "paused runs: $pool $paused"
  echo "running runs: $pool $running"
done
exit 0
