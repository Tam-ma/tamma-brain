#!/usr/bin/env bash
# Checks the Elsa cells after a deploy and prints one line per cell.
#
# Reads lines on stdin, one per cell, tab-separated:
#
#   <service> <TAB> <pool> <TAB> <image> <TAB> <reads store: 1 or 0>
#     <TAB> <base64 of GET /internal/brain/v1/health>
#     <TAB> <base64 of GET /internal/brain/v1/manifest, or empty>
#
# The deploy workflow collects them on the host. The bodies are base64 so
# any byte survives the trip. A field that is "-" is empty (read would
# merge two tabs); an empty body means the request failed.
#
# Health, from BrainCellEndpoints.Health in Tam-ma/tamma:
#   {"ready":bool,"pool":..,"cell_id":..,"pack_version":..,"protocol_version":..,
#    "flows":{"channel":..,"seq":..,"commit":..,"checked_at":..,"last_failure":..},
#    "reason":..   (only when not ready)}
# Images up to sha-65fa001 have no "flows" in their health. For those, the
# manifest's "flow_store" (same fields) is used if the workflow fetched it.
#
# A cell fails when its health is not JSON or it is not ready. When it
# reports a flow store (flows or flow_store), it also fails on a missing seq
# or a last failure. A cell in a pool that reads the store must report one.
# Exits 1 if any cell failed or none was given. Needs jq.
set -euo pipefail

hint="To go back, set the pool's previous image tag and deploy."
decode() { jq -cn --arg b "$1" '$b | @base64d | fromjson | select(type == "object")' 2>/dev/null || true; }

failed=0
count=0
while IFS=$'\t' read -r service pool image reads_store health_b64 manifest_b64 || [ -n "${service:-}" ]; do
  [ -n "$service" ] || continue
  for f in pool image reads_store health_b64 manifest_b64; do
    if [ "${!f:-}" = "-" ]; then printf -v "$f" '%s' ""; fi
  done
  count=$((count + 1))
  image="${image:-unknown}"

  health=""
  if [ -n "${health_b64:-}" ]; then health="$(decode "$health_b64")"; fi
  if [ -z "$health" ]; then
    echo "$service pool=${pool:-?} image=$image health: no JSON answer"
    echo "::error title=Elsa cell health::$service did not answer GET /internal/brain/v1/health with JSON. $hint"
    failed=1
    continue
  fi
  manifest="{}"
  if [ -n "${manifest_b64:-}" ]; then manifest="$(decode "$manifest_b64")"; fi
  if [ -z "$manifest" ]; then manifest="{}"; fi

  result="$(jq -r --arg service "$service" --arg image "$image" --arg reads "${reads_store:-0}" \
    --argjson manifest "$manifest" '
    (if (.flows | type) == "object" then .flows
     elif ($manifest.flow_store | type) == "object" then $manifest.flow_store
     else null end) as $store
    | "\($service) cell_id=\(.cell_id // "?") pool=\(.pool // "?") ready=\(.ready) image=\($image) "
      + (if (.flows | type) == "object" then "flows=\(.flows | tojson)"
         else "flows: not reported (old image)"
              + (if $store != null then "; manifest flow_store=\($store | tojson)" else "" end)
         end),
      ([ (if .ready != true then "not ready (reason: \(.reason // "none given"))" else empty end),
         (if $store != null then
            (if $store.seq == null then "no flows from the flow store (no seq)" else empty end),
            (if $store.last_failure != null then "last read of the flow store failed: \($store.last_failure)" else empty end)
          elif $reads == "1" then "reports no flow store"
          else empty end)
       ] | join("; "))
  ' <<<"$health")"
  # Two lines: what to print, then the problems (empty, so dropped by $(...)).
  line="${result%%$'\n'*}"
  problems=""
  if [[ "$result" == *$'\n'* ]]; then problems="${result#*$'\n'}"; fi
  echo "$line"
  if [ -n "$problems" ]; then
    echo "::error title=Elsa cell health::$service: $problems. $hint"
    failed=1
  fi
done

if [ "$count" -eq 0 ]; then
  echo "::error title=Elsa cell health::no Elsa cells to check"
  exit 1
fi
exit "$failed"
