#!/usr/bin/env bash
# shellcheck disable=SC2016 # many patterns below match a literal $
# Tests the Lite deploy's failure path with a fake curl, gh, wrangler,
# timeout, clock and sleep:
#   deploy/lite/contract-retry.sh   the router contract, run again only on a
#                                   401 "invalid bearer", within its budget
#   deploy/lite/record-version.sh   the clean version a failed deploy goes
#                                   back to
#   deploy/lite/newest-is-active.sh the Hetzner deploy's first step: may Lite's
#                                   secrets be set?
#   deploy/lite/rollback.sh         roll back, check through the route, and
#                                   say whether the route stays
#   deploy/lite/relay-secrets.sh    the relay's secrets, which no Lite deploy
#                                   writes, are still there after each write
set -euo pipefail
cd "$(dirname "$0")/.."

failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
mkdir "$T/bin"

# The fake clock is a file of whole seconds; the fake sleep adds to it.
# shellcheck disable=SC2016 # expanded by the fake sleep, not here
printf '#!/usr/bin/env bash\necho "$1" >>"%s/sleeps"\necho $(( $(cat "%s/clock") + $1 )) >"%s/clock"\n' "$T" "$T" "$T" >"$T/bin/fake-sleep"
# The fake timeout, on the fake clock: timeout --kill-after=<k>s <n>s cmd...
# runs cmd; if the clock moved more than n seconds, it is set back to the
# moment of the kill and the exit is 124. FAKE_TIMEOUT_LATE=1 lets a command
# finish late instead (a timeout that did not bite).
cat >"$T/bin/fake-timeout" <<EOF
#!/usr/bin/env bash
echo "\$2" >>"$T/limits"
n="\${2%s}"; shift 2
start=\$(cat "$T/clock"); status=0
"\$@" || status=\$?
if [ -z "\${FAKE_TIMEOUT_LATE:-}" ] && [ \$(( \$(cat "$T/clock") - start )) -gt "\$n" ]; then
  echo \$(( start + n )) >"$T/clock"; exit 124
fi
exit "\$status"
EOF
chmod +x "$T/bin/fake-sleep" "$T/bin/fake-timeout"
reset() { echo 1000 >"$T/clock"; : >"$T/sleeps"; : >"$T/calls"; : >"$T/summary"; : >"$T/limits"; rm -f "$T"/n.*; }

# ---------------------------------------------------------------------------
# contract-retry.sh
# ---------------------------------------------------------------------------
BEARER='{"code":"unauthorized","message":"unauthorized: invalid bearer"}'
# The fake contract: answer k (counted) per FAKE_<k> or FAKE_DEFAULT; each
# attempt costs FAKE_COST seconds (default 10) on the fake clock.
#   pass                  16 PASS lines, exit 0
#   bearer                fails like run 51113603515 (register: 401 BEARER)
#   bearer-later          passes 3 checks, then 401 BEARER on a later check
#   expired               401, but "bearer expired"
#   bearer-403            BEARER body but status 403
#   other                 a 500 on register
#   two                   two panics, one of them BEARER
cat >"$T/bin/fake-contract" <<EOF
#!/usr/bin/env bash
k=\$(( \$(cat "$T/n.contract" 2>/dev/null || echo 0) + 1 )); echo "\$k" >"$T/n.contract"
var="FAKE_COST_\$k"; cost="\${!var:-\${FAKE_COST:-10}}"
echo \$(( \$(cat "$T/clock") + cost )) >"$T/clock"
var="FAKE_\$k"; a="\${!var:-\$FAKE_DEFAULT}"
panic() { # <label> <body> <left> <right>
  echo "thread 'router_over_http' (3682) panicked at crates/tamma-brain-lite/tests/common/mod.rs:869:5:" >&2
  echo "assertion \\\`left == right\\\` failed: \$1: \$2" >&2
  echo "router_over_http --- FAILED"
  echo "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.21s"
  echo "  left: \$3" >&2
  echo " right: \$4" >&2
  exit 101
}
echo "running 1 test"
case "\$a" in
  pass) for i in \$(seq 1 16); do echo "PASS via router: check \$i"; done
        echo "ERASURE_LOG_PROBE t/s-\$k"; exit 0 ;;
  bearer) panic register '$BEARER' 401 201 ;;
  bearer-later) for i in 1 2 3; do echo "PASS via router: check \$i"; done
                panic "start v2" '$BEARER' 401 200 ;;
  expired) panic register '{"code":"unauthorized","message":"unauthorized: bearer expired"}' 401 201 ;;
  bearer-403) panic register '$BEARER' 403 201 ;;
  other) panic register '{"code":"internal","message":"boom"}' 500 201 ;;
  two) echo "thread 'x' panicked at a.rs:1:1:" >&2; panic register '$BEARER' 401 201 ;;
esac
EOF
chmod +x "$T/bin/fake-contract"

# retry <name> <want exit> <want attempts> <want sleeps> [env...]
retry() {
  local name="$1" want="$2" attempts="$3" sleeps="$4"; shift 4
  local status=0 out got_sleeps
  reset
  out="$(env CONTRACT_RETRY_CLOCK="cat $T/clock" CONTRACT_RETRY_SLEEP="$T/bin/fake-sleep" \
    CONTRACT_RETRY_TIMEOUT="$T/bin/fake-timeout" "$@" \
    bash deploy/lite/contract-retry.sh "$T/contract.log" -- "$T/bin/fake-contract" 2>&1)" || status=$?
  got_sleeps="$(paste -sd' ' "$T/sleeps")"
  printf -- '--- %s (exit %s, %s attempts, sleeps [%s], limits [%s], clock %s)\n%s\n' "$name" "$status" \
    "$(cat "$T/n.contract" 2>/dev/null || echo 0)" "$got_sleeps" "$(paste -sd' ' "$T/limits")" "$(cat "$T/clock")" "$out"
  [ "$status" = "$want" ] || fail "$name: exit $status, want $want"
  [ "$(cat "$T/n.contract" 2>/dev/null || echo 0)" = "$attempts" ] || fail "$name: $(cat "$T/n.contract") attempts, want $attempts"
  [ "$got_sleeps" = "$sleeps" ] || fail "$name: sleeps [$got_sleeps], want [$sleeps]"
  [ "$(cat "$T/clock")" -le $((1000 + ${BUDGET:-120})) ] || fail "$name: ran to $(cat "$T/clock"), past the budget"
  LAST_OUT="$out"
}

retry "passes at once" 0 1 "" FAKE_DEFAULT=pass
grep -qx '120s' "$T/limits" || fail "passes at once: the attempt did not run under a 120s timeout"
retry "401 invalid bearer, then passes" 0 3 "5 10" FAKE_DEFAULT=pass FAKE_1=bearer FAKE_2=bearer
grep -q '^router contract passed on attempt 3$' <<<"$LAST_OUT" || fail "retry then pass: not said"
[ "$(grep -c '^PASS via router' "$T/contract.log")" = 16 ] || fail "retry then pass: the log is not the last attempt's"
grep -q '^ERASURE_LOG_PROBE t/s-3$' "$T/contract.log" || fail "retry then pass: the erase probe is not the last attempt's"
[ "$(paste -sd' ' "$T/limits")" = "120s 105s 85s" ] || fail "retry then pass: limits [$(paste -sd' ' "$T/limits")], want the time left"
retry "401 invalid bearer on a later check, then passes" 0 2 "5" FAKE_DEFAULT=pass FAKE_1=bearer-later
retry "another 401 is not retried" 101 1 "" FAKE_DEFAULT=expired
retry "the bearer body with another status is not retried" 101 1 "" FAKE_DEFAULT=bearer-403
retry "a 500 is not retried" 101 1 "" FAKE_DEFAULT=other
retry "two panics are not retried" 101 1 "" FAKE_DEFAULT=two
# Attempts cost 10s: 1010 +5 1025 +10 1045 +20 1075; 45s left, more than
# the next 40s wait: 1115 (5s left) and the fifth attempt is killed at 1120.
retry "still 401 at the bound: nothing runs past 120s" 124 5 "5 10 20 40" FAKE_DEFAULT=bearer
[ "$(cat "$T/clock")" = 1120 ] || fail "bound: the clock is $(cat "$T/clock"), want 1120"
grep -q 'ran past the 120s budget' <<<"$LAST_OUT" || fail "bound: not said"
# Attempts cost 5s: 1005 +5 1015 +10 1030 +20 1055; 5s left is not more than
# the next 40s wait, so no fifth attempt.
retry "no wait into a spent budget" 101 4 "5 10 20" FAKE_DEFAULT=bearer FAKE_COST=5 BUDGET=60 CONTRACT_RETRY_BUDGET=60
grep -q '^::error::router contract: still 401 invalid bearer after 60s (4 attempts)$' <<<"$LAST_OUT" || fail "spent: not said"
retry "an attempt killed at the budget is not retried" 124 1 "" FAKE_DEFAULT=pass FAKE_COST=500
BUDGET=400 retry "a pass that ends past the budget fails" 124 1 "" FAKE_DEFAULT=pass FAKE_COST=130 FAKE_TIMEOUT_LATE=1 BUDGET=400

# ---------------------------------------------------------------------------
# record-version.sh
# ---------------------------------------------------------------------------
V1=11111111-2222-4333-8444-555555555555
V2=66666666-7777-4888-9999-aaaaaaaaaaaa
R1=bbbbbbbb-cccc-4ddd-8eee-ffffffffffff
FP=0123456789abcdef
# FAKE_STATUS: the deployment status; FAKE_VIEW: the version's bindings.
cat >"$T/bin/fake-wrangler" <<'EOF'
#!/usr/bin/env bash
echo "▲ [WARNING] Multiple environments are defined" >&2
if [ "$1 $2" = "versions view" ]; then
  [ "$3" = "$V" ] && [ "$4" = --json ] || { echo "bad view args: $*" >&2; exit 2; }
  seat='{"type":"plain_text","name":"SEAT_PUBKEYS","text":"seat-2026-11:abc"}'
  fp='{"type":"plain_text","name":"ADMIN_HASH_FP","text":"0123456789abcdef"}'
  sec='{"type":"secret_text","name":"ADMIN_TOKEN_SHA256"}'
  case "$FAKE_VIEW" in
    clean) b="[$seat,$fp,$sec]" ;;
    no-fp) b="[$seat,$sec]" ;;
    contract) b='[{"type":"plain_text","name":"SEAT_PUBKEYS","text":"seat-2026-11:abc, contract-51113603515:def"},'"$fp]" ;;
    no-seat) b="[$fp]" ;;
    two-seat) b="[$seat,$seat,$fp]" ;;
    fail) echo "✘ [ERROR] internal [code: 10013]" >&2; exit 1 ;;
  esac
  printf '{"id":"%s","resources":{"bindings":%s}}\n' "$V" "$b"
  exit 0
fi
[ "$*" = "deployments status --json" ] || { echo "bad args: $*" >&2; exit 2; }
case "$FAKE_STATUS" in
  one) printf '{\n  "id": "d",\n  "versions": [{"version_id": "%s", "percentage": 100}]\n}\n' "$V" ;;
  split) printf '{"versions": [{"version_id": "%s", "percentage": 90}, {"version_id": "x", "percentage": 10}]}\n' "$V" ;;
  none) echo "✘ [ERROR] The Worker tamma-brain-lite has no deployments." >&2; exit 1 ;;
  missing) echo "✘ [ERROR] A request to the Cloudflare API failed. This Worker does not exist on your account. [code: 10007]" >&2; exit 1 ;;
  down) echo "✘ [ERROR] A request to the Cloudflare API failed. Internal error [code: 10013]" >&2; exit 1 ;;
  junk) echo "not json" ;;
esac
EOF
chmod +x "$T/bin/fake-wrangler"
record() { # <name> <want exit> <want stdout> <status> [view [--lite]]
  local status=0 out
  out="$(V="$V1" FAKE_STATUS="$4" FAKE_VIEW="${5:-}" bash deploy/lite/record-version.sh ${6:+"$6"} -- "$T/bin/fake-wrangler" 2>"$T/err")" || status=$?
  printf -- '--- record: %s (exit %s) [%s] %s\n' "$1" "$status" "$out" "$(tr '\n' ' ' <"$T/err")"
  [ "$status" = "$2" ] || fail "record $1: exit $status, want $2"
  [ "$out" = "$3" ] || fail "record $1: printed [$out], want [$3]"
}
record "router: one version at 100%" 0 "$V1" one
record "split traffic: nothing" 0 "" split
record "never deployed: nothing" 0 "" none
record "no such Worker: nothing" 0 "" missing
record "an API failure stops the deploy" 1 "" down
record "not JSON stops the deploy" 1 "" junk
record "Lite: a clean version and its admin fingerprint" 0 "$V1	$FP" one clean --lite
record "Lite: a clean version with no fingerprint" 0 "$V1	" one no-fp --lite
record "Lite: a version still trusting a contract key: nothing" 0 "" one contract --lite
grep -q 'contract-51113603515' "$T/err" || fail "record contract: the key is not named"
record "Lite: no SEAT_PUBKEYS: nothing" 0 "" one no-seat --lite
record "Lite: two SEAT_PUBKEYS: nothing" 0 "" one two-seat --lite
record "Lite: versions view fails: the deploy stops" 1 "" one fail --lite
record "Lite: never deployed: nothing" 0 "" none clean --lite

# ---------------------------------------------------------------------------
# newest-is-active.sh
# ---------------------------------------------------------------------------
# FAKE_ACTIVE: the deployment's versions; FAKE_LIST: the version list. "down"
# fails; "flaky" fails the first time.
cat >"$T/bin/fake-versions" <<EOF
#!/usr/bin/env bash
echo "▲ [WARNING] something" >&2
echo x >>"$T/version-calls"
case "\$*" in
  "deployments status --name w --json") a="\$FAKE_ACTIVE" ;;
  "versions list --name w --json") a="\$FAKE_LIST" ;;
  *) echo "bad args: \$*" >&2; exit 2 ;;
esac
case "\$a" in
  down) echo "internal [code: 10013]" >&2; exit 1 ;;
  missing) echo "This Worker does not exist on your account. [code: 10007]" >&2; exit 1 ;;
  moves*) # another deploy: <first>|<after it>
    a="\${a#moves}"; if [ "\$(wc -l <"$T/version-calls")" -gt 1 ]; then a="\${a#*|}"; else a="\${a%%|*}"; fi ;;
  flaky*) [ "\$(wc -l <"$T/version-calls")" -gt 1 ] || exit 1; a="\${a#flaky}" ;;
esac
printf '%s\n' "\$a"
EOF
chmod +x "$T/bin/fake-versions"
newest() { # <name> <want exit> <want text> <active> <list>
  local status=0 out
  : >"$T/version-calls"
  out="$(FAKE_ACTIVE="$4" FAKE_LIST="$5" NEWEST_SLEEP=true bash deploy/lite/newest-is-active.sh w -- "$T/bin/fake-versions" 2>&1)" || status=$?
  printf -- '--- newest: %s (exit %s) %s\n' "$1" "$status" "$out"
  [ "$status" = "$2" ] || fail "newest $1: exit $status, want $2"
  grep -qF -- "$3" <<<"$out" || fail "newest $1: does not say [$3]"
}
at() { printf '{"versions":[{"version_id":"%s","percentage":%s}]}' "$1" "${2:-100}"; }
v() { printf '{"id":"%s","metadata":{"created_on":"2026-12-26T%s:00.000Z"}}' "$1" "$2"; }
newest "the newest is active" 0 "is active ($V2)" "$(at "$V2")" "[$(v "$V1" 11:00),$(v "$V2" 12:00)]"
newest "the order of the list does not matter" 0 "is active ($V2)" "$(at "$V2")" "[$(v "$V2" 12:00),$(v "$V1" 11:00)]"
newest "after a rollback" 1 "Worker version check did not pass. Activate the intended version and retry." "$(at "$V1")" "[$(v "$V1" 11:00),$(v "$V2" 12:00)]"
newest "split traffic" 1 "Worker version check did not pass. Activate the intended version and retry." "$(at "$V2" 90)" "[$(v "$V2" 12:00)]"
newest "no Worker yet" 0 "no deployment yet" missing down
newest "one failed read is tried again" 0 "is active ($V2)" "flaky$(at "$V2")" "[$(v "$V2" 12:00)]"
newest "Cloudflare cannot be read" 3 "no clear answer" down down
newest "the list cannot be read" 3 "no clear answer" "$(at "$V2")" down
newest "not JSON" 3 "no clear answer" "$(at "$V2")" "no list"
newest "a Lite deploy between the two reads" 0 "is active ($V2)" "moves$(at "$V1")|$(at "$V2")" "[$(v "$V1" 11:00),$(v "$V2" 12:00)]"
newest "a deployment without fields" 3 "no clear answer" '{"versions":[{}]}' "[$(v "$V2" 12:00)]"
newest "a deployment without versions" 3 "no clear answer" '{"versions":[]}' "[$(v "$V2" 12:00)]"
newest "a version without its time" 3 "no clear answer" "$(at "$V1")" "[$(v "$V2" 12:00),{\"id\":\"$V1\"}]"
newest "an empty list" 3 "no clear answer" "$(at "$V2")" "[]"
hw=.github/workflows/deploy-hetzner.yml
[ "$(grep -n 'newest-is-active.sh tamma-brain-lite' "$hw" | cut -d: -f1)" -lt "$(grep -n 'name: Validate inputs and deploy via SSH' "$hw" | cut -d: -f1)" ] \
  || fail "$hw: Lite's version is not checked before the deploy"

# ---------------------------------------------------------------------------
# rollback.sh
# ---------------------------------------------------------------------------
TOKEN="cf-token-not-in-argv-0123456789"
# The fake curl: logs its argv (one call per line), answers from the
# scenario. Cloudflare API calls are answered per FAKE_<method>_<worker>_
# <what>_<k> or FAKE_<method>_<worker>_<what> ("<status> <body file>"); the
# route checks by FAKE_PROBE_<round>/FAKE_PROBE ("<revoke status> <flows
# file or ->"), each request costing FAKE_PROBE_COST seconds (default 0)
# or, if more, its --max-time (exit 28).
cat >"$T/bin/fake-curl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$T/calls"
method=GET url= fmt= data= f=0 header= mt=
while [ \$# -gt 0 ]; do
  case "\$1" in
    -X) method="\$2"; shift 2 ;;
    -o) shift 2 ;;
    -w) fmt="\$2"; shift 2 ;;
    -d) data="\$2"; shift 2 ;;
    -H) case "\$2" in @*) header="\${2#@}" ;; esac; shift 2 ;;
    --max-time) mt="\$2"; shift 2 ;;
    -*) case "\$1" in *f*) f=1 ;; esac; shift ;;
    *) url="\$1"; shift ;;
  esac
done
count() { k=\$(( \$(cat "$T/n.\$1" 2>/dev/null || echo 0) + 1 )); echo "\$k" >"$T/n.\$1"; echo "\$k"; }
spend() {
  c="\${FAKE_PROBE_COST:-0}"
  if [ "\$c" -gt "\$mt" ]; then echo \$(( \$(cat "$T/clock") + mt )) >"$T/clock"; exit 28; fi
  echo \$(( \$(cat "$T/clock") + c )) >"$T/clock"
}
case "\$url" in
  https://api.test/*)
    [ -n "\$header" ] && grep -qx "Authorization: Bearer $TOKEN" "\$header" || { echo "no auth header file" >&2; exit 2; }
    path="\${url#https://api.test/accounts/acct/workers/scripts/}"
    worker="\${path%%/*}"; what="\${path#*/}"; what="\${what%%\?*}"
    case "\$url" in *force=true) what="\$what"_force ;; esac
    [ -z "\$data" ] || printf '%s %s %s\n' "\$worker" "\$what" "\$data" >>"$T/posts"
    key="FAKE_\${method}_\${worker//-/_}_\${what}"; k=\$(count "\$key")
    var="\${key}_\$k"; a="\${!var:-}"; [ -n "\$a" ] || { var="\$key"; a="\${!var:-}"; }
    [ -n "\$a" ] || { echo "no answer for \$key" >&2; exit 2; }
    code="\${a%% *}"; file="\${a#* }"
    if [ "\$code" = 000 ]; then exit 7; fi
    cat "$T/\$file"
    [ -z "\$fmt" ] || printf '\n%s' "\$code" ;;
  https://brain.test/v1/devices/revoke)
    k=\$(count probe); spend; var="FAKE_PROBE_\$k"; a="\${!var:-\$FAKE_PROBE}"
    printf '%s' "\${a%% *}" ;;
  https://brain.test/v1/lite/flows)
    spend; k=\$(cat "$T/n.probe"); var="FAKE_PROBE_\$k"; a="\${!var:-\$FAKE_PROBE}"
    file="\${a#* }"
    if [ "\$file" = - ]; then [ "\$f" = 1 ] && exit 22; exit 0; fi
    cat "$T/\$file" ;;
  *) echo "unexpected url \$url" >&2; exit 2 ;;
esac
EOF
# The fake gh: FAKE_GH_<k> or FAKE_GH is the number of running Hetzner
# deploys, or "fail"; FAKE_GH_API the same for the Flow relay API key
# workflow.
cat >"$T/bin/fake-gh" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$T/gh-calls"
k=\$(( \$(cat "$T/n.gh" 2>/dev/null || echo 0) + 1 )); echo "\$k" >"$T/n.gh"
var="FAKE_GH_\$k"; a="\${!var:-\${FAKE_GH:-0}}"
case "\$*" in *flow-relay-api-key.yml*) a="\${FAKE_GH_API:-0}" ;; esac
[ "\$a" != fail ] || { echo "HTTP 502" >&2; exit 1; }
echo "\$a"
EOF
chmod +x "$T/bin/fake-curl" "$T/bin/fake-gh"

c10220() { # <file> <message>
  jq -nc --arg m "$2" '{success: false, errors: [{code: 10220, message: $m}]}' >"$T/$1"
}
MSG='Cannot deploy: secrets have changed. The following secrets have changed:'
echo '{"success":true,"result":{}}' >"$T/ok.json"
echo '{"success":false,"errors":[{"code":10013,"message":"internal"}]}' >"$T/err.json"
c10220 ours.json "$MSG TOKEN_KEYS, WATERMARK_KEY"
c10220 admin.json "$MSG TOKEN_KEYS, WATERMARK_KEY, ADMIN_TOKEN_SHA256"
c10220 relay.json "$MSG TOKEN_KEYS, FLOW_RELAY_KEYS"
c10220 api-relay.json "$MSG TOKEN_KEYS, FLOW_RELAY_API_KEYS"
c10220 unnamed.json "Cannot deploy: secrets have changed."
c10220 empty-list.json "$MSG "
c10220 gap.json "$MSG TOKEN_KEYS, , WATERMARK_KEY"
c10220 twice.json "$MSG TOKEN_KEYS $MSG FLOW_RELAY_KEYS"
c10220 coded.json "$MSG TOKEN_KEYS [code: 10220]"
jq -nc --arg m "$MSG TOKEN_KEYS" '{success: false, errors: [{code: 10220, message: $m},
  {code: 10220, message: "The following secrets have changed: FLOW_RELAY_KEYS"}]}' >"$T/two-errors.json"
jq -nc --arg m "$MSG TOKEN_KEYS" '{success: false, errors: [{code: 10220, message: $m}, {code: 10021, message: "other"}]}' >"$T/mixed.json"
deployments() { printf '{"success":%s,"result":{"deployments":[{"versions":[{"version_id":"%s","percentage":100}]}]}}' "$2" "$3" >"$T/$1"; }
deployments lite-v1.json true "$V1"
deployments lite-v2.json true "$V2"
deployments lite-v1-unsure.json false "$V1"
deployments router-r1.json true "$R1"
echo '{"success":true,"result":[{"name":"TOKEN_KEYS"},{"name":"FLOW_RELAY_KEYS"}]}' >"$T/secrets.json"
echo '{"success":false,"result":[{"name":"TOKEN_KEYS"},{"name":"FLOW_RELAY_KEYS"}]}' >"$T/secrets-unsure.json"
echo '{"success":true,"result":[{"name":"TOKEN_KEYS"}]}' >"$T/no-relay.json"
echo '{"success":true,"result":[{"name":"TOKEN_KEYS"},{"name":"FLOW_RELAY_KEYS"},{"name":"FLOW_RELAY_API_KEYS"}]}' >"$T/secrets-api.json"
echo '{"success":true,"result":[{"name":"FLOW_RELAY_API_KEYS"}]}' >"$T/api-only.json"
echo '{"channel":"production","seq":36,"packs":{"reference":"2.0.0"}}' >"$T/flows.json"

LITE_OK=(FAKE_POST_tamma_brain_lite_deployments="200 ok.json" FAKE_GET_tamma_brain_lite_deployments="200 lite-v1.json"
         FAKE_GET_tamma_brain_lite_secrets="200 secrets.json")
ROUTER_OK=(FAKE_POST_tamma_brain_router_deployments="200 ok.json" FAKE_GET_tamma_brain_router_deployments="200 router-r1.json")
HEALTHY=(FAKE_PROBE="503 flows.json")
refused() { echo "FAKE_POST_tamma_brain_lite_deployments=409 $1"; }
FORCE_OK="FAKE_POST_tamma_brain_lite_deployments_force=200 ok.json"

# rb <name> <want exit> <want summary pattern> [env...]
rb() {
  local name="$1" want="$2" pattern="$3"; shift 3
  local status=0 out
  reset; : >"$T/posts"; : >"$T/gh-calls"
  out="$(env -i PATH="$PATH" HOME="$HOME" GITHUB_STEP_SUMMARY="$T/summary" \
    CLOUDFLARE_API_TOKEN="$TOKEN" CLOUDFLARE_ACCOUNT_ID=acct CF_API=https://api.test HOST=https://brain.test \
    LITE_SCRIPT=tamma-brain-lite ROUTER_SCRIPT=tamma-brain-router \
    LITE_SECRETS="TOKEN_KEYS WATERMARK_KEY ADMIN_TOKEN_SHA256" \
    LITE_PREV="$V1" LITE_PREV_ADMIN_FP="$FP" ADMIN_FP="$FP" ROUTE_LIVE=1 RELAY_KEYS_BEFORE=true \
    REPO=o/r API_KEY_REPO=o/api GH_TOKEN=gh-token ROLLBACK_GH="$T/bin/fake-gh" \
    ROLLBACK_CURL="$T/bin/fake-curl" ROLLBACK_CLOCK="cat $T/clock" ROLLBACK_SLEEP="$T/bin/fake-sleep" \
    "$@" bash deploy/lite/rollback.sh 2>&1)" || status=$?
  printf -- '--- rollback: %s (exit %s, clock %s)\n%s\n%s\n' "$name" "$status" "$(cat "$T/clock")" "$out" "$(cat "$T/summary")"
  [ "$status" = "$want" ] || fail "rollback $name: exit $status, want $want"
  grep -qE -- "$pattern" "$T/summary" || fail "rollback $name: summary does not match: $pattern"
  if grep -qF -- "$TOKEN" "$T/calls"; then fail "rollback $name: the token was in curl's argv"; fi
  if grep -qF -- "$TOKEN" <<<"$out$(cat "$T/summary")"; then fail "rollback $name: the token was printed"; fi
  [ "$(cat "$T/clock")" -le 1120 ] || fail "rollback $name: the check ran to $(cat "$T/clock"), past 120s"
  LAST_OUT="$out"
}
posted() { grep -c "^$1 $2 " "$T/posts" || true; }
forced() { posted tamma-brain-lite deployments_force; }

rb "rolled back and checked: route kept" 0 '^### Deploy failed: rolled back, route kept$' \
  "${LITE_OK[@]}" "${HEALTHY[@]}"
grep -qx -- "- rolled back Lite to $V1" "$T/summary" || fail "kept: the summary does not name the version"
grep -q "\"version_id\":\"$V1\",\"percentage\":100" "$T/posts" || fail "kept: did not deploy $V1 at 100%"
[ "$(posted tamma-brain-router deployments)" = 0 ] || fail "kept: rolled back a router it did not deploy"
[ "$(cat "$T/n.probe")" = 3 ] || fail "kept: $(cat "$T/n.probe") check rounds, want 3"
[ ! -s "$T/gh-calls" ] || fail "kept: asked GitHub without forcing anything"

rb "router deployed too: both rolled back" 0 "^- rolled back the router to $R1\$" \
  "${LITE_OK[@]}" "${ROUTER_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV="$R1"

# -- forcing past 10220 (review items 1-3) -----------------------------------
rb "this deploy's secrets changed: asked twice, forced once" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK"
[ "$(forced)" = 1 ] || fail "forced: $(forced) forced deployments, want 1"
[ "$(posted tamma-brain-lite deployments)" = 2 ] || fail "forced: $(posted tamma-brain-lite deployments) unforced asks, want 2"
grep -q 'actions/workflows/deploy-hetzner.yml/runs?status=in_progress' "$T/gh-calls" || fail "forced: did not ask about Hetzner deploys"
grep -q '^api repos/o/api/actions/workflows/flow-relay-api-key.yml/runs?status=in_progress' "$T/gh-calls" \
  || fail "forced: did not ask about the Flow relay API key workflow"

rb "the Flow relay API key workflow is running: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK" FAKE_GH_API=1
[ "$(forced)" = 0 ] || fail "api key workflow running: forced"
if grep -q 'until .github/workflows/flow-relay-api-key.yml' <<<"$LAST_OUT"; then fail "api key workflow running: called a 404"; fi
grep -q 'the Flow relay API key workflow is running: it may be rotating FLOW_RELAY_API_KEYS' <<<"$LAST_OUT" \
  || fail "api key workflow running: not said"
rb "GitHub cannot say about the API key workflow (a 404 before it exists): not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK" FAKE_GH_API=fail
[ "$(forced)" = 0 ] || fail "api gh fails: forced"
grep -q "until .github/workflows/flow-relay-api-key.yml is on o/api's main (GitHub answers 404 for it before then), a rollback that needs forcing turns the route off instead" <<<"$LAST_OUT" \
  || fail "api gh fails: the fail-closed reason is not said"
grep -q '^### Deploy failed: route off$' "$T/summary" || fail "api gh fails: the route is not off"
rb "no API key repository given: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK" API_KEY_REPO=
[ "$(forced)" = 0 ] || fail "no api repo: forced"
grep -q 'whether the Flow relay API key workflow is running (no repository given)' <<<"$LAST_OUT" \
  || fail "no api repo: not said"

rb "a Hetzner deploy is running: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK" FAKE_GH=1
[ "$(forced)" = 0 ] || fail "hetzner running: forced"
grep -q 'a Hetzner deploy is running' <<<"$LAST_OUT" || fail "hetzner running: not said"

rb "GitHub cannot say: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "$FORCE_OK" FAKE_GH=fail
[ "$(forced)" = 0 ] || fail "gh fails: forced"

rb "relay key rotated between the two asks: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "FAKE_POST_tamma_brain_lite_deployments_1=409 ours.json" \
  "FAKE_POST_tamma_brain_lite_deployments_2=409 relay.json" "$FORCE_OK"
[ "$(forced)" = 0 ] || fail "rotated between asks: forced"
grep -q 'secret FLOW_RELAY_KEYS changed since' <<<"$LAST_OUT" || fail "rotated between asks: not said"

rb "the second ask deploys: no force" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "FAKE_POST_tamma_brain_lite_deployments_1=409 ours.json" \
  "FAKE_POST_tamma_brain_lite_deployments_2=200 ok.json"
[ "$(forced)" = 0 ] || fail "second ask deploys: forced"

rb "a forced deployment that fails is not sent again" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "FAKE_POST_tamma_brain_lite_deployments_force=503 err.json"
[ "$(forced)" = 1 ] || fail "force 5xx: $(forced) forced deployments, want 1"
rb "a forced deployment with no answer is not sent again" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused ours.json)" "FAKE_POST_tamma_brain_lite_deployments_force=000 -"
[ "$(forced)" = 1 ] || fail "force 000: $(forced) forced deployments, want 1"

rb "a relay key changed: not put back" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused relay.json)" "$FORCE_OK"
[ "$(forced)" = 0 ] || fail "relay: forced anyway"

# A pending FLOW_RELAY_API_KEYS change is never this deploy's: no force, the
# route goes off. Not even if LITE_SECRETS were (wrongly) to name it.
rb "an API relay key changed: not put back, route off" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused api-relay.json)" "$FORCE_OK"
[ "$(forced)" = 0 ] || fail "api relay: forced anyway"
grep -q "secret FLOW_RELAY_API_KEYS changed since the recorded version; it is the flow-store relay's" <<<"$LAST_OUT" \
  || fail "api relay: not said"
grep -q '^### Deploy failed: route off$' "$T/summary" || fail "api relay: the route is not off"
rb "an API relay key named in LITE_SECRETS: still not put back" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused api-relay.json)" "$FORCE_OK" \
  LITE_SECRETS="TOKEN_KEYS WATERMARK_KEY ADMIN_TOKEN_SHA256 FLOW_RELAY_API_KEYS"
[ "$(forced)" = 0 ] || fail "api relay in LITE_SECRETS: forced anyway"
rb "the cells' relay key named in LITE_SECRETS: still not put back" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused relay.json)" "$FORCE_OK" \
  LITE_SECRETS="TOKEN_KEYS WATERMARK_KEY ADMIN_TOKEN_SHA256 FLOW_RELAY_KEYS"
[ "$(forced)" = 0 ] || fail "cells' relay in LITE_SECRETS: forced anyway"

rb "admin hash changed, same fingerprint: forced" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused admin.json)" "$FORCE_OK"
[ "$(forced)" = 1 ] || fail "admin same fp: not forced"
rb "admin hash changed, another fingerprint: not put back" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused admin.json)" "$FORCE_OK" ADMIN_FP=fedcba9876543210
[ "$(forced)" = 0 ] || fail "admin other fp: forced"
grep -q 'ADMIN_TOKEN_SHA256 changed' <<<"$LAST_OUT" || fail "admin other fp: not said"
rb "admin hash changed, fingerprint unknown: not put back" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused admin.json)" "$FORCE_OK" LITE_PREV_ADMIN_FP=
[ "$(forced)" = 0 ] || fail "admin no fp: forced"

for shape in unnamed empty-list gap twice two-errors mixed; do
  rb "10220 shaped '$shape': not forced" 1 'could not roll Lite back' \
    "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused "$shape.json")" "$FORCE_OK"
  [ "$(forced)" = 0 ] || fail "$shape: forced"
done
rb "10220 list with a [code] suffix: forced" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "$(refused coded.json)" "$FORCE_OK"
rb "10220 as a 200: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" "FAKE_POST_tamma_brain_lite_deployments=200 ours.json" "$FORCE_OK"
[ "$(forced)" = 0 ] || fail "10220 as 200: forced"

rb "router 10220: never forced" 1 "could not roll the router back to $R1" \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV="$R1" \
  FAKE_POST_tamma_brain_router_deployments="409 ours.json"
[ "$(posted tamma-brain-router deployments_force)" = 0 ] || fail "router: forced"

rb "rollback refused: route off" 1 "^- could not roll Lite back to $V1\$" \
  "${LITE_OK[@]}" FAKE_POST_tamma_brain_lite_deployments="400 err.json"

rb "an unforced 5xx is tried again" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_POST_tamma_brain_lite_deployments_1="503 err.json" \
  FAKE_POST_tamma_brain_lite_deployments_2="000 -"
[ "$(posted tamma-brain-lite deployments)" = 3 ] || fail "5xx: $(posted tamma-brain-lite deployments) posts, want 3"

# -- verification (review item 6) --------------------------------------------
rb "still another version after the rollback: route off" 1 'is not .* at 100% after the rollback' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_deployments="200 lite-v2.json"
rb "deployments answer without success: route off" 1 'is not .* at 100% after the rollback' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_deployments="200 lite-v1-unsure.json"
rb "relay keys gone after the rollback: route off" 1 'FLOW_RELAY_KEYS is not on Lite' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_secrets="200 no-relay.json"
rb "secrets answer without success: route off" 1 'FLOW_RELAY_KEYS is not on Lite' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_secrets="200 secrets-unsure.json"
rb "API relay keys there before and after: route kept" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" RELAY_API_KEYS_BEFORE=true FAKE_GET_tamma_brain_lite_secrets="200 secrets-api.json"
rb "API relay keys gone after the rollback: route off" 1 'FLOW_RELAY_API_KEYS is not on Lite after the rollback' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" RELAY_API_KEYS_BEFORE=true
grep -q 'run the Flow relay API key workflow to set it again' "$T/summary" || fail "api gone: the fix is not named"
rb "API relay keys there, the cells' gone: route off" 1 'FLOW_RELAY_KEYS is not on Lite' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" RELAY_API_KEYS_BEFORE=true FAKE_GET_tamma_brain_lite_secrets="200 api-only.json"
rb "no API relay keys before: not asked for after" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" RELAY_API_KEYS_BEFORE=false
rb "no relay keys before at all: the secrets are not needed" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" RELAY_KEYS_BEFORE=false FAKE_GET_tamma_brain_lite_secrets="200 no-relay.json"

# -- the check through the route (review item 4) -----------------------------
rb "rollback check fails: route off" 1 'did not pass the check through https://brain.test within 120s' \
  "${LITE_OK[@]}" FAKE_PROBE="401 -"
grep -q "^- rolled back Lite to $V1\$" "$T/summary" || fail "check fails: the rollback is not in the summary"
rb "slow answers: no request runs past 120s" 1 'did not pass the check' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_PROBE_COST=30
grep -qE -- '--max-time (10|[1-9]) ' "$T/calls" || fail "slow: requests not cut to the time left"
rb "a good round between bad ones is not enough" 1 'did not pass the check' \
  "${LITE_OK[@]}" FAKE_PROBE="503 -" FAKE_PROBE_2="503 flows.json" FAKE_PROBE_3="503 flows.json"
rb "a short blip, then three good rounds" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_PROBE_1="401 -" FAKE_PROBE_2="503 -"
[ "$(cat "$T/n.probe")" = 5 ] || fail "blip: $(cat "$T/n.probe") rounds, want 5"

# -- nothing to go back to ----------------------------------------------------
rb "first deploy (nothing recorded): route off" 1 'no clean previous Lite version was recorded' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" LITE_PREV=
[ ! -s "$T/calls" ] || fail "first deploy: called the API"
rb "router deployed, no previous router: Lite back, route off" 1 'no previous router version' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV=
grep -q "^- rolled back Lite to $V1\$" "$T/summary" || fail "no router prev: Lite was not rolled back"
rb "route was off before the run: back, then route off" 1 'the route was not on before this run' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTE_LIVE=
[ "$(cat "$T/n.probe" 2>/dev/null || echo 0)" = 0 ] || fail "route was off: checked through the route"

# ---------------------------------------------------------------------------
# relay-secrets.sh
# ---------------------------------------------------------------------------
# FAKE_SECRETS: the secret list wrangler prints, or "fail".
cat >"$T/bin/fake-wrangler-secrets" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$T/wrangler-calls"
[ "\$*" = "secret list --format json" ] || { echo "unexpected: \$*" >&2; exit 2; }
[ "\$FAKE_SECRETS" != fail ] || { echo "API error" >&2; exit 1; }
printf '%s\n' "\$FAKE_SECRETS"
EOF
chmod +x "$T/bin/fake-wrangler-secrets"
BOTH='[{"name":"TOKEN_KEYS","type":"secret_text"},{"name":"FLOW_RELAY_KEYS","type":"secret_text"},{"name":"FLOW_RELAY_API_KEYS","type":"secret_text"}]'
CELLS='[{"name":"TOKEN_KEYS","type":"secret_text"},{"name":"FLOW_RELAY_KEYS","type":"secret_text"}]'
NONE='[{"name":"TOKEN_KEYS","type":"secret_text"}]'

# rs <name> <want exit> <want output pattern> <cmd> [env...]
rs() {
  local name="$1" want="$2" pattern="$3" cmd="$4"; shift 4
  local status=0 out
  : >"$T/wrangler-calls"
  out="$(env -i PATH="$PATH" "$@" bash deploy/lite/relay-secrets.sh "$cmd" -- "$T/bin/fake-wrangler-secrets" 2>&1)" || status=$?
  printf -- '--- relay-secrets: %s (exit %s)\n%s\n' "$name" "$status" "$out"
  [ "$status" = "$want" ] || fail "relay-secrets $name: exit $status, want $want"
  grep -qE -- "$pattern" <<<"$out" || fail "relay-secrets $name: output does not match: $pattern"
  # Names only: it never sets or deletes a secret.
  [ "$(grep -cv '^secret list --format json$' "$T/wrangler-calls")" = 0 ] || fail "relay-secrets $name: ran more than secret list"
  LAST_OUT="$out"
}
rs "record both" 0 '^RELAY_KEYS_BEFORE=true$' record FAKE_SECRETS="$BOTH"
grep -qx 'RELAY_API_KEYS_BEFORE=true' <<<"$LAST_OUT" || fail "record both: FLOW_RELAY_API_KEYS not recorded"
rs "record the cells' alone" 0 '^RELAY_API_KEYS_BEFORE=false$' record FAKE_SECRETS="$CELLS"
grep -qx 'RELAY_KEYS_BEFORE=true' <<<"$LAST_OUT" || fail "record cells: FLOW_RELAY_KEYS not recorded"
rs "record none" 0 '^RELAY_KEYS_BEFORE=false$' record FAKE_SECRETS="$NONE"
rs "record: the list fails" 1 'could not list' record FAKE_SECRETS=fail
rs "record: the list is not JSON" 1 'not a JSON array' record FAKE_SECRETS='{"error":"x"}'
for bad in '[{}]' '[{"name":null}]' '[{"name":""}]' '[{"name":7}]' '["FLOW_RELAY_KEYS"]' \
           '[{"name":"FLOW_RELAY_KEYS"},{}]' '[{"name":"FLOW_RELAY_KEYS"},null]'; do
  rs "record: an entry without a name ($bad)" 1 'not a JSON array of entries with a name' record FAKE_SECRETS="$bad"
  rs "check: an entry without a name ($bad)" 1 'not a JSON array of entries with a name' check FAKE_SECRETS="$bad" RELAY_KEYS_BEFORE=true
done
rs "record: an empty list" 0 '^RELAY_API_KEYS_BEFORE=false$' record FAKE_SECRETS='[]'
rs "check: both kept" 0 '^$' check FAKE_SECRETS="$BOTH" RELAY_KEYS_BEFORE=true RELAY_API_KEYS_BEFORE=true
rs "check: the API keys dropped" 1 '^::error::FLOW_RELAY_API_KEYS was dropped by this deploy; run the Flow relay API key workflow' \
  check FAKE_SECRETS="$CELLS" RELAY_KEYS_BEFORE=true RELAY_API_KEYS_BEFORE=true
rs "check: the cells' keys dropped" 1 '^::error::FLOW_RELAY_KEYS was dropped by this deploy; run the Hetzner deploy' \
  check FAKE_SECRETS='[{"name":"FLOW_RELAY_API_KEYS"}]' RELAY_KEYS_BEFORE=true RELAY_API_KEYS_BEFORE=true
rs "check: both dropped, both named" 1 'FLOW_RELAY_KEYS was dropped' \
  check FAKE_SECRETS="$NONE" RELAY_KEYS_BEFORE=true RELAY_API_KEYS_BEFORE=true
grep -q 'FLOW_RELAY_API_KEYS was dropped' <<<"$LAST_OUT" || fail "check both dropped: the API keys not named"
rs "check: none there before, none needed" 0 '^$' check FAKE_SECRETS="$NONE" RELAY_KEYS_BEFORE=false RELAY_API_KEYS_BEFORE=false
rs "check: nothing recorded, none needed" 0 '^$' check FAKE_SECRETS="$NONE"
rs "check: the list fails" 1 'could not list' check FAKE_SECRETS=fail RELAY_API_KEYS_BEFORE=true
rs "check: none there before, the list is not read" 0 '^$' check FAKE_SECRETS=fail RELAY_KEYS_BEFORE=false
[ ! -s "$T/wrangler-calls" ] || fail "check none before: listed the secrets"
rs "usage" 2 'usage' write

# guard: a relay secret's name as a key in wrangler.toml, however written.
# g <name> <want exit> <toml>
g() {
  local status=0 out
  printf '%b' "$3" >"$T/w.toml"
  out="$(bash deploy/lite/relay-secrets.sh guard "$T/w.toml" 2>&1)" || status=$?
  printf -- '--- guard: %s (exit %s)\n%s\n' "$1" "$status" "$out"
  [ "$status" = "$2" ] || fail "guard $1: exit $status, want $2"
}
g "bare" 1 '[vars]\nFLOW_RELAY_API_KEYS = "x"\n'
g "indented" 1 '[vars]\n  FLOW_RELAY_KEYS="x"\n'
g "double quoted" 1 '[vars]\n"FLOW_RELAY_API_KEYS" = "x"\n'
g "single quoted" 1 "[vars]\n'FLOW_RELAY_API_KEYS' = 'x'\n"
g "dotted" 1 'vars.FLOW_RELAY_API_KEYS = "x"\n'
g "inline table" 1 'vars = { A = "1", FLOW_RELAY_API_KEYS = "x" }\n'
g "in an env" 1 '[env.staging.vars]\nFLOW_RELAY_KEYS = "x"\n'
if python3 -I -c 'import tomllib' 2>/dev/null; then
  g "escaped (TOML parse)" 1 '[vars]\n"FLOW_\\u0052ELAY_API_KEYS" = "x"\n'
  g "not TOML" 1 '[vars\n'
fi
g "named in a comment and a value only" 0 '# FLOW_RELAY_API_KEYS is set elsewhere\n[vars]\nNOTE = "FLOW_RELAY_KEYS"\nFLOW_RELAY_KEYS_OLD = "x"\n'
out="$(bash deploy/lite/relay-secrets.sh guard crates/tamma-brain-lite-worker/wrangler.toml 2>&1)" || fail "guard: the real wrangler.toml is refused: $out"
rs "guard usage" 2 'usage' guard

# ---------------------------------------------------------------------------
# Nothing in this repository writes the relay's API keys, and the Lite
# deploy's own secrets never include a relay secret.
# ---------------------------------------------------------------------------
writes="$(grep -rnE 'secret (put|delete)[^|]*FLOW_RELAY_API_KEYS|FLOW_RELAY_API_KEYS[[:space:]]*:[[:space:]]*(input|\$)' \
  .github deploy scripts --exclude=test-lite-rollback.sh || true)"
[ -z "$writes" ] || fail "something writes FLOW_RELAY_API_KEYS: $writes"
# Every secret write here is one of the two known ones (a new one must be
# looked at, and added here, by hand): the Hetzner deploy's FLOW_RELAY_KEYS
# and the Lite deploy's own three.
all_writes="$(grep -rnE 'secret[[:space:]]+(put|bulk|delete)|wrangler[^|]*secret[^|]*(put|bulk|delete)' \
  .github deploy scripts --exclude=test-lite-rollback.sh | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#' || true)"
known='^\.github/workflows/deploy-hetzner\.yml:[0-9]+:[[:space:]]*npx --yes wrangler@[0-9.]+ secret bulk \\"\\\$f\\" --name tamma-brain-lite > /dev/null"$|^\.github/workflows/deploy-lite\.yml:[0-9]+:[[:space:]]*\$WRANGLER secret bulk "\$f"$'
others="$(grep -vE "$known" <<<"$all_writes" || true)"
[ -z "$others" ] || fail "an unknown secret write: $others"
[ "$(grep -cE "$known" <<<"$all_writes")" = 2 ] || fail "the two known secret writes were not found: $all_writes"
grep -qF "jq -Rn '{FLOW_RELAY_KEYS: input}'" .github/workflows/deploy-hetzner.yml \
  || fail "deploy-hetzner.yml: the relay bulk file is not FLOW_RELAY_KEYS alone"
# Cloudflare API secret writes (PUT/DELETE on .../secrets): only rollback.sh
# touches /secrets, and only with GET.
api_writes="$(grep -rnE '/secrets' .github deploy scripts --exclude=test-lite-rollback.sh \
  | grep -vE '^[^:]+:[0-9]+:[[:space:]]*#' | grep -vF 'cf GET "$api/$LITE_SCRIPT/secrets"' || true)"
[ -z "$api_writes" ] || fail "a Cloudflare secrets API call besides rollback.sh's GET: $api_writes"
# The API secret's name, or the pieces of it, only where it is read or kept.
mentions="$(grep -rnliE 'relay_api|api_keys' .github deploy scripts --exclude=test-lite-rollback.sh | sort | paste -sd' ' -)"
[ "$mentions" = ".github/workflows/deploy-lite.yml deploy/lite/relay-secrets.sh deploy/lite/rollback.sh" ] \
  || fail "FLOW_RELAY_API_KEYS (or a piece of it) is named in an unexpected place: $mentions"
# The deploy records the relay secrets, checks them after both writes, and
# guards wrangler.toml.
wf=.github/workflows/deploy-lite.yml
[ "$(grep -cE '^[[:space:]]*had=\$\(bash \.\./\.\./deploy/lite/relay-secrets\.sh record -- \$WRANGLER\)$' "$wf")" = 1 ] \
  || fail "$wf: relay-secrets.sh record is not called once"
[ "$(grep -cE '^[[:space:]]*bash \.\./\.\./deploy/lite/relay-secrets\.sh check -- \$WRANGLER$' "$wf")" = 2 ] \
  || fail "$wf: relay-secrets.sh check is not called after both writes"
[ "$(grep -cE '^[[:space:]]*bash \.\./\.\./deploy/lite/relay-secrets\.sh guard wrangler\.toml$' "$wf")" = 1 ] \
  || fail "$wf: relay-secrets.sh guard is not called"
grep -qE '^[[:space:]]*echo "\$had" >> "\$GITHUB_ENV"$' "$wf" || fail "$wf: the record is not kept in GITHUB_ENV"
grep -qE '^[[:space:]]*API_KEY_REPO: Tam-ma/tamma$' "$wf" || fail "$wf: the rollback is not told the API key repository"
lite_secrets="$(sed -n 's/^[[:space:]]*LITE_SECRETS:[[:space:]]*//p' .github/workflows/deploy-lite.yml)"
[ -n "$lite_secrets" ] || fail "deploy-lite.yml: no LITE_SECRETS"
case " $lite_secrets " in *" FLOW_RELAY_KEYS "* | *" FLOW_RELAY_API_KEYS "*)
  fail "deploy-lite.yml: LITE_SECRETS names a relay secret: $lite_secrets" ;; esac
bulk="$(grep -nE "'\{TOKEN_KEYS: " .github/workflows/deploy-lite.yml || true)"
[ -n "$bulk" ] || fail "deploy-lite.yml: the secret bulk file was not found"
if grep -q FLOW_RELAY <<<"$bulk"; then fail "deploy-lite.yml: the secret bulk file sets a relay secret"; fi
# shellcheck disable=SC2016 # the pattern matches a literal $api
for f in deploy/lite/contract-retry.sh deploy/lite/newest-is-active.sh deploy/lite/record-version.sh deploy/lite/relay-secrets.sh deploy/lite/rollback.sh; do
  if grep -nE 'secret[[:space:]]+(put|bulk|delete)|/secrets' "$f" | grep -vE '^[0-9]+:[[:space:]]*#|cf GET "\$api/\$LITE_SCRIPT/secrets"'; then
    fail "$f may write a secret"
  fi
done

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all Lite rollback checks passed"
