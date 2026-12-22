#!/usr/bin/env bash
# After a failed or cancelled Lite deploy: put Lite (and the router, if this
# run deployed it) back on the versions that served before the run, check
# them through the route, and say whether the route can stay.
#
#   rollback.sh     exit 0: rolled back and checked, keep the route
#                   exit 1: turn the route off (and say why)
#
# Env:
#   LITE_PREV, ROUTER_PREV   the versions recorded before the run (empty: none)
#   ROUTER_DEPLOYED=1        this run started the router deploy
#   ROUTE_LIVE=1             the route was on before this run
#   RELAY_KEYS_BEFORE=true   Lite had FLOW_RELAY_KEYS before this run
#   LITE_SCRIPT, ROUTER_SCRIPT   the Worker names
#   LITE_SECRETS             the secrets this deploy sets on Lite (space
#                            separated): the only ones a rollback may put back
#   HOST                     https://brain.tamma.dev
#   CLOUDFLARE_API_TOKEN, CLOUDFLARE_ACCOUNT_ID
#
# A Worker version carries its secrets, so deploying the recorded version
# puts back the secrets "Set Lite secrets" changed, and its SEAT_PUBKEYS,
# which never held this run's contract key. Cloudflare refuses such a
# deployment (code 10220) and names every secret changed since; it is forced
# only when each one is a secret this deploy sets. Anything else (a relay key
# the Hetzner deploy rotated meanwhile) is not put back: the route goes off.
#
# Tests: ROLLBACK_CURL (curl), ROLLBACK_CLOCK (date +%s), ROLLBACK_SLEEP
# (sleep), ROLLBACK_CHECK_BUDGET (120), ROLLBACK_CHECK_INTERVAL (5),
# CF_API (the Cloudflare API base).
set -uo pipefail

CURL="${ROLLBACK_CURL:-curl}"
clock="${ROLLBACK_CLOCK:-date +%s}"
nap="${ROLLBACK_SLEEP:-sleep}"
budget="${ROLLBACK_CHECK_BUDGET:-120}"
interval="${ROLLBACK_CHECK_INTERVAL:-5}"
api="${CF_API:-https://api.cloudflare.com/client/v4}/accounts/${CLOUDFLARE_ACCOUNT_ID:-}/workers/scripts"
summary="${GITHUB_STEP_SUMMARY:-/dev/null}"
CF_STATUS=000
CF_BODY=
UUID_RE='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'

# The token goes in a header file (0600), never in argv.
tmp="$(umask 077; mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
(umask 077; printf 'Authorization: Bearer %s\n' "${CLOUDFLARE_API_TOKEN:-}" >"$tmp/auth")

done_lines=()
off() {
  echo "::error::$1; route off"
  {
    echo "### Deploy failed: route off"
    for l in ${done_lines[@]+"${done_lines[@]}"}; do echo "- $l"; done
    echo "- $1"
  } >>"$summary"
  exit 1
}

# cf METHOD URL [BODY]: sets CF_STATUS and CF_BODY.
cf() {
  local out
  if [ -n "${3:-}" ]; then
    out="$($CURL -sS --max-time 30 -X "$1" -H @"$tmp/auth" -H 'content-type: application/json' \
      -d "$3" -w '\n%{http_code}' "$2")" || out=$'\n000'
  else
    out="$($CURL -sS --max-time 30 -X "$1" -H @"$tmp/auth" -w '\n%{http_code}' "$2")" || out=$'\n000'
  fi
  CF_STATUS="${out##*$'\n'}"
  CF_BODY="${out%$'\n'*}"
}

# post_deployment NAME BODY [?force=true]: sets CF_STATUS and CF_BODY.
# A deployment of a version that is already live changes nothing, so a
# transport error or a 5xx is tried again (3 tries).
post_deployment() {
  local try
  for try in 1 2 3; do
    cf POST "$api/$1/deployments${3:-}" "$2"
    case "$CF_STATUS" in 000 | 5*) [ "$try" = 3 ] || { $nap 2; continue; } ;; esac
    break
  done
}

ok_answer() { [ "${CF_STATUS:0:1}" = 2 ] && jq -e '.success == true' <<<"$1" >/dev/null 2>&1; }
errors_of() { jq -c '[.errors[]? | {code, message}]' <<<"$1" 2>/dev/null || echo "(no JSON)"; }

# roll_back NAME VERSION [SECRET...]: deploy VERSION at 100%, putting back
# the named secrets (and no other) if they changed since VERSION.
roll_back() {
  local name="$1" version="$2"; shift 2
  local allowed=" $* " body out changed s
  body="$(jq -nc --arg v "$version" \
    '{strategy: "percentage", versions: [{version_id: $v, percentage: 100}],
      annotations: {"workers/message": "Rollback after a failed deploy"}}')"
  post_deployment "$name" "$body"
  out="$CF_BODY"
  if ok_answer "$out"; then return 0; fi
  changed="$(jq -r '[.errors[]? | select(.code == 10220) | .message][0] // empty' <<<"$out" 2>/dev/null)"
  if [ -z "$changed" ] || [[ "$changed" != *"The following secrets have changed:"* ]]; then
    echo "$name: rollback to $version refused (HTTP $CF_STATUS): $(errors_of "$out")"
    return 1
  fi
  changed="${changed#*The following secrets have changed:}"
  changed="${changed% \[code: 10220\]}"
  while IFS= read -r s; do
    s="${s//[[:space:]]/}"
    [ -n "$s" ] || continue
    if [[ "$allowed" != *" $s "* ]]; then
      echo "$name: secret $s changed since $version and this deploy does not set it; not putting it back"
      return 1
    fi
  done < <(tr ',' '\n' <<<"$changed")
  echo "$name: the secrets this deploy set go back to $version's:$changed"
  post_deployment "$name" "$body" "?force=true"
  out="$CF_BODY"
  if ok_answer "$out"; then return 0; fi
  echo "$name: forced rollback to $version refused (HTTP $CF_STATUS): $(errors_of "$out")"
  return 1
}

# serving NAME VERSION: the latest deployment is VERSION at 100%.
serving() {
  cf GET "$api/$1/deployments"
  [ "${CF_STATUS:0:1}" = 2 ] && jq -e --arg v "$2" \
    '.result.deployments[0].versions == [{version_id: $v, percentage: 100}]' <<<"$CF_BODY" >/dev/null 2>&1
}

[[ "${LITE_PREV:-}" =~ $UUID_RE ]] || off "no previous Lite version was recorded (first deploy?), nothing to roll back to"
if [ "${ROUTER_DEPLOYED:-}" = 1 ] && ! [[ "${ROUTER_PREV:-}" =~ $UUID_RE ]]; then
  # Lite still goes back; the route cannot stay on a router nobody checked.
  # shellcheck disable=SC2086 # one word per secret name
  roll_back "$LITE_SCRIPT" "$LITE_PREV" ${LITE_SECRETS:-} && done_lines+=("rolled back Lite to $LITE_PREV")
  off "the router was deployed and no previous router version was recorded"
fi

# shellcheck disable=SC2086 # one word per secret name
roll_back "$LITE_SCRIPT" "$LITE_PREV" ${LITE_SECRETS:-} || off "could not roll Lite back to $LITE_PREV"
done_lines+=("rolled back Lite to $LITE_PREV")
echo "rolled back Lite to $LITE_PREV"
if [ "${ROUTER_DEPLOYED:-}" = 1 ]; then
  roll_back "$ROUTER_SCRIPT" "$ROUTER_PREV" || off "could not roll the router back to $ROUTER_PREV"
  done_lines+=("rolled back the router to $ROUTER_PREV")
  echo "rolled back the router to $ROUTER_PREV"
fi

serving "$LITE_SCRIPT" "$LITE_PREV" || off "Lite's deployment is not $LITE_PREV at 100% after the rollback"
if [ "${ROUTER_DEPLOYED:-}" = 1 ]; then
  serving "$ROUTER_SCRIPT" "$ROUTER_PREV" || off "the router's deployment is not $ROUTER_PREV at 100% after the rollback"
fi
if [ "${RELAY_KEYS_BEFORE:-false}" = true ]; then
  cf GET "$api/$LITE_SCRIPT/secrets"
  { [ "${CF_STATUS:0:1}" = 2 ] && jq -e 'any(.result[]?; .name == "FLOW_RELAY_KEYS")' <<<"$CF_BODY" >/dev/null 2>&1; } \
    || off "FLOW_RELAY_KEYS is not on Lite after the rollback (run the Hetzner deploy to set it again)"
fi

[ "${ROUTE_LIVE:-}" = 1 ] || off "the route was not on before this run"

# The previous versions, through the route: the router answers (an
# unauthenticated revoke is 503 from the router, 401 from Hetzner) and Lite
# serves its flow versions. Three good rounds in a row, within the budget.
deadline=$(( $($clock) + budget ))
streak=0
rounds=0
last=""
while :; do
  rounds=$((rounds + 1))
  code="$($CURL -s -o /dev/null --max-time 10 -w '%{http_code}' -X POST "$HOST/v1/devices/revoke" \
    -H 'content-type: application/json' -d '{"device_id":"gate"}')" || code=000
  flows="$($CURL -fsS --max-time 10 "$HOST/v1/lite/flows" 2>/dev/null)" || flows=""
  if [ "$code" = 503 ] && jq -e '.channel == "production" and .packs.reference != null' <<<"$flows" >/dev/null 2>&1; then
    streak=$((streak + 1))
    if [ "$streak" -ge 3 ]; then break; fi
  else
    streak=0
    last="revoke probe $code, flows ${flows:-(no answer)}"
  fi
  left=$(( deadline - $($clock) ))
  if [ "$left" -le 0 ]; then
    off "the rolled-back versions did not pass the check through $HOST within ${budget}s ($rounds rounds; last: ${last:-none})"
  fi
  [ "$interval" -le "$left" ] || interval="$left"
  $nap "$interval"
done

echo "the rolled-back versions answer through $HOST ($rounds rounds)"
{
  echo "### Deploy failed: rolled back, route kept"
  for l in ${done_lines[@]+"${done_lines[@]}"}; do echo "- $l"; done
  echo "- checked through $HOST: the router answers and Lite serves its flow versions"
} >>"$summary"
exit 0
