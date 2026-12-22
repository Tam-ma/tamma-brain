#!/usr/bin/env bash
# Tests the Lite deploy's failure path with a fake curl, a fake wrangler, a
# fake clock and a fake sleep:
#   deploy/lite/contract-retry.sh   the router contract, run again only on a
#                                   401 "invalid bearer"
#   deploy/lite/record-version.sh   the version a failed deploy goes back to
#   deploy/lite/rollback.sh         roll back, check through the route, and
#                                   say whether the route stays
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
chmod +x "$T/bin/fake-sleep"
reset() { echo 1000 >"$T/clock"; : >"$T/sleeps"; : >"$T/calls"; : >"$T/summary"; rm -f "$T"/n.*; }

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
echo \$(( \$(cat "$T/clock") + \${FAKE_COST:-10} )) >"$T/clock"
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
  out="$(env CONTRACT_RETRY_CLOCK="cat $T/clock" CONTRACT_RETRY_SLEEP="$T/bin/fake-sleep" "$@" \
    bash deploy/lite/contract-retry.sh "$T/contract.log" -- "$T/bin/fake-contract" 2>&1)" || status=$?
  got_sleeps="$(paste -sd' ' "$T/sleeps")"
  printf -- '--- %s (exit %s, %s attempts, sleeps [%s])\n%s\n' "$name" "$status" "$(cat "$T/n.contract")" "$got_sleeps" "$out"
  [ "$status" = "$want" ] || fail "$name: exit $status, want $want"
  [ "$(cat "$T/n.contract")" = "$attempts" ] || fail "$name: $(cat "$T/n.contract") attempts, want $attempts"
  [ "$got_sleeps" = "$sleeps" ] || fail "$name: sleeps [$got_sleeps], want [$sleeps]"
  LAST_OUT="$out"
}

retry "passes at once" 0 1 "" FAKE_DEFAULT=pass
retry "401 invalid bearer, then passes" 0 3 "5 10" FAKE_DEFAULT=pass FAKE_1=bearer FAKE_2=bearer
grep -q '^router contract passed on attempt 3$' <<<"$LAST_OUT" || fail "retry then pass: not said"
[ "$(grep -c '^PASS via router' "$T/contract.log")" = 16 ] || fail "retry then pass: the log is not the last attempt's"
grep -q '^ERASURE_LOG_PROBE t/s-3$' "$T/contract.log" || fail "retry then pass: the erase probe is not the last attempt's"
retry "401 invalid bearer on a later check, then passes" 0 2 "5" FAKE_DEFAULT=pass FAKE_1=bearer-later
retry "another 401 is not retried" 101 1 "" FAKE_DEFAULT=expired
retry "the bearer body with another status is not retried" 101 1 "" FAKE_DEFAULT=bearer-403
retry "a 500 is not retried" 101 1 "" FAKE_DEFAULT=other
retry "two panics are not retried" 101 1 "" FAKE_DEFAULT=two
# Attempts cost 10s: 1000 →1010 +5 →1025 +10 →1045 +20 →1075 +40 →1125
# (past 1120): no more.
retry "still 401 at the bound" 101 5 "5 10 20 40" FAKE_DEFAULT=bearer
grep -q '^::error::router contract: still 401 invalid bearer after 120s (5 attempts)$' <<<"$LAST_OUT" \
  || fail "bound: not said"
# The last wait is cut to what is left of the budget: 1000 →1005 +5 →1015
# +10 →1030 +15 (cut from 20) →1050: nothing left.
retry "the last wait is cut to the budget" 101 4 "5 10 15" FAKE_DEFAULT=bearer FAKE_COST=5 CONTRACT_RETRY_BUDGET=45

# ---------------------------------------------------------------------------
# record-version.sh
# ---------------------------------------------------------------------------
V1=11111111-2222-4333-8444-555555555555
V2=66666666-7777-4888-9999-aaaaaaaaaaaa
R1=bbbbbbbb-cccc-4ddd-8eee-ffffffffffff
cat >"$T/bin/fake-wrangler" <<'EOF'
#!/usr/bin/env bash
echo "▲ [WARNING] Multiple environments are defined" >&2
case "$FAKE_WRANGLER" in
  one) printf '{\n  "id": "d",\n  "versions": [{"version_id": "%s", "percentage": 100}]\n}\n' "$V" ;;
  split) printf '{"versions": [{"version_id": "%s", "percentage": 90}, {"version_id": "x", "percentage": 10}]}\n' "$V" ;;
  none) echo "✘ [ERROR] The Worker tamma-brain-lite has no deployments." >&2; exit 1 ;;
  missing) echo "✘ [ERROR] A request to the Cloudflare API failed. This Worker does not exist on your account. [code: 10007]" >&2; exit 1 ;;
  down) echo "✘ [ERROR] A request to the Cloudflare API failed. Internal error [code: 10013]" >&2; exit 1 ;;
  junk) echo "not json" ;;
esac
EOF
chmod +x "$T/bin/fake-wrangler"
record() { # <name> <want exit> <want stdout> <mode>
  local status=0 out
  out="$(V="$V1" FAKE_WRANGLER="$4" bash deploy/lite/record-version.sh -- "$T/bin/fake-wrangler" deployments status --json 2>"$T/err")" || status=$?
  printf -- '--- record: %s (exit %s) [%s] %s\n' "$1" "$status" "$out" "$(tr '\n' ' ' <"$T/err")"
  [ "$status" = "$2" ] || fail "record $1: exit $status, want $2"
  [ "$out" = "$3" ] || fail "record $1: printed [$out], want [$3]"
}
record "one version at 100%" 0 "$V1" one
record "split traffic: nothing" 0 "" split
record "never deployed: nothing" 0 "" none
record "no such Worker: nothing" 0 "" missing
record "an API failure stops the deploy" 1 "" down
record "not JSON stops the deploy" 1 "" junk

# ---------------------------------------------------------------------------
# rollback.sh
# ---------------------------------------------------------------------------
TOKEN="cf-token-not-in-argv-0123456789"
# The fake curl: logs its argv (one call per line), answers from the
# scenario. Cloudflare API calls are answered per FAKE_<method>_<worker>_
# <what>_<k> or FAKE_<method>_<worker>_<what> ("<status> <body file>"); the
# route checks by FAKE_PROBE_<round>/FAKE_PROBE ("<revoke status> <flows
# file or ->").
cat >"$T/bin/fake-curl" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$T/calls"
method=GET url= out= fmt= data= f=0 header=
while [ \$# -gt 0 ]; do
  case "\$1" in
    -X) method="\$2"; shift 2 ;;
    -o) out="\$2"; shift 2 ;;
    -w) fmt="\$2"; shift 2 ;;
    -d) data="\$2"; shift 2 ;;
    -H) case "\$2" in @*) header="\${2#@}" ;; esac; shift 2 ;;
    --max-time) shift 2 ;;
    -*) case "\$1" in *f*) f=1 ;; esac; shift ;;
    *) url="\$1"; shift ;;
  esac
done
count() { k=\$(( \$(cat "$T/n.\$1" 2>/dev/null || echo 0) + 1 )); echo "\$k" >"$T/n.\$1"; echo "\$k"; }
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
    k=\$(count probe); var="FAKE_PROBE_\$k"; a="\${!var:-\$FAKE_PROBE}"
    printf '%s' "\${a%% *}" ;;
  https://brain.test/v1/lite/flows)
    k=\$(cat "$T/n.probe"); var="FAKE_PROBE_\$k"; a="\${!var:-\$FAKE_PROBE}"
    file="\${a#* }"
    if [ "\$file" = - ]; then [ "\$f" = 1 ] && exit 22; exit 0; fi
    cat "$T/\$file" ;;
  *) echo "unexpected url \$url" >&2; exit 2 ;;
esac
EOF
chmod +x "$T/bin/fake-curl"

echo '{"success":true,"result":{}}' >"$T/ok.json"
echo '{"success":false,"errors":[{"code":10013,"message":"internal"}]}' >"$T/err.json"
echo '{"success":false,"errors":[{"code":10220,"message":"Cannot deploy: secrets have changed. The following secrets have changed: TOKEN_KEYS, WATERMARK_KEY, ADMIN_TOKEN_SHA256"}]}' >"$T/ours.json"
echo '{"success":false,"errors":[{"code":10220,"message":"Cannot deploy: secrets have changed. The following secrets have changed: TOKEN_KEYS, FLOW_RELAY_KEYS"}]}' >"$T/relay.json"
echo '{"success":false,"errors":[{"code":10220,"message":"Cannot deploy: secrets have changed."}]}' >"$T/unnamed.json"
printf '{"success":true,"result":{"deployments":[{"versions":[{"version_id":"%s","percentage":100}]}]}}' "$V1" >"$T/lite-v1.json"
printf '{"success":true,"result":{"deployments":[{"versions":[{"version_id":"%s","percentage":100}]}]}}' "$V2" >"$T/lite-v2.json"
printf '{"success":true,"result":{"deployments":[{"versions":[{"version_id":"%s","percentage":100}]}]}}' "$R1" >"$T/router-r1.json"
echo '{"success":true,"result":[{"name":"TOKEN_KEYS"},{"name":"FLOW_RELAY_KEYS"}]}' >"$T/secrets.json"
echo '{"success":true,"result":[{"name":"TOKEN_KEYS"}]}' >"$T/no-relay.json"
echo '{"channel":"production","seq":36,"packs":{"reference":"2.0.0"}}' >"$T/flows.json"

LITE_OK=(FAKE_POST_tamma_brain_lite_deployments="200 ok.json" FAKE_GET_tamma_brain_lite_deployments="200 lite-v1.json"
         FAKE_GET_tamma_brain_lite_secrets="200 secrets.json")
ROUTER_OK=(FAKE_POST_tamma_brain_router_deployments="200 ok.json" FAKE_GET_tamma_brain_router_deployments="200 router-r1.json")
HEALTHY=(FAKE_PROBE="503 flows.json")

# rb <name> <want exit> <want summary pattern> [env...]
rb() {
  local name="$1" want="$2" pattern="$3"; shift 3
  local status=0 out
  reset; : >"$T/posts"
  out="$(env -i PATH="$PATH" HOME="$HOME" GITHUB_STEP_SUMMARY="$T/summary" \
    CLOUDFLARE_API_TOKEN="$TOKEN" CLOUDFLARE_ACCOUNT_ID=acct CF_API=https://api.test HOST=https://brain.test \
    LITE_SCRIPT=tamma-brain-lite ROUTER_SCRIPT=tamma-brain-router \
    LITE_SECRETS="TOKEN_KEYS WATERMARK_KEY ADMIN_TOKEN_SHA256" \
    LITE_PREV="$V1" ROUTE_LIVE=1 RELAY_KEYS_BEFORE=true \
    ROLLBACK_CURL="$T/bin/fake-curl" ROLLBACK_CLOCK="cat $T/clock" ROLLBACK_SLEEP="$T/bin/fake-sleep" \
    "$@" bash deploy/lite/rollback.sh 2>&1)" || status=$?
  printf -- '--- rollback: %s (exit %s)\n%s\n%s\n' "$name" "$status" "$out" "$(cat "$T/summary")"
  [ "$status" = "$want" ] || fail "rollback $name: exit $status, want $want"
  grep -qE -- "$pattern" "$T/summary" || fail "rollback $name: summary does not match: $pattern"
  if grep -qF -- "$TOKEN" "$T/calls"; then fail "rollback $name: the token was in curl's argv"; fi
  if grep -qF -- "$TOKEN" <<<"$out$(cat "$T/summary")"; then fail "rollback $name: the token was printed"; fi
  LAST_OUT="$out"
}
posted() { grep -c "^$1 $2 " "$T/posts" || true; }

rb "rolled back and checked: route kept" 0 '^### Deploy failed: rolled back, route kept$' \
  "${LITE_OK[@]}" "${HEALTHY[@]}"
grep -qx -- "- rolled back Lite to $V1" "$T/summary" || fail "kept: the summary does not name the version"
grep -q "\"version_id\":\"$V1\",\"percentage\":100" "$T/posts" || fail "kept: did not deploy $V1 at 100%"
[ "$(posted tamma-brain-router deployments)" = 0 ] || fail "kept: rolled back a router it did not deploy"
[ "$(cat "$T/n.probe")" = 3 ] || fail "kept: $(cat "$T/n.probe") check rounds, want 3"

rb "router deployed too: both rolled back" 0 "^- rolled back the router to $R1\$" \
  "${LITE_OK[@]}" "${ROUTER_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV="$R1"

rb "this deploy's secrets changed: forced" 0 '^### Deploy failed: rolled back, route kept$' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_POST_tamma_brain_lite_deployments="409 ours.json" \
  FAKE_POST_tamma_brain_lite_deployments_force="200 ok.json"
[ "$(posted tamma-brain-lite deployments_force)" = 1 ] || fail "forced: no forced deployment"

rb "a relay key changed meanwhile: not put back" 1 'FLOW_RELAY_KEYS changed|could not roll Lite back' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_POST_tamma_brain_lite_deployments="409 relay.json" \
  FAKE_POST_tamma_brain_lite_deployments_force="200 ok.json"
[ "$(posted tamma-brain-lite deployments_force)" = 0 ] || fail "relay: forced anyway"
grep -q 'secret FLOW_RELAY_KEYS changed since' <<<"$LAST_OUT" || fail "relay: not said"

rb "10220 naming no secret: not forced" 1 'could not roll Lite back' \
  "${LITE_OK[@]}" FAKE_POST_tamma_brain_lite_deployments="409 unnamed.json"
[ "$(posted tamma-brain-lite deployments_force)" = 0 ] || fail "unnamed: forced anyway"

rb "rollback refused: route off" 1 "^- could not roll Lite back to $V1\$" \
  "${LITE_OK[@]}" FAKE_POST_tamma_brain_lite_deployments="400 err.json"

rb "a 5xx is tried again" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_POST_tamma_brain_lite_deployments_1="503 err.json" \
  FAKE_POST_tamma_brain_lite_deployments_2="000 -"
[ "$(posted tamma-brain-lite deployments)" = 3 ] || fail "5xx: $(posted tamma-brain-lite deployments) posts, want 3"

rb "still another version after the rollback: route off" 1 'is not .* at 100% after the rollback' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_deployments="200 lite-v2.json"

rb "relay keys gone after the rollback: route off" 1 'FLOW_RELAY_KEYS is not on Lite' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_GET_tamma_brain_lite_secrets="200 no-relay.json"

rb "rollback check fails: route off" 1 'did not pass the check through https://brain.test within 120s' \
  "${LITE_OK[@]}" FAKE_PROBE="401 -"
grep -q "^- rolled back Lite to $V1\$" "$T/summary" || fail "check fails: the rollback is not in the summary"
[ "$(cat "$T/clock")" -le 1125 ] || fail "check fails: the clock ran to $(cat "$T/clock")"

rb "a good round between bad ones is not enough" 1 'did not pass the check' \
  "${LITE_OK[@]}" FAKE_PROBE="503 -" FAKE_PROBE_2="503 flows.json" FAKE_PROBE_3="503 flows.json"

rb "a short blip, then three good rounds" 0 'route kept' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" FAKE_PROBE_1="401 -" FAKE_PROBE_2="503 -"
[ "$(cat "$T/n.probe")" = 5 ] || fail "blip: $(cat "$T/n.probe") rounds, want 5"

rb "first deploy (nothing recorded): route off" 1 'no previous Lite version was recorded' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" LITE_PREV=
[ ! -s "$T/calls" ] || fail "first deploy: called the API"

rb "router deployed, no previous router: Lite back, route off" 1 'no previous router version' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV=
grep -q "^- rolled back Lite to $V1\$" "$T/summary" || fail "no router prev: Lite was not rolled back"

rb "route was off before the run: back, then route off" 1 'the route was not on before this run' \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTE_LIVE=
[ "$(cat "$T/n.probe" 2>/dev/null || echo 0)" = 0 ] || fail "route was off: checked through the route"

rb "router rollback refused: route off" 1 "could not roll the router back to $R1" \
  "${LITE_OK[@]}" "${HEALTHY[@]}" ROUTER_DEPLOYED=1 ROUTER_PREV="$R1" \
  FAKE_POST_tamma_brain_router_deployments="409 ours.json"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all Lite rollback checks passed"
