#!/usr/bin/env bash
# After a failed or cancelled Lite deploy: put Lite (and the router, if this
# run deployed it) back on the versions that served before the run, check
# them through the route, and say whether the route can stay. The rule: a
# rollback never leaves production worse than the route off. In doubt, the
# route goes off.
#
#   rollback.sh     exit 0: rolled back and checked, keep the route
#                   exit 1: turn the route off (and say why)
#
# Env:
#   LITE_PREV, ROUTER_PREV   the versions recorded before the run (empty: none;
#                            record-version.sh records only a clean one)
#   LITE_PREV_ADMIN_FP       LITE_PREV's ADMIN_HASH_FP var (empty: unknown)
#   ADMIN_FP                 the fingerprint of this run's ADMIN_TOKEN_SHA256
#   ROUTER_DEPLOYED=1        this run started the router deploy
#   ROUTE_LIVE=1             the route was on before this run
#   RELAY_KEYS_BEFORE=true   Lite had FLOW_RELAY_KEYS before this run
#   RELAY_API_KEYS_BEFORE=true   Lite had FLOW_RELAY_API_KEYS before this run
#   LITE_SCRIPT, ROUTER_SCRIPT   the Worker names
#   LITE_SECRETS             the secrets this deploy sets on Lite (space
#                            separated): the only ones a rollback may put back
#   HOST                     https://brain.tamma.dev
#   CLOUDFLARE_API_TOKEN, CLOUDFLARE_ACCOUNT_ID
#   GH_TOKEN, REPO           to see whether the Hetzner deploy is running
#   API_KEY_REPO             the repository of the "Flow relay API key"
#                            workflow (.github/workflows/flow-relay-api-key.yml),
#                            to see whether it is running (unset: no force)
#
# A Worker version carries its secrets, so deploying the recorded version
# puts back its secrets. Cloudflare refuses that (code 10220) and names the
# secrets changed since; the deployment is forced only when:
#   * the answer is exactly one 10220 error naming a non-empty list of
#     secrets, each one this deploy sets; the relay's FLOW_RELAY_KEYS (the
#     Hetzner deploy's) and FLOW_RELAY_API_KEYS (the API key workflow's) are
#     never this deploy's, whatever LITE_SECRETS says;
#   * ADMIN_TOKEN_SHA256 is not among them, unless the recorded version's
#     admin fingerprint is this run's (the same value goes back: erasures
#     keep working);
#   * no Hetzner deploy (it alone writes FLOW_RELAY_KEYS) and no API key
#     workflow (it alone writes FLOW_RELAY_API_KEYS) is running, and a fresh
#     refusal, asked right after that check, still names only those.
# A forced deployment is sent once, never again.
#
# Tests: ROLLBACK_CURL (curl), ROLLBACK_GH (gh), ROLLBACK_CLOCK (date +%s),
# ROLLBACK_SLEEP (sleep), ROLLBACK_CHECK_BUDGET (120),
# ROLLBACK_CHECK_INTERVAL (5), CF_API (the Cloudflare API base).
set -uo pipefail

CURL="${ROLLBACK_CURL:-curl}"
GH="${ROLLBACK_GH:-gh}"
clock="${ROLLBACK_CLOCK:-date +%s}"
nap="${ROLLBACK_SLEEP:-sleep}"
budget="${ROLLBACK_CHECK_BUDGET:-120}"
interval="${ROLLBACK_CHECK_INTERVAL:-5}"
api="${CF_API:-https://api.cloudflare.com/client/v4}/accounts/${CLOUDFLARE_ACCOUNT_ID:-}/workers/scripts"
summary="${GITHUB_STEP_SUMMARY:-/dev/null}"
UUID_RE='^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
MARK='The following secrets have changed:'
CF_STATUS=000
CF_BODY=
CHANGED=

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

ok_answer() { [ "${CF_STATUS:0:1}" = 2 ] && jq -e '.success == true' <<<"$CF_BODY" >/dev/null 2>&1; }
errors_of() { jq -c '[.errors[]? | {code, message}]' <<<"$CF_BODY" 2>/dev/null || echo "(no JSON)"; }

# deploy_unforced NAME BODY: one deployment that Cloudflare refuses if a
# secret changed, so a transport error or a 5xx is safe to try again (3
# tries). Sets CF_STATUS and CF_BODY.
deploy_unforced() {
  local try
  for try in 1 2 3; do
    cf POST "$api/$1/deployments" "$2"
    case "$CF_STATUS" in 000 | 5*) [ "$try" = 3 ] || { $nap 2; continue; } ;; esac
    break
  done
}

# changed_secrets: CF_BODY must be exactly one error, code 10220, whose
# message names the changed secrets once, as a non-empty comma separated
# list of secret names. Sets CHANGED (space separated); fails otherwise.
changed_secrets() {
  local msg list s n
  CHANGED=
  [ "${CF_STATUS:0:1}" = 4 ] || return 1
  jq -e '(.errors | type == "array" and length == 1) and .errors[0].code == 10220
         and (.errors[0].message | type == "string")' <<<"$CF_BODY" >/dev/null 2>&1 || return 1
  msg="$(jq -r '.errors[0].message' <<<"$CF_BODY")"
  n="$(grep -o -F "$MARK" <<<"$msg" | wc -l | tr -d ' ')"
  [ "$n" = 1 ] || return 1
  list="${msg#*"$MARK"}"
  list="${list% \[code: 10220\]}"
  [[ "$list" =~ ^[[:space:]]*[A-Za-z_][A-Za-z0-9_]*([[:space:]]*,[[:space:]]*[A-Za-z_][A-Za-z0-9_]*)*[[:space:]]*$ ]] || return 1
  for s in $(tr ',' ' ' <<<"$list"); do CHANGED="$CHANGED $s"; done
  CHANGED="${CHANGED# }"
  [ -n "$CHANGED" ]
}

# allowed NAME SECRETS...: every secret in CHANGED may go back.
allowed() {
  local name="$1"; shift
  local ok=" $* " s
  for s in $CHANGED; do
    case "$s" in
      FLOW_RELAY_KEYS | FLOW_RELAY_API_KEYS)
        echo "$name: secret $s changed since the recorded version; it is the flow-store relay's, never this deploy's: not putting it back"
        return 1 ;;
    esac
    if [[ "$ok" != *" $s "* ]]; then
      echo "$name: secret $s changed since the recorded version and this deploy does not set it; not putting it back"
      return 1
    fi
    if [ "$s" = ADMIN_TOKEN_SHA256 ] && { [ -z "${LITE_PREV_ADMIN_FP:-}" ] || [ "${LITE_PREV_ADMIN_FP}" != "${ADMIN_FP:-}" ]; }; then
      echo "$name: ADMIN_TOKEN_SHA256 changed and the recorded version's admin hash is not this run's (or unknown): admin erasures would fail on it"
      return 1
    fi
  done
}

# running_none REPO WORKFLOW WHAT SECRET: no WORKFLOW run is in progress in
# REPO. Returns 1 if one is, 2 if GitHub could not say (no repository, an
# error such as a 404 for a workflow not on the default branch, or junk).
running_none() {
  local n
  [ -n "$1" ] || { echo "could not ask GitHub whether $3 is running (no repository given)"; return 2; }
  n="$($GH api "repos/$1/actions/workflows/$2/runs?status=in_progress" --jq '.total_count' 2>/dev/null)" \
    || { echo "could not ask GitHub whether $3 is running"; return 2; }
  [[ "$n" =~ ^[0-9]+$ ]] || { echo "could not ask GitHub whether $3 is running"; return 2; }
  [ "$n" = 0 ] || { echo "$3 is running: it may be rotating $4"; return 1; }
}

# writers_idle: neither writer of the relay's secrets is running. Fails
# closed: in doubt, nothing is forced (and the route goes off).
writers_idle() {
  local s=0
  running_none "${REPO:-}" deploy-hetzner.yml "a Hetzner deploy" FLOW_RELAY_KEYS || return 1
  running_none "${API_KEY_REPO:-}" flow-relay-api-key.yml "the Flow relay API key workflow" FLOW_RELAY_API_KEYS || s=$?
  if [ "$s" = 2 ]; then
    echo "not forcing: until .github/workflows/flow-relay-api-key.yml is on ${API_KEY_REPO:-the API key repository}'s main (GitHub answers 404 for it before then), a rollback that needs forcing turns the route off instead"
  fi
  [ "$s" = 0 ]
}

# roll_back NAME VERSION [SECRET...]: deploy VERSION at 100%.
roll_back() {
  local name="$1" version="$2"; shift 2
  local body
  body="$(jq -nc --arg v "$version" \
    '{strategy: "percentage", versions: [{version_id: $v, percentage: 100}],
      annotations: {"workers/message": "Rollback after a failed deploy"}}')"
  deploy_unforced "$name" "$body"
  ok_answer && return 0
  if ! changed_secrets; then
    echo "$name: rollback to $version refused (HTTP $CF_STATUS): $(errors_of)"
    return 1
  fi
  allowed "$name" "$@" || return 1
  writers_idle || return 1
  # Asked again right before forcing: what changed may have changed.
  deploy_unforced "$name" "$body"
  ok_answer && return 0
  if ! changed_secrets; then
    echo "$name: rollback to $version refused on the second ask (HTTP $CF_STATUS): $(errors_of)"
    return 1
  fi
  allowed "$name" "$@" || return 1
  echo "$name: the secrets this deploy set go back to $version's: $CHANGED"
  cf POST "$api/$name/deployments?force=true" "$body"
  ok_answer && return 0
  echo "$name: forced rollback to $version refused (HTTP $CF_STATUS): $(errors_of); not sent again"
  return 1
}

# serving NAME VERSION: the latest deployment is VERSION at 100%.
serving() {
  cf GET "$api/$1/deployments"
  ok_answer && jq -e --arg v "$2" \
    '.result.deployments[0].versions == [{version_id: $v, percentage: 100}]' <<<"$CF_BODY" >/dev/null 2>&1
}

[[ "${LITE_PREV:-}" =~ $UUID_RE ]] || off "no clean previous Lite version was recorded (first deploy?), nothing to roll back to"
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

serving "$LITE_SCRIPT" "$LITE_PREV" || off "Lite's deployment is not $LITE_PREV at 100% after the rollback (or the API did not say)"
if [ "${ROUTER_DEPLOYED:-}" = 1 ]; then
  serving "$ROUTER_SCRIPT" "$ROUTER_PREV" || off "the router's deployment is not $ROUTER_PREV at 100% after the rollback (or the API did not say)"
fi
# The relay's secrets are not this deploy's: each one Lite had must still be there.
relay_secrets=()
[ "${RELAY_KEYS_BEFORE:-false}" != true ] || relay_secrets+=("FLOW_RELAY_KEYS:run the Hetzner deploy")
[ "${RELAY_API_KEYS_BEFORE:-false}" != true ] || relay_secrets+=("FLOW_RELAY_API_KEYS:run the Flow relay API key workflow")
if [ "${#relay_secrets[@]}" -gt 0 ]; then
  cf GET "$api/$LITE_SCRIPT/secrets"
  for r in "${relay_secrets[@]}"; do
    { ok_answer && jq -e --arg n "${r%%:*}" 'any(.result[]?; .name == $n)' <<<"$CF_BODY" >/dev/null 2>&1; } \
      || off "${r%%:*} is not on Lite after the rollback, or the API did not say (${r#*:} to set it again)"
  done
fi

[ "${ROUTE_LIVE:-}" = 1 ] || off "the route was not on before this run"

# The previous versions, through the route: the router answers (an
# unauthenticated revoke is 503 from the router, 401 from Hetzner) and Lite
# serves its flow versions. Three good rounds in a row, each one ending
# within the budget; no request may run past it.
deadline=$(( $($clock) + budget ))
streak=0
rounds=0
last="none"
while :; do
  left=$(( deadline - $($clock) ))
  [ "$left" -gt 1 ] || off "the rolled-back versions did not pass the check through $HOST within ${budget}s ($rounds rounds; last: $last)"
  per=$(( left / 2 )); [ "$per" -le 10 ] || per=10
  rounds=$((rounds + 1))
  code="$($CURL -s -o /dev/null --max-time "$per" -w '%{http_code}' -X POST "$HOST/v1/devices/revoke" \
    -H 'content-type: application/json' -d '{"device_id":"gate"}')" || code=000
  flows="$($CURL -fsS --max-time "$per" "$HOST/v1/lite/flows" 2>/dev/null)" || flows=""
  if [ "$(( deadline - $($clock) ))" -lt 0 ]; then
    off "the rolled-back versions did not pass the check through $HOST within ${budget}s (round $rounds ended past it)"
  fi
  if [ "$code" = 503 ] && jq -e '.channel == "production" and .packs.reference != null' <<<"$flows" >/dev/null 2>&1; then
    streak=$((streak + 1))
    if [ "$streak" -ge 3 ]; then break; fi
  else
    streak=0
    last="revoke probe $code, flows ${flows:-(no answer)}"
  fi
  left=$(( deadline - $($clock) ))
  wait_s="$interval"; [ "$wait_s" -le "$left" ] || wait_s="$left"
  [ "$wait_s" -le 0 ] || $nap "$wait_s"
done

echo "the rolled-back versions answer through $HOST ($rounds rounds)"
{
  echo "### Deploy failed: rolled back, route kept"
  for l in ${done_lines[@]+"${done_lines[@]}"}; do echo "- $l"; done
  echo "- checked through $HOST: the router answers and Lite serves its flow versions"
} >>"$summary"
exit 0
