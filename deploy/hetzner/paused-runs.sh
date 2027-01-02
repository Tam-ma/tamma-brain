#!/usr/bin/env bash
# Prints how many runs each Elsa cell pool holds, before a deploy recreates
# its cells. Counts only: never an id, a name or a payload.
#
#   paused-runs.sh <compose file> <pool>...
#
# For each pool, three lines:
#
#   paused runs: <pool> <N>     runs waiting on a bookmark (a client step, a
#                               person, a timer or their children)
#   running runs: <pool> <N>    runs Elsa has not suspended (executing or pending)
#   runs needing a newer engine: <pool> <N>
#                               of both, those the image being deployed cannot
#                               carry on: its cells answer them with 409
#                               needs_newer_cell and leave them as they are
#
# or "unknown" in place of the first two numbers when the pool's database
# cannot be read (no container yet, a timeout, an unexpected answer), and in
# place of the third also when one open run cannot be read or the image's
# engine is not listed below. It always exits 0: a count never stops a deploy.
# Two questions a pool, each at most 30s: SIGTERM after 25s, SIGKILL 5s later
# (PAUSED_RUNS_TIMEOUT and PAUSED_RUNS_KILL_AFTER, as <N>s, change them for
# tests). The second is asked only when the first was answered.
#
# A run is a root workflow instance: sub-flows and fan-out children are
# instances under it, and a run that waits for them is counted once. The
# table is Elsa 3.5.3's "Elsa"."WorkflowInstances", the same in every image
# listed below (all on Elsa 3.5.3, none with a migration of its own for it):
# "Status" and "SubStatus" are the WorkflowStatus / WorkflowSubStatus enums
# stored as text.
#
# "Data" is the run's state as JSON text, not compressed (Elsa's default). The
# cell stores the engine a run needs in its properties, on a root run the
# highest of its own flow and every flow pinned under it; a run without one
# needs engine 1.
#
# psql runs inside the pool's Postgres container over its local socket, as the
# container's own POSTGRES_USER on POSTGRES_DB: no password anywhere, and the
# query goes in on stdin, in a read-only transaction.
set -uo pipefail

# The engine of each published tamma-elsa image (BrainEngine.ApiVersion at its
# commit). An image does not say it before it runs. Add a line with each new
# cell image: the test wants one for every image CI checks, and whole-pool
# moves refuse any target image not listed here.
engine_of() {
  case "$1" in
  65fa001) echo 1 ;;
  dff2ab5) echo 12 ;;
  bb8d481) echo 16 ;;
  f7aced7) echo 20 ;;
  a24fdbf) echo 21 ;;
  b1bd00b) echo 22 ;;
  4f6b6f9) echo 23 ;;
  314d8b4) echo 24 ;;
  cc645aa) echo 25 ;;
  bf98df1) echo 25 ;;
  c9dc5e4) echo 25 ;;
  6ddd6c0) echo 25 ;;
  7b9904a) echo 27 ;;
  a9aad36) echo 29 ;;
  f246727) echo 29 ;;
  esac
}

# The same images by their full commit. A full commit must be one of these: the same first seven
# characters alone are not the approved image.
full_commits="
65fa001f8d9cfbd868404bae371100c8ccb54d69
dff2ab5ed336880477e2033610aaa42bda6e875c
bb8d481e5946790b64e170b0e479a75145fe9fc2
f7aced72938783ac2b9826079d9153ef82cc7425
a24fdbf5207358e7d1f5a5f11c785cebaf75d4fe
b1bd00b58e694f33dee2095dd48989dbf701ebd2
4f6b6f9468dbb936f2e470b3015cbe4481b123b3
314d8b447a6da450bcc60770ff0710b01c5e3918
cc645aa04196f7bb8e343ff1253e04238c34acfd
bf98df12b493211a82e3fe437d4501e81a611873
c9dc5e4a3c40d6edc0e7fff998dd8f7feed92bcf
6ddd6c0feb22758234daa322f442d2be3559a416
7b9904a13ccd3f97ef3648b87f1e6db6c467d0d9
a9aad36f6abba0a01efd943c667fa50d15798d24
f2467278282cf4e98f2c6a87ac831cf4182735e1
"

# engine_of_ref <image-ref>: the engine of a sha-<commit> image ref, or nothing.
engine_of_ref() {
  if [[ "$1" =~ :sha-([0-9a-f]{7})([0-9a-f]{33})?$ ]]; then
    if [ -n "${BASH_REMATCH[2]}" ] && [[ "$full_commits" != *$'\n'"${BASH_REMATCH[1]}${BASH_REMATCH[2]}"$'\n'* ]]; then return 0; fi
    engine_of "${BASH_REMATCH[1]}"
  fi
}

# --engine-of <image-ref>: prints the approved engine number for a listed
# sha-<commit> image ref, or empty when unlisted/unknown.
if [ "${1:-}" = "--engine-of" ]; then
  engine_of_ref "${2:-}"
  exit 0
fi

compose_file="${1:?usage: paused-runs.sh <compose file> <pool>...}"
shift

# Kept on one line: the test compares it.
limit="${PAUSED_RUNS_TIMEOUT:-25s}" kill_after="${PAUSED_RUNS_KILL_AFTER:-5s}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=25s
[[ "$kill_after" =~ ^[0-9]{1,3}s$ ]] || kill_after=5s
# One line, one count per field; spaces, tabs and CRs only around a field.
answer=$'^[ \t\r]*([0-9]{1,9})[ \t\r]*[|][ \t\r]*([0-9]{1,9})[ \t\r]*$'

SQL='select count(*) filter (where "SubStatus" = '\''Suspended'\''), count(*) filter (where "SubStatus" <> '\''Suspended'\'') from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null;'

# newer_sql <engine>: the open runs that need a newer one, and those whose
# state, or the properties in it, is not a JSON object, or whose state is
# missing (a state with no properties at all needs engine 1). PostgreSQL reads no \u0000 out of
# JSON, so it is taken out first, after each escaped backslash (which may stand
# before the text u0000); neither is in what is read here. A state that is still
# not JSON fails the question.
newer_sql() {
  # shellcheck disable=SC1003 # the SQL has backslashes in quotes, and escapes no quote
  printf '%s' 'select count(*) filter (where case when engine ~ '\''^[0-9]{1,9}$'\'' then engine::int > '"$1"' else false end), count(*) filter (where kind is distinct from '\''object'\'' or props <> '\''object'\'') from (select json_typeof(state) as kind, json_typeof(state -> '\''properties'\'') as props, state -> '\''properties'\'' ->> '\''Tamma:BrainCell:RequiresEngine'\'' as engine from (select replace(replace("Data", '\''\\'\'', '\''//'\''), '\''\u0000'\'', '\'' '\'')::json as state from "Elsa"."WorkflowInstances" where "Status" = '\''Running'\'' and "ParentWorkflowInstanceId" is null) states) open_runs;'
}

# engine_of is defined above so --engine-of works without a compose file.

# image_engine <pool>: the engine of the image the .env next to the compose
# file gives the pool's cells, or nothing.
image_engine() {
  local pool name image
  pool="$(tr '[:lower:]' '[:upper:]' <<<"$1")"
  for name in "TAMMA_ELSA_${pool}_IMAGE" TAMMA_ELSA_SERVER_IMAGE; do
    image="$(grep -m1 "^$name=" "$(dirname "$compose_file")/.env" 2>/dev/null | cut -d= -f2-)"
    [ -n "$image" ] && break
  done
  engine_of_ref "$image"
}

# ask <pool> <SQL>: the answer of the pool's database, or nothing.
ask() {
  # shellcheck disable=SC2016 # the container expands its own POSTGRES_USER and POSTGRES_DB
  printf '%s\n' "$2" | timeout --kill-after="$kill_after" "$limit" docker compose -f "$compose_file" exec -T \
    -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=15000' \
    "elsa-$1-db" sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
    2>/dev/null
}

for pool in "$@"; do
  paused=unknown running=unknown newer=unknown
  if [[ "$pool" =~ ^[a-z0-9]+$ ]]; then
    out="$(ask "$pool" "$SQL")" || out=""
    if [[ "$out" =~ $answer ]]; then
      paused="${BASH_REMATCH[1]}" running="${BASH_REMATCH[2]}"
      engine="$(image_engine "$pool")"
      if [ -n "$engine" ]; then
        out="$(ask "$pool" "$(newer_sql "$engine")")" || out=""
        # The second number: runs that cannot be read. Any makes it unknown.
        if [[ "$out" =~ $answer ]] && [ "${BASH_REMATCH[2]}" -eq 0 ]; then newer="${BASH_REMATCH[1]}"; fi
      fi
    fi
  else
    pool="<invalid>"
  fi
  echo "paused runs: $pool $paused"
  echo "running runs: $pool $running"
  echo "runs needing a newer engine: $pool $newer"
done
exit 0
