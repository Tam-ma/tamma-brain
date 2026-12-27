#!/usr/bin/env bash
# Checks the Elsa cells after a deploy and prints one line per cell.
#
#   cell-health-check.sh [--pending-ok] <service>=<pool>... < rows
#
# The arguments are the cells the compose file lists; each must have
# exactly one row. Rows come on stdin, one per cell, seven tab-separated
# fields, none empty ("-" stands for an empty one):
#
#   <service> <pool> <image> <digest of the image the container runs>
#   <reads store: 1 or 0>
#   <base64 of GET /internal/brain/v1/health, or ->
#   <base64 of GET /internal/brain/v1/manifest, or ->
#
# The deploy workflow collects them on the host (it has no jq). The bodies
# are base64 so any byte survives the trip.
#
# Health, from BrainCellEndpoints.Health in Tam-ma/tamma:
#   {"ready":bool,"pool":..,"cell_id":..,"pack_version":..,"protocol_version":..,
#    "flows":{"channel":..,"seq":..,"commit":..,"checked_at":..,"last_failure":..},
#    "reason":..   (only when not ready)}
# Images up to sha-65fa001 have no "flows" in their health and no
# "flow_store" in their manifest. Some later ones have only the manifest's
# "flow_store" (same fields), which is used when health has no "flows".
#
# Only these fields are printed: cell_id, pool, ready, reason, the image,
# its digest (only as sha256:<64 hex>, else "unknown"; never a failure),
# and the store's channel, seq, commit, checked_at and last_failure. A value
# that is not a string, number, boolean or null prints as <its type>.
#
# A cell fails when it has no row or more than one, its health is not JSON
# or names another cell or pool, or it is not ready. When it reports a flow store it also fails on a
# missing seq or a last failure; in a pool that reads the store it must
# report one. Any malformed or unexpected row fails too. Needs jq.
#
# A cell that reports a flow store with no checked_at (null or missing) has
# not finished its first store check yet: it serves from its database index
# and is ready, and checked_at is set once that check ends, normally seconds
# after the start. That fails the cell too, unless --pending-ok is given:
# then such a cell is printed as waiting and, if nothing else is wrong with
# any cell, the script exits 3 instead of 1 (0 when no cell is waiting), so
# the deploy can ask again. A cell with any other problem fails either way.
set -euo pipefail

hint="To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
err() { echo "::error title=Elsa cell health::$1"; failed=1; }
decode() { jq -cn --arg b "$1" '$b | @base64d | fromjson | select(type == "object")' 2>/dev/null || true; }

pending_ok=0
if [ "${1-}" = "--pending-ok" ]; then pending_ok=1; shift; fi
failed=0
pending=0
if [ "$#" -eq 0 ]; then
  err "no Elsa cells to check"
  exit 1
fi
expected=" "
for entry in "$@"; do expected+="${entry%%=*}=${entry#*=} "; done
seen=" "

n=0
while IFS= read -r row || [ -n "$row" ]; do
  n=$((n + 1))
  [ -n "$row" ] || continue
  IFS=$'\t' read -r -a f <<<"$row"
  if [ "${#f[@]}" -ne 7 ] || [[ ! "${f[4]}" =~ ^[01]$ ]] || [[ ! "${f[0]}" =~ ^[a-z0-9-]+$ ]]; then
    err "a collected row is malformed (row $n, ${#f[@]} of 7 fields). $hint"
    continue
  fi
  service="${f[0]}" pool="${f[1]}" image="${f[2]}" digest="${f[3]}" reads_store="${f[4]}" health_b64="${f[5]}" manifest_b64="${f[6]}"
  [[ "$digest" =~ ^sha256:[0-9a-f]{64}$ ]] || digest="unknown"
  want_pool="$(sed -n "s/.* $service=\([^ ]*\) .*/\1/p" <<<"$expected")"
  if [ -z "$want_pool" ]; then
    err "a collected row is for $service, not an expected cell. $hint"
    continue
  fi
  if [[ "$seen" == *" $service "* ]]; then
    err "$service: reported more than once. $hint"
    continue
  fi
  seen+="$service "
  if [ "$pool" != "$want_pool" ]; then
    err "$service: collected as pool $pool, expected $want_pool. $hint"
    continue
  fi
  [ "$image" != "-" ] || image="unknown"

  health=""
  if [ "$health_b64" != "-" ]; then health="$(decode "$health_b64")"; fi
  if [ -z "$health" ]; then
    echo "$service pool=$pool image=$image digest=$digest health: no JSON answer"
    err "$service did not answer GET /internal/brain/v1/health with JSON. $hint"
    continue
  fi
  manifest=""
  if [ "$manifest_b64" != "-" ]; then manifest="$(decode "$manifest_b64")"; fi
  [ -n "$manifest" ] || manifest="{}"

  result="$(jq -r --arg service "$service" --arg pool "$pool" --arg image "$image" --arg digest "$digest" --arg reads "$reads_store" \
    --argjson manifest "$manifest" '
    # A printable scalar, or <its type>.
    def v: if type == "string" then .[0:200] | gsub("[^ -~]"; "?")
           elif type == "number" or type == "boolean" or type == "null" then .
           else "<\(type)>" end;
    def s: v | if type == "string" then . else tojson end;
    def store: {channel, seq, commit, checked_at, last_failure} | map_values(v);
    (if (.flows | type) == "object" then .flows | store
     elif ($manifest.flow_store | type) == "object" then $manifest.flow_store | store
     else null end) as $store
    | "\($service) cell_id=\(.cell_id | s) pool=\(.pool | s) ready=\(.ready | s)"
      + (if has("reason") then " reason=\(.reason | s)" else "" end)
      + " image=\($image | s) digest=\($digest) "
      + (if (.flows | type) == "object" then "flows=\($store | tojson)"
         else "flows: not reported (old image)"
              + (if $store != null then "; manifest flow_store=\($store | tojson)" else "" end)
         end),
      (if $store != null and $store.checked_at == null then "1" else "0" end),
      ([ (if .cell_id != $service or .pool != $pool
          then "reports cell_id \(.cell_id | s), pool \(.pool | s)" else empty end),
         (if .ready != true then "not ready (reason: \(if .reason == null then "none given" else .reason | s end))" else empty end),
         (if $store != null then
            (if $store.seq == null then "no flows from the flow store (no seq)" else empty end),
            (if $store.last_failure != null then "last read of the flow store failed: \($store.last_failure | s)" else empty end)
          elif $reads == "1" then "reports no flow store"
          else empty end)
       ] | join("; "))
  ' <<<"$health")"
  # Three lines: what to print, whether the first store check is pending,
  # then the other problems (empty, so dropped by $(...)).
  echo "${result%%$'\n'*}"
  rest="${result#*$'\n'}"
  waiting="${rest%%$'\n'*}"
  problems=""
  if [[ "$rest" == *$'\n'* ]]; then problems="${rest#*$'\n'}"; fi
  first_check="the first flow store check has not finished (no checked_at)"
  if [ -n "$problems" ]; then
    if [ "$waiting" = 1 ]; then problems+="; $first_check"; fi
    err "$service: $problems. $hint"
  elif [ "$waiting" = 1 ]; then
    if [ "$pending_ok" = 1 ]; then
      echo "$service: waiting: $first_check"
      pending=1
    else
      err "$service: $first_check. $hint"
    fi
  fi
done

for entry in $expected; do
  service="${entry%%=*}"
  if [[ "$seen" != *" $service "* ]]; then
    err "$service: no answer was collected. $hint"
  fi
done
if [ "$failed" -eq 0 ] && [ "$pending" -eq 1 ]; then exit 3; fi
exit "$failed"
