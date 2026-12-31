#!/usr/bin/env bash
# Fast stub + structural tests for PR A (whole-pool cell move):
# - bash -n & shellcheck on all move scripts
# - embedded Python syntax checks (compile only, no Docker or DB)
# - Point 1: fix-forward image change during phase=reopening re-closes & stops cleanly, skipping only backup/DB
# - Point 2: interrupted restore / reset_empty (DB_STATE set) refuses upgrade; allows finishing restore/reset_empty
# - Point 3: every background process under deploy.lock closes FD 9 (9>&-), verified live with flock
# - Point 4: per-run staging upload (.stage-<op>-<attempt>), never overwrites shared files or running script outside lock
# - Point 5: failed/empty ssh cat of deploy-cells.txt fails deploy; explicit NONE sets empty CELLS & POOLS_SKIPPED
#
# usage: test-upgrade-cell-pool.sh [moves|open-runs]
#   open-runs: the cases about open runs and the step that opens the pool (O); moves: all others; without a part: both.
#   What comes before the first move is quick and runs in each part.
set -euo pipefail
cd "$(dirname "$0")/.."
part="${1:-all}"
case "$part" in all|moves|open-runs) ;; *) echo "usage: $0 [moves|open-runs]" >&2; exit 2 ;; esac

upgrade="deploy/hetzner/upgrade-cell-pool.sh"
remote="deploy/hetzner/run-pool-move-remote.sh"
invoke="deploy/hetzner/invoke-pool-move.sh"
pins="deploy/hetzner/apply-pool-pins.sh"
roll="deploy/hetzner/roll-cells.sh"
rehearse="tests/cell-upgrade/rehearse.sh"
wf=".github/workflows/deploy-hetzner.yml"
compose="deploy/docker-compose.cells.yml"
failures=0
failed="$(mktemp)" # a line for each failure, so one inside $(...) counts, too
fail() { echo "FAIL: $1" >&2; echo x >> "$failed"; failures=$((failures + 1)); }

# 1. Syntax, shellcheck & embedded Python compile checks
# The scripts and this suite can be read by the oldest bash at hand, too: on a Mac that is 3.2.
old_bash="$(for b in $(type -ap bash) /bin/bash; do if [ -x "$b" ]; then "$b" -c 'printf "%d%03d %s\n" "${BASH_VERSINFO[0]}" "${BASH_VERSINFO[1]}" "$1"' _ "$b"; fi; done | sort -n | head -n1 | cut -d' ' -f2-)"
for f in "$upgrade" "$remote" "$invoke" "$pins" "$roll" "$rehearse" deploy/hetzner/backup-stores.sh scripts/test-upgrade-cell-pool.sh scripts/test-roll-cells.sh; do
  "$old_bash" -n "$f" || fail "$old_bash can't read $f"
done
for f in "$upgrade" "$remote" "$invoke" "$pins" "$roll" "$rehearse" deploy/hetzner/backup-stores.sh; do
  bash -n "$f" || fail "bash -n failed on $f"
  if command -v shellcheck >/dev/null 2>&1; then
    shellcheck -s bash "$f" || fail "shellcheck failed on $f"
  elif [ -n "${CI:-}" ]; then fail "shellcheck is not installed: in CI it has to check $f"; fi
done
python3 - "$upgrade" "$rehearse" <<'PY' || fail "embedded Python syntax check failed"
import re, sys
for path in sys.argv[1:]:
    text = open(path, encoding="utf-8").read()
    for i, m in enumerate(re.finditer(r"python3 -c '([^']*)'", text), 1):
        compile(m.group(1), f"{path}:inline#{i}", "exec")
PY

# The rehearsal sends one start twice. Past the time the gateway keeps the answer, that time is the reason it gives.
PYTHONPATH=tests/cell-upgrade python3 -B - <<'PY' || fail "the rehearsal's repeated start gives the wrong reason"
import re

import driver

config = open("crates/tamma-brain-server/src/config.rs", encoding="utf-8").read()
kept = re.search(r"const IDEMPOTENCY_TTL_MS: u64 = (\d+) \* 60_000;", config)
assert kept and driver.START_ANSWER_KEPT_S == int(kept.group(1)) * 60
fault = driver.repeated_start_fault
assert fault(True, True, 60) is None and fault(True, True, 840) is None
assert "different run_id" in fault(False, True, 840)
for same in (True, False):
    late = fault(same, True, 840.4)
    assert "14.0 min after" in late and "too slow" in late and "different run_id" not in late
assert "delivers_changes" in fault(True, False, 60)
PY

# 2. Structural wiring in compose & deploy-hetzner.yml
grep -q 'path: ./pool-desktop.env' "$compose" || fail "compose missing optional pool-desktop.env"
grep -q 'path: ./pool-saas.env' "$compose"    || fail "compose missing optional pool-saas.env"
grep -q 'required: false' "$compose"          || fail "compose env_file missing required: false"
if grep -q 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED' "$compose"; then fail "compose must not add RESUME_UNCLAIMED directly"; fi
if grep -q 'TAMMA_MIGRATE_ONLY' "$compose" "$upgrade" "$wf"; then fail "migrate-only hook must stay out of PR A"; fi
if grep -q 'docker events' "$upgrade"; then fail "upgrade-cell-pool.sh must not use docker events"; fi
if grep -q '\.sha256' "$upgrade"; then fail "upgrade-cell-pool.sh must not create .sha256 files"; fi
if grep -qE 'ops\.log|record_op|lookup_op|claim_op|SUPERSEDED_' "$upgrade"; then fail "upgrade-cell-pool.sh must not keep ops.log ledger helpers"; fi
if grep -q 'mktemp.*tok' "$remote" "$upgrade"; then fail "admin token must never be written to disk"; fi
if grep 'invoke-pool-move\.sh' "$wf" | grep -q 'GITHUB_RUN_ATTEMPT:-1' || grep -q 'GITHUB_RUN_ATTEMPT:-1' "$invoke"; then fail "missing GITHUB_RUN_ATTEMPT must count as retry, never default to 1"; fi
grep -q 'RUN_ATTEMPT' "$remote"                                            || fail "run-pool-move-remote.sh must pass RUN_ATTEMPT"
grep -q 'deploy\.lock' "$upgrade"                                          || fail "upgrade-cell-pool.sh missing deploy.lock"
grep -q 'deploy\.lock' "$wf"                                               || fail "deploy-hetzner.yml missing deploy.lock"
grep -q 'Another deploy, backup, or cell move is still running' "$wf" || fail "deploy-hetzner.yml missing lock message"
grep -q 'SAVED_ELSA_TAG_DESKTOP:' "$wf"                                    || fail "deploy-hetzner.yml missing SAVED_ELSA_TAG_DESKTOP"
grep -q 'need >= 2\.24\.0' "$wf"                                           || fail "deploy-hetzner.yml Compose preflight not >= 2.24.0"
grep -q 'pool_upgrade_accept_unclean_stop:' "$wf"                          || fail "deploy-hetzner.yml missing accept_unclean_stop"
grep -q 'pool_upgrade_accept_unexpected_runs:' "$wf"                       || fail "deploy-hetzner.yml missing accept_unexpected_runs"
grep -q 'invoke-pool-move.sh' "$wf"                                        || fail "deploy-hetzner.yml does not call invoke-pool-move.sh"
grep -q 'apply-pool-pins.sh' "$wf"                                         || fail "deploy-hetzner.yml does not call apply-pool-pins.sh"
grep -q 'POOLS_SKIPPED' "$wf"                                              || fail "deploy-hetzner.yml missing POOLS_SKIPPED"
grep -q 'unexpected-runs.sh' "$invoke"                                     || fail "invoke-pool-move.sh missing unexpected-runs.sh upload"
grep -q '9>&-' deploy/hetzner/unexpected-runs.sh                           || fail "unexpected-runs.sh missing 9>&-"
# Round 6 Point 6: stuck-runs.sh must run only once at end of deploy-hetzner.yml (no duplicate block).
[ "$(grep -c 'bash stuck-runs\.sh docker-compose\.cells\.yml desktop saas' "$wf")" -eq 1 ] \
  || fail "deploy-hetzner.yml has duplicate stuck-runs.sh block"

# The rehearsal's refusal cases and the list they are checked against agree: seen here, not after the whole rehearsal.
# CI runs every part of this file, and the required check waits for all of them.
python3 - "$0" <<'PY' || fail "ci.yml does not run every part of this file under its required check"
import re, sys
ci = open(".github/workflows/ci.yml", encoding="utf-8").read()
job = lambda n: re.search(rf"^  {n}:\n((?:    .*\n|\n|  *#.*\n)+)", ci, re.M).group(1)
parts = re.search(r'case "\$part" in all\|(\S+)\)', open(sys.argv[1], encoding="utf-8").read()).group(1).split("|")
run, need = job("pool-move-script-part"), job("pool-move-script")
assert re.search(r"^        part: \[(.*)\]$", run, re.M).group(1).split(", ") == parts, parts
assert "run: scripts/test-upgrade-cell-pool.sh ${{ matrix.part }}\n" in run and "continue-on-error" not in run
assert "    name: Whole-pool cell move script\n    needs: pool-move-script-part\n    if: always()\n" in need
assert 'test "${{ needs.pool-move-script-part.result }}" = success' in need
PY
out="$(python3 -B tests/cell-upgrade/check_summaries.py self-test 2>&1)" || fail "check_summaries.py self-test: $(grep '^::error' <<<"$out")"

# Point 3 structural check: every background launch in roll-cells.sh and upgrade-cell-pool.sh closes FD 9,
# but a compose command that starts or stops cells keeps the lock for as long as it runs.
grep -q '2>/dev/null 9>&- &' "$roll"    || fail "roll-cells.sh background docker events missing 9>&-"
# shellcheck disable=SC2016
if grep -E '"\$\{DC\[@\]\}" (up|stop) ' "$upgrade" | grep -q '9>&-'; then fail "a compose up or stop must hold the deploy lock until it ends"; fi
# shellcheck disable=SC2016
grep -q 'wait_cell_ready "\$CELL1" 9>&- &' "$upgrade" || fail "upgrade-cell-pool.sh background wait_cell_ready missing 9>&-"

# Point 4 structural check: neither deploy-hetzner.yml nor invoke-pool-move.sh uploads directly to /opt/tamma-brain/deploy/<file>.
if grep -qE '"\$\{TARGET\}:/opt/tamma-brain/deploy/(docker-compose\.cells\.yml|roll-cells\.sh|apply-pool-pins\.sh|paused-runs\.sh|stuck-runs\.sh)"' "$wf"; then
  fail "deploy-hetzner.yml uploaded shared files directly outside deploy.lock"
fi
# shellcheck disable=SC2016
grep -q '\.stage-\${OP_ID}-\${STAGE_ATTEMPT}' "$invoke" || fail "invoke-pool-move.sh missing per-run staging dir"

stub="$(mktemp -d)"
trap 'rm -rf "$stub" "$failed"' EXIT

# Point 5 test: extract deploy-cells.txt read block from deploy-hetzner.yml and run with stub ssh.
# Fails before fix because `|| true` turned a failed ssh cat into an empty list!
mkdir -p "$stub/p5/bin"
p5_block="$(awk '
  /^          ALL_CELLS="\$CELLS"$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^          read -r -a CELL_LIST <<<"\$CELLS"$/ { exit }
' "$wf")"
grep -q 'deploy-cells.txt' <<<"$p5_block" || fail "Point 5: could not extract deploy-cells.txt block"
cat > "$stub/p5/bin/ssh" <<'STUB'
#!/usr/bin/env bash
case "${STUB_P5_MODE}" in
  fail)  exit 255 ;;
  empty) printf '' ;;
  none)  printf 'NONE\n' ;;
  ok)    printf 'desktop-cell-1=desktop saas-cell-1=saas\n' ;;
esac
STUB
chmod +x "$stub/p5/bin/ssh"
for bad_mode in fail empty; do
  rc=0
  PATH="$stub/p5/bin:$PATH" STUB_P5_MODE="$bad_mode" DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop" TARGET=h \
    bash -eo pipefail -c "SSH_OPTS=(); $p5_block" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 5: deploy-cells.txt mode=${bad_mode} silently succeeded instead of failing deploy"
done
p5_none="$(PATH="$stub/p5/bin:$PATH" STUB_P5_MODE=none DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop" TARGET=h \
  bash -eo pipefail -c "SSH_OPTS=(); $p5_block; printf 'n=%s skip=%s\n' \"\${#CELL_LIST[@]}\" \"\$POOLS_SKIPPED\"")"
[ "$p5_none" = "n=0 skip=1" ] || fail "Point 5: NONE mode got [$p5_none], want [n=0 skip=1]"
p5_ok="$(PATH="$stub/p5/bin:$PATH" STUB_P5_MODE=ok DEPLOY_STATUS=0 CELLS="desktop-cell-1=desktop saas-cell-1=saas" TARGET=h \
  bash -eo pipefail -c "SSH_OPTS=(); $p5_block; printf 'n=%s skip=%s\n' \"\${#CELL_LIST[@]}\" \"\${POOLS_SKIPPED:-0}\"")"
[ "$p5_ok" = "n=2 skip=0" ] || fail "Point 5: ok mode got [$p5_ok], want [n=2 skip=0]"
# Failure branch (DEPLOY_STATUS=1): invalid/quoted deploy-cells.txt content must be rejected, keeping safe CELLS.
cat > "$stub/p5/bin/ssh" <<'STUB'
#!/usr/bin/env bash
printf "desktop-cell-1'=desktop\n"
STUB
chmod +x "$stub/p5/bin/ssh"
p5_bad_fail="$(PATH="$stub/p5/bin:$PATH" DEPLOY_STATUS=1 CELLS="desktop-cell-1=desktop" TARGET=h \
  bash -eo pipefail -c "SSH_OPTS=(); $p5_block; printf '%s\n' \"\$CELLS\"")"
[ "$p5_bad_fail" = "desktop-cell-1=desktop" ] \
  || fail "Point 6: failure branch accepted unchecked deploy-cells.txt: [$p5_bad_fail]"
# The host's cell list and health rows count only once this attempt has begun to write them: a deploy that was refused before
# shows no rows of an earlier one.
rows_block="$(awk '
  /^          ALL_CELLS="\$CELLS"$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^          (if \[ -n "\$HOST_FILES_OURS" \]; then )?ROWS="\$\(ssh / { exit }
' "$wf")"
cat > "$stub/p5/bin/ssh" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *deploy-attempt.txt*) printf '%s\n' "$STUB_ATTEMPT" ;;
  *deploy-cells.txt*) echo desktop-cell-1=desktop ;;
  *cell-health.tsv*) echo rows-on-the-host ;;
esac
STUB
for of in /stage-1:rows-on-the-host:desktop-cell-1=desktop /stage-0::x-cell-1=x; do
  want="${of#*:}"
  got="$(PATH="$stub/p5/bin:$PATH" STUB_ATTEMPT="${of%%:*}" STAGE_DIR=/stage-1 DEPLOY_STATUS=3 CELLS="x-cell-1=x" TARGET=h \
    bash -eo pipefail -c "SSH_OPTS=(); $rows_block; printf '%s:%s\n' \"\$ROWS\" \"\$CELLS\"")"
  [ "$got" = "$want" ] || fail "a deploy that ended early, files on the host from attempt ${of%%:*}: shows [$got], want [$want]"
done
grep -q "printf '%s\\\\n' \"\$STAGE_DIR\" > deploy-attempt.txt" "$wf" || fail "deploy-hetzner.yml does not say whose cell list and health rows are on the host"

# Point 6 test: extract pre-SSH input validation block from deploy-hetzner.yml and verify
# SAVED_ELSA_TAG_DESKTOP / SAVED_ELSA_TAG_SAAS (and other remote SSH inputs) are rejected
# before touching the host when malformed (including quotes), while empty or pinned values pass.
p6_block="$(awk '
  /^          SSH_USER="\$\{HETZNER_SSH_USER:-root\}"$/ { on = 1 }
  on && /^          # Verify required runtime secrets before touching the host\.$/ { exit }
  on { print substr($0, 11) }
' "$wf")"
grep -q 'SAVED_ELSA_TAG_' <<<"$p6_block" || fail "Point 6: could not extract SAVED_ELSA_TAG validation block"

run_p6() {
  local label="$1" want_rc="$2" want_err="$3"
  shift 3
  local out="" rc=0
  out="$(env \
    EVENT_NAME=workflow_dispatch RUN_SHA="" INPUT_BRAIN_TAG=latest \
    HETZNER_SSH_USER=root HETZNER_SSH_PORT=22 HETZNER_HOST=203.0.113.10 \
    GHCR_PULL_TOKEN=tok GHCR_PULL_USER=octocat \
    GITHUB_RUN_ID=12345 GITHUB_RUN_ATTEMPT=1 \
    SAVED_ELSA_TAG_DESKTOP=sha-6ddd6c0 SAVED_ELSA_TAG_SAAS=sha-6ddd6c0 \
    "$@" \
    bash -euo pipefail -c "$p6_block" 2>&1)" || rc=$?
  if [ "$rc" -ne "$want_rc" ]; then
    fail "Point 6 ($label): rc=$rc, want $want_rc (out=$out)"
  fi
  if [ -n "$want_err" ] && ! grep -qF "$want_err" <<<"$out"; then
    fail "Point 6 ($label): missing [$want_err] in [$out]"
  fi
}

run_p6 "empty saved tags allowed" 0 "" SAVED_ELSA_TAG_DESKTOP="" SAVED_ELSA_TAG_SAAS=""
run_p6 "pinned sha and semver saved tags allowed" 0 "" SAVED_ELSA_TAG_DESKTOP="sha-6ddd6c0f" SAVED_ELSA_TAG_SAAS="1.2.3" GHCR_PULL_USER="github-actions[bot]"
run_p6 "quote in SAVED_ELSA_TAG_DESKTOP rejected" 1 "::error::TAMMA_ELSA_TAG_DESKTOP" SAVED_ELSA_TAG_DESKTOP="sha-6ddd6c0';id #"
run_p6 "quote in SAVED_ELSA_TAG_SAAS rejected" 1 "::error::TAMMA_ELSA_TAG_SAAS" SAVED_ELSA_TAG_SAAS="sha-6ddd6c0';id #"
run_p6 "moving tag main in SAVED_ELSA_TAG_DESKTOP rejected" 1 "::error::TAMMA_ELSA_TAG_DESKTOP" SAVED_ELSA_TAG_DESKTOP="main"
run_p6 "quote in HETZNER_HOST rejected" 1 "::error::HETZNER_HOST" HETZNER_HOST="example.com';id"
run_p6 "quote in GHCR_PULL_USER rejected" 1 "::error::GHCR_PULL_USER" GHCR_PULL_USER="bot';id"
run_p6 "quote in GITHUB_RUN_ID rejected" 1 "::error::GITHUB_RUN_ID" GITHUB_RUN_ID="123';id"
run_p6 "quote in GITHUB_RUN_ATTEMPT rejected" 1 "::error::GITHUB_RUN_ATTEMPT" GITHUB_RUN_ATTEMPT="1';id"

# Registry login: a restore and start_again go on without it, everything else stops.
login_block="$(awk '
  /^          if \[ -n "\$GHCR_PULL_TOKEN" \]; then$/ { on = 1 }
  on { print substr($0, 11) }
  on && /^          fi$/ { exit }
' "$wf")"
grep -q 'docker login ghcr.io' <<<"$login_block" || fail "could not extract the registry login block"
run_login() {
  local want_rc="$1" want_out="$2" login_rc="$3" action="$4" out="" rc=0
  out="$(LOGIN_RC="$login_rc" GHCR_PULL_TOKEN=tok GHCR_PULL_USER=octocat TARGET=u@h POOL_UPGRADE_ACTION="$action" \
    bash -euo pipefail -c 'ssh() { cat >/dev/null; return "$LOGIN_RC"; }; SSH_OPTS=(-o BatchMode=yes); '"$login_block"'
echo reached-the-move' 2>&1)" || rc=$?
  [ "$rc" -eq "$want_rc" ] || fail "registry login ($action, login rc=$login_rc): rc=$rc, want $want_rc ($out)"
  grep -q "$want_out" <<<"$out" || fail "registry login ($action, login rc=$login_rc): missing [$want_out] in [$out]"
  if grep -q 'tok' <<<"$out"; then fail "registry login printed the token"; fi
}
run_login 0 reached-the-move 0 upgrade
run_login 0 reached-the-move 1 restore
run_login 0 reached-the-move 1 start_again
run_login 1 '::error title=Registry login::' 1 upgrade
run_login 1 '::error title=Registry login::' 1 reset_empty
run_login 1 '::error title=Registry login::' 1 ''

# 3. apply-pool-pins.sh: unfinished move, one-off tag keeps pin, saved var clears pin
mkdir -p "$stub/pins/state" "$stub/pins/bin"
# PINS_PROJECT is the only project there is. It has no database or volume to ask about: such a question is noted.
# After PINS_LISTS lists of containers each one is a new container (PINS_THEN=new), or docker is gone (PINS_THEN=down).
# Containers: PINS_CELLS="<service>=<image id> ...", stopped ones: PINS_STOPPED="<service> ...". Local images: PINS_IMAGES="<tag>=<image id> ...".
cat > "$stub/pins/bin/docker" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = "ps" ]; then
  if [ "${PINS_DOCKER_DOWN:-0}" = "1" ]; then exit 1; fi
  if [[ "$*" != *"label=com.docker.compose.project=${PINS_PROJECT:-tamma-cells} "* ]]; then exit 0; fi
fi
case "${1:-}" in
  ps)
    new=""
    # One question whether a cell runs is not answered in time.
    if [ "$2" = "-q" ] && [ -n "${PINS_RUNNING_CUT:-}" ] && [ ! -e "$PINS_RUNNING_CUT" ]; then : > "$PINS_RUNNING_CUT"; exit 124; fi
    # The question whether a cell runs (-q) is no list.
    if [ -n "${PINS_THEN:-}" ] && [ "$2" = "-aq" ]; then
      printf 'listed\n' >> "$PINS_LISTED"
      if [ "$(wc -l < "$PINS_LISTED")" -gt "$PINS_LISTS" ]; then
        [ "$PINS_THEN" = "new" ] || exit 1
        new="-new"
      fi
    fi
    for c in ${PINS_CELLS:-}; do
      if [ "$2" = "-q" ] && [[ " ${PINS_STOPPED:-} " == *" ${c%%=*} "* ]]; then continue; fi
      if [[ "$*" == *"label=com.docker.compose.service=${c%%=*}"* ]]; then echo "cid-${c%%=*}${new}"; fi
    done ;;
  compose) printf '%s' "${PINS_CONFIG-$PINS_CONFIG_ALL}" ;;
  volume)
    if [[ " ${PINS_VOLUMES:-} " != *" ${!#} "* ]]; then exit 1; fi
    echo "${!#}"; exit "${PINS_VOLUME_RC:-0}" ;;
  inspect)
    if [[ "$*" == *".Mounts"* ]] && [ "${!#}" = cid-elsa-saas-db ]; then printf '[{"Type":"volume","Name":"vol-saas","Destination":"/var/lib/postgresql/data"}]\n'; exit 0; fi
    if [[ "$*" == *".Mounts"* ]]; then printf '%s\n' "${PINS_MOUNTS:-}"; exit 0; fi
    if [[ "$*" == *".Config.Env"* ]]; then
      if [ "${PINS_ENV_BAD:-0}" = "1" ]; then exit 1; fi
      printf 'ASPNETCORE_URLS=http://0.0.0.0:8080\n'
      if [ -n "${PINS_ENV_CHANNEL:-}" ]; then printf 'TAMMA_BRAIN_FLOWS_CHANNEL=%s\n' "$PINS_ENV_CHANNEL"; fi
      exit 0
    fi
    for c in ${PINS_CELLS:-}; do
      if [[ "${!#}" =~ ^"cid-${c%%=*}"(-new)?$ ]]; then echo "${c#*=}"; exit 0; fi
    done; exit 1 ;;
  image)
    for i in ${PINS_IMAGES:-}; do
      if [[ "${!#}" == *":${i%%=*}" ]]; then echo "${i#*=}"; exit 0; fi
    done; exit 1 ;;
  exec)
    if [ -n "${PINS_BREAKS_OFF:-}" ]; then
      printf 'asked\n' >> "${PINS_ASKED:-/dev/null}"
      if [ "${PINS_BREAKS_ONCE:-0}" != "1" ] || [ "$(wc -l < "$PINS_ASKED")" -eq 1 ]; then printf '%s' "$PINS_BREAKS_OFF"; exit "${PINS_BREAKS_CODE:-18}"; fi
    fi
    if [ "${PINS_HEALTH_BAD:-0}" = "1" ] || [[ " ${PINS_DOWN:-} ${PINS_STOPPED:-} " == *" ${2#cid-} "* ]]; then exit 1; fi
    if [ "${PINS_HEALTH_NO_FLOWS:-0}" = "1" ]; then printf '{"ready":true}\n'; exit 0; fi
    printf '{"ready":true,"flows":{"channel":"%s","seq":1,"checked_at":"2026-01-01T00:00:00Z","last_failure":null}}\n' "${PINS_FLOW_CHANNEL:-production}" ;;
  *) echo "$*" >> "$PINS_ASKED"; exit 1 ;;
esac
STUB
chmod +x "$stub/pins/bin/docker"
export PINS_ASKED="$stub/pins/asked"
if ! command -v timeout >/dev/null 2>&1; then
  cat > "$stub/pins/bin/timeout" <<'STUB'
#!/usr/bin/env bash
kill_after=""
if [ "${1:-}" = "-k" ]; then kill_after="$2"; shift 2; fi
secs="$1"; shift
exec perl -MPOSIX=setsid,EINTR -e '
my ($secs, $ka, @cmd) = @ARGV;
my $pid = fork();
die "fork: $!" unless defined $pid;
if ($pid == 0) { setsid(); exec @cmd or exit 127; }
my $timed_out = 0;
$SIG{ALRM} = sub { $timed_out = 1; kill "TERM", -$pid; $SIG{ALRM} = sub { kill "KILL", -$pid; }; alarm($ka > 0 ? $ka : 1); };
alarm($secs);
while (1) { my $r = waitpid($pid, 0); last if $r == $pid || ($r < 0 && $! != EINTR); }
my $st = $?; alarm(0); exit 124 if $timed_out; exit(($st & 127) ? 128 + ($st & 127) : ($st >> 8));
' "$secs" "${kill_after:-0}" "$@"
STUB
  chmod +x "$stub/pins/bin/timeout"
fi
PINS_PATH_BEFORE="$PATH"; PATH="$stub/pins/bin:$PATH"
cat > "$stub/pins/old.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
ENV
cat > "$stub/pins/new.env" <<'ENV'
TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-bbbbbbb
TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa
ENV

# The cells of these pools, unless a check names others.
export PINS_CELLS="desktop-cell-1=sha256:c saas-cell-1=sha256:a" PINS_IMAGES="sha-ccccccc=sha256:c sha-aaaaaaa=sha256:a"
printf 'MOVE_ACTION=upgrade\n' > "$stub/pins/state/move-desktop.env"
cells_out="$(bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" \
  "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>"$stub/pins/err")"
[ "$cells_out" = "saas-cell-1=saas saas-cell-2=saas" ] || fail "unfinished move not excluded"
grep -q 'unfinished whole-pool move' "$stub/pins/err" || fail "missing unfinished move notice"
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa$' "$stub/pins/new.env" || fail "unfinished move image overwritten"
rm -f "$stub/pins/state/move-desktop.env"

# After a pool move .env has the new image, and the pin holds it until the saved variable follows.
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/old.env"
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ -f "$stub/pins/state/pin-desktop.env" ] || fail "one-off tag cleared pin while saved variable was still old"

printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc$' "$stub/pins/new.env" || fail "pin did not override old tag"

printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
SAVED_ELSA_TAG_DESKTOP="sha-ccccccc" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
  bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1
[ ! -f "$stub/pins/state/pin-desktop.env" ] || fail "pin not cleared when saved variable matched"

# 3b. A normal deploy never changes a pool's engine image, whichever pool, tag or input it comes
#     from; the refusal leaves pins and the running .env alone.
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
sha_old="$(sha256sum < "$stub/pins/old.env")"
for imgs in "ddddddd aaaaaaa" "ccccccc ddddddd"; do
  read -r d_tag s_tag <<<"$imgs"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-%s\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-%s\n' "$d_tag" "$s_tag" > "$stub/pins/new.env"
  rc=0; out="$(SAVED_ELSA_TAG_DESKTOP="sha-ccccccc" SAVED_ELSA_TAG_SAAS="sha-$s_tag" \
    bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" 2>&1)" || rc=$?
  if [ "$rc" -ne 3 ] || ! grep -q 'Engine change refused' <<<"$out" || grep -q 'cell-1=' <<<"$out"; then
    fail "a normal deploy may change a pool's engine ($imgs): rc=$rc $out"
  fi
  [ -f "$stub/pins/state/pin-desktop.env" ] || fail "a refused deploy cleared a pin"
  [ "$(sha256sum < "$stub/pins/old.env")" = "$sha_old" ] || fail "a refused deploy changed the running .env"
done
rm -f "$stub/pins/state/pin-desktop.env"
unset PINS_CELLS PINS_IMAGES

# 3c. The same tag is not enough: what counts is the image the pool's containers run. A tag that
#     points to another image here, cells that differ, or an unreadable answer refuse the deploy,
#     also when .env is missing or names no image. A pool without cells is always refused, a new one, too.
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
run_pins() {
  local want_rc="$1" what="$2" old_env="$3"; shift 3
  local rc=0
  out="$(env "$@" bash "$pins" "$old_env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
  [ "$rc" -eq "$want_rc" ] || fail "engine check ($what): rc=$rc, want $want_rc ($out)"
  if [ "$want_rc" -ne 0 ] && ! grep -qE 'Engine change refused|Pool without cells|Running cells unknown' <<<"$out"; then fail "engine check ($what): no clear refusal ($out)"; fi
}
same="desktop-cell-1=sha256:c desktop-cell-2=sha256:c saas-cell-1=sha256:a saas-cell-2=sha256:a"
local_imgs="sha-ccccccc=sha256:c sha-aaaaaaa=sha256:a"
run_pins 0 "same image" "$stub/pins/old.env" PINS_CELLS="$same" PINS_IMAGES="$local_imgs"
run_pins 0 "same image, no recorded .env" "$stub/pins/none.env" PINS_CELLS="$same" PINS_IMAGES="$local_imgs"
# Without a cell nothing shows which engine wrote the database. Whatever else there is, nobody asks about it, and the
# message names the one way there is.
no_cells() {
  grep -q 'pool_upgrade_action=start_again, pool_upgrade_pool='"$1" <<<"$out" || fail "engine check: a pool without $2 cells: the way back is not named ($out)"
  grep -q 'No container, setting or pin was changed' <<<"$out" || fail "engine check: a pool without $2 cells: does not say that nothing changed ($out)"
}
for e in old none; do
  run_pins 3 "no cells at all ($e.env)" "$stub/pins/$e.env" PINS_IMAGES="$local_imgs"; no_cells desktop any
  run_pins 3 "no cells in one pool ($e.env)" "$stub/pins/$e.env" PINS_CELLS="desktop-cell-1=sha256:c desktop-cell-2=sha256:c saas-db=sha256:a" PINS_IMAGES="$local_imgs"; no_cells saas any
done
# The same when the deploy has another tag: an upgrade would be refused, too, and so would a deploy with the old tag.
cp "$stub/pins/new.env" "$stub/pins/new.keep"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ddddddd\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa\n' > "$stub/pins/new.env"
run_pins 3 "no cells and another tag" "$stub/pins/old.env" PINS_IMAGES="$local_imgs"; no_cells desktop any
cp "$stub/pins/new.keep" "$stub/pins/new.env"
# No setting makes an exception.
run_pins 3 "no cells, whatever is set" "$stub/pins/none.env" PINS_IMAGES="$local_imgs" FORCE=1 NEW_POOL=1 ACCEPT_NEW_POOL=1; no_cells desktop any
# One stopped cell is started by the deploy. A pool with both stopped is one without running cells.
run_pins 0 "one cell is stopped" "$stub/pins/old.env" PINS_CELLS="$same" PINS_STOPPED="desktop-cell-2" PINS_IMAGES="$local_imgs" PINS_ENV_CHANNEL=production
run_pins 3 "both cells are stopped" "$stub/pins/old.env" PINS_CELLS="$same" PINS_STOPPED="desktop-cell-1 desktop-cell-2" PINS_IMAGES="$local_imgs"; no_cells desktop running
# Another Compose project on this host does not count, and the project can be named.
run_pins 3 "only cells of another project" "$stub/pins/old.env" PINS_PROJECT=other PINS_CELLS="$same" PINS_IMAGES="$local_imgs"; no_cells desktop any
run_pins 0 "a project of another name" "$stub/pins/old.env" PINS_PROJECT=other COMPOSE_PROJECT=other PINS_CELLS="$same" PINS_IMAGES="$local_imgs"
run_pins 0 "a project of another name, named as Compose does" "$stub/pins/old.env" PINS_PROJECT=other COMPOSE_PROJECT_NAME=other PINS_CELLS="$same" PINS_IMAGES="$local_imgs"
run_pins 0 "COMPOSE_PROJECT comes first" "$stub/pins/old.env" PINS_PROJECT=other COMPOSE_PROJECT=other COMPOSE_PROJECT_NAME=third PINS_CELLS="$same" PINS_IMAGES="$local_imgs"
run_pins 3 "another image in a project of another name" "$stub/pins/old.env" PINS_PROJECT=other COMPOSE_PROJECT=other PINS_CELLS="${same//sha256:c/sha256:x}" PINS_IMAGES="$local_imgs"
run_pins 3 "tag points to another image" "$stub/pins/old.env" PINS_CELLS="$same" PINS_IMAGES="sha-ccccccc=sha256:new sha-aaaaaaa=sha256:a"
run_pins 3 "other image, no recorded .env" "$stub/pins/none.env" PINS_CELLS="$same" PINS_IMAGES="sha-ccccccc=sha256:new sha-aaaaaaa=sha256:a"
run_pins 3 "image not on the host" "$stub/pins/none.env" PINS_CELLS="$same" PINS_IMAGES="sha-aaaaaaa=sha256:a"
run_pins 3 "cells of one pool differ" "$stub/pins/old.env" PINS_CELLS="${same/saas-cell-2=sha256:a/saas-cell-2=sha256:b}" PINS_IMAGES="$local_imgs"
run_pins 3 "docker does not answer" "$stub/pins/none.env" PINS_DOCKER_DOWN=1
# One look at the running cells that ends without an answer: whatever is read afterwards, both cells may be stopped.
for stopped in "desktop-cell-1 desktop-cell-2" ""; do
  rm -f "$stub/pins/cut"
  run_pins 3 "running cells not read once (stopped: ${stopped:-none})" "$stub/pins/old.env" PINS_CELLS="$same" PINS_STOPPED="$stopped" PINS_IMAGES="$local_imgs" PINS_ENV_CHANNEL=production PINS_RUNNING_CUT="$stub/pins/cut"
  if ! grep -q 'title=Running cells unknown::Pool desktop .*Start the deploy again' <<<"$out" || ! grep -q 'No container, setting or pin was changed' <<<"$out"; then fail "engine check: does not say that the running cells were not read ($out)"; fi
done
# All questions of one call share its time, however slow each one is. The clock moves by 29s with each question.
mkdir -p "$stub/pins/slow"
sed 's/SECONDS/$(cat "$PINS_CLOCK")/g' "$pins" > "$stub/pins/slow/apply-pool-pins.sh"
cat > "$stub/pins/slow/timeout" <<'STUB'
#!/usr/bin/env bash
if [ "$1" = "-k" ]; then shift 2; fi
takes="$PINS_TAKES"; if [ "$1" -lt "$takes" ]; then takes="$1"; fi
echo $(($(cat "$PINS_CLOCK") + takes)) > "$PINS_CLOCK"
[ "$takes" -eq "$PINS_TAKES" ] || exit 124
shift; exec "$@"
STUB
chmod +x "$stub/pins/slow/timeout"
for takes in "1 0" "29 3"; do
  echo 0 > "$stub/pins/clock"; rc=0
  out="$(env PATH="$stub/pins/slow:$PATH" PINS_CELLS="$same" PINS_IMAGES="$local_imgs" PINS_CLOCK="$stub/pins/clock" PINS_TAKES="${takes% *}" bash "$stub/pins/slow/apply-pool-pins.sh" \
    "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
  if [ "$rc" -ne "${takes#* }" ] || { [ "$rc" -ne 0 ] && ! grep -q '^::error .*No container, setting or pin was changed' <<<"$out"; }; then fail "pin checks, ${takes% *}s for each question: rc=$rc, want ${takes#* } ($out)"; fi
  [ "$(cat "$stub/pins/clock")" -le 240 ] || fail "the pin checks may take $(cat "$stub/pins/clock")s with ${takes% *}s for each question; the deploy has 250s for them"
done
[ ! -e "$PINS_ASKED" ] || fail "the engine check asked about something else than cells and images: $(sort -u "$PINS_ASKED")"
PATH="$PINS_PATH_BEFORE"
# Such a pool's image is never pulled again, so the checked one is the one that starts.
grep -q 'pull --policy missing "${CELL_SVCS\[@\]}"' "$wf" || fail "deploy-hetzner.yml may pull a cell image that is already here"
if grep -q 'PULL_SVCS+=("${entry%%=\*}")' "$wf"; then fail "deploy-hetzner.yml pulls the cells with the other images"; fi
# The workflow's own lines: a refusal ends the script before .env is replaced or any file is installed.
apply_block="$(awk '/^          CELLS="\$\(SAVED_ELSA_TAG_DESKTOP=/{on=1} on{print substr($0, 11)} on && /\.env\.incoming" \/opt\/tamma-brain\/deploy\/\.env$/{exit}' "$wf" | sed "s#/opt/tamma-brain/deploy#$stub/pins/deploy#g")"
mkdir -p "$stub/pins/deploy" "$stub/pins/stage"; echo OLD > "$stub/pins/deploy/.env"; echo NEW > "$stub/pins/stage/.env.incoming"
printf 'exit 3\n' > "$stub/pins/stage/apply-pool-pins.sh"; echo NEW > "$stub/pins/stage/docker-compose.cells.yml"
rc=0; STAGE_DIR="$stub/pins/stage" STATE_DIR="$stub/pins/state" CELLS=x SAVED_ELSA_TAG_DESKTOP="" SAVED_ELSA_TAG_SAAS="" bash -euo pipefail -c "cd \"\$STAGE_DIR/../deploy\"; $apply_block" >/dev/null 2>&1 || rc=$?
if [ "$rc" -ne 3 ] || [ "$(cat "$stub/pins/deploy/.env")" != "OLD" ]; then fail "a refused deploy replaced .env or went on (rc=$rc)"; fi
[ "$(ls -A "$stub/pins/deploy")" = ".env" ] || fail "a refused deploy installed files: $(ls -A "$stub/pins/deploy")"
# The workflow finds the project's name once, for apply-pool-pins.sh and what follows. Without it nothing is changed.
name_block="$(awk '/^          COMPOSE_PROJECT_NAME="\$\(/{on=1} on{print substr($0, 11)} on && /\.env\.incoming" \/opt\/tamma-brain\/deploy\/\.env$/{exit}' "$wf" | sed "s#/opt/tamma-brain/deploy#$stub/pins/deploy#g")"
mkdir -p "$stub/pins/name-bin"
# shellcheck disable=SC2016 # the stand-ins' own text
printf '#!/usr/bin/env bash\n[ "$*" = "compose -f $STAGE_DIR/docker-compose.cells.yml --env-file $STAGE_DIR/.env.incoming --profile shared-stores config --format json" ] || exit 9\nprintf "%%s" "$NAME_ANSWER"\n[ "$NAME_ANSWER" != "{}" ]\n' > "$stub/pins/name-bin/docker"
chmod +x "$stub/pins/name-bin/docker"
# shellcheck disable=SC2016 # the stand-ins' own text
printf 'echo "asked about ${COMPOSE_PROJECT_NAME:-}"\necho "asked about ${COMPOSE_PROJECT_NAME:-}" >&2; exit 3\n' > "$stub/pins/stage/apply-pool-pins.sh"
for answer in '{"name":"other"}|3|asked about other' '{}|1|::error title=Compose project::' 'nothing|1|::error title=Compose project::'; do
  rest="${answer#*|}"
  rc=0; out="$(NAME_ANSWER="${answer%%|*}" STAGE_DIR="$stub/pins/stage" STATE_DIR="$stub/pins/state" CELLS=x SAVED_ELSA_TAG_DESKTOP="" SAVED_ELSA_TAG_SAAS="" PATH="$stub/pins/name-bin:$PATH:$stub/pins/bin" \
    bash -euo pipefail -c "$name_block" 2>&1)" || rc=$?
  if [ "$rc" -ne "${rest%%|*}" ] || ! grep -qF "${rest##*|}" <<<"$out"; then fail "the project's name in the workflow (${answer%%|*}): rc=$rc ($out)"; fi
  if [ "$(cat "$stub/pins/deploy/.env")" != "OLD" ] || [ "$(ls -A "$stub/pins/deploy")" != ".env" ]; then fail "the project's name in the workflow (${answer%%|*}): something was installed"; fi
done
# Before anything is installed, and so before a database starts: its volume is there, and a container of it has that one.
PINS_CONFIG_ALL='{"name":"tamma-cells","services":{'
for pool in desktop saas; do PINS_CONFIG_ALL+='"elsa-'"$pool"'-db":{"volumes":[{"type":"volume","source":"'"$pool"'","target":"/var/lib/postgresql/data"}]},'; done
export PINS_CONFIG_ALL="${PINS_CONFIG_ALL%,}}"',"volumes":{"desktop":{"name":"vol-desktop"},"saas":{"name":"vol-saas"}}}'
mnt() { printf '[{"Type":"%s","Name":"%s","Destination":"%s"}%s]' "$1" "$2" "$3" "${4:-}"; }
data=/var/lib/postgresql/data db_too="$same elsa-desktop-db=sha256:db elsa-saas-db=sha256:db"
# <exit code>|<cells in the deploy: all, or those of saas, with an unfinished move of the other pool>|<volumes on the host>|<containers>|<mounts of desktop's database container>
while IFS='|' read -r want cells vols conts mounts conf; do
  rm -f "$stub/pins/state/move-desktop.env"; if [ "$cells" = saas ]; then echo MOVE_ACTION=upgrade > "$stub/pins/state/move-desktop.env"; fi
  rm -rf "$stub/pins/deploy" "$stub/pins/stage"; mkdir -p "$stub/pins/deploy" "$stub/pins/stage"
  echo OLD > "$stub/pins/deploy/.env"; cp "$stub/pins/new.env" "$stub/pins/stage/.env.incoming"; cp "$pins" "$stub/pins/stage/"; echo NEW > "$stub/pins/stage/docker-compose.cells.yml"
  rc=0; out="$(env ${conf:+"PINS_CONFIG=$conf"} STAGE_DIR="$stub/pins/stage" STATE_DIR="$stub/pins/state" CELLS="desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas " \
    SAVED_ELSA_TAG_DESKTOP="" SAVED_ELSA_TAG_SAAS="" PINS_CELLS="$conts" PINS_IMAGES="$local_imgs" PINS_VOLUMES="$vols" PINS_MOUNTS="$mounts" PATH="$stub/pins/bin:$PATH" bash -euo pipefail -c "cd \"\$STAGE_DIR/../deploy\"; $apply_block" 2>&1)" || rc=$?
  what="the deploy's volume check (cells: $cells, volumes: $vols, mounts: $mounts${conf:+, config: $conf})"
  [ "$rc" -eq "$want" ] || fail "$what: rc=$rc, want $want ($out)"
  if [ "$want" = 0 ]; then grep -q ELSA "$stub/pins/deploy/.env" || fail "$what: nothing was installed ($out)"
  elif [ "$(ls -A "$stub/pins/deploy")" != ".env" ] || [ "$(cat "$stub/pins/deploy/.env")" != "OLD" ]; then fail "$what: something was installed ($out)"
  elif ! grep -q 'title=Database volume refused::.*never makes a new volume.*No container, setting or pin was changed' <<<"$out"; then fail "$what: does not say why ($out)"; fi
done <<CASES
3|all|vol-desktop vol-saas|$same|
3|all|vol-desktop vol-saas|$same elsa-desktop-db=sha256:db|$(mnt volume vol-desktop $data)
0|all|vol-desktop vol-saas|$db_too|$(mnt volume vol-desktop $data)
3|all|vol-saas|$same|
3|all|vol-desktop vol-saas|$db_too|$(mnt volume vol-earlier $data)
3|all|vol-desktop vol-saas|$db_too|$(mnt bind "" $data)
3|all|vol-desktop vol-saas|$db_too|$(mnt volume vol-desktop $data ',{"Type":"volume","Name":"b","Destination":"'$data'/base"}')
3|all|vol-desktop vol-saas|$db_too|[]
3|all|vol-desktop vol-saas|$db_too|
3|all|vol-desktop vol-saas|$same||nothing
0|saas|vol-saas|$same elsa-saas-db=sha256:db|
CASES
rm -f "$stub/pins/state/move-desktop.env"
# A pin that the saved variable has caught up with goes only when nothing of the deploy is refused any more.
for vrc in 124 0; do
  rm -rf "$stub/pins/deploy" "$stub/pins/stage"; mkdir -p "$stub/pins/deploy" "$stub/pins/stage"
  echo OLD > "$stub/pins/deploy/.env"; cp "$stub/pins/new.env" "$stub/pins/stage/.env.incoming"; cp "$pins" "$stub/pins/stage/"; echo NEW > "$stub/pins/stage/docker-compose.cells.yml"
  printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
  rc=0; out="$(STAGE_DIR="$stub/pins/stage" STATE_DIR="$stub/pins/state" CELLS="desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas " \
    SAVED_ELSA_TAG_DESKTOP="sha-ccccccc" SAVED_ELSA_TAG_SAAS="" PINS_VOLUME_RC="$vrc" PINS_CELLS="$db_too" PINS_IMAGES="$local_imgs" PINS_VOLUMES="vol-desktop vol-saas" PINS_MOUNTS="$(mnt volume vol-desktop $data)" PATH="$stub/pins/bin:$PATH" \
    bash -euo pipefail -c "cd \"\$STAGE_DIR/../deploy\"; $apply_block" 2>&1)" || rc=$?
  if [ "$vrc" = 0 ]; then
    if [ "$rc" -ne 0 ] || [ -f "$stub/pins/state/pin-desktop.env" ]; then fail "a deploy that goes on did not clear the pin its saved variable has (rc=$rc): $out"; fi
  elif [ "$rc" -ne 3 ] || [ ! -f "$stub/pins/state/pin-desktop.env" ] || ! grep -q 'title=Database volume refused::' <<<"$out"; then fail "a deploy refused because of a volume cleared a pin (rc=$rc): $out"; fi
done
rm -f "$stub/pins/state/pin-desktop.env"
# The check by itself: without a container of the database only a pool whose cells don't run is left to the other checks, and
# an answer about a volume counts only if the command also ended well.
# <exit code>|<containers>|<stopped cells>|<more>|<what it says>
while IFS='|' read -r want conts stopped more says; do
  rm -f "$stub/pins/cut"
  rc=0; out="$(env ${more:+"$more"} PINS_CELLS="$conts" PINS_STOPPED="$stopped" PINS_VOLUMES="vol-desktop vol-saas" PINS_MOUNTS="$(mnt volume vol-desktop $data)" PATH="$stub/pins/bin:$PATH" \
    bash "$pins" --check-volume "$compose" "$stub/pins/new.env" "desktop-cell-1=desktop desktop-cell-2=desktop" 2>&1)" || rc=$?
  if [ "$rc" -ne "$want" ] || { [ -n "$says" ] && ! grep -q "title=Database volume refused::.*$says.*tell the coordinator" <<<"$out"; }; then
    fail "the volume check by itself (containers: $conts, stopped: $stopped${more:+, $more}): rc=$rc, want $want ($out)"
  fi
done <<CASES
0|$db_too|||
3|$same|||the cells of desktop run, but elsa-desktop-db has no container
3|$same|desktop-cell-1||the cells of desktop run, but elsa-desktop-db has no container
0|$same|desktop-cell-1 desktop-cell-2||
3|$same|desktop-cell-1 desktop-cell-2|PINS_RUNNING_CUT=$stub/pins/cut|could not be read
3|$db_too||PINS_VOLUME_RC=124|could not be read
CASES
unset PINS_CONFIG_ALL
# The time that the job has for a normal deploy: the numbers in its comment add up, and 10 minutes are left.
norm_sum="$(python3 - "$wf" "$pins" deploy/hetzner/paused-runs.sh <<'PY'
import re, sys
text = open(sys.argv[1]).read()
block = re.search(r"(?s)    # Normal deploy: (\d+)m,.*?    #   = (\d+)s ", text)
items = [int(n) for n in re.findall(r"(?:\+|#  ) (\d+)s ", block.group(0).rsplit("#   = ", 1)[0])]
job = int(re.search(r"(?m)^    timeout-minutes: .*\|\| (\d+) \}\}$", text).group(1))
budget = int(re.search(r"PIN_BUDGET:-(\d+)", open(sys.argv[2]).read()).group(1))
if sum(items) != int(block.group(2)): print(f"the parts are {sum(items)}s, the comment says {block.group(2)}s")
if job != int(block.group(1)) or job * 60 < sum(items) + 600: print(f"{job}m do not leave 10m after {sum(items)}s")
if f"{budget + 10}s pin checks" not in block.group(0): print(f"the pin checks' {budget + 10}s are not in it")
# Each question of the count may use its whole time, and each pool named in the workflow gets all of them.
paused = open(sys.argv[3]).read()
one = sum(int(re.search(name + r":-(\d+)s\}", paused).group(1)) for name in ("PAUSED_RUNS_TIMEOUT", "PAUSED_RUNS_KILL_AFTER"))
pools = re.search(r"bash paused-runs\.sh docker-compose\.cells\.yml ([a-z ]+?) </dev/null", text).group(1).split()
asked = len(pools) * paused.count("$" + "(ask ") * one
if f"+ {asked}s paused runs" not in block.group(0): print(f"the paused runs' {asked}s are not in it")
PY
)" || norm_sum="no sum found"
[ -z "$norm_sum" ] || fail "the normal deploy's time in deploy-hetzner.yml: $norm_sum"
# The workflow takes the script's answer in a plain assignment under set -e, before it replaces .env.
awk '/apply-pool-pins.sh" \\$/{a=NR} /mv "\$\{STAGE_DIR\}\/.env.incoming"/{m=NR} /bash roll-cells.sh/{r=NR} END{exit !(a && m && r && a<m && m<r)}' "$wf" \
  || fail "deploy-hetzner.yml must run apply-pool-pins.sh before it replaces .env and rolls cells"

# 4. Input guards in invoke-pool-move.sh (restore rejects typed tag, requires RESTORE_MOVE_ID; upgrade rejects RESTORE_MOVE_ID)
mkdir -p "$stub/ssh"
touch "$stub/ssh/id" "$stub/ssh/known_hosts"
rc=0
ADMIN_TOKEN="tok" RESTORE_MOVE_ID="op0" bash "$invoke" op1 restore desktop sha-abc1234 0 root@example 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "invoke-pool-move.sh allowed typed image tag for restore"
rc=0
ADMIN_TOKEN="tok" bash "$invoke" op1 restore desktop "" 0 root@example 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "invoke-pool-move.sh allowed restore without RESTORE_MOVE_ID"
rc=0
ADMIN_TOKEN="tok" RESTORE_MOVE_ID="op0'bad" bash "$invoke" op1 restore desktop "" 0 root@example 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "invoke-pool-move.sh allowed quoted RESTORE_MOVE_ID for restore"
rc=0
ADMIN_TOKEN="tok" RESTORE_MOVE_ID="op0" bash "$invoke" op1 upgrade desktop sha-abc1234 0 root@example 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
[ "$rc" -ne 0 ] || fail "invoke-pool-move.sh allowed RESTORE_MOVE_ID for upgrade"

# 4b. Point 6: TEST_KILL_AT / TEST_KILL_MARKER MUST be refused in production directories (/opt/tamma-brain*),
#     including via symlinks and relative paths (resolved with physical path before check)!
grep -q '/opt/tamma-brain|/opt/tamma-brain/\*' "$upgrade" || fail "Point 6: upgrade-cell-pool.sh missing hardcoded /opt/tamma-brain guard"
touch "$stub/prod-compose.yml"
ln -s /opt/tamma-brain/upgrade-state "$stub/symlink-to-prod"
stub_phys="$(cd -P "$stub" && pwd -P)"
rel_to_prod="$(python3 -c 'import os,sys; print(os.path.relpath("/opt/tamma-brain/upgrade-state", sys.argv[1]))' "$stub_phys")"
for sdir in "/opt/tamma-brain/upgrade-state" "$stub/symlink-to-prod" "$rel_to_prod"; do
  for kv in "TEST_KILL_AT=during_stop" "TEST_KILL_MARKER=/tmp/m" "TEST_ALLOW_OPEN_RUNS=1"; do
    rc=0
    out_prod="$(cd -P "$stub" && printf 'tok' | env PATH="$stub/pins/bin:$PATH" OP_ID=op-prod RUN_ATTEMPT=1 TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" \
      STATE_DIR="$sdir" "$kv" \
      bash "$OLDPWD/$upgrade" upgrade "$stub/prod-compose.yml" -- desktop 2>&1)" || rc=$?
    if [ "$rc" -ne 2 ] || ! grep -q "forbidden in the production" <<<"$out_prod"; then
      fail "Point 6: ${kv} with STATE_DIR='${sdir}' was NOT refused! rc=$rc out=$out_prod"
    fi
  done
done

# 5. Fast stub tests for upgrade-cell-pool.sh + live Point 1/2/3/4 tests
mkdir -p "$stub/u/bin" "$stub/u/state"
touch "$stub/u/docker-compose.cells.yml"
printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

cat > "$stub/u/stuck-runs.sh" <<'STUB'
#!/usr/bin/env bash
if [ -n "${STUB_LOG:-}" ]; then echo stuck_report >> "$STUB_LOG"; fi
echo "stuck runs: $2 ${STUB_STUCK:-none}"
STUB
cat > "$stub/u/unexpected-runs.sh" <<'STUB'
#!/usr/bin/env bash
# With STUB_UNEXP_LATE=1 it is found only once the move has begun (its move file exists).
if [ "${STUB_UNEXP_LATE:-0}" = "1" ] && [ ! -f "$(dirname "$1")/state/move-$2.env" ]; then
  STUB_UNEXP_NB=none STUB_UNEXP_DB=none STUB_UNEXP_REASON=""
fi
nb="${STUB_UNEXP_NB:-none}"
db="${STUB_UNEXP_DB:-none}"
if [ -n "${STUB_UNEXP_REASON:-}" ]; then echo "unexpected runs reason: ${STUB_UNEXP_REASON}" >&2; fi
if [ -n "${STUB_UNEXP_RAW_ERR:-}" ]; then echo "${STUB_UNEXP_RAW_ERR}" >&2; fi
echo "unexpected runs (non-brain): $2 ${nb}"
if [ "$nb" = "some" ] && [ -n "${STUB_UNEXP_NB_DEFS:-}" ]; then echo "unexpected runs (non-brain) definitions: $2 ${STUB_UNEXP_NB_DEFS}"; fi
echo "unexpected runs (disabled-brain): $2 ${db}"
if [ "$db" = "some" ] && [ -n "${STUB_UNEXP_DB_DEFS:-}" ]; then echo "unexpected runs (disabled-brain) definitions: $2 ${STUB_UNEXP_DB_DEFS}"; fi
if [ -n "${STUB_UNEXP_EXTRA:-}" ]; then echo "$STUB_UNEXP_EXTRA"; fi
if [ -n "${STUB_UNEXP_SEQ:-}" ] && [ -f "$(dirname "$1")/state/move-$2.env" ]; then echo "$STUB_UNEXP_SEQ" > "$FLOW_SEQ_OUT"; fi
if [ -n "${STUB_UNEXP_RC:-}" ]; then exit "$STUB_UNEXP_RC"; fi
[ "$nb" = "none" ] && [ "$db" = "none" ] && exit 0
exit 1
STUB
chmod +x "$stub/u/stuck-runs.sh" "$stub/u/unexpected-runs.sh"

# Use real GNU timeout when installed (never hide its process-group behaviour behind a stub).
# Only when STUB_LIMIT_HIT matches a compose command do we shorten the limit to 1s (still via
# real GNU timeout). On macOS without GNU timeout, fall back to a Python wrapper that also puts
# its child in its own process group and enforces -k <grace> <secs>.
REAL_GNU_TIMEOUT=""
if _cand="$(command -v timeout 2>/dev/null)" && "$_cand" --version 2>&1 | grep -qi 'GNU'; then
  REAL_GNU_TIMEOUT="$_cand"
elif _cand="$(command -v gtimeout 2>/dev/null)" && "$_cand" --version 2>&1 | grep -qi 'GNU'; then
  REAL_GNU_TIMEOUT="$_cand"
fi
cat > "$stub/u/bin/timeout" <<STUB
#!/usr/bin/env bash
REAL_TO="${REAL_GNU_TIMEOUT}"
STUB
cat >> "$stub/u/bin/timeout" <<'STUB'
kill_after=""
if [ "${1:-}" = "-k" ]; then kill_after="$2"; shift 2; fi
secs="$1"; shift
if [ -n "${STUB_LIMIT_HIT:-}" ] && [[ " $* " == *" compose "*" ${STUB_LIMIT_HIT} "* ]]; then
  secs="1"; kill_after="1"
fi
if [ -n "$REAL_TO" ]; then
  if [ -n "$kill_after" ]; then exec "$REAL_TO" -k "$kill_after" "$secs" "$@"; else exec "$REAL_TO" "$secs" "$@"; fi
fi
exec perl -MPOSIX=setsid,EINTR -e '
my ($secs, $ka, @cmd) = @ARGV;
my $pid = fork();
die "fork: $!" unless defined $pid;
if ($pid == 0) { setsid(); exec @cmd or exit 127; }
my $timed_out = 0;
for my $s (qw(TERM INT HUP)) { $SIG{$s} = sub { kill $s, -$pid; }; }
$SIG{ALRM} = sub {
  $timed_out = 1;
  kill "TERM", -$pid;
  $SIG{ALRM} = sub { kill "KILL", -$pid; };
  alarm($ka > 0 ? $ka : 1);
};
alarm($secs);
while (1) {
  my $r = waitpid($pid, 0);
  last if $r == $pid || ($r < 0 && $! != EINTR);
}
my $st = $?;
alarm(0);
exit 124 if $timed_out;
exit(($st & 127) ? 128 + ($st & 127) : ($st >> 8));
' "$secs" "${kill_after:-0}" "$@"
STUB
chmod +x "$stub/u/bin/timeout"
cat > "$stub/u/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
method="GET" url="" body=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -X) method="$2"; shift 2 ;;
    --data-binary) body="$2"; shift 2 ;;
    http://*) url="$1"; shift ;;
    *) shift ;;
  esac
done
hdr="$(cat || true)"
grep -q 'Authorization: Bearer test-admin-secret' <<<"$hdr" || { echo "missing token" >&2; exit 22; }
printf '%s %s %s\n' "$method" "$url" "$body" >> "$STUB_LOG"
if [[ "$url" == */v1/admin/cells/offline ]]; then
  if [ -n "${STUB_OFFLINE_STARTED_MARKER:-}" ]; then : > "$STUB_OFFLINE_STARTED_MARKER"; fi
  if [ -n "${STUB_OFFLINE_HOLD:-}" ]; then
    trap '' TERM
    while [ -f "$STUB_OFFLINE_HOLD" ]; do sleep 0.1 9>&-; done
  fi
  cid="$(sed -n 's/.*"cell_id": *"\([^"]*\)".*/\1/p' <<<"$body")"
  if [ -n "${STUB_FAIL_OFFLINE_CELL:-}" ] && [ "$cid" = "$STUB_FAIL_OFFLINE_CELL" ]; then
    of_file="${STUB_DIR}/offline.fail.${cid}"
    printf x >> "$of_file"
    of_n="$(wc -c < "$of_file" | tr -d ' ')"
    if [ "$of_n" -le "${STUB_FAIL_OFFLINE_COUNT:-99}" ]; then exit 22; fi
  fi
  if [ "${STUB_OFFLINE_STAYS_ACTIVE:-}" != "$cid" ]; then
    if [ "${STUB_FAIL_OFFLINE_AFTER_BACK:-0}" = "1" ] && grep -q '/v1/admin/cells/register' "$STUB_LOG" 2>/dev/null; then
      exit 22
    fi
    echo "offline" > "$STUB_DIR/status.$cid"
  fi
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells/register ]]; then
  if [ -n "${STUB_REGISTER_STARTED_MARKER:-}" ]; then : > "$STUB_REGISTER_STARTED_MARKER"; fi
  if [ -n "${STUB_REGISTER_SLEEP:-}" ]; then
    trap '' TERM
    sleep "$STUB_REGISTER_SLEEP" 9>&-
  fi
  cid="$(sed -n 's/.*"cell_id": *"\([^"]*\)".*/\1/p' <<<"$body")"
  if [ "${STUB_HALF_REOPEN:-0}" = "1" ] && [ "$cid" = "desktop-cell-2" ]; then exit 22; fi
  echo "active" > "$STUB_DIR/status.$cid"
  if [ "${STUB_CELLS_END:-}" = "opened" ] && [ "$cid" = "desktop-cell-2" ]; then end-old-db-cells; fi
  printf '{"ok":true}\n'; exit 0
fi
if [[ "$url" == */v1/admin/cells ]]; then
  if [ "${STUB_GATEWAY_DOWN:-0}" = "1" ]; then exit 22; fi
  if [ "${STUB_READBACK_FAIL:-0}" = "1" ] && grep -q '/v1/admin/cells/offline' "$STUB_LOG" 2>/dev/null; then exit 22; fi
  s1="$(cat "$STUB_DIR/status.desktop-cell-1" 2>/dev/null || echo active)"
  s2="$(cat "$STUB_DIR/status.desktop-cell-2" 2>/dev/null || echo active)"
  ss1="$(cat "$STUB_DIR/status.saas-cell-1" 2>/dev/null || echo "${STUB_SAAS_STATUS:-active}")"
  ss2="$(cat "$STUB_DIR/status.saas-cell-2" 2>/dev/null || echo "${STUB_SAAS_STATUS:-active}")"
  printf '{"cells":[{"cell_id":"desktop-cell-1","pool":"desktop","base_url":"http://desktop-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"desktop-cell-2","pool":"desktop","base_url":"http://desktop-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"saas-cell-1","pool":"saas","base_url":"http://saas-cell-1:8080","region":"","status":"%s","weight":100,"max_tenants":0},{"cell_id":"saas-cell-2","pool":"saas","base_url":"http://saas-cell-2:8080","region":"","status":"%s","weight":100,"max_tenants":0}]}\n' "$s1" "$s2" "$ss1" "$ss2"
  exit 0
fi
printf '{"ok":true}\n'
STUB

# Cells that ran while their database was started or replaced (old_db.<cell>) end by themselves some seconds later: with
# STUB_CELLS_END=opened right after both are registered, else when a test calls this.
cat > "$stub/u/bin/end-old-db-cells" <<'STUB'
#!/usr/bin/env bash
for f in "$STUB_DIR"/old_db.*; do
  [ -f "$f" ] || continue
  c="${f##*/old_db.}"; rm "$f"
  echo "exited false" > "$STUB_DIR/cell_state.$c"; : > "$STUB_DIR/stopped.$c"
  printf 'ended_by_itself %s\n' "$c" >> "$STUB_LOG"
done
STUB
chmod +x "$stub/u/bin/end-old-db-cells"

cat > "$stub/u/bin/docker" <<'STUB'
#!/usr/bin/env bash
# With STUB_SEQ_AFTER_PIN a new list is published right after the comparison (the pin is written then).
if [ -n "${STUB_SEQ_AFTER_PIN:-}" ] && [ -f "$STUB_DIR/state/pin-desktop.env" ]; then export STUB_FLOW_SEQ="$STUB_SEQ_AFTER_PIN"; fi
set -euo pipefail
find_script_pid() {
  local p="$PPID" cmd=""
  for _ in 1 2 3 4 5 6; do
    [ -n "$p" ] && [ "$p" -gt 1 ] || break
    cmd="$(ps -o command= -p "$p" 2>/dev/null || true)"
    case "$cmd" in *upgrade-cell-pool.sh*) printf '%s\n' "$p"; return 0 ;; esac
    p="$(ps -o ppid= -p "$p" 2>/dev/null | tr -d ' ' || true)"
  done
}
id_for_ref() {
  local ref="$1" tag_key tag_part
  tag_key="$(printf '%s' "$ref" | tr '/:@' '___')"
  if [ -f "$STUB_DIR/tag.${tag_key}" ]; then
    cat "$STUB_DIR/tag.${tag_key}"
    return 0
  fi
  if [[ "$ref" == sha256:* ]]; then
    printf '%s\n' "$ref"
    return 0
  fi
  tag_part="${ref##*:}"
  if [ -n "${STUB_ALIAS_TAG:-}" ] && [ "$tag_part" = "$STUB_ALIAS_TAG" ] && [ -n "${STUB_ALIAS_TARGET_ID:-}" ]; then
    printf '%s\n' "$STUB_ALIAS_TARGET_ID"
    return 0
  fi
  if [ "$tag_part" = "sha-6ddd6c0" ] || [ "$tag_part" = "sha-c9dc5e4" ]; then
    echo "sha256:stub-image-id"
  else
    printf 'sha256:stub-%s\n' "$tag_part"
  fi
}
# The volume that the database's container has, the one the compose file names, and what a volume holds: PostgreSQL's
# number for its data, and whether a run is open (STUB_OPEN_RUNS_ON=<volume>). A new container gets the compose file's.
db_vol_named="${STUB_DB_VOLUME:-tamma-cells_elsa-desktop-pg}"
db_vol() { cat "$STUB_DIR/db_mount" 2>/dev/null || echo tamma-cells_elsa-desktop-pg; }
db_data_id() { cat "$STUB_DIR/data_id.$(db_vol)" 2>/dev/null || { if [ "$(db_vol)" = tamma-cells_elsa-desktop-pg ]; then echo 7000000000000000001; else echo 7000000000000000002; fi; }; }
db_new_container() { echo "$db_vol_named" > "$STUB_DIR/db_mount"; if [ "${STUB_NEW_DATA:-0}" = "1" ]; then echo 7000000000000000009 > "$STUB_DIR/data_id.$db_vol_named"; fi; }
cmd="${1:-}"; shift || true
# The database's container. With STUB_DB_NEW_ID=1 every start gives it a new ID, and the old one is gone.
db_id="$(cat "$STUB_DIR/db_id" 2>/dev/null || echo cid-elsa-desktop-db)"
if [ "$cmd" = "exec" ] || [ "$cmd" = "inspect" ]; then
  for a in "$@"; do
    if [[ "$a" == cid-elsa-desktop-db* ]] && [ "$a" != "$db_id" ]; then printf 'old_db_id\n' >> "$STUB_LOG"; echo "Error response from daemon: No such container: $a" >&2; exit 1; fi
  done
fi
case "$cmd" in
  ps)
    # With STUB_STUDIO_RENAMED=1 only the labels say what the containers are.
    if [ "${STUB_STUDIO_RENAMED:-0}" = "1" ] && [[ "$*" == *"name="* ]]; then exit 0; fi
    if [ ! -f "$STUB_DIR/studio_off" ]; then printf '%s\n' "${STUB_STUDIO:-}"; fi
    if [[ "$*" != *"label=com.docker.compose.project=tamma-cells "* ]]; then printf '%s\n' "${STUB_STUDIO_ELSEWHERE:-}"; fi
    exit "${STUB_STUDIO_RC:-0}" ;;
  pull)
    printf 'docker_pull %s\n' "$*" >> "$STUB_LOG"
    if [ "${STUB_REGISTRY_DOWN:-0}" = "1" ]; then echo "registry unreachable" >&2; exit 1; fi
    if [[ "$*" == postgres:* ]]; then : > "$STUB_DIR/db_image_pulled"; fi
    if [ -n "${STUB_PULL_REPUBLISH_ID:-}" ]; then
      pull_ref="${*: -1}"
      pull_key="$(printf '%s' "$pull_ref" | tr '/:@' '___')"
      printf '%s\n' "$STUB_PULL_REPUBLISH_ID" > "$STUB_DIR/tag.${pull_key}"
    fi
    exit 0 ;;
  tag)
    printf 'docker_tag %s %s\n' "$1" "$2" >> "$STUB_LOG"
    tag_key="$(printf '%s' "$2" | tr '/:@' '___')"
    printf '%s\n' "$1" > "$STUB_DIR/tag.${tag_key}"
    exit 0 ;;
  image)
    if [ "${STUB_MISSING_IMAGE:-0}" = "1" ]; then exit 1; fi
    img_arg="${*: -1}"
    if [[ "$img_arg" == postgres:* ]]; then
      if [ -z "${STUB_DB_IMAGE_ID-sha256:stub-db}" ] && [ ! -f "$STUB_DIR/db_image_pulled" ]; then exit 1; fi
      echo "${STUB_DB_IMAGE_ID:-sha256:stub-db}"; exit 0
    fi
    if [[ "$*" == *"{{.Id}}"* ]]; then
      tag_key="$(printf '%s' "$img_arg" | tr '/:@' '___')"
      if [ -n "${STUB_TARGET_LATE:-}" ] && [ "$img_arg" = "${TARGET_IMAGE:-}" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then
        if [ "$STUB_TARGET_LATE" = "gone" ]; then exit 1; fi
        echo "sha256:published-again"; exit 0
      fi
      if [ "${STUB_OLD_IMAGE_LATE_GONE:-0}" = "1" ] && [[ "$img_arg" == sha256:* ]] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then exit 1; fi
      if [ -f "$STUB_DIR/tag.${tag_key}" ]; then
        cat "$STUB_DIR/tag.${tag_key}"
      elif [[ "$img_arg" == sha256:* ]]; then
        if [ "${STUB_LOCAL_ID_MISSING:-0}" = "1" ] || [ "${STUB_RESTORE_IMAGE_ID_CHANGED:-0}" = "1" ]; then exit 1; fi
        printf '%s\n' "$img_arg"
      elif [ "${STUB_TAG_POINTS_OTHER:-0}" = "1" ] || [ "${STUB_RESTORE_IMAGE_ID_CHANGED:-0}" = "1" ] \
        || { [ "${STUB_TAG_POINTS_OTHER_LATE:-0}" = "1" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; }; then
        echo "sha256:mutated-tag-image-id"
      else
        id_for_ref "$img_arg"
      fi
    elif [[ "$*" == *"RepoDigests"* ]]; then
      printf '%s\n' "${STUB_REPO_DIGEST:-}"
    fi
    exit 0 ;;
  volume)
    if [ -f "$STUB_DIR/no_db_volume" ] || [ -f "$STUB_DIR/no_volume.${*: -1}" ]; then echo "no such volume" >&2; exit 1; fi
    # The move file can't be read again from here on.
    if [ "${STUB_FILE_CUT:-0}" = "1" ]; then printf '\nX=1\n' >> "$STUB_DIR/state/move-desktop.env"; exit 1; fi
    echo "${*: -1}"; exit "${STUB_VOLUME_RC:-0}" ;;
  network)
    if [ "${1:-}" = "inspect" ]; then
      if [ "${STUB_NET_INSPECT_FAILS:-0}" = "1" ]; then exit 1; fi
      if [ -n "${STUB_REUSED_DB_NET_ADDR:-}" ]; then
        printf '{"foreign-reused-cid":{"Name":"manual-container","IPv4Address":"%s/16","IPv6Address":""}}\n' "$STUB_REUSED_DB_NET_ADDR"
      else
        printf '{"%s":{"Name":"elsa-desktop-db","IPv4Address":"172.18.0.2/16","IPv6Address":""}}\n' "$db_id"
      fi
      exit 0
    fi
    exit 0 ;;
  inspect)
    if [ "${STUB_HANG_CMD:-}" = "inspect" ]; then exec sleep 120 9>&-; fi
    fmt="" targets=()
    while [ "$#" -gt 0 ]; do
      case "$1" in --format|-f) fmt="$2"; shift 2 ;; *) targets+=("$1"); shift ;; esac
    done
    target="${targets[0]:-}"
    case "$fmt" in
      *"json .Mounts"*)
        if [ -n "${STUB_MOUNTS_RC:-}" ]; then exit "$STUB_MOUNTS_RC"; fi
        for t in "${targets[@]}"; do
          run=true; if [ -f "$STUB_DIR/stopped.elsa-desktop-db" ]; then run=false; fi
          v="$(db_vol)"; if [ "$t" = cid-elsa-saas-db ]; then v=tamma-cells_elsa-saas-pg; fi
          m='{"Type":"volume","Name":"'"$v"'","Destination":"/var/lib/postgresql/data","RW":true}'
          case "${STUB_MOUNTS:-}" in
            none) m="" ;; bind) m='{"Type":"bind","Source":"/srv/pg","Destination":"/var/lib/postgresql/data","RW":true}' ;;
            inside) m="$m"',{"Type":"volume","Name":"second","Destination":"/var/lib/postgresql/data/base","RW":true}' ;;
          esac
          printf '%s [%s]\n' "$run" "$m"
        done ;;
      "{{json .NetworkSettings.Networks}}")
        if [ "${STUB_NET_INSPECT_FAILS:-0}" = "1" ]; then exit 1; fi
        for t in "${targets[@]}"; do
          case "$t" in
            cid-elsa-desktop-db*)
              printf '{"tamma-cells_db-desktop":{"IPAddress":"172.18.0.2","GlobalIPv6Address":""}}\n' ;;
            cid-elsa-saas-db)
              printf '{"tamma-cells_db-saas":{"IPAddress":"172.19.0.2","GlobalIPv6Address":""}}\n' ;;
            cid-desktop-cell-1)
              printf '{"tamma-cells_cells-desktop":{"IPAddress":"172.28.0.5","GlobalIPv6Address":""},"tamma-cells_db-desktop":{"IPAddress":"172.18.0.5","GlobalIPv6Address":""},"tamma-cells_store-desktop":{"IPAddress":"172.29.0.5","GlobalIPv6Address":""}}\n' ;;
            cid-desktop-cell-2)
              printf '{"tamma-cells_cells-desktop":{"IPAddress":"172.28.0.6","GlobalIPv6Address":""},"tamma-cells_db-desktop":{"IPAddress":"172.18.0.6","GlobalIPv6Address":""},"tamma-cells_store-desktop":{"IPAddress":"172.29.0.6","GlobalIPv6Address":""}}\n' ;;
            cid-saas-cell-1)
              printf '{"tamma-cells_cells-saas":{"IPAddress":"172.28.1.5","GlobalIPv6Address":""},"tamma-cells_db-saas":{"IPAddress":"172.19.0.5","GlobalIPv6Address":""}}\n' ;;
            cid-saas-cell-2)
              printf '{"tamma-cells_cells-saas":{"IPAddress":"172.28.1.6","GlobalIPv6Address":""},"tamma-cells_db-saas":{"IPAddress":"172.19.0.6","GlobalIPv6Address":""}}\n' ;;
            *)
              printf '{"tamma-cells_db-desktop":{"IPAddress":"172.18.0.55","GlobalIPv6Address":""}}\n' ;;
          esac
        done ;;
      "{{.Config.Image}} {{.Image}}")
        if [ -n "${STUB_LIVE_REF_RC:-}" ]; then exit "$STUB_LIVE_REF_RC"; fi
        if [[ "$target" == cid-elsa-*-db* ]]; then echo "postgres:16-alpine ${STUB_DB_RUNS-sha256:stub-db}"; exit "${STUB_DB_INSPECT_RC:-0}"; fi
        pool_key="DESKTOP"
        if [[ "$target" == *saas* ]]; then pool_key="SAAS"; fi
        env_img="$(grep -m1 "^TAMMA_ELSA_${pool_key}_IMAGE=" "$STUB_DIR/.env" 2>/dev/null | cut -d= -f2- || echo "ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4")"
        ref="${STUB_RUNNING_IMAGE_REF:-$env_img}"
        img_id="$(id_for_ref "$ref")"
        if [[ "$target" == *-cell-1 ]] && [ -n "${STUB_RUNNING_IMAGE_REF_CELL1:-}" ]; then ref="$STUB_RUNNING_IMAGE_REF_CELL1"; fi
        if [[ "$target" == *-cell-2 ]] && [ -n "${STUB_RUNNING_IMAGE_REF_CELL2:-}" ]; then ref="$STUB_RUNNING_IMAGE_REF_CELL2"; fi
        if [[ "$target" == *-cell-1 ]] && [ -n "${STUB_RUNNING_IMAGE_ID_CELL1:-}" ]; then img_id="$STUB_RUNNING_IMAGE_ID_CELL1"; fi
        if [[ "$target" == *-cell-2 ]] && [ -n "${STUB_RUNNING_IMAGE_ID_CELL2:-}" ]; then img_id="$STUB_RUNNING_IMAGE_ID_CELL2"; fi
        svc_name="${target#cid-}"
        if [ ! -f "$STUB_DIR/running_img.${svc_name}" ]; then printf '%s\n' "$img_id" > "$STUB_DIR/running_img.${svc_name}"; fi
        printf '%s %s\n' "$ref" "$img_id" ;;
      "{{.Image}}")
        svc_name="${target#cid-}"
        if [[ "$svc_name" == elsa-*-db ]]; then echo "${STUB_DB_RUNS-sha256:stub-db}"; exit "${STUB_DB_INSPECT_RC:-0}"; fi
        if [ -n "${STUB_WRONG_IMAGE_CELL:-}" ] && [ "$target" = "cid-${STUB_WRONG_IMAGE_CELL}" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then
          echo "sha256:wrong-old-image"
        elif [ -n "${STUB_SECOND_CID_WRONG_IMG:-}" ] && [ "$target" = "cid-extra-${STUB_SECOND_CID_WRONG_IMG}" ]; then
          echo "sha256:wrong-old-image"
        elif [ -f "$STUB_DIR/running_img.${svc_name}" ]; then
          cat "$STUB_DIR/running_img.${svc_name}"
        else
          pool_key="DESKTOP"
          if [[ "$target" == *saas* ]]; then pool_key="SAAS"; fi
          env_img="$(grep -m1 "^TAMMA_ELSA_${pool_key}_IMAGE=" "$STUB_DIR/.env" 2>/dev/null | cut -d= -f2- || echo "ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4")"
          id_for_ref "$env_img"
        fi ;;
      *".State.StartedAt"*)
        svc_name="${target#cid-}"; if [[ "$svc_name" == elsa-desktop-db* ]]; then svc_name="elsa-desktop-db"; fi
        if [ "${STUB_NO_START_TIME:-}" = "$svc_name" ]; then echo "cannot inspect" >&2; exit 1; fi
        if [ -f "$STUB_DIR/started.$svc_name" ]; then cat "$STUB_DIR/started.$svc_name"; exit 0; fi
        echo "${STUB_STARTED_AT:-2026-01-01T00:00:00Z}" ;;
      *".State.Running"*)
        svc_name="${target#cid-}"
        if [ "${STUB_INSPECT_FAILS_LATE:-0}" = "1" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then
          exit 1
        fi
        if [ -n "${STUB_CUSTOM_CELL_STATE:-}" ] && [ -f "$STUB_DIR/state/move-desktop.env" ] && grep -q '^CELLS_STARTED=yes$' "$STUB_DIR/state/move-desktop.env" 2>/dev/null; then
          if [ "${STUB_CUSTOM_CELL_STATE_CELL1_ONLY:-0}" != "1" ] || [ "$target" = "cid-desktop-cell-1" ]; then
            printf '%s\n' "$STUB_CUSTOM_CELL_STATE"
          else
            echo "exited false"
          fi
        elif [ "${STUB_CONFIRM_STOP_FAILS:-0}" = "1" ] && [ -f "$STUB_DIR/stop_attempted" ]; then
          if [ -n "${STUB_CONFIRM_STOP_OUTPUT+x}" ]; then
            printf '%s\n' "$STUB_CONFIRM_STOP_OUTPUT"
          else
            echo "running true"
          fi
        elif [ -n "${STUB_SECOND_CID_RUNNING:-}" ] && [ "$target" = "cid-extra-${STUB_SECOND_CID_RUNNING}" ]; then
          echo "running true"
        elif [ -f "$STUB_DIR/cell_state.${svc_name}" ]; then
          cat "$STUB_DIR/cell_state.${svc_name}"
        else
          echo "exited false"
        fi ;;
      *)
        if [ "${STUB_UNCLEAN:-0}" = "1" ]; then echo "exited 137 false"
        elif [ -n "${STUB_SECOND_CID_UNCLEAN:-}" ] && [ "$target" = "cid-extra-${STUB_SECOND_CID_UNCLEAN}" ]; then echo "exited 137 false"
        else echo "exited 0 false"; fi ;;
    esac
    exit 0 ;;
  exec)
    while [[ "${1:-}" == -* ]]; do shift; done
    shift
    if [ "${1:-}" = "env" ]; then
      shift
      while [[ "${1:-}" == *=* ]]; do
        printf 'db_env %s\n' "$1" >> "$STUB_LOG"
        shift
      done
    fi
    if [ "${1:-}" = "timeout" ]; then
      shift
      if [ "${1:-}" = "-k" ]; then shift 2; fi
      shift
    fi
    case "${1:-}" in
      pg_isready) printf 'db_isready\n' >> "$STUB_LOG"; exit 0 ;;
      pg_dump) printf 'db_dump\n' >> "$STUB_LOG"; if [ "${STUB_DUMP_FAILS:-0}" = "1" ]; then exit 1; fi; printf 'PGDMP-stub\n'; exit 0 ;;
      pg_restore) printf 'db_restore_verify\n' >> "$STUB_LOG"; cat >/dev/null; exit "${STUB_VERIFY_RC:-0}" ;;
      df) printf 'Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda 9999999 1000 9998999 1%% /var/lib/postgresql/data\n'; exit 0 ;;
      sh)
        printf 'db_sh\n' >> "$STUB_LOG"
        if grep -q 'PGAPPNAME' <<<"$*"; then printf 'db_pgappname\n' >> "$STUB_LOG"; fi
        sql="$(cat || true)"
        cell_addrs_arg=""
        for a in "$@"; do
          case "$a" in cell_addrs=*) cell_addrs_arg="${a#cell_addrs=}" ;; esac
        done
        if grep -q "pg_terminate_backend" <<<"$sql"; then
          printf 'db_terminate_sessions\n' >> "$STUB_LOG"
          printf 'db_clear_cell_addrs %s\n' "$cell_addrs_arg" >> "$STUB_LOG"
          if grep -q "application_name" <<<"$sql"; then printf 'db_terminate_app_name\n' >> "$STUB_LOG"; fi
          if grep -q "datname IN ('elsa', 'postgres')" <<<"$sql" && grep -q "client_addr IS NULL" <<<"$sql" && grep -q "application_name = :'app'" <<<"$sql" && grep -q "NOT EXISTS (SELECT 1 FROM foreign_sessions)" <<<"$sql"; then
            printf 'db_terminate_scoped_pred\n' >> "$STUB_LOG"
          fi
          if [ "${STUB_FOREIGN_IN_CLEAR:-0}" = "1" ]; then
            echo "1|0"
            exit 0
          fi
          if [ "${STUB_STUCK_DB_SESSIONS:-0}" = "1" ]; then
            echo "0|0"
            exit 0
          fi
          rm -f "$STUB_DIR/leftover_sessions"
          if grep -q "datname IN ('elsa', 'postgres')" <<<"$sql" && grep -q "application_name" <<<"$sql"; then
            rm -f "$STUB_DIR/leftover_postgres_app_session"
          fi
          echo "0|0"
        elif grep -q "pg_stat_activity" <<<"$sql" && grep -q "ORDER BY pid" <<<"$sql"; then
          printf '%s|no|tcp\n' "${STUB_FOREIGN_APP_NAME:-pg_dump}"
        elif grep -q "pg_stat_activity" <<<"$sql" && grep -q "COUNT" <<<"$sql"; then
          if grep -q "AND NOT (" <<<"$sql"; then
            printf 'db_foreign_check_addrs %s\n' "$cell_addrs_arg" >> "$STUB_LOG"
            if [ "${STUB_FOREIGN_DB_LOOKUP_FAILS:-0}" = "1" ]; then
              exit 1
            elif [ "${STUB_FOREIGN_PG_DUMP:-0}" = "1" ] \
              || { [ "${STUB_FOREIGN_PG_DUMP_LATE:-0}" = "1" ] && grep -q '^stuck_report$' "$STUB_LOG" 2>/dev/null; }; then
              echo "1"
            else
              echo "0"
            fi
          elif [ "${STUB_STUCK_DB_SESSIONS:-0}" = "1" ] || [ -f "$STUB_DIR/leftover_sessions" ] \
            || { [ -f "$STUB_DIR/leftover_postgres_app_session" ] && grep -q "application_name" <<<"$sql"; }; then
            echo "1"
          else
            echo "0"
          fi
        fi
        if grep -q 'WorkflowInstances' <<<"$sql"; then
          # STUB_OPEN_RUNS is what the database answers, STUB_OPEN_RUNS_RC how the command ends; with
          # STUB_OPEN_RUNS_LATE=1 only once the cells are stopped, =sessions once their sessions are ended.
          printf 'db_open_runs\n' >> "$STUB_LOG"
          if [ "${STUB_OPEN_RUNS_LATE:-0}" = "1" ] && ! grep -q '^compose stop .*desktop-cell-1' "$STUB_LOG"; then echo none; exit 0; fi
          if [ "${STUB_OPEN_RUNS_LATE:-0}" = "sessions" ] && ! grep -q '^db_terminate_sessions$' "$STUB_LOG"; then echo none; exit 0; fi
          if [ "${STUB_OPEN_RUNS:-none}" = "fails" ]; then exit 1; fi
          if [ -n "${STUB_OPEN_RUNS_ON:-}" ]; then if [ "$(db_vol)" = "$STUB_OPEN_RUNS_ON" ]; then echo some; else echo none; fi; exit 0; fi
          printf '%s\n' "${STUB_OPEN_RUNS:-none}"
          exit "${STUB_OPEN_RUNS_RC:-0}"
        fi
        if grep -q "KeyValuePairs" <<<"$sql"; then
          if [ "${STUB_FLOW_INDEX_FAIL:-0}" = "1" ]; then exit 1; fi
          if [ "${STUB_POST_INDEX_FAIL:-0}" = "1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then exit 1; fi
          if [ -n "${STUB_POST_INDEX_JSON:-}" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            # With STUB_POST_INDEX_ONCE the store answers once and can't be read after that.
            if [ "${STUB_POST_INDEX_ONCE:-0}" = "1" ]; then
              if [ -f "$STUB_DIR/post_index_read" ]; then exit 1; fi
              : > "$STUB_DIR/post_index_read"
            fi
            # With STUB_POST_INDEX_SLOW every answer after the first takes longer than the time that is left.
            if [ "${STUB_POST_INDEX_SLOW:-0}" = "1" ]; then
              if [ -f "$STUB_DIR/post_index_read" ]; then : > "$STUB_DIR/post_index_slow"; sleep 60; fi
              : > "$STUB_DIR/post_index_read"
            fi
            printf '%s\n' "$STUB_POST_INDEX_JSON"; exit 0
          fi
          if [ -n "${STUB_FLOW_INDEX_JSON:-}" ]; then
            printf '%s\n' "$STUB_FLOW_INDEX_JSON"
          else
            # Default valid signed flow index: channel=production, seq=5, hold-notes@1.0.0 (engine >=1)
            python3 -c '
import base64, json, os
ch = os.environ.get("STUB_FLOW_CHANNEL", "production")
seq = int(os.environ.get("STUB_FLOW_SEQ", "5"))
payload = {
    "schema": "tamma.flow-index.v1",
    "target": "brain",
    "channel": ch,
    "seq": seq,
    "commit": "0000000",
    "flows": {
        "hold-notes": {
            "enabled": True,
            "active": "1.0.0",
            "versions": {
                "1.0.0": {
                    "path": "flows/hold-notes/1.0.0.json",
                    "sha256": "a" * 64,
                    "size": 100,
                    "requires": {"engine": ">=1"},
                }
            },
        }
    },
}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
print(json.dumps({"schema": "tamma.signed-flow-index.v1", "payload": b64, "signatures": []}))
'
          fi
          exit 0
        fi
        if grep -q "pg_control_system" <<<"$sql"; then
          if [ -n "${STUB_DATA_ID_RC:-}" ]; then exit "$STUB_DATA_ID_RC"; fi
          # The database doesn't answer this once cells were started, or not until something was started.
          if [ "${STUB_DATA_ID_NOT:-}" = "after-start" ] && grep -q '^compose up .*-cell-' "$STUB_LOG"; then exit 1; fi
          if [ "${STUB_DATA_ID_NOT:-}" = "before-start" ] && ! grep -q '^compose up ' "$STUB_LOG"; then exit 1; fi
          printf '%s %s\n' "$(db_data_id)" "${STUB_DATA_DIR:-/var/lib/postgresql/data}"; exit 0
        fi
        if grep -q "DROP DATABASE" <<<"$sql"; then printf 'db_drop\n' >> "$STUB_LOG"; printf 'db_drop_on %s\n' "$(db_vol)" >> "$STUB_LOG"; fi
        if [ "${STUB_DB_CREATE_FAILS:-0}" = "1" ] && grep -q "CREATE DATABASE" <<<"$sql"; then exit 1; fi
        if [ "${STUB_DB_SWAP:-}" = "create" ] && grep -q "CREATE DATABASE" <<<"$sql"; then echo tamma-cells_earlier-pg > "$STUB_DIR/db_mount"; fi
        if grep -q "pg_restore" <<<"$*"; then printf 'db_restore\n' >> "$STUB_LOG"; fi
        if grep -q "pg_database_size" <<<"$sql"; then echo "1048576"; fi
        exit 0 ;;
    esac
    exit 0 ;;
  compose)
    profiles=" "
    while [ "$#" -gt 0 ]; do
      case "$1" in --profile) profiles+="$2 "; shift 2 ;; -f|-p) shift 2 ;; *) break ;; esac
    done
    sub="${1:-}"; shift || true
    printf 'compose %s %s\n' "$sub" "$*" >> "$STUB_LOG"
    # As with Compose: a service of a profile that is not on can be named, but not one that depends on such a service.
    case "$sub $*" in
      st[oa]*cloudflared-studio-*) if [[ "$profiles" != *" studio "* ]]; then echo "no such service: studio-desktop" >&2; exit 1; fi ;;
    esac
    case "$sub" in
      stop)
        # The Studio's services: STUB_STUDIO_STAYS=<exit code> leaves them running.
        if [[ "$*" == *studio-* ]]; then
          if [ -n "${STUB_STUDIO_STAYS:-}" ]; then exit "$STUB_STUDIO_STAYS"; fi
          : > "$STUB_DIR/studio_off"; exit 0
        fi
        # Docker has taken the stop but not ended it: the script is killed, or the command fails.
        case "${STUB_STOP_CUT:-}" in
          kill) kill -9 "$(find_script_pid)"; exit 1 ;;
          fail) exit 1 ;;
        esac
        if [ -n "${STUB_STOP_STARTED_MARKER:-}" ]; then : > "$STUB_STOP_STARTED_MARKER"; fi
        if [ "${STUB_STOP_FAIL_ONCE_KEEP_RUNNING:-0}" = "1" ] && [ ! -f "$STUB_DIR/stop_attempted" ]; then
          : > "$STUB_DIR/stop_attempted"
          echo "running true" > "$STUB_DIR/cell_state.desktop-cell-1"
          echo "running true" > "$STUB_DIR/cell_state.desktop-cell-2"
          exit 1
        fi
        : > "$STUB_DIR/stop_attempted"
        if [ -n "${STUB_STOP_HOLD:-}" ]; then
          trap '' TERM
          while [ -f "$STUB_STOP_HOLD" ]; do sleep 0.1 9>&-; done
          echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-1"
          echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-2"
          printf 'stop_ended\n' >> "$STUB_LOG"; exit 0
        fi
        if [ "${STUB_LIMIT_HIT:-}" = "stop" ] && [ ! -f "$STUB_DIR/limit_stop_hit" ]; then
          : > "$STUB_DIR/limit_stop_hit"
          exec sleep 60 9>&-
        fi
        # A signal while cells are still stopping; the docker command goes on for a moment.
        if [ -n "${STUB_SIGNAL_IN_STOP:-}" ]; then
          sig_target="$(find_script_pid)"
          [ -n "$sig_target" ] && kill -s "$STUB_SIGNAL_IN_STOP" "$sig_target"
          sleep 1 9>&-
        fi
        echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-1"
        echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-2"
        rm -f "$STUB_DIR/old_db."*
        # Somebody else puts the database on another volume meanwhile: STUB_DB_SWAP=stop, or =create after the new database.
        if [ "${STUB_DB_SWAP:-}" = "stop" ]; then echo tamma-cells_earlier-pg > "$STUB_DIR/db_mount"; fi
        printf 'stop_ended\n' >> "$STUB_LOG"; exit 0 ;;
      up)
        printf 'up_env %s\n' "${TAMMA_ELSA_DESKTOP_IMAGE-none}${TAMMA_ELSA_SAAS_IMAGE-none}${TAMMA_ELSA_SERVER_IMAGE-none}" >> "$STUB_LOG"
        if [ "${STUB_LIMIT_HIT:-}" = "up" ]; then exec sleep 60 9>&-; fi
        if [ "${STUB_UP_FAILS:-0}" = "1" ]; then exit 1; fi
        if [[ "$*" == *--no-recreate* ]] && [[ "$*" == *-cell-* ]]; then
          if [ "${STUB_GOBACK_UP_FAILS:-0}" = "1" ]; then
            echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-1"
            echo "exited false" > "$STUB_DIR/cell_state.desktop-cell-2"
            exit 1
          fi
          up_target="$(find_script_pid)"
          for s in ${STUB_SIGNALS_IN_BACK:-}; do [ -n "$up_target" ] && kill -s "$s" "$up_target"; sleep 0.1 9>&-; done
          if [ -n "${STUB_BACK_MARKER:-}" ]; then echo "$up_target" > "$STUB_BACK_MARKER.tmp"; mv "$STUB_BACK_MARKER.tmp" "$STUB_BACK_MARKER"; while [ -f "$STUB_BACK_HOLD" ]; do sleep 0.1 9>&-; done; fi
        elif [ "${STUB_UP_FAILS_NO_CONTAINER:-0}" = "1" ]; then
          : > "$STUB_DIR/no_containers"
          rm -f "$STUB_DIR/running_img.desktop-cell-1" "$STUB_DIR/running_img.desktop-cell-2" "$STUB_DIR/cell_state.desktop-cell-1" "$STUB_DIR/cell_state.desktop-cell-2"
          exit 1
        fi
        rm -f "$STUB_DIR/no_containers"
        # The database starts by itself or with its cells; without its volume Compose makes an empty one.
        if [ -f "$STUB_DIR/no_db_volume" ]; then printf 'new_db_volume\n' >> "$STUB_LOG"; fi
        if [[ "$*" == *elsa-desktop-db* ]] && [ "${STUB_DB_UP_FAILS:-0}" = "1" ]; then exit 1; fi
        if [ -f "$STUB_DIR/removed.elsa-desktop-db" ] || [ -f "$STUB_DIR/stopped.elsa-desktop-db" ] || { [ "${STUB_DB_NEW_ID:-0}" = "1" ] && [[ "$*" != *--no-recreate* ]]; }; then
          for c in desktop-cell-1 desktop-cell-2; do
            if [ "$(cat "$STUB_DIR/cell_state.$c" 2>/dev/null)" = "running true" ]; then : > "$STUB_DIR/old_db.$c"; fi
          done
        fi
        if [ -f "$STUB_DIR/removed.elsa-desktop-db" ] || { [ "${STUB_DB_NEW_ID:-0}" = "1" ] && [[ "$*" != *--no-recreate* ]]; }; then db_new_container; fi
        rm -f "$STUB_DIR/removed.elsa-desktop-db" "$STUB_DIR/stopped.elsa-desktop-db"
        if [ "${STUB_DB_NEW_ID:-0}" = "1" ]; then echo "${db_id}x" > "$STUB_DIR/db_id"; fi
        # The database gets other data in the very start of the cells.
        if [ "${STUB_DB_SWAP_UP:-0}" = "1" ] && [[ "$*" == *-cell-* ]]; then db_new_container; fi
        if [[ "$*" == *-cell-* ]]; then printf 'cells_on %s\n' "$(db_vol)" >> "$STUB_LOG"; fi
        # The move is killed when Compose has replaced the database and not yet started a cell.
        if [ "${STUB_KILL_IN_UP:-0}" = "1" ] && [[ "$*" == *-cell-* ]]; then kill -9 "$(find_script_pid)"; exit 1; fi
        case "${STUB_DB_AFTER_UP:-}" in none) touch "$STUB_DIR/removed.elsa-desktop-db" ;; two) touch "$STUB_DIR/two_dbs" ;; esac
        # One cell comes up, and Compose gives up on the other.
        if [ "${STUB_UP_BREAKS:-0}" = "1" ] && [[ "$*" == *-cell-* ]]; then echo "running true" > "$STUB_DIR/cell_state.desktop-cell-1"; echo "container is unhealthy" >&2; exit 1; fi
        # Cells that lost their database and neither end nor get healthy: Compose leaves them as they are and gives up.
        if [ "${STUB_CELLS_END:-}" = "never" ] && [[ "$*" == *-cell-* ]] && ls "$STUB_DIR"/old_db.* >/dev/null 2>&1; then echo "container is unhealthy" >&2; exit 1; fi
        # Record running container image IDs from .env (matching real Compose recreate/start).
        for a in "$@"; do
          if [[ "$a" =~ ^(desktop|saas)-cell-[12]$ ]]; then
            pk="$( [ "${a%%-*}" = desktop ] && echo DESKTOP || echo SAAS )"
            eimg="$(grep -m1 "^TAMMA_ELSA_${pk}_IMAGE=" "$STUB_DIR/.env" 2>/dev/null | cut -d= -f2- || true)"
            if [ -n "$eimg" ]; then id_for_ref "$eimg" > "$STUB_DIR/running_img.${a}"; fi
            # A new start, after the database's.
            if [ -f "$STUB_DIR/started.elsa-desktop-db" ] && [ "$(cat "$STUB_DIR/cell_state.${a}" 2>/dev/null)" != "running true" ]; then echo "2026-01-02T00:00:09.5Z" > "$STUB_DIR/started.${a}"; fi
            echo "running true" > "$STUB_DIR/cell_state.${a}"
            rm -f "$STUB_DIR/removed.${a}" "$STUB_DIR/stopped.${a}"
          fi
        done
        # The new start doesn't answer either.
        if [ "${STUB_STUCK_AGAIN:-0}" = "1" ] && [[ "$*" == *-cell-* ]]; then : > "$STUB_DIR/old_db.desktop-cell-2"; echo "container is unhealthy" >&2; exit 1; fi
        exit 0 ;;
      start) if [ "${STUB_STUDIO_START_RC:-0}" = "0" ]; then rm -f "$STUB_DIR/studio_off"; fi; exit "${STUB_STUDIO_START_RC:-0}" ;;
      config)
        if [[ "$*" == *"--format json"* ]]; then
          python3 -c 'import json; print(json.dumps({"services": {f"elsa-{p}-db": {"image": "'"${STUB_DB_REF:-postgres:16-alpine}"'", "volumes": [{"type": "volume", "source": f"elsa-{p}-pg", "target": "/var/lib/postgresql/data"}]} for p in ("desktop", "saas")}, "volumes": {"elsa-desktop-pg": {"name": "'"$db_vol_named"'"}, "elsa-saas-pg": {"name": "tamma-cells_elsa-saas-pg"}}}))'
          exit "${STUB_CONFIG_JSON_RC:-0}"
        fi
        printf 'config_image %s\n' "${TAMMA_ELSA_DESKTOP_IMAGE:-none}" >> "$STUB_LOG"
        if [ "${STUB_CONFIG_LATE_FAILS:-0}" = "1" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then exit 1; fi
        exit 0 ;;
      ps)
        if [ "${STUB_HANG_CMD:-}" = "ps" ]; then exec sleep 60 9>&-; fi
        ps_svc="stub" ps_only_running=1
        for a in "$@"; do
          if [ "$a" = "-aq" ] || [ "$a" = "-a" ]; then ps_only_running=0; fi
          if [[ "$a" =~ ^(desktop|saas)-cell-[12]$ ]] || [[ "$a" =~ ^elsa-(desktop|saas)-db$ ]]; then ps_svc="$a"; fi
        done
        if [[ "$ps_svc" == elsa-*-db ]]; then
          if [ "${STUB_DB_PS_FAILS:-0}" = "1" ]; then exit 1; fi
          if [ "${STUB_DB_PS_EMPTY:-0}" = "1" ]; then exit 0; fi
          # The first look at what runs after the cells' start finds no database; right after that it runs again.
          if [ "${STUB_DB_BLINKS:-0}" = "1" ] && [ "$ps_only_running" -eq 1 ] && [ ! -f "$STUB_DIR/db_blinked" ] && grep -q '^compose up .*-cell-' "$STUB_LOG"; then : > "$STUB_DIR/db_blinked"; exit 0; fi
        fi
        if [ -f "$STUB_DIR/no_containers" ] && [[ "$ps_svc" == desktop-* ]]; then
          exit 0
        fi
        if [ -f "$STUB_DIR/removed.$ps_svc" ]; then exit 0; fi
        if [ "$ps_only_running" -eq 1 ] && [ -f "$STUB_DIR/stopped.$ps_svc" ]; then exit 0; fi
        if [ -n "${STUB_MISSING_CONTAINER:-}" ] && [ "$ps_svc" = "$STUB_MISSING_CONTAINER" ] && [ -f "$STUB_DIR/state/move-desktop.env" ]; then
          if ! grep -q '^compose up --pull never -d --no-recreate' "$STUB_LOG" 2>/dev/null; then
            exit 0
          fi
        fi
        if [ "$ps_only_running" -eq 1 ] && [ "${STUB_NO_RUNNING_CELLS:-0}" = "1" ] && [[ "$ps_svc" == *-cell-* ]]; then
          if ! grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            exit 0
          fi
        fi
        if [ "$ps_only_running" -eq 1 ] && [ -n "${STUB_STOPPED_CELL:-}" ] && [ "$ps_svc" = "$STUB_STOPPED_CELL" ]; then
          exit 0
        fi
        if [ "${STUB_MANIFEST_RESTART_ONCE:-0}" = "1" ] && [ "$ps_svc" = "desktop-cell-1" ] && [ -f "$STUB_DIR/mf_restarted" ]; then
          echo "cid-${ps_svc}-restarted"
        elif [ "$ps_svc" = "elsa-desktop-db" ]; then
          echo "$db_id"; if [ -f "$STUB_DIR/two_dbs" ]; then echo "cid-second-db"; fi
        else
          echo "cid-${ps_svc}"
        fi
        if [ "$ps_only_running" -eq 0 ]; then
          if { [ -n "${STUB_SECOND_CID_RUNNING:-}" ] && [ "$ps_svc" = "$STUB_SECOND_CID_RUNNING" ]; } \
            || { [ -n "${STUB_SECOND_CID_UNCLEAN:-}" ] && [ "$ps_svc" = "$STUB_SECOND_CID_UNCLEAN" ]; } \
            || { [ -n "${STUB_SECOND_CID_WRONG_IMG:-}" ] && [ "$ps_svc" = "$STUB_SECOND_CID_WRONG_IMG" ]; }; then
            if [ "${STUB_SECOND_CID_LATE:-0}" != "1" ] || [ -f "$STUB_DIR/state/move-desktop.env" ]; then
              echo "cid-extra-${ps_svc}"
            fi
          fi
        fi
        exit 0 ;;
      exec)
        svc=""
        for a in "$@"; do
          if [[ "$a" =~ ^(desktop|saas)-cell-[12]$ ]]; then svc="$a"; break; fi
        done
        if [ -f "$STUB_DIR/stopped.$svc" ]; then echo "service \"$svc\" is not running" >&2; exit 1; fi
        if [[ "$*" == *"/internal/brain/v1/manifest"* ]]; then
          mt_arg="" prev_a=""
          for a in "$@"; do
            if [ "$prev_a" = "--max-time" ]; then mt_arg="$a"; break; fi
            prev_a="$a"
          done
          if [ -n "${STUB_MANIFEST_REQUIRE_MAX_TIME:-}" ] && [ "$mt_arg" != "$STUB_MANIFEST_REQUIRE_MAX_TIME" ]; then
            echo "manifest --max-time=${mt_arg} != ${STUB_MANIFEST_REQUIRE_MAX_TIME}" >&2; exit 2
          fi
          if [ "${STUB_MANIFEST_CHECK_SERIAL:-0}" = "1" ]; then
            mf_lock="$STUB_DIR/mf_inflight"
            if ! mkdir "$mf_lock" 2>/dev/null; then
              echo "concurrent manifest read detected" >&2; exit 99
            fi
            trap 'rmdir "$mf_lock" 2>/dev/null || true' EXIT
            if [ -n "${STUB_MANIFEST_TRACE:-}" ]; then
              printf '%s %s %s\n' "$svc" "$mt_arg" "$(date +%s)" >> "$STUB_MANIFEST_TRACE"
            fi
          fi
          if [ -n "${STUB_MANIFEST_DELAY_SECS:-}" ] && [ "$svc" = "${STUB_MANIFEST_DELAY_SVC:-desktop-cell-1}" ] && \
             { [ "${STUB_MANIFEST_DELAY_PHASE:-post}" != "post" ] || grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; }; then
            if [ -n "$mt_arg" ] && [ "$STUB_MANIFEST_DELAY_SECS" -gt "$mt_arg" ]; then
              sleep "$mt_arg"
              exit 28
            fi
            sleep "$STUB_MANIFEST_DELAY_SECS"
          fi
          if [[ "$svc" == saas-* ]]; then
            if [ "${STUB_OTHER_MANIFEST_FAIL:-0}" = "1" ]; then exit 1; fi
            if [ -n "${STUB_OTHER_MANIFEST_JSON:-}" ]; then
              printf '%s\n' "$STUB_OTHER_MANIFEST_JSON"; exit 0
            fi
            printf '{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"%s","seq":%s,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"%s","calls":{},"called_by":[]}]}\n' \
              "${STUB_FLOW_CHANNEL:-production}" "${STUB_FLOW_SEQ:-5}" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            exit 0
          fi
          if [ "${STUB_MANIFEST_FAIL:-0}" = "1" ]; then exit 1; fi
          if [ "${STUB_MANIFEST_EMPTY:-0}" = "1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then exit 0; fi
          if [ "${STUB_MANIFEST_BROKEN:-0}" = "1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then printf 'not-json\n'; exit 0; fi
          if [ -n "${STUB_MANIFEST_FAIL_N:-}" ] && [ "$svc" = "desktop-cell-1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            mf_file="${STUB_DIR}/mf_fail.count"; printf x >> "$mf_file"
            if [ "$(wc -c < "$mf_file" | tr -d ' ')" -le "$STUB_MANIFEST_FAIL_N" ]; then exit 28; fi
          fi
          if [ -n "${STUB_MANIFEST_HTTP_ERR_N:-}" ] && [ "$svc" = "desktop-cell-1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            mh_file="${STUB_DIR}/mf_http.count"; printf x >> "$mh_file"
            if [ "$(wc -c < "$mh_file" | tr -d ' ')" -le "$STUB_MANIFEST_HTTP_ERR_N" ]; then
              if [[ "$*" == *" -fsS "* ]]; then echo "curl: (22) The requested URL returned error: 503" >&2; exit 22; fi
              printf '{"error":"service unavailable"}\n'; exit 0
            fi
          fi
          # A complete answer, but the read ended with an error (as when the time ran out at the very end).
          if [ "${STUB_MANIFEST_FULL_BUT_ERR:-0}" = "1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            printf '{"manifest_version":1,"flow_store":{"channel":"production","seq":5},"flows":[{"flow_id":"hold-notes","version":"1.0.0","pools":["desktop","saas"],"sha256":"%s"}]}\n' "$(printf 'a%.0s' {1..64})"
            exit 28
          fi
          # The first N answers of cell 1 after the start still name an older list.
          if [ -n "${STUB_MANIFEST_BEHIND_N:-}" ] && [ "$svc" = "desktop-cell-1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            mb_file="${STUB_DIR}/mf_behind.count"; printf x >> "$mb_file"
            if [ "$(wc -c < "$mb_file" | tr -d ' ')" -le "$STUB_MANIFEST_BEHIND_N" ]; then
              printf '{"manifest_version":1,"flow_store":{"channel":"production","seq":4},"flows":[]}\n'; exit 0
            fi
          fi
          if [ "${STUB_MANIFEST_RESTART_ONCE:-0}" = "1" ] && [ "$svc" = "desktop-cell-1" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null && [ ! -f "$STUB_DIR/mf_restarted" ]; then
            : > "$STUB_DIR/mf_restarted"
            printf '{"manifest_version":1,"cell_version":"stub","engine_version":29,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[]}\n'
            exit 0
          fi
          if [ -n "${STUB_POST_MANIFEST_JSON:-}" ] && grep -q '^compose up ' "$STUB_LOG" 2>/dev/null; then
            printf '%s\n' "$STUB_POST_MANIFEST_JSON"; exit 0
          fi
          if [ "$svc" = "desktop-cell-2" ] && [ -n "${STUB_MANIFEST_CELL2_JSON:-}" ]; then
            printf '%s\n' "$STUB_MANIFEST_CELL2_JSON"; exit 0
          fi
          if [ -n "${STUB_MANIFEST_JSON:-}" ]; then
            printf '%s\n' "$STUB_MANIFEST_JSON"; exit 0
          fi
          printf '{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"%s","seq":%s,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"%s","calls":{},"called_by":[]}]}\n' \
            "${STUB_FLOW_CHANNEL:-production}" "${STUB_FLOW_SEQ:-5}" "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
          exit 0
        fi
        # The two switches for every cell mean the pool that moves (desktop in all tests).
        if [[ "$svc" == saas-* ]] && [ "$svc" != "${STUB_UNHEALTHY_CELL:-}" ]; then
          printf '{"ready":true,"flows":{"channel":"%s","seq":%s,"checked_at":"2099-01-01T00:00:00Z","last_failure":null}}\n' \
            "${STUB_FLOW_CHANNEL:-production}" "${STUB_FLOW_SEQ:-5}"
          exit 0
        fi
        if [ "${STUB_FLOW_UNREADABLE:-0}" = "1" ]; then exit 1; fi
        # A cell that runs and doesn't answer; and one that answers only after some questions.
        if [ "${STUB_CELLS_END:-}" = "never" ] && [ -f "$STUB_DIR/old_db.$svc" ]; then exit 28; fi
        if [ -n "${STUB_ANSWERS_LATE:-}" ] && [ "$svc" = "desktop-cell-2" ]; then
          printf x >> "$STUB_DIR/late.count"
          if [ "$(wc -c < "$STUB_DIR/late.count" | tr -d ' ')" -le "$STUB_ANSWERS_LATE" ]; then exit 28; fi
        fi
        hc_fail=0
        case "${STUB_FAIL_HEALTH_PHASE:-}" in
          pre_reopen)
            if [ -f "$STUB_DIR/state/pin-desktop.env" ] && ! grep -q '/v1/admin/cells/register' "$STUB_LOG" 2>/dev/null; then
              hc_fail=1
            fi ;;
          post_reopen_cell2)
            if [ "$svc" = "desktop-cell-2" ] && grep -q '/v1/admin/cells/register' "$STUB_LOG" 2>/dev/null; then
              hc_fail=1
            fi ;;
          after_back_open)
            if grep -q '^compose up --pull never -d --no-recreate' "$STUB_LOG" 2>/dev/null && grep -q '/v1/admin/cells/register' "$STUB_LOG" 2>/dev/null; then
              hc_fail=1
            fi ;;
        esac
        if [ -n "${STUB_FAIL_HEALTH_AFTER:-}" ]; then
          hc_file="${STUB_DIR}/hc.count"
          printf x >> "$hc_file"
          hc_n="$(wc -c < "$hc_file" | tr -d ' ')"
          if [ "$hc_n" -gt "$STUB_FAIL_HEALTH_AFTER" ]; then hc_fail=1; fi
        fi
        f_ch="${STUB_FLOW_CHANNEL:-production}"
        f_seq="${STUB_FLOW_SEQ:-5}"
        f_chk="${STUB_FLOW_CHECKED_AT:-\"2099-01-01T00:00:00Z\"}"
        f_fail="${STUB_FLOW_LAST_FAILURE:-null}"
        if [ "$svc" = "desktop-cell-2" ]; then
          [ -n "${STUB_FLOW_CELL2_CHANNEL:-}" ] && f_ch="$STUB_FLOW_CELL2_CHANNEL"
          [ -n "${STUB_FLOW_CELL2_SEQ:-}" ] && f_seq="$STUB_FLOW_CELL2_SEQ"
          [ -n "${STUB_FLOW_CELL2_CHECKED_AT:-}" ] && f_chk="$STUB_FLOW_CELL2_CHECKED_AT"
          [ -n "${STUB_FLOW_CELL2_LAST_FAILURE:-}" ] && f_fail="$STUB_FLOW_CELL2_LAST_FAILURE"
        fi
        if [ "$hc_fail" -eq 1 ] || [ "${STUB_UNHEALTHY:-0}" = "1" ] || { [ -n "${STUB_UNHEALTHY_CELL:-}" ] && [ "$svc" = "$STUB_UNHEALTHY_CELL" ]; }; then
          printf '{"ready":false,"flows":{"channel":"%s","seq":%s,"checked_at":%s,"last_failure":%s}}\n' \
            "$f_ch" "$f_seq" "$f_chk" "$f_fail"
        elif [ "${STUB_FLOW_NO_FLOWS:-0}" = "1" ]; then
          printf '{"ready":true}\n'
        else
          printf '{"ready":true,"flows":{"channel":"%s","seq":%s,"checked_at":%s,"last_failure":%s}}\n' \
            "$f_ch" "$f_seq" "$f_chk" "$f_fail"
        fi
        exit 0 ;;
    esac
    ;;
esac
STUB
chmod +x "$stub/u/bin/curl" "$stub/u/bin/docker"
REAL_PYTHON3="$(command -v python3)"
cat > "$stub/u/bin/python3" <<STUB
#!/usr/bin/env bash
REAL_PY="${REAL_PYTHON3}"
if [ "\${STUB_FAIL_CELLS_STARTED_WRITE:-0}" = "1" ] && [[ "\$*" == *"CELLS_STARTED=yes"* ]]; then
  exit 1
fi
# The disk takes nothing more once cells were started, or not the line that a stop may come.
if [ "\${STUB_NO_WRITE:-}" = "after-start" ] && [[ "\$*" == *"os.replace(tmp, path)"* ]] && grep -q '^compose up .*-cell-' "\$STUB_LOG"; then exit 1; fi
if [ "\${STUB_NO_WRITE:-}" = "note" ] && [[ "\$*" == *"STOP_GIVEN=yes"* ]]; then exit 1; fi
if [ -n "\${STUB_TIMEOUT_DONE_VALIDATE:-}" ] && [[ "\$*" == *"done-desktop.env"* ]]; then
  sleep 60 9>&-
fi
if [ -n "\${STUB_ATOMIC_WRITE_MARKER:-}" ] && [[ "\$*" == *"os.replace(tmp, path)"* ]] && [ ! -f "\${STUB_ATOMIC_WRITE_MARKER}" ]; then
  : > "\${STUB_ATOMIC_WRITE_MARKER}"
  trap '' TERM
  while [ -f "\${STUB_ATOMIC_WRITE_HOLD}" ]; do sleep 0.1 9>&-; done
fi
# With STUB_STATES every state that is written to the move file is noted there.
if [ -n "\${STUB_STATES:-}" ] && [[ "\$*" == *"/move-desktop.env OP_ID="* ]]; then
  data="\${*: -1}" state=""
  for k in MOVE_ACTION PHASE DB_STATE CELLS_STARTED; do
    v="\${data#*\$'\n'"\$k"=}"; v="\${v%%\$'\n'*}"; state="\$state/\${v//\'/}"
  done
  printf '%s\n' "\${state#/}" >> "\$STUB_STATES"
fi
exec "\$REAL_PY" "\$@"
STUB
chmod +x "$stub/u/bin/python3"

# Stage a test copy of the move scripts alongside a test paused-runs.sh listing the
# synthetic tags used by existing stub tests (no production off-switches).
mkdir -p "$stub/u/scripts"
cp "$upgrade" "$invoke" deploy/hetzner/run-pool-move-remote.sh "$stub/u/scripts/"
cat > "$stub/u/scripts/paused-runs.sh" <<'PAUSED_STUB'
#!/usr/bin/env bash
set -euo pipefail
if [ "${1:-}" = "--engine-of" ]; then
  ref="${2:-}"
  tag="${ref##*:}"
  case "$tag" in
    sha-6ddd6c0*|sha-c9dc5e4*) echo 25 ;;
    sha-7b9904a*) echo 27 ;;
    sha-e290001*|sha-e290002*) echo 29 ;;
    sha-e300001*) echo 30 ;;
    sha-b1be75c*|sha-deadbee*|sha-unlisted*) ;;
    sha-*) echo 26 ;;
  esac
  exit 0
fi
exit 0
PAUSED_STUB
chmod +x "$stub/u/scripts/paused-runs.sh"

# Added to a run_u that waits something out: the script's clock moves with its short sleeps, which take no time.
cat > "$stub/clock" <<'STUB'
if [[ "$0" == */upgrade-cell-pool.sh ]]; then
  sleep() { if [[ "$1" =~ ^[1-5]$ ]]; then SECONDS=$((SECONDS + $1)); set -- 0.1; fi; command sleep "$@"; }
fi
STUB
fast="BASH_ENV=$stub/clock"

run_u() {
  local op_id="$1" action="$2"; shift 2
  # The script's own times hold here, so that a busy machine changes nothing. Only what never gets well is given up
  # sooner: a cell that stays unhealthy or never answers, and, after the first try, a flow list that can't be read.
  local arg limits=(MANIFEST_RETRY_INTERVAL=1)
  for arg in "$@"; do
    case "$arg" in
      STUB_UNHEALTHY=1|STUB_UNHEALTHY_CELL=desktop-*|STUB_WRONG_IMAGE_CELL=*) limits+=(WAIT_TIMEOUT=2 STUCK_AFTER=10 "$fast") ;;
      STUB_CELLS_END=never) limits+=(STUCK_AFTER=10 "$fast") ;;
      STUB_MANIFEST_FAIL=1|STUB_MANIFEST_*_N=99|STUB_MANIFEST_EMPTY=1|STUB_MANIFEST_BROKEN=1|STUB_MANIFEST_FULL_BUT_ERR=1) limits+=(MANIFEST_RETRY_INTERVAL=120) ;;
      STUB_RUN_ATTEMPT=*) echo "BUG: pass STUB_RUN_ATTEMPT as env before run_u, not as an arg" >&2; return 99 ;;
    esac
  done
  local pool="${STUB_POOL:-desktop}"
  local attempt="${STUB_RUN_ATTEMPT-1}"
  if [ "${STUB_NO_DEFAULT_RELAY:-0}" != "1" ] && [ -w "$stub/u/.env" ]; then
    if ! grep -q '^FLOWS_DESKTOP_RELAY_URL=' "$stub/u/.env" 2>/dev/null; then
      printf 'FLOWS_DESKTOP_RELAY_URL=http://flow-relay-desktop:8080/v1/lite/flow-store\n' >> "$stub/u/.env"
    fi
    if ! grep -q '^FLOWS_SAAS_RELAY_URL=' "$stub/u/.env" 2>/dev/null; then
      printf 'FLOWS_SAAS_RELAY_URL=http://flow-relay-saas:8080/v1/lite/flow-store\n' >> "$stub/u/.env"
    fi
  fi
  printf '%s' "test-admin-secret" | env PATH="$stub/u/bin:$PATH" \
    OP_ID="$op_id" RUN_ATTEMPT="$attempt" STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 "${limits[@]}" \
    "$@" bash "$stub/u/scripts/upgrade-cell-pool.sh" "$action" "$stub/u/docker-compose.cells.yml" -- "$pool"
}

# Kills the $1 that waits at its TEST_KILL_AT, as its marker $2 shows, with the sleep it waits in, which has the lock, too.
# $3 is its job. It is stopped first: without its sleep it would go on for a moment and start something else.
kill_move() {
  local pid
  for _ in $(seq 1 600); do [ -f "$2" ] && break; sleep 0.1; done
  if [ ! -f "$2" ]; then fail "the $1 never came to where it is to be killed"; wait "$3" || true; return 0; fi
  pid="$(pgrep -f "upgrade-cell-pool.sh $1 $stub/u/docker-compose.cells.yml" | head -n1)"
  # -9: while a pool opens, the script and what it starts ignore TERM.
  kill -STOP "$pid"; pkill -9 -P "$pid" sleep || true; kill -9 "$pid"; wait "$3" || true
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "the killed $1 left the lock behind"
}

# A second signal that arrives before the clean-up's first line does not skip the way back.
{
  awk '/^finish\(\) \{/{on=1} on{print} on && /^}$/{exit}' "$upgrade"
  grep -E "^trap 'finish" "$upgrade" || true
  grep -E "^  trap 'finish 129' HUP" "$upgrade" || true
} > "$stub/finish.sh"
for first in 'kill -TERM $$; sleep 1' 'exit 1'; do
  out="$(bash -c '
    set -euo pipefail
    CAN_GO_BACK=1 trial_dump="" sent=0
    cleanup_stage() { :; }
    try_go_back() { CAN_GO_BACK=0; echo went-back; }
    . "$1"
    set -T
    trap '\''if [ "${FUNCNAME[0]:-}" = finish ] && [ "$sent" = 0 ]; then sent=1; kill -HUP $$; fi'\'' DEBUG
    eval "$2"' _ "$stub/finish.sh" "$first" 2>&1)" || true
  [ "$out" = "went-back" ] || fail "a second signal at the start of the clean-up ($first) gave [$out], want one way back"
done

# Gives a hand-written saved flow list the checksum the script checks.
add_checksum() {
  python3 -c 'import hashlib,json,sys; d=json.load(open(sys.argv[1])); d["checksum"]=hashlib.sha256(json.dumps(d,sort_keys=True).encode()).hexdigest(); json.dump(d,open(sys.argv[1],"w"),sort_keys=True)' "$1"
}
if ! command -v flock >/dev/null 2>&1; then
  if [ -n "${CI:-}" ]; then fail "flock is not installed: in CI the live flock & upgrade-cell-pool.sh stub checks have to run"
  else echo "SKIP: flock not installed on this host (live flock & upgrade-cell-pool.sh stub checks run on Linux/CI)"; fi
else
  # Point 3 live test: background process started under FD 9 (roll-cells watch_events) MUST NOT hold lock after parent dies!
  mkdir -p "$stub/fd9/bin"
  cat > "$stub/fd9/bin/docker" <<'STUB'
#!/usr/bin/env bash
if [ "${1:-}" = "events" ]; then sleep 30; fi
STUB
  chmod +x "$stub/fd9/bin/docker"
  watch_fn="$(awk '/^run_bounded\(\)/,/^}/ { print } /^watch_events\(\)/,/^}/ { print }' "$roll")"
  (
    exec 9>"$stub/fd9/deploy.lock"
    flock -n 9
    PATH="$stub/fd9/bin:$stub/u/bin:$PATH"
    # shellcheck disable=SC2034
    stop_timeout=60 wait_timeout=240 stop_event_format='{{.Action}}'
    eval "$watch_fn"
    watch_events cid1 0
    # shellcheck disable=SC2154
    printf '%s' "$events_pid" > "$stub/fd9/ev.pid"
  )
  ev_pid="$(cat "$stub/fd9/ev.pid")"
  if ! flock -n "$stub/fd9/deploy.lock" true 2>/dev/null; then
    fail "Point 3: background docker events inherited FD 9 and kept deploy.lock held after parent exited!"
  fi
  kill "$ev_pid" 2>/dev/null || true

  # Point 4 live test: invoke-pool-move.sh while deploy.lock is held MUST NOT touch shared files and MUST remove staging dir!
  mkdir -p "$stub/p4/bin" "$stub/p4/deploy" "$stub/p4/state"
  printf 'SENTINEL-COMPOSE\n' > "$stub/p4/deploy/docker-compose.cells.yml"
  printf 'SENTINEL-SCRIPT\n'  > "$stub/p4/deploy/upgrade-cell-pool.sh"
  cat > "$stub/p4/bin/scp" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
args=("$@"); src="${args[$((${#args[@]}-2))]}"; dst="${args[$((${#args[@]}-1))]}"
dst_path="${dst#*:}"; mkdir -p "$(dirname "$dst_path")"; cp "$src" "$dst_path"
STUB
  cat > "$stub/p4/bin/ssh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
exec bash -c "${!#}"
STUB
  chmod +x "$stub/p4/bin/scp" "$stub/p4/bin/ssh"
  (
    exec 9>"$stub/p4/state/deploy.lock"
    flock -n 9
    rc=0
    ADMIN_TOKEN="tok" RUN_ATTEMPT="9" SSH_BIN="$stub/p4/bin/ssh" SCP_BIN="$stub/p4/bin/scp" \
      REMOTE_DEPLOY_DIR="$stub/p4/deploy" TAMMA_DEPLOY_DIR="$stub/p4/deploy" TAMMA_STATE_DIR="$stub/p4/state" \
      SKIP_DOCKER_PULL=1 bash "$stub/u/scripts/invoke-pool-move.sh" op-p4 upgrade desktop sha-abcdef1 0 local@host 22 "$stub/ssh" >/dev/null 2>&1 || rc=$?
    [ "$rc" -ne 0 ] || echo "FAIL_LOCK" > "$stub/p4/err"
  )
  [ ! -f "$stub/p4/err" ] || fail "Point 4: invoke-pool-move.sh succeeded while deploy.lock was held"
  [ "$(cat "$stub/p4/deploy/docker-compose.cells.yml")" = "SENTINEL-COMPOSE" ] || fail "Point 4: shared compose file overwritten outside lock"
  [ "$(cat "$stub/p4/deploy/upgrade-cell-pool.sh")" = "SENTINEL-SCRIPT" ] || fail "Point 4: shared script overwritten outside lock"
  [ ! -d "$stub/p4/deploy/.stage-op-p4-9" ] || fail "Point 4: per-run staging dir was not removed afterwards"

  # Found only once the pool is stopped: the script itself opens the pool again on the old image.
  went_back() {
    local what="$1" out="$2" img="$3"
    grep -q "Pool 'desktop' is OPEN again on its old image; nothing was changed" <<<"$out" || fail "$what: did not say the pool is open again: $out"
    [ "$(cat "$stub/u/status.desktop-cell-1" "$stub/u/status.desktop-cell-2" | sort -u)" = "active" ] || fail "$what: the pool is still closed"
    [ ! -f "$stub/u/state/move-desktop.env" ] || fail "$what: the move file is still there"
    grep -q "^TAMMA_ELSA_DESKTOP_IMAGE=${img}$" "$stub/u/.env" || fail "$what: .env does not have the old image"
    # Cells that nobody stopped stay as they are.
    if grep -q '^compose stop .*desktop-cell-1' "$stub/u/log" && ! grep -q '^compose up --pull never -d --no-recreate .*desktop-cell-1 desktop-cell-2$' "$stub/u/log"; then fail "$what: the old cells were not started"; fi
    if grep '^compose up ' "$stub/u/log" | grep -qv -- '--no-recreate'; then fail "$what: new cells were started"; fi
    if grep -q '^POOL_MOVE_DONE' <<<"$out"; then fail "$what: reported as done"; fi
  }
  if [ "$part" != open-runs ]; then
  # 5a. Happy move: stdin token, NO /drain, pool-desktop.env written, done file created, same OP_ID idempotent.
  : > "$stub/u/log"
  out="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "happy move failed: $out"
  if grep -q '/v1/admin/cells/drain' "$stub/u/log"; then fail "must NEVER call /drain"; fi
  grep -q '^compose up --pull never -d --wait --wait-timeout 240 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "did not start both cells together"
  # Stuck runs are read while the pool is open, again while it is stopped, and with the new cells.
  order="$(grep -oE '^(stuck_report|compose stop|compose up)' "$stub/u/log" | tr '\n' ',')"
  [ "$order" = "stuck_report,compose stop,stuck_report,compose up,stuck_report," ] || fail "stuck runs were read in the wrong places: $order"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$out" || fail "missing POOL_MOVE_DONE"
  grep -qE '^>>> \[desktop\] pool closed duration \(upgrade\): [0-9]+s \(drain=[0-9]+s stop=[0-9]+s backup=[0-9]+s check=[0-9]+s db=[0-9]+s start_health=[0-9]+s stuck=[0-9]+s reopen=[0-9]+s\); the gateway holds requests up to 45s while closed unless waiter limits are reached$' <<<"$out" \
    || fail "missing per-phase closed duration line (with stuck & 45s wording): $out"
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" || fail "pool-desktop.env not written"
  [ ! -f "$stub/u/state/move-desktop.env" ] && [ -f "$stub/u/state/done-desktop.env" ] || fail "move not renamed to done"
  : > "$stub/u/log"
  idem="$(run_u op-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next111" 2>&1)" || fail "same OP_ID failed: $idem"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next111$' <<<"$idem" || fail "same OP_ID missing final line"
  [ ! -s "$stub/u/log" ] || fail "same OP_ID should not have called gateway/docker again"

  # 5b. Refuse closing desktop while saas is closed (true state: was not closed).
  rc=0; out="$(run_u op-other upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_SAAS_STATUS=offline 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then fail "did not refuse while other pool closed: $out"; fi

  # 5c. Fix-forward takeover after bad target image (unhealthy) keeps the 1 checked backup!
  rc=0; bad_out="$(run_u op-bad upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-bad0001" STUB_UNHEALTHY=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "bad target image should fail health check"
  [ -f "$stub/u/state/move-desktop.env" ] || fail "5c: expected unfinished move-desktop.env after unhealthy start (rc=$rc): $bad_out"
  # shellcheck disable=SC1091
  bak_before="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  out="$(run_u op-fix upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-fix0002" 2>&1)" || fail "fix-forward takeover failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-fix0002$' <<<"$out" || fail "fix-forward missing POOL_MOVE_DONE"
  # shellcheck disable=SC1091
  bak_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_before" = "$bak_after" ] || fail "fix-forward created a second backup"

  # Point 2 live test: interrupted restore OR reset_empty (DB_STATE set) MUST refuse upgrade, allow restore & reset_empty!
  for dirty in restore reset_empty; do
    cp "$stub/u/state/done-desktop.env" "$stub/u/state/move-desktop.env"
    sed -i.bak -e 's/^PHASE=.*/PHASE='\'''\''/' -e "s/^DB_STATE=.*/DB_STATE=${dirty}/" -e "s/^MOVE_ACTION=.*/MOVE_ACTION=${dirty}/" "$stub/u/state/move-desktop.env"
    rm -f "$stub/u/state/move-desktop.env.bak"
    # shellcheck disable=SC1091
    dirty_mid="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$MOVE_ID")"
    rc=0; out="$(run_u "op-dirty-upg-${dirty}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-bad9999" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out"; then
      fail "Point 2: upgrade was allowed while DB_STATE=${dirty} was unfinished! out=$out"
    fi
    if [ "$dirty" = "restore" ]; then
      out="$(run_u "op-dirty-fin-${dirty}" restore RESTORE_MOVE_ID="$dirty_mid" 2>&1)" || fail "Point 2: finishing restore failed: $out"
    else
      out="$(run_u "op-dirty-fin-${dirty}" reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-emp0004" 2>&1)" || fail "Point 2: finishing reset_empty failed: $out"
    fi
    grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "Point 2: finishing ${dirty} missing POOL_MOVE_DONE"
  done

  # 5e. Unclean stop fails closed by default (and WITHOUT a checked backup must NOT suggest restore!); ACCEPT_UNCLEAN_STOP=1 finishes.
  rc=0; unc_out="$(run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "unclean stop should fail closed"
  if grep -q "or run restore" <<<"$unc_out"; then
    fail "Point 4: unclean stop with no checked backup falsely advised 'or run restore': $unc_out"
  fi
  out="$(run_u op-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next222" STUB_UNCLEAN=1 ACCEPT_UNCLEAN_STOP=1 2>&1)" || fail "accept unclean failed: $out"
  grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "missing POOL_MOVE_DONE after accept unclean"

  # 5f. Stuck runs 'some', 'unknown', and missing stuck-runs.sh all report and reopen.
  for st in some unknown; do
    out="$(run_u "op-st-$st" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next333" STUB_STUCK="$st" 2>&1)" || fail "stuck=$st failed: $out"
    grep -q "^stuck runs: desktop ${st}$" <<<"$out" || fail "missing stuck=$st"
  done
  out="$(run_u op-missing upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next334" STUCK_RUNS_SCRIPT="$stub/nope.sh" 2>&1)" || fail "missing stuck script failed: $out"
  grep -q '^stuck runs: desktop unknown$' <<<"$out" || fail "missing stuck script did not report unknown"

  # Point 1 live test: half-failed reopen leaves PHASE=reopening; simulate desktop-cell-1 active (killed right after 1st register):
  # - restore & reset_empty are REFUSED once PHASE=reopening (even with the matching RESTORE_MOVE_ID!)
  # - fix-forward with a DIFFERENT upgrade image MUST close offline AND run compose stop -t BEFORE compose up -d,
  #   while skipping backup and DB!
  rc=0; run_u op-half upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "half reopen should fail"
  echo "active" > "$stub/u/status.desktop-cell-1"
  : > "$stub/u/log"
  rc=0; run_u op-r-refuse restore RESTORE_MOVE_ID="op-half" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "restore should be refused once phase=reopening is set"
  if grep -q '^db_' "$stub/u/log"; then fail "refused restore in reopening touched DB"; fi
  rc=0; run_u op-e-refuse reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next445" >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "reset_empty should be refused once phase=reopening is set"
  # shellcheck disable=SC1091
  bak_p1="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  # If fix-forward fails during stop (unclean), the move file still names the image that was reopening:
  # another one takes its place only once it starts. The database stays untouched and restore refused.
  rc=0; out_ff_unc="$(run_u op-ff-unclean upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" STUB_UNCLEAN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1: unclean stop during fix-forward should fail closed"
  { grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env" && grep -q '^NEW_IMAGE=.*:sha-next444$' "$stub/u/state/move-desktop.env"; } || fail "Point 1: an image that never started replaced the one that was reopening"
  if grep -q 'or run restore' <<<"$out_ff_unc"; then
    fail "Round 6 Point 6: fix_forward unclean_stop falsely advised running restore: $out_ff_unc"
  fi
  rc=0; out_ff_ref="$(run_u op-r-refuse2 restore RESTORE_MOVE_ID="op-half" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 1: restore must remain refused after a stopped fix-forward"
  grep -q 'restore is not possible\. Nothing was changed by this attempt\. Next step: .*pool_upgrade_action=upgrade' <<<"$out_ff_ref" || fail "Round 6 Point 6: fix_forward refusal missing clear advice: $out_ff_ref"
  # Another engine while runs of the one that started last are open: refused before anything is stopped.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-ff-open upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" STUB_OPEN_RUNS=some 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || grep -qE '^compose (stop|up) ' "$stub/u/log"; then
    fail "fix-forward to another engine with open runs was not refused: $out"
  fi
  # The one that started last takes its own runs along.
  cp -R "$stub/u/state" "$stub/u/state.ff"; cp "$stub/u/.env" "$stub/u/env.ff"
  for f in "$stub/u"/running_img.* "$stub/u"/cell_state.* "$stub/u"/status.*; do if [ -f "$f" ]; then cp "$f" "$stub/u/keep.${f##*/}"; fi; done
  out="$(run_u op-ff-same upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next444" STUB_OPEN_RUNS=some 2>&1)" || fail "the engine that started last did not open the pool again with its own runs: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next444$' <<<"$out" || fail "same engine with open runs: missing POOL_MOVE_DONE"
  rm -rf "$stub/u/state"; mv "$stub/u/state.ff" "$stub/u/state"; mv "$stub/u/env.ff" "$stub/u/.env"
  for f in "$stub/u"/keep.*; do mv "$f" "$stub/u/${f##*/keep.}"; done
  : > "$stub/u/log"
  out="$(run_u op-ff-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next446" 2>&1)" || fail "Point 1: fix-forward during reopening failed: $out"
  grep -q '/v1/admin/cells/offline' "$stub/u/log" || fail "Point 1: fix-forward during reopening did NOT close pool offline!"
  grep -q '^compose stop -t 60 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "Point 1: fix-forward during reopening did NOT run verified 60s clean stop!"
  grep -q '^compose up --pull never -d --wait --wait-timeout 240 desktop-cell-1 desktop-cell-2$' "$stub/u/log" || fail "Point 1: fix-forward during reopening did not start cells"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next446$' <<<"$out" || fail "Point 1: missing POOL_MOVE_DONE"
  # shellcheck disable=SC1091
  bak_p1_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_p1" = "$bak_p1_after" ] || fail "Point 1: fix-forward during reopening unexpectedly re-ran backup"

  # 5g. Unexpected unfinished runs check (while stopped, after backup, before start):
  #     - some of (a) non-brain stops move with cells stopped & backup kept, clear decision message
  #     - some of (b) disabled-brain stops move; explicit ACCEPT_UNEXPECTED_RUNS=1 continues with same backup
  #     - unknown (missing script) stops move; ACCEPT_UNEXPECTED_RUNS=1 continues
  #     - reset_empty skips the check even when unexpected runs exist
  # Found before the move begins: refused with nothing closed, stopped or written.
  : > "$stub/u/log"
  for verdict in some unknown; do
    rc=0; out="$(run_u "op-unexp-early-$verdict" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_NB="$verdict" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out" || ! grep -q "pool_upgrade_accept_unexpected_runs=true" <<<"$out"; then
      fail "unexpected runs ($verdict) found before the move did not refuse it: $out"
    fi
    if grep -qE '^compose (stop|up) ' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
      fail "a move refused for unexpected runs ($verdict) changed something"
    fi
  done
  img_now="$(grep -m1 '^TAMMA_ELSA_DESKTOP_IMAGE=' "$stub/u/.env" | cut -d= -f2-)"
  resume_now="$(cat "$stub/u/pool-desktop.env" 2>/dev/null || true)"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-unexp-a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_UNEXP_NB_DEFS="create-issues" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "unexpected runs found after closing did not fail the move"
  grep -q '^unexpected runs (non-brain): desktop some$' <<<"$out" || fail "missing non-brain=some line"
  grep -q '^unexpected runs (non-brain) definitions: desktop create-issues$' <<<"$out" || fail "missing non-brain definitions line: $out"
  went_back "unexpected runs after closing" "$out" "$img_now"
  [ "$(cat "$stub/u/pool-desktop.env" 2>/dev/null || true)" = "$resume_now" ] || fail "going back changed the resume switch"

  # 5h. The engine moves only when no run is open. Before closing: refused, and nothing changed. Accepting
  # unexpected runs does not accept open ones, and an answer that is no answer counts as open.
  for act in upgrade reset_empty; do
    for verdict in some fails missing "" "none none"; do
      : > "$stub/u/log"
      rc=0; out="$(run_u op-open-early "$act" TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" ACCEPT_UNEXPECTED_RUNS=1 STUB_OPEN_RUNS="${verdict:- }" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || ! grep -q "was not closed" <<<"$out"; then
        fail "open runs ($act, '$verdict') before the move did not refuse it: $out"
      fi
      if grep -qE '^compose (stop|up) |/offline|^db_(drop|dump)$' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
        fail "a move refused for open runs ($act, '$verdict') changed something"
      fi
    done
  done
  # One that began while the move was starting: seen after the gateway is closed and the cells are stopped.
  for act in upgrade reset_empty; do
    for verdict in some fails; do
      echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
      : > "$stub/u/log"
      rc=0; out="$(run_u "op-open-late-$act-$verdict" "$act" TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" ACCEPT_UNEXPECTED_RUNS=1 STUB_OPEN_RUNS_LATE=1 STUB_OPEN_RUNS="$verdict" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out"; then fail "open runs ($act, $verdict) after closing did not stop the move: $out"; fi
      # Closed, stopped, counted: in this order.
      order="$(grep -nE '/v1/admin/cells/offline|^compose stop |^db_open_runs$' "$stub/u/log" | sed -E 's/^[0-9]+:.*offline.*/closed/; s/^[0-9]+:compose stop.*/stopped/; s/^[0-9]+:db_open_runs/counted/' | uniq | head -n4 | tr '\n' ' ')"
      [ "$order" = "counted closed stopped counted " ] || fail "open runs were not counted after closing and stopping: $order"
      if grep -q '^db_drop$' "$stub/u/log"; then fail "open runs ($act, $verdict): the database was dropped"; fi
      went_back "open runs ($act, $verdict) after closing" "$out" "$img_now"
      if grep '^compose up ' "$stub/u/log" | grep -qv -- '--no-recreate'; then fail "open runs ($act, $verdict): new cells were started"; fi
      rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/elsa-desktop-op-open-late"*
    done
  done
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # The same for an unclean stop and for a signal or a lost connection while the pool is closed.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-back-unclean upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNCLEAN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "an unclean stop did not fail the move"
  went_back "unclean stop" "$out" "$img_now"
  for sig in TERM HUP PIPE; do
    : > "$stub/u/log"; rm -f "$stub/u/sig.marker"
    ( run_u "op-back-$sig" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" \
        TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/u/sig.marker" > "$stub/u/sig.out" 2>&1 ) &
    sig_job=$!
    for _ in $(seq 1 600); do [ -f "$stub/u/sig.marker" ] && break; sleep 0.1; done
    [ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] || fail "signal $sig: the pool was not closed yet"
    # The lock holder is the script itself.
    sig_pid="$(pgrep -f "upgrade-cell-pool.sh upgrade $stub/u/docker-compose.cells.yml" | head -n1)"
    kill -s "$sig" "$sig_pid"
    pkill -P "$sig_pid" sleep || true
    wait "$sig_job" || true
    went_back "signal $sig" "$(cat "$stub/u/sig.out")" "$img_now"
  done

  # What was fine before closing may fail after it. If OLD_IMAGE_ID itself is gone from the host,
  # the way back starts nothing and leaves the pool closed.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-back-image upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_OLD_IMAGE_LATE_GONE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '/offline' "$stub/u/log" || grep -q '^compose up ' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "an old image that went missing after closing must fail closed without starting cells: $out"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/elsa-desktop-op-back-image.pgdump.gz"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  for late in STUB_TARGET_LATE=gone STUB_TARGET_LATE=other STUB_CONFIG_LATE_FAILS=1 STUB_LIMIT_HIT=stop; do
    : > "$stub/u/log"
    rm -f "$stub/u/limit_stop_hit"
    rc=0; out="$(run_u op-back-late upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" "$late" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q '/offline' "$stub/u/log"; then fail "$late after closing did not fail the move: $out"; fi
    went_back "$late after closing" "$out" "$img_now"
    if ! flock -n "$stub/u/state/deploy.lock" true; then fail "$late: the deploy lock is still held"; fi
  done
  grep -q '^config_image ghcr.io/tam-ma/tamma-elsa:sha-next340$' "$stub/u/log" || fail "the compose file was not checked with the new image"

  # A signal while the cells are stopping: the old cells start only once that has ended.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-back-instop upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_SIGNAL_IN_STOP=TERM 2>&1)" || rc=$?
  [ "$rc" -eq 143 ] || fail "a signal while stopping ended with rc=$rc, want 143"
  went_back "signal while stopping" "$out" "$img_now"
  [ "$(grep -E '^(stop_ended|compose up )' "$stub/u/log" | head -n1)" = "stop_ended" ] || fail "the old cells were started while the stop was still running"

  # Signals during the way back do not cut it short, whether an error or a signal began it.
  for start in STUB_UNCLEAN=1 STUB_SIGNAL_IN_STOP=HUP; do
    : > "$stub/u/log"
    rc=0; out="$(run_u op-back-again upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" "$start" STUB_SIGNALS_IN_BACK="HUP INT TERM PIPE" 2>&1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "$start with signals in the way back did not fail the move"
    went_back "signals in the way back ($start)" "$out" "$img_now"
  done

  # Only the script is killed in the way back: the lock holds until its docker command has ended.
  rm -f "$stub/u/back.marker"; : > "$stub/u/hold"
  ( run_u op-back-killed upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNCLEAN=1 STUB_BACK_MARKER="$stub/u/back.marker" STUB_BACK_HOLD="$stub/u/hold" >/dev/null 2>&1 ) &
  back_job=$!
  for _ in $(seq 1 600); do [ -f "$stub/u/back.marker" ] && break; sleep 0.1; done
  kill -9 "$(cat "$stub/u/back.marker")"; wait "$back_job" || true
  if flock -n "$stub/u/state/deploy.lock" true; then fail "the deploy lock was free while the way back was still starting cells"; fi
  rm "$stub/u/hold"
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "the deploy lock is still held after the way back's docker command ended"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-back-taken upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNCLEAN=1 2>&1)" || rc=$?
  went_back "takeover of a killed way back" "$out" "$img_now"

  # A way back that does not work leaves the pool closed, and says so; it never claims "open".
  rc=0; out="$(run_u op-back-fails upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_UNHEALTHY=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "Could not open pool 'desktop' again" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out" || grep -q "is OPEN again" <<<"$out"; then
    fail "a failed way back is not reported as closed: $out"
  fi
  [ -f "$stub/u/state/move-desktop.env" ] || fail "a failed way back removed the move file"
  # The old cells may have written again: the backup from before must not be used any more.
  grep -q "^BACKUP_FILE=''$" "$stub/u/state/move-desktop.env" || fail "the way back kept a backup that is out of date"
  if compgen -G "$stub/u/state/elsa-desktop-op-back-*.pgdump.gz" >/dev/null; then fail "a way back left its backup behind"; fi
  # The next dispatch may still go back, also when it fails before it does anything itself.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-back-next upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_SAAS_STATUS=offline 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "the takeover did not refuse the closed other pool"
  went_back "takeover that is refused" "$out" "$img_now"

  # Once a new cell may have started, nothing goes back by itself: the database may have changed.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-noback upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNHEALTHY=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q "is OPEN again" <<<"$out" || grep -q -- '--no-recreate' "$stub/u/log" || [ ! -f "$stub/u/state/move-desktop.env" ]; then
    fail "went back although new cells had started: $out"
  fi
  # shellcheck disable=SC1091
  bak_unexp="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ -n "$bak_unexp" ] && [ -f "$bak_unexp" ] || fail "the backup was not kept"
  # Not even when .env names the old image again, or the move file is from before the marker.
  cp -p "$stub/u/.env" "$stub/u/env.keep"; cp -p "$stub/u/state/move-desktop.env" "$stub/u/move.keep"
  grep -q '^CELLS_STARTED=yes$' "$stub/u/move.keep" || fail "the move file does not say that new cells were started"
  for marker in yes missing; do
    sed "s#^TAMMA_ELSA_DESKTOP_IMAGE=.*#TAMMA_ELSA_DESKTOP_IMAGE=${img_now}#" "$stub/u/env.keep" > "$stub/u/.env"
    if [ "$marker" = "missing" ]; then grep -v '^CELLS_STARTED=' "$stub/u/move.keep" > "$stub/u/state/move-desktop.env"; fi
    : > "$stub/u/log"
    rc=0; out="$(run_u "op-drift-$marker" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_DB=some 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (disabled-brain): desktop some$' <<<"$out" || grep -q "is OPEN again" <<<"$out" || grep -q '^compose up ' "$stub/u/log"; then
      fail "marker $marker: went back although new cells may have started: $out"
    fi
  done
  mv "$stub/u/env.keep" "$stub/u/.env"; mv "$stub/u/move.keep" "$stub/u/state/move-desktop.env"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-noback-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNEXP_DB=some STUB_UNEXP_DB_DEFS="research" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (disabled-brain): desktop some$' <<<"$out" \
     || ! grep -q '^unexpected runs (disabled-brain) definitions: desktop research$' <<<"$out" \
     || ! grep -q "pool_upgrade_accept_unexpected_runs=true" <<<"$out" || grep -q '^compose up ' "$stub/u/log"; then
    fail "unexpected disabled-brain runs in a takeover did not stop the move with its next step: $out"
  fi
  # An unhealthy other pool stops only a new move: one that has begun can always be finished.
  out="$(run_u op-unexp-acc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next340" STUB_UNHEALTHY_CELL=saas-cell-1 STUB_UNEXP_DB=some ACCEPT_UNEXPECTED_RUNS=1 2>&1)" \
    || fail "explicit ACCEPT_UNEXPECTED_RUNS=1 did not allow continuing: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next340$' <<<"$out" || fail "missing POOL_MOVE_DONE after accepting unexpected runs"
  # shellcheck disable=SC1091
  bak_unexp_after="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$BACKUP_FILE")"
  [ "$bak_unexp" = "$bak_unexp_after" ] || fail "accepting unexpected runs created a second backup"

  # Backup, old image and space are tried out before the pool is closed.
  for early in STUB_DUMP_FAILS=1 STUB_LOCAL_ID_MISSING=1 MIN_FREE_MIB=99999999; do
    : > "$stub/u/log"
    rc=0; out="$(run_u op-early upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" "$early" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out" || grep -qE '/offline|^compose (stop|up) ' "$stub/u/log" \
       || [ -f "$stub/u/state/move-desktop.env" ] || [ -f "$stub/u/state/.trial-desktop.pgdump.gz" ]; then
      fail "$early did not refuse the move before closing: $out"
    fi
  done

  rc=0; out="$(run_u op-unexp-reason upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" STUB_UNEXP_NB=unknown STUB_UNEXP_DB=unknown STUB_UNEXP_REASON="database" STUB_UNEXP_RAW_ERR="FATAL: secret_table" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs reason: database$' <<<"$out" || grep -q 'secret_table' <<<"$out"; then
    fail "fixed-word unknown reason not forwarded cleanly: $out"
  fi
  rc=0; out="$(run_u op-unexp-unk upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" UNEXPECTED_RUNS_SCRIPT="$stub/nope.sh" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop unknown$' <<<"$out"; then
    fail "missing unexpected-runs script did not stop with unknown: $out"
  fi
  out="$(run_u op-unexp-unk-acc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next341" UNEXPECTED_RUNS_SCRIPT="$stub/nope.sh" ACCEPT_UNEXPECTED_RUNS=1 2>&1)" \
    || fail "ACCEPT_UNEXPECTED_RUNS=1 did not allow continuing past unknown: $out"
  grep -q '^POOL_MOVE_DONE ' <<<"$out" || fail "missing POOL_MOVE_DONE after accepting unknown"

  rc=0; out="$(run_u op-unexp-broken upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" STUB_UNEXP_RC=137 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop unknown$' <<<"$out" || ! grep -q "was not closed" <<<"$out"; then
    fail "a check that broke off after none/none was taken as clean: $out"
  fi
  # A second or a contradicting line is not an answer.
  for extra in "unexpected runs (non-brain): desktop some" "unexpected runs (disabled-brain): desktop none" "unexpected runs (non-brain) definitions: desktop create-issues"; do
    rc=0; out="$(run_u op-unexp-twice upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" STUB_UNEXP_EXTRA="$extra" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q '^unexpected runs (non-brain): desktop unknown$' <<<"$out" || ! grep -q "was not closed" <<<"$out"; then
      fail "a report with the extra line [$extra] was taken as clean: $out"
    fi
  done
  # A trial backup left by a killed run is removed before the space is checked.
  echo old > "$stub/u/state/.trial-desktop.pgdump.gz"; echo old > "$stub/u/state/elsa-desktop-x.pgdump.gz.tmp.1"
  run_u op-trial-left upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" MIN_FREE_MIB=99999999 >/dev/null 2>&1 || true
  if compgen -G "$stub/u/state/.trial-*" >/dev/null || compgen -G "$stub/u/state/*.tmp.1" >/dev/null; then fail "an abandoned trial backup was left"; fi

  rc=0; out="$(run_u op-reset-peer reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" STUB_UNHEALTHY_CELL=saas-cell-2 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "Both saas cells must pass" <<<"$out"; then fail "reset_empty started while saas-cell-2 was unhealthy: $out"; fi

  out="$(run_u op-unexp-reset reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next342" STUB_UNEXP_NB=some STUB_UNEXP_DB=some 2>&1)" \
    || fail "reset_empty should skip unexpected-runs check: $out"
  if grep -q '^unexpected runs ' <<<"$out"; then fail "reset_empty ran unexpected-runs check"; fi
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-next342$' <<<"$out" || fail "reset_empty missing POOL_MOVE_DONE"
  # Round 6 Point 3: reset_empty onto a new engine MUST enable TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true!
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" \
    || fail "Round 6 Point 3: reset_empty did not turn on TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true"

  # Round 6 Point 3 (second half) + Point 6 (named unfinished restore):
  # Unfinished upgrade from unset OLD_RESUME fails unhealthy before reopening -> restore with matching
  # RESTORE_MOVE_ID restores earlier unset resume switch; missing/wrong/earlier IDs are ALL refused!
  # First record an earlier finished move ID from done-desktop.env.
  # shellcheck disable=SC1091
  earlier_mid="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$MOVE_ID")"
  rm -f "$stub/u/pool-desktop.env"
  # Failure in preflight (before writing move-desktop.env) followed by restore -> REFUSED, DB untouched!
  : > "$stub/u/log"
  rc=0; run_u op-preflight-fail upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next343" STUB_MISSING_IMAGE=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Point 6: preflight missing image should fail"
  [ ! -f "$stub/u/state/move-desktop.env" ] || fail "Point 6: preflight failure unexpectedly wrote move-desktop.env"
  for bad_mid in "" "wrong-id" "$earlier_mid" "op-preflight-fail"; do
    : > "$stub/u/log"
    rc=0; out="$(run_u op-preflight-rest restore RESTORE_MOVE_ID="$bad_mid" 2>&1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "Point 6: restore after preflight failure was allowed (id='${bad_mid}')! out=$out"
    if grep -q '^db_' "$stub/u/log"; then fail "Point 6: refused restore after preflight failure touched DB (id='${bad_mid}')!"; fi
  done
  # Point 1 live tests: preflight image identity verification (.env vs running cells, cell-1 vs cell-2,
  # and immutable OLD_IMAGE_ID / OLD_IMAGE_DIGEST check on restore)!
  : > "$stub/u/log"
  rc=0; out_m1="$(run_u op-img-env-diff upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next343" \
    STUB_RUNNING_IMAGE_REF="ghcr.io/tam-ma/tamma-elsa:sha-old0000" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "preflight_old_image_mismatch" <<<"$out_m1" || grep -q '/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1: .env differing from running cells was not refused before closing! rc=$rc out=$out_m1"
  fi
  [ ! -f "$stub/u/state/move-desktop.env" ] || fail "Point 1: .env mismatch wrote move-desktop.env"

  : > "$stub/u/log"
  rc=0; out_m2="$(run_u op-img-cell-diff upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next343" \
    STUB_RUNNING_IMAGE_ID_CELL2="sha256:different-cell-2-id" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "preflight_old_image_mismatch" <<<"$out_m2" || grep -q '/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1: differing cell-1 and cell-2 images were not refused before closing! rc=$rc out=$out_m2"
  fi
  [ ! -f "$stub/u/state/move-desktop.env" ] || fail "Point 1: cell mismatch wrote move-desktop.env"

  # Point 4: fresh move MUST require BOTH old containers running before closing anything;
  # resumed move keeps its handling of stopped containers.
  : > "$stub/u/log"
  rc=0; out_stop="$(run_u op-fresh-stopped upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next343" \
    STUB_STOPPED_CELL="desktop-cell-1" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "preflight_old_image" <<<"$out_stop" || grep -q '/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 4: fresh move with stopped cell was not refused before closing! rc=$rc out=$out_stop"
  fi
  [ ! -f "$stub/u/state/move-desktop.env" ] || fail "Point 4: fresh move with stopped cell wrote move-desktop.env"

  # Now create a real unfinished upgrade from sha-6ddd6c0 -> sha-7b9904a (fails unhealthy before reopening,
  # writes move-desktop.env + backup + immutable ID/digest).
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0\n' > "$stub/u/.env"
  rm -f "$stub/u/running_img."*
  DIGEST_PIN="ghcr.io/tam-ma/tamma-elsa@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  rc=0; out_u343="$(run_u op-r6-p3-upg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" \
    STUB_REPO_DIGEST="$DIGEST_PIN" STUB_UNHEALTHY=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "r6-p3 unfinished upgrade should fail unhealthy"
  grep -q '^>>> \[desktop\] Move ID: op-r6-p3-upg$' <<<"$out_u343" || fail "Point 6: upgrade did not print Move ID"
  grep -q '^OLD_IMAGE_ID=sha256:stub-image-id$' "$stub/u/state/move-desktop.env" || fail "Point 1: OLD_IMAGE_ID not recorded in move file"
  grep -q "^OLD_IMAGE_DIGEST=${DIGEST_PIN}$" "$stub/u/state/move-desktop.env" || fail "Point 1: OLD_IMAGE_DIGEST not recorded in move file"
  grep -q '^TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true$' "$stub/u/pool-desktop.env" || fail "r6-p3 upgrade did not write resume=true"

  # Point 4 (resumed): resumed move with stopped cell proceeds past preflight (handles stopped container cleanly)!
  rc=0; out_res_stop="$(run_u op-r6-p3-resstop upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" \
    STUB_STOPPED_CELL="desktop-cell-1" STUB_UNCLEAN=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "unclean_stop" <<<"$out_res_stop"; then
    fail "Point 4: resumed move with stopped cell did not reach stop_cleanly! rc=$rc out=$out_res_stop"
  fi

  # Point 1 tests through real run-pool-move-remote.sh:
  mkdir -p "$stub/u/stage-p1"
  cp "$remote" "$upgrade" "$stub/u/scripts/paused-runs.sh" "$stub/u/stage-p1/"
  run_remote_p1() {
    local op="$1" act="$2" tag="$3" rmid="$4"; shift 4
    printf 'test-admin-secret' | env PATH="$stub/u/bin:$PATH" STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" \
      TAMMA_DEPLOY_DIR="$stub/u" TAMMA_STATE_DIR="$stub/u/state" \
      GATEWAY_URL="http://127.0.0.1:8080" DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
      STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
      "$@" \
      bash "$stub/u/stage-p1/run-pool-move-remote.sh" "$op" "$act" desktop "$tag" 0 0 1 "$rmid"
  }
  # 1b: Registry down AND recorded OLD_IMAGE_ID missing locally -> refused, nothing touched!
  : > "$stub/u/log"
  rc=0; out_reg_miss="$(run_remote_p1 op-p1-reg-miss restore "" "op-r6-p3-upg" \
    STUB_REGISTRY_DOWN=1 STUB_LOCAL_ID_MISSING=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -qE '^db_(drop|restore|dump|terminate)|/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1: registry down without local image was not refused cleanly! rc=$rc out=$out_reg_miss"
  fi
  # 1c-i: Tag now points to another image AND recorded OLD_IMAGE_ID missing locally (no digest) -> refused, nothing touched!
  cp "$stub/u/state/move-desktop.env" "$stub/u/state/move-desktop.env.bak"
  sed 's|^OLD_IMAGE_DIGEST=.*|OLD_IMAGE_DIGEST='\'''\''|' "$stub/u/state/move-desktop.env.bak" > "$stub/u/state/move-desktop.env"
  : > "$stub/u/log"
  rc=0; out_tag_miss="$(run_remote_p1 op-p1-tag-miss restore "" "op-r6-p3-upg" \
    STUB_TAG_POINTS_OTHER=1 STUB_LOCAL_ID_MISSING=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -qE '^docker_pull|^db_(drop|restore|dump|terminate)|/v1/admin/cells/offline' "$stub/u/log"; then
    fail "Point 1: moved tag without local ID was not refused (or pulled mutable tag)! rc=$rc out=$out_tag_miss log=$(cat "$stub/u/log")"
  fi
  # 1c-ii: Tag now points to another image while recorded OLD_IMAGE_ID IS present locally (no digest)
  #        + registry down -> no pull, local tag is bound to OLD_IMAGE_ID, restore succeeds!
  : > "$stub/u/log"
  rm -f "$stub/u/tag."*
  out_tag_bind="$(run_remote_p1 op-p1-tag-bind restore "" "op-r6-p3-upg" \
    STUB_REGISTRY_DOWN=1 STUB_TAG_POINTS_OTHER=1 2>&1)" || fail "Point 1: local-ID restore with registry down & moved tag failed: $out_tag_bind"
  if grep -q '^docker_pull' "$stub/u/log"; then
    fail "Point 1: restore pulled from registry even though recorded OLD_IMAGE_ID was present locally!"
  fi
  grep -q '^docker_tag sha256:stub-image-id ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0$' "$stub/u/log" \
    || fail "Point 1: restore did not bind local tag to recorded OLD_IMAGE_ID! log=$(cat "$stub/u/log")"
  # Restore move-desktop.env.bak for the remaining bad-id + Point 2 whole-round test.
  mv "$stub/u/state/move-desktop.env.bak" "$stub/u/state/move-desktop.env"
  rm -f "$stub/u/state/done-desktop.env" "$stub/u/tag."*
  printf 'TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true\n' > "$stub/u/pool-desktop.env"

  # No id, wrong id, and earlier move's id MUST all be refused without touching DB!
  for bad_mid in "" "wrong-move-id" "$earlier_mid"; do
    : > "$stub/u/log"
    rc=0; out="$(run_u op-r6-p3-badrest restore RESTORE_MOVE_ID="$bad_mid" 2>&1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "Point 6: restore with bad move id '${bad_mid}' succeeded! out=$out"
    if grep -q '^db_' "$stub/u/log"; then fail "Point 6: refused restore (id='${bad_mid}') touched DB!"; fi
  done

  # Point 2 whole round: move (unfinished above) -> restore (registry down, image present locally!)
  # -> .env keeps repo:sha-6ddd6c0 (NOT @sha256:), paused-runs engine check works, normal deploy
  # (apply-pool-pins.sh) clears pin, AND next move succeeds cleanly!
  : > "$stub/u/log"
  out="$(run_remote_p1 op-r6-p3-rest restore "" "op-r6-p3-upg" STUB_REGISTRY_DOWN=1 2>&1)" \
    || fail "Point 1/2: restore with registry down & local image failed: $out"
  if grep -q '^docker_pull' "$stub/u/log"; then fail "Point 1: restore called docker pull when local image ID was present"; fi
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-6ddd6c0$' <<<"$out" \
    || fail "Point 2: restore POOL_MOVE_DONE tag wrong: $out"
  grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr\.io/tam-ma/tamma-elsa:sha-6ddd6c0$' "$stub/u/.env" \
    || fail "Point 2: restore did not keep repo:sha-6ddd6c0 in .env: $(cat "$stub/u/.env")"
  grep -q '^PIN_IMAGE=ghcr\.io/tam-ma/tamma-elsa:sha-6ddd6c0$' "$stub/u/state/pin-desktop.env" \
    || fail "Point 2: restore pin-desktop.env PIN_IMAGE lost release tag"
  grep -q '^PIN_TAG=sha-6ddd6c0$' "$stub/u/state/pin-desktop.env" \
    || fail "Point 2: restore pin-desktop.env PIN_TAG wrong"
  [ ! -f "$stub/u/pool-desktop.env" ] || fail "Round 6 Point 3: restore did not restore earlier unset resume switch"
  # Verify paused-runs.sh still recognizes the restored image's engine (25)!
  pr_eng="$(bash -c 'eval "$(sed -n "/^engine_of()/,/^}/p;/^engine_of_ref()/,/^}/p;/^image_engine()/,/^}/p" deploy/hetzner/paused-runs.sh)"; compose_file="$1"; image_engine desktop' _ "$stub/u/docker-compose.cells.yml")"
  [ "$pr_eng" = "25" ] || fail "Point 2: paused-runs.sh could not determine engine after restore (got '$pr_eng')"
  # Normal deploy via apply-pool-pins.sh: stale var keeps pin, matching saved var clears pin!
  { grep -v '^TAMMA_ELSA_SAAS_IMAGE=' "$stub/u/.env"; echo "TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-aaaaaaa"; } > "$stub/u/nd-new.env"
  cp "$stub/u/nd-new.env" "$stub/u/nd-old.env"
  SAVED_ELSA_TAG_DESKTOP="sha-6ddd6c0" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
    PINS_CELLS="desktop-cell-1=sha256:d saas-cell-1=sha256:a" PINS_IMAGES="sha-6ddd6c0=sha256:d sha-aaaaaaa=sha256:a" \
    PATH="$stub/pins/bin:$PATH" bash "$pins" "$stub/u/nd-old.env" "$stub/u/nd-new.env" "$stub/u/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null || fail "Point 2: normal deploy after restore was refused"
  [ ! -f "$stub/u/state/pin-desktop.env" ] || fail "Point 2: normal deploy did not clear pin after restore"
  # Next move cleanly upgrades sha-6ddd6c0 -> sha-7b9904a!
  out_next="$(run_u op-r6-p3-next upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" 2>&1)" \
    || fail "Point 2: next move after restore + normal deploy failed: $out_next"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-7b9904a$' <<<"$out_next" \
    || fail "Point 2: next move did not finish cleanly: $out_next"
  # Restore .env back to sha-c9dc5e4 for subsequent legacy/saas tests.
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\nFLOWS_DESKTOP_RELAY_URL=http://flow-relay-desktop:8080/v1/lite/flow-store\nFLOWS_SAAS_RELAY_URL=http://flow-relay-saas:8080/v1/lite/flow-store\n' > "$stub/u/.env"
  rm -f "$stub/u/pool-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."*

  # Point 3 live test: legacy move file written by older script on main (no MOVE_ID / OLD_IMAGE_ID)
  # MUST refuse upgrade, restore, AND reset_empty with a clear message and touch NOTHING!
  cat > "$stub/u/state/move-desktop.env" <<'LEG'
OP_ID=op-legacy-1
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=/tmp/elsa-desktop-20261226T000000Z.pgdump.gz
BACKUP_SHA256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
PHASE=''
DB_STATE=''
CLOSED_AT=1700000000
LEG
  leg_sha_before="$(sha256sum "$stub/u/state/move-desktop.env" "$stub/u/.env")"
  for leg_act in upgrade restore reset_empty; do
    : > "$stub/u/log"
    leg_extra=()
    if [ "$leg_act" = "restore" ]; then leg_extra=(RESTORE_MOVE_ID="op-legacy-1")
    else leg_extra=(TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"); fi
    rc=0; out_leg="$(run_u "op-leg-${leg_act}" "$leg_act" "${leg_extra[@]}" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "legacy_move_file" <<<"$out_leg" || ! grep -q "finish that move with the script version that started it" <<<"$out_leg" || ! grep -q "Nothing was changed" <<<"$out_leg"; then
      fail "Point 3 (legacy ${leg_act}): missing clear refusal message! rc=$rc out=$out_leg"
    fi
    if grep -qE '^db_|^compose (up|stop|rm|down|exec) |/v1/admin/cells/offline|/v1/admin/cells/register' "$stub/u/log"; then
      fail "Point 3 (legacy ${leg_act}): touched gateway/docker/DB! log=$(cat "$stub/u/log")"
    fi
  done
  leg_sha_after="$(sha256sum "$stub/u/state/move-desktop.env" "$stub/u/.env")"
  [ "$leg_sha_before" = "$leg_sha_after" ] || fail "Point 3: legacy move file or .env was modified!"
  rm -f "$stub/u/state/move-desktop.env"

  # Round 6 Point 1: repeating a restore after DB step completed (PHASE=db_done, e.g. killed after one cell
  # started or after pin) MUST NOT drop or reload the database again!
  rc=0; run_u op-r6-p1-upg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next344" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "r6-p1 unfinished upgrade should fail unhealthy"
  : > "$stub/u/log"
  rc=0; run_u op-r6-p1-1 restore RESTORE_MOVE_ID="op-r6-p1-upg" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "r6-p1 restore with unhealthy cell should fail"
  grep -q '^PHASE=db_done$' "$stub/u/state/move-desktop.env" || fail "Round 6 Point 1: PHASE=db_done not saved before cells started!"
  grep -q '^db_drop$' "$stub/u/log" || fail "r6-p1 first restore did not drop DB"
  : > "$stub/u/log"
  out="$(run_u op-r6-p1-2 restore RESTORE_MOVE_ID="op-r6-p1-upg" 2>&1)" || fail "Round 6 Point 1: repeated restore from db_done failed: $out"
  if grep -qE '^db_drop$|^db_restore$' "$stub/u/log"; then
    fail "Round 6 Point 1: repeated restore after db_done dropped/reloaded the database again!"
  fi
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "r6-p1 repeated restore missing POOL_MOVE_DONE"

  # A pool must not start while the other one is unfinished, offline or unhealthy.
  printf 'TAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' >> "$stub/u/.env"
  # 2a: desktop killed with 1 cell registered (move-desktop.env exists, desktop-cell-1 active, desktop-cell-2 offline)
  cp "$stub/u/state/done-desktop.env" "$stub/u/state/move-desktop.env"
  echo "active" > "$stub/u/status.desktop-cell-1"
  echo "offline" > "$stub/u/status.desktop-cell-2"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then
    fail "Round 6 Point 2: saas started while desktop was unfinished (1 cell registered)! out=$out"
  fi
  # 2b: even without move-desktop.env, if desktop-cell-2 is offline -> saas refuses!
  rm -f "$stub/u/state/move-desktop.env"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Round 6 Point 2: saas started while desktop-cell-2 was offline!"
  # 2c: both desktop cells active, but desktop-cell-2 fails live health check -> saas refuses!
  echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; out="$(STUB_POOL=saas run_u op-r6-p2-c upgrade STUB_UNHEALTHY_CELL=desktop-cell-2 TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Round 6 Point 2: saas started while desktop-cell-2 failed live health check!"
  # 2d: the same the other way round: desktop refuses while a saas cell fails its health check.
  rc=0; out="$(run_u op-r6-p2-d upgrade STUB_UNHEALTHY_CELL=saas-cell-2 TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "Both saas cells must pass" <<<"$out"; then
    fail "desktop started while saas-cell-2 failed its health check: $out"
  fi
  # 2e: SaaS first: desktop was never moved (no done-desktop.env), its cells are active and healthy.
  mv "$stub/u/state/done-desktop.env" "$stub/u/state/done-desktop.env.bak"
  out="$(STUB_POOL=saas run_u op-r6-p2-ok upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next555" 2>&1)" \
    || fail "saas first failed with a healthy desktop pool: $out"
  mv "$stub/u/state/done-desktop.env.bak" "$stub/u/state/done-desktop.env"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=saas tag=sha-next555$' <<<"$out" || fail "saas first: missing POOL_MOVE_DONE"

  # 5h. Finished move CANNOT be restored by workflow dispatch (database untouched); no .sha256.
  # shellcheck disable=SC1091
  fin_mid="$(. "$stub/u/state/done-desktop.env" && printf '%s' "$MOVE_ID")"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-rest-fin restore RESTORE_MOVE_ID="$fin_mid" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "restore_no_unfinished_move" <<<"$out"; then
    fail "Point 6: restore on finished move (done-desktop.env) was not refused! rc=$rc out=$out"
  fi
  if grep -q '^db_' "$stub/u/log"; then fail "Point 6: refused restore on finished move touched DB!"; fi
  [ "$(find "$stub/u/state" -maxdepth 1 -name '*.sha256' | wc -l | tr -d ' ')" -eq 0 ] || fail "unexpected .sha256 file created"

  # Retries (RUN_ATTEMPT >= 2, missing, or invalid):
  # (A) Re-run of A after B finished — intact, missing, and cut files — for all 3 actions:
  #     MUST refuse ("This job can't continue: start a new dispatch."), report pool state, and make ZERO DB calls!
  for act in reset_empty restore upgrade; do
    img_arg=()
    if [ "$act" = "restore" ]; then
      rc=0; run_u "op-retry-seed-upg" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next600" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
      [ "$rc" -ne 0 ] || fail "Retry-A (restore seed): should fail unhealthy"
      img_arg=(RESTORE_MOVE_ID="op-retry-seed-upg")
    else
      img_arg=(TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next601")
    fi
    rc=0; run_u "op-retry-${act}-A" "$act" "${img_arg[@]+"${img_arg[@]}"}" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
    [ "$rc" -ne 0 ] || fail "Retry-A (${act}): A should fail unhealthy"
    out="$(run_u "op-retry-${act}-B" "$act" "${img_arg[@]+"${img_arg[@]}"}" 2>&1)" || fail "Retry-A (${act}): B takeover failed: $out"
    grep -q "^POOL_MOVE_DONE action=${act} pool=desktop " <<<"$out" || fail "Retry-A (${act}): B missing POOL_MOVE_DONE"

    # A1: intact done file (names B) -> attempt 2, missing attempt, and invalid attempt ALL refused, zero DB calls!
    for bad_att in 2 "" "abc" "0"; do
      : > "$stub/u/log"
      rc=0; out="$(run_u "op-retry-${act}-A" "$act" "${img_arg[@]+"${img_arg[@]}"}" RUN_ATTEMPT="$bad_att" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out" || ! grep -q "Pool 'desktop' is open." <<<"$out"; then
        fail "Retry-A (${act}, intact, att='${bad_att}'): not refused with open state! rc=$rc out=$out"
      fi
      if grep -qE '^db_|/v1/admin/cells/offline' "$stub/u/log"; then
        fail "Retry-A (${act}, intact, att='${bad_att}'): touched DB or closed pool! log=$(cat "$stub/u/log")"
      fi
    done

    # Save intact done file so we can test missing & cut files cleanly.
    cp "$stub/u/state/done-desktop.env" "$stub/u/state/done-desktop.env.save"

    # A2: missing files (both move & done missing) -> attempt 2 refused, zero DB calls!
    rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
    : > "$stub/u/log"
    rc=0; out="$(run_u "op-retry-${act}-A" "$act" "${img_arg[@]+"${img_arg[@]}"}" RUN_ATTEMPT=2 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out" || ! grep -q "Pool 'desktop' is open." <<<"$out"; then
      fail "Retry-A (${act}, missing): not refused! rc=$rc out=$out"
    fi
    if grep -qE '^db_|/v1/admin/cells/offline' "$stub/u/log"; then
      fail "Retry-A (${act}, missing): touched DB or closed pool! log=$(cat "$stub/u/log")"
    fi

    # A3: cut done file (truncated mid-write) -> attempt 2 refused, zero DB calls!
    head -n 2 "$stub/u/state/done-desktop.env.save" > "$stub/u/state/done-desktop.env"
    : > "$stub/u/log"
    rc=0; out="$(run_u "op-retry-${act}-A" "$act" "${img_arg[@]+"${img_arg[@]}"}" RUN_ATTEMPT=2 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out"; then
      fail "Retry-A (${act}, cut done): not refused! rc=$rc out=$out"
    fi
    if grep -qE '^db_|/v1/admin/cells/offline' "$stub/u/log"; then
      fail "Retry-A (${act}, cut done): touched DB or closed pool!"
    fi

    # A4: cut move file (with pool closed) -> attempt 2 refused reporting closed, zero DB calls!
    rm -f "$stub/u/state/done-desktop.env"
    printf 'OP_ID=op-retry-%s-A\nMOVE_ACT' "$act" > "$stub/u/state/move-desktop.env"
    echo "offline" > "$stub/u/status.desktop-cell-1"; echo "offline" > "$stub/u/status.desktop-cell-2"
    : > "$stub/u/log"
    rc=0; out="$(run_u "op-retry-${act}-A" "$act" "${img_arg[@]+"${img_arg[@]}"}" RUN_ATTEMPT=2 2>&1)" || rc=$?
    echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
    rm -f "$stub/u/state/move-desktop.env"
    mv "$stub/u/state/done-desktop.env.save" "$stub/u/state/done-desktop.env"
    if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out" || ! grep -q "Pool 'desktop' is closed." <<<"$out"; then
      fail "Retry-A (${act}, cut move): not refused with closed state! rc=$rc out=$out"
    fi
    if grep -qE '^db_|/v1/admin/cells/offline' "$stub/u/log"; then
      fail "Retry-A (${act}, cut move): touched DB or closed pool!"
    fi
  done

  # (B) Attempt 2 of the SAME operation continues from EVERY phase ("" / DB_STATE / db_done / reopening / fix_forward / done):
  # B1: phase "" (unhealthy before pin) -> attempt 2 finishes
  rc=0; run_u op-same-empty upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next610" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B1: should fail unhealthy"
  out="$(run_u op-same-empty upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next610" RUN_ATTEMPT=2 2>&1)" || fail "B1: attempt 2 from empty phase failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next610$' <<<"$out" || fail "B1: missing POOL_MOVE_DONE"
  # B6: already done (no move file, done names op-same-empty) -> attempt 2 prints POOL_MOVE_DONE, zero DB/gateway calls
  : > "$stub/u/log"
  out="$(run_u op-same-empty upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next610" RUN_ATTEMPT=2 2>&1)" || fail "B6: attempt 2 on own done failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next610$' <<<"$out" || fail "B6: missing POOL_MOVE_DONE"
  [ ! -s "$stub/u/log" ] || fail "B6: attempt 2 on own done touched gateway/docker/DB"
  # B2: DB_STATE unfinished (restore) -> attempt 2 finishes
  cp "$stub/u/state/done-desktop.env" "$stub/u/state/move-desktop.env"
  sed -i.bak -e 's/^OP_ID=.*/OP_ID=op-same-dbstate/' -e 's/^MOVE_ACTION=.*/MOVE_ACTION=restore/' -e 's/^PHASE=.*/PHASE='\'''\''/' -e 's/^DB_STATE=.*/DB_STATE=restore/' "$stub/u/state/move-desktop.env"
  rm -f "$stub/u/state/move-desktop.env.bak"
  # shellcheck disable=SC1091
  b2_mid="$(. "$stub/u/state/move-desktop.env" && printf '%s' "$MOVE_ID")"
  out="$(run_u op-same-dbstate restore RESTORE_MOVE_ID="$b2_mid" RUN_ATTEMPT=2 2>&1)" || fail "B2: attempt 2 from DB_STATE failed: $out"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop ' <<<"$out" || fail "B2: missing POOL_MOVE_DONE"
  # B3: PHASE=db_done -> attempt 2 finishes without touching DB again
  rc=0; run_u op-same-dbdone reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next611" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B3: should fail unhealthy"
  : > "$stub/u/log"
  out="$(run_u op-same-dbdone reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next611" RUN_ATTEMPT=2 2>&1)" || fail "B3: attempt 2 from db_done failed: $out"
  if grep -q '^db_drop$' "$stub/u/log"; then fail "B3: attempt 2 from db_done dropped DB again"; fi
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-next611$' <<<"$out" || fail "B3: missing POOL_MOVE_DONE"
  # B4: PHASE=reopening -> attempt 2 finishes
  rc=0; run_u op-same-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next612" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B4: should fail half reopen"
  out="$(run_u op-same-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next612" RUN_ATTEMPT=2 2>&1)" || fail "B4: attempt 2 from reopening failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next612$' <<<"$out" || fail "B4: missing POOL_MOVE_DONE"
  # B4b (M10): the same tag names another image by now and the recorded one is gone -> both cells are
  #            stopped before any starts, and retrying the SAME operation (RUN_ATTEMPT=2) finishes the move!
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."*
  rc=0; run_u op-retag upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next615" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B4b: should fail half reopen"
  : > "$stub/u/tag.sha256_stub-sha-next615"; echo "sha256:published-again" > "$stub/u/tag.ghcr.io_tam-ma_tamma-elsa_sha-next615"
  : > "$stub/u/log"
  rc=0; run_u op-retag upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next615" RUN_ATTEMPT=2 \
    STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B4b: republished tag half reopen should fail"
  [ "$(grep -oE '^compose (stop|up) ' "$stub/u/log" | head -n1)" = "compose stop " ] || fail "B4b: a tag that names another image did not stop the cells first: $(cat "$stub/u/log")"
  out_b4b="$(run_u op-retag upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next615" RUN_ATTEMPT=2 2>&1)" \
    || fail "B4b: could not finish the move on same-op retry: $out_b4b"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next615$' <<<"$out_b4b" || fail "B4b: missing POOL_MOVE_DONE"
  rm -f "$stub/u/tag."* "$stub/u/running_img."*
  # B4c: the target is pulled only under the deploy lock
  ( exec 9>"$stub/u/state/deploy.lock"; flock -n 9; : > "$stub/u/log"
    run_remote_p1 op-pull upgrade sha-abcdef2 "" >/dev/null 2>&1 9>&- || true )
  if grep -q '^docker_pull' "$stub/u/log"; then fail "B4c: an image was pulled while another deploy held the lock"; fi
  : > "$stub/u/log"
  rc=0; out="$(run_remote_p1 op-pull upgrade sha-abcdef2 "" STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^docker_pull ' "$stub/u/log" || grep -qE '/offline|^compose (stop|up) ' "$stub/u/log"; then fail "B4c: a failed pull did not end the move before it began: $out"; fi
  # B5: PHASE=fix_forward -> attempt 2 finishes
  rc=0; run_u op-same-ff-seed upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next613" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  rc=0; run_u op-same-ff upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next614" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "B5: fix_forward unclean should fail"
  out="$(run_u op-same-ff upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next614" RUN_ATTEMPT=2 2>&1)" || fail "B5: attempt 2 from fix_forward failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next614$' <<<"$out" || fail "B5: missing POOL_MOVE_DONE"

  # (C) Killed before the move file was written -> attempt 2 is refused, fresh dispatch (attempt 1) works!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-premature upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next615" RUN_ATTEMPT=2 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out" || grep -q '^db_' "$stub/u/log"; then
    fail "C: killed before move file written was not refused cleanly on attempt 2! rc=$rc out=$out"
  fi
  out="$(run_u op-premature-fresh upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next615" RUN_ATTEMPT=1 2>&1)" || fail "C: fresh dispatch after premature kill failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next615$' <<<"$out" || fail "C: fresh dispatch missing POOL_MOVE_DONE"

  # (D) Kill after 1st registration (PHASE=reopening, cell-1 active, cell-2 offline), cell-1 gets sick ->
  #     attempt 2 MUST close BOTH offline first, fail health check, leave BOTH offline and register NOTHING!
  rc=0; run_u op-reopen-sick upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next616" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  echo "active" > "$stub/u/status.desktop-cell-1"
  echo "offline" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-reopen-sick upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next616" RUN_ATTEMPT=2 STUB_UNHEALTHY_CELL=desktop-cell-1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "D: reopening retry with sick cell-1 did not fail closed! rc=$rc out=$out"
  fi
  [ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] \
    || fail "D: reopening retry did not take both cells offline first!"
  if grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "D: reopening retry registered a cell even though cell-1 was sick!"
  fi
  out="$(run_u op-reopen-sick upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next616" RUN_ATTEMPT=3 2>&1)" || fail "D cleanup failed: $out"

  # (E) close_pool retry + read-back tests:
  # E1: 2nd /offline request fails twice then succeeds on 3rd try -> move succeeds!
  rm -f "$stub/u/offline.fail.desktop-cell-2"
  : > "$stub/u/log"
  out="$(run_u op-close-retry upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next617" STUB_FAIL_OFFLINE_CELL=desktop-cell-2 STUB_FAIL_OFFLINE_COUNT=2 2>&1)" \
    || fail "E1: close_pool did not succeed when 2nd cell failed twice then worked: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next617$' <<<"$out" || fail "E1: missing POOL_MOVE_DONE"
  [ "$(grep -c 'cells/offline {"cell_id":"desktop-cell-2"}' "$stub/u/log")" -eq 3 ] \
    || fail "E1: expected 3 offline tries for desktop-cell-2, got $(grep -c 'cells/offline {"cell_id":"desktop-cell-2"}' "$stub/u/log")"

  # E2: closing never works (one cell stays open): both are registered again, nothing was stopped.
  rm -f "$stub/u/offline.fail.desktop-cell-2"
  rc=0; out="$(run_u op-close-never upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next618" STUB_FAIL_OFFLINE_CELL=desktop-cell-2 STUB_FAIL_OFFLINE_COUNT=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "is OPEN again on its old image" <<<"$out" || [ -f "$stub/u/state/move-desktop.env" ]; then
    fail "E2: a close that failed halfway did not open the pool again! rc=$rc out=$out"
  fi

  # Point 2a: cell turns unhealthy AFTER pin write (post wait_cell_ready) and BEFORE register ->
  # MUST fail pre_reopen_health, open NOTHING (no /register call), and keep pool CLOSED!
  rm -f "$stub/u/hc.count" "$stub/u/state/pin-desktop.env"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-pre-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next603" STUB_FAIL_HEALTH_PHASE=pre_reopen 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "pre_reopen_health" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "Point 2a: pre-reopen health failure did not stop cleanly closed! rc=$rc out=$out"
  fi
  if grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "Point 2a: pre-reopen health failure still registered a cell!"
  fi
  rm -f "$stub/u/hc.count"
  out="$(run_u op-pre-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next603" RUN_ATTEMPT=2 2>&1)" || fail "Point 2a cleanup failed: $out"

  # Point 2b: both cells pass wait_cell_ready AND pre-reopen check, then desktop-cell-2 fails
  # post-reopen live health check -> MUST close desktop-cell-2 FIRST, then cell-1, and report CLOSED!
  rm -f "$stub/u/hc.count" "$stub/u/state/pin-desktop.env"
  : > "$stub/u/log"
  rc=0; out="$(run_u op-post-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next604" STUB_FAIL_HEALTH_PHASE=post_reopen_cell2 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_reopen_health" <<<"$out" || ! grep -q "closed both cells again" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "Point 2b: post-reopen health failure did not close pool back! rc=$rc out=$out"
  fi
  # Verify desktop-cell-2 (the failing cell) was closed BEFORE desktop-cell-1 in the rollback!
  rollback_offlines="$(awk '/cells\/register/ { seen=1 } seen && /cells\/offline/ { print }' "$stub/u/log")"
  first_closed="$(head -n1 <<<"$rollback_offlines")"
  grep -q '"cell_id":"desktop-cell-2"' <<<"$first_closed" \
    || fail "Point 2b: post-reopen rollback did not close the failing cell (desktop-cell-2) first! got: $rollback_offlines"
  [ "$(cat "$stub/u/status.desktop-cell-1")" = "offline" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" = "offline" ] \
    || fail "Point 2b: cells were not closed back offline after post-reopen health failure"
  rm -f "$stub/u/hc.count"
  out="$(run_u op-post-reopen upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next604" RUN_ATTEMPT=2 2>&1)" || fail "Point 2b cleanup failed: $out"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-next604$' <<<"$out" || fail "Point 2b cleanup missing POOL_MOVE_DONE"

  # ── Final 5-point Astra review tests (each fails without its fix) ────
  # F1: a damaged state file is refused on attempt 1 AND 2 with ZERO database calls. The file names this very
  #     operation, a reset that already reopened: without the check, attempt 2 would drop the database again.
  f1="$stub/u/state/move-desktop.env"
  f1_set() { sed -i.bak "s|^${1}=.*|${2}|" "$f1" && rm -f "$f1.bak"; }
  for kind in renamed doubled missing space_phase bare_phase bad_phase bad_db_state; do
    for att in 1 2; do
      cp "$stub/u/state/done-desktop.env" "$f1"
      f1_set OP_ID "OP_ID=op-f1-bad"; f1_set MOVE_ACTION "MOVE_ACTION=reset_empty"; f1_set PHASE "PHASE=reopening"
      f1_set NEW_IMAGE "NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-next701"
      case "$kind" in
        renamed)      f1_set PHASE "PHAS=reopening" ;;
        doubled)      printf '\nPHASE=%s\n' "''" >> "$f1" ;;
        missing)      f1_set PHASE "" ;;
        space_phase)  f1_set PHASE "PHASE= reopening" ;;
        bare_phase)   f1_set PHASE "PHASE=" ;;
        bad_phase)    f1_set PHASE "PHASE=bogus" ;;
        bad_db_state) f1_set PHASE "PHASE=''"; f1_set DB_STATE "DB_STATE=bogus" ;;
      esac
      : > "$stub/u/log"
      if [ "$att" = 1 ]; then why="is unreadable"; else why="This job can't continue: start a new dispatch."; fi
      rc=0; out="$(run_u op-f1-bad reset_empty TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next701" RUN_ATTEMPT="$att" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -qF "$why" <<<"$out"; then fail "F1 (${kind}, att=${att}): damaged state file was not refused as such! rc=$rc out=$out"; fi
      if grep -q '^db_' "$stub/u/log"; then fail "F1 (${kind}, att=${att}): ran DB command on damaged state file! log=$(cat "$stub/u/log")"; fi
    done
  done
  rm -f "$f1"

  # F2: Offline POSTs succeed, but read-back fails OR shows a cell still active ->
  #     no further step (no compose stop, no backup after closing). Without a read-back the way
  #     back can't be confirmed either: UNKNOWN. With one, the pool is opened again.
  for rb_mode in fail active; do
    : > "$stub/u/log"
    if [ "$rb_mode" = "fail" ]; then
      rc=0; out="$(run_u "op-f2-${rb_mode}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next702" STUB_READBACK_FAIL=1 2>&1)" || rc=$?
    else
      rc=0; out="$(run_u "op-f2-${rb_mode}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next702" STUB_OFFLINE_STAYS_ACTIVE=desktop-cell-2 2>&1)" || rc=$?
    fi
    if [ "$rb_mode" = "fail" ]; then want="state is UNKNOWN"; else want="is OPEN again on its old image"; fi
    if [ "$rc" -eq 0 ] || ! grep -q "$want" <<<"$out" || grep -qE "remains CLOSED|was not closed" <<<"$out"; then
      fail "F2 (readback ${rb_mode}): did not say '$want'! rc=$rc out=$out"
    fi
    if awk '/cells\/offline/{c=1} c' "$stub/u/log" | grep -qE '^compose stop |^db_dump$'; then
      fail "F2 (readback ${rb_mode}): continued past failed close read-back! log=$(cat "$stub/u/log")"
    fi
    # Cleanly finish op-f2-fail so state returns open.
    [ "$rb_mode" = "fail" ] || continue
    out="$(run_u "op-f2-${rb_mode}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next702" RUN_ATTEMPT=2 2>&1)" || fail "F2 (${rb_mode}) cleanup failed: $out"
  done

  # F3: Wrong image ID on one cell -> fails health check, NOTHING is registered!
  : > "$stub/u/log"
  rc=0; out="$(run_u op-f3-img upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next703" STUB_WRONG_IMAGE_CELL=desktop-cell-2 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "remains CLOSED" <<<"$out"; then
    fail "F3: wrong image ID on desktop-cell-2 did not fail closed! rc=$rc out=$out"
  fi
  if grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "F3: wrong image ID still registered a cell!"
  fi
  out="$(run_u op-f3-img upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next703" RUN_ATTEMPT=2 2>&1)" || fail "F3 cleanup failed: $out"

  # F4: Stale retry with different staged files -> shared files stay byte-for-byte unchanged!
  mkdir -p "$stub/u/.stage-stale-2"
  printf 'STALE-COMPOSE-OVERWRITE\n' > "$stub/u/.stage-stale-2/docker-compose.cells.yml"
  printf 'STALE-STUCK-OVERWRITE\n'   > "$stub/u/.stage-stale-2/stuck-runs.sh"
  cmp_before="$(sha256sum "$stub/u/docker-compose.cells.yml" "$stub/u/stuck-runs.sh")"
  rc=0; out="$(run_u op-stale-stage upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next704" RUN_ATTEMPT=2 STAGE_DIR="$stub/u/.stage-stale-2" 2>&1)" || rc=$?
  cmp_after="$(sha256sum "$stub/u/docker-compose.cells.yml" "$stub/u/stuck-runs.sh")"
  if [ "$rc" -eq 0 ] || ! grep -q "This job can't continue: start a new dispatch." <<<"$out"; then
    fail "F4: stale retry with stage dir was not refused! rc=$rc out=$out"
  fi
  [ "$cmp_before" = "$cmp_after" ] || fail "F4: stale retry overwrote shared files from STAGE_DIR!"

  # F5: Failing read of .env -> .env stays byte-for-byte identical (in both upgrade-cell-pool.sh and apply-pool-pins.sh)!
  if [ "$(id -u)" -ne 0 ]; then
    # F5a: upgrade-cell-pool.sh set_env_kv with unreadable .env during attempt 2 (move file already has OLD_IMAGE).
    rc=0; run_u op-f5-env upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next705" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
    env_sha_before="$(sha256sum "$stub/u/.env" | cut -d' ' -f1)"
    chmod 000 "$stub/u/.env"
    rc=0; out="$(run_u op-f5-env upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next705" RUN_ATTEMPT=2 2>&1)" || rc=$?
    chmod 600 "$stub/u/.env"
    env_sha_after="$(sha256sum "$stub/u/.env" | cut -d' ' -f1)"
    [ "$rc" -ne 0 ] || fail "F5a: unreadable .env did not abort upgrade! out=$out"
    [ "$env_sha_before" = "$env_sha_after" ] || fail "F5a: unreadable .env was modified or shortened!"
    out="$(run_u op-f5-env upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next705" RUN_ATTEMPT=2 2>&1)" || fail "F5a cleanup failed: $out"

    # F5b: apply-pool-pins.sh set_kv with unreadable incoming .env keeps it byte-for-byte identical!
    printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-ccccccc\nPIN_TAG=sha-ccccccc\n' > "$stub/pins/state/pin-desktop.env"
    cp "$stub/pins/old.env" "$stub/pins/new.env"
    p_sha_before="$(sha256sum "$stub/pins/new.env" | cut -d' ' -f1)"
    chmod 000 "$stub/pins/new.env"
    rc=0; SAVED_ELSA_TAG_DESKTOP="sha-aaaaaaa" SAVED_ELSA_TAG_SAAS="sha-aaaaaaa" \
      PATH="$stub/pins/bin:$PATH" bash "$pins" "$stub/pins/old.env" "$stub/pins/new.env" "$stub/pins/state" "desktop-cell-1=desktop saas-cell-1=saas" >/dev/null 2>&1 || rc=$?
    chmod 600 "$stub/pins/new.env"
    p_sha_after="$(sha256sum "$stub/pins/new.env" | cut -d' ' -f1)"
    [ "$rc" -ne 0 ] || fail "F5b: apply-pool-pins.sh did not fail on unreadable .env"
    [ "$p_sha_before" = "$p_sha_after" ] || fail "F5b: apply-pool-pins.sh corrupted unreadable .env!"
  fi

  # F6: Preflight failure with both cells already offline says closed after the read-back, unknown without one, NEVER "was not closed"!
  echo "offline" > "$stub/u/status.desktop-cell-1"; echo "offline" > "$stub/u/status.desktop-cell-2"
  rc=0; out_off="$(run_u op-f6-off upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next706" STUB_MISSING_IMAGE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q "was not closed" <<<"$out_off" || ! grep -q "remains CLOSED" <<<"$out_off"; then
    fail "F6 (offline preflight): did not say CLOSED after the read-back! rc=$rc out=$out_off"
  fi
  rc=0; out_gw="$(run_u op-f6-gw upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next706" STUB_MISSING_IMAGE=1 STUB_GATEWAY_DOWN=1 2>&1)" || rc=$?
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  if [ "$rc" -eq 0 ] || grep -q "was not closed" <<<"$out_gw" || ! grep -q "state is UNKNOWN" <<<"$out_gw"; then
    fail "F6 (gateway down preflight): did not say UNKNOWN! rc=$rc out=$out_gw"
  fi

  # R1: Retry after kill with both cells stopped and CELLS_STARTED=no arms way-back BEFORE pull/staging.
  #     With registry down on retry, old cells start and pool opens again!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/r1.marker"
  img_r1="$(grep -m1 '^TAMMA_ELSA_DESKTOP_IMAGE=' "$stub/u/.env" | cut -d= -f2-)"
  ( run_u op-r1-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next801" \
      TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/u/r1.marker" >/dev/null 2>&1 ) &
  r1_job=$!
  kill_move upgrade "$stub/u/r1.marker" "$r1_job"
  if [ ! -f "$stub/u/state/move-desktop.env" ] || ! grep -q '^CELLS_STARTED=no$' "$stub/u/state/move-desktop.env"; then
    fail "R1 setup: expected move file with CELLS_STARTED=no"
  fi
  : > "$stub/u/log"
  rc=0; out_r1="$(STUB_RUN_ATTEMPT=2 run_u op-r1-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next801" \
    PULL_TARGET=1 STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "R1: retry with registry down should exit non-zero"
  went_back "R1 retry with registry down" "$out_r1" "$img_r1"

  # R2: Bounded calls helper in upgrade-cell-pool.sh (no hanging docker inspect/ps under lock).
  grep -q '^run_bounded()' "$upgrade" || fail "R2: upgrade-cell-pool.sh missing run_bounded helper"
  : > "$stub/u/log"
  t_r2=$SECONDS
  rc=0; out_r2="$(run_u op-r2-hang upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next802" \
    CMD_TIMEOUT=5 STUB_HANG_CMD=inspect 2>&1)" || rc=$?
  elapsed_r2=$((SECONDS - t_r2))
  if [ "$rc" -eq 0 ] || [ "$elapsed_r2" -ge 60 ]; then
    fail "R2: hanging docker inspect was not bounded (rc=$rc elapsed=${elapsed_r2}s out=$out_r2)"
  fi

  # R3: Way-back checks surviving container images, retags moved OLD_IMAGE from OLD_IMAGE_ID
  #     when a container is missing, and starts nothing if OLD_IMAGE_ID is gone.
  # R3a: Tag republished + desktop-cell-2 missing -> retags OLD_IMAGE to OLD_IMAGE_ID before compose up!
  rm -f "$stub/u/tag."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  : > "$stub/u/log"
  rc=0; out_r3a="$(run_u op-r3a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next803" \
    STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_TAG_POINTS_OTHER_LATE=1 STUB_MISSING_CONTAINER=desktop-cell-2 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "R3a: should fail move on late unexpected runs"
  went_back "R3a republished tag + missing container" "$out_r3a" "$img_r1"
  img_r1_id="sha256:stub-${img_r1##*:}"
  if [ "${img_r1##*:}" = "sha-6ddd6c0" ] || [ "${img_r1##*:}" = "sha-c9dc5e4" ]; then img_r1_id="sha256:stub-image-id"; fi
  retag_line="$(grep -n "^docker_tag ${img_r1_id} ${img_r1}$" "$stub/u/log" | head -n1 | cut -d: -f1 || true)"
  up_line="$(grep -n '^compose up --pull never -d --no-recreate' "$stub/u/log" | head -n1 | cut -d: -f1 || true)"
  if [ -z "$retag_line" ] || [ -z "$up_line" ] || [ "$retag_line" -ge "$up_line" ]; then
    fail "R3a: way-back did not retag OLD_IMAGE before compose up! log=$(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/tag."*

  # R3b: OLD_IMAGE_ID gone on host -> way-back starts NOTHING, stays closed, says so!
  : > "$stub/u/log"
  rc=0; out_r3b="$(run_u op-r3b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next803" \
    STUB_OLD_IMAGE_LATE_GONE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up ' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out_r3b" || grep -q "is OPEN again" <<<"$out_r3b"; then
    fail "R3b: OLD_IMAGE_ID gone must start nothing and stay closed! rc=$rc out=$out_r3b log=$(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/elsa-desktop-op-back-image.pgdump.gz"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # R3c: Surviving container with wrong image -> way-back starts NOTHING, stays closed!
  : > "$stub/u/log"
  rc=0; out_r3c="$(run_u op-r3c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next803" \
    STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_WRONG_IMAGE_CELL=desktop-cell-1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up ' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out_r3c" || grep -q "is OPEN again" <<<"$out_r3c"; then
    fail "R3c: surviving container with wrong image must start nothing and stay closed! rc=$rc out=$out_r3c log=$(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/elsa-desktop-op-back-image.pgdump.gz"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # R4: Kill during settings writes (after .env updated, before CELLS_STARTED=yes), then failed retry ->
  #     puts old settings (.env and pool-desktop.env) back, starts old cells, reopens pool!
  rm -f "$stub/u/r4.marker" "$stub/u/pool-desktop.env"
  ( run_u op-r4-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next804" \
      TEST_KILL_AT=during_write_settings TEST_KILL_MARKER="$stub/u/r4.marker" >/dev/null 2>&1 ) &
  r4_job=$!
  kill_move upgrade "$stub/u/r4.marker" "$r4_job"
  grep -q '^TAMMA_ELSA_DESKTOP_IMAGE=ghcr\.io/tam-ma/tamma-elsa:sha-next804$' "$stub/u/.env" \
    || fail "R4: .env was not partly written before kill"
  grep -q '^CELLS_STARTED=no$' "$stub/u/state/move-desktop.env" \
    || fail "R4: CELLS_STARTED was already yes before new cells started!"
  : > "$stub/u/log"
  rc=0; out_r4="$(STUB_RUN_ATTEMPT=2 run_u op-r4-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next814" \
    PULL_TARGET=1 STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "R4: failed retry should exit non-zero"
  went_back "R4 kill during settings writes + failed retry" "$out_r4" "$img_r1"
  [ ! -f "$stub/u/pool-desktop.env" ] || fail "R4: pool-desktop.env was not restored to unset"
  rm -f "$stub/u/state/move-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=%s\n' "$img_r1" > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # R5: Failed way-back where open_pool succeeded, check_cell_live failed, and close_pool failed ->
  #     must NEVER print "was not closed", MUST print "UNKNOWN, check"!
  : > "$stub/u/log"
  rm -f "$stub/u/hc.count"
  # In try_go_back, wait_cell_ready passes, open_pool registers cells, then post-open check_cell_live fails!
  rc=0; out_r5="$(run_u op-r5-state upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next805" \
    STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_FAIL_HEALTH_PHASE=after_back_open STUB_FAIL_OFFLINE_AFTER_BACK=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q "was not closed" <<<"$out_r5" || ! grep -qi "unknown, check" <<<"$out_r5"; then
    fail "R5: failed way-back with active gateway printed wrong state! rc=$rc out=$out_r5"
  fi
  echo "PASS group: Point 2a/2b & R5"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/hc.count"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # R8 / R9: deploy-hetzner.yml gives moves/restores their own higher job timeout-minutes and normal deploys >= 60m.
  grep -qE '^    timeout-minutes: \$\{\{ inputs\.pool_upgrade_action != '\'''\'' && [0-9]+ \|\| [0-9]+ \}\}$' "$wf" \
    || fail "R8: deploy-hetzner.yml missing separate job timeout-minutes for moves/restores"

  # R9: With real GNU timeout (or process-group-isolating timeout), killing the move process group during stop
  #     leaves deploy.lock HELD while the surviving stop runs, then releases it as soon as the stop has ended.
  if [ -n "${CI:-}" ]; then
    real_to="$(command -v timeout || true)"
    if [ -z "$real_to" ] || ! "$real_to" --version 2>&1 | grep -qi 'GNU'; then
      fail "R9: CI must run with real GNU timeout"
    fi
  fi
  : > "$stub/u/log"
  : > "$stub/u/hold"
  rm -f "$stub/u/r9.kill" "$stub/u/r9.stop" "$stub/u/state/move-desktop.env"
  r9_pgid="$(python3 -c '
import os, subprocess, sys
p = subprocess.Popen(sys.argv[1:], start_new_session=True, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
p.stdin.write(b"test-admin-secret")
p.stdin.close()
print(p.pid)
' env PATH="$stub/u/bin:$PATH" OP_ID=op-r9 RUN_ATTEMPT=1 STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
    TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next809" \
    TEST_KILL_AT=during_stop TEST_KILL_MARKER="$stub/u/r9.kill" \
    STUB_STOP_STARTED_MARKER="$stub/u/r9.stop" STUB_STOP_HOLD="$stub/u/hold" \
    bash "$stub/u/scripts/upgrade-cell-pool.sh" upgrade "$stub/u/docker-compose.cells.yml" -- desktop)"
  for _ in $(seq 1 600); do [ -f "$stub/u/r9.kill" ] && [ -f "$stub/u/r9.stop" ] && break; sleep 0.1; done
  kill -9 -- "-${r9_pgid}" 2>/dev/null || true
  for _ in $(seq 1 600); do
    ps -o pgid= -e 2>/dev/null | awk -v g="$r9_pgid" '$1 == g { found=1 } END { exit !found }' || break
    sleep 0.1
  done
  if flock -n "$stub/u/state/deploy.lock" true 2>/dev/null; then
    fail "R9: deploy.lock was NOT held while surviving stop still ran after killing PGID"
  else
    # On Linux, require at least one holder in /proc/*/fd and verify every holder is only the stop command.
    if [ -d /proc ]; then
      python3 - "$stub/u/state/deploy.lock" <<'PY' || fail "R9: deploy.lock holder check failed"
import os, sys
lp = os.path.realpath(sys.argv[1])
lst = os.stat(lp)
me = os.getpid()
holders = []
for n in os.listdir("/proc"):
    if not n.isdigit() or int(n) == me:
        continue
    fd_dir = f"/proc/{n}/fd"
    try:
        fds = os.listdir(fd_dir)
    except OSError:
        continue
    for fd in fds:
        try:
            st = os.stat(f"{fd_dir}/{fd}")
            if st.st_ino == lst.st_ino and st.st_dev == lst.st_dev:
                cmd = open(f"/proc/{n}/cmdline", "rb").read().replace(b"\x00", b" ").decode("utf-8", "replace").strip()
                holders.append((int(n), cmd))
                break
        except OSError:
            continue
assert holders, "expected at least one lock holder while lock is held"
for pid, cmd in holders:
    assert ("timeout" in cmd and "stop" in cmd) or ("docker" in cmd and "stop" in cmd), f"unexpected holder {pid}: {cmd}"
PY
    fi
    # While the surviving stop holds deploy.lock, both a valid upgrade retry and a valid restore
    # must fail with the exact Deploy locked message (never an unrelated arg/move-id error).
    r9_upg_rc=0; r9_upg_out="$(STUB_RUN_ATTEMPT=2 run_u op-r9 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-next809" 2>&1)" || r9_upg_rc=$?
    if [ "$r9_upg_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$r9_upg_out"; then
      fail "R9: second upgrade did not fail with Deploy locked (rc=$r9_upg_rc out=$r9_upg_out)"
    fi
    r9_rest_rc=0; r9_rest_out="$(run_u op-r9-rest restore RESTORE_MOVE_ID="op-r9" 2>&1)" || r9_rest_rc=$?
    if [ "$r9_rest_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$r9_rest_out"; then
      fail "R9: restore did not fail with Deploy locked (rc=$r9_rest_rc out=$r9_rest_out)"
    fi
  fi
  rm "$stub/u/hold"
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "R9: deploy.lock was not released after the stop ended"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/elsa-desktop-op-back-image.pgdump.gz" "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # P0: Pin exactly the three CI jobs that need GNU timeout to ubuntu-24.04.
  for job_id in flow-store-env pool-move-script-part cell-pool-move-rehearsal-part; do
    job_runs_on="$(awk -v j="$job_id" '
      $0 ~ "^  " j ":" { on=1; next }
      on && /^  [a-zA-Z0-9_-]+:/ { exit }
      on && /^    runs-on:/ { print $2; exit }
    ' .github/workflows/ci.yml)"
    [ "$job_runs_on" = "ubuntu-24.04" ] || fail "P0: ci.yml job ${job_id} runs-on='${job_runs_on}', want ubuntu-24.04"
  done

  # P2: Reopening shortcut must pull/resolve target under lock first and decide on immutable image ID.
  #     If pull republishes the same tag from A to B while PHASE=reopening and A is gone, BOTH cells must be stopped
  #     before B starts! (While A is on the host, the saved tag means A: O6.)
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  rc=0; run_u op-p2-repub upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p2tag1" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "P2 setup: half reopen should fail"
  grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env" || fail "P2 setup: PHASE=reopening not written"
  grep -q '^NEW_IMAGE_ID=sha256:stub-sha-p2tag1$' "$stub/u/state/move-desktop.env" || fail "P2: NEW_IMAGE_ID not stored in move file"
  # The cells, the recorded image and the tag are gone from the host; the tag of a cell that is there would not be pulled again.
  : > "$stub/u/log"; : > "$stub/u/tag.sha256_stub-sha-p2tag1"; : > "$stub/u/tag.ghcr.io_tam-ma_tamma-elsa_sha-p2tag1"
  rm -f "$stub/u/running_img."* "$stub/u/cell_state."*; : > "$stub/u/removed.desktop-cell-1"; : > "$stub/u/removed.desktop-cell-2"
  out_p2="$(run_u op-p2-repub2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p2tag1" \
    PULL_TARGET=1 STUB_PULL_REPUBLISH_ID="sha256:stub-p2-republished-B" 2>&1)" \
    || fail "P2: republished tag during reopening failed: $out_p2"
  p2_stop_line="$(grep -n '^compose stop -t 60 desktop-cell-1 desktop-cell-2$' "$stub/u/log" | head -n1 | cut -d: -f1 || true)"
  p2_up_line="$(grep -n '^compose up --pull never -d --wait --wait-timeout 240 desktop-cell-1 desktop-cell-2$' "$stub/u/log" | head -n1 | cut -d: -f1 || true)"
  if [ -z "$p2_stop_line" ] || [ -z "$p2_up_line" ] || [ "$p2_stop_line" -ge "$p2_up_line" ]; then
    fail "P2: republished tag during reopening skipped compose stop before starting B! log=$(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"

  # P3: Once CELLS_STARTED=yes, upgrade must refuse a target whose immutable image ID equals OLD_IMAGE_ID
  #     before anything is stopped, across after_one_started, after_pin, after_one_registered, fix_forward,
  #     and via another tag pointing to the same old image. Message names restore ONLY where restore is allowed!
  for p3_case in after_one_started after_pin after_one_registered; do
    rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/p3.m"
    printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
    echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
    ( run_u "op-p3-${p3_case}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p3new1" \
        TEST_KILL_AT="$p3_case" TEST_KILL_MARKER="$stub/u/p3.m" >/dev/null 2>&1 ) &
    p3_job=$!
    kill_move upgrade "$stub/u/p3.m" "$p3_job"
    # Same old tag
    : > "$stub/u/log"
    rc=0; out_p3="$(run_u "op-p3-back-${p3_case}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_old_image" <<<"$out_p3" || grep -q '^compose stop ' "$stub/u/log"; then
      fail "P3 (${p3_case}): upgrade to OLD_IMAGE was not refused before stop! rc=$rc out=$out_p3"
    fi
    if [ "$p3_case" = "after_one_registered" ]; then
      if grep -q 'pool_upgrade_action=restore\|[Rr]un restore\|[Uu]se restore' <<<"$out_p3" || ! grep -q '^- Next step: .*pool_upgrade_action=upgrade' <<<"$out_p3"; then fail "P3 (${p3_case}): message named restore even though reopening already started: $out_p3"; fi
    else
      if ! grep -q "restore" <<<"$out_p3"; then fail "P3 (${p3_case}): message omitted restore where restore is allowed: $out_p3"; fi
    fi
    # Different tag pointing to the exact same OLD_IMAGE_ID
    : > "$stub/u/log"
    rc=0; out_p3a="$(run_u "op-p3-alias-${p3_case}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p3alias" \
      STUB_ALIAS_TAG="sha-p3alias" STUB_ALIAS_TARGET_ID="sha256:stub-image-id" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_old_image" <<<"$out_p3a" || grep -q '^compose stop ' "$stub/u/log"; then
      fail "P3 (${p3_case} alias): alias tag pointing to OLD_IMAGE_ID was not refused before stop! rc=$rc out=$out_p3a"
    fi
  done
  # P3 in PHASE=fix_forward: must also refuse OLD_IMAGE without naming restore!
  sed -i.bak 's/^PHASE=.*/PHASE=fix_forward/' "$stub/u/state/move-desktop.env" && rm -f "$stub/u/state/move-desktop.env.bak"
  : > "$stub/u/log"
  rc=0; out_p3ff="$(run_u op-p3-ff upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_old_image" <<<"$out_p3ff" || grep -q '^compose stop ' "$stub/u/log" \
     || grep -q 'pool_upgrade_action=restore\|[Rr]un restore\|[Uu]se restore' <<<"$out_p3ff" || ! grep -q '^- Next step: .*pool_upgrade_action=upgrade' <<<"$out_p3ff"; then
    fail "P3 (fix_forward): wrong refusal or named restore! rc=$rc out=$out_p3ff"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # P4: Mutating admin_req (offline / register) keeps FD 9 so a surviving call still holds deploy.lock.
  : > "$stub/u/hold"
  rm -f "$stub/u/p4.off" "$stub/u/state/move-desktop.env"
  p4_pgid="$(python3 -c '
import subprocess, sys
p = subprocess.Popen(sys.argv[1:], start_new_session=True, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
p.stdin.write(b"test-admin-secret"); p.stdin.close()
print(p.pid)
' env PATH="$stub/u/bin:$PATH" OP_ID=op-p4-adm RUN_ATTEMPT=1 STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
    TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p4test" \
    STUB_OFFLINE_STARTED_MARKER="$stub/u/p4.off" STUB_OFFLINE_HOLD="$stub/u/hold" \
    bash "$stub/u/scripts/upgrade-cell-pool.sh" upgrade "$stub/u/docker-compose.cells.yml" -- desktop)"
  for _ in $(seq 1 600); do [ -f "$stub/u/p4.off" ] && break; sleep 0.1; done
  kill -9 -- "-${p4_pgid}" 2>/dev/null || true
  for _ in $(seq 1 600); do
    ps -o pgid= -e 2>/dev/null | awk -v g="$p4_pgid" '$1 == g { found=1 } END { exit !found }' || break
    sleep 0.1
  done
  if flock -n "$stub/u/state/deploy.lock" true 2>/dev/null; then
    fail "P4: deploy.lock was NOT held while surviving mutating admin_req (offline) still ran!"
  fi
  rm "$stub/u/hold"
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "P4: deploy.lock was not released after mutating admin_req ended"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/p4.off"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # P5 / Q10: Staging loop failure stops before changing the pool and names the failing file.
  if [ "$(id -u)" -ne 0 ]; then
    mkdir -p "$stub/u/.stage-p5-1"
    printf 'BAD-STAGE\n' > "$stub/u/.stage-p5-1/stuck-runs.sh"
    chmod 000 "$stub/u/.stage-p5-1/stuck-runs.sh"
    p5_before="$(sha256sum "$stub/u/stuck-runs.sh")"
    : > "$stub/u/log"
    rc=0; out_p5="$(run_u op-p5-stage upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p5test" \
      STAGE_DIR="$stub/u/.stage-p5-1" 2>&1)" || rc=$?
    chmod 600 "$stub/u/.stage-p5-1/stuck-runs.sh" 2>/dev/null || true
    rm -rf "$stub/u/.stage-p5-1"
    p5_after="$(sha256sum "$stub/u/stuck-runs.sh")"
    if [ "$rc" -eq 0 ] || ! grep -q "stuck-runs.sh" <<<"$out_p5" || ! grep -q "the pool was not changed" <<<"$out_p5" || [ "$p5_before" != "$p5_after" ] || grep -q '/offline' "$stub/u/log"; then
      fail "P5/Q10: staging failure did not stop cleanly with filename and 'the pool was not changed'! rc=$rc out=$out_p5"
    fi
  fi

  # P6: Unified state reporter function exists, reports half-registered gateway as UNKNOWN,
  #     never contradicts MOVE_FILE, and redundant write before rm in go_back is gone.
  grep -q '^report_final_state()' "$upgrade" || fail "P6: upgrade-cell-pool.sh missing report_final_state()"
  if awk '/^go_back\(\)/,/^}/' "$upgrade" | grep -B2 'rm -f "\$MOVE_FILE"' | grep -q 'write_move_file'; then
    fail "P6: go_back still has redundant write_move_file right before rm -f MOVE_FILE"
  fi
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "offline" > "$stub/u/status.desktop-cell-2"
  rc=0; out_p6="$(run_u op-p6-half upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p6test" STUB_MISSING_IMAGE=1 2>&1)" || rc=$?
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  if [ "$rc" -eq 0 ] || ! grep -q "state is UNKNOWN" <<<"$out_p6" || ! grep -q "^State: pool=unknown " <<<"$out_p6"; then
    fail "P6: half-registered gateway did not report UNKNOWN via report_final_state! rc=$rc out=$out_p6"
  fi

  # P7 / Q8: Time limits on remaining commands + complete worst-case budget calculation + step capping.
  grep -q '^run_bounded()' "$pins" || fail "P7: apply-pool-pins.sh missing run_bounded helper"
  grep -q 'timeout -k 10' "$wf" || fail "P7: deploy-hetzner.yml missing timeout -k on pull/up/inspect calls"
  grep -q 'GO_BACK_BUDGET=' "$upgrade" || fail "Q8: upgrade-cell-pool.sh missing GO_BACK_BUDGET calculation"
  grep -q 'CLOSE_TO_END_BUDGET=' "$upgrade" || fail "P7: upgrade-cell-pool.sh missing CLOSE_TO_END_BUDGET calculation"
  grep -q 'TOTAL_WORST_CASE_BUDGET=' "$upgrade" || fail "P7: upgrade-cell-pool.sh missing TOTAL_WORST_CASE_BUDGET calculation"
  job_move_min="$(sed -nE 's/^    timeout-minutes: \$\{\{ inputs\.pool_upgrade_action != '\'''\'' && ([0-9]+) \|\| [0-9]+ \}\}$/\1/p' "$wf" | head -n1)"
  job_norm_min="$(sed -nE 's/^    timeout-minutes: \$\{\{ inputs\.pool_upgrade_action != '\'''\'' && [0-9]+ \|\| ([0-9]+) \}\}$/\1/p' "$wf" | head -n1)"
  [ -n "$job_norm_min" ] && [ "$job_norm_min" -ge 145 ] || fail "Q5/M6: normal deploy job timeout (${job_norm_min:-unset}m) must be >= 145m to cover 15m lock wait + 30s manifest polling + bounded steps"
  grep -qE '^MANIFEST_TRY_TIMEOUT="\$\{MANIFEST_TRY_TIMEOUT:-30\}"$' "$upgrade" || fail "P7: MANIFEST_TRY_TIMEOUT default must be 30"
  grep -qE '^MANIFEST_TIMEOUT="\$\{MANIFEST_TIMEOUT:-120\}"$' "$upgrade" || fail "P7: MANIFEST_TIMEOUT default must be 120"
  grep -qE '^MANIFEST_RETRY_INTERVAL="\$\{MANIFEST_RETRY_INTERVAL:-3\}"$' "$upgrade" || fail "P7: MANIFEST_RETRY_INTERVAL default must be 3"
  grep -q 'curl --http2-prior-knowledge -fsS --max-time 30 http://localhost:8080/internal/brain/v1/manifest' "$wf" \
    || fail "P7: deploy-hetzner.yml collect_cell manifest read must use --max-time 30"
  p7_calc="$(bash -c '
    CMD_TIMEOUT=30 MANIFEST_TIMEOUT=120 MANIFEST_TRY_TIMEOUT=30 STOP_TIMEOUT=60 WAIT_TIMEOUT=240 DRAIN_WAIT=10 DUMP_TIMEOUT=300 PULL_TIMEOUT=900 GO_BACK_LIST_WAIT=30 STUCK_AFTER=60
    STOP_LIMIT=$((STOP_TIMEOUT + 60)) UP_LIMIT=$((WAIT_TIMEOUT + 60)) DUMP_LIMIT=$((DUMP_TIMEOUT + 30)) PULL_LIMIT="$PULL_TIMEOUT"
    eval "$(awk "/^KILL_GRACE=/,/^TOTAL_WORST_CASE_BUDGET=/ { print }" "$1")"
    printf "%s %s %s %s\n" "${GO_BACK_BUDGET:-0}" "${CLOSE_TO_END_BUDGET:-0}" "${TOTAL_WORST_CASE_BUDGET:-0}" "${RUN_DEADLINE_SECONDS:-0}"
  ' _ "$upgrade")"
  read -r p7_goback p7_close p7_total p7_deadline <<<"$p7_calc"
  if [ "$p7_goback" -le 0 ] || [ "$p7_close" -le "$p7_goback" ] || [ "$p7_total" -le "$p7_close" ] || [ "$p7_total" -gt "$p7_deadline" ] || [ "$p7_deadline" -ge $((job_move_min * 60)) ]; then
    fail "P7/Q8: budget check failed (goback=${p7_goback}s close=${p7_close}s total=${p7_total}s deadline=${p7_deadline}s job=${job_move_min}m)"
  fi
  # The final report has its own time after the deadline.
  if [ $((p7_deadline + 400)) -ge $((job_move_min * 60)) ] || ! grep -q "^FINAL_REPORT_BUDGET=\$((10 \* B_CMD))\$" "$upgrade" || ! grep -q "= $((p7_deadline + 400))s " "$wf"; then
    fail "P7: the deadline and the final report after it (400s) are not below the job's ${job_move_min}m, or deploy-hetzner.yml does not name their sum"
  fi
  grep -q "^    # .*= ${p7_total}s " "$wf" || fail "P7: the time budget in deploy-hetzner.yml's comment is not the script's ${p7_total}s"
  grep -q '^DB_PULL_LIMIT=300$' "$upgrade" || fail "P7: the pull of the database's image must be limited to 300s, below the trial dump that a begun move leaves out"
  : > "$stub/u/log"
  rc=0; out_p7="$(run_u op-p7-deadline upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p7test" RUN_DEADLINE_SECONDS=120 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "nothing was changed" <<<"$out_p7" || grep -q '/offline' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
    fail "P7: insufficient time left did not stop before closing pool! rc=$rc out=$out_p7"
  fi

  # P7c: the final report ends within its limit however many containers there are and however slow Docker is.
  mkdir -p "$stub/p7c"
  printf '#!/usr/bin/env bash\nif [ "$1" = compose ]; then seq 1 10; else sleep 5; echo "running true"; fi\n' > "$stub/p7c/docker"; chmod +x "$stub/p7c/docker"
  out="$(PATH="$stub/p7c:$stub/u/bin:$PATH" bash -c '
    eval "$(sed -n "/^cap_secs()/,/^}/p;/^run_bounded()/,/^}/p;/^service_cids()/,/^}/p;/^detect_cells_state()/,/^}/p;/^report_final_state()/,/^}/p" "$1")"
    LOCK_TAKEN=1 RUN_DEADLINE_SECONDS=1000 RUN_START_SECONDS=0 KILL_GRACE=1 FINAL_REPORT_BUDGET=5 CMD_TIMEOUT=30 GROUP_END="" STATE_REPORTED=0 WENT_BACK_OK=0 GO_BACK_FAILED=0
    POOL=desktop POOL_STATE=closed CELL1=a CELL2=b OLD_IMAGE_ID="running true" MOVE_FILE=/nonexistent DETAIL_LOG=/dev/null SUMMARY_PRINTED=0 BY_HAND=0 NEXT_BY_STATE=0 DC=(docker compose)
    report_final_state "the next step"; echo "took $SECONDS"' _ "$upgrade" 2>&1)"
  p7c_secs="$(sed -n 's/^took //p' <<<"$out")"
  if [ -z "$p7c_secs" ] || [ "$p7c_secs" -gt 40 ] || ! grep -q '^State: pool=closed cells=unknown ' <<<"$out" || ! grep -q '^Next action: the next step$' <<<"$out"; then
    fail "P7c: the final report does not keep its limit of 5s, or does not say what it could not read: $out"
  fi

  # P7b: the time budget counts what really runs. An upgrade that fails right before its first new cell starts and
  #      goes back writes down every limited call; each part of the way must cost no more than the budget has for it.
  rm -f "$stub/u/state/"*-desktop.env "$stub/u/state/flows-desktop-"* "$stub/u/state/elsa-desktop-"* "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  run_u op-p7b-done upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p7bdone" >/dev/null 2>&1 || fail "P7b setup: the first move failed"
  : > "$stub/u/log"
  mkdir -p "$stub/u/.stage-p7b"
  cp "$stub/u/docker-compose.cells.yml" "$stub/u/stuck-runs.sh" "$stub/u/unexpected-runs.sh" "$stub/u/scripts/paused-runs.sh" "$stub/u/.stage-p7b/"
  python3 - "$stub/u/scripts/upgrade-cell-pool.sh" <<'PY'
import re, sys
src = open(sys.argv[1]).read()
call = '''  if [ "${LOCK_TAKEN:-0}" = "1" ]; then
    part=close; if [ "${IN_GO_BACK:-0}" = "1" ]; then part=back; elif [ -z "${rem_budget:-}" ]; then part=before; fi
    printf '%s %s %s %s %s\\n' "$part" "$eff" "${GROUP_END:--}" "$1" "${FUNCNAME[*]}" >> "$STUB_DIR/calls"
  fi
'''
src, n = re.subn(r"(?m)^(  if ! \[\[ \"\$eff\" =~ )", lambda m: call + m.group(1), src, count=1)
assert n == 1
open(sys.argv[1], "w").write(src)
PY
  : > "$stub/u/calls"
  rc=0; out_p7b="$(run_u op-p7b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p7bnext" STAGE_DIR="$stub/u/.stage-p7b" PULL_TARGET=1 \
    STUB_STUDIO=studio-desktop STUB_FAIL_CELLS_STARTED_WRITE=1 2>&1)" || rc=$?
  cp "$upgrade" "$stub/u/scripts/"
  went_back "P7b" "$out_p7b" "ghcr.io/tam-ma/tamma-elsa:sha-p7bdone"
  p7b="$(python3 - "$stub/u/calls" "$((p7_total - p7_close))" "$((p7_close - p7_goback))" "$p7_goback" <<'PY'
import sys
budget = dict(zip(("before", "close", "back"), map(int, sys.argv[2:])))
cost, last = dict.fromkeys(budget, 0), None
for line in open(sys.argv[1]):
    part, secs, group, cmd, funcs = line.split(" ", 4)
    # Both ends of a pipe run at the same time, and all four manifest reads share one limit.
    if cmd in ("gzip", "gunzip"): continue
    # In production the first path check of a move file already answers, a test directory needs both.
    if "load_state_file" in funcs and "is_prod_path" in funcs and last == "path": last = None; continue
    key = "manifests" if "read_cell_manifest" in funcs else None if group == "-" else (group, funcs.split()[-2])
    if key is None or key != last: cost[part] += 165 if key == "manifests" else 70 if key else int(secs) + 10
    last = "path" if "load_state_file" in funcs and "is_prod_path" in funcs else key
for part, secs in budget.items():
    if not 0 < cost[part] <= secs: print(f"{part}: the calls may take {cost[part]}s, the budget has {secs}s")
PY
)"
  [ -z "$p7b" ] || fail "P7b: $p7b"
  rm -rf "$stub/u/.stage-p7b" "$stub/u/calls" "$stub/u/tag."* "$stub/u/state/flows-desktop-"* "$stub/u/state/elsa-desktop-"*

  # P8a: Restore image lookup/pull must happen ONLY after deploy.lock is taken (never in run-pool-move-remote.sh outside lock).
  rm -f "$stub/u/running_img."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0\n' > "$stub/u/.env"
  DIG_P8="ghcr.io/tam-ma/tamma-elsa@sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
  rc=0; run_u op-p8-upg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-p8new1" STUB_REPO_DIGEST="$DIG_P8" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "P8a setup: upgrade should fail unhealthy"
  mkdir -p "$stub/u/stage-p8"
  cp "$remote" "$upgrade" "$stub/u/stage-p8/"
  : > "$stub/u/log"
  (
    exec 9>"$stub/u/state/deploy.lock"
    flock -n 9
    rc=0
    printf 'test-admin-secret' | env PATH="$stub/u/bin:$PATH" STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" \
      TAMMA_DEPLOY_DIR="$stub/u" TAMMA_STATE_DIR="$stub/u/state" \
      GATEWAY_URL="http://127.0.0.1:8080" DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
      STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
      STUB_LOCAL_ID_MISSING=1 \
      bash "$stub/u/stage-p8/run-pool-move-remote.sh" op-p8-rest restore desktop "" 0 0 1 op-p8-upg >/dev/null 2>&1 || rc=$?
    [ "$rc" -ne 0 ] || echo "FAIL_LOCK" > "$stub/u/p8.err"
  )
  [ ! -f "$stub/u/p8.err" ] || fail "P8a: restore succeeded while deploy.lock was held"
  if grep -q '^docker_pull ' "$stub/u/log"; then
    fail "P8a: restore pulled image BEFORE taking deploy.lock! log=$(cat "$stub/u/log")"
  fi

  # P8b: In-container timeout on pg_restore & psql + leftover DB session termination before each DB step.
  grep -q 'timeout -k 10 .*pg_restore' "$upgrade" || fail "P8b: pg_restore missing in-container timeout -k"
  grep -q 'timeout -k 10 .*psql' "$upgrade" || fail "P8b: psql missing in-container timeout -k"
  rm -f "$stub/u/p8.load"
  p8_pgid="$(python3 -c '
import subprocess, sys
p = subprocess.Popen(sys.argv[1:], start_new_session=True, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
p.stdin.write(b"test-admin-secret"); p.stdin.close()
print(p.pid)
' env PATH="$stub/u/bin:$PATH" OP_ID=op-p8-rest1 RUN_ATTEMPT=1 STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 RESTORE_MOVE_ID="op-p8-upg" \
    TEST_KILL_AT=during_load TEST_KILL_MARKER="$stub/u/p8.load" \
    bash "$stub/u/scripts/upgrade-cell-pool.sh" restore "$stub/u/docker-compose.cells.yml" -- desktop)"
  for _ in $(seq 1 600); do [ -f "$stub/u/p8.load" ] && break; sleep 0.1; done
  kill -9 -- "-${p8_pgid}" 2>/dev/null || true
  for _ in $(seq 1 600); do
    ps -o pgid= -e 2>/dev/null | awk -v g="$p8_pgid" '$1 == g { found=1 } END { exit !found }' || break
    sleep 0.1
  done
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "P8b: deploy.lock is still held after the load was killed"
  : > "$stub/u/log"
  rc=0; out_p8s="$(run_u op-p8-rest-stuck restore RESTORE_MOVE_ID="op-p8-upg" STUB_STUCK_DB_SESSIONS=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "db_sessions_active" <<<"$out_p8s" || grep -q '^db_drop$' "$stub/u/log"; then
    fail "P8b: stuck DB session did not refuse before db_drop! rc=$rc out=$out_p8s"
  fi
  : > "$stub/u/leftover_sessions"
  : > "$stub/u/log"
  out_p8ok="$(run_u op-p8-rest-ok restore RESTORE_MOVE_ID="op-p8-upg" 2>&1)" || fail "P8b: restore after killed during_load failed: $out_p8ok"
  grep -q '^db_terminate_sessions$' "$stub/u/log" || fail "P8b: restore did not terminate leftover DB sessions"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-6ddd6c0$' <<<"$out_p8ok" || fail "P8b: restore missing POOL_MOVE_DONE"
  rm -f "$stub/u/running_img."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"

  # Q1: atomic_write keeps FD 9 so a surviving writer blocks concurrent upgrade & restore with Deploy locked.
  : > "$stub/u/hold"
  rm -f "$stub/u/q1.aw" "$stub/u/cell_state."* "$stub/u/no_containers" "$stub/u/stop_attempted"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\nFLOWS_DESKTOP_RELAY_URL=http://flow-relay-desktop:8080/v1/lite/flow-store\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  q1_pgid="$(python3 -c '
import subprocess, sys
p = subprocess.Popen(sys.argv[1:], start_new_session=True, stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
p.stdin.write(b"test-admin-secret"); p.stdin.close()
print(p.pid)
' env PATH="$stub/u/bin:$PATH" OP_ID=op-q1 RUN_ATTEMPT=1 STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
    STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
    MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
    TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1new" \
    STUB_ATOMIC_WRITE_MARKER="$stub/u/q1.aw" STUB_ATOMIC_WRITE_HOLD="$stub/u/hold" \
    bash "$stub/u/scripts/upgrade-cell-pool.sh" upgrade "$stub/u/docker-compose.cells.yml" -- desktop)"
  for _ in $(seq 1 600); do [ -f "$stub/u/q1.aw" ] && break; sleep 0.1; done
  [ -f "$stub/u/q1.aw" ] || fail "Q1/R11: atomic_write never reached the pre-replace writer marker"
  kill -9 -- "-${q1_pgid}" 2>/dev/null || true
  for _ in $(seq 1 600); do
    ps -o pgid= -e 2>/dev/null | awk -v g="$q1_pgid" '$1 == g { found=1 } END { exit !found }' || break
    sleep 0.1
  done
  if flock -n "$stub/u/state/deploy.lock" true 2>/dev/null; then
    fail "Q1: deploy.lock was NOT held while surviving atomic_write writer waited before os.replace"
  else
    q1_u_rc=0; q1_u_out="$(STUB_RUN_ATTEMPT=2 run_u op-q1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1new" 2>&1)" || q1_u_rc=$?
    if [ "$q1_u_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$q1_u_out"; then
      fail "Q1: concurrent upgrade did not get Deploy locked (rc=$q1_u_rc out=$q1_u_out)"
    fi
    q1_r_rc=0; q1_r_out="$(run_u op-q1-rest restore RESTORE_MOVE_ID="op-q1" 2>&1)" || q1_r_rc=$?
    if [ "$q1_r_rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$q1_r_out"; then
      fail "Q1: concurrent restore did not get Deploy locked (rc=$q1_r_rc out=$q1_r_out)"
    fi
  fi
  rm "$stub/u/hold"
  flock -w 60 "$stub/u/state/deploy.lock" true || fail "Q1: deploy.lock was not released after atomic_write finished"
  rm -f "$stub/u/q1.aw" "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/cell_state."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # Q2a: go_back stays armed until CELLS_STARTED=yes is really saved; a failed write goes back.
  : > "$stub/u/log"
  rc=0; out_q2a="$(run_u op-q2a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2anew" \
    STUB_FAIL_CELLS_STARTED_WRITE=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Q2a: failed CELLS_STARTED=yes write should exit non-zero"
  went_back "Q2a failed CELLS_STARTED=yes write" "$out_q2a" "ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4"

  # Q2b-1: compose up fails before any container exists -> final state must NOT claim new_started/old_running,
  #        must report absent containers and "possibly touched by the new engine".
  : > "$stub/u/log"
  rm -f "$stub/u/no_containers" "$stub/u/cell_state."* "$stub/u/running_img."* "$stub/u/state/move-desktop.env"
  rc=0; out_q2b1="$(run_u op-q2b1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2b1new" \
    STUB_UP_FAILS_NO_CONTAINER=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -qE 'cells=(new_started|new_running|old_running)' <<<"$out_q2b1" \
     || ! grep -q 'cells=absent' <<<"$out_q2b1" \
     || ! grep -q 'possibly touched by the new engine' <<<"$out_q2b1"; then
    fail "Q2b-1: compose up failure before containers existed printed wrong state! rc=$rc out=$out_q2b1"
  fi
  rm -f "$stub/u/no_containers" "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # Q2b-2: go_back's own start fails -> must NOT claim old_running or was not closed; reports stopped & CLOSED.
  : > "$stub/u/log"
  rc=0; out_q2b2="$(run_u op-q2b2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2b2new" \
    STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_GOBACK_UP_FAILS=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q 'cells=old_running' <<<"$out_q2b2" || grep -q 'was not closed' <<<"$out_q2b2" \
     || ! grep -q 'cells=stopped' <<<"$out_q2b2" || ! grep -q 'remains CLOSED' <<<"$out_q2b2"; then
    fail "Q2b-2: failed go_back start claimed wrong state! rc=$rc out=$out_q2b2"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # Q3: After an interrupted/failed stop whose containers kept running, go_back stops BOTH cells again
  #     and confirms them stopped under lock BEFORE starting them; if it cannot confirm, state is unknown,
  #     move file is kept, and pool stays closed.
  : > "$stub/u/log"
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env"
  rc=0; out_q3a="$(run_u op-q3a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q3anew" \
    STUB_STOP_FAIL_ONCE_KEEP_RUNNING=1 2>&1)" || rc=$?
  [ "$rc" -ne 0 ] || fail "Q3a: failed stop should exit non-zero"
  went_back "Q3a re-stop before start" "$out_q3a" "ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4"
  q3_stops="$(grep -n '^compose stop -t 60 desktop-cell-1 desktop-cell-2$' "$stub/u/log" | cut -d: -f1)"
  q3_stop2="$(sed -n '2p' <<<"$q3_stops")"
  q3_up="$(grep -n '^compose up --pull never -d --no-recreate' "$stub/u/log" | head -n1 | cut -d: -f1 || true)"
  if [ -z "$q3_stop2" ] || [ -z "$q3_up" ] || [ "$q3_stop2" -ge "$q3_up" ]; then
    fail "Q3a: go_back did not re-stop both cells before starting them! log=$(cat "$stub/u/log")"
  fi
  : > "$stub/u/log"
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env"
  rc=0; out_q3b="$(run_u op-q3b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q3bnew" \
    STUB_STOP_FAIL_ONCE_KEEP_RUNNING=1 STUB_CONFIRM_STOP_FAILS=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up --pull never -d --no-recreate' "$stub/u/log" \
     || ! grep -qi 'unknown' <<<"$out_q3b" || [ ! -f "$stub/u/state/move-desktop.env" ] \
     || [ "$(cat "$stub/u/status.desktop-cell-1")" != "offline" ] || [ "$(cat "$stub/u/status.desktop-cell-2")" != "offline" ]; then
    fail "Q3b: unconfirmed stop in go_back did not stay unknown/closed with move file kept! rc=$rc out=$out_q3b log=$(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # Q4: Finished move A->B records prior image IDs in done file and refuses upgrading back to A
  #     (or an alias of A), also after B->C (refusing both A and B); A->A and B->B stay allowed.
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-q4a\n' > "$stub/u/.env"
  out_q4aa="$(run_u op-q4-aa upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q4a" 2>&1)" || fail "Q4: A->A failed: $out_q4aa"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-q4a$' <<<"$out_q4aa" || fail "Q4: A->A missing POOL_MOVE_DONE"
  out_q4ab="$(run_u op-q4-ab upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q4b" 2>&1)" || fail "Q4: A->B failed: $out_q4ab"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-q4b$' <<<"$out_q4ab" || fail "Q4: A->B missing POOL_MOVE_DONE"
  : > "$stub/u/log"
  rc=0; out_q4ba="$(run_u op-q4-ba upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q4a" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_q4ba" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "Q4: upgrade back to A after finished A->B was not refused with nothing changed! rc=$rc out=$out_q4ba"
  fi
  : > "$stub/u/log"
  rc=0; out_q4alias="$(run_u op-q4-alias upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q4a-alias" \
    STUB_ALIAS_TAG="sha-q4a-alias" STUB_ALIAS_TARGET_ID="sha256:stub-sha-q4a" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_q4alias" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "Q4: alias of A after finished A->B was not refused! rc=$rc out=$out_q4alias"
  fi
  out_q4bc="$(run_u op-q4-bc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q4c" 2>&1)" || fail "Q4: B->C failed: $out_q4bc"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-q4c$' <<<"$out_q4bc" || fail "Q4: B->C missing POOL_MOVE_DONE"
  for prior_t in sha-q4a sha-q4b; do
    : > "$stub/u/log"
    rc=0; out_q4p="$(run_u "op-q4-ref-${prior_t}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:${prior_t}" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_q4p" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
      fail "Q4: prior image ${prior_t} after B->C was not refused! rc=$rc out=$out_q4p"
    fi
  done
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # Q5: No error/next-action message in upgrade-cell-pool.sh suggests reset_empty.
  if grep -E 'fail_(stop|preflight) ' "$upgrade" | grep -E "run ['\"]?reset_empty|or reset_empty"; then
    fail "Q5: upgrade-cell-pool.sh still suggests reset_empty in an error message"
  fi

  # Q8 (step capping): cap_secs caps step limits by time left while keeping GO_BACK_BUDGET reserved.
  grep -q '^cap_secs()' "$upgrade" || fail "Q8: upgrade-cell-pool.sh missing cap_secs()"
  q8_cap_out="$(bash -c '
    CMD_TIMEOUT=30 STOP_TIMEOUT=60 WAIT_TIMEOUT=240 DRAIN_WAIT=10 DUMP_TIMEOUT=300 PULL_TIMEOUT=900
    STOP_LIMIT=$((STOP_TIMEOUT + 60)) UP_LIMIT=$((WAIT_TIMEOUT + 60)) DUMP_LIMIT=$((DUMP_TIMEOUT + 30)) PULL_LIMIT="$PULL_TIMEOUT"
    eval "$(awk "/^KILL_GRACE=/,/^TOTAL_WORST_CASE_BUDGET=/ { print }" "$1")"
    eval "$(awk "/^cap_secs\(\)/,/^}/ { print }" "$1")"
    unset SECONDS # it stands still
    RUN_START_SECONDS=0 SECONDS=0 RUN_DEADLINE_SECONDS=$((GO_BACK_BUDGET + 25))
    CAN_GO_BACK=1 IN_GO_BACK=0
    c1="$(cap_secs 300 || echo 0)"
    IN_GO_BACK=1
    c2="$(cap_secs 300 || echo 0)"
    printf "%s %s\n" "$c1" "$c2"
  ' _ "$upgrade")"
  read -r q8_c1 q8_c2 <<<"$q8_cap_out"
  if [ "$q8_c1" != "15" ] || [ "$q8_c2" != "300" ]; then
    fail "Q8: cap_secs did not cap normal step (got $q8_c1, want 15) or release reserve in go_back (got $q8_c2, want 300)"
  fi

  # Q9: All DB clients set application_name and clear_elsa_sessions terminates those sessions on postgres too.
  grep -q 'PGAPPNAME' "$upgrade" || fail "Q9: upgrade-cell-pool.sh missing PGAPPNAME on DB clients"
  grep -q 'application_name' "$upgrade" || fail "Q9: clear_elsa_sessions does not terminate application_name sessions"
  : > "$stub/u/leftover_postgres_app_session"
  : > "$stub/u/log"
  out_q9="$(run_u op-q9-app upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q9new" 2>&1)" || fail "Q9: upgrade with leftover app session failed: $out_q9"
  grep -q '^db_terminate_app_name$' "$stub/u/log" || fail "Q9: clear_elsa_sessions did not query application_name"
  [ ! -f "$stub/u/leftover_postgres_app_session" ] || fail "Q9: leftover postgres application_name session was not terminated"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*

  # Q11 / R9: deploy-hetzner.yml bounds the shared-stores/DB/gateway up and remove-orphans up calls
  #           with --pull never, >= 600s timeout, and prints ps on timeout/failure.
  grep -qE 'timeout -k 10 (6[0-9]{2}|[7-9][0-9]{2}|[0-9]{4,}) docker compose -f docker-compose\.cells\.yml "\$\{PROFILES\[@\]\}" up --pull never -d --wait --wait-timeout 60' "$wf" \
    || fail "Q11/R9: deploy-hetzner.yml missing >=600s timeout + --pull never on shared-stores/DB/gateway up"
  grep -qE 'timeout -k 10 (6[0-9]{2}|[7-9][0-9]{2}|[0-9]{4,}) docker compose -f docker-compose\.cells\.yml "\$\{PROFILES\[@\]\}" up --pull never -d --remove-orphans --wait --wait-timeout 60 gateway' "$wf" \
    || fail "Q11/R9: deploy-hetzner.yml missing >=600s timeout + --pull never on remove-orphans gateway up"

  # R1 (Q4): Interrupted A->B (CELLS_STARTED=yes), fix-forward to C, finish -> B and alias of B must be refused!
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r1a0001\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; run_u op-r1-ab upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r1b0002" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "R1 setup: A->B should fail unhealthy"
  out_r1c="$(run_u op-r1-c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r1c0003" 2>&1)" || fail "R1: fix-forward to C failed: $out_r1c"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-r1c0003$' <<<"$out_r1c" || fail "R1: missing POOL_MOVE_DONE for C"
  : > "$stub/u/log"
  rc=0; out_r1b="$(run_u op-r1-back-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r1b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r1b" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "R1: upgrading back to interrupted B after fix-forward C was not refused! rc=$rc out=$out_r1b"
  fi
  : > "$stub/u/log"
  rc=0; out_r1ba="$(run_u op-r1-back-ba upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r1b-alias" \
    STUB_ALIAS_TAG="sha-r1b-alias" STUB_ALIAS_TARGET_ID="sha256:stub-sha-r1b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r1ba" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "R1: alias of interrupted B after fix-forward C was not refused! rc=$rc out=$out_r1ba"
  fi

  # R2 (Q4): Existing done file that cannot be read or validated (broken or timed out) refuses move
  #          BEFORE pull and BEFORE closing; valid old done file without PRIOR_IMAGE_IDS stays allowed.
  printf 'BROKEN_GARBAGE=!!!\n' > "$stub/u/state/done-desktop.env"
  : > "$stub/u/log"
  rc=0; out_r2b="$(run_u op-r2-broken upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r2d0004" PULL_TARGET=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "done_file_unreadable" <<<"$out_r2b" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
    fail "R2 (broken done file): was not refused before pull/close! rc=$rc out=$out_r2b log=$(cat "$stub/u/log")"
  fi
  # Valid done file whose validation times out
  cat > "$stub/u/state/done-desktop.env" <<'DONEOLD'
OP_ID=op-old-1
MOVE_ID=op-old-1
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r2a0001
OLD_IMAGE_ID=sha256:stub-sha-r2a0001
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r1c0003
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=reopening
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
DONEOLD
  : > "$stub/u/log"
  rc=0; out_r2t="$(run_u op-r2-timeout upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r2d0004" PULL_TARGET=1 \
    CMD_TIMEOUT=10 STUB_TIMEOUT_DONE_VALIDATE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "done_file_unreadable" <<<"$out_r2t" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
    fail "R2 (done file validation timeout): was not refused before pull/close! rc=$rc out=$out_r2t"
  fi
  # Valid old done file without PRIOR_IMAGE_IDS or NEW_IMAGE_ID:
  # M10: MUST refuse its own OLD_IMAGE_ID (and an alias of it) BEFORE succeeding on a new tag!
  : > "$stub/u/log"
  rc=0; out_r2oldref="$(run_u op-r2-oldref upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r2a0001" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r2oldref" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "R2/M10 (old done file refuses OLD_IMAGE_ID): was not refused! rc=$rc out=$out_r2oldref"
  fi
  : > "$stub/u/log"
  rc=0; out_r2oldal="$(run_u op-r2-oldal upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r2a-alias" \
    STUB_ALIAS_TAG="sha-r2a-alias" STUB_ALIAS_TARGET_ID="sha256:stub-sha-r2a0001" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r2oldal" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "R2/M10 (old done file refuses alias of OLD_IMAGE_ID): was not refused! rc=$rc out=$out_r2oldal"
  fi
  out_r2ok="$(run_u op-r2-oldok upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r2d0004" 2>&1)" || fail "R2 (valid old done file): failed: $out_r2ok"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-r2d0004$' <<<"$out_r2ok" || fail "R2: missing POOL_MOVE_DONE"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # R3: backup/move mutual exclusion, foreign pg_dump protection, bounded backup wait > move deadline,
  #     and clear_elsa_sessions sparing foreign pg_dump sessions.
  backup_script="deploy/hetzner/backup-stores.sh"
  [ -f "$backup_script" ] || fail "R3: missing $backup_script"
  grep -q 'deploy/hetzner/backup-stores\.sh' .github/workflows/backup.yml || fail "R3b: backup.yml does not run deploy/hetzner/backup-stores.sh"
  if [ -f "$backup_script" ]; then
    grep -q '/opt/tamma-brain/upgrade-state' "$backup_script" || fail "R3a: backup-stores.sh does not use /opt/tamma-brain/upgrade-state"
    grep -q 'deploy.lock' "$backup_script" || fail "R3a: backup-stores.sh does not take deploy.lock"
    grep -qE 'flock -w ' "$backup_script" || fail "R3b: backup-stores.sh missing bounded flock -w wait on deploy.lock"
    bk_wait_s="$(sed -nE 's/^lock_wait="\$\{BACKUP_LOCK_WAIT:-([0-9]+)\}"$/\1/p' "$backup_script" | head -n1)"
    bk_job_min="$(sed -nE 's/^    timeout-minutes: ([0-9]+)$/\1/p' .github/workflows/backup.yml | head -n1)"
    mv_dl_s="$(sed -nE 's/^RUN_DEADLINE_SECONDS="\$\{RUN_DEADLINE_SECONDS:-([0-9]+)\}"$/\1/p' "$upgrade" | head -n1)"
    if [ -z "$bk_wait_s" ] || [ -z "$mv_dl_s" ] || [ "$bk_wait_s" -le "$mv_dl_s" ]; then
      fail "R3b: backup lock wait (${bk_wait_s:-unset}s) must exceed move RUN_DEADLINE_SECONDS (${mv_dl_s:-unset}s)"
    fi
    if [ -z "$bk_job_min" ] || [ $((bk_job_min * 60)) -lt $((bk_wait_s + 2400)) ]; then
      fail "R3b: backup.yml timeout-minutes (${bk_job_min:-unset}m) must leave 40m after BACKUP_LOCK_WAIT (${bk_wait_s:-unset}s)"
    fi
  fi
  # R3a: Foreign pg_dump (no deploy.lock) refuses upgrade & restore BEFORE pull/close, and again right before close!
  : > "$stub/u/log"
  rc=0; out_r3f1="$(run_u op-r3-fupg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3new01" PULL_TARGET=1 STUB_FOREIGN_PG_DUMP=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "backup_in_progress" <<<"$out_r3f1" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
    fail "R3a (foreign pg_dump on upgrade): was not refused before pull/close! rc=$rc out=$out_r3f1"
  fi
  # Foreign pg_dump on restore (with existing move file): refused before pull/close!
  rc=0; run_u op-r3-frest-seed upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3new01" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  : > "$stub/u/log"
  rc=0; out_r3f2="$(run_u op-r3-frest restore RESTORE_MOVE_ID="op-r3-frest-seed" PULL_TARGET=1 STUB_FOREIGN_PG_DUMP=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "backup_in_progress" <<<"$out_r3f2" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
    fail "R3a (foreign pg_dump on restore): was not refused before pull/close! rc=$rc out=$out_r3f2"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # Late foreign pg_dump starting right before closing: refused before /offline!
  : > "$stub/u/log"
  rc=0; out_r3f3="$(run_u op-r3-flate upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3new01" STUB_FOREIGN_PG_DUMP_LATE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "backup_in_progress" <<<"$out_r3f3" || grep -q '/offline' "$stub/u/log"; then
    fail "R3a (late foreign pg_dump right before close): was not refused before closing! rc=$rc out=$out_r3f3"
  fi
  # R3b+d (shell tests with real flock and backup-stores.sh):
  #   Case 1: backup running (held deterministically at pg_dump) -> move refuses Deploy locked -> backup finishes readable.
  #   Case 2: move holds deploy.lock -> backup waits on flock -w (barrier) -> move releases -> backup runs & finishes.
  #   Case 3: lock stays held past BACKUP_LOCK_WAIT=1 -> backup fails loudly (exit non-zero, ::error::).
  if [ -f "$backup_script" ]; then
    bk_bin="$stub/u/bk-bin"
    mkdir -p "$bk_bin"
    REAL_FLOCK_PATH="$(command -v flock)"
    cat > "$bk_bin/flock" <<BKFL
#!/usr/bin/env bash
if "${REAL_FLOCK_PATH}" --version >/dev/null 2>&1; then
  if [ -n "\${BK_FLOCK_MARKER:-}" ]; then
    lock_fd="\${*: -1}"
    if "${REAL_FLOCK_PATH}" -n "\$lock_fd"; then
      "${REAL_FLOCK_PATH}" -u "\$lock_fd" || true
      echo "BUG: deploy.lock was NOT held when backup tried flock -n" >&2
      exit 99
    fi
    : > "\${BK_FLOCK_MARKER}"
  fi
  exec "${REAL_FLOCK_PATH}" "\$@"
fi
# macOS test shim fallback: support -w <secs> with real fcntl.flock, writing BK_FLOCK_MARKER
# ONLY after a non-blocking LOCK_EX|LOCK_NB attempt is refused (proving real contention).
exec python3 - "\$@" <<'PYFL'
import fcntl, os, subprocess, sys, time
args = sys.argv[1:]
nb = False; wait = None; un = False
while args and args[0].startswith("-"):
    o = args.pop(0)
    if o == "-n": nb = True
    elif o == "-u": un = True
    elif o == "-w": wait = float(args.pop(0))
t = args.pop(0)
fd = int(t) if t.isdigit() else os.open(t, os.O_RDWR | os.O_CREAT, 0o600)
if un:
    fcntl.flock(fd, fcntl.LOCK_UN); sys.exit(0)
marker = os.environ.get("BK_FLOCK_MARKER", "")
deadline = None if wait is None else time.monotonic() + wait
first = True
while True:
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | (fcntl.LOCK_NB if (nb or wait is not None) else 0))
        if first and marker:
            fcntl.flock(fd, fcntl.LOCK_UN)
            sys.stderr.write("BUG: deploy.lock was NOT held on first try\n")
            sys.exit(99)
        break
    except OSError:
        if first and marker:
            open(marker, "w").close()
        first = False
        if nb or (deadline is not None and time.monotonic() >= deadline):
            sys.exit(1)
        time.sleep(0.05)
if args:
    sys.exit(subprocess.call(args, pass_fds=()))
PYFL
BKFL
    cat > "$bk_bin/age" <<'BKAGE'
#!/usr/bin/env bash
cat
BKAGE
    cat > "$bk_bin/docker" <<'BKDK'
#!/usr/bin/env bash
case "${1:-}" in
  ps) echo "cid-bk"; exit 0 ;;
  exec)
    shift; shift
    case "${1:-}" in
      pg_dump)
        if [ -n "${BK_HOLD_STARTED:-}" ] && [ -n "${BK_HOLD_RELEASE:-}" ] && [ ! -f "${BK_HOLD_RELEASE}" ]; then
          : > "${BK_HOLD_STARTED}"
          w_end=$((SECONDS + 120))
          while [ ! -f "${BK_HOLD_RELEASE}" ] && [ "$SECONDS" -lt "$w_end" ]; do sleep 0.05 </dev/null 9>&-; done
        fi
        printf 'PGDMP-stub-backup-data\n'
        exit 0 ;;
      sh)
        shift; shift
        # redis-cli calls: LASTSAVE / BGSAVE / INFO persistence
        for a in "$@"; do
          case "$a" in
            LASTSAVE)
              if [ -f "${BK_REDIS_SAVED:-/nonexistent}" ]; then echo "200"; else echo "100"; fi
              exit 0 ;;
            BGSAVE)
              if [ -n "${BK_REDIS_SAVED:-}" ]; then : > "${BK_REDIS_SAVED}"; fi
              echo "Background saving started"; exit 0 ;;
            persistence)
              echo "rdb_last_bgsave_status:ok"; exit 0 ;;
          esac
        done
        exit 0 ;;
      cat)
        printf 'REDIS0011stub\n'; exit 0 ;;
    esac
    ;;
esac
exit 0
BKDK
    chmod +x "$bk_bin/flock" "$bk_bin/age" "$bk_bin/docker"
    # Case 1: backup running -> upgrade refuses with Deploy locked -> backup finishes
    rm -f "$stub/u/bk1.started" "$stub/u/bk1.release" "$stub/u/bk1.rds" "$stub/u/bk1.out"
    env PATH="$bk_bin:$PATH" AGE_RECIPIENT="age1stub" TAMMA_STATE_DIR="$stub/u/state" BACKUP_LOCK_WAIT=10 \
      BK_HOLD_STARTED="$stub/u/bk1.started" BK_HOLD_RELEASE="$stub/u/bk1.release" BK_REDIS_SAVED="$stub/u/bk1.rds" \
      bash "$backup_script" > "$stub/u/bk1.out" 2>&1 &
    bk1_pid=$!
    for _ in $(seq 1 1200); do [ -f "$stub/u/bk1.started" ] && break; sleep 0.05; done
    [ -f "$stub/u/bk1.started" ] || fail "R3d-1: backup-stores.sh never reached pg_dump barrier"
    : > "$stub/u/log"
    rc=0; out_bk1_mv="$(run_u op-r3-bk1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3new01" PULL_TARGET=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q '^::error title=Deploy locked::' <<<"$out_bk1_mv" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
      : > "$stub/u/bk1.release"; wait "$bk1_pid" 2>/dev/null || true
      fail "R3d-1: move was not refused with Deploy locked while backup ran! rc=$rc out=$out_bk1_mv"
    fi
    : > "$stub/u/bk1.release"
    wait "$bk1_pid" || fail "R3d-1: backup-stores.sh failed after release: $(cat "$stub/u/bk1.out")"
    bk1_dir="$(sed -n 's/^DIR //p' "$stub/u/bk1.out")"
    if [ -z "$bk1_dir" ] || [ ! -f "$bk1_dir/elsa-desktop.pgdump.gz.age" ] || [ ! -f "$bk1_dir/elsa-saas.pgdump.gz.age" ] || [ ! -f "$bk1_dir/redis.rdb.gz.age" ]; then
      fail "R3d-1: backup manifest/files missing: $(cat "$stub/u/bk1.out")"
    fi
    if [ -n "$bk1_dir" ]; then rm -rf -- "$bk1_dir"; fi
    # Case 2: move holds deploy.lock -> backup waits on flock -w -> release -> backup runs & finishes
    rm -f "$stub/u/bk2.flock" "$stub/u/bk2.rds" "$stub/u/bk2.out" "$stub/u/bk2.hold" "$stub/u/bk2.rel"
    (
      exec 9>"$stub/u/state/deploy.lock"
      flock -n 9
      : > "$stub/u/bk2.hold"
      w_end=$((SECONDS + 120))
      while [ ! -f "$stub/u/bk2.rel" ] && [ "$SECONDS" -lt "$w_end" ]; do sleep 0.05 9>&-; done
    ) &
    bk2_holder=$!
    for _ in $(seq 1 1200); do [ -f "$stub/u/bk2.hold" ] && break; sleep 0.05; done
    env PATH="$bk_bin:$PATH" AGE_RECIPIENT="age1stub" TAMMA_STATE_DIR="$stub/u/state" BACKUP_LOCK_WAIT=30 \
      BK_FLOCK_MARKER="$stub/u/bk2.flock" BK_REDIS_SAVED="$stub/u/bk2.rds" \
      bash "$backup_script" > "$stub/u/bk2.out" 2>&1 &
    bk2_pid=$!
    for _ in $(seq 1 1200); do [ -f "$stub/u/bk2.flock" ] && break; sleep 0.05; done
    [ -f "$stub/u/bk2.flock" ] || fail "R3d-2: backup-stores.sh never entered flock -w"
    if ! kill -0 "$bk2_pid" 2>/dev/null || [ -s "$stub/u/bk2.out" ]; then
      : > "$stub/u/bk2.rel"; wait "$bk2_holder" "$bk2_pid" 2>/dev/null || true
      fail "R3d-2: backup did not wait while deploy.lock was held! out=$(cat "$stub/u/bk2.out")"
    fi
    : > "$stub/u/bk2.rel"
    wait "$bk2_holder" 2>/dev/null || true
    wait "$bk2_pid" || fail "R3d-2: backup-stores.sh failed after lock released: $(cat "$stub/u/bk2.out")"
    bk2_dir="$(sed -n 's/^DIR //p' "$stub/u/bk2.out")"
    if [ -z "$bk2_dir" ] || [ ! -f "$bk2_dir/elsa-desktop.pgdump.gz.age" ] || [ ! -f "$bk2_dir/elsa-saas.pgdump.gz.age" ]; then
      fail "R3d-2: backup files missing after waiting: $(cat "$stub/u/bk2.out")"
    fi
    if [ -n "$bk2_dir" ]; then rm -rf -- "$bk2_dir"; fi
    # Case 3: lock stays held past BACKUP_LOCK_WAIT=1 -> backup fails loudly with ::error::
    (
      exec 9>"$stub/u/state/deploy.lock"
      flock -n 9
      rc=0
      bk3_out="$(env PATH="$bk_bin:$PATH" AGE_RECIPIENT="age1stub" TAMMA_STATE_DIR="$stub/u/state" BACKUP_LOCK_WAIT=1 bash "$backup_script" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q '^::error::' <<<"$bk3_out"; then
        echo "FAIL_BK3:$rc:$bk3_out" > "$stub/u/bk3.err"
      fi
    )
    [ ! -f "$stub/u/bk3.err" ] || fail "R3b (timeout): $(cat "$stub/u/bk3.err")"
  fi
  # R3c / M3 / Q2 / Q3: positive-identity session SQL evaluation with exact cell DB-network
  #                     address match AND single-SQL conditional termination (if ANY foreign
  #                     session exists, NOTHING is terminated — not even cell sessions!).
  : > "$stub/u/leftover_postgres_app_session"
  : > "$stub/u/log"
  out_r3="$(run_u op-r3-pred upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3new01" 2>&1)" || fail "R3c/M3: upgrade failed: $out_r3"
  grep -q '^db_terminate_scoped_pred$' "$stub/u/log" || fail "R3c/M3: clear_elsa_sessions missing atomic positive-identity predicate"
  grep -q '^db_clear_cell_addrs 172\.18\.0\.5,172\.18\.0\.6$' "$stub/u/log" \
    || fail "Q2: clear_elsa_sessions did not pass ONLY DB-network cell IPs (ignoring cells/store networks)! log=$(grep '^db_' "$stub/u/log")"
  python3 - "$upgrade" <<'PY' || fail "R3c/Q2/Q3: SQL predicate & atomic termination evaluation failed"
import ipaddress, re, sqlite3, sys
src = open(sys.argv[1]).read()

def extract_sql_blocks(fn_name, want_count):
    m = re.search(rf"^{fn_name}\(\)\s*\{{(.*?)^\}}", src, re.S | re.M)
    assert m, f"{fn_name} not found"
    raw_blocks = re.findall(r"<<'SQL'\n(.*?)\nSQL", m.group(1), re.S)
    assert len(raw_blocks) == want_count, f"{fn_name}: expected {want_count} SQL blocks, extracted {len(raw_blocks)}"
    stmts = []
    for i, blk in enumerate(raw_blocks):
        blk = blk.strip()
        assert blk.endswith(";"), f"{fn_name} SQL block {i} missing trailing semicolon"
        semi_pos = blk.rfind(";")
        stmt = blk[:semi_pos].strip()
        assert stmt, f"{fn_name} SQL block {i} empty"
        assert stmt.count("'") % 2 == 0, f"{fn_name} SQL block {i} has unbalanced quotes (truncated!)"
        stmts.append(stmt)
    return stmts

def pg_to_sqlite(stmt, cell_addrs):
    s = re.sub(
        r"client_addr\s*=\s*ANY\(string_to_array\(:'cell_addrs',\s*','\)::inet\[\]\)",
        "in_inet_list(client_addr, :'cell_addrs')",
        stmt,
    )
    s = s.replace(":'app'", "'tamma-pool-move-desktop'").replace(":'cell_addrs'", f"'{cell_addrs}'")
    s = s.replace("pg_backend_pid()", "99")
    s = re.sub(r"client_addr\s*<<=\s*inet\s*'([^']+)'", r"in_cidr(client_addr, '\1')", s)
    return s

def make_db(rows):
    terminated = []
    con = sqlite3.connect(":memory:")
    def in_cidr(addr, cidr):
        if addr is None:
            return 0
        try:
            return 1 if ipaddress.ip_address(addr) in ipaddress.ip_network(cidr) else 0
        except ValueError:
            return 0
    def in_inet_list(addr, csv):
        if addr is None or not csv:
            return 0
        try:
            got = ipaddress.ip_address(addr)
        except ValueError:
            return 0
        return 1 if any(got == ipaddress.ip_address(x) for x in csv.split(",") if x) else 0
    def pg_terminate_backend(pid):
        terminated.append(pid)
        return 1
    con.create_function("in_cidr", 2, in_cidr)
    con.create_function("in_inet_list", 2, in_inet_list)
    con.create_function("pg_terminate_backend", 1, pg_terminate_backend)
    con.execute("CREATE TABLE pg_stat_activity (backend_type TEXT, datname TEXT, client_addr TEXT, application_name TEXT, pid INT)")
    con.executemany("INSERT INTO pg_stat_activity VALUES (?, ?, ?, ?, ?)", rows)
    return con, terminated

known_rows = [
    # Positively known cell TCP connections matching recorded DB-network IPs:
    # ANY application_name at a cell's DB-network IP counts as a cell (no name allowlist!).
    ("client backend", "elsa", "172.18.0.5", "", 10),
    ("client backend", "elsa", "172.18.0.5", "tamma-locks", 11),
    ("client backend", "elsa", "172.18.0.5", "x-locks", 12),
    ("client backend", "elsa", "172.18.0.6", "tamma-api;tenant=1", 13),
    ("client backend", "elsa", "172.18.0.6", "anything", 14),
    # Positively known move own local Unix socket sessions
    ("client backend", "elsa", None, "tamma-pool-move-desktop", 15),
    ("client backend", "postgres", None, "tamma-pool-move-desktop", 16),
    # Harmless other DBs, PG internal workers, and self
    ("client backend", "postgres", None, "psql", 30),
    ("client backend", "otherdb", None, "tamma-pool-move-desktop", 31),
    ("autovacuum worker", "elsa", None, "", 32),
    ("background writer", None, None, "", 33),
    ("client backend", "elsa", None, "tamma-pool-move-desktop", 99),
]
foreign_cases = [
    # Same names at ANOTHER address (not a cell IP!) MUST ALL count as foreign!
    ("other_tcp_empty", ("client backend", "elsa", "172.18.0.99", "", 20)),
    ("other_tcp_tamma_locks", ("client backend", "elsa", "172.18.0.99", "tamma-locks", 21)),
    ("other_tcp_x_locks", ("client backend", "elsa", "172.18.0.99", "x-locks", 22)),
    ("other_tcp_tamma_api", ("client backend", "elsa", "172.18.0.99", "tamma-api;tenant=1", 23)),
    ("other_tcp_anything", ("client backend", "elsa", "172.18.0.99", "anything", 24)),
    # Local pg_dump (default & custom PGAPPNAME), other local clients, loopback, local Unix socket empty app
    ("pg_dump_default", ("client backend", "elsa", None, "pg_dump", 25)),
    ("pg_dump_custom_local", ("client backend", "elsa", None, "nightly-custom-backup", 26)),
    ("psql_local", ("client backend", "elsa", None, "psql", 27)),
    ("dbeaver_local", ("client backend", "elsa", None, "dbeaver", 28)),
    ("loopback_empty", ("client backend", "elsa", "127.0.0.1", "", 29)),
    ("socket_empty", ("client backend", "elsa", None, "", 34)),
]

f_stmts = extract_sql_blocks("has_foreign_db_session", 1)
c_stmts = extract_sql_blocks("clear_elsa_sessions", 2)
l_stmts = extract_sql_blocks("log_foreign_db_sessions", 1)
cell_addrs = "172.18.0.5,172.18.0.6"

# R1: no cell application_name allowlist remains in any SQL statement.
for blk in f_stmts + c_stmts + l_stmts:
    for banned in ("tamma-api;", "tamma-tenant;", "tamma-locks"):
        assert banned not in blk, f"R1: cell application_name '{banned}' must not remain in SQL"

# 1. With ONLY known rows + harmless rows: foreign_count == 0 and ONLY [10..16] terminated.
con, term = make_db(known_rows)
assert con.execute(pg_to_sqlite(f_stmts[0], cell_addrs)).fetchone()[0] == 0
f_cnt, t_cnt = con.execute(pg_to_sqlite(c_stmts[0], cell_addrs)).fetchone()
assert (f_cnt, t_cnt) == (0, 7), f"expected (0, 7), got {(f_cnt, t_cnt)}"
assert sorted(term) == [10, 11, 12, 13, 14, 15, 16], f"wrong terminated pids: {term}"

# 2. With ANY single foreign session alongside known cell sessions:
#    has_foreign_db_session == 1 AND clear_elsa_sessions terminates NOTHING (not even [10..16]!).
for label, frow in foreign_cases:
    con, term = make_db(known_rows + [frow])
    assert con.execute(pg_to_sqlite(f_stmts[0], cell_addrs)).fetchone()[0] == 1, f"{label}: foreign not flagged"
    f_cnt, t_cnt = con.execute(pg_to_sqlite(c_stmts[0], cell_addrs)).fetchone()
    assert f_cnt == 1 and t_cnt == 0 and term == [], f"{label}: terminated {term} despite foreign session! ({f_cnt}, {t_cnt})"

# 3. With empty cell_addrs (unknown cell addresses):
#    - If TCP cell sessions remain -> foreign_count == 5, ZERO sessions terminated!
#    - If only own move Unix socket sessions remain -> foreign_count == 0, ONLY [15, 16] terminated!
con, term = make_db(known_rows)
assert con.execute(pg_to_sqlite(f_stmts[0], "")).fetchone()[0] == 5
f_cnt, t_cnt = con.execute(pg_to_sqlite(c_stmts[0], "")).fetchone()
assert f_cnt == 5 and t_cnt == 0 and term == [], f"empty cell_addrs terminated {term}!"
only_move = [r for r in known_rows if r[4] not in (10, 11, 12, 13, 14)]
con, term = make_db(only_move)
f_cnt, t_cnt = con.execute(pg_to_sqlite(c_stmts[0], "")).fetchone()
assert f_cnt == 0 and sorted(term) == [15, 16], f"empty cell_addrs with only move sessions got {(f_cnt, term)}"
PY
  rm -f "$stub/u/leftover_postgres_app_session" "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # R4 / M10: rehearse.sh load barrier matches ONLY writing pg_restore (-d elsa), never archive checks (-f /dev/null),
  #           PROVES the barrier actually paused before invoking REAL_DOCKER, and preserves stdin + exit code.
  grep -qF '*" exec "*" pg_restore "*" -d elsa "*' "$rehearse" \
    || fail "R4: rehearse.sh load barrier does not restrict to '-d elsa'"
  python3 - "$rehearse" "$stub/u" <<'PY' || fail "R4/M10: barrier shim behavior test failed"
import os, re, subprocess, sys, time
src = open(sys.argv[1]).read()
m = re.search(r'cat > "\$\{BARRIER_BIN\}/docker" <<WRAP\n(.*?)\nWRAP', src, re.S)
assert m, "barrier shim block not found"
body = m.group(1)
td = sys.argv[2]
real_called = os.path.join(td, "r4.real_called")
fake_real = os.path.join(td, "fake_real_docker")
with open(fake_real, "w") as f:
    f.write(f"#!/usr/bin/env bash\n: > '{real_called}'\ncat\nexit 42\n")
os.chmod(fake_real, 0o755)
shim = os.path.join(td, "test_barrier_docker")
rendered = body.replace("${REAL_DOCKER}", fake_real).replace("\\$", "$")
with open(shim, "w") as f:
    f.write(rendered)
os.chmod(shim, 0o755)
started = os.path.join(td, "r4.started")
release = os.path.join(td, "r4.release")
for p in (started, release, real_called):
    if os.path.exists(p): os.unlink(p)
env = os.environ.copy()
env.update({"REHEARSAL_HOLD_KIND": "load", "REHEARSAL_HOLD_STARTED": started, "REHEARSAL_HOLD_RELEASE": release})
# 1. verify_backup (-f /dev/null) MUST NOT pause or create started marker
r1 = subprocess.run([shim, "exec", "-i", "cid", "timeout", "-k", "10", "300", "pg_restore", "-f", "/dev/null"],
                    input=b"verify-payload", capture_output=True, env=env, timeout=5)
assert r1.returncode == 42 and r1.stdout == b"verify-payload", f"verify_backup mismatch: {r1}"
assert not os.path.exists(started), "verify_backup wrongly triggered load barrier"
assert os.path.exists(real_called), "verify_backup did not invoke real docker"
os.unlink(real_called)
# 2. writing load (-d elsa) MUST actually pause BEFORE invoking real docker until release,
#    then invoke real docker and preserve stdin + exit code
p = subprocess.Popen([shim, "exec", "-i", "cid", "sh", "-c", "exec pg_restore -U elsa -d elsa --no-owner"],
                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
for _ in range(50):
    if os.path.exists(started): break
    time.sleep(0.05)
assert os.path.exists(started), "writing load did not trigger load barrier"
# Wait 0.3s while release is absent to prove the barrier actually holds before calling real docker
time.sleep(0.3)
assert p.poll() is None, "writing load exited before barrier release"
assert not os.path.exists(real_called), "real docker ran before barrier was released"
open(release, "w").close()
out, err = p.communicate(input=b"backup-stream-bytes", timeout=5)
assert os.path.exists(real_called), "real docker never ran after barrier release"
assert p.returncode == 42, f"exit code not preserved: {p.returncode}"
assert out == b"backup-stream-bytes", f"stdin not preserved: {out!r}"
PY

  # R6: Refuse 0, negative, or non-numeric limits at start; run_bounded passes reduced limit (never 0).
  for bad_lim in "CMD_TIMEOUT=0" "STOP_LIMIT=-5" "DUMP_TIMEOUT=0" "RUN_DEADLINE_SECONDS=abc"; do
    rc=0; out_r6b="$(run_u op-r6-badlim upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r6new01" "$bad_lim" 2>&1)" || rc=$?
    if [ "$rc" -ne 2 ]; then
      fail "R6: invalid limit ${bad_lim} was not refused with exit 2 (rc=$rc out=$out_r6b)"
    fi
  done
  r6_live="$(bash -c '
    CMD_TIMEOUT=30 STOP_TIMEOUT=60 WAIT_TIMEOUT=240 DRAIN_WAIT=10 DUMP_TIMEOUT=300 PULL_TIMEOUT=900
    STOP_LIMIT=$((STOP_TIMEOUT + 60)) UP_LIMIT=$((WAIT_TIMEOUT + 60)) DUMP_LIMIT=$((DUMP_TIMEOUT + 30)) PULL_LIMIT="$PULL_TIMEOUT"
    eval "$(awk "/^KILL_GRACE=/,/^run_bounded\(\)/ { if (!/^run_bounded/) print }" "$1")"
    eval "$(awk "/^run_bounded\(\)/,/^}/ { print }" "$1")"
    timeout() { echo "TIMEOUT_ARGS:$*"; return 0; }
    unset SECONDS # it stands still
    LOCK_TAKEN=1 IN_FINAL_REPORT=0 CAN_GO_BACK=1 IN_GO_BACK=0 RUN_START_SECONDS=0 SECONDS=0
    RUN_DEADLINE_SECONDS=$((GO_BACK_BUDGET + 17))
    a1="$(run_bounded 300 echo hi)"
    RUN_DEADLINE_SECONDS=$((GO_BACK_BUDGET + 5))
    rc2=0; a2="$(run_bounded 300 echo hi)" || rc2=$?
    printf "%s|%s|%s\n" "$a1" "$rc2" "$a2"
  ' _ "$upgrade")"
  if [[ "$r6_live" != "TIMEOUT_ARGS:-k 10 7 echo hi|124|" ]]; then
    fail "R6: run_bounded cap failed (got '${r6_live}', want 'TIMEOUT_ARGS:-k 10 7 echo hi|124|')"
  fi

  # R7: detect_cells_state distinguishes paused/restarting, treats unknown image ID as unknown (not mixed),
  #     and report_final_state re-reads MOVE_FILE from disk.
  : > "$stub/u/log"
  rc=0; out_r7p="$(run_u op-r7-paused upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r7new01" \
    STUB_UNHEALTHY=1 STUB_CUSTOM_CELL_STATE="paused true" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q 'cells=paused ' <<<"$out_r7p"; then
    fail "R7 (paused): expected cells=paused, got: $out_r7p"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; out_r7r="$(run_u op-r7-restarting upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r7new01" \
    STUB_UNHEALTHY=1 STUB_CUSTOM_CELL_STATE="restarting true" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q 'cells=restarting ' <<<"$out_r7r"; then
    fail "R7 (restarting): expected cells=restarting, got: $out_r7r"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; out_r7u="$(run_u op-r7-unkimg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r7new01" \
    STUB_UNHEALTHY=1 STUB_WRONG_IMAGE_CELL=desktop-cell-1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q 'cells=unknown ' <<<"$out_r7u" || grep -q 'mixed' <<<"$out_r7u"; then
    fail "R7 (unknown image): expected cells=unknown (not mixed), got: $out_r7u"
  fi
  # R7 disk re-read: stale in-memory PHASE/CELLS_STARTED must be overridden by MOVE_FILE read from disk.
  cat > "$stub/u/state/move-desktop.env" <<'DISKMV'
OP_ID=op-r7-disk
MOVE_ID=op-r7-disk
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:stub-image-id
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r7new01
NEW_IMAGE_ID=sha256:stub-sha-r7new01
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=reopening
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
DISKMV
  r7_disk_out="$(PATH="$stub/u/bin:$PATH" bash -c '
    CMD_TIMEOUT=30 KILL_GRACE=10 LOCK_TAKEN=0 IN_FINAL_REPORT=0 CAN_GO_BACK=0 IN_GO_BACK=0
    RUN_START_SECONDS=0 RUN_DEADLINE_SECONDS=9999 GO_BACK_BUDGET=100 STATE_REPORTED=0 WENT_BACK_OK=0 GO_BACK_FAILED=0
    POOL=desktop POOL_STATE=closed DETAIL_LOG=/dev/null
    is_prod_path() { return 1; }
    eval "$(awk "/^cap_secs\(\)/,/^}/ { print }" "$1")"
    eval "$(awk "/^run_bounded\(\)/,/^}/ { print }" "$1")"
    eval "$(awk "/^load_state_file\(\)/,/^add_prior_id\(\)/ { if (!/^add_prior_id/) print }" "$1")"
    eval "$(awk "/^report_final_state\(\)/,/^}/ { print }" "$1")"
    detect_pool_state() { echo "closed"; }
    detect_cells_state() { echo "stopped"; }
    MOVE_FILE="$2" PHASE="stale_mem_phase" CELLS_STARTED="no" DB_TOUCHED=0
    report_final_state "test"
  ' _ "$upgrade" "$stub/u/state/move-desktop.env" 2>&1)"
  if ! grep -q 'move_file=present(phase=reopening,cells_started=yes)' <<<"$r7_disk_out"; then
    fail "R7 (disk re-read): report_final_state did not re-read MOVE_FILE from disk! got: $r7_disk_out"
  fi
  # Also verify empty PHASE on disk does not shift CELLS_STARTED (non-whitespace delimiter).
  sed -i.bak 's/^PHASE=.*/PHASE='\'''\''/' "$stub/u/state/move-desktop.env" && rm -f "$stub/u/state/move-desktop.env.bak"
  r7_disk_empty="$(PATH="$stub/u/bin:$PATH" bash -c '
    CMD_TIMEOUT=30 KILL_GRACE=10 LOCK_TAKEN=0 IN_FINAL_REPORT=0 CAN_GO_BACK=0 IN_GO_BACK=0
    RUN_START_SECONDS=0 RUN_DEADLINE_SECONDS=9999 GO_BACK_BUDGET=100 STATE_REPORTED=0 WENT_BACK_OK=0 GO_BACK_FAILED=0
    POOL=desktop POOL_STATE=closed DETAIL_LOG=/dev/null
    is_prod_path() { return 1; }
    eval "$(awk "/^cap_secs\(\)/,/^}/ { print }" "$1")"
    eval "$(awk "/^run_bounded\(\)/,/^}/ { print }" "$1")"
    eval "$(awk "/^load_state_file\(\)/,/^add_prior_id\(\)/ { if (!/^add_prior_id/) print }" "$1")"
    eval "$(awk "/^report_final_state\(\)/,/^}/ { print }" "$1")"
    detect_pool_state() { echo "closed"; }
    detect_cells_state() { echo "stopped"; }
    MOVE_FILE="$2" PHASE="stale_mem_phase" CELLS_STARTED="no" DB_TOUCHED=0
    report_final_state "test"
  ' _ "$upgrade" "$stub/u/state/move-desktop.env" 2>&1)"
  if ! grep -q 'move_file=present(phase=none,cells_started=yes)' <<<"$r7_disk_empty"; then
    fail "R7 (disk re-read empty PHASE): fields shifted! got: $r7_disk_empty"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # R8: confirm_pool_stopped checks EVERY returned container ID and rejects empty/unrecognized inspect output.
  : > "$stub/u/log"
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env"
  rc=0; out_r8a="$(run_u op-r8-multi upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r8new01" \
    STUB_STOP_FAIL_ONCE_KEEP_RUNNING=1 STUB_SECOND_CID_RUNNING=desktop-cell-1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up --pull never -d --no-recreate' "$stub/u/log" || ! grep -q 'cells=unknown ' <<<"$out_r8a"; then
    fail "R8 (2nd container running): confirm_pool_stopped missed 2nd container ID! rc=$rc out=$out_r8a"
  fi
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out_r8b="$(run_u op-r8-empty upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r8new01" \
    STUB_STOP_FAIL_ONCE_KEEP_RUNNING=1 STUB_CONFIRM_STOP_FAILS=1 STUB_CONFIRM_STOP_OUTPUT="" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up --pull never -d --no-recreate' "$stub/u/log" || ! grep -q 'cells=unknown ' <<<"$out_r8b"; then
    fail "R8 (empty inspect output): confirm_pool_stopped accepted empty inspect! rc=$rc out=$out_r8b"
  fi
  rm -f "$stub/u/stop_attempted" "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # M1: No `head -n1` on any container query in upgrade-cell-pool.sh; normal successful stop path
  #     with 1st container stopped and 2nd container running MUST refuse (still_running) with NO
  #     backup, NO load, and NO start; also checks 2nd container unclean exit and 2nd container image.
  if grep -E 'ps -a?q.*head -n1|head -n1 <<<"\$cid_out"' "$upgrade"; then
    fail "M1: upgrade-cell-pool.sh still uses head -n1 on container IDs"
  fi
  : > "$stub/u/log"
  rc=0; out_m1a="$(run_u op-m1-normstop upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m1new01" \
    STUB_SECOND_CID_RUNNING=desktop-cell-1 STUB_SECOND_CID_LATE=1 2>&1)" || rc=$?
  # Note: trial dump runs BEFORE closing while pool is open; check that NO real backup/load/start ran after compose stop!
  m1_after_stop="$(awk '/^compose stop /{f=1;next} f{print}' "$stub/u/log")"
  if [ "$rc" -eq 0 ] || ! grep -q "still_running" <<<"$out_m1a" \
     || grep -qE '^db_dump$|^db_restore$|^compose up ' <<<"$m1_after_stop"; then
    fail "M1 (normal stop 2nd container running): did not block backup/load/start! rc=$rc out=$out_m1a after_stop=$m1_after_stop"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # M1b: 2nd container unclean exit on normal stop path -> unclean_stop!
  : > "$stub/u/log"
  rc=0; out_m1b="$(run_u op-m1-unclean upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m1new02" \
    STUB_SECOND_CID_UNCLEAN=desktop-cell-1 STUB_SECOND_CID_LATE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "unclean_stop" <<<"$out_m1b"; then
    fail "M1 (2nd container unclean exit): missed 2nd container ID! rc=$rc out=$out_m1b"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # M1c: 2nd container with wrong image in go_back -> starts NOTHING, stays closed!
  : > "$stub/u/log"
  rc=0; out_m1c="$(run_u op-m1-img upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m1new03" \
    STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_SECOND_CID_WRONG_IMG=desktop-cell-1 STUB_SECOND_CID_LATE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q '^compose up ' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out_m1c"; then
    fail "M1 (2nd container wrong image in go_back): did not refuse starting old cells! rc=$rc out=$out_m1c"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # M2: A->B starts B and fails -> upgrade to C finishes on B's database -> B and an alias of B MUST BOTH be refused!
  #     An aborted restore goes on only as a restore, and once COMPLETED it clears STARTED_IMAGE_IDS, so a clean
  #     A->B succeeds afterwards.
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-m2a0001\n' > "$stub/u/.env"
  rc=0; run_u op-m2-ab upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2b0002" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "M2 setup: A->B should fail unhealthy"
  # Now upgrade to C finishes on B's database!
  out_m2c="$(run_u op-m2-c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2c0003" 2>&1)" || fail "M2: upgrade C after B failed: $out_m2c"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-m2c0003$' <<<"$out_m2c" || fail "M2: missing POOL_MOVE_DONE for C"
  # Both B and alias of B MUST be refused!
  : > "$stub/u/log"
  rc=0; out_m2b="$(run_u op-m2-back-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_m2b" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "M2: interrupted B was forgotten after upgrade C! rc=$rc out=$out_m2b"
  fi
  : > "$stub/u/log"
  rc=0; out_m2ba="$(run_u op-m2-back-ba upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2b-alias" \
    STUB_ALIAS_TAG="sha-m2b-alias" STUB_ALIAS_TARGET_ID="sha256:stub-sha-m2b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_m2ba" || grep -qE '/offline|^compose stop ' "$stub/u/log"; then
    fail "M2: alias of interrupted B was forgotten after upgrade C! rc=$rc out=$out_m2ba"
  fi
  # Completed restore clears STARTED_IMAGE_IDS so retrying the same target after a real restore still works.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-m2a0001\n' > "$stub/u/.env"
  rc=0; run_u op-m2-r1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2b0002" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  # Start restore and abort BEFORE load (unclean stop after write_move_file has written NEW_IMAGE=A, before DB_STATE=restore).
  rc=0; run_u op-m2-rest-abort restore RESTORE_MOVE_ID="op-m2-r1" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "M2 setup: aborted restore should exit non-zero"
  grep -q '^MOVE_ACTION=restore$' "$stub/u/state/move-desktop.env" || fail "M2 setup: restore did not write MOVE_ACTION=restore"
  grep -q '^NEW_IMAGE_ID=sha256:stub-sha-m2a0001$' "$stub/u/state/move-desktop.env" || fail "M2 setup: restore did not write A into NEW_IMAGE_ID"
  rc=0; out_m2c="$(run_u op-m2-c2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2c0003" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out_m2c"; then fail "M2: upgrade C was let through after an aborted restore: $out_m2c"; fi
  out_m2rf="$(run_u op-m2-rfin restore RESTORE_MOVE_ID="op-m2-r1" 2>&1)" || fail "M2: completed restore failed: $out_m2rf"
  out_m2b2="$(run_u op-m2-b2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m2b0002" 2>&1)" || fail "M2: clean A->B after completed restore failed: $out_m2b2"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-m2b0002$' <<<"$out_m2b2" || fail "M2: missing POOL_MOVE_DONE after completed restore"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # M3: Failed DB lookup refuses closed (never fail-open), AND retry with CELLS_STARTED=no while
  #     a backup/foreign session runs (or lookup fails) refuses BEFORE arming go_back (no cell restart / reopen!).
  for fail_env in "STUB_DB_PS_FAILS=1" "STUB_DB_PS_EMPTY=1" "STUB_FOREIGN_DB_LOOKUP_FAILS=1"; do
    : > "$stub/u/log"
    rc=0; out_m3l="$(run_u op-m3-lookup upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m3new01" PULL_TARGET=1 "$fail_env" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "backup_check_failed" <<<"$out_m3l" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
      fail "M3 (${fail_env}): failed DB lookup did not fail closed before pull/close! rc=$rc out=$out_m3l"
    fi
  done
  # Retry with CELLS_STARTED=no (both cells stopped, pool closed) while foreign backup runs: MUST NOT run go_back!
  rm -f "$stub/u/m3.marker" "$stub/u/state/move-desktop.env"
  ( run_u op-m3-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m3new02" \
      TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/u/m3.marker" >/dev/null 2>&1 ) &
  m3_job=$!
  kill_move upgrade "$stub/u/m3.marker" "$m3_job"
  for m3_retry_env in "STUB_FOREIGN_PG_DUMP=1:backup_in_progress" "STUB_FOREIGN_DB_LOOKUP_FAILS=1:backup_check_failed"; do
    m3_ev="${m3_retry_env%%:*}" m3_code="${m3_retry_env#*:}"
    : > "$stub/u/log"
    rc=0; out_m3bk="$(STUB_RUN_ATTEMPT=2 run_u op-m3-kill upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m3new02" \
      "$m3_ev" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "$m3_code" <<<"$out_m3bk" \
       || grep -q '^compose up ' "$stub/u/log" || grep -q 'is OPEN again' <<<"$out_m3bk" \
       || [ "$(cat "$stub/u/status.desktop-cell-1")" != "offline" ]; then
      fail "M3 (retry with ${m3_ev}): armed go_back or restarted cells! rc=$rc out=$out_m3bk log=$(cat "$stub/u/log")"
    fi
  done
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # M4: Done file: ONLY "does not exist" counts as no record. Directory, dangling symlink,
  #     unreadable file, malformed image ID, and malformed prior ID list MUST refuse BEFORE
  #     staging and pull — ALSO on reset_empty!
  m4_check_done_refused() {
    local label="$1" act="$2"
    : > "$stub/u/log"
    local m4_rc=0 m4_out=""
    m4_out="$(run_u "op-m4-${label}-${act}" "$act" TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m4new01" PULL_TARGET=1 2>&1)" || m4_rc=$?
    if [ "$m4_rc" -eq 0 ] || ! grep -q "done_file_unreadable" <<<"$m4_out" || grep -qE '^docker_pull |/offline' "$stub/u/log"; then
      fail "M4 (${label}, ${act}): was not refused before pull/close! rc=$m4_rc out=$m4_out"
    fi
  }
  for m4_act in upgrade reset_empty; do
    # (a) directory
    rm -rf "$stub/u/state/done-desktop.env" && mkdir -p "$stub/u/state/done-desktop.env"
    m4_check_done_refused "dir" "$m4_act"
    rmdir "$stub/u/state/done-desktop.env"
    # (b) dangling symlink
    ln -s "$stub/u/state/does-not-exist-target" "$stub/u/state/done-desktop.env"
    m4_check_done_refused "dangling-link" "$m4_act"
    rm -f "$stub/u/state/done-desktop.env"
    # (c) unreadable file (when non-root)
    if [ "$(id -u)" -ne 0 ]; then
      printf 'OP_ID=x\n' > "$stub/u/state/done-desktop.env" && chmod 000 "$stub/u/state/done-desktop.env"
      m4_check_done_refused "unreadable" "$m4_act"
      chmod 600 "$stub/u/state/done-desktop.env" && rm -f "$stub/u/state/done-desktop.env"
    fi
    # (d) malformed OLD_IMAGE_ID
    cat > "$stub/u/state/done-desktop.env" <<'BADID'
OP_ID=op-bad-1
MOVE_ID=op-bad-1
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:1234
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-m4new01
NEW_IMAGE_ID=sha256:stub-sha-m4new01
PRIOR_IMAGE_IDS=''
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=reopening
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
BADID
    m4_check_done_refused "bad-id" "$m4_act"
    # (e) malformed PRIOR_IMAGE_IDS list
    sed -i.bak 's/^OLD_IMAGE_ID=.*/OLD_IMAGE_ID=sha256:stub-image-id/; s/^PRIOR_IMAGE_IDS=.*/PRIOR_IMAGE_IDS=sha256:stub-image-id,,bad-entry/' "$stub/u/state/done-desktop.env"
    rm -f "$stub/u/state/done-desktop.env.bak"
    m4_check_done_refused "bad-list" "$m4_act"
    rm -f "$stub/u/state/done-desktop.env"
  done

  # M5 / Q4: backup-restore-test.yml picks the newest COMPLETE backup (manifest.json), verifies
  #          all three downloaded object hashes against manifest.json with retries, and fails clearly
  #          without stepping silently back to an older day.
  python3 - .github/workflows/backup-restore-test.yml <<'PY' || fail "M5/Q4: backup-restore-test.yml manifest/hash check failed"
import sys
src = open(sys.argv[1]).read()
m_pos = src.find('for d in "${days[@]}"; do')
assert m_pos != -1, "days loop not found"
loop_chunk = src[m_pos:m_pos + 600]
assert 'get "$d" manifest.json' in loop_chunk, "days loop does not check manifest.json first"
assert 'elsa-desktop.pgdump.gz.age' not in loop_chunk.split("done", 1)[0], "days loop still picks day by elsa-desktop dump"
assert 'for attempt in 1 2 3; do' in src, "missing retry loop for manifest hash verification"
assert 'for obj in elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age; do' in src, "missing all 3 objects in hash loop"
assert 'sha256sum "enc/$obj"' in src, "missing sha256sum verification of downloaded objects"
assert 'refusing to fall back to an older day' in src, "missing clear failure refusing fallback to older day"
PY

  # M6 / Q5: deploy-hetzner.yml normal deploy waits bounded up to 15m (900s) with distinct exit code 75
  #          for held lock vs SSH error, true backup/move message, and 145m timeout covering 2212s cell polling;
  #          upgrade-cell-pool.sh keeps non-blocking flock -n 9.
  grep -q 'flock -w 900 9 || exit 75' "$wf" || fail "Q5/M6: deploy-hetzner.yml missing distinct exit 75 for held deploy.lock"
  grep -q 'flock -w "\$DEPLOY_LOCK_REM" 9' "$wf" || fail "M6: deploy-hetzner.yml REMOTE_DEPLOY missing bounded wait"
  grep -q 'Another deploy, backup, or cell move is still running' "$wf" || fail "M6: deploy-hetzner.yml missing true backup/move lock message"
  grep -q 'title=Deploy lock SSH failed' "$wf" || fail "Q5: deploy-hetzner.yml missing distinct SSH failure message for lock check"
  grep -q 'title=Deploy SSH failed' "$wf" || fail "Q5: deploy-hetzner.yml missing distinct SSH failure message for REMOTE_DEPLOY"
  grep -q '2212s' "$wf" || fail "Q5: deploy-hetzner.yml timeout comment missing 2212s cell health/manifest polling sum"
  grep -q '^flock -n 9 ' "$upgrade" || fail "M6: upgrade-cell-pool.sh must keep non-blocking flock -n 9"

  # Q1 (M2): A->B starts & fails -> C starts & fails -> upgrade B (and alias of B) MUST be refused, while retry C
  #          remains allowed -> restore aborts BEFORE DB reload -> only the restore goes on; after COMPLETED restore,
  #          A->B is allowed again!
  rm -f "$stub/u/tag."* "$stub/u/running_img."* "$stub/u/cell_state."* "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-q1a0001\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; run_u op-q1-ab upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1b0002" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Q1 setup: A->B should fail unhealthy"
  rc=0; run_u op-q1-c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1c0003" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Q1 setup: ->C should fail unhealthy"
  # Upgrade back to B MUST be refused before stop!
  : > "$stub/u/log"
  rc=0; out_q1b="$(run_u op-q1-try-b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_q1b" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "Q1: B was allowed on C's DB! rc=$rc out=$out_q1b"
  fi
  # Alias of B MUST also be refused before stop!
  : > "$stub/u/log"
  rc=0; out_q1ba="$(run_u op-q1-try-ba upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1b-alias" \
    STUB_ALIAS_TAG="sha-q1b-alias" STUB_ALIAS_TARGET_ID="sha256:stub-sha-q1b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_q1ba" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "Q1: alias of B was allowed on C's DB! rc=$rc out=$out_q1ba"
  fi
  # Retry of last started upgrade C MUST still be allowed (fails only on STUB_UNHEALTHY=1, NOT refused)!
  : > "$stub/u/log"
  rc=0; out_q1c="$(run_u op-q1-retry-c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1c0003" STUB_UNHEALTHY=1 2>&1)" || rc=$?
  if grep -q "upgrade_to_prior_image" <<<"$out_q1c" || ! grep -q '^compose up ' "$stub/u/log"; then
    fail "Q1: retry of last started upgrade C was wrongly refused! rc=$rc out=$out_q1c"
  fi
  # Restore starts, writes MOVE_ACTION=restore + NEW_IMAGE_ID=A, and aborts BEFORE DB reload (unclean_stop).
  rc=0; run_u op-q1-rest-abort restore RESTORE_MOVE_ID="op-q1-ab" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "Q1 setup: aborted restore should exit non-zero"
  grep -q '^MOVE_ACTION=restore$' "$stub/u/state/move-desktop.env" || fail "Q1 setup: expected MOVE_ACTION=restore"
  grep -q '^LAST_UPGRADE_IMAGE_ID=sha256:stub-sha-q1c0003$' "$stub/u/state/move-desktop.env" || fail "Q1: LAST_UPGRADE_IMAGE_ID not preserved across aborted restore"
  : > "$stub/u/log"
  rc=0; out_q1b="$(run_u op-q1-try-b2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1b0002" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out_q1b" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "Q1: an upgrade was allowed after an aborted restore! rc=$rc out=$out_q1b"
  fi
  # Repeat restore MUST still be allowed and complete cleanly; afterwards fresh A->B MUST succeed!
  out_q1rf="$(run_u op-q1-rest-fin restore RESTORE_MOVE_ID="op-q1-ab" 2>&1)" || fail "Q1: repeat restore failed: $out_q1rf"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-q1a0001$' <<<"$out_q1rf" || fail "Q1: missing restore POOL_MOVE_DONE"
  out_q1b_ok="$(run_u op-q1-b-after-rest upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q1b0002" 2>&1)" || fail "Q1: A->B after COMPLETED restore failed: $out_q1b_ok"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-q1b0002$' <<<"$out_q1b_ok" || fail "Q1: missing B POOL_MOVE_DONE after completed restore"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # R3: Unstarted fix-forward (stopped at unclean_stop before compose up) must NOT mark its
  #     NEW_IMAGE_ID as started; only Step 6 right before compose up marks an image as started.
  # (a) 443 started & failed -> 444 started & failed (LAST=444) -> fix-forward 446 stops at unclean_stop
  #     BEFORE starting 446 -> 443 refused, 444 allowed (last started), 446 retry allowed!
  # (b) After 446 starts & fails unhealthy (LAST=446) -> 444 is now refused, 446 finishes!
  rc=0; run_u op-r3-443 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344301" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "R3 setup: 443 should fail unhealthy"
  rc=0; run_u op-r3-444 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344402" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "R3 setup: 444 should fail unhealthy"
  rc=0; run_u op-r3-446-unc upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344603" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "R3 setup: 446 unclean stop should fail before starting 446"
  grep -q '^LAST_UPGRADE_IMAGE_ID=sha256:stub-sha-r344402$' "$stub/u/state/move-desktop.env" || fail "R3a: LAST should stay 444 before 446 starts"
  # 443 (older started) MUST be refused!
  : > "$stub/u/log"
  rc=0; out_r3_443="$(run_u op-r3-try443 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344301" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r3_443" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "R3a: older started 443 was not refused! rc=$rc out=$out_r3_443"
  fi
  # 444 (last started) MUST be allowed (fails only on STUB_UNCLEAN=1, NOT refused)!
  : > "$stub/u/log"
  rc=0; out_r3_444="$(run_u op-r3-try444 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344402" STUB_UNCLEAN=1 2>&1)" || rc=$?
  if grep -q "upgrade_to_prior_image" <<<"$out_r3_444" || ! grep -q '^compose stop ' "$stub/u/log"; then
    fail "R3a: last started 444 was wrongly refused! rc=$rc out=$out_r3_444"
  fi
  # Re-create the exact unstarted-446 state and verify 446 retry IS allowed and starts (then fails unhealthy -> LAST=446)!
  rc=0; run_u op-r3-446-unc2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344603" STUB_UNCLEAN=1 >/dev/null 2>&1 || rc=$?
  : > "$stub/u/log"
  rc=0; out_r3_446s="$(run_u op-r3-446-start upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344603" STUB_UNHEALTHY=1 2>&1)" || rc=$?
  if grep -q "upgrade_to_prior_image" <<<"$out_r3_446s" || ! grep -q '^compose up ' "$stub/u/log"; then
    fail "R3a: unstarted fix-forward 446 retry was wrongly refused! rc=$rc out=$out_r3_446s"
  fi
  grep -q '^LAST_UPGRADE_IMAGE_ID=sha256:stub-sha-r344603$' "$stub/u/state/move-desktop.env" || fail "R3b: LAST did not update to 446 after 446 started"
  # (b) Now that 446 started, 444 MUST be refused and 446 finishes cleanly!
  : > "$stub/u/log"
  rc=0; out_r3_444b="$(run_u op-r3-try444b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344402" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r3_444b" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "R3b: 444 was not refused after 446 started! rc=$rc out=$out_r3_444b"
  fi
  out_r3_fin="$(run_u op-r3-446-fin upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r344603" 2>&1)" || fail "R3b: 446 finish failed: $out_r3_fin"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-r344603$' <<<"$out_r3_fin" || fail "R3b: missing POOL_MOVE_DONE"
  # (d) Main-era move file with CELLS_STARTED=yes (no LAST_UPGRADE_IMAGE_ID):
  #     both WITH and WITHOUT STARTED_IMAGE_IDS!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  cat > "$stub/u/state/move-desktop.env" <<'MAINCS1'
OP_ID=op-r3d-1
MOVE_ID=op-r3d-1
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:stub-image-id
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r3d0001
NEW_IMAGE_ID=sha256:stub-sha-r3d0001
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=fix_forward
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
DB_VOLUME=tamma-cells_elsa-desktop-pg/7000000000000000001
MAINCS1
  printf '{"channel":"production","enabled":{"hold-notes":true},"loaded":[{"enabled":true,"flow_id":"hold-notes","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":"1.0.0"}],"pool":"desktop","seq":5}\n' > "$stub/u/state/flows-desktop-op-r3d-1.json"
  add_checksum "$stub/u/state/flows-desktop-op-r3d-1.json"
  out_r3d1="$(STUB_RUN_ATTEMPT=2 run_u op-r3d-1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3d0001" 2>&1)" \
    || fail "R3d (main-era CELLS_STARTED=yes without STARTED_IMAGE_IDS): failed: $out_r3d1"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-r3d0001$' <<<"$out_r3d1" || fail "R3d-1: missing POOL_MOVE_DONE"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  cat > "$stub/u/state/move-desktop.env" <<'MAINCS2'
OP_ID=op-r3d-2
MOVE_ID=op-r3d-2
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:stub-image-id
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-r3d0002
NEW_IMAGE_ID=sha256:stub-sha-r3d0002
STARTED_IMAGE_IDS=sha256:stub-sha-r3d0001
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=fix_forward
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
DB_VOLUME=tamma-cells_elsa-desktop-pg/7000000000000000001
MAINCS2
  printf '{"channel":"production","enabled":{"hold-notes":true},"loaded":[{"enabled":true,"flow_id":"hold-notes","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":"1.0.0"}],"pool":"desktop","seq":5}\n' > "$stub/u/state/flows-desktop-op-r3d-2.json"
  add_checksum "$stub/u/state/flows-desktop-op-r3d-2.json"
  : > "$stub/u/log"
  rc=0; out_r3d2_ref="$(run_u op-r3d-2-back upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3d0001" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_prior_image" <<<"$out_r3d2_ref" || grep -q '^compose stop ' "$stub/u/log"; then
    fail "R3d (main-era with STARTED_IMAGE_IDS, no LAST): older started image was not refused! rc=$rc out=$out_r3d2_ref"
  fi
  out_r3d2_ok="$(STUB_RUN_ATTEMPT=2 run_u op-r3d-2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-r3d0002" 2>&1)" \
    || fail "R3d (main-era with STARTED_IMAGE_IDS, no LAST): retrying NEW_IMAGE_ID failed: $out_r3d2_ok"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-r3d0002$' <<<"$out_r3d2_ok" || fail "R3d-2: missing POOL_MOVE_DONE"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/running_img."* "$stub/u/cell_state."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"

  # Q2 (M3): runtime checks for cell DB-network address persistence across aborted moves,
  #          IP reuse exclusion, empty saved addresses, and foreign session refusal in clear_elsa_sessions.
  # Q2a / R2: foreign session detected inside clear_elsa_sessions -> public output gets ONLY count
  #           + "terminated nothing", NEVER application_name; root-only detail log gets count, app, cell_addr!
  : > "$stub/u/log"
  : > "$stub/u/state/detail-desktop.log"
  rc=0; out_q2f="$(run_u op-q2-fclear upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new01" \
    STUB_FOREIGN_IN_CLEAR=1 STUB_FOREIGN_APP_NAME="SECRET_FOREIGN_APP_R2_CLEAR" 2>&1)" || rc=$?
  q2f_after_stop="$(awk '/^compose stop /{f=1;next} f{print}' "$stub/u/log")"
  if [ "$rc" -eq 0 ] || ! grep -q "db_sessions_active" <<<"$out_q2f" || ! grep -q "count=1" <<<"$out_q2f" \
     || ! grep -q "terminated nothing" <<<"$out_q2f" || grep -q '^db_dump$' <<<"$q2f_after_stop"; then
    fail "Q2a/R2: foreign session in clear_elsa_sessions did not fail with count + 'terminated nothing'! rc=$rc out=$out_q2f"
  fi
  if grep -q "SECRET_FOREIGN_APP_R2_CLEAR" <<<"$out_q2f"; then
    fail "R2: public output leaked foreign session application_name in clear_elsa_sessions!"
  fi
  if ! grep -q 'app=SECRET_FOREIGN_APP_R2_CLEAR cell_addr=no' "$stub/u/state/detail-desktop.log" \
     || ! grep -q 'count=1' "$stub/u/state/detail-desktop.log"; then
    fail "R2: root-only detail log missing foreign session details in clear_elsa_sessions! detail=$(cat "$stub/u/state/detail-desktop.log")"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # R2 preflight: foreign session at preflight -> public output gets ONLY count, detail log gets app & cell_addr!
  : > "$stub/u/log"
  : > "$stub/u/state/detail-desktop.log"
  rc=0; out_r2_pf="$(run_u op-r2-pf upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new01" \
    STUB_FOREIGN_PG_DUMP=1 STUB_FOREIGN_APP_NAME="SECRET_FOREIGN_APP_R2_PF" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "backup_in_progress" <<<"$out_r2_pf" || ! grep -q "count=1" <<<"$out_r2_pf"; then
    fail "R2 (preflight): did not report count=1! rc=$rc out=$out_r2_pf"
  fi
  if grep -q "SECRET_FOREIGN_APP_R2_PF" <<<"$out_r2_pf"; then
    fail "R2 (preflight): public output leaked foreign session application_name!"
  fi
  if ! grep -q 'app=SECRET_FOREIGN_APP_R2_PF cell_addr=no' "$stub/u/state/detail-desktop.log"; then
    fail "R2 (preflight): detail log missing foreign session details! detail=$(cat "$stub/u/state/detail-desktop.log")"
  fi
  # Q2b: IP reused by a foreign container on DB network -> stripped from cell_addrs passed to SQL!
  : > "$stub/u/log"
  out_q2r="$(run_u op-q2-reuse upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new02" STUB_REUSED_DB_NET_ADDR="172.18.0.5" 2>&1)" \
    || fail "Q2b: upgrade with reused-IP filter failed: $out_q2r"
  grep -q '^db_clear_cell_addrs 172\.18\.0\.6$' "$stub/u/log" \
    || fail "Q2b: reused IP 172.18.0.5 was NOT stripped from cell_addrs! log=$(grep '^db_clear_cell_addrs' "$stub/u/log")"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  # Q2c: retry after abort while BOTH cells are already stopped -> saved CELL_DB_ADDRS from MOVE_FILE is used!
  rm -f "$stub/u/q2c.marker"
  ( run_u op-q2c-abort upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new03" \
      TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/u/q2c.marker" >/dev/null 2>&1 ) &
  q2c_job=$!
  kill_move upgrade "$stub/u/q2c.marker" "$q2c_job"
  grep -q '^CELL_DB_ADDRS=172\.18\.0\.5\\,172\.18\.0\.6$' "$stub/u/state/move-desktop.env" \
    || fail "Q2c: CELL_DB_ADDRS was not saved in move-desktop.env before stop! got: $(grep '^CELL_DB_ADDRS=' "$stub/u/state/move-desktop.env" || true)"
  : > "$stub/u/log"
  out_q2c="$(STUB_RUN_ATTEMPT=2 run_u op-q2c-abort upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new03" \
    STUB_NO_RUNNING_CELLS=1 2>&1)" || fail "Q2c: retry after abort failed: $out_q2c"
  grep -q '^db_clear_cell_addrs 172\.18\.0\.5,172\.18\.0\.6$' "$stub/u/log" \
    || fail "Q2c: retry after abort lost saved CELL_DB_ADDRS! log=$(grep '^db_clear_cell_addrs' "$stub/u/log")"
  # Q2d: main-era move file without STARTED_IMAGE_IDS / LAST_UPGRADE_IMAGE_ID / CELL_DB_ADDRS stays readable:
  #      refuses with clear message if any session remains while addresses are unknown; succeeds if none remain!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env"
  cat > "$stub/u/state/move-desktop.env" <<'MAINMV'
OP_ID=op-q2d-main
MOVE_ID=op-q2d-main
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:stub-image-id
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-q2new04
NEW_IMAGE_ID=sha256:stub-sha-q2new04
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=''
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=no
DB_VOLUME=tamma-cells_elsa-desktop-pg/7000000000000000001
MAINMV
  printf '{"channel":"production","enabled":{"hold-notes":true},"loaded":[{"enabled":true,"flow_id":"hold-notes","sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","version":"1.0.0"}],"pool":"desktop","seq":5}\n' > "$stub/u/state/flows-desktop-op-q2d-main.json"
  add_checksum "$stub/u/state/flows-desktop-op-q2d-main.json"
  : > "$stub/u/log"
  rc=0; out_q2d_ref="$(STUB_RUN_ATTEMPT=2 run_u op-q2d-main upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new04" \
    STUB_NO_RUNNING_CELLS=1 STUB_FOREIGN_PG_DUMP=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "no cell addresses recorded" <<<"$out_q2d_ref" || grep -q '^compose up ' "$stub/u/log"; then
    fail "Q2d (unknown addrs + active session): did not refuse clearly without restarting cells! rc=$rc out=$out_q2d_ref"
  fi
  : > "$stub/u/log"
  out_q2d="$(STUB_RUN_ATTEMPT=2 run_u op-q2d-main upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-q2new04" \
    STUB_NO_RUNNING_CELLS=1 2>&1)" || fail "Q2d: main-era move file without new fields failed: $out_q2d"
  grep -q '^db_clear_cell_addrs $' "$stub/u/log" \
    || fail "Q2d: expected empty cell_addrs when no addresses are known! log=$(grep '^db_clear_cell_addrs' "$stub/u/log")"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # M7: detect_cells_state checks every container ID and names mixed states as "mixed".
  : > "$stub/u/log"
  rc=0; out_m7a="$(run_u op-m7-mixed upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m7new01" \
    STUB_UNHEALTHY=1 STUB_CUSTOM_CELL_STATE="paused true" STUB_CUSTOM_CELL_STATE_CELL1_ONLY=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q 'cells=mixed ' <<<"$out_m7a"; then
    fail "M7 (1 paused + 1 stopped): expected cells=mixed, got: $out_m7a"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # M7b: 1st container of desktop-cell-1 stopped, 2nd container running (with CELLS_STARTED=yes, no GO_BACK_UNCONFIRMED) -> cells=mixed!
  cat > "$stub/u/state/move-desktop.env" <<'M7MV'
OP_ID=op-m7-extra
MOVE_ID=op-m7-extra
MOVE_ACTION=upgrade
OLD_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4
OLD_IMAGE_ID=sha256:stub-image-id
OLD_IMAGE_DIGEST=''
NEW_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-m7new02
NEW_IMAGE_ID=sha256:stub-sha-m7new02
PRIOR_IMAGE_IDS=''
STARTED_IMAGE_IDS=sha256:stub-sha-m7new02
OLD_RESUME=''
NEW_RESUME=true
BACKUP_FILE=''
BACKUP_SHA256=''
PHASE=reopening
DB_STATE=''
CLOSED_AT=1700000000
CELLS_STARTED=yes
M7MV
  echo "exited false" > "$stub/u/cell_state.desktop-cell-1"
  echo "exited false" > "$stub/u/cell_state.desktop-cell-2"
  echo "sha256:stub-sha-m7new02" > "$stub/u/running_img.extra-desktop-cell-1"
  : > "$stub/u/log"
  rc=0; out_m7b="$(run_u op-m7-extra2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-m7new02" \
    STUB_UNHEALTHY=1 STUB_SECOND_CID_RUNNING=desktop-cell-1 STUB_SECOND_CID_LATE=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q 'cells=mixed ' <<<"$out_m7b"; then
    fail "M7 (stopped + extra running container): expected cells=mixed, got: $out_m7b"
  fi
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"

  # M8: rehearse.sh reads the full decompressed Redis RDB stream to EOF (no gunzip | head -c under pipefail).
  if grep -qE 'gunzip -c \| head -c' "$rehearse"; then
    fail "M8: rehearse.sh still pipes gunzip -c into head -c under pipefail"
  fi
  grep -q 'sys\.stdin\.buffer\.read()' "$rehearse" || fail "M8: rehearse.sh does not read full Redis RDB stream to EOF"

  # M9: REAL upgrade-cell-pool.sh refuses unlisted/unknown target engine (including sha-b1be75c)
  # before closing anything, even if ALLOW_UNLISTED_TARGET_ENGINE=1 and PAUSED_RUNS_SCRIPT=<fake> are set!
  cat > "$stub/u/fake-paused-runs.sh" <<'FAKE'
#!/usr/bin/env bash
echo 99
FAKE
  chmod +x "$stub/u/fake-paused-runs.sh"
  for bad_tag in sha-b1be75c sha-deadbee; do
    : > "$stub/u/log"
    rc=0; out_unk="$(printf '%s' "test-admin-secret" | env PATH="$stub/u/bin:$PATH" \
      OP_ID="op-unk-${bad_tag}" RUN_ATTEMPT=1 STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" STATE_DIR="$stub/u/state" \
      STUCK_RUNS_SCRIPT="$stub/u/stuck-runs.sh" UNEXPECTED_RUNS_SCRIPT="$stub/u/unexpected-runs.sh" \
      ALLOW_UNLISTED_TARGET_ENGINE=1 PAUSED_RUNS_SCRIPT="$stub/u/fake-paused-runs.sh" \
      TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:${bad_tag}" \
      MIN_FREE_MIB=1 DRAIN_WAIT=0 CLOSE_RETRY_WAIT=0 \
      bash "$upgrade" upgrade "$stub/u/docker-compose.cells.yml" -- desktop 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "unknown_target_engine" <<<"$out_unk" || grep -q '^compose stop' "$stub/u/log"; then
      fail "M9 (${bad_tag}): expected unknown_target_engine refusal before closing (env overrides ignored)! rc=$rc out=$out_unk"
    fi
  done

  # M12: Lower-engine refusal & engine progression (27->25 refused, unlisted current refused,
  #      27->29 works, 29->27 refused, 29->another 29 works, restore after started 29 works).
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  # 12a: 7b9904a (27) -> 6ddd6c0 (25): refused before closing!
  : > "$stub/u/log"
  rc=0; out_12a="$(run_u op-m12-down25 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "downgrade_engine_refused" <<<"$out_12a" || grep -q '^compose stop' "$stub/u/log"; then
    fail "M12a (27->25): expected downgrade_engine_refused with nothing touched! rc=$rc out=$out_12a"
  fi
  # 12b: unlisted current image -> 29: refused with unknown_current_engine!
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-deadbee\n' > "$stub/u/.env"
  : > "$stub/u/log"
  rc=0; out_12b="$(run_u op-m12-curunk upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "unknown_current_engine" <<<"$out_12b" || grep -q '^compose stop' "$stub/u/log"; then
    fail "M12b (unlisted current): expected unknown_current_engine with nothing touched! rc=$rc out=$out_12b"
  fi
  # 12c: 27 -> 29 works!
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  out_12c="$(run_u op-m12-up29 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || fail "M12c (27->29) failed: $out_12c"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_12c" || fail "M12c missing POOL_MOVE_DONE: $out_12c"
  # 12d: 29 -> 27 refused with nothing touched!
  rm -f "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env"
  : > "$stub/u/log"
  rc=0; out_12d="$(run_u op-m12-down27 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "downgrade_engine_refused" <<<"$out_12d" || grep -q '^compose stop' "$stub/u/log"; then
    fail "M12d (29->27): expected downgrade_engine_refused with nothing touched! rc=$rc out=$out_12d"
  fi
  # 12e: 29 -> another 29 works (fix forward)!
  : > "$stub/u/log"
  out_12e="$(run_u op-m12-fix29 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290002" 2>&1)" || fail "M12e (29->29) failed: $out_12e"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290002$' <<<"$out_12e" || fail "M12e missing POOL_MOVE_DONE: $out_12e"
  # 12f: unfinished move 27 -> started 29 -> restore back to 27 still works!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; run_u op-m12-start29 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "M12f: expected stop after starting engine 29 cells"
  # Trying to upgrade back to 27 (OLD_IMAGE) during unfinished move where 29 started -> refused (upgrade_to_old_image)!
  rc=0; out_12f_ref="$(run_u op-m12-ref27 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "upgrade_to_old_image" <<<"$out_12f_ref"; then
    fail "M12f (unfinished 29 -> upgrade old 27): expected upgrade_to_old_image! rc=$rc out=$out_12f_ref"
  fi
  # Trying to upgrade to a different lower engine (6ddd6c0 = 25) during unfinished move where 29 started -> refused (downgrade_engine_refused)!
  rc=0; out_12f_ref25="$(run_u op-m12-ref25 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-6ddd6c0" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "downgrade_engine_refused" <<<"$out_12f_ref25"; then
    fail "M12f (unfinished 29 -> upgrade 25): expected downgrade_engine_refused! rc=$rc out=$out_12f_ref25"
  fi
  # Restore back to 27 with matching RESTORE_MOVE_ID -> succeeds!
  out_12f_rest="$(run_u op-m12-rest27 restore RESTORE_MOVE_ID=op-m12-start29 2>&1)" || fail "M12f (restore after started 29) failed: $out_12f_rest"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-7b9904a$' <<<"$out_12f_rest" || fail "M12f missing restore POOL_MOVE_DONE: $out_12f_rest"

  # B2: Pool move refuses changed FLOWS_CHANNEL or unreadable flows before closing anything.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\nFLOWS_CHANNEL=staging\n' > "$stub/u/.env"
  : > "$stub/u/log"
  rc=0; out_b2_chg="$(run_u op-b2-chg upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_CHANNEL="production" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flow_channel_changed" <<<"$out_b2_chg" || ! grep -q "production" <<<"$out_b2_chg" || ! grep -q "staging" <<<"$out_b2_chg" || grep -q '^compose stop' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
    fail "B2 (changed channel): expected flow_channel_changed naming both channels with nothing touched! rc=$rc out=$out_b2_chg"
  fi
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  rc=0; out_b2_unr="$(run_u op-b2-unr upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_NO_FLOWS=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flows_unreadable" <<<"$out_b2_unr" || grep -q '^compose stop' "$stub/u/log"; then
    fail "B2 (unreadable flows): expected flows_unreadable before closing! rc=$rc out=$out_b2_unr"
  fi

  # A1-A4: Restore opens pool only when both cells confirmed a fresh flow-store check
  #        after their own container start, no last_failure, same channel, seq >= recorded.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  # Create an unfinished move (fails at start of engine 29) which records FLOW_CHANNEL=production, FLOW_SEQ=5.
  rc=0; run_u op-a-move upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_SEQ=5 STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] || fail "A-setup: expected unfinished move"
  grep -q '^FLOW_CHANNEL=production$' "$stub/u/state/move-desktop.env" || fail "A-setup: FLOW_CHANNEL not recorded in move file"
  grep -q '^FLOW_SEQ=5$' "$stub/u/state/move-desktop.env" || fail "A-setup: FLOW_SEQ not recorded in move file"
  # A2: Older move file without FLOW_CHANNEL/FLOW_SEQ -> restore fails closed!
  cp "$stub/u/state/move-desktop.env" "$stub/u/state/move-desktop.env.bak"
  grep -vE '^FLOW_(CHANNEL|SEQ)=' "$stub/u/state/move-desktop.env.bak" > "$stub/u/state/move-desktop.env"
  rc=0; out_a2="$(run_u op-a2-old restore RESTORE_MOVE_ID=op-a-move 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "restore_flows_missing" <<<"$out_a2" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ]; then
    fail "A2 (older move file): expected restore_flows_missing with pool closed! rc=$rc out=$out_a2"
  fi
  mv "$stub/u/state/move-desktop.env.bak" "$stub/u/state/move-desktop.env"
  # A3: Each restore freshness condition failing alone (pool stays closed, PHASE != reopening, repeatable):
  for a3_case in \
    "null_checked_at|STUB_FLOW_CHECKED_AT=null" \
    "stale_checked_at|STUB_STARTED_AT=2026-06-01T12:00:00Z|STUB_FLOW_CHECKED_AT=\"2026-06-01T12:00:00Z\"" \
    "last_failure|STUB_FLOW_LAST_FAILURE=\"unreachable\"" \
    "wrong_channel|STUB_FLOW_CELL2_CHANNEL=staging" \
    "low_seq|STUB_FLOW_CELL2_SEQ=4"; do
    IFS='|' read -r a3_name a3_e1 a3_e2 <<<"$a3_case"
    rc=0
    if [ -n "${a3_e2:-}" ]; then
      out_a3="$(run_u "op-a3-${a3_name}" restore RESTORE_MOVE_ID=op-a-move WAIT_TIMEOUT=15 "$fast" "$a3_e1" "$a3_e2" 2>&1)" || rc=$?
    else
      out_a3="$(run_u "op-a3-${a3_name}" restore RESTORE_MOVE_ID=op-a-move WAIT_TIMEOUT=15 "$fast" "$a3_e1" 2>&1)" || rc=$?
    fi
    if [ "$rc" -eq 0 ] || ! grep -q "restore_flows_stale" <<<"$out_a3" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ] || grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; then
      fail "A3 (${a3_name}): expected restore_flows_stale with pool closed and PHASE!=reopening! rc=$rc out=$out_a3"
    fi
  done
  # A4: Once flow store is healthy and fresh (checked_at > StartedAt, seq >= 5, no last_failure), repeat restore succeeds!
  out_a4="$(run_u op-a4-ok restore RESTORE_MOVE_ID=op-a-move STUB_STARTED_AT="2026-06-01T12:00:00Z" STUB_FLOW_CHECKED_AT='"2026-06-01T12:00:05Z"' STUB_FLOW_SEQ=6 2>&1)" || fail "A4 (repeat restore ok) failed: $out_a4"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-7b9904a$' <<<"$out_a4" || fail "A4 missing POOL_MOVE_DONE: $out_a4"
  grep -q 'Post-move flow list: channel=production seq=6' <<<"$out_a4" || fail "A4 missing post-move flow list print: $out_a4"

  # C1-C4: Newly startable flows & loaded manifest vs index comparison at preflight.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  make_c_index() {
    python3 -c '
import base64, json, sys
mode = sys.argv[1]
flows = {
    "hold-notes": {
        "enabled": True, "active": "1.0.0",
        "versions": {"1.0.0": {"path": "flows/hold-notes/1.0.0.json", "sha256": "a"*64, "size": 100, "requires": {"engine": ">=1"}}}
    }
}
if mode == "new_active":
    flows["engine28-notes"] = {
        "enabled": True, "active": "1.0.0",
        "versions": {"1.0.0": {"path": "flows/engine28-notes/1.0.0.json", "sha256": "b"*64, "size": 100, "requires": {"engine": ">=28"}}}
    }
elif mode == "new_below_active":
    flows["hold-notes"]["active"] = "2.0.0"
    flows["hold-notes"]["versions"]["1.5.0"] = {"path": "flows/hold-notes/1.5.0.json", "sha256": "c"*64, "size": 100, "requires": {"engine": ">=28"}}
    flows["hold-notes"]["versions"]["2.0.0"] = {"path": "flows/hold-notes/2.0.0.json", "sha256": "d"*64, "size": 100, "requires": {"engine": ">=1"}}
elif mode == "hash_diff":
    flows["hold-notes"]["versions"]["1.0.0"]["sha256"] = "f"*64
payload = {"schema": "tamma.flow-index.v1", "target": "brain", "channel": "production", "seq": 5, "commit": "0000000", "flows": flows}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
print(json.dumps({"schema": "tamma.signed-flow-index.v1", "payload": b64, "signatures": []}))
' "$1"
  }
  # C1: Newly startable active version (engine >=28 on 27->29) -> printed & refused at preflight!
  : > "$stub/u/log"
  rc=0; out_c1="$(run_u op-c1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$(make_c_index new_active)" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "newly_startable_flows" <<<"$out_c1" || ! grep -q "engine28-notes@1.0.0" <<<"$out_c1" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C1 (newly startable active): expected newly_startable_flows naming engine28-notes@1.0.0 before closing! rc=$rc out=$out_c1"
  fi
  # C2: Newly startable version below active (1.5.0 <= 2.0.0, engine >=28) -> printed & refused!
  : > "$stub/u/log"
  rc=0; out_c2="$(run_u op-c2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$(make_c_index new_below_active)" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "newly_startable_flows" <<<"$out_c2" || ! grep -q "hold-notes@1.5.0" <<<"$out_c2" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C2 (newly startable below active): expected newly_startable_flows naming hold-notes@1.5.0 before closing! rc=$rc out=$out_c2"
  fi
  # C3: Loaded flow hash in cell manifest differs from index.json -> refused at preflight!
  : > "$stub/u/log"
  rc=0; out_c3="$(run_u op-c3 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$(make_c_index hash_diff)" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flow_manifest_mismatch" <<<"$out_c3" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C3 (loaded hash mismatch): expected flow_manifest_mismatch before closing! rc=$rc out=$out_c3"
  fi
  # C4: Cell 2 manifest disagrees with Cell 1 loaded flows -> refused at preflight!
  : > "$stub/u/log"
  rc=0; out_c4="$(run_u op-c4 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_MANIFEST_CELL2_JSON='{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[]}' 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flow_manifest_mismatch" <<<"$out_c4" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C4 (cell1 vs cell2 manifest mismatch): expected flow_manifest_mismatch before closing! rc=$rc out=$out_c4"
  fi
  # C5: Clean move prints "newly startable flows (...): none", flow index source, and post-move comparison, and succeeds!
  out_c5="$(run_u op-c5 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || fail "C5 (clean move) failed: $out_c5"
  grep -q 'newly startable flows (desktop, engine 27->29, channel=production, seq=5): none' <<<"$out_c5" || fail "C5 missing newly startable none line: $out_c5"
  grep -q 'Flow index source: database (rehearsal relay http://flow-relay-desktop:8080/v1/lite/flow-store)' <<<"$out_c5" || fail "C5 missing flow index source print: $out_c5"
  grep -q 'Post-move loaded flows (upgrade): 1 loaded, added=none changed=none missing=none newly_enabled=none' <<<"$out_c5" || fail "C5 missing post-move comparison: $out_c5"

  # C-1a: Enabled flow <= active needing engine <= 27 that desktop cells skipped (left_out) and
  #       other pool did not load -> named with left_out reason and refused at preflight!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out_c1a="$(run_u op-c1a upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_JSON='{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[{"flow_id":"hold-notes","version":"1.0.0","reason":"missing_prompt"}]},"flows":[]}' \
    STUB_OTHER_MANIFEST_JSON='{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[]}' 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "newly_startable_flows" <<<"$out_c1a" || ! grep -q "hold-notes@1.0.0" <<<"$out_c1a" || ! grep -q "missing_prompt" <<<"$out_c1a" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C-1a (skipped/left_out <=27): expected newly_startable_flows naming hold-notes@1.0.0 + missing_prompt before closing! rc=$rc out=$out_c1a"
  fi
  # C-1b: Enabled flow loaded ONLY on other pool (pools=["saas"] without desktop) -> accepted!
  # C-1c: Other pool manifest unreadable -> refused at preflight!
  c1b_idx="$(python3 -c '
import base64, json
payload = {"schema":"tamma.flow-index.v1","target":"brain","channel":"production","seq":5,"commit":"0000000","flows":{
    "hold-notes":{"enabled":True,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/hold-notes/1.0.0.json","sha256":"a"*64,"size":100,"requires":{"engine":">=1"}}}},
    "hosted-notes":{"enabled":True,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/hosted-notes/1.0.0.json","sha256":"e"*64,"size":100,"requires":{"engine":">=1"}}}},
}}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
print(json.dumps({"schema":"tamma.signed-flow-index.v1","payload":b64,"signatures":[]}))
')"
  c1b_other='{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","calls":{},"called_by":[]},{"flow_id":"hosted-notes","version":"1.0.0","requires_engine":1,"pools":["saas"],"sha256":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","calls":{},"called_by":[]}]}'
  : > "$stub/u/log"
  rc=0; out_c1c="$(run_u op-c1c upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" MANIFEST_RETRY_INTERVAL=120 STUB_FLOW_INDEX_JSON="$c1b_idx" STUB_OTHER_MANIFEST_FAIL=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flow_manifest_mismatch" <<<"$out_c1c" || grep -q '^compose stop' "$stub/u/log"; then
    fail "C-1c (other pool manifest unreadable): expected flow_manifest_mismatch before closing! rc=$rc out=$out_c1c"
  fi
  out_c1b="$(run_u op-c1b upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$c1b_idx" STUB_OTHER_MANIFEST_JSON="$c1b_other" 2>&1)" || fail "C-1b (other-pool-only flow) failed: $out_c1b"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_c1b" || fail "C-1b missing POOL_MOVE_DONE: $out_c1b"

  # C-2: Unknown requires key or unparseable requires.engine on enabled flow -> named & refused!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  for req_case in '{"engine":">=1","feature":"beta"}' '{"engine":"weird"}'; do
    c2_idx="$(python3 -c '
import base64, json, sys
reqs = json.loads(sys.argv[1])
payload = {"schema":"tamma.flow-index.v1","target":"brain","channel":"production","seq":5,"commit":"0000000","flows":{
    "hold-notes":{"enabled":True,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/hold-notes/1.0.0.json","sha256":"a"*64,"size":100,"requires":reqs}}},
}}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
print(json.dumps({"schema":"tamma.signed-flow-index.v1","payload":b64,"signatures":[]}))
' "$req_case")"
    : > "$stub/u/log"
    rc=0; out_c2="$(run_u op-c2-req upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$c2_idx" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "newly_startable_flows" <<<"$out_c2" || ! grep -q "unknown-requires" <<<"$out_c2" || grep -q '^compose stop' "$stub/u/log"; then
      fail "C-2 (unknown requires ${req_case}): expected newly_startable_flows + unknown-requires before closing! rc=$rc out=$out_c2"
    fi
  done

  # C-3: Empty or malformed FLOWS_DESKTOP_RELAY_URL refuses at preflight (no silent DB fallback)!
  for r_case in "empty|" "malformed|http://evil.example/v1/lite/flow-store"; do
    IFS='|' read -r r_name r_url <<<"$r_case"
    printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n%s' "${r_url:+FLOWS_DESKTOP_RELAY_URL=${r_url}$'\n'}" > "$stub/u/.env"
    : > "$stub/u/log"
    rc=0; out_c3r="$(STUB_NO_DEFAULT_RELAY=1 run_u "op-c3-${r_name}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "flow_relay_url_invalid" <<<"$out_c3r" || grep -q '^compose stop' "$stub/u/log"; then
      fail "C-3 (${r_name} relay URL): expected flow_relay_url_invalid before closing! rc=$rc out=$out_c3r"
    fi
  done

  # C-4: Post-move loaded manifest check (added version, changed hash, missing version, restore diff) keeps pool CLOSED!
  for c4_case in \
    'added|[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","calls":{},"called_by":[]},{"flow_id":"hold-notes","version":"1.1.0","requires_engine":29,"pools":["desktop","saas"],"sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","calls":{},"called_by":[]}]' \
    'changed|[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","calls":{},"called_by":[]}]' \
    'missing|[]'; do
    IFS='|' read -r c4_name c4_flows <<<"$c4_case"
    rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
    printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
    echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
    : > "$stub/u/log"
    c4_post="{\"manifest_version\":1,\"cell_version\":\"stub\",\"engine_version\":29,\"protocol_versions\":[\"v1\"],\"flow_store\":{\"channel\":\"production\",\"seq\":5,\"commit\":\"0000000\",\"checked_at\":\"2099-01-01T00:00:00Z\",\"last_failure\":null,\"left_out\":[]},\"flows\":${c4_flows}}"
    rc=0; out_c4p="$(run_u "op-c4-${c4_name}" upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_POST_MANIFEST_JSON="$c4_post" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_changed" <<<"$out_c4p" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ] || grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; then
      fail "C-4 (${c4_name}): expected post_move_flows_changed with pool CLOSED! rc=$rc out=$out_c4p"
    fi
    grep -q "^- Next step: run workflow .*pool_upgrade_action=restore, .*pool_upgrade_restore_move_id=op-c4-${c4_name}\$" <<<"$out_c4p" \
      || fail "C-4 (${c4_name}): the list did not change, expected the plain restore as next step: $out_c4p"
  done
  # C-4d: Restore when live list is newer and loaded set changed -> prints differences and stays CLOSED!
  : > "$stub/u/log"
  c4_rest_post='{"manifest_version":1,"cell_version":"stub","engine_version":27,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":6,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","calls":{},"called_by":[]}]}'
  rc=0; out_c4r="$(run_u op-c4-rest restore RESTORE_MOVE_ID=op-c4-missing STUB_FLOW_SEQ=6 STUB_POST_MANIFEST_JSON="$c4_rest_post" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_changed" <<<"$out_c4r" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ]; then
    fail "C-4d (restore changed loaded): expected post_move_flows_changed with pool CLOSED! rc=$rc out=$out_c4r"
  fi
  rm -f "$stub/u/state/flows-desktop-"*
  echo "PASS group: M12, B2, A1-A4, C1-C5, C-1..C-4"

  # Point 1: Missing pre-move snapshot on upgrade MUST fail closed (post_move_flows_missing) and keep pool CLOSED!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; run_u op-p1-miss upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ "$rc" -ne 0 ] && [ -f "$stub/u/state/flows-desktop-op-p1-miss.json" ] || fail "P1a setup: expected move + snapshot"
  rm -f "$stub/u/state/flows-desktop-op-p1-miss.json"
  rc=0; out_p1a="$(run_u op-p1-res upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_missing" <<<"$out_p1a" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ] || grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; then
    fail "Point 1 (missing snapshot on upgrade): expected post_move_flows_missing with pool CLOSED! rc=$rc out=$out_p1a"
  fi
  echo "PASS group: Point 1 (missing snapshot on upgrade)"

  # Point 2: Unreadable or unparseable current flow index after start MUST stop closed (post_move_index_unreadable) and be repeatable!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out_p2a="$(run_u op-p2-idx upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_POST_INDEX_FAIL=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_index_unreadable" <<<"$out_p2a" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ] || grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; then
    fail "Point 2a (post index fetch fail): expected post_move_index_unreadable with pool CLOSED! rc=$rc out=$out_p2a"
  fi
  if ! grep -q '^- Next step: make sure the flow store can be reached, then repeat the upgrade' <<<"$out_p2a" || ! grep '^Next action: ' <<<"$out_p2a" | grep -q 'then repeat the upgrade'; then
    fail "Point 2a: expected one next step, the repeated upgrade: $out_p2a"
  fi
  : > "$stub/u/log"
  rc=0; out_p2b="$(run_u op-p2-corrupt upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_POST_INDEX_JSON="not-json" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_index_unreadable" <<<"$out_p2b" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ]; then
    fail "Point 2b (post index corrupt): expected post_move_index_unreadable with pool CLOSED! rc=$rc out=$out_p2b"
  fi
  out_p2c="$(run_u op-p2-ok upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || fail "Point 2c (repeat once readable) failed: $out_p2c"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_p2c" || fail "Point 2c missing POOL_MOVE_DONE: $out_p2c"
  echo "PASS group: Point 2 (post index unreadable/corrupt + repeatable)"

  # Point 3: a move removes no backup, however many there are; a saved list goes only without its backup and copy.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/state/elsa-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  rc=0; run_u op-p3-oldbak upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  [ -f "$stub/u/state/elsa-desktop-op-p3-oldbak.pgdump.gz" ] && [ -f "$stub/u/state/flows-desktop-op-p3-oldbak.json" ] || fail "Point 3 setup: missing backup/snapshot"
  touch -t 202001010000 "$stub/u/state/elsa-desktop-op-p3-oldbak.pgdump.gz" "$stub/u/state/flows-desktop-op-p3-oldbak.json"
  for nm in op-p3-newer1 op-p3-newer2; do
    : > "$stub/u/state/elsa-desktop-${nm}.pgdump.gz"
    : > "$stub/u/state/flows-desktop-${nm}.json"
  done
  for nm in op-p3-old1 op-p3-old2 op-p3-old3; do
    : > "$stub/u/state/elsa-desktop-${nm}.pgdump.gz"; : > "$stub/u/state/flows-desktop-${nm}.json"
    touch -t 201901010000 "$stub/u/state/elsa-desktop-${nm}.pgdump.gz"
  done
  mv "$stub/u/state/elsa-desktop-op-p3-old3.pgdump.gz" "$stub/u/state/elsa-desktop-op-p3-old3.pgdump.gz.age"
  : > "$stub/u/state/flows-desktop-op-p3-orphan.json"
  touch -t 202101010000 "$stub/u/state/flows-desktop-op-p3-orphan.json"
  out_p3s="$(run_u op-p3-fin upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" 2>&1)" || fail "Point 3 finish failed: $out_p3s"
  [ -f "$stub/u/state/elsa-desktop-op-p3-oldbak.pgdump.gz" ] || fail "Point 3: BACKUP_FILE was pruned"
  [ -f "$stub/u/state/flows-desktop-op-p3-oldbak.json" ] || fail "Point 3: snapshot of kept older BACKUP_FILE was pruned!"
  for nm in elsa-desktop-op-p3-old1.pgdump.gz elsa-desktop-op-p3-old2.pgdump.gz elsa-desktop-op-p3-old3.pgdump.gz.age flows-desktop-op-p3-old1.json flows-desktop-op-p3-old2.json flows-desktop-op-p3-old3.json; do
    [ -f "$stub/u/state/$nm" ] || fail "Point 3: a move removed $nm"
  done
  [ ! -f "$stub/u/state/flows-desktop-op-p3-orphan.json" ] || fail "Point 3: orphaned snapshot was not pruned"
  echo "PASS group: Point 3 (kept backup retains snapshot)"

  # Point 4: Newly loaded version of a switched-off flow after upgrade is printed by name without stopping!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  p4_idx="$(python3 -c '
import base64, json
payload = {"schema":"tamma.flow-index.v1","target":"brain","channel":"production","seq":5,"commit":"0000000","flows":{
    "hold-notes":{"enabled":True,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/hold-notes/1.0.0.json","sha256":"a"*64,"size":100,"requires":{"engine":">=1"}}}},
    "engine28-notes":{"enabled":False,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/engine28-notes/1.0.0.json","sha256":"b"*64,"size":100,"requires":{"engine":">=28"}}}},
}}
b64 = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
print(json.dumps({"schema":"tamma.signed-flow-index.v1","payload":b64,"signatures":[]}))
')"
  p4_post='{"manifest_version":1,"cell_version":"stub","engine_version":29,"protocol_versions":["v1"],"flow_store":{"channel":"production","seq":5,"commit":"0000000","checked_at":"2099-01-01T00:00:00Z","last_failure":null,"left_out":[]},"flows":[{"flow_id":"hold-notes","version":"1.0.0","requires_engine":1,"pools":["desktop","saas"],"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","calls":{},"called_by":[]},{"flow_id":"engine28-notes","version":"1.0.0","requires_engine":28,"pools":["desktop","saas"],"sha256":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","calls":{},"called_by":[]}]}'
  : > "$stub/u/log"
  out_p4d="$(run_u op-p4-dis upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_FLOW_INDEX_JSON="$p4_idx" STUB_POST_MANIFEST_JSON="$p4_post" 2>&1)" || fail "Point 4 (switched-off newly loaded flow) failed: $out_p4d"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_p4d" || fail "Point 4 missing POOL_MOVE_DONE: $out_p4d"
  grep -q 'disabled_added=engine28-notes@1.0.0' <<<"$out_p4d" || fail "Point 4 did not print disabled_added=engine28-notes@1.0.0: $out_p4d"
  echo "PASS group: Point 4 (disabled_added printed)"

  # Manifest retry & validation tests (M-retry-1..5):
  # 1: first post-move read fails, second succeeds -> move completes!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_fail.count" "$stub/u/mf_http.count" "$stub/u/mf_restarted" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  out_mr1="$(run_u op-mr1 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_MANIFEST_FAIL_N=1 2>&1)" || fail "M-retry-1 (transient fail) failed: $out_mr1"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_mr1" || fail "M-retry-1 missing POOL_MOVE_DONE: $out_mr1"
  # 2: HTTP 503 with body (curl -f rejects), then HTTP 200 -> move completes!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_http.count" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  out_mr2="$(run_u op-mr2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_MANIFEST_HTTP_ERR_N=1 2>&1)" || fail "M-retry-2 (HTTP 503 then 200) failed: $out_mr2"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_mr2" || fail "M-retry-2 missing POOL_MOVE_DONE: $out_mr2"
  # 3: all post-move reads fail -> refused with post_move_manifest_unreadable, single restore next step, pool closed, no /register!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_fail.count" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  rc=0; out_mr3="$(run_u op-mr3 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_MANIFEST_FAIL_N=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_mr3" || ! grep -q "desktop-cell-1" <<<"$out_mr3" \
     || ! grep -q "nothing was lost" <<<"$out_mr3" || ! grep -q 'pool_upgrade_action=restore, pool_upgrade_pool=desktop, pool_upgrade_image_tag= (empty; restores saved tag sha-7b9904a), pool_upgrade_restore_move_id=op-mr3' <<<"$out_mr3" \
     || ! grep -q '^- Next step: .*pool_upgrade_restore_move_id=op-mr3$' <<<"$out_mr3" \
     || ! grep -q '^POOL_MOVE_SUMMARY_BEGIN$' <<<"$out_mr3" || grep -q '/v1/admin/cells/register' "$stub/u/log" || [ "$(cat "$stub/u/status.desktop-cell-1")" = "active" ]; then
    fail "M-retry-3 (all fail): expected post_move_manifest_unreadable with single restore step and pool closed! rc=$rc out=$out_mr3"
  fi
  # 4: empty or broken JSON on post-move manifest -> refused with post_move_manifest_unreadable, pool closed!
  for mr4_var in "STUB_MANIFEST_EMPTY=1" "STUB_MANIFEST_BROKEN=1"; do
    rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
    printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
    echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
    : > "$stub/u/log"
    rc=0; out_mr4="$(run_u op-mr4 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" "$mr4_var" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_mr4" || grep -q '/v1/admin/cells/register' "$stub/u/log"; then
      fail "M-retry-4 (${mr4_var}): expected post_move_manifest_unreadable with pool closed! rc=$rc out=$out_mr4"
    fi
  done
  # 5: container restarts mid-read (first read returns empty flows on old CID, second read returns valid manifest on new CID) -> uses new CID's manifest and succeeds!
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_restarted" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  out_mr5="$(run_u op-mr5 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" STUB_MANIFEST_RESTART_ONCE=1 2>&1)" || fail "M-retry-5 (restart mid-read) failed: $out_mr5"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_mr5" || fail "M-retry-5 missing POOL_MOVE_DONE: $out_mr5"
  rm -f "$stub/u/mf_fail.count" "$stub/u/mf_http.count" "$stub/u/mf_restarted"
  # 6: slow manifest answer passes within per-try limit (scaled down from 8s/30s), prints manifest_read_secs,
  #    and default MANIFEST_TRY_TIMEOUT passes --max-time 30.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  out_mr6d="$(run_u op-mr6-def upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_REQUIRE_MAX_TIME=30 2>&1)" || fail "M-retry-6 (default --max-time 30) failed: $out_mr6d"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_mr6d" || fail "M-retry-6 default missing POOL_MOVE_DONE: $out_mr6d"
  grep -qE '^manifest_read_secs cell=desktop-cell-1 secs=[0-9]+$' <<<"$out_mr6d" || fail "M-retry-6 missing manifest_read_secs output: $out_mr6d"
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  out_mr6="$(run_u op-mr6-slow upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_DELAY_SECS=2 STUB_MANIFEST_CHECK_SERIAL=1 2>&1)" || fail "M-retry-6 (slow manifest answer) failed: $out_mr6"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_mr6" || fail "M-retry-6 slow missing POOL_MOVE_DONE: $out_mr6"
  # 7: cell that never answers fails closed after budget, with sequential tries spaced by MANIFEST_RETRY_INTERVAL.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/cell_state."* "$stub/u/running_img."* "$stub/u/mf_trace"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  : > "$stub/u/log"
  rc=0; out_mr7="$(run_u op-mr7-hang upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    MANIFEST_TRY_TIMEOUT=5 MANIFEST_TIMEOUT=30 \
    STUB_MANIFEST_DELAY_SECS=60 STUB_MANIFEST_CHECK_SERIAL=1 STUB_MANIFEST_TRACE="$stub/u/mf_trace" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_mr7" || grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "M-retry-7 (never answers): expected post_move_manifest_unreadable with pool closed! rc=$rc out=$out_mr7"
  fi
  mr7_tries="$(grep -c '^desktop-cell-1 ' "$stub/u/mf_trace" 2>/dev/null || echo 0)"
  if [ "$mr7_tries" -lt 3 ]; then
    fail "M-retry-7 (never answers): expected >= 3 desktop-cell-1 reads (1 preflight + >=2 post-move retries), got ${mr7_tries}"
  fi
  # 8: cell that always returns an HTTP error stays an error (fails closed, pool closed).
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_http.count" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out_mr8="$(run_u op-mr8-err upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_HTTP_ERR_N=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_mr8" || grep -q '/v1/admin/cells/register' "$stub/u/log"; then
    fail "M-retry-8 (persistent HTTP error): expected post_move_manifest_unreadable with pool closed! rc=$rc out=$out_mr8"
  fi
  # 9: preflight unreadable manifest stops before closing (pool untouched and open);
  #    post-move unreadable manifest writes exact summary to GITHUB_STEP_SUMMARY via invoke-pool-move.sh
  #    (no host/address/secret), and restore from that exact state succeeds without reading new-image manifest.
  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* "$stub/u/mf_fail.count" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
  echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
  : > "$stub/u/log"
  rc=0; out_mr9_pf="$(run_u op-mr9-pf upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_FAIL=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "flow_manifest_mismatch" <<<"$out_mr9_pf" || ! grep -q "was not touched and remains open" <<<"$out_mr9_pf" \
     || grep -q '/offline' "$stub/u/log" || [ "$(cat "$stub/u/status.desktop-cell-1")" != "active" ]; then
    fail "M-retry-9 (preflight unreadable): expected flow_manifest_mismatch with pool untouched and open! rc=$rc out=$out_mr9_pf"
  fi
  # Post-move unreadable -> then restore from exact state with RESTORE_MOVE_ID=op-mr9-post
  : > "$stub/u/log"
  rc=0; out_mr9_post="$(run_u op-mr9-post upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290001" \
    STUB_MANIFEST_FAIL_N=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_mr9_post"; then
    fail "M-retry-9 (post-move setup): expected post_move_manifest_unreadable! rc=$rc out=$out_mr9_post"
  fi
  # Wrong move id must still be refused from this state
  rc=0; out_mr9_wrong="$(run_u op-mr9-wrong restore RESTORE_MOVE_ID="wrong-id" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "restore_move_id_mismatch" <<<"$out_mr9_wrong"; then
    fail "M-retry-9 (wrong move id): expected restore_move_id_mismatch! rc=$rc out=$out_mr9_wrong"
  fi
  # Exact move id restores cleanly to sha-7b9904a and reopens pool
  rm -f "$stub/u/mf_fail.count"
  out_mr9_rest="$(run_u op-mr9-rest restore RESTORE_MOVE_ID="op-mr9-post" 2>&1)" || fail "M-retry-9 (restore from unreadable manifest state) failed: $out_mr9_rest"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-7b9904a$' <<<"$out_mr9_rest" || fail "M-retry-9 restore missing POOL_MOVE_DONE: $out_mr9_rest"
  # Verify invoke-pool-move.sh copies POOL_MOVE_SUMMARY_BEGIN..END into GITHUB_STEP_SUMMARY on failure without secrets/hosts
  mkdir -p "$stub/u/mr9-inv"
  cat > "$stub/u/mr9-inv/ssh" <<'STUB'
#!/usr/bin/env bash
if [[ "$*" == *"run-pool-move-remote.sh"* ]]; then
  cat >/dev/null
  cat <<'OUT'
POOL_MOVE_SUMMARY_BEGIN
### Pool move stopped: `post_move_manifest_unreadable`

- Cell: `desktop-cell-1`
- Status: pool `desktop` is still closed; nothing was lost (database backup for move `op-mr9-sum` is intact).
- Next step: run workflow "Deploy Hetzner Docker Compose" (.github/workflows/deploy-hetzner.yml) with pool_upgrade_action=restore, pool_upgrade_pool=desktop, pool_upgrade_image_tag= (empty; restores saved tag sha-7b9904a), pool_upgrade_restore_move_id=op-mr9-sum
POOL_MOVE_SUMMARY_END
::error::post_move_manifest_unreadable
OUT
  exit 1
fi
exit 0
STUB
  cat > "$stub/u/mr9-inv/scp" <<'STUB'
#!/usr/bin/env bash
exit 0
STUB
  chmod +x "$stub/u/mr9-inv/ssh" "$stub/u/mr9-inv/scp"
  mr9_sum="$stub/u/mr9-inv/summary.md"
  : > "$mr9_sum"
  rc=0; ADMIN_TOKEN="super-secret-admin-tok" RUN_ATTEMPT="1" GITHUB_STEP_SUMMARY="$mr9_sum" \
    SSH_BIN="$stub/u/mr9-inv/ssh" SCP_BIN="$stub/u/mr9-inv/scp" \
    bash "$invoke" "op-mr9-sum" upgrade desktop "sha-7b9904a" 0 "deploy@10.20.30.40" 22 "$stub/u/mr9-inv" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" "$mr9_sum" \
     || ! grep -q "pool_upgrade_restore_move_id=op-mr9-sum" "$mr9_sum" \
     || grep -qE 'super-secret-admin-tok|10\.20\.30\.40|POOL_MOVE_SUMMARY_' "$mr9_sum"; then
    fail "M-retry-9 (GITHUB_STEP_SUMMARY): summary missing text or leaked secret/host! rc=$rc sum=$(cat "$mr9_sum")"
  fi
  rm -f "$stub/u/mf_http.count" "$stub/u/mf_trace" "$stub/u/mf_fail.count"
  echo "PASS group: Manifest retries (M-retry-1..9)"

  fi

  # F1-F27: the cells must hold the list the store has now; the printed next step fits the phase and works.
  f_reset() {
    rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/state/flows-desktop-"* \
      "$stub/u/mf_fail.count" "$stub/u/mf_behind.count" "$stub/u/cell_state."* "$stub/u/running_img."* "$stub/u/studio_off" \
      "$stub/u/removed."* "$stub/u/stopped."* "$stub/u/no_db_volume" "$stub/u/db_id" "$stub/u/two_dbs" "$stub/u/tag."* "$stub/u/old_db."* "$stub/u/started."* "$stub/u/late.count" \
      "$stub/u/db_mount" "$stub/u/data_id."* "$stub/u/no_volume."*
    printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/u/.env"
    echo "active" > "$stub/u/status.desktop-cell-1"; echo "active" > "$stub/u/status.desktop-cell-2"
    : > "$stub/u/log"
  }
  f_closed() { [ "$(cat "$stub/u/status.desktop-cell-1")" != "active" ] && [ "$(cat "$stub/u/status.desktop-cell-2")" != "active" ] && ! grep -q '/v1/admin/cells/register' "$stub/u/log"; }
  F_NEW="ghcr.io/tam-ma/tamma-elsa:sha-e290001"
  # The store's list 6 switches hold-notes off while the cells still hold list 5.
  f_idx6="$(python3 -c '
import base64, json
payload = {"schema":"tamma.flow-index.v1","target":"brain","channel":"production","seq":6,"commit":"0000000","flows":{
    "hold-notes":{"enabled":False,"active":"1.0.0","versions":{"1.0.0":{"path":"flows/hold-notes/1.0.0.json","sha256":"a"*64,"size":100,"requires":{"engine":">=1"}}}}}}
print(json.dumps({"schema":"tamma.signed-flow-index.v1","payload":base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("="),"signatures":[]}))
')"
  if [ "$part" != open-runs ]; then
  # F1: upgrade: refused with the pool closed; the printed step (repeat the upgrade) finishes once the cells hold list 6.
  f_reset
  rc=0; out_f1="$(run_u op-f1 upgrade TARGET_IMAGE="$F_NEW" MANIFEST_RETRY_INTERVAL=120 STUB_POST_INDEX_JSON="$f_idx6" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_behind" <<<"$out_f1" || ! grep -q "cell-1 seq=5, cell-2 seq=5, current list seq=6" <<<"$out_f1" \
     || ! grep -q '^- Next step: .*pool_upgrade_action=upgrade, pool_upgrade_pool=desktop, pool_upgrade_image_tag=sha-e290001$' <<<"$out_f1" \
     || ! grep -q '^- If it stops here again: go back.*pool_upgrade_restore_move_id=op-f1$' <<<"$out_f1" || ! f_closed; then
    fail "F1 (cells hold an older list): expected post_move_flows_behind with pool closed! rc=$rc out=$out_f1"
  fi
  out_f1b="$(run_u op-f1b upgrade TARGET_IMAGE="$F_NEW" STUB_FLOW_SEQ=6 STUB_POST_INDEX_JSON="$f_idx6" 2>&1)" || fail "F1 (repeat with the current list) failed: $out_f1b"
  grep -q '^POOL_MOVE_DONE action=upgrade pool=desktop tag=sha-e290001$' <<<"$out_f1b" || fail "F1 repeat missing POOL_MOVE_DONE: $out_f1b"
  #     Time that runs out while the store is read again does not hide that the cells are behind.
  f_reset; rm -f "$stub/u/post_index_read" "$stub/u/post_index_slow"
  rc=0; out_f1c="$(run_u op-f1c upgrade TARGET_IMAGE="$F_NEW" MANIFEST_TIMEOUT=30 STUB_FLOW_SEQ=6 STUB_MANIFEST_BEHIND_N=1 STUB_POST_INDEX_JSON="$f_idx6" STUB_POST_INDEX_SLOW=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_behind" <<<"$out_f1c" || grep -q "post_move_index_unreadable" <<<"$out_f1c" || ! f_closed || [ ! -f "$stub/u/post_index_slow" ]; then
    fail "F1 (time runs out in the second round): expected post_move_flows_behind with pool closed! rc=$rc out=$out_f1c"
  fi
  # F18: a flow switched on during the move: correct the list first, then the printed restore finishes.
  f_reset
  f18_idx="$(python3 -c '
import base64, json
v = lambda f, c: {"enabled": True, "active": "1.0.0", "versions": {"1.0.0": {"path": f"flows/{f}/1.0.0.json", "sha256": c * 64, "size": 100, "requires": {"engine": ">=1"}}}}
payload = {"schema":"tamma.flow-index.v1","target":"brain","channel":"production","seq":6,"commit":"0000000","flows":{"hold-notes": v("hold-notes","a"), "local-notes": v("local-notes","b")}}
print(json.dumps({"schema":"tamma.signed-flow-index.v1","payload":base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("="),"signatures":[]}))
')"
  f18_post="$(printf '{"manifest_version":1,"flow_store":{"channel":"production","seq":6},"flows":[{"flow_id":"hold-notes","version":"1.0.0","pools":["desktop"],"sha256":"%s"},{"flow_id":"local-notes","version":"1.0.0","pools":["desktop"],"sha256":"%s"}]}' "$(printf 'a%.0s' {1..64})" "$(printf 'b%.0s' {1..64})")"
  rc=0; out_f18="$(run_u op-f18 upgrade TARGET_IMAGE="$F_NEW" STUB_POST_INDEX_JSON="$f18_idx" STUB_POST_MANIFEST_JSON="$f18_post" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_changed" <<<"$out_f18" || ! f_closed \
     || ! grep -q '^- Next step: publish a flow list with a higher number .*as list 5, then .*pool_upgrade_action=restore, .*pool_upgrade_restore_move_id=op-f18$' <<<"$out_f18"; then
    fail "F18 (flow switched on during the move): expected the corrected list and the restore as next step! rc=$rc out=$out_f18"
  fi
  out_f18b="$(run_u op-f18b restore RESTORE_MOVE_ID=op-f18 STUB_FLOW_SEQ=7 2>&1)" || fail "F18 (printed step) failed: $out_f18b"
  grep -q '^POOL_MOVE_DONE action=restore ' <<<"$out_f18b" || fail "F18 printed step missing POOL_MOVE_DONE: $out_f18b"
  # F19: once a move has closed the pool, any later failure names the dispatch its state allows.
  f_reset
  rc=0; run_u op-f19 upgrade TARGET_IMAGE="$F_NEW" STUB_MANIFEST_FAIL_N=99 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q '^CELLS_STARTED=yes$' "$stub/u/state/move-desktop.env"; } || fail "F19 setup: expected new cells started"
  rm -f "$stub/u/mf_fail.count"
  rc=0; out_f19="$(run_u op-f19b upgrade TARGET_IMAGE="${F_NEW%1}2" PULL_TARGET=1 STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(pull_image)" <<<"$out_f19" || ! grep -q '^- Next step: .*pool_upgrade_action=restore, .*pool_upgrade_restore_move_id=op-f19$' <<<"$out_f19"; then
    fail "F19 (image not pulled while closed): expected the restore as next step! rc=$rc out=$out_f19"
  fi
  out_f19c="$(run_u op-f19c restore RESTORE_MOVE_ID=op-f19 2>&1)" || fail "F19 (printed step) failed: $out_f19c"
  # F20: which list numbers let the old cells open again; every number seen counts (cell 1, cell 2, store, wanted).
  #      The newest reading of each cell counts, also when the store took the rest of the time; what the end of the
  #      wait cut off does not count against what the round before it read.
  f20="$(bash -c '
    eval "$(sed -n "/^old_cells_hold_current_list()/,/^}/p;/^raise_flow_seq()/,/^}/p;/^within_deadline()/,/^}/p" "$1")"
    sleep() { SECONDS=$((SECONDS + $1)); }
    CMD_TIMEOUT=30 GO_BACK_LIST_WAIT=30 FLOW_CHANNEL=production DB_CID=x POOL=desktop CELL1=c1 CELL2=c2 MOVE_FILE=/nonexistent
    read_cell_flows() { if [ "$1" = c1 ]; then echo "production $C1"; else echo "production $C2"; fi; }
    fetch_flow_index() { [ "$STORE" != none ]; }
    flow_index_seq() { echo "$STORE"; }
    for t in "5 5 none" "6 6 none" "6 5 none" "5 5 6" "6 6 6" "6 6 5"; do
      read -r C1 C2 STORE <<<"$t"; FLOW_SEQ=5
      if old_cells_hold_current_list 2>/dev/null; then echo "$t open"; else echo "$t closed $FLOW_SEQ"; fi
    done
    # The first round reads 5 and 5, the second one what is named here, and then the store takes the rest of the time.
    read_cell_flows() { if [ "$SECONDS" -lt 2 ]; then echo "production 5"; elif [ "${!1}" != none ]; then echo "production ${!1}"; else return 1; fi; }
    fetch_flow_index() { if [ "$SECONDS" -ge 2 ]; then SECONDS=$((SECONDS + 40)); fi; return 1; }
    for t in "5 5" "4 5" "4 none" "none 4" "none none"; do
      read -r c1 c2 <<<"$t"; FLOW_SEQ=5 SECONDS=0
      if old_cells_hold_current_list 2>/dev/null; then echo "then $t open"; else echo "then $t closed"; fi
    done' _ "$upgrade" 2>&1)"
  [ "$f20" = "$(printf '5 5 none open\n6 6 none open\n6 5 none closed 6\n5 5 6 closed 6\n6 6 6 open\n6 6 5 closed 6\nthen 5 5 open\nthen 4 5 closed\nthen 4 none closed\nthen none 4 closed\nthen none none open')" ] || fail "F20 (list numbers): got: $f20"
  # F21: a newer list that only the check of the unfinished runs has read counts as well.
  f_reset
  rc=0; out_f21="$(run_u op-f21 upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_UNEXP_SEQ=6 STUB_POST_INDEX_FAIL=1 GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "needed: 6); not opening" <<<"$out_f21" || ! f_closed; then
    fail "F21 (list seen by the check of unfinished runs): expected the pool to stay closed! rc=$rc out=$out_f21"
  fi
  # F22: a store that answers with an older list than one seen before (by F21) does not open the pool.
  rc=0; out_f22="$(run_u op-f22 upgrade TARGET_IMAGE="$F_NEW" MANIFEST_RETRY_INTERVAL=120 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_behind" <<<"$out_f22" || ! grep -q "list 6 was seen before" <<<"$out_f22" || ! f_closed; then
    fail "F22 (store went back to an older list): expected post_move_flows_behind with pool closed! rc=$rc out=$out_f22"
  fi
  grep -q '^- Next step: publish a flow list with a number above 6, then .*pool_upgrade_action=upgrade' <<<"$out_f22" || fail "F22: expected the newer list as next step: $out_f22"
  # F21b: and so does a newer list that reached the store and the cells right before the lists were compared.
  f_reset
  f_man6="$(printf '{"manifest_version":1,"flow_store":{"channel":"production","seq":6},"flows":[{"flow_id":"hold-notes","version":"1.0.0","pools":["desktop","saas"],"sha256":"%s"}]}' "$(printf 'a%.0s' {1..64})")"
  rc=0; out_f21b="$(run_u op-f21b reset_empty TARGET_IMAGE="$F_NEW" STUB_FLOW_INDEX_JSON="$f_idx6" STUB_MANIFEST_JSON="$f_man6" STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=1 \
    STUB_POST_INDEX_FAIL=1 GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out_f21b" || ! grep -q "needed: 6); not opening" <<<"$out_f21b" || ! f_closed; then
    fail "F21b (list seen by the comparison before closing): expected the pool to stay closed! rc=$rc out=$out_f21b"
  fi
  # F28: a newer list that only the manifests name still counts at the next attempt, when all five readings are older.
  f_reset
  rc=0; out_f28="$(run_u op-f28 upgrade TARGET_IMAGE="$F_NEW" MANIFEST_RETRY_INTERVAL=120 STUB_POST_MANIFEST_JSON="$f_man6" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^FLOW_SEQ=6$' "$stub/u/state/move-desktop.env" || ! f_closed; then
    fail "F28 (list 6 only in the manifests): expected the number kept and the pool closed! rc=$rc out=$out_f28"
  fi
  rc=0; out_f28="$(run_u op-f28b upgrade TARGET_IMAGE="$F_NEW" MANIFEST_RETRY_INTERVAL=120 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "list 6 was seen before" <<<"$out_f28" || ! f_closed; then fail "F28 (everything reads 5 again): expected the pool to stay closed! rc=$rc out=$out_f28"; fi
  # F23: the number of a list for another channel does not count.
  f_reset
  f23_idx="$(F_IDX="$f_idx6" python3 -c '
import base64, json, os
e = json.loads(os.environ["F_IDX"]); p = e["payload"]
d = json.loads(base64.urlsafe_b64decode(p + "=" * (-len(p) % 4))); d["channel"] = "other"; d["seq"] = 9999999
e["payload"] = base64.urlsafe_b64encode(json.dumps(d).encode()).decode().rstrip("="); print(json.dumps(e))')"
  rc=0; out_f23="$(run_u op-f23 upgrade TARGET_IMAGE="$F_NEW" STUB_POST_INDEX_JSON="$f23_idx" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_index_unreadable" <<<"$out_f23" || ! grep -q '^FLOW_SEQ=5$' "$stub/u/state/move-desktop.env" || ! f_closed; then
    fail "F23 (list of another channel): expected post_move_index_unreadable and the number kept! rc=$rc out=$out_f23"
  fi
  # F24: the last look before opening counts as well.
  f24="$(bash -c '
    eval "$(sed -n "/^list_still_current()/,/^}/p;/^raise_flow_seq()/,/^}/p" "$1")"
    within_deadline() { shift; "$@"; }; fetch_flow_index() { :; }; flow_index_seq() { echo 6; }; read_cell_flows() { echo "production 5"; }
    LIST_END=9 VERIFIED_LIST="production 5" CELL1=a CELL2=b FLOW_SEQ=5 MOVE_FILE=/nonexistent
    list_still_current || echo "again $FLOW_SEQ"' _ "$upgrade" 2>&1)"
  [ "$f24" = "again 6" ] || fail "F24 (last look): got: $f24"
  # F25: after a failed going back (no closing time in the move file) a later early failure still names the dispatch.
  f_reset
  rc=0; run_u op-f25 upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q "^CLOSED_AT=''$" "$stub/u/state/move-desktop.env"; } || fail "F25 setup: expected a failed going back: $(cat "$stub/u/state/move-desktop.env")"
  rc=0; out_f25="$(run_u op-f25b upgrade TARGET_IMAGE="$F_NEW" STUB_FOREIGN_DB_LOOKUP_FAILS=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(backup_check_failed)" <<<"$out_f25" || ! grep -q '^- Next step: repeat the upgrade: .*pool_upgrade_action=upgrade' <<<"$out_f25"; then
    fail "F25 (early failure after a failed going back): expected the upgrade as next step! rc=$rc out=$out_f25"
  fi
  # F26: a saved backup that is damaged: no dispatch leads out, the guide's manual way is named.
  f_reset
  rc=0; run_u op-f26 upgrade TARGET_IMAGE="$F_NEW" STUB_MANIFEST_FAIL_N=99 >/dev/null 2>&1 || rc=$?
  rm -f "$stub/u/mf_fail.count"
  f26_bak="$(sed -n 's/^BACKUP_FILE=//p' "$stub/u/state/move-desktop.env")"
  if [ -f "$f26_bak" ]; then echo damaged > "$f26_bak"; else fail "F26 setup: no saved backup"; fi
  rc=0; out_f26="$(run_u op-f26b restore RESTORE_MOVE_ID=op-f26 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q '^- Next step: .*Manual recovery when move state is lost' <<<"$out_f26" || grep -q '^- Next step: .*pool_upgrade_action=' <<<"$out_f26"; then
    fail "F26 (damaged backup): expected the manual way! rc=$rc out=$out_f26"
  fi
  # F27: a saved flow list that is there but damaged: the same, the pool stays closed.
  # One changed character of a file hash is enough; what was not touched is taken (here: nothing loaded at all).
  f27_check="$(sed -n '/^flow_snapshot_ok()/,/^}/p' "$upgrade")"
  f27_ok() { bash -c 'run_bounded() { shift; "$@"; }; CMD_TIMEOUT=30; eval "$1"; flow_snapshot_ok "$2"' _ "$f27_check" "$1"; }
  printf '{"channel":"production","seq":5,"pool":"desktop","enabled":{"other":true},"loaded":[]}\n' > "$stub/u/f27.json"; add_checksum "$stub/u/f27.json"
  f27_ok "$stub/u/f27.json" || fail "F27: a list with nothing loaded was not taken"
  rm -f "$stub/u/f27.json"
  for f27_bad in 'not json' 'one character'; do
    f_reset
    rc=0; run_u op-f27 upgrade TARGET_IMAGE="$F_NEW" STUB_UNHEALTHY=1 >/dev/null 2>&1 || rc=$?
    f27_file="$stub/u/state/flows-desktop-op-f27.json"
    f27_ok "$f27_file" || fail "F27 setup: the saved flow list is missing or not accepted"
    if [ "$f27_bad" = "not json" ]; then echo "$f27_bad" > "$f27_file"
    else sed -i.bak 's/"sha256": "./"sha256": "z/' "$f27_file"; rm -f "$f27_file.bak"; fi
    : > "$stub/u/log"
    rc=0; out_f27="$(run_u op-f27b upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "(post_move_flows_missing)" <<<"$out_f27" || ! f_closed \
       || ! grep -q '^- Next step: .*Manual recovery when move state is lost' <<<"$out_f27" || grep -q '^- Next step: .*pool_upgrade_action=' <<<"$out_f27"; then
      fail "F27 (damaged flow list: ${f27_bad}): expected the manual way with the pool closed! rc=$rc out=$out_f27"
    fi
  done
  # F2: a cell that takes the current list over within the time does not stop the move.
  f_reset
  out_f2="$(run_u op-f2 upgrade TARGET_IMAGE="$F_NEW" STUB_MANIFEST_BEHIND_N=1 2>&1)" || fail "F2 (list taken over in time) failed: $out_f2"
  if ! grep -q "cell-1 seq=4, cell-2 seq=5, current list seq=5" <<<"$out_f2" || ! grep -q '^POOL_MOVE_DONE action=upgrade ' <<<"$out_f2"; then
    fail "F2: expected one wait for the current list, then POOL_MOVE_DONE: $out_f2"
  fi
  # F3: a complete answer from a read that ended with an error does not count.
  f_reset
  rc=0; out_f3="$(run_u op-f3 upgrade TARGET_IMAGE="$F_NEW" STUB_MANIFEST_FULL_BUT_ERR=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_f3" || ! f_closed; then
    fail "F3 (read ended with an error): expected post_move_manifest_unreadable with pool closed! rc=$rc out=$out_f3"
  fi
  # F4: the restore of that move can't read the old cells either: repeat once (database not loaded again), then tell the coordinator.
  rm -f "$stub/u/mf_fail.count"; : > "$stub/u/log"
  rc=0; out_f4="$(run_u op-f4 restore RESTORE_MOVE_ID=op-f3 STUB_MANIFEST_FAIL_N=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_f4" || ! grep -q '^PHASE=db_done$' "$stub/u/state/move-desktop.env" \
     || ! grep -q '^- Next step: repeat the restore .*pool_upgrade_restore_move_id=op-f3$' <<<"$out_f4" \
     || ! grep -q '^- If it stops here again: do not repeat it a third time, and tell the coordinator\..*: restore, phase db_done, database work none, image sha256:stub-sha-7b9904a (sha-7b9904a)$' <<<"$out_f4" || ! f_closed; then
    fail "F4 (restore, manifest unreadable): expected the restore's own next step with pool closed! rc=$rc out=$out_f4"
  fi
  rm -f "$stub/u/mf_fail.count"; : > "$stub/u/log"
  rc=0; run_u op-f4b restore RESTORE_MOVE_ID=op-f3 STUB_MANIFEST_FAIL_N=99 >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] || grep -q 'DROP DATABASE\|^db_drop\|^db_load' "$stub/u/log" || ! f_closed; then
    fail "F4 (repeated restore): expected it to stop again without touching the database: $(cat "$stub/u/log")"
  fi
  rm -f "$stub/u/mf_fail.count"
  rc=0; out_f4c="$(run_u op-f4c upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(other_action)" <<<"$out_f4c" || ! f_closed; then fail "F4 (an upgrade after the restore): expected a refusal with the pool closed! rc=$rc out=$out_f4c"; fi
  out_f4d="$(run_u op-f4d restore RESTORE_MOVE_ID=op-f3 2>&1)" || fail "F4 (the restore once more, with a good answer) failed: $out_f4d"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-7b9904a$' <<<"$out_f4d" || fail "F4 missing POOL_MOVE_DONE: $out_f4d"
  # F5: once reopening has begun, the next step is never restore.
  f_reset
  rc=0; run_u op-f5 upgrade TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; } || fail "F5 setup: expected PHASE=reopening"
  rc=0; out_f5="$(run_u op-f5b upgrade TARGET_IMAGE="$F_NEW" STUB_MANIFEST_FAIL_N=99 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_manifest_unreadable" <<<"$out_f5" || grep -q 'pool_upgrade_action=restore' <<<"$out_f5" \
     || ! grep -q '^- Next step: .*pool_upgrade_action=upgrade, pool_upgrade_pool=desktop, pool_upgrade_image_tag=sha-e290001$' <<<"$out_f5"; then
    fail "F5 (reopening, manifest unreadable): expected upgrade as next step, never restore! rc=$rc out=$out_f5"
  fi
  rm -f "$stub/u/mf_fail.count"
  out_f5c="$(run_u op-f5c upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || fail "F5 (printed step) failed: $out_f5c"
  grep -q '^POOL_MOVE_DONE action=upgrade ' <<<"$out_f5c" || fail "F5 printed step missing POOL_MOVE_DONE: $out_f5c"
  # F6: a reset_empty interrupted while reopening finishes by itself (same tag, database untouched).
  #     Another tag and another action are refused.
  f_reset
  rc=0; run_u op-f6 reset_empty TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; } || fail "F6 setup: expected PHASE=reopening"
  : > "$stub/u/log"
  for f6_bad in reset_empty:other_image upgrade:other_action; do
    rc=0; out_f6r="$(run_u op-f6-other "${f6_bad%%:*}" TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290002" 2>&1)" || rc=$?
    { [ "$rc" -ne 0 ] && grep -q "(${f6_bad#*:})" <<<"$out_f6r"; } || fail "F6 (${f6_bad%%:*} with another tag): expected ${f6_bad#*:}! rc=$rc out=$out_f6r"
  done
  out_f6="$(run_u op-f6-2 reset_empty TARGET_IMAGE="$F_NEW" 2>&1)" || fail "F6 failed: $out_f6"
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-e290001$' <<<"$out_f6" || fail "F6 missing POOL_MOVE_DONE: $out_f6"
  if grep -q 'DROP DATABASE\|^db_drop\|^db_load' "$stub/u/log"; then fail "F6: the database was touched again"; fi
  # F7: going back by itself: the old cells open only with the store's list; a store that can't be read does not keep them closed.
  f_reset
  rc=0; out_f7="$(run_u op-f7 upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_POST_INDEX_JSON="$f_idx6" GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "do not hold the current flow list" <<<"$out_f7" || ! f_closed || ! grep -q '^CELLS_STARTED=no$' "$stub/u/state/move-desktop.env" \
     || ! grep -q '^- Next step: repeat the upgrade: .*pool_upgrade_action=upgrade, pool_upgrade_pool=desktop, pool_upgrade_image_tag=sha-e290001$' <<<"$out_f7"; then
    fail "F7 (going back with an older list): expected the pool to stay closed and the upgrade as next step! rc=$rc out=$out_f7"
  fi
  : > "$stub/u/log"
  out_f7b="$(run_u op-f7b upgrade TARGET_IMAGE="$F_NEW" STUB_FLOW_SEQ=6 STUB_POST_INDEX_JSON="$f_idx6" 2>&1)" || fail "F7 (printed step) failed: $out_f7b"
  grep -q '^POOL_MOVE_DONE action=upgrade ' <<<"$out_f7b" || fail "F7 printed step missing POOL_MOVE_DONE: $out_f7b"
  f_reset
  rc=0; out_f7c="$(run_u op-f7c upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_POST_INDEX_FAIL=1 GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "Flow list not checked" <<<"$out_f7c" || ! grep -q "is OPEN again on its old image" <<<"$out_f7c" || grep -q '^POOL_MOVE_SUMMARY_BEGIN$' <<<"$out_f7c"; then
    fail "F7 (going back, store unreadable): expected the pool open again with a warning! rc=$rc out=$out_f7c"
  fi
  # F8: reset_empty compares the loaded flows too, also when it is repeated.
  f_reset
  f8_post="$(printf '{"manifest_version":1,"flow_store":{"channel":"production","seq":5},"flows":[{"flow_id":"hold-notes","version":"1.0.0","pools":["desktop"],"sha256":"%s"},{"flow_id":"local-notes","version":"1.0.0","pools":["desktop"],"sha256":"%s"}]}' "$(printf 'a%.0s' {1..64})" "$(printf 'b%.0s' {1..64})")"
  for f8_try in 1 2; do
    : > "$stub/u/log"
    rc=0; out_f8="$(run_u "op-f8-${f8_try}" reset_empty TARGET_IMAGE="$F_NEW" STUB_POST_MANIFEST_JSON="$f8_post" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_changed" <<<"$out_f8" || ! f_closed; then
      fail "F8 (reset_empty, try ${f8_try}, a flow that was not loaded before): expected post_move_flows_changed with pool closed! rc=$rc out=$out_f8"
    fi
  done
  # F9: a list published after the comparison is compared as well; cells that lag behind it keep the pool closed.
  f_reset
  out_f9="$(run_u op-f9 upgrade TARGET_IMAGE="$F_NEW" STUB_SEQ_AFTER_PIN=6 2>&1)" || fail "F9 (new list, taken over) failed: $out_f9"
  if ! grep -q "comparing again" <<<"$out_f9" || ! grep -q '^POOL_MOVE_DONE action=upgrade ' <<<"$out_f9"; then
    fail "F9: expected a second comparison, then POOL_MOVE_DONE: $out_f9"
  fi
  f_reset
  rc=0; out_f9b="$(run_u op-f9b upgrade TARGET_IMAGE="$F_NEW" MANIFEST_RETRY_INTERVAL=120 STUB_SEQ_AFTER_PIN=6 STUB_FLOW_CELL2_SEQ=5 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "post_move_flows_behind" <<<"$out_f9b" || ! f_closed; then
    fail "F9 (cell 2 does not take the new list over): expected post_move_flows_behind with pool closed! rc=$rc out=$out_f9b"
  fi
  # F10: other failures of a closed pool name the one dispatch their state allows, and it works.
  f_reset
  rc=0; run_u op-f10 upgrade TARGET_IMAGE="$F_NEW" STUB_UNHEALTHY=1 >"$stub/u/f10.out" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(health_check)" "$stub/u/f10.out" || ! grep -q '^- Next step: .*pool_upgrade_action=restore, .*pool_upgrade_restore_move_id=op-f10$' "$stub/u/f10.out" || ! f_closed; then
    fail "F10 (new cells not healthy): expected the restore as next step! rc=$rc out=$(cat "$stub/u/f10.out")"
  fi
  rc=0; run_u op-f10b restore RESTORE_MOVE_ID=op-f10 STUB_DB_CREATE_FAILS=1 >"$stub/u/f10.out" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(db_create)" "$stub/u/f10.out" || ! grep -q '^DB_STATE=restore$' "$stub/u/state/move-desktop.env" \
     || ! grep -q '^- Next step: repeat the restore (its database work .*pool_upgrade_restore_move_id=op-f10$' "$stub/u/f10.out" || ! f_closed; then
    fail "F10 (database not created): expected the same restore as next step! rc=$rc out=$(cat "$stub/u/f10.out")"
  fi
  rc=0; run_u op-f10c restore RESTORE_MOVE_ID=op-f10 STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; } || fail "F10 setup: expected PHASE=reopening"
  rc=0; run_u op-f10d restore RESTORE_MOVE_ID=op-f10 STUB_UP_FAILS=1 >"$stub/u/f10.out" 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(start_cells)" "$stub/u/f10.out" || grep -q 'restore and reset_empty are refused' "$stub/u/f10.out" \
     || ! grep -q '^- Next step: repeat the restore .*pool_upgrade_restore_move_id=op-f10$' "$stub/u/f10.out"; then
    fail "F10 (start fails while a restore reopens): expected the same restore as next step! rc=$rc out=$(cat "$stub/u/f10.out")"
  fi
  # The old image started last here, so the open runs are its own: an upgrade does not take them along.
  : > "$stub/u/log"
  rc=0; out="$(run_u op-f10-open upgrade TARGET_IMAGE="$F_NEW" STUB_OPEN_RUNS=some 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out" || grep -qE '^compose (stop|up) ' "$stub/u/log" || ! grep -q '^MOVE_ACTION=restore$' "$stub/u/state/move-desktop.env"; then
    fail "F10 (last upgrade's image after a restore began to reopen, open runs): expected other_action and nothing changed! rc=$rc out=$out"
  fi
  : > "$stub/u/log"
  out_f10e="$(run_u op-f10e restore RESTORE_MOVE_ID=op-f10 2>&1)" || fail "F10 (printed step) failed: $out_f10e"
  grep -q '^POOL_MOVE_DONE action=restore pool=desktop tag=sha-7b9904a$' <<<"$out_f10e" || fail "F10 printed step missing POOL_MOVE_DONE: $out_f10e"
  if grep -q '^db_drop' "$stub/u/log"; then fail "F10 (printed step): the database was touched again"; fi
  # F11: an image in the environment does not reach Compose.
  f_reset
  out_f11="$(TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-0000000 TAMMA_ELSA_SERVER_IMAGE=other run_u op-f11 upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || fail "F11 failed: $out_f11"
  if ! grep -q '^up_env nonenonenone$' "$stub/u/log" || grep '^up_env ' "$stub/u/log" | grep -qv '^up_env nonenonenone$'; then
    fail "F11: Compose started the cells with an image from the environment: $(grep '^up_env ' "$stub/u/log")"
  fi
  # F12: a read that ends after the shared deadline does not count, and commands get only the time that is left.
  f12="$(bash -c '
    eval "$(sed -n "/^within_deadline()/,/^}/p;/^is_manifest()/,/^}/p;/^read_cell_manifest()/,/^}/p" "$1")"
    CMD_TIMEOUT=30 MANIFEST_TRY_TIMEOUT=30 MANIFEST_TIMEOUT=120 MANIFEST_RETRY_INTERVAL=1 DETAIL_LOG=/dev/null DC=(true)
    single_running_cid() { echo cid; }
    run_bounded() { if [ "$2" = true ]; then sleep 3; fi; echo "{\"flows\":[],\"flow_store\":{}}"; }
    show() { echo "limit=$CMD_TIMEOUT"; }
    if read_cell_manifest c "$((SECONDS + 1))" >/dev/null; then echo late-taken; else echo late-refused; fi
    unset SECONDS; SECONDS=0 # it stands still from here
    within_deadline "$((SECONDS + 5))" show; echo "after=$CMD_TIMEOUT"
    within_deadline "$SECONDS" show || echo expired' _ "$upgrade" 2>&1)"
  [ "$f12" = "$(printf 'late-refused\nlimit=5\nafter=30\nexpired')" ] || fail "F12 (shared deadline): got: $f12"
  # F13: a newer list that was seen once still counts when the store can't be read afterwards.
  f_reset; rm -f "$stub/u/post_index_read"
  rc=0; out_f13="$(run_u op-f13 upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_POST_INDEX_JSON="$f_idx6" STUB_POST_INDEX_ONCE=1 GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "store: 6, needed: 6); not opening" <<<"$out_f13" || ! f_closed; then
    fail "F13 (newer list seen, then store unreadable): expected the pool to stay closed! rc=$rc out=$out_f13"
  fi
  #      The next attempt still knows it, also when it can't read the store at all; then the printed step finishes.
  : > "$stub/u/log"
  rc=0; out_f13b="$(run_u op-f13b upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_POST_INDEX_FAIL=1 GO_BACK_LIST_WAIT=15 "$fast" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "store: unreadable, needed: 6); not opening" <<<"$out_f13b" || ! f_closed || ! grep -q '^FLOW_SEQ=6$' "$stub/u/state/move-desktop.env"; then
    fail "F13 (second attempt, store unreadable): expected the pool to stay closed! rc=$rc out=$out_f13b"
  fi
  out_f13c="$(run_u op-f13c upgrade TARGET_IMAGE="$F_NEW" STUB_FLOW_SEQ=6 STUB_POST_INDEX_JSON="$f_idx6" 2>&1)" || fail "F13 (printed step) failed: $out_f13c"
  grep -q '^POOL_MOVE_DONE action=upgrade ' <<<"$out_f13c" || fail "F13 printed step missing POOL_MOVE_DONE: $out_f13c"
  # F14: a reset whose closing can't be confirmed names its next step, on the server as well.
  f_reset
  echo "running true" > "$stub/u/cell_state.desktop-cell-1"; echo "running true" > "$stub/u/cell_state.desktop-cell-2"
  rc=0; out_f14="$(run_u op-f14 reset_empty TARGET_IMAGE="$F_NEW" STUB_READBACK_FAIL=1 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(close_pool)" <<<"$out_f14" || ! grep -q '^- Next step: open the pool again on its old image, with its database as it was: .*pool_upgrade_action=start_again, pool_upgrade_pool=desktop$' <<<"$out_f14" \
     || ! tail -n 3 "$stub/u/state/detail-desktop.log" | grep -q 'next action: Next step: open the pool again on its old image'; then
    fail "F14 (reset, closing not confirmed): expected its next step! rc=$rc out=$out_f14"
  fi
  # F15: a reset that was reopening finishes with the same tag even if its containers are gone.
  f_reset
  rc=0; run_u op-f15 reset_empty TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  { [ "$rc" -ne 0 ] && grep -q '^PHASE=reopening$' "$stub/u/state/move-desktop.env"; } || fail "F15 setup: expected PHASE=reopening"
  : > "$stub/u/no_containers"; rm -f "$stub/u/running_img."* "$stub/u/cell_state."*
  out_f15="$(run_u op-f15b reset_empty TARGET_IMAGE="$F_NEW" 2>&1)" || fail "F15 (containers gone) failed: $out_f15"
  grep -q '^POOL_MOVE_DONE action=reset_empty pool=desktop tag=sha-e290001$' <<<"$out_f15" || fail "F15 missing POOL_MOVE_DONE: $out_f15"
  rm -f "$stub/u/no_containers"
  # F16: a move begun by an older script version, without any saved flow list, is refused before anything changes.
  f_reset
  rc=0; run_u op-f16 upgrade TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 >/dev/null 2>&1 || rc=$?
  sed -i.bak '/^FLOW_CHANNEL=/d;/^FLOW_SEQ=/d' "$stub/u/state/move-desktop.env"; rm -f "$stub/u/state/move-desktop.env.bak" "$stub/u/state/flows-desktop-op-f16.json"
  cp "$stub/u/state/move-desktop.env" "$stub/u/f16.keep"; : > "$stub/u/log"
  rc=0; out_f16="$(run_u op-f16b upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || ! grep -q "(older_move_file)" <<<"$out_f16" || grep -qE '/v1/admin/cells/(offline|register)|^compose (up|stop)' "$stub/u/log" || ! cmp -s "$stub/u/f16.keep" "$stub/u/state/move-desktop.env"; then
    fail "F16 (older move file): expected a refusal with nothing changed! rc=$rc out=$out_f16"
  fi
  # F17: a repeated comparison keeps the first one's limit; further compose files are refused in production only.
  f17="$(bash -c '
    eval "$(sed -n "/^within_deadline()/,/^}/p;/^verify_post_move_flows()/,/^}/p;/^raise_flow_seq()/,/^}/p;/^manifest_seq()/,/^}/p;/^refuse_extra_compose_files()/,/^}/p" "$1")"
    CMD_TIMEOUT=30 MANIFEST_TIMEOUT=50 MANIFEST_RETRY_INTERVAL=1 MOVE_ACTION=upgrade PHASE="" POOL=desktop MOVE_ID=m CELL1=a CELL2=b FLOW_CHANNEL=production LIST_END="" POST_FLOWS_OUT="" STATE_DIR="$2"
    : > "$2/flows-desktop-m.json"
    flow_snapshot_ok() { :; }
    read_cell_flows() { echo "production 5"; }; fetch_flow_index() { :; }; flow_index_seq() { echo 5; }; compare_post_move_flows() { :; }
    read_cell_manifest() { echo "$2" >> "$STATE_DIR/f17.ends"; CELL_MANIFEST_RAW="{}"; }
    verify_post_move_flows; SECONDS=$((SECONDS + 20)); verify_post_move_flows
    sort -u "$STATE_DIR/f17.ends" | wc -l | tr -d " "
    COMPOSE_DIR=x EXTRA_COMPOSE_FILES=other.yml
    is_prod_path() { return 1; }; ( refuse_extra_compose_files ) && echo rehearsal-ok
    is_prod_path() { return 0; }; ( refuse_extra_compose_files ) 2>/dev/null || echo production-refused' _ "$upgrade" "$stub/u/state" 2>&1)"
  rm -f "$stub/u/state/f17.ends" "$stub/u/state/flows-desktop-m.json"
  [ "$f17" = "$(printf '1\nrehearsal-ok\nproduction-refused')" ] || fail "F17: got: $f17"
  rm -f "$stub/u/mf_fail.count" "$stub/u/mf_behind.count" "$stub/u/f10.out" "$stub/u/f16.keep" "$stub/u/post_index_read" "$stub/u/state/move-desktop.env"
  echo "PASS group: current list and next steps (F1-F27)"
  fi
  rm -f "$stub/u/state/flows-desktop-"* "$stub/u/state/elsa-desktop-"*

  if [ "$part" != moves ]; then
  # O: the engine moves only when no run is open, and a refused move always leaves one step that opens the
  # pool. Every case has its own copy of the stub folder; four run at a time.
  O_NEXT="ghcr.io/tam-ma/tamma-elsa:sha-e300001"
  o_kept() { grep -E '^(MOVE_ACTION|NEW_IMAGE|NEW_IMAGE_ID|NEW_RESUME|PHASE|DB_STATE|CELLS_STARTED)=' "$stub/u/state/move-desktop.env" 2>/dev/null || echo "no move file"; }
  o_open() { [ "$(cat "$stub/u/status.desktop-cell-1" "$stub/u/status.desktop-cell-2" | sort -u)" = "active" ] && [ ! -f "$stub/u/state/move-desktop.env" ]; }
  # Dispatches exactly what the last "Next step" line of $1 names; further arguments go to run_u.
  o_step() {
    local line act tag mid args=()
    line="$(grep '^- Next step: ' <<<"$1" | tail -n1)"; shift
    act="$(sed -n 's/.*pool_upgrade_action=\([a-z_]*\),.*/\1/p' <<<"$line")"
    tag="$(sed -n 's/.*pool_upgrade_image_tag=\(sha-[0-9a-f]*\).*/\1/p' <<<"$line")"
    mid="$(sed -n 's/.*pool_upgrade_restore_move_id=\([A-Za-z0-9._-]*\).*/\1/p' <<<"$line")"
    if [ "$act" = "restore" ] && [ -n "$mid" ]; then args=(RESTORE_MOVE_ID="$mid")
    elif [ "$act" = "start_again" ]; then args=()
    elif [ -n "$act" ] && [ -n "$tag" ]; then args=(TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:$tag")
    else echo "no next step was printed"; return 98; fi
    if [[ "$line" == *pool_upgrade_accept_unclean_stop=true* ]]; then args+=(ACCEPT_UNCLEAN_STOP=1); fi
    if [[ "$line" == *pool_upgrade_accept_unexpected_runs=true* ]]; then args+=(ACCEPT_UNEXPECTED_RUNS=1); fi
    : > "$stub/u/log"
    run_u op-o-step "$act" "${args[@]}" "$@" 2>&1
  }
  # A finished move to $F_NEW, as every pool has one behind it. s_gone removes cells of it, s_stop stops them.
  s_done() {
    f_reset
    local out
    out="$(run_u op-s upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || { fail "start_again setup: the move before it failed: $out"; return 0; }
    : > "$stub/u/log"
  }
  s_gone() { local c; for c in "$@"; do touch "$stub/u/removed.$c"; rm -f "$stub/u/running_img.$c" "$stub/u/cell_state.$c"; done; }
  s_stop() { local c; for c in "$@"; do echo "exited false" > "$stub/u/cell_state.$c"; done; }
  # A move that stops in the state $1 (action/phase/database work/cells started) names; its last output is in o_out.
  o_arrive() {
    local want="$1" got file="$stub/o.out.${#FUNCNAME[@]}"
    f_reset
    case "$want" in
      upgrade///no)          run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some STUB_GOBACK_UP_FAILS=1 ;;
      upgrade///yes)         run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_UNHEALTHY=1 ;;
      restore///no)          run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_OLD_IMAGE_LATE_GONE=1; run_u op-o2 restore RESTORE_MOVE_ID=op-o STUB_UNCLEAN=1 ;;
      restore///yes)         o_arrive upgrade///yes; run_u op-o2 restore RESTORE_MOVE_ID=op-o STUB_UNCLEAN=1 ;;
      reset_empty///no)      run_u op-o reset_empty TARGET_IMAGE="$F_NEW" STUB_DUMP_FAILS=1 STUB_GOBACK_UP_FAILS=1 ;;
      restore//restore/no)   o_arrive restore///no; run_u op-o3 restore RESTORE_MOVE_ID=op-o STUB_DB_CREATE_FAILS=1 ;;
      restore//restore/yes)  o_arrive upgrade///yes; run_u op-o2 restore RESTORE_MOVE_ID=op-o STUB_DB_CREATE_FAILS=1 ;;
      reset_empty//reset_empty/no) run_u op-o reset_empty TARGET_IMAGE="$F_NEW" STUB_DB_CREATE_FAILS=1 ;;
      restore/db_done//no)   o_arrive restore///no; run_u op-o3 restore RESTORE_MOVE_ID=op-o STUB_FAIL_CELLS_STARTED_WRITE=1 ;;
      reset_empty/db_done//no) run_u op-o reset_empty TARGET_IMAGE="$F_NEW" STUB_FAIL_CELLS_STARTED_WRITE=1 ;;
      restore/db_done//yes)  o_arrive upgrade///yes; run_u op-o2 restore RESTORE_MOVE_ID=op-o STUB_UNHEALTHY=1 ;;
      reset_empty/db_done//yes) run_u op-o reset_empty TARGET_IMAGE="$F_NEW" STUB_UNHEALTHY=1 ;;
      upgrade/reopening//yes) run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 ;;
      restore/reopening//yes) o_arrive upgrade///yes; run_u op-o2 restore RESTORE_MOVE_ID=op-o STUB_HALF_REOPEN=1 ;;
      reset_empty/reopening//yes) run_u op-o reset_empty TARGET_IMAGE="$F_NEW" STUB_HALF_REOPEN=1 ;;
      upgrade/fix_forward//yes) o_arrive upgrade/reopening//yes; run_u op-o2 upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-e290002" STUB_UNHEALTHY=1 ;;
      start_again///no)      s_done; s_gone desktop-cell-1 desktop-cell-2; run_u op-o start_again STUB_GOBACK_UP_FAILS=1 ;;
      *) fail "no way to arrive at $want"; return 0 ;;
    esac > "$file" 2>&1 || true
    o_out="$(cat "$file")"
    # shellcheck disable=SC1091
    got="$(. "$stub/u/state/move-desktop.env" 2>/dev/null && echo "$MOVE_ACTION/$PHASE/$DB_STATE/$CELLS_STARTED")" || got="no move file"
    [ "$got" = "$want" ] || fail "arriving at $want ended at $got: $o_out"
    : > "$stub/u/log"
  }

  # O1: another image is only a candidate until it has passed the deciding check: refused there, or killed
  # before it, the move file still names what opens the pool.
  o_takeover() {
    local from="$1" keep out rc job
    o_arrive "$from"; keep="$(o_kept)"
    rc=0; out="$(run_u op-o-late upgrade TARGET_IMAGE="$O_NEXT" STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || ! grep -q '^compose stop ' "$stub/u/log"; then fail "O1 ($from): a run seen after closing did not stop the other image: $out"; fi
    [ "$(o_kept)" = "$keep" ] || fail "O1 ($from): the refused image replaced what the move file names: $(o_kept)"
    out="$(o_step "$out" STUB_OPEN_RUNS=some)" || fail "O1 ($from): the printed step failed: $out"
    o_open || fail "O1 ($from): the printed step did not open the pool: $out"
    o_arrive "$from"
    rm -f "$stub/o.marker"
    ( run_u op-o-kill upgrade TARGET_IMAGE="$O_NEXT" TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/o.marker" >/dev/null 2>&1 ) & job=$!
    kill_move upgrade "$stub/o.marker" "$job"
    [ "$(o_kept)" = "$keep" ] || fail "O1 ($from): a kill before the deciding check left another image in the move file: $(o_kept)"
  }

  # O1b: the same for a restore that takes over a reset_empty before anything has reopened: killed before its
  # database work, the move file still names the reset, and the restore goes on from there.
  o_restore_over() {
    local keep out job
    o_arrive reset_empty/db_done//yes; keep="$(o_kept)"
    rm -f "$stub/o.marker"
    ( run_u op-o-kill restore RESTORE_MOVE_ID=op-o TEST_KILL_AT=after_stop TEST_KILL_MARKER="$stub/o.marker" >/dev/null 2>&1 ) & job=$!
    kill_move restore "$stub/o.marker" "$job"
    [ "$(o_kept)" = "$keep" ] || fail "O1b: a kill before the database work left the restore in the move file: $(o_kept)"
    out="$(run_u op-o-again restore RESTORE_MOVE_ID=op-o 2>&1)" || fail "O1b: the restore did not go on: $out"
    if ! o_open || ! grep -q '^db_restore$' "$stub/u/log"; then fail "O1b: the backup was not loaded, or the pool is not open: $out"; fi
  }

  # O2: what the stopped cells still had to write counts, too: their database sessions end before the count.
  o_sessions() {
    local from="$1" tag="$2" out rc order
    if [ "$from" = "fresh" ]; then f_reset; else o_arrive "$from"; fi
    rc=0; out="$(run_u op-o-sess upgrade TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:$tag" STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=sessions 2>&1)" || rc=$?
    order="$(sed -nE 's#.*/v1/admin/cells/offline.*#closed#p; s/^compose stop .*-cell-1.*/stopped/p; s/^db_terminate_sessions$/cleared/p; s/^db_open_runs$/counted/p' "$stub/u/log" | uniq | head -n5 | tr '\n' ' ')"
    if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || [ "$order" != "counted closed stopped cleared counted " ]; then fail "O2 ($from): a late write was not counted (order: $order): $out"; fi
    if grep '^compose up ' "$stub/u/log" | grep -qv -- '--no-recreate'; then fail "O2 ($from): new cells were started"; fi
  }

  # O3: a missing table is never "no run".
  o_missing() {
    local from out rc
    for from in fresh upgrade/reopening//yes; do
      if [ "$from" = "fresh" ]; then f_reset; else o_arrive "$from"; fi
      rc=0; out="$(run_u op-o-miss upgrade TARGET_IMAGE="$O_NEXT" ACCEPT_UNEXPECTED_RUNS=1 STUB_OPEN_RUNS=missing 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || grep -qE '^compose (stop|up) ' "$stub/u/log"; then fail "O3 ($from): a missing table counted as no run: $out"; fi
    done
  }

  # O4: a reset_empty deletes only after a backup was made and read back in this very move, and nothing it prints
  # before that leads to a deletion.
  o_reset_back() {
    local out rc
    f_reset
    out="$(run_u op-o-rb reset_empty TARGET_IMAGE="$F_NEW" 2>&1)" || fail "O4: the reset failed: $out"
    [ "$(grep -oE '^db_(dump|restore_verify|drop)$' "$stub/u/log" | uniq | tail -n3 | tr '\n' ' ')" = "db_dump db_restore_verify db_drop " ] || fail "O4: the database was not emptied right after its backup was read back: $(grep '^db_' "$stub/u/log" | uniq | tr '\n' ' ')"
    for bad in STUB_DUMP_FAILS=1 STUB_VERIFY_RC=1; do
      f_reset
      rc=0; out="$(run_u op-o-rb2 reset_empty TARGET_IMAGE="$F_NEW" "$bad" 2>&1)" || rc=$?
      [ "$rc" -ne 0 ] || fail "O4: a failed backup ($bad) did not stop the reset_empty"
      went_back "O4 (reset_empty without a backup, $bad)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
      if grep -q '^db_drop$' "$stub/u/log"; then fail "O4: the database was dropped ($bad)"; fi
    done
    # Interrupted after stopping, then an upgrade that would fail, then the printed step: nothing is deleted.
    o_arrive reset_empty///no
    rc=0; out="$(run_u op-o-m4 upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_REGISTRY_DOWN=1 STUB_GOBACK_UP_FAILS=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out" || grep -qE '^(compose (stop|up)|docker_pull|db_drop)' "$stub/u/log"; then fail "O4: another action was not refused with nothing touched: $out"; fi
    cp "$stub/u/log" "$stub/o4.log"
    out="$(o_step "$out")" || fail "O4: the printed step failed: $out"
    o_open || fail "O4: the printed step did not open the pool: $out"
    if cat "$stub/o4.log" "$stub/u/log" | grep -qE '^db_(drop|restore)$'; then fail "O4: the database was emptied or loaded"; fi
    [ "$(cat "$stub/u/running_img.desktop-cell-"[12] | sort -u)" = "sha256:stub-sha-7b9904a" ] || fail "O4: the cells do not have the old image"
    # Database work that is noted without a backup of this move: nothing is deleted, and no reset is named.
    o_arrive reset_empty//reset_empty/no
    sed -i.bak "s/^BACKUP_FILE=.*/BACKUP_FILE=''/;s/^BACKUP_SHA256=.*/BACKUP_SHA256=''/" "$stub/u/state/move-desktop.env"; rm -f "$stub/u/state/move-desktop.env.bak"
    rc=0; out="$(run_u op-o-nb1 upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out" || ! grep -q "Next step: tell the coordinator" <<<"$out" || grep -q 'pool_upgrade_action=reset_empty' <<<"$out"; then
      fail "O4: a reset without its backup was named as the next step: $out"
    fi
    rc=0; out="$(run_u op-o-nb reset_empty TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (backup_verify)" <<<"$out" || grep -qE '^db_(drop|dump)$' "$stub/u/log" || grep -q 'pool_upgrade_action=reset_empty' <<<"$out"; then
      fail "O4: database work without a backup of this move went on: $out"
    fi
  }

  # O5: a command that failed has no answer, whatever it printed.
  o_failed_read() {
    local late out rc
    for late in 0 1; do
      f_reset
      rc=0; out="$(run_u op-o-read upgrade TARGET_IMAGE="$F_NEW" STUB_OPEN_RUNS=none STUB_OPEN_RUNS_RC=1 STUB_OPEN_RUNS_LATE="$late" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q '^open runs: desktop unknown$' <<<"$out" || ! grep -q "failed (open_runs)" <<<"$out"; then fail "O5 (late=$late): a failed read counted as an answer: $out"; fi
      o_open || fail "O5 (late=$late): the pool is not open: $out"
    done
  }

  # O6: the tag names another image by now. While the recorded one is on the host, the saved action and tag mean that
  # one and open the pool, whatever is pulled; without it the new image has to pass the deciding check like any other.
  o_moved_tag() {
    local from="$1" tag="$F_NEW" act="${1%%/*}" id key keep out rc
    if [ "$from" = "upgrade/fix_forward//yes" ]; then tag="ghcr.io/tam-ma/tamma-elsa:sha-e290002"; fi
    key="$(tr '/:@' '___' <<<"$tag")"
    o_arrive "$from"; keep="$(o_kept)"; id="$(sed -n 's/^NEW_IMAGE_ID=//p' <<<"$keep")"
    cp -pR "$stub/u" "$stub/u.keep"
    o_on_recorded() {
      o_open || { fail "O6 ($from, $1): the pool is not open: $2"; return 0; }
      if [ "$(cat "$stub/u/running_img.desktop-cell-"[12] | sort -u)" != "$id" ] || { [ -f "$stub/u/tag.$key" ] && [ "$(cat "$stub/u/tag.$key")" != "$id" ]; }; then
        fail "O6 ($from, $1): the cells or the tag do not have the recorded image"
      fi
    }
    out="$(run_u op-o-tag "$act" TARGET_IMAGE="$tag" PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=1 2>&1)" || true
    if ! o_open; then out="$(o_step "$out" PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved STUB_OPEN_RUNS=some)" || true; fi
    o_on_recorded "same tag" "$out"
    # Moved already, and another image was refused in between.
    rm -rf "$stub/u"; cp -pR "$stub/u.keep" "$stub/u"; echo "sha256:stub-moved" > "$stub/u/tag.$key"
    rc=0; out="$(run_u op-o-late upgrade TARGET_IMAGE="$O_NEXT" PULL_TARGET=1 STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed ($([ "$act" = upgrade ] && echo open_runs || echo other_action))" <<<"$out"; then fail "O6 ($from): a run seen after closing did not stop the other image: $out"; fi
    out="$(o_step "$out" PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved STUB_OPEN_RUNS=some)" || true
    o_on_recorded "printed step" "$out"
    if [ "$act" = "upgrade" ]; then
      # Gone from the host with the cells: the tag of a cell that is there would not be pulled again.
      rm -rf "$stub/u"; cp -pR "$stub/u.keep" "$stub/u"; : > "$stub/u/tag.$(tr ':' '_' <<<"$id")"; : > "$stub/u/tag.$key"; s_gone desktop-cell-1 desktop-cell-2
      rc=0; out="$(run_u op-o-gone upgrade TARGET_IMAGE="$tag" PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved STUB_OPEN_RUNS=some STUB_OPEN_RUNS_LATE=1 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (open_runs)" <<<"$out" || [ "$(o_kept)" != "$keep" ]; then fail "O6 ($from): another image under the same tag passed with an open run: $out"; fi
    fi
  }

  # O7: what was off before the move is not switched on by going back, and what the move switched off is.
  o_before() {
    local out rc
    f_reset; echo "offline" > "$stub/u/status.desktop-cell-2"
    rc=0; out="$(run_u op-o-off upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "(preflight_gateway)" <<<"$out" || grep -qE '/offline|/register|^compose (stop|up) ' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
      fail "O7: a new move with an offline cell was not refused with nothing changed: $out"
    fi
    f_reset
    rc=0; out="$(run_u op-o-st upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=studio-desktop STUB_UNCLEAN=1 2>&1)" || rc=$?
    went_back "O7 (Studio)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    grep -q '^compose start studio-desktop$' "$stub/u/log" || fail "O7: the Studio this move stopped was not started again: $(grep '^compose ' "$stub/u/log")"
    grep -q '^compose stop -t 30 studio-desktop$' "$stub/u/log" || fail "O7: more was stopped than what was running: $(grep '^compose ' "$stub/u/log")"
    # The tunnel alone: Compose needs the Studio's profile for it, too.
    f_reset
    rc=0; out="$(run_u op-o-st8 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=cloudflared-studio-desktop STUB_UNCLEAN=1 2>&1)" || rc=$?
    went_back "O7 (tunnel)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    if [ -f "$stub/u/studio_off" ] || ! grep -q '^compose stop -t 30 cloudflared-studio-desktop$' "$stub/u/log" || grep -q 'Studio not started' <<<"$out"; then fail "O7: the tunnel was not stopped and started again: $out"; fi
    # Its labels say what it is, not its name: a renamed container is stopped as well.
    f_reset
    rc=0; out="$(run_u op-o-st10 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=cloudflared-studio-desktop STUB_STUDIO_RENAMED=1 STUB_UNCLEAN=1 2>&1)" || rc=$?
    grep -q '^compose stop -t 30 cloudflared-studio-desktop$' "$stub/u/log" || fail "O7: a renamed tunnel was not stopped: $out"
    # It runs again when a reopening is finished: it is stopped before that, or the reopening does not go on.
    o_arrive upgrade/reopening//yes
    out="$(run_u op-o-st11 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=studio-desktop 2>&1)" || fail "O7: finishing the reopening failed: $out"
    [ "$(grep -nE '^compose stop .*studio-desktop$|/v1/admin/cells/register' "$stub/u/log" | head -n1 | grep -c studio)" = "1" ] || fail "O7: a Studio that runs again was not stopped before reopening: $out"
    o_arrive upgrade/reopening//yes
    rc=0; out="$(run_u op-o-st12 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=studio-desktop STUB_STUDIO_STAYS=0 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (stop_studio)" <<<"$out" || grep -q '/v1/admin/cells/register' "$stub/u/log"; then fail "O7: reopened with a Studio that still runs: $out"; fi
    # It does not stop, whatever the command says: the move does not go on, and no new cell starts.
    for want in 1 0; do
      f_reset
      rc=0; out="$(run_u op-o-st9 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=$'studio-desktop\ncloudflared-studio-desktop' STUB_STUDIO_STAYS="$want" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (stop_studio)" <<<"$out"; then fail "O7: went on with a Studio that still runs (exit $want): $out"; fi
      went_back "O7 (Studio does not stop, exit $want)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    done
    # It can't be started: the log has the command for it.
    f_reset
    rc=0; out="$(run_u op-o-st5 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=studio-desktop STUB_STUDIO_START_RC=1 STUB_UNCLEAN=1 2>&1)" || rc=$?
    went_back "O7 (Studio does not start)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    grep -q 'title=Studio not started::.*docker compose -f docker-compose.cells.yml --profile studio --profile studio-tunnel start studio-desktop$' <<<"$out" || fail "O7: no command to start the Studio by hand: $out"
    # A list that broke off is no list, and another project's Studio is not this pool's.
    f_reset
    rc=0; out="$(run_u op-o-st6 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=studio-desktop STUB_STUDIO_RC=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "(preflight_studio)" <<<"$out" || grep -qE '/offline|^compose (stop|up) ' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ]; then
      fail "O7: an incomplete list of Studio services did not end the move with nothing changed: $out"
    fi
    f_reset
    rc=0; out="$(run_u op-o-st7 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO_ELSEWHERE=studio-desktop STUB_UNCLEAN=1 2>&1)" || rc=$?
    if grep -qE '^compose (stop|start) .*studio-' "$stub/u/log"; then fail "O7: the Studio of another project was taken for this pool's"; fi
    # Also by a later attempt, which finds it stopped.
    f_reset
    rc=0; run_u op-o-st2 upgrade TARGET_IMAGE="$F_NEW" STUB_STUDIO=$'studio-desktop\ncloudflared-studio-desktop' STUB_UNCLEAN=1 STUB_GOBACK_UP_FAILS=1 >/dev/null 2>&1 || rc=$?
    : > "$stub/u/log"
    rc=0; out="$(run_u op-o-st3 upgrade TARGET_IMAGE="$F_NEW" STUB_OPEN_RUNS=some 2>&1)" || rc=$?
    went_back "O7 (Studio, later attempt)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    grep -q '^compose start studio-desktop cloudflared-studio-desktop$' "$stub/u/log" || fail "O7: a later attempt did not start both Studio services: $(grep '^compose ' "$stub/u/log")"
    f_reset
    rc=0; out="$(run_u op-o-st4 upgrade TARGET_IMAGE="$F_NEW" STUB_UNCLEAN=1 2>&1)" || rc=$?
    if grep -q '^compose start ' "$stub/u/log"; then fail "O7: a Studio that was not running was started"; fi
  }

  # O13: a new move goes on only if the cells can start with the database that runs: Compose would start another image
  # for it together with them. Refused before closing; a move that has begun is not held up by it.
  o_db_image() {
    local act bad out rc
    for act in upgrade reset_empty; do
      f_reset
      out="$(run_u op-o-db "$act" TARGET_IMAGE="$F_NEW" 2>&1)" || fail "O13: the same database image did not let the $act go on: $out"
      grep -q "^POOL_MOVE_DONE action=$act " <<<"$out" || fail "O13: the $act is not done: $out"
      # Another image; not on the host; Compose fails, also after a full answer; the container can't be read, or says nothing.
      for bad in STUB_DB_IMAGE_ID=sha256:stub-db-other STUB_DB_IMAGE_ID= STUB_CONFIG_JSON_RC=1 STUB_DB_INSPECT_RC=1 STUB_DB_RUNS=; do
        f_reset
        rc=0; out="$(run_u op-o-db "$act" TARGET_IMAGE="$F_NEW" "$bad" 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (preflight_db_image).*Finish one normal deploy first" <<<"$out"; then fail "O13 ($act, $bad): not refused, or not with what to do: $out"; fi
        if grep -qE '/offline|/register|^compose (stop|up|start) |^db_(dump|drop)$' "$stub/u/log" || [ -f "$stub/u/state/move-desktop.env" ] \
          || [ "$(cat "$stub/u/status.desktop-cell-1" "$stub/u/status.desktop-cell-2" | sort -u)" != "active" ]; then fail "O13 ($act, $bad): the pool did not simply stay open: $(cat "$stub/u/log")"; fi
      done
    done
    o_arrive upgrade///yes
    out="$(run_u op-o-db2 restore RESTORE_MOVE_ID=op-o STUB_DB_IMAGE_ID=sha256:stub-db-other 2>&1)" || fail "O13: a restore was held up: $out"
    o_open || fail "O13: the restore did not open the pool: $out"
  }

  # O14: the database's image is missing in a move that has begun, or for start_again: it is pulled before any container is
  # touched. If that fails nothing has changed, and the same action goes on later.
  o_files() { { cat "$stub/u/state/"*.env "$stub/u/.env" "$stub/u/pool-desktop.env" "$stub/u/status.desktop-cell-"[12] 2>/dev/null || true; } | sha256sum; }
  # A stop before the pool was touched says that it is closed, or what the gateway has, and names the workflow run that opens it.
  o_says_step() {
    local what="$1" code="$2" act="$3" out="$4" line state="not opened by this attempt (the gateway has it as "
    if [ "${5:-}" = "unread" ]; then state="${state}unknown)"
    elif [ "$(cat "$stub/u/status.desktop-cell-"[12] | sort -u)" = "offline" ]; then state="still CLOSED"; fi
    grep -q "^::error title=Pool desktop [a-z_]* failed ($code)::.* Pool desktop is $state.*\. Next step: .*run workflow " <<<"$out" || fail "$what: does not say how pool desktop is, or how to open it: $out"
    line="$(sed -n '/^POOL_MOVE_SUMMARY_BEGIN$/,/^POOL_MOVE_SUMMARY_END$/p' <<<"$out")"
    if ! grep -qF -- "- Status: pool \`desktop\` is $state" <<<"$line" || ! grep -q "^- Next step: .*pool_upgrade_action=$act, pool_upgrade_pool=desktop" <<<"$line" || ! grep -q 'tell the coordinator' <<<"$line"; then
      fail "$what: the summary does not name the pool and the step: $out"
    fi
  }
  o_db_pull() {
    local case="$1, then $2" from="$1" act="$2" out rc before args
    if [ "$from" = "none" ]; then s_done; s_gone desktop-cell-1 desktop-cell-2; : > "$stub/u/log"; else o_arrive "$from"; fi
    rm -f "$stub/u/db_image_pulled"
    case "$act" in restore) args=(RESTORE_MOVE_ID=op-o) ;; start_again) args=() ;; *) args=(TARGET_IMAGE="$F_NEW") ;; esac
    before="$(o_files)"
    rc=0; out="$(run_u op-o-dp1 "$act" "${args[@]}" STUB_DB_IMAGE_ID= STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (pull_db_image)::Could not pull postgres:16-alpine" <<<"$out"; then fail "O14 ($case): a failed pull did not stop it: $out"; fi
    act="$(o_saved_act "$from")"
    o_says_step "O14 ($case)" pull_db_image "$act" "$out"
    if grep -qE '/offline|/register|^compose (stop|up|start|rm) |^db_(dump|drop|restore|create)$' "$stub/u/log" \
      || [ "$before" != "$(o_files)" ]; then
      fail "O14 ($case): a failed pull changed something: $(cat "$stub/u/log")"
    fi
    out="$(o_step "$out" STUB_DB_IMAGE_ID=)" || fail "O14 ($case): the repeat with the image pulled failed: $out"
    o_open || fail "O14 ($case): the pool is not open: $out"
    [ "$(grep -cE '^docker_pull postgres:16-alpine$' "$stub/u/log")" = "1" ] || fail "O14 ($case): the image was not pulled once: $(cat "$stub/u/log")"
    [[ "$(grep -E '^docker_pull postgres|/offline|^compose (stop|up|start) ' "$stub/u/log" | head -n1)" == "docker_pull postgres"* ]] \
      || fail "O14 ($case): a container was touched before the pull: $(cat "$stub/u/log")"
    if [[ "$act" =~ ^(upgrade|start_again)$ ]] && grep -qE '^db_(drop|restore|create)$' "$stub/u/log"; then fail "O14 ($case): the database was emptied or loaded"; fi
  }
  o_db_no_pull() {
    local out
    o_arrive upgrade///yes
    rm -f "$stub/u/db_image_pulled"
    out="$(run_u op-o-dp3 upgrade TARGET_IMAGE="$F_NEW" 2>&1)" || fail "O14: the move with the image on the host failed: $out"
    if grep -q '^docker_pull postgres' "$stub/u/log"; then fail "O14: an image that is on the host was pulled"; fi
  }

  # O15: a move was killed while the container of its database was replaced ($3: removed or stopped). The same action starts
  # it on its volume and goes on; without that volume nothing is started, so that no empty one is made.
  o_db_down() {
    local case="$1, then $2, database $3" from="$1" act="$2" how="$3" out rc before args first="db "
    if [ "$from" = "none" ]; then s_done; s_gone desktop-cell-1 desktop-cell-2; : > "$stub/u/log"; else o_arrive "$from"; fi
    touch "$stub/u/$how.elsa-desktop-db" "$stub/u/no_db_volume"
    # Cells that still run are stopped before the database starts, in a pool that is closed for sure (O17).
    if grep -qs 'running true' "$stub/u/cell_state."*; then first="closed stopped db "; fi
    case "$act" in restore) args=(RESTORE_MOVE_ID=op-o) ;; start_again) args=() ;; *) args=(TARGET_IMAGE="$F_NEW") ;; esac
    before="$(o_files)"
    rc=0; out="$(run_u op-o-dd1 "$act" "${args[@]}" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)::The volume .*tamma-cells_elsa-desktop-pg" <<<"$out"; then fail "O15 ($case): not refused without the volume: $out"; fi
    act="$(o_saved_act "$from")"
    o_says_step "O15 ($case, no volume)" database_volume "$act" "$out"
    if grep -qE '/offline|/register|^compose (stop|up|start|rm) |^new_db_volume$' "$stub/u/log" || [ "$before" != "$(o_files)" ]; then fail "O15 ($case): something was touched without the volume: $(cat "$stub/u/log")"; fi
    rm "$stub/u/no_db_volume"; : > "$stub/u/log"
    rc=0; out="$(o_step "$out" STUB_DB_UP_FAILS=1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "O15 ($case): a database that does not get healthy did not stop it: $out"
    o_says_step "O15 ($case, not healthy)" "$([ "$act" = start_again ] && echo start_again_database || echo start_database)" "$act" "$out"
    if [ "$(o_order)" != "$first" ] || grep '^compose up ' "$stub/u/log" | grep -qv -- '--no-recreate .*elsa-desktop-db' || [ "$before" != "$(o_files)" ]; then fail "O15 ($case): more was touched than \"$first\": $(cat "$stub/u/log")"; fi
    out="$(o_step "$out")" || fail "O15 ($case): the same action did not go on: $out"
    o_open || fail "O15 ($case): the pool is not open: $out"
    # The attempt before has stopped the cells already.
    [[ "$(grep -E '/offline|^compose (stop|up|start) ' "$stub/u/log" | head -n1)" == "compose up "*"--no-recreate "*"elsa-desktop-db"* ]] || fail "O15 ($case): the database was not started first: $(cat "$stub/u/log")"
    if [[ "$act" =~ ^(upgrade|start_again)$ ]] && grep -qE '^db_(drop|restore|create)$' "$stub/u/log"; then fail "O15 ($case): the database was emptied or loaded"; fi
  }
  # O16: Compose may replace the database's container together with the cells. What is read afterwards comes from the new
  # one, on every way that starts something: a move, the restore after it, going back, and start_again.
  o_new_db_id() {
    local out rc bad
    o_reads_new() {
      if grep -q '^old_db_id$' "$stub/u/log" || grep -q 'Flow list not checked' <<<"$2"; then fail "O16 ($1): the database's old container was asked: $2"; fi
      [ -s "$stub/u/db_id" ] || fail "O16 ($1): setup: the container was not replaced"
      o_open || fail "O16 ($1): the pool is not open: $2"
    }
    case "$1" in
      upgrade)
        f_reset
        out="$(run_u op-o-id upgrade TARGET_IMAGE="$F_NEW" STUB_DB_NEW_ID=1 2>&1)" || fail "O16: the upgrade stopped: $out"
        o_reads_new upgrade "$out" ;;
      restore)
        f_reset
        rc=0; out="$(run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_DB_NEW_ID=1 STUB_UNHEALTHY=1 2>&1)" || rc=$?
        [ "$rc" -ne 0 ] || fail "O16 setup: cells that are not healthy did not stop the upgrade"
        out="$(o_step "$out" STUB_DB_NEW_ID=1)" || fail "O16: the way back stopped: $out"
        o_reads_new restore "$out"
        grep -q '^POOL_MOVE_DONE action=restore ' <<<"$out" || fail "O16: the printed step was not the restore: $out"
        [ "$(cat "$stub/u/running_img.desktop-cell-"[12] | sort -u)" = "sha256:stub-sha-7b9904a" ] || fail "O16: the cells do not have the old image" ;;
      back)
        f_reset
        rc=0; out="$(run_u op-o-id upgrade TARGET_IMAGE="$F_NEW" STUB_DB_NEW_ID=1 STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some 2>&1)" || rc=$?
        went_back "O16 (going back)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
        o_reads_new "going back" "$out" ;;
      again)
        s_done; s_gone desktop-cell-1 desktop-cell-2
        out="$(run_u op-o-id start_again STUB_DB_NEW_ID=1 2>&1)" || fail "O16: start_again stopped: $out"
        o_reads_new start_again "$out" ;;
      killed-*)
        # The Compose file has another image for the database by the time the move goes on, and it is killed when Compose
        # has replaced the database and no cell runs yet. Then the same action, or restore.
        o_arrive upgrade///no
        rc=0; out="$(run_u op-o-kill upgrade TARGET_IMAGE="$F_NEW" STUB_DB_IMAGE_ID=sha256:stub-db-other STUB_DB_NEW_ID=1 STUB_KILL_IN_UP=1 2>&1)" || rc=$?
        if [ "$rc" -ne 137 ] || [ ! -s "$stub/u/db_id" ] || o_open; then fail "O16 setup: not killed right after the database was replaced (rc=$rc): $out"; fi
        : > "$stub/u/log"
        case "$1" in killed-upgrade) set -- "$1" upgrade TARGET_IMAGE="$F_NEW" ;; *) set -- "$1" restore RESTORE_MOVE_ID=op-o ;; esac
        out="$(run_u op-o-after "${@:2}" STUB_DB_IMAGE_ID=sha256:stub-db-other 2>&1)" || fail "O16 ($1): did not go on: $out"
        o_reads_new "$1" "$out" ;;
      none|two)
        # Not exactly one running container afterwards: the pool stays closed, with the step that goes on.
        f_reset
        rc=0; out="$(run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_DB_AFTER_UP="$1" 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (database_after_start)" <<<"$out" || ! grep -q '^- Next step: .*pool_upgrade_action=restore, pool_upgrade_pool=desktop' <<<"$out" \
          || ! grep -q 'Pool desktop is still CLOSED and nothing was lost' <<<"$out" || grep -q '/register' "$stub/u/log" \
          || [ "$(cat "$stub/u/status.desktop-cell-"[12] | sort -u)" != "offline" ]; then fail "O16 ($1 after the start): did not stop with the pool closed: $out"; fi
        rm -f "$stub/u/two_dbs"
        out="$(o_step "$out")" || fail "O16 ($1 after the start): the printed step stopped: $out"
        o_open || fail "O16 ($1 after the start): the printed step did not open the pool: $out" ;;
    esac
  }
  # O17: a move or start_again was killed while both cells run, and their database has to be started or replaced when the same
  # action is repeated. The cells would end by themselves some seconds later, so the pool is closed for sure and both are stopped first.
  o_run_killed() {
    local act="$1" at="$2" job; shift 2
    rm -f "$stub/o.marker"
    ( run_u op-o-kill "$act" "$@" TEST_KILL_AT="$at" TEST_KILL_MARKER="$stub/o.marker" >/dev/null 2>&1 ) & job=$!
    kill_move "$act" "$stub/o.marker" "$job"
    : > "$stub/u/log"
  }
  # Leaves both cells running and one of them registered: a reopening, going back to the old cells, or start_again. O17 is the
  # action that is repeated; in "back" it finds the image missing, so that it goes back once more.
  o_two_run() {
    O17=(upgrade TARGET_IMAGE="$F_NEW")
    case "$1" in
      reopening) f_reset; o_run_killed upgrade after_one_registered TARGET_IMAGE="$F_NEW" ;;
      back)
        f_reset; o_run_killed upgrade after_one_registered TARGET_IMAGE="$F_NEW" STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some
        O17+=(PULL_TARGET=1 STUB_REGISTRY_DOWN=1) ;;
      again) s_done; s_gone desktop-cell-1 desktop-cell-2; O17=(start_again STUB_OPEN_RUNS=some); o_run_killed start_again after_one_registered STUB_OPEN_RUNS=some ;;
    esac
    [ "$(cat "$stub/u/cell_state.desktop-cell-"[12] | sort -u)" = "running true" ] || fail "O17 setup ($1): not both cells run"
    [ "$(cat "$stub/u/status.desktop-cell-"[12] | tr '\n' ' ')" = "active offline " ] || fail "O17 setup ($1): the pool is not half open"
  }
  # What is the matter with the database when the action is repeated: it is removed or stopped; the Compose file has another
  # image, or another name of it; or it came back without the script, after both cells had started or after one of them. Or it runs, and one cell doesn't answer.
  o_db_is() {
    local c
    case "$1" in
      removed|stopped) touch "$stub/u/$1.elsa-desktop-db" ;;
      other-image) O17+=(STUB_DB_NEW_ID=1 STUB_DB_IMAGE_ID=sha256:stub-db-other) ;;
      other-name) O17+=(STUB_DB_NEW_ID=1 STUB_DB_REF=postgres:16-alpine@sha256:stub) ;;
      back|back-one)
        echo "2026-01-02T00:00:09.25Z" > "$stub/u/started.elsa-desktop-db"
        for c in desktop-cell-1 desktop-cell-2; do echo "2026-01-02T00:00:09Z" > "$stub/u/started.$c"; : > "$stub/u/old_db.$c"; done
        if [ "$1" = "back-one" ]; then echo "2026-01-02T00:00:09.3Z" > "$stub/u/started.desktop-cell-1"; rm "$stub/u/old_db.desktop-cell-1"; fi ;;
      runs|stuck)
        if [ "$1" = "stuck" ]; then : > "$stub/u/old_db.desktop-cell-2"; O17+=(STUB_CELLS_END=never); fi
        echo "2026-01-02T00:00:09Z" > "$stub/u/started.elsa-desktop-db"
        for c in desktop-cell-1 desktop-cell-2; do echo "2026-01-02T00:00:09.000000001Z" > "$stub/u/started.$c"; done ;;
    esac
  }
  # The order of what was touched: closed, stopped, db (started by itself), cells (started, with a replaced database or not), opened.
  o_order() { sed -nE 's#^POST .*/offline .*#closed#p; s/^compose stop .*desktop-cell-1 desktop-cell-2$/stopped/p; s/^compose up .*desktop-cell-1 desktop-cell-2$/cells/p; s/^compose up .*elsa-desktop-db.*/db/p; s#^POST .*/register .*#opened#p' "$stub/u/log" | uniq | tr '\n' ' '; }
  # How the repeated action ended. A failed "back" has opened the pool on the old image; the others finish.
  o_ended_well() {
    local from="$1" rc="$2" out="$3"
    if [ "$from" = "back" ]; then [ "$rc" -ne 0 ] && grep -q 'is OPEN again on its old image' <<<"$out"; else [ "$rc" -eq 0 ] && grep -q '^POOL_MOVE_DONE ' <<<"$out"; fi && o_open
  }
  o_cells_stay() {
    STUB_DIR="$stub/u" STUB_LOG="$stub/u/log" "$stub/u/bin/end-old-db-cells"
    if grep -q '^ended_by_itself ' "$stub/u/log" || [ "$(cat "$stub/u/cell_state.desktop-cell-"[12] | sort -u)" != "running true" ]; then
      fail "O17 ($1): opened, and then the cells ended by themselves: $(grep '^ended_by_itself ' "$stub/u/log" | tr '\n' ' ')"
    fi
    if grep -qE '^db_(drop|restore|create)$' "$stub/u/log"; then fail "O17 ($1): the database was emptied or loaded"; fi
  }
  # With STUB_UNCLEAN=1 the cells had to be killed when their time to stop was over.
  o_old_db() {
    local from="$1" how="$2" end="$3" bad="${4:-}" what="$1, database $2, cells end $3${4:+, $4}" out rc=0 order want
    o_two_run "$from"
    o_db_is "$how"
    out="$(run_u op-o-od "${O17[@]}" STUB_CELLS_END="$end" ${bad:+"$bad"} 2>&1)" || rc=$?
    if ! o_ended_well "$from" "$rc" "$out"; then fail "O17 ($what): the pool was not opened (gateway: $(cat "$stub/u/status.desktop-cell-"[12] | tr '\n' ' ')): $out"; return 0; fi
    o_cells_stay "$what"
    order="$(o_order)"
    case "$from/$how" in
      # start_again always names the database to Compose first, which leaves one that runs as it is.
      again/back|again/runs|again/stuck) want="db closed stopped cells opened " ;;
      */other-*|*/back*|*/runs|*/stuck) want="closed stopped cells opened " ;;
      reopening/*) want="closed stopped db closed cells opened " ;;
      back/*) want="closed stopped db cells opened " ;;
      again/*) want="closed stopped db closed cells opened " ;;
    esac
    [ "$order" = "$want" ] || fail "O17 ($what): order: $order, want: $want"
  }
  # The database runs with the image the Compose file names: no cell is stopped.
  o_old_db_none() {
    local from="$1" out rc=0
    o_two_run "$from"; o_db_is runs
    out="$(run_u op-o-od "${O17[@]}" STUB_CELLS_END=opened "${@:2}" 2>&1)" || rc=$?
    o_ended_well "$from" "$rc" "$out" || fail "O17 ($from, database runs): the pool was not opened: $out"
    o_cells_stay "$from, database runs"
    if grep -q '^compose stop ' "$stub/u/log"; then fail "O17 ($from, database runs): a cell was stopped: $(o_order)"; fi
  }
  # Killed again, between stopping both cells and starting them: the same action still brings the pool back.
  o_old_db_killed() {
    local from="$1" how="$2" at="$3" out rc=0
    o_two_run "$from"
    o_db_is "$how"
    if [ "$at" = "up" ]; then
      out="$(run_u op-o-kill2 "${O17[@]}" STUB_KILL_IN_UP=1 2>&1)" || rc=$?
      [ "$rc" -eq 137 ] || fail "O17 setup ($from): not killed while Compose started the cells (rc=$rc): $out"
    else o_run_killed "${O17[0]}" "$at" "${O17[@]:1}"; fi
    [ "$(cat "$stub/u/cell_state.desktop-cell-"[12] | sort -u)" = "exited false" ] || fail "O17 setup ($from): a cell runs after the kill at $at"
    [ "$(cat "$stub/u/status.desktop-cell-"[12] | sort -u)" = "offline" ] || fail "O17 ($from, killed at $at): both cells were stopped in a pool that is not closed"
    : > "$stub/u/log"; rc=0
    out="$(run_u op-o-od "${O17[@]}" STUB_CELLS_END=opened 2>&1)" || rc=$?
    o_ended_well "$from" "$rc" "$out" || fail "O17 ($from, database $how, killed at $at): the same action did not open the pool: $out"
    o_cells_stay "$from, killed at $at"
  }
  # One cell doesn't answer, and its new start doesn't either: the pool stays closed and the message says how to go on. The
  # same action stops that cell once more and opens the pool as soon as the cell can start.
  o_stuck_again() {
    local from="$1" out rc=0 more=()
    o_two_run "$from"; o_db_is stuck
    out="$(run_u op-o-st "${O17[@]}" STUB_CELLS_END=never STUB_STUCK_AGAIN=1 STUB_UNCLEAN=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || [ "$(o_order | tr -d ' ')" != "$([ "$from" != again ] || echo db)closedstoppedcells" ] || [ "$(cat "$stub/u/status.desktop-cell-"[12] | sort -u)" != "offline" ]; then
      fail "O17 ($from, stuck again): did not stop with the pool closed: $(o_order): $out"
    fi
    if ! grep -q "^Pool 'desktop' remains CLOSED" <<<"$out" || ! grep -q '^- Status: pool desktop is closed' <<<"$out" || ! grep -q "^- Next step: .*pool_upgrade_action=${O17[0]}, pool_upgrade_pool=desktop" <<<"$out"; then
      fail "O17 ($from, stuck again): does not name the closed pool and the same action: $out"
    fi
    if [ "$from" = "back" ]; then more=(PULL_TARGET=1 STUB_REGISTRY_DOWN=1); fi
    out="$(o_step "$out" STUB_CELLS_END=never STUB_UNCLEAN=1 "${more[@]}")" || true
    if ! o_open || ! grep -q '^compose stop ' "$stub/u/log"; then fail "O17 ($from, stuck again): the same action did not open the pool: $(o_order): $out"; fi
    o_cells_stay "$from, stuck again"
  }
  # The gateway refuses, does not take it over, or can't be read: no cell is touched and no database started, and the message says
  # what to do. That then opens the pool.
  o_old_db_unsure() {
    local from="$1" how="$2" bad out rc cells
    for bad in "STUB_FAIL_OFFLINE_CELL=desktop-cell-1" "STUB_OFFLINE_STAYS_ACTIVE=desktop-cell-1" "STUB_READBACK_FAIL=1"; do
      o_two_run "$from"
      o_db_is "$how"
      cells="$(cat "$stub/u/cell_state."*)"; rc=0
      out="$(run_u op-o-un "${O17[@]}" "$bad" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || grep -E '^compose (stop|up|start|rm) |/register' "$stub/u/log" | grep -qv "$([ "$from/$how" = again/back ] && echo '^compose up .*--no-recreate .*elsa-desktop-db$' || echo '^$')" || [ "$(cat "$stub/u/cell_state."*)" != "$cells" ]; then
        fail "O17 ($from, database $how, $bad): a cell or the database was touched: $(o_order): $out"
      fi
      if [ "$how" = "removed" ]; then
        if ! grep -q '(close_before_database)::.*could not be confirmed in the gateway that both cells are offline' <<<"$out"; then fail "O17 ($from, $bad): does not say why it stopped: $out"; fi
        o_says_step "O17 ($from, $bad)" close_before_database "${O17[0]}" "$out" "$([ "$bad" != STUB_READBACK_FAIL=1 ] || echo unread)"
      else grep -qE '\(close_pool\)::Could not confirm both desktop cells are offline|^Could not confirm in the gateway that both desktop cells are offline; no cell was stopped' <<<"$out" || fail "O17 ($from, database $how, $bad): does not say why it stopped: $out"; fi
      if [ "$from" = "back" ]; then out="$(o_step "$out" PULL_TARGET=1 STUB_REGISTRY_DOWN=1)" || true; else out="$(o_step "$out" "${O17[@]:$([ "$how" = removed ] && echo 99 || echo 2)}")" || true; fi
      o_open || fail "O17 ($from, database $how, $bad): the printed step did not open the pool: $out"
      o_cells_stay "$from, database $how, after $bad"
    done
  }
  # Which image the database runs, or the Compose file names, can't be read while both cells run: none is stopped.
  o_old_db_unread() {
    local bad out rc code
    for bad in STUB_CONFIG_JSON_RC=1 STUB_DB_INSPECT_RC=1; do
      code=database_image; if [ "$bad" = STUB_CONFIG_JSON_RC=1 ]; then code=database_volume; fi
      o_two_run reopening; rc=0
      out="$(run_u op-o-ur "${O17[@]}" "$bad" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || grep -qE '^compose (stop|up) ' "$stub/u/log"; then fail "O17 ($bad): a cell was touched: $(o_order): $out"; fi
      grep -q "($code)::" <<<"$out" || fail "O17 ($bad): does not say why it stopped: $out"
      o_says_step "O17 ($bad)" "$code" upgrade "$out"
      out="$(o_step "$out")" || fail "O17 ($bad): the printed step stopped: $out"
      o_open || fail "O17 ($bad): the printed step did not open the pool: $out"
    done
  }
  # A new move does not start a database.
  o_db_down_new() {
    local act how out rc
    for act in upgrade reset_empty; do
      for how in removed stopped; do
        f_reset; touch "$stub/u/$how.elsa-desktop-db"
        rc=0; out="$(run_u op-o-dn "$act" TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || grep -qE '/offline|^compose (stop|up|start) ' "$stub/u/log"; then fail "O15 (new $act, database $how): not refused with nothing touched: $out"; fi
      done
    done
  }

  # O18: what a move reads, saves and drops is one database on one volume: the one the Compose file names and the move began
  # with. V2 is a second volume of the pool, and its database has a run that waits.
  V1=tamma-cells_elsa-desktop-pg V2=tamma-cells_earlier-pg
  o_vol_untouched() {
    if grep -qE '/offline|/register|^compose (stop|up|start|rm) |^db_(drop|restore|create)$' "$stub/u/log"; then fail "O18 ($1): something was touched: $(cat "$stub/u/log")"; fi
  }
  # A new move is refused while the pool is open, and nothing changes.
  o_vol_new() {
    local act bad out rc
    for act in upgrade reset_empty; do
      for bad in STUB_DB_VOLUME="$V2" STUB_MOUNTS=none STUB_MOUNTS=bind STUB_MOUNTS=inside STUB_MOUNTS_RC=1 STUB_DATA_ID_RC=1 STUB_DATA_DIR=/srv/pg STUB_VOLUME_RC=124; do
        f_reset
        rc=0; out="$(run_u op-o-v "$act" TARGET_IMAGE="$F_NEW" "$bad" STUB_OPEN_RUNS_ON="$V2" STUB_DB_NEW_ID=1 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (preflight_db_volume)" <<<"$out" || ! grep -q "Pool 'desktop' was not closed" <<<"$out"; then fail "O18 (new $act, $bad): not refused, or not with the pool open (cells started: $(grep '^cells_on ' "$stub/u/log" | tr '\n' ' ')): $out"; fi
        o_vol_untouched "new $act, $bad"
        [ ! -f "$stub/u/state/move-desktop.env" ] || fail "O18 (new $act, $bad): left a move file"
      done
    done
  }
  # A move that has begun: the Compose file names V2 by now, the container is on V2, or the volume of the same name has other data.
  # Nothing starts, nothing is dropped or loaded, and the printed step goes on once the volume is right again.
  o_vol_begun() {
    local from="$1" act="$2" how="$3" bad=() out rc before args what="$1, then $2, $3"
    if [ "$from" = "none" ]; then s_done; s_gone desktop-cell-1 desktop-cell-2; : > "$stub/u/log"; else o_arrive "$from"; fi
    case "$how" in
      named) bad=(STUB_DB_VOLUME="$V2" STUB_DB_NEW_ID=1) ;;
      down) bad=(STUB_DB_VOLUME="$V2"); touch "$stub/u/removed.elsa-desktop-db" ;;
      on-other) echo "$V2" > "$stub/u/db_mount" ;;
      both-other) echo "$V2" > "$stub/u/db_mount"; bad=(STUB_DB_VOLUME="$V2") ;;
      new-data) echo 7000000000000000009 > "$stub/u/data_id.$V1" ;;
      unread) bad=(STUB_MOUNTS_RC=1) ;;
    esac
    case "$act" in restore) args=(RESTORE_MOVE_ID=op-o) ;; start_again) args=() ;; *) args=(TARGET_IMAGE="$F_NEW") ;; esac
    before="$(o_files)"
    rc=0; out="$(run_u op-o-v1 "$act" "${args[@]}" "${bad[@]}" STUB_OPEN_RUNS_ON="$V2" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)::" <<<"$out"; then fail "O18 ($what): not refused (dropped: $(grep '^db_drop_on ' "$stub/u/log" | tr '\n' ' ')cells started: $(grep '^cells_on ' "$stub/u/log" | tr '\n' ' ')): $out"; fi
    o_vol_untouched "$what"
    [ "$before" = "$(o_files)" ] || fail "O18 ($what): a setting or the move file changed"
    o_says_step "O18 ($what)" database_volume "$(o_saved_act "$from")" "$out"
    grep -q '^- Next step: .*tell the coordinator' <<<"$out" || fail "O18 ($what): does not say who has to look first: $out"
    rm -f "$stub/u/db_mount" "$stub/u/data_id."*; : > "$stub/u/log"
    out="$(o_step "$out")" || fail "O18 ($what): the printed step stopped: $out"
    o_open || fail "O18 ($what): the printed step did not open the pool: $out"
  }
  # The Compose file changes when the pool is closed already ($1 is the place), or the database is another one after the
  # cells' start: no drop, no load, no cell that stays, and the pool stays closed.
  o_vol_late() {
    local at="$1" out rc=0 job
    case "$at" in
      started)
        f_reset
        out="$(run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_DB_NEW_ID=1 STUB_NEW_DATA=1 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (database_after_start)" <<<"$out" || grep -q '/register' "$stub/u/log" || [ "$(cat "$stub/u/status.desktop-cell-"[12] | sort -u)" != "offline" ]; then fail "O18 ($at): the pool was opened on other data: $out"; fi
        [ "$(cat "$stub/u/cell_state.desktop-cell-"[12] | sort -u)" = "exited false" ] || fail "O18 ($at): the new cells still run on other data"
        : > "$stub/u/log"
        rc=0; out="$(o_step "$out")" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)" <<<"$out"; then fail "O18 ($at): the restore was not refused: $out"; fi
        o_vol_untouched "$at, then restore" ;;
      drop|load)
        # The database is on another volume when it is to be emptied, or when the backup is to be loaded.
        o_arrive upgrade///yes
        out="$(run_u op-o-l restore RESTORE_MOVE_ID=op-o STUB_DB_SWAP="$([ "$at" = drop ] && echo stop || echo create)" 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)" <<<"$out" || grep -q '^db_restore$' "$stub/u/log" || grep -q "^db_drop_on $V2\$" "$stub/u/log" || grep -qE '/register|^compose up ' "$stub/u/log"; then fail "O18 ($at): not stopped before it: $(grep -E '^db_(drop_on|restore$)|^compose up|/register' "$stub/u/log" | tr '\n' ' '): $out"; fi
        if ! grep -q "remains CLOSED" <<<"$out" || ! grep -q '^- Next step: .*tell the coordinator.*pool_upgrade_action=restore' <<<"$out"; then fail "O18 ($at): does not say that the pool is closed and what comes next: $out"; fi
        rm -f "$stub/u/db_mount"
        out="$(o_step "$out")" || fail "O18 ($at): the printed step stopped: $out"
        o_open || fail "O18 ($at): the printed step did not open the pool: $out" ;;
      start)
        # The same right before the new cells start: neither they nor the old ones do.
        f_reset
        out="$(run_u op-o upgrade TARGET_IMAGE="$F_NEW" STUB_DB_SWAP=stop 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)" <<<"$out" || grep -qE '/register|^compose up ' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out"; then fail "O18 ($at): cells were started on another volume: $(grep '^cells_on ' "$stub/u/log" | tr '\n' ' '): $out"; fi ;;
      back)
        # Going back to the old cells: they don't start on other data either.
        o_arrive upgrade///no; echo 7000000000000000009 > "$stub/u/data_id.$V1"
        out="$(run_u op-o-b upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || grep -qE '/register|^compose up ' "$stub/u/log"; then fail "O18 ($at): the old cells were started on other data: $out"; fi
        if ! grep -q "remains CLOSED" <<<"$out" || ! grep -q '^- Next step: .*tell the coordinator.*pool_upgrade_action=upgrade' <<<"$out"; then fail "O18 ($at): does not say that the pool is closed and what comes next: $out"; fi
        rm -f "$stub/u/data_id."*
        out="$(o_step "$out")" || fail "O18 ($at): the printed step stopped: $out"
        o_open || fail "O18 ($at): the printed step did not open the pool: $out" ;;
    esac
  }
  # A move file that names no volume is one of an older script: it never counts as the right one, whatever the action.
  o_vol_unnamed() {
    local act args out rc
    for act in upgrade restore start_again; do
      o_arrive "$([ "$act" = start_again ] && echo upgrade///no || echo upgrade///yes)"
      sed -i.bak '/^DB_VOLUME=/d' "$stub/u/state/move-desktop.env"; rm -f "$stub/u/state/move-desktop.env.bak"
      case "$act" in restore) args=(RESTORE_MOVE_ID=op-o) ;; start_again) args=() ;; *) args=(TARGET_IMAGE="$F_NEW") ;; esac
      rc=0; out="$(run_u op-o-vo "$act" "${args[@]}" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (older_move_file)::.*which volume" <<<"$out" || ! grep -q "remains CLOSED" <<<"$out" || ! grep -q '^- .*Manual recovery when move state is lost' <<<"$out"; then fail "O18 (no volume in the move file, $act): not refused, or not with what to do: $out"; fi
      o_vol_untouched "no volume in the move file, $act"
    done
    # Neither a record nor a container says which volume it was.
    s_done; s_gone desktop-cell-1 desktop-cell-2; touch "$stub/u/removed.elsa-desktop-db"
    sed -i.bak '/^DB_VOLUME=/d' "$stub/u/state/done-desktop.env"; rm -f "$stub/u/state/done-desktop.env.bak"
    rc=0; out="$(run_u op-o-vn start_again 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)" <<<"$out"; then fail "O18 (start_again without any trace of the volume): not refused: $out"; fi
    o_vol_untouched "start_again without any trace of the volume"
  }
  # Compose replaces the database, brings up one cell and gives up: that cell doesn't go on working on other data either. If the
  # database is the right one, the same failure is a failed start and nothing more.
  o_vol_broken() {
    local at="$1" out rc=0 bad=(STUB_NEW_DATA=1) act=upgrade code=database_after_start
    case "$at" in
      new) f_reset; bad+=(STUB_DB_NEW_ID=1 STUB_UP_BREAKS=1) ;;
      blinks) f_reset; bad+=(STUB_DB_NEW_ID=1 STUB_UP_BREAKS=1 STUB_DB_BLINKS=1) ;;
      first) f_reset; bad+=(STUB_DB_NEW_ID=1 TEST_KILL_AT=after_one_started) ;;
      reopening) o_arrive upgrade/reopening//yes; bad+=(STUB_DB_NEW_ID=1 STUB_UP_BREAKS=1) ;;
      back) o_arrive upgrade///no; bad+=(PULL_TARGET=1 STUB_REGISTRY_DOWN=1 STUB_DB_SWAP_UP=1 STUB_UP_BREAKS=1); code=pull_image ;;
      right) f_reset; bad=(STUB_UP_BREAKS=1); code=start_cells ;;
    esac
    out="$(run_u op-o-br "$act" TARGET_IMAGE="$F_NEW" "${bad[@]}" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed ($code)" <<<"$out" || grep -q '/register' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out"; then fail "O18 (a start that broke off, $at): not stopped with the pool closed: $out"; fi
    if [ "$at" = right ]; then
      if [ "$(cat "$stub/u/cell_state.desktop-cell-1")" != "running true" ] || grep -q 'tell the coordinator' <<<"$out"; then fail "O18 (a start that broke off, right data): more than a failed start: $out"; fi
      return 0
    fi
    if grep -q 'running true' "$stub/u/cell_state.desktop-cell-"[12]; then fail "O18 (a start that broke off, $at): a cell still runs on other data: $out"; fi
    if ! grep -q 'has other data than this move began with' <<<"$out" || ! grep -q 'both cells were stopped again' <<<"$out" || ! grep -q '^- Next step: .*tell the coordinator' <<<"$out"; then fail "O18 (a start that broke off, $at): does not say what was found and done: $out"; fi
  }
  # A database that runs but doesn't answer yet is no reason to refuse start_again: its start waits for it, and the data is compared then.
  o_vol_not_ready() {
    local out
    s_done; s_gone desktop-cell-1 desktop-cell-2; : > "$stub/u/log"
    out="$(run_u op-o-nr start_again STUB_DATA_ID_NOT=before-start 2>&1)" || fail "O18 (a database that doesn't answer yet): start_again stopped: $out"
    o_open || fail "O18 (a database that doesn't answer yet): the pool is not open: $out"
  }
  # The action that the saved state of a move names next.
  o_saved_act() {
    case "$1" in
      upgrade///yes) echo restore ;; reset_empty///no|none) echo start_again ;; *) echo "${1%%/*}" ;;
    esac
  }
  # O19: a stop counts only if this attempt gave it. After a kill between closing and stopping both cells run; if the gateway
  # can't be read then, going back stops and starts none of them, and says what the gateway has to do.
  o_drain_killed() {
    local bad out rc
    for bad in STUB_GATEWAY_DOWN=1 STUB_FAIL_OFFLINE_CELL=desktop-cell-1; do
      f_reset; o_run_killed upgrade after_stop TARGET_IMAGE="$F_NEW"
      for c in desktop-cell-1 desktop-cell-2; do echo "running true" > "$stub/u/cell_state.$c"; done
      if [ "$bad" != STUB_GATEWAY_DOWN=1 ]; then echo active > "$stub/u/status.desktop-cell-1"; fi
      rc=0; out="$(run_u op-o-dk upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_REGISTRY_DOWN=1 "$bad" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || grep -qE '^compose (stop|up|start) ' "$stub/u/log"; then fail "O19 ($bad): a cell was stopped or started in a pool that is not surely closed: $(o_order): $out"; fi
      if ! grep -q 'no cell was stopped or started' <<<"$out" || ! grep -q '^- Next step: make sure that the gateway answers.*pool_upgrade_action=upgrade' <<<"$out"; then fail "O19 ($bad): does not say what the gateway needs: $out"; fi
      out="$(o_step "$out" PULL_TARGET=1 STUB_REGISTRY_DOWN=1)" || true
      went_back "O19 ($bad)" "$out" "ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
    done
  }
  # O20: the step that is printed when the database can't be brought up belongs to the saved move, not to what was asked for.
  o_saved_step() {
    local out rc
    # Emptied for one image, asked for with another: following the step finishes the first one, without emptying it again.
    o_arrive reset_empty/db_done//yes
    rc=0; out="$(run_u op-o-ss reset_empty TARGET_IMAGE="$O_NEXT" STUB_DB_IMAGE_ID= STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
    [ "$rc" -ne 0 ] || fail "O20: a missing database image did not stop it: $out"
    out="$(o_step "$out")" || fail "O20 (another tag asked for): the printed step stopped: $out"
    o_open || fail "O20 (another tag asked for): the printed step did not open the pool: $out"
    if grep -qE '^db_(drop|restore)$' "$stub/u/log"; then fail "O20 (another tag asked for): the database was emptied or loaded again"; fi
    # Nothing done yet and no backup: the step keeps the data.
    o_arrive reset_empty///no; rm -f "$stub/u/db_image_pulled"
    rc=0; out="$(run_u op-o-ss2 reset_empty TARGET_IMAGE="$F_NEW" STUB_DB_IMAGE_ID= STUB_REGISTRY_DOWN=1 2>&1)" || rc=$?
    if grep -q 'pool_upgrade_action=reset_empty' <<<"$out"; then fail "O20 (reset without a backup): a reset is named: $out"; fi
    out="$(o_step "$out" STUB_DB_IMAGE_ID=)" || fail "O20 (reset without a backup): the printed step stopped: $out"
    o_open || fail "O20 (reset without a backup): the printed step did not open the pool: $out"
    if grep -qE '^db_(drop|restore|dump)$' "$stub/u/log"; then fail "O20 (reset without a backup): the database was emptied, loaded or dumped"; fi
  }
  # O21: a tag that a cell of either pool runs on is not pulled again, so a refused move leaves the next normal deploy as it was.
  o_live_tag() {
    local pool tag out rc id
    for pool in desktop saas; do
      f_reset; tag="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a"
      if [ "$pool" = saas ]; then tag="ghcr.io/tam-ma/tamma-elsa:sha-e290001"; fi
      printf 'TAMMA_ELSA_SAAS_IMAGE=%s\n' "$tag" >> "$stub/u/.env"
      rc=0; out="$(run_u op-o-lt upgrade TARGET_IMAGE="$tag" PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved STUB_OPEN_RUNS=some 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "was not closed" <<<"$out"; then fail "O21 ($pool): setup: the move was not refused: $out"; fi
      id="$(STUB_DIR="$stub/u" STUB_LOG=/dev/null "$stub/u/bin/docker" image inspect --format '{{.Id}}' "$tag")"
      # The next normal deploy asks the same host.
      mkdir -p "$stub/lt"; printf '%s\n' '#!/usr/bin/env bash' 'case "$1" in' '  ps) for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do if [[ "$*" == *"service=$c "* ]]; then echo "cid-$c"; fi; done ;;' \
        "  exec) echo '{\"ready\":true,\"flows\":{\"channel\":\"production\"}}' ;;" '  *) exec "$STUB_DIR/bin/docker" "$@" ;;' 'esac' > "$stub/lt/docker"; chmod +x "$stub/lt/docker"
      cp "$stub/u/.env" "$stub/lt/new.env"
      rc=0; out="$(env PATH="$stub/lt:$stub/u/bin:$PATH" STUB_DIR="$stub/u" STUB_LOG=/dev/null bash "$pins" "$stub/u/.env" "$stub/lt/new.env" "$stub/u/state" \
        "desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas" 2>&1)" || rc=$?
      [ "$rc" -eq 0 ] || fail "O21 ($pool): the normal deploy after the refused move is refused (rc=$rc): $out"
      [ "$id" != "sha256:stub-moved" ] || fail "O21 ($pool): the refused move left the tag of running cells on another image ($id)"
    done
    # Which images the cells have can't be read: nothing is pulled.
    f_reset
    rc=0; out="$(run_u op-o-lt upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_LIVE_REF_RC=1 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || grep -q '^docker_pull ' "$stub/u/log" || ! grep -q "failed (pull_image)" <<<"$out"; then fail "O21: pulled without knowing which images the cells run: $out"; fi
  }
  # O22: a start time that no calendar has, or with more behind it, is one that can't be read: the cell counts as older.
  o_bad_start_time() {
    local at out rc
    for at in 2028-02-29T10:00:00.5Z 2027-02-30T25:00:00Z 2027-02-29T10:00:00Z 2027-13-01T10:00:00Z 2027-01-01T10:60:00Z 2027-01-01T10:00:00.5Zjunk 2027-01-01T10:00:00.1234567890Z 0001-01-01T00:00:00Z; do
      rc=0; out="$(AT="$at" bash -c 'eval "$(sed -n "/^start_time()/,/^}/p;/^started_at()/,/^}/p" "$1")"; single_running_cid() { echo x; }; run_bounded() { printf "%s\n" "$AT"; }
        CMD_TIMEOUT=1 DETAIL_LOG=/dev/null; started_at x' _ "$upgrade" 2>/dev/null)" || rc=$?
      if [ "$at" = 2028-02-29T10:00:00.5Z ]; then [ "$out" = 2028-02-29T10:00:00.500000000 ] || fail "O22: the start time $at was not taken (rc=$rc): $out"
      elif [ "$rc" -eq 0 ] || [ -n "$out" ]; then fail "O22: the start time $at was taken: $out"; fi
    done
  }

  # O23: what was saved about the pool's cells counts only if it is both cells, each once. Otherwise nothing is confirmed by it:
  # the pool is neither taken for closed, so that a cell is stopped, nor for open, and no cell is registered from it.
  o_saved_cells() {
    local from how out rc
    for from in back reopening; do
      for how in one twice; do
        if [ "$from" = back ]; then
          f_reset; o_run_killed upgrade after_stop TARGET_IMAGE="$F_NEW"
          for c in desktop-cell-1 desktop-cell-2; do echo "running true" > "$stub/u/cell_state.$c"; done
          echo active > "$stub/u/status.desktop-cell-2"
        else o_arrive upgrade/reopening//yes; fi
        cp "$stub/u/state/cells-desktop.json" "$stub/u/cells.keep"
        python3 -c 'import json,sys; c=json.load(open(sys.argv[1])); json.dump(c[:1] * int(sys.argv[2]), open(sys.argv[1],"w"))' "$stub/u/state/cells-desktop.json" "$([ "$how" = one ] && echo 1 || echo 2)"
        rc=0; out="$(run_u op-o-sc upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_REGISTRY_DOWN=1 STUB_OFFLINE_STAYS_ACTIVE="$([ "$from" = back ] && echo desktop-cell-2)" 2>&1)" || rc=$?
        if [ "$rc" -eq 0 ] || grep -qE '^compose (stop|up|start) |/register' "$stub/u/log"; then fail "O23 ($from, saved: $how): a cell was stopped, started or registered (rc=$rc): $(o_order): $out"; fi
        cp "$stub/u/cells.keep" "$stub/u/state/cells-desktop.json"
        # The same for the opening alone, which registers what is saved.
        rc=0; : > "$stub/u/log"
        printf '%s' "$(python3 -c 'import json,sys; c=json.load(open(sys.argv[1])); print(json.dumps(c[:1] * int(sys.argv[2])))' "$stub/u/cells.keep" "$([ "$how" = one ] && echo 1 || echo 2)")" > "$stub/u/cells.cut"
        STUB_LOG="$stub/u/log" bash -c 'eval "$(sed -n "/^open_pool()/,/^}/p" "$1")"
          CELL1=desktop-cell-1 CELL2=desktop-cell-2 CELLS_FILE="$2" CMD_TIMEOUT=30 DETAIL_LOG=/dev/null
          run_bounded() { shift; "$@"; }; test_hook() { :; }; admin_req() { echo "register $3" >> "$STUB_LOG"; }; gateway_cells() { :; }
          open_pool' _ "$upgrade" "$stub/u/cells.cut" || rc=$?
        if [ "$rc" -eq 0 ] || [ -s "$stub/u/log" ]; then fail "O23 (opening, saved: $how): counted as opened, or registered something (rc=$rc): $(cat "$stub/u/log")"; fi
      done
    done
  }
  # O24: a stop of both cells is in the move file before it is given, and goes out of it only once it is confirmed. So an attempt
  # that finds both cells running and answering, because Docker has not ended that stop yet, stops them itself first.
  o_stop_given() {
    local from="$1" how="$2" out rc=0 want="closed stopped cells opened "
    case "$how" in
      stuck)
        o_two_run "$from"; o_db_is stuck
        run_u op-o-sg "${O17[@]}" STUB_STOP_CUT=kill >/dev/null 2>&1 || rc=$?
        [ "$rc" -eq 137 ] || fail "O24 setup ($from, $how): not killed in the stop (rc=$rc)"
        O17=("${O17[@]/STUB_CELLS_END=never/STUB_CELLS_END=opened}") ;;
      candidate)
        # The stop was for another image, whose checks had not begun.
        o_arrive "$from"; O17=(upgrade TARGET_IMAGE="$F_NEW")
        run_u op-o-sg upgrade TARGET_IMAGE="$O_NEXT" STUB_STOP_CUT=kill >/dev/null 2>&1 || rc=$?
        [ "$rc" -eq 137 ] || fail "O24 setup ($from, $how): not killed in the stop (rc=$rc)" ;;
      after-start)
        # Stopped again because the database came up with other data, which could not be confirmed.
        o_arrive "$from"; O17=(upgrade TARGET_IMAGE="$F_NEW")
        out="$(run_u op-o-sg "${O17[@]}" STUB_DB_NEW_ID=1 STUB_NEW_DATA=1 STUB_STOP_CUT=fail 2>&1)" || true
        grep -q 'could not be confirmed that both cells were stopped again' <<<"$out" || fail "O24 setup ($from, $how): the stop was confirmed: $out"
        rm -f "$stub/u/data_id."* ;;
      full-disk)
        # The same, but the data can't be read for a moment, and nothing can be written any more once the cells were started.
        if [ "$from" = back ]; then o_arrive upgrade///no; O17=(upgrade TARGET_IMAGE="$F_NEW" PULL_TARGET=1 STUB_REGISTRY_DOWN=1)
        else o_arrive "$from"; O17=(upgrade TARGET_IMAGE="$F_NEW"); fi
        out="$(run_u op-o-sg "${O17[@]}" STUB_DATA_ID_NOT=after-start STUB_NO_WRITE=after-start STUB_STOP_CUT=fail 2>&1)" || true
        grep -q 'could not be confirmed that both cells were stopped again' <<<"$out" || fail "O24 setup ($from, $how): the stop was not given, or was confirmed: $out" ;;
    esac
    [ "$(cat "$stub/u/cell_state.desktop-cell-"[12] | sort -u)" = "running true" ] || fail "O24 setup ($from, $how): not both cells run"
    rm -f "$stub/u/old_db."*; : > "$stub/u/log"; rc=0
    out="$(run_u op-o-sg2 "${O17[@]}" 2>&1)" || rc=$?
    o_ended_well "$from" "$rc" "$out" || fail "O24 ($from, $how): the same action did not open the pool: $out"
    # start_again names the database first; going back finds the pool closed already.
    case "$from" in again) want="db $want" ;; back) want="${want#closed }" ;; esac
    [ "$(o_order)" = "$want" ] || fail "O24 ($from, $how): order: $(o_order), want: $want"
    if grep -qs '^STOP_GIVEN=yes' "$stub/u/state/"*-desktop.env; then fail "O24 ($from, $how): the confirmed stop is still in a file"; fi
  }
  # If it can't be written that such a stop may come, no cell is started.
  o_stop_unnoted() {
    local from="$1" out rc=0 more=()
    if [ "$from" = back ]; then o_arrive upgrade///no; more=(PULL_TARGET=1 STUB_REGISTRY_DOWN=1); else o_arrive "$from"; fi
    out="$(run_u op-o-un upgrade TARGET_IMAGE="$F_NEW" "${more[@]}" STUB_NO_WRITE=note 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || grep -qE '^compose up .*-cell-|/register' "$stub/u/log" || ! grep -q "remains CLOSED" <<<"$out"; then fail "O24 ($from, not written): a cell was started, or the pool is not closed: $(o_order): $out"; fi
    out="$(o_step "$out" "${more[@]}")" || [ "$from" = back ] || fail "O24 ($from, not written): the printed step stopped: $out"
    o_open || fail "O24 ($from, not written): the printed step did not open the pool: $out"
  }
  # O25: the move file can't be read a second time. The step that is printed is still the saved one, not that of the image just asked for.
  o_file_cut() {
    local from="$1" out rc=0 line
    o_arrive "$from"
    out="$(run_u op-o-fc "${from%%/*}" TARGET_IMAGE="$O_NEXT" STUB_FILE_CUT=1 2>&1)" || rc=$?
    line="$(grep '^- Next step: ' <<<"$out" || true)"
    if [ "$rc" -eq 0 ] || ! grep -q "failed (database_volume)" <<<"$out"; then fail "O25 ($from): not stopped at the volume: $out"; fi
    if [[ "$line" != *"tell the coordinator"*"pool_upgrade_action=${from%%/*}, "*"pool_upgrade_image_tag=${F_NEW##*:}"* ]] || [[ "$line" == *"${O_NEXT##*:}"* ]]; then fail "O25 ($from): the step is not that of the saved move: $line"; fi
    sed -i.bak '/^X=1$/d' "$stub/u/state/move-desktop.env"; rm -f "$stub/u/state/move-desktop.env.bak"
    out="$(o_step "$out")" || fail "O25 ($from): the printed step stopped: $out"
    o_open || fail "O25 ($from): the printed step did not open the pool: $out"
  }
  # O27: whatever point a move is killed at before anything has changed, with its cells running, offline or stopped:
  # start_again opens the pool on its old image and leaves the database alone. $3: what the cells are like by then.
  o_kill_ends() {
    local act="$1" at="$2" how="${3:-}" args=() more=() c
    case "$act" in
      restore) o_arrive restore///no; args=(RESTORE_MOVE_ID=op-o) ;;
      *) f_reset; args=(TARGET_IMAGE="$F_NEW") ;;
    esac
    if [ "$at" = after_one_registered ]; then more=(STUB_UNEXP_LATE=1 STUB_UNEXP_NB=some); fi
    o_run_killed "$act" "$at" "${args[@]}" "${more[@]}"
    grep -qx 'CELLS_STARTED=no' "$stub/u/state/move-desktop.env" || fail "O27 ($act, $at): the move file does not say that no cell was started"
    if grep -qE '^(PHASE|DB_STATE)=[a-z]' "$stub/u/state/move-desktop.env"; then fail "O27 ($act, $at): the move file says that something was changed"; fi
    if [ "$act/$at" = "upgrade/after_one_offline" ]; then
      for c in 1 2; do if grep -q '^exited' "$stub/u/cell_state.desktop-cell-$c" 2>/dev/null; then fail "O27 ($act, $at): cell $c does not run"; fi; done
    fi
    # Right after the move file was written both cells still take runs.
    if [ "$how" = open ]; then for c in 1 2; do echo active > "$stub/u/status.desktop-cell-$c"; done; fi
    S_TAG=sha-7b9904a s_opens "$act killed at $at${how:+, $how}"
    grep -qx 'TAMMA_ELSA_DESKTOP_IMAGE=.*:sha-7b9904a' "$stub/u/.env" || fail "O27 ($act, $at): .env does not name the old image: $(cat "$stub/u/.env")"
  }
  # Once the database work has begun it refuses, and nothing is any different than before; so does a restore without a backup.
  o_kill_refuses() {
    local act="$1" at="$2" word="$3" why="$4" args=(TARGET_IMAGE="$F_NEW") more=() before="" after="" out="" rc=0
    if [ "$act" = restore ]; then o_arrive upgrade///yes; args=(RESTORE_MOVE_ID=op-o); else f_reset; fi
    o_run_killed "$act" "$at" "${args[@]}"
    if [ "$word" = restore ]; then more=(RESTORE_MOVE_ID=op-o-kill); fi
    before="$(cat "$stub/u/state/move-desktop.env" "$stub/u/.env" "$stub/u"/status.*)"
    out="$(run_u op-o-other "$word" "${more[@]}" 2>&1)" || rc=$?
    after="$(cat "$stub/u/state/move-desktop.env" "$stub/u/.env" "$stub/u"/status.*)"
    if [ "$rc" -eq 0 ] || ! grep -q "failed ($why)" <<<"$out"; then fail "O27 ($act killed at $at, then $word): not refused with $why: $out"; fi
    [ "$before" = "$after" ] || fail "O27 ($act killed at $at, then $word): a file or a cell's state changed: $(diff <(echo "$before") <(echo "$after"))"
    o_vol_untouched "$act killed at $at, then $word"
  }

  # O26: a tag that the other pool has for another image stays as it is: this move refuses and says so. If the other pool has the
  # recorded image, too, or doesn't have the tag, the tag is pointed to that image.
  o_others_tag() {
    local from="$1" how="$2" tag="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a" id=sha256:stub-sha-7b9904a more=() out rc=0 c
    if [ "$from" = back ]; then o_arrive upgrade///no; more=(PULL_TARGET=1 STUB_REGISTRY_DOWN=1)
    else o_arrive upgrade/reopening//yes; tag="$F_NEW" id=sha256:stub-sha-e290001; fi
    for c in desktop-cell-1 desktop-cell-2; do echo "$id" > "$stub/u/running_img.$c"; done
    echo sha256:stub-moved > "$stub/u/tag.$(tr '/:@' '___' <<<"$tag")"
    case "$how" in
      other) printf 'TAMMA_ELSA_SAAS_IMAGE=%s\n' "$tag" >> "$stub/u/.env" ;;
      same) printf 'TAMMA_ELSA_SAAS_IMAGE=%s\n' "$tag" >> "$stub/u/.env"; more+=(STUB_RUNNING_IMAGE_ID_CELL1="$id" STUB_RUNNING_IMAGE_ID_CELL2="$id") ;;
      unread) more+=(STUB_LIVE_REF_RC=1) ;;
    esac
    out="$(run_u op-o-ot upgrade TARGET_IMAGE="$F_NEW" "${more[@]}" 2>&1)" || rc=$?
    if [ "$how" = none ] || [ "$how" = same ]; then
      grep -qF "docker_tag $id $tag" "$stub/u/log" || fail "O26 ($from, $how): the tag was not pointed to the recorded image: $out"
      if [ "$from" = back ]; then went_back "O26 ($from, $how)" "$out" "$tag"; elif ! o_open; then fail "O26 ($from, $how): the pool is not open: $out"; fi
      return 0
    fi
    if [ "$rc" -eq 0 ] || grep -qE '^docker_tag |^compose up |/register' "$stub/u/log"; then fail "O26 ($from, $how): the other pool's tag was changed, or a cell started: $(cat "$stub/u/log")"; fi
    grep -q "saas has the tag ${tag##*:} for another image, or that could not be read; it was left as it is" <<<"$out" || fail "O26 ($from, $how): does not say why: $out"
  }

  # O8: every state a stopped move can leave, and every next dispatch, while a run is open.
  #   open = finishes and opens the pool; back = refused, and the pool is open again on its old image;
  #   kept = refused, nothing changed, and the step it prints opens the pool.
  # same = the recorded image (after a restore: the last upgrade's), newer = another one, old = the image from before the move.
  # late = newer, and the run is seen only by the deciding check. free = newer, with no open run.
  # never = the script does not write this state.
  # again = start_again.
  o_table="$(cat <<'TABLE'
#state                        same newer old  restore reset-same reset-newer again late free
upgrade///no                  back back  back kept    kept       kept        open  back open
upgrade///yes                 kept kept  kept open    kept       kept        kept  kept open
restore///no                  kept kept  kept open    kept       kept        open  kept kept
restore///yes                 kept kept  kept open    kept       kept        kept  kept kept
reset_empty///no              kept kept  kept kept    back       back        open  kept kept
start_again///no              kept kept  kept kept    kept       kept        open  kept kept
restore//restore/no           kept kept  kept open    kept       kept        kept  kept kept
restore//restore/yes          kept kept  kept open    kept       kept        kept  kept kept
reset_empty//reset_empty/no   kept kept  kept open    open       open        kept  kept kept
restore/db_done//no           kept kept  kept open    kept       kept        kept  kept kept
reset_empty/db_done//no       kept kept  kept open    open       kept        kept  kept kept
restore/db_done//yes          kept kept  kept open    kept       kept        kept  kept kept
reset_empty/db_done//yes      kept kept  kept open    open       kept        kept  kept kept
upgrade/reopening//yes        open kept  kept kept    kept       kept        kept  kept open
restore/reopening//yes        kept kept  kept open    kept       kept        kept  kept kept
reset_empty/reopening//yes    kept kept  kept kept    open       kept        kept  kept kept
upgrade/fix_forward//yes      open kept  kept kept    kept       kept        kept  kept open
reset_empty//reset_empty/yes  never
upgrade/db_done/              never
restore/fix_forward/          never
reset_empty/fix_forward/      never
start_again/db_done/          never
start_again/reopening/        never
start_again/fix_forward/      never
upgrade//restore              never
upgrade//reset_empty          never
restore//reset_empty          never
reset_empty//restore          never
start_again//restore          never
start_again//reset_empty      never
TABLE
)"
  o_state() {
    local from="$1" same="$F_NEW" i=0 col want out rc got keep act args; shift
    if [ "$from" = "upgrade/fix_forward//yes" ]; then same="ghcr.io/tam-ma/tamma-elsa:sha-e290002"; fi
    o_arrive "$from"; keep="$(o_kept)"
    cp -pR "$stub/u" "$stub/u.keep"
    for col in same newer old restore reset-same reset-newer again late free; do
      i=$((i + 1)); want="${!i}"; act=upgrade; args=(STUB_OPEN_RUNS=some)
      case "$col" in
        same) args+=(TARGET_IMAGE="$same") ;;
        newer) args+=(TARGET_IMAGE="$O_NEXT") ;;
        old) args+=(TARGET_IMAGE="ghcr.io/tam-ma/tamma-elsa:sha-7b9904a") ;;
        restore) act=restore; args+=(RESTORE_MOVE_ID=op-o) ;;
        reset-same) act=reset_empty; args+=(TARGET_IMAGE="$same") ;;
        reset-newer) act=reset_empty; args+=(TARGET_IMAGE="$O_NEXT") ;;
        again) act=start_again ;;
        late) args+=(TARGET_IMAGE="$O_NEXT" STUB_OPEN_RUNS_LATE=1) ;;
        free) args=(TARGET_IMAGE="$O_NEXT") ;;
      esac
      rm -rf "$stub/u"; cp -pR "$stub/u.keep" "$stub/u"
      rc=0; out="$(run_u op-o-next "$act" "${args[@]}" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] && grep -q '^POOL_MOVE_DONE ' <<<"$out" && o_open; then got=open
      elif [ "$rc" -ne 0 ] && grep -q "is OPEN again on its old image" <<<"$out" && o_open; then got=back
      elif [ "$rc" -ne 0 ] && [ "$(o_kept)" = "$keep" ]; then got=kept
      else got="something else (rc=$rc)"; fi
      echo "O8: $from, $col: $got"
      [ "$got" = "$want" ] || fail "O8 ($from, then $col): $got, want $want: $out"
      if ! o_open; then
        rc=0; out="$(o_step "$out" STUB_OPEN_RUNS=some)" || rc=$?
        o_open || fail "O8 ($from, then $col): the step it printed did not open the pool (rc=$rc): $out"
      fi
    done
    # The same with cells that did not stop cleanly: that stays so, and the step printed then says how to accept it.
    rm -rf "$stub/u"; cp -pR "$stub/u.keep" "$stub/u"
    out="$(o_step "$o_out" STUB_UNCLEAN=1)" || true
    if ! o_open; then out="$(o_step "$out" STUB_UNCLEAN=1)" || true; fi
    o_open || fail "O8 ($from, unclean stop): the printed steps did not open the pool: $out"
  }
  # O8b: a restore was saved, its backup is given up because the old cells are to start again, and they don't start.
  # A restore has nothing to load any more, so the printed step is another one, and it opens the pool.
  o_no_backup() {
    local out runs
    for runs in some none; do
      o_arrive restore///no
      out="$(run_u op-o-again start_again STUB_GOBACK_UP_FAILS=1 2>&1)" || true
      if ! grep -q "failed (start_again)" <<<"$out" || ! grep -q "^BACKUP_FILE=''$" "$stub/u/state/move-desktop.env"; then fail "O8b setup: the backup was not given up: $out"; fi
      out="$(o_step "$out" STUB_OPEN_RUNS="$runs")" || true
      o_open || fail "O8b (open runs: $runs): the printed step did not open the pool: $out"
      [ "$(cat "$stub/u/running_img.desktop-cell-"[12] | sort -u)" = "sha256:stub-sha-7b9904a" ] || fail "O8b (open runs: $runs): the cells do not have the old image"
    done
  }
  # O10: two states have no way out by a dispatch if their saved image does not start. The pool stays closed, and the
  # script says so with the state it found and the image's ID.
  o_no_way_out() {
    local from act id out rc
    for from in "restore/db_done//yes sha-7b9904a" "reset_empty/reopening//yes sha-e290001"; do
      read -r from id <<<"$from"; act="${from%%/*}"
      o_arrive "$from"
      if [ "$act" = "restore" ]; then set -- RESTORE_MOVE_ID=op-o; else set -- TARGET_IMAGE="$F_NEW"; s_gone desktop-cell-1 desktop-cell-2; fi
      rc=0; out="$(run_u op-o-stay "$act" "$@" STUB_UNHEALTHY=1 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || o_open || ! grep -q "tell the coordinator\. The pool stays closed and nothing is lost: ${act}, phase $(cut -d/ -f2 <<<"$from"), database work none, image sha256:stub-${id} (${id})$" <<<"$out"; then
        fail "O10 ($from): the message for the coordinator is missing or incomplete (rc=$rc): $out"
      fi
      if grep -q '^db_drop$' "$stub/u/log"; then fail "O10 ($from): the database was touched"; fi
      rc=0; out="$(run_u op-o-other upgrade TARGET_IMAGE="$O_NEXT" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out"; then fail "O10 ($from): an upgrade was let through: $out"; fi
    done
  }
  # O11: the printed step finishes a reopening of which one cell is missing, whatever the other one's stop or the
  # check of the unfinished runs says each time.
  o_cell_missing() {
    local bad out
    for bad in STUB_UNCLEAN=1 STUB_UNEXP_NB=unknown; do
      o_arrive upgrade/reopening//yes; s_gone desktop-cell-1
      out="$(o_step "$o_out" "$bad")" || true
      if ! o_open; then out="$(o_step "$out" "$bad")" || true; fi
      o_open || fail "O11 ($bad): the printed steps did not open the pool: $out"
    done
  }

  # O12: start_again. The pool has no running cell, no move is open, and the database has a run that waits.
  s_state() { cat "$stub/u/.env" "$stub/u/state/done-desktop.env" "$stub/u/pool-desktop.env"; ls "$stub/u/state"; }
  s_opens() {
    local what="$1" tag="${S_TAG:-sha-e290001}" out; shift
    out="$(run_u op-s-again start_again STUB_OPEN_RUNS=some "$@" 2>&1)" || fail "O12 ($what): failed: $out"
    grep -q "^POOL_MOVE_DONE action=start_again pool=desktop tag=${tag}\$" <<<"$out" || fail "O12 ($what): no POOL_MOVE_DONE: $out"
    o_open || fail "O12 ($what): the pool is not open"
    [ "$(cat "$stub/u/running_img.desktop-cell-"[12] | sort -u)" = "sha256:stub-${tag}" ] || fail "O12 ($what): the cells do not have the recorded image"
    if grep -qE '^db_(drop|restore|dump)$' "$stub/u/log"; then fail "O12 ($what): the database was emptied, loaded or dumped"; fi
    if grep '^compose up ' "$stub/u/log" | grep -qv -- '--no-recreate'; then fail "O12 ($what): a container could have been replaced"; fi
  }
  s_refuses() {
    local what="$1" code="$2" keep out rc=0; shift 2
    keep="$(s_state)"
    out="$(run_u op-s-no start_again STUB_OPEN_RUNS=some "$@" 2>&1)" || rc=$?
    if [ "$rc" -eq 0 ] || ! grep -q "failed ($code)" <<<"$out" || ! grep -q 'Do nothing by hand and tell the coordinator\|^- Next step: do nothing by hand and tell the coordinator' <<<"$out"; then fail "O12 ($what): not refused with $code: $out"; fi
    if grep -qE '/offline|/register|^docker_tag |^db_(drop|restore)$|^compose (stop|up) .*-cell-' "$stub/u/log" || [ "$(s_state)" != "$keep" ]; then fail "O12 ($what): something was touched: $(cat "$stub/u/log")"; fi
  }
  o_again_opens() {
    local keep
    s_done; keep="$(s_state)"; s_gone desktop-cell-1 desktop-cell-2; s_opens "both removed"
    [ "$(s_state | grep -v '^cells-\|^flows-\|^detail-')" = "$(grep -v '^cells-\|^flows-\|^detail-' <<<"$keep")" ] || fail "O12: the settings or the record changed"
    s_done; s_stop desktop-cell-1 desktop-cell-2; s_opens "both stopped"
    s_done; s_gone desktop-cell-1; s_stop desktop-cell-2; s_opens "one removed, one stopped"
    # It does not need the other pool.
    s_done; s_gone desktop-cell-1 desktop-cell-2; s_opens "the other pool is closed" STUB_SAAS_STATUS=offline
    # The tag names another image by now: the recorded one is on the host and is the one that starts.
    s_done; s_gone desktop-cell-1 desktop-cell-2; echo "sha256:stub-moved" > "$stub/u/tag.$(tr '/:@' '___' <<<"$F_NEW")"; s_opens "the tag was moved"
    # The way to the flow store is started with the database, if the pool has one.
    s_done; s_gone desktop-cell-1 desktop-cell-2; echo 'FLOWS_DESKTOP_RELAY_HOST=relay.example' >> "$stub/u/.env"; s_opens "with a relay"
    grep -q '^compose up .*--no-recreate .*elsa-desktop-db flow-store-desktop$' "$stub/u/log" || fail "O12: the database or the way to the flow store was not started: $(grep '^compose up' "$stub/u/log")"
  }
  o_again_refuses() {
    local env="$stub/u/.env" c
    for c in 1 2; do s_done; s_gone "desktop-cell-$c"; s_refuses "cell $((3 - c)) runs" start_again_cell_runs; done
    s_done; s_refuses "both run" start_again_cell_runs
    s_done; s_gone desktop-cell-1 desktop-cell-2; sed -i.bak 's/sha-e290001/sha-e290002/' "$env"; rm -f "$env.bak"; s_refuses "another tag in .env" start_again_other_tag
    s_done; s_gone desktop-cell-1 desktop-cell-2; sed -i.bak '/^TAMMA_ELSA_/d' "$env"; rm -f "$env.bak"; s_refuses "no tag in .env" start_again_other_tag
    s_done; s_gone desktop-cell-1; s_stop desktop-cell-2; echo "sha256:stub-moved" > "$stub/u/running_img.desktop-cell-2"; s_refuses "a stopped cell has another image" start_again_other_image
    s_done; s_gone desktop-cell-1 desktop-cell-2; : > "$stub/u/tag.sha256_stub-sha-e290001"
    s_refuses "the tag has another image, the recorded one is gone" start_again_image_gone PULL_TARGET=1 STUB_PULL_REPUBLISH_ID=sha256:stub-moved
    s_done; s_gone desktop-cell-1 desktop-cell-2; rm "$stub/u/state/done-desktop.env"; touch "$stub/u/state/done-desktop.env.gone"
    s_state() { cat "$stub/u/.env" "$stub/u/pool-desktop.env"; ls "$stub/u/state"; }
    s_refuses "no record" start_again_no_record
    s_state() { cat "$stub/u/.env" "$stub/u/state/done-desktop.env" "$stub/u/pool-desktop.env"; ls "$stub/u/state"; }
    s_done; s_gone desktop-cell-1 desktop-cell-2; echo 'FLOWS_CHANNEL=staging' >> "$env"; s_refuses "another flow channel" flow_channel_changed
    s_done; s_gone desktop-cell-1 desktop-cell-2; s_refuses "the gateway does not answer" preflight_gateway STUB_GATEWAY_DOWN=1
    for c in missing fails; do s_done; s_gone desktop-cell-1 desktop-cell-2; s_refuses "the database's answer: $c" start_again_database STUB_OPEN_RUNS="$c"; done
    # It takes nothing but the pool.
    local rc=0 out
    out="$(run_u op-s-tag start_again TARGET_IMAGE="$F_NEW" 2>&1)" || rc=$?
    [ "$rc" -eq 2 ] || fail "O12: took an image tag (rc=$rc): $out"
  }
  # Killed before the first cell starts and with both of them running: the next dispatch finishes, no other one goes on.
  o_again_killed() {
    local at job out rc
    for at in after_stop after_one_registered; do
      s_done; s_gone desktop-cell-1; s_stop desktop-cell-2; rm -f "$stub/o.marker"
      ( run_u op-s-kill start_again STUB_OPEN_RUNS=some TEST_KILL_AT="$at" TEST_KILL_MARKER="$stub/o.marker" >/dev/null 2>&1 ) & job=$!
      kill_move start_again "$stub/o.marker" "$job"
      rc=0; out="$(run_u op-s-other upgrade TARGET_IMAGE="$O_NEXT" 2>&1)" || rc=$?
      if [ "$rc" -eq 0 ] || ! grep -q "failed (other_action)" <<<"$out"; then fail "O12 (killed at $at): another action was let through: $out"; fi
      : > "$stub/u/log"; s_opens "repeated after a kill at $at"
    done
  }

  # O9: two things that stop the same step. The step printed at the second one keeps what the first one needed, and
  # still sends the person to the log first.
  o_two_refusals() {
    local out n=0
    o_arrive upgrade/fix_forward//yes; out="$o_out"
    while [ "$n" -lt 3 ] && ! o_open; do n=$((n + 1)); out="$(o_step "$out" STUB_UNCLEAN=1 STUB_UNEXP_NB=unknown)" || true; done
    o_open || fail "O9: the printed steps never opened the pool: $out"
    o_arrive upgrade/fix_forward//yes
    out="$(o_step "$o_out" STUB_UNCLEAN=1 STUB_UNEXP_NB=unknown ACCEPT_UNCLEAN_STOP=1)" || true
    grep -q '^- Next step: look at the log of the named cell first, then .*pool_upgrade_accept_unclean_stop=true.*pool_upgrade_accept_unexpected_runs=true' <<<"$out" || fail "O9: the step does not name both, or not the log first: $out"
    # What this attempt accepted without need is not carried on.
    o_arrive upgrade/fix_forward//yes
    out="$(o_step "$o_out" STUB_UNHEALTHY=1 ACCEPT_UNCLEAN_STOP=1 ACCEPT_UNEXPECTED_RUNS=1)" || true
    if ! grep -q '^- Next step: ' <<<"$out" || grep '^- Next step: ' <<<"$out" | grep -q 'pool_upgrade_accept_'; then fail "O9: the step accepts what did not come up: $out"; fi
  }
  # The script's own lists of actions, phases and database work: one without a line here fails.
  o_words() { sed -nE "s/.*\"$1\": (sq \+ \"\|)?\"?([a-z_|]+)\".*/\2/p" "$upgrade" | tr '|' '\n'; }
  o_acts="$(o_words MOVE_ACTION)" o_phases="$(o_words PHASE)" o_dbs="$(o_words DB_STATE)"
  if [ "$(wc -w <<<"$o_acts")" -lt 3 ] || [ "$(wc -w <<<"$o_phases")" -lt 3 ] || [ "$(wc -w <<<"$o_dbs")" -lt 2 ]; then fail "O8: could not read the script's own actions and phases"; fi
  for a in $o_acts; do
    for p in "" $o_phases; do grep -q "^${a}/${p}/" <<<"$o_table" || fail "O8: no line for action=$a phase=${p:-none}"; done
    for d in $o_dbs; do grep -q "^${a}//${d}" <<<"$o_table" || fail "O8: no line for action=$a with database work=$d"; done
  done

  : > "$stub/o.states"; export STUB_STATES="$stub/o.states"
  o_jobs=()
  o_run() {
    local name="$1"; shift
    while [ "$(jobs -rp | wc -l)" -ge 4 ]; do wait -n || true; done
    ( mkdir "$stub/$name"; cp -pR "$stub/u" "$stub/$name/u"; stub="$stub/$name"; failures=0; "$@"; echo "$failures" > "$stub/failures" ) > "$stub/$name.out" 2>&1 &
    o_jobs+=("$name")
  }
  for from in upgrade/reopening//yes upgrade/fix_forward//yes; do o_run "o1-${from//\//-}" o_takeover "$from"; done
  o_run o2-fresh o_sessions fresh sha-e290001
  o_run o2-backup o_sessions upgrade///yes sha-e300001
  o_run o2-forward o_sessions upgrade/reopening//yes sha-e300001
  for from in upgrade/reopening//yes reset_empty/reopening//yes upgrade/fix_forward//yes reset_empty/db_done//yes; do o_run "o6-${from//\//-}" o_moved_tag "$from"; done
  o_run o1b o_restore_over; o_run o9 o_two_refusals; o_run o8b o_no_backup; o_run o10 o_no_way_out; o_run o11 o_cell_missing; o_run o13 o_db_image; o_run o14 o_db_no_pull
  o_run o18-new o_vol_new; o_run o18-unnamed o_vol_unnamed; o_run o19 o_drain_killed; o_run o20 o_saved_step; o_run o21 o_live_tag; o_run o22 o_bad_start_time
  for w in started drop load start back; do o_run "o18-$w" o_vol_late "$w"; done
  o_run o18-not-ready o_vol_not_ready
  for w in new blinks first reopening back right; do o_run "o18-broken-$w" o_vol_broken "$w"; done
  o_run o23 o_saved_cells
  for w in "reopening stuck" "back stuck" "again stuck" "upgrade/reopening//yes candidate" "upgrade/reopening//yes after-start" "back full-disk" "upgrade/reopening//yes full-disk"; do
    read -r -a sg_args <<<"$w"; o_run "o24-${sg_args[0]//\//-}-${sg_args[1]}" o_stop_given "${sg_args[@]}"
  done
  for from in back upgrade/reopening//yes; do o_run "o24-unnoted-${from//\//-}" o_stop_unnoted "$from"; done
  for from in upgrade///no upgrade/reopening//yes; do o_run "o25-${from//\//-}" o_file_cut "$from"; done
  for from in back reopening; do for w in other unread same none; do o_run "o26-$from-$w" o_others_tag "$from" "$w"; done; done
  o27=0
  for w in "ends upgrade after_one_offline" "ends upgrade after_one_offline open" "ends upgrade during_stop" "ends upgrade after_stop" "ends upgrade during_write_settings" "ends upgrade after_one_registered" \
    "ends reset_empty after_one_offline" "ends reset_empty during_stop" "ends reset_empty after_stop" "ends restore during_stop" "ends restore after_stop" \
    "refuses reset_empty between_drop_and_create start_again other_action" "refuses restore between_drop_and_create start_again other_action" \
    "refuses restore during_load start_again other_action" "refuses upgrade after_one_offline restore restore_no_backup"; do
    o27=$((o27 + 1)); read -r -a ke_args <<<"$w"; o_run "o27-$o27" "o_kill_${ke_args[0]}" "${ke_args[@]:1}"
  done
  o18=0
  for vb in "upgrade///no upgrade named" "upgrade///no upgrade down" "upgrade///yes restore both-other" "upgrade///yes upgrade unread" "restore//restore/yes restore both-other" \
    "reset_empty/db_done//yes reset_empty named" "upgrade/reopening//yes upgrade on-other" "upgrade/reopening//yes upgrade new-data" "none start_again named" "none start_again down"; do
    o18=$((o18 + 1)); read -r -a vb_args <<<"$vb"; o_run "o18-$o18" o_vol_begun "${vb_args[@]}"
  done
  for w in upgrade restore back again killed-upgrade killed-restore none two; do o_run "o16-$w" o_new_db_id "$w"; done
  o_run o15 o_db_down_new
  o17=0
  for od in "o_old_db reopening removed opened" "o_old_db reopening stopped later" "o_old_db reopening other-image opened" "o_old_db reopening other-name later" \
    "o_old_db back removed opened" "o_old_db back stopped later" "o_old_db again removed opened" "o_old_db again stopped later" \
    "o_old_db reopening removed opened STUB_UNCLEAN=1" "o_old_db reopening other-image opened STUB_UNCLEAN=1" "o_old_db back removed opened STUB_UNCLEAN=1" "o_old_db again removed opened STUB_UNCLEAN=1" \
    "o_old_db reopening back opened" "o_old_db reopening back never" "o_old_db reopening back-one later" "o_old_db back back later" "o_old_db back back never" "o_old_db again back opened" "o_old_db again back never" \
    "o_old_db reopening runs opened STUB_NO_START_TIME=elsa-desktop-db" "o_old_db back runs opened STUB_NO_START_TIME=desktop-cell-2" "o_old_db again runs opened STUB_NO_START_TIME=elsa-desktop-db" \
    "o_old_db_killed reopening back after_stop_for_database" "o_old_db_killed back back after_stop_for_database" "o_old_db_killed again back after_stop_for_database" "o_old_db_killed again back up" \
    "o_old_db_unsure reopening back" "o_old_db_unsure back back" "o_old_db_unsure again back" \
    "o_old_db reopening stuck never STUB_UNCLEAN=1" "o_old_db back stuck never STUB_UNCLEAN=1" "o_old_db again stuck never STUB_UNCLEAN=1" \
    "o_stuck_again reopening" "o_stuck_again back" "o_stuck_again again" "o_old_db_killed reopening stuck after_stop_for_database" \
    "o_old_db_none reopening STUB_ANSWERS_LATE=3" "o_old_db_none again STUB_ANSWERS_LATE=3" \
    "o_old_db_none reopening" "o_old_db_none back" "o_old_db_none again" \
    "o_old_db_killed reopening removed after_stop_for_database" "o_old_db_killed back removed after_stop_for_database" "o_old_db_killed again removed after_stop_for_database" \
    "o_old_db_killed reopening other-image after_stop_for_database" "o_old_db_killed reopening other-image up" \
    "o_old_db_unsure reopening removed" "o_old_db_unsure back removed" "o_old_db_unsure again removed" "o_old_db_unsure reopening other-image" "o_old_db_unread"; do
    o17=$((o17 + 1)); read -r -a od_args <<<"$od"; o_run "o17-$o17" "${od_args[@]}"
  done
  o15=0
  for dd in "upgrade///no upgrade removed" "upgrade///no upgrade stopped" "upgrade///yes upgrade removed" "upgrade///yes restore stopped" "reset_empty/db_done//yes reset_empty removed" \
    "upgrade/reopening//yes upgrade stopped" "none start_again removed" "none start_again stopped"; do
    o15=$((o15 + 1)); read -r -a dd_args <<<"$dd"; o_run "o15-$o15" o_db_down "${dd_args[@]}"
  done
  o14=0
  for dp in "upgrade///no upgrade" "upgrade///yes upgrade" "upgrade///yes restore" "reset_empty///no reset_empty" \
    "reset_empty/db_done//yes reset_empty" "upgrade/reopening//yes upgrade" "upgrade///no start_again" "none start_again"; do
    o14=$((o14 + 1)); o_run "o14-$o14" o_db_pull "${dp% *}" "${dp#* }"
  done
  o_run o12-opens o_again_opens; o_run o12-refuses o_again_refuses; o_run o12-killed o_again_killed
  o_run o3 o_missing; o_run o4 o_reset_back; o_run o5 o_failed_read; o_run o7 o_before
  while read -r from cols; do
    # shellcheck disable=SC2086
    case "$from $cols" in \#*|*" never") ;; *) o_run "o8-${from//\//-}" o_state "$from" $cols ;; esac
  done <<<"$o_table"
  wait
  for name in "${o_jobs[@]}"; do
    grep -h '^O8: ' "$stub/$name.out" || true
    if [ "$(cat "$stub/$name/failures" 2>/dev/null)" != "0" ]; then grep -v '^O8: ' "$stub/$name.out" >&2 || true; fail "$name failed"; fi
    rm -rf "${stub:?}/$name"
  done
  # Whatever state any of these moves has written is one that a stopped move can leave: it needs a line above.
  while read -r state; do
    grep -qE "^${state} +(open|back|kept) " <<<"$o_table" || fail "O8: the script wrote the state ${state}, which has no line of its own or counts as never written"
  done < <(sort -u "$stub/o.states")
  unset STUB_STATES
  echo "PASS group: open runs and the step that opens the pool (O1-O26)"
  fi

  rm -f "$stub/u/state/move-desktop.env" "$stub/u/state/done-desktop.env" "$stub/u/state/pin-desktop.env" "$stub/u/cell_state."* "$stub/u/running_img."*
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-c9dc5e4\n' > "$stub/u/.env"
fi

if [ "$part" != open-runs ]; then
# M10: REAL invoke-pool-move.sh refuses unlisted/unknown target engine (including sha-b1be75c) BEFORE SSH,
#      even if ALLOW_UNLISTED_TARGET_ENGINE=1 and PAUSED_RUNS_SCRIPT=<fake> are set!
mkdir -p "$stub/m10/bin" "$stub/m10/ssh"
: > "$stub/m10/ssh/id"; : > "$stub/m10/ssh/known_hosts"
cat > "$stub/m10/fake-paused-runs.sh" <<'FAKE'
#!/usr/bin/env bash
echo 99
FAKE
cat > "$stub/m10/bin/ssh" <<'STUB'
#!/usr/bin/env bash
echo "SSH_CALLED" >&2; exit 99
STUB
chmod +x "$stub/m10/bin/ssh" "$stub/m10/fake-paused-runs.sh"
for bad_tag in sha-b1be75c sha-deadbee; do
  rc=0; out_inv="$(ADMIN_TOKEN="tok" RUN_ATTEMPT="1" ALLOW_UNLISTED_TARGET_ENGINE=1 PAUSED_RUNS_SCRIPT="$stub/m10/fake-paused-runs.sh" \
    SSH_BIN="$stub/m10/bin/ssh" SCP_BIN="$stub/m10/bin/ssh" \
    bash "$invoke" "op-inv-${bad_tag}" upgrade desktop "$bad_tag" 0 local@host 22 "$stub/m10/ssh" 2>&1)" || rc=$?
  if [ "$rc" -eq 0 ] || grep -q "SSH_CALLED" <<<"$out_inv" || ! grep -q "not in .*/paused-runs.sh" <<<"$out_inv"; then
    fail "M10 (${bad_tag}): invoke-pool-move.sh did not refuse unlisted tag before SSH (env overrides ignored)! rc=$rc out=$out_inv"
  fi
done

# M11: apply-pool-pins.sh normal-deploy engine guard:
#   (a) pre-move 7b9904a (no move/pin state), unchanged tag -> works;
#   (b) after a move (pin cleared), tag changed BACK to 7b9904a -> refused, nothing touched;
#   (c) tag changed FORWARD without a move -> refused, nothing touched;
#   (d) tag unchanged -> works;
#   (e) after a real restore back to 7b9904a -> subsequent normal deploy with 7b9904a works.
mkdir -p "$stub/m11/bin" "$stub/m11/state"
cat > "$stub/m11/bin/timeout" <<'STUB'
#!/usr/bin/env bash
while [ "$#" -gt 0 ]; do
  case "$1" in -k) shift 2 ;; -*) shift ;; *) shift; break ;; esac
done
exec "$@"
STUB
cat > "$stub/m11/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
  ps) echo "cid-desktop-cell-1" ;;
  inspect) cat "$M11_DIR/running_id" ;;
  image)
    shift 2 # image inspect
    ref="${@: -1}"
    printf 'sha256:id-%s\n' "${ref##*:}" ;;
  exec)
    if [ "${M11_HEALTH_BAD:-0}" = "1" ]; then exit 1; fi
    printf '{"ready":true,"flows":{"channel":"%s","seq":1,"checked_at":"2026-01-01T00:00:00Z","last_failure":null}}\n' "${M11_FLOW_CHANNEL:-production}" ;;
esac
STUB
chmod +x "$stub/m11/bin/timeout" "$stub/m11/bin/docker"
run_pins_m11() {
  local old_t="$1" new_t="$2" run_t="$3"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:%s\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:%s\n' "$old_t" "$old_t" > "$stub/m11/old.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:%s\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:%s\n' "$new_t" "$old_t" > "$stub/m11/new.env"
  printf 'sha256:id-%s\n' "$run_t" > "$stub/m11/running_id"
  PATH="$stub/m11/bin:$PATH" M11_DIR="$stub/m11" \
    SAVED_ELSA_TAG_DESKTOP="$new_t" SAVED_ELSA_TAG_SAAS="$old_t" \
    bash "$pins" "$stub/m11/old.env" "$stub/m11/new.env" "$stub/m11/state" "desktop-cell-1=desktop saas-cell-1=saas"
}
# (a) pre-move 7b9904a unchanged -> works
out_a="$(run_pins_m11 sha-7b9904a sha-7b9904a sha-7b9904a 2>&1)" || fail "M11a (pre-move 7b9904a unchanged) failed: $out_a"
# (b) after move to sha-e290000, tag changed back to 7b9904a -> refused (exit 3)
rc=0; out_b="$(run_pins_m11 sha-e290000 sha-7b9904a sha-e290000 2>&1)" || rc=$?
if [ "$rc" -ne 3 ] || ! grep -q "Engine change refused" <<<"$out_b"; then
  fail "M11b (back to 7b9904a) not refused: rc=$rc out=$out_b"
fi
# (c) tag changed forward without a move -> refused (exit 3)
rc=0; out_c="$(run_pins_m11 sha-7b9904a sha-e290000 sha-7b9904a 2>&1)" || rc=$?
if [ "$rc" -ne 3 ] || ! grep -q "Engine change refused" <<<"$out_c"; then
  fail "M11c (forward without move) not refused: rc=$rc out=$out_c"
fi
# (d) unchanged after move -> works
out_d="$(run_pins_m11 sha-e290000 sha-e290000 sha-e290000 2>&1)" || fail "M11d (unchanged after move) failed: $out_d"
# (e) after real restore back to 7b9904a -> subsequent normal deploy with 7b9904a works
out_e="$(run_pins_m11 sha-7b9904a sha-7b9904a sha-7b9904a 2>&1)" || fail "M11e (after restore to 7b9904a) failed: $out_e"

# B1: apply-pool-pins.sh flow channel guard (same, changed, no cells, unreadable).
mkdir -p "$stub/b1/state"
run_pins_b1() {
  local want_rc="$1" what="$2" ch_in="$3"; shift 3
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n' > "$stub/b1/old.env"
  printf 'TAMMA_ELSA_DESKTOP_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\nTAMMA_ELSA_SAAS_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\n%s' \
    "${ch_in:+FLOWS_CHANNEL=${ch_in}$'\n'}" > "$stub/b1/new.env"
  local rc=0 out=""
  out="$(PATH="$stub/pins/bin:$PATH" env "$@" \
    SAVED_ELSA_TAG_DESKTOP="sha-7b9904a" SAVED_ELSA_TAG_SAAS="sha-7b9904a" \
    bash "$pins" "$stub/b1/old.env" "$stub/b1/new.env" "$stub/b1/state" "${b1_entries:-desktop-cell-1=desktop saas-cell-1=saas}" 2>&1)" || rc=$?
  [ "$rc" -eq "$want_rc" ] || fail "B1 ($what): rc=$rc, want $want_rc ($out)"
  printf '%s' "$out"
}
b1_cells="desktop-cell-1=sha256:c saas-cell-1=sha256:c"
b1_imgs="sha-7b9904a=sha256:c"
# A wrong exit code counts, also when the output is taken.
cp "$failed" "$stub/b1/failed"
out_b1_wrong="$(run_pins_b1 3 "wrong on purpose" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" 2>&1)"
counted=$(($(wc -l < "$failed") - $(wc -l < "$stub/b1/failed")))
cp "$stub/b1/failed" "$failed"
if [ "$counted" -ne 1 ] || ! grep -q "rc=0, want 3" <<<"$out_b1_wrong"; then fail "B1: a wrong exit code inside \$(...) counted $counted times: $out_b1_wrong"; fi
run_pins_b1 0 "same channel" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_FLOW_CHANNEL="production" >/dev/null
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\nPIN_TAG=sha-7b9904a\n' > "$stub/b1/state/pin-desktop.env"
out_b1_chg="$(run_pins_b1 3 "changed channel" "staging" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_FLOW_CHANNEL="production")"
if ! grep -q "production" <<<"$out_b1_chg" || ! grep -q "staging" <<<"$out_b1_chg" || [ ! -f "$stub/b1/state/pin-desktop.env" ]; then
  fail "B1 (changed channel): must name both channels and keep pin untouched: $out_b1_chg"
fi
rm -f "$stub/b1/state/pin-desktop.env"
run_pins_b1 3 "no cells" "staging" PINS_CELLS="" PINS_IMAGES="" | grep -q 'pool_upgrade_action=start_again' || fail "B1 (no cells): the way back is not named"
run_pins_b1 3 "unreadable health" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_BAD=1 >/dev/null
run_pins_b1 3 "unreadable health and container" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_BAD=1 PINS_ENV_BAD=1 PINS_ENV_CHANNEL=production >/dev/null
# A cell that is down counts with the channel of its container, so a deploy can repair it.
out_b1_down="$(run_pins_b1 0 "one cell down" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_DOWN="desktop-cell-1" PINS_ENV_CHANNEL=production)"
if ! grep -q "Cell desktop-cell-1 does not answer; its container is set to flow channel production" <<<"$out_b1_down" || grep -q "Cell saas-cell-1" <<<"$out_b1_down" || grep -q "ASPNETCORE" <<<"$out_b1_down"; then
  fail "B1 (one cell down): must name only that cell and print no other setting: $out_b1_down"
fi
run_pins_b1 0 "every cell down" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_BAD=1 PINS_ENV_CHANNEL=production >/dev/null
run_pins_b1 3 "cell down, changed channel" "staging" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_BAD=1 PINS_ENV_CHANNEL=production >/dev/null
b1_entries="desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas" run_pins_b1 3 "cell down on another channel than the others" "production" PINS_CELLS="desktop-cell-1=sha256:c desktop-cell-2=sha256:c saas-cell-1=sha256:c" PINS_IMAGES="$b1_imgs" PINS_DOWN="desktop-cell-1" PINS_ENV_CHANNEL=staging >/dev/null
run_pins_b1 3 "cell down, another image" "production" PINS_CELLS="desktop-cell-1=sha256:other saas-cell-1=sha256:c" PINS_IMAGES="$b1_imgs" PINS_DOWN="desktop-cell-1" PINS_ENV_CHANNEL=production >/dev/null
run_pins_b1 3 "an answer without a channel, whatever the container says" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_NO_FLOWS=1 PINS_ENV_CHANNEL=production >/dev/null
# An answer that breaks off is asked for once more and then refused; the container's settings don't stand in for it.
run_pins_b1 3 "half an answer" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='{"flows":{"chan' PINS_ENV_CHANNEL=production >/dev/null
run_pins_b1 3 "another channel, then broken off" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='{"flows":{"channel":"staging"}}' PINS_BREAKS_CODE=28 PINS_ENV_CHANNEL=production >/dev/null
: > "$stub/b1/asked"
run_pins_b1 0 "broken off once" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='{"flows":{"chan' PINS_BREAKS_ONCE=1 PINS_ASKED="$stub/b1/asked" PINS_FLOW_CHANNEL=production >/dev/null
: > "$stub/b1/asked"
out_b1_half="$(run_pins_b1 0 "half an answer, then none at all" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='{"flows":{"chan' PINS_BREAKS_ONCE=1 PINS_ASKED="$stub/b1/asked" PINS_HEALTH_BAD=1 PINS_ENV_CHANNEL=production)"
grep -q "Cell desktop-cell-1 does not answer; its container is set to flow channel production" <<<"$out_b1_half" || fail "B1 (half an answer, then none at all): must say that the container's setting counts: $out_b1_half"
: > "$stub/b1/asked"
run_pins_b1 3 "half an answer, then none at all, changed channel" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='{"flows":{"chan' PINS_BREAKS_ONCE=1 PINS_ASKED="$stub/b1/asked" PINS_HEALTH_BAD=1 PINS_ENV_CHANNEL=staging >/dev/null
run_pins_b1 0 "docker could not run the command" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_BREAKS_OFF='OCI runtime exec failed' PINS_BREAKS_CODE=126 PINS_ENV_CHANNEL=production >/dev/null
out_b1_odd="$(run_pins_b1 3 "a channel nobody knows" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_BAD=1 PINS_ENV_CHANNEL=not-a-channel)"
if grep -q "not-a-channel" <<<"$out_b1_odd"; then fail "B1 (a channel nobody knows): must not print the value: $out_b1_odd"; fi
run_pins_b1 3 "missing flows.channel" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_HEALTH_NO_FLOWS=1 >/dev/null

# B2: apply-pool-pins.sh checks images and channels of the same containers, and they have to be there at the end, too.
#     Two pools with one cell each: the containers are listed twice for each pool, once before the checks and once after.
for lists in 1 2 3; do
  : > "$stub/b1/listed"
  out_b2="$(run_pins_b1 3 "new containers after list $lists" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_THEN=new PINS_LISTS="$lists" PINS_LISTED="$stub/b1/listed")"
  grep -q "got other cell containers while it was checked" <<<"$out_b2" || fail "B2 (new containers after list $lists): no clear refusal: $out_b2"
done
: > "$stub/b1/listed"
run_pins_b1 0 "new containers after the last look" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_THEN=new PINS_LISTS=4 PINS_LISTED="$stub/b1/listed" >/dev/null
: > "$stub/b1/listed"
printf 'PIN_IMAGE=ghcr.io/tam-ma/tamma-elsa:sha-7b9904a\nPIN_TAG=sha-7b9904a\n' > "$stub/b1/state/pin-desktop.env"
run_pins_b1 3 "no answer at the last look" "production" PINS_CELLS="$b1_cells" PINS_IMAGES="$b1_imgs" PINS_THEN=down PINS_LISTS=2 PINS_LISTED="$stub/b1/listed" >/dev/null
[ -f "$stub/b1/state/pin-desktop.env" ] || fail "B2 (no answer at the last look): a refused deploy cleared a pin"
rm -f "$stub/b1/state/pin-desktop.env"
# The rollout lists the containers of a cell as this check does; its own tests refuse a second one, too.
for f in com.docker.compose.project= com.docker.compose.service= com.docker.compose.oneoff=False; do
  for list in "$pins" "$roll"; do
    grep -A1 'docker ps -aq --no-trunc' "$list" | sed 's/\$PROJECT_LABEL/com.docker.compose.project=/' | grep -qF "$f" || fail "B2: $list lists containers without $f"
  done
done
out_b2="$(run_pins_b1 3 "two containers of one cell" "production" PINS_CELLS="$b1_cells saas-cell-1=sha256:c" PINS_IMAGES="$b1_imgs")"
grep -q "Pool saas has more than one container of saas-cell-1" <<<"$out_b2" || fail "B2 (two containers of one cell): no clear refusal: $out_b2"

# B3: rehearse.sh, the wait for all cells after a deploy, with a clock of its own: only sleep and a slow collection move it.
# shellcheck disable=SC2030,SC2031,SC2034,SC2329 # called and read by the code taken from rehearse.sh; a subshell's clock is its own
{
b3_start=1798531200
b3_code="$(awk '/^(only_a_late_read|say_late_reads|read_after_the_stores|all_cells_as_before)\(\) \{$/ { on = 1 } on { print } /^}$/ { on = 0 }' "$rehearse")"
# b3_rows <last_failure of saas-cell-2> <seconds after the stores were up again, for each cell>...
b3_rows() {
  local failure="$1" c failed at; shift
  for c in desktop-cell-1 desktop-cell-2 saas-cell-1 saas-cell-2; do
    failed=null; if [ "$c" = "saas-cell-2" ]; then failed="$failure"; fi
    at="$(jq -rn --argjson at "$((b3_start + $1))" '$at | todate | sub("Z$"; ".9876543+00:00")')"; shift
    printf '%s\t%s\timage\t-\t1\t%s\t-\n' "$c" "${c%%-*}" "$(printf '{"ready":true,"pool":"%s","cell_id":"%s","flows":{"channel":"production","seq":1,"checked_at":"%s","last_failure":%s}}' \
      "${c%%-*}" "$c" "$at" "$failed" | base64 | tr -d '\n')"
  done
}
# run_b3 <pass, or the reason of the refusal> <what>: b3_answer <n> prints the rows of the n-th collection. Leaves the log in $out_b3.
run_b3() {
  local rc=0
  mkdir -p "$stub/b3"; : > "$stub/b3/left"; rm -f "$stub/b3/last"
  out_b3="$(
    set -euo pipefail
    eval "$b3_code"
    WORK_DIR="$stub/b3" GATEWAY_URL=http://gateway STORES_AT="$b3_start" n=0
    CELL_ENTRIES=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
    sleep() { SECONDS=$((SECONDS + $1)); }
    curl() { : > "$stub/b3/last"; printf '{"status":"ready"}\n'; }
    # b3_slow_end: the look at the cells after the gateway takes this long.
    read_cells() { CELL_STATES="the same"; if [ -f "$stub/b3/last" ]; then SECONDS=$((SECONDS + ${b3_slow_end:-0})); fi; }
    # b3_ends: a check that finds something ends with this status, as if it had been stopped.
    bash() { local status=0; command bash "$@" || status=$?; [ "$status" -eq 0 ] || status="${b3_ends:-$status}"; return "$status"; }
    as_deployed() {
      n=$((n + 1))
      if [ "$1" = "timeout" ]; then echo "$SECONDS $4" >> "$stub/b3/left"; fi
      b3_answer "$n"
    }
    SECONDS=0 STORES_START=0
    all_cells_as_before "leg" 2>&1
  )" || rc=$?
  if [ "$1" = "pass" ]; then
    [ "$rc" -eq 0 ] || fail "B3 ($2): refused: $out_b3"
  elif [ "$rc" -eq 0 ] || ! grep -qF "$1" <<<"$out_b3"; then
    fail "B3 ($2): rc=$rc, want a refusal with '$1': $out_b3"
  fi
}
b3_not_in_time="the cells did not get healthy and stay so"
b3_late="saas-cell-2: last read of the flow store failed: cell_error"
b3_answer() { b3_rows null 5 5 5 5; }
run_b3 pass "each cell with a new read"
if grep -q "cell_error" <<<"$out_b3"; then fail "B3 (each cell with a new read): names an error: $out_b3"; fi
# The last collection gets what is left of the three minutes.
awk '{ if ($1 + $2 < 180 || $1 + $2 > 182) bad = 1 } END { exit bad || !NR }' "$stub/b3/left" || fail "B3: the last collection may take longer than the time that is left: $(cat "$stub/b3/left")"
b3_answer() { b3_rows null 5 5 -60 5; }
run_b3 "$b3_not_in_time" "one cell shows a read from before"
b3_answer() { b3_rows null 5 5 0 5; }
run_b3 "$b3_not_in_time" "a read in the very second the stores were up"
b3_answer() { if [ "$1" -lt 4 ]; then b3_rows null -9 -9 -9 -9; else b3_rows null 50 50 50 50; fi; }
run_b3 pass "new reads after a while"
b3_answer() { if [ "$1" -eq 2 ]; then b3_rows '"cell_error"' 9 9 9 9; else b3_rows null 5 5 5 70; fi; }
run_b3 pass "cell_error after a clean first check"
[ "$(grep -c "$b3_late" <<<"$out_b3")" -eq 1 ] || fail "B3 (cell_error after a clean first check): not in the log once: $out_b3"
b3_answer() { if [ "$1" -le 2 ]; then b3_rows '"cell_error"' 9 9 9 9; else b3_rows null 5 5 5 70; fi; }
run_b3 pass "cell_error twice"
[ "$(grep -c "$b3_late" <<<"$out_b3")" -eq 2 ] || fail "B3 (cell_error twice): not in the log twice: $out_b3"
b3_answer() { b3_rows '"cell_error"' 9 9 9 9; }
run_b3 "$b3_not_in_time" "cell_error that stays"
# Only a check that ended by itself may be let pass: its status, a line for each cell and an error for each cell_error.
b3_ends=137 run_b3 "the deploy's check of the cells failed" "a first check that was stopped"
b3_answer() { if [ "$1" -eq 2 ]; then b3_rows '"cell_error"' 9 9 9 9; else b3_rows null 5 5 5 70; fi; }
b3_ends=137 run_b3 "a cell is not all right" "a later check that was stopped"
b3_finished() {
  ( eval "$b3_code"
    CELL_ENTRIES=(desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas)
    only_a_late_read "$stub/b3/check" 1 )
}
b3_rows '"cell_error"' 9 9 9 9 > "$stub/b3/rows"
bash deploy/hetzner/cell-health-check.sh desktop-cell-1=desktop desktop-cell-2=desktop saas-cell-1=saas saas-cell-2=saas < "$stub/b3/rows" > "$stub/b3/whole" 2>&1 || true
cp "$stub/b3/whole" "$stub/b3/check"
b3_finished || fail "B3: a finished check with one cell_error isn't let pass: $(cat "$stub/b3/check")"
grep -v '^desktop-cell-2 ' "$stub/b3/whole" > "$stub/b3/check"
if b3_finished; then fail "B3: a check without a line for each cell is let pass"; fi
sed 's/^\(saas-cell-1 .*"last_failure":\)null/\1"cell_error"/' "$stub/b3/whole" > "$stub/b3/check"
if b3_finished; then fail "B3: a check without an error for each cell_error is let pass"; fi
b3_answer() { if [ "$1" -gt 1 ]; then b3_rows '"other"' 9 9 9 9; else b3_rows null 5 5 5 5; fi; }
run_b3 "a cell is not all right" "another failure after a clean first check"
b3_answer() { if [ "$1" -gt 1 ]; then SECONDS=$((SECONDS + 160)); fi; b3_rows null 5 5 5 5; }
run_b3 "$b3_not_in_time" "the last collection ends too late"
b3_answer() { if [ "$1" -gt 1 ]; then SECONDS=180; return 124; fi; b3_rows null 5 5 5 5; }
run_b3 "$b3_not_in_time" "the last collection runs out of time"
b3_answer() { b3_rows null 5 5 5 5; }
b3_slow_end=160 run_b3 "$b3_not_in_time" "the very last look ends too late"
# A read counts only from after the stores were up again: here they need 55 seconds, and until then a cell can still read
# from the database before. b3_cutoff prints that limit, in seconds after the stores were told to start.
b3_deploy="$(awk '/^deploy_changed_stores\(\) \{$/ { on = 1 } on { print } /^}$/ { on = 0 }' "$rehearse")"
b3_cutoff() {
  ( set -euo pipefail
    eval "$b3_deploy"
    up=0 WORK_DIR="$stub/b3" STATE_DIR="$stub/b3" REPO_ROOT="$PWD" GATEWAY_URL=http://gateway STORES_NOW="" MAIN_DBS=ids REHEARSAL_PART=part1 CELL_ENTRIES=(desktop-cell-1=desktop)
    date() { echo "$((b3_start + SECONDS))"; }
    dc() { echo "gateway-$up"; }
    curl() { printf '{"status":"ready"}\n'; }
    docker() { :; }
    next_gateway_image() { :; }
    preflight() { :; }
    store_containers() { printf "%s $up\n" redis elsa-desktop-db elsa-saas-db; }
    store_images() { printf 'redis a\nelsa-desktop-db b\nelsa-saas-db c\n'; }
    db_ids() { echo ids; }
    as_deployed() { if [[ "$*" == *" --wait-timeout 60 redis elsa-desktop-db elsa-saas-db gateway" ]]; then SECONDS=$((SECONDS + 55)) up=1; fi; }
    all_cells_as_before() { echo "$((STORES_AT - b3_start))" >&3; }
    SECONDS=0
    deploy_changed_stores "leg" 3>&1 >/dev/null 2>&1 )
}
b3_limit="$(b3_cutoff)" || fail "B3: the limit for a read could not be taken: $b3_limit"
if ! [[ "$b3_limit" =~ ^[0-9]+$ ]] || [ "$b3_limit" -lt 55 ]; then fail "B3: a read counts from second $b3_limit, but the stores were up again only at second 55"; fi
}

failures="$(($(wc -l < "$failed")))"
fi
if [ "$failures" -gt 0 ]; then echo "test-upgrade-cell-pool.sh ($part): $failures failure(s)" >&2; exit 1; fi
echo "test-upgrade-cell-pool.sh ($part): all checks passed"
