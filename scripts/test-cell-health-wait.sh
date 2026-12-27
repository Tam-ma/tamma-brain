#!/usr/bin/env bash
# Tests deploy/hetzner/cell-health-wait.sh, the deploy's wait for the Elsa
# cells' first flow store check, with a fake ssh, a fake clock and a fake
# sleep (and, for a hung ssh, the real clock). Rows come from the fixtures
# in tests/cell-health/.
set -euo pipefail
cd "$(dirname "$0")/.."

wait_sh="deploy/hetzner/cell-health-wait.sh"
remote_sh="deploy/hetzner/cell-collect-again.sh"
fixtures="tests/cell-health"
image="ghcr.io/tam-ma/tamma-elsa:sha-0123456"
digest="sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
hint="To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward\."
pending="the first flow store check has not finished \(no checked_at\)"
failures=0

T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
mkdir "$T/bin"

# The deploy runs on Linux, with GNU timeout. Where there is none (macOS),
# a stand-in with the same exit codes, outside CI only.
if ! command -v timeout >/dev/null 2>&1; then
  if [ -n "${CI:-}" ]; then echo "FAIL: timeout is needed in CI"; exit 1; fi
  cat >"$T/bin/timeout" <<'EOF'
#!/usr/bin/perl
# timeout --kill-after=<k>s <n>s cmd...: TERM the command's process group
# after n seconds, KILL k seconds later; exit 124 when timed out.
use strict; use POSIX ":sys_wait_h";
my ($k) = shift(@ARGV) =~ /^--kill-after=(\d+)s$/ or die "usage";
my ($n) = shift(@ARGV) =~ /^(\d+)s$/ or die "usage";
my $pid = fork(); die "fork" unless defined $pid;
if ($pid == 0) { setpgrp(0, 0); exec @ARGV or exit 127; }
my ($t, $sig) = (0, "TERM");
while (1) {
  my $r = waitpid($pid, WNOHANG);
  if ($r == $pid) { exit($t >= $n ? 124 : ($? & 127 ? 128 + ($? & 127) : $? >> 8)); }
  select(undef, undef, undef, 0.1); $t += 0.1;
  if ($t >= $n && $sig eq "TERM") { kill "TERM", -$pid; $sig = "KILL"; }
  elsif ($t >= $n + $k && $sig eq "KILL") { kill "KILL", -$pid; $sig = ""; }
}
EOF
  chmod +x "$T/bin/timeout"
  export PATH="$T/bin:$PATH"
fi

b64() { printf '%s' "$1" | base64 | tr -d '\n'; }
line() { printf '%s\t%s\t%s\t%s\t%s\t%s\t-\n' "$1" "$2" "$image" "$digest" 1 "$(b64 "$3")"; }
fxc() { jq -c --arg c "$2" '.cell_id = $c' "$fixtures/$1"; }
cells=(desktop-cell-1=desktop desktop-cell-2=desktop)
line desktop-cell-1 desktop "$(fxc checked-at-pending.json desktop-cell-1)" >"$T/pending.tsv"
line desktop-cell-2 desktop "$(fxc new-image-healthy.json desktop-cell-2)" >>"$T/pending.tsv"
{ line desktop-cell-1 desktop "$(fxc new-image-healthy.json desktop-cell-1)"
  line desktop-cell-2 desktop "$(fxc new-image-healthy.json desktop-cell-2)"; } >"$T/healthy.tsv"
{ line desktop-cell-1 desktop "$(fxc new-image-healthy.json desktop-cell-1)"
  line desktop-cell-2 desktop "$(jq -c '.ready = false' "$fixtures/not-ready.json")"; } >"$T/not-ready.tsv"
head -n 1 "$T/healthy.tsv" >"$T/one-cell.tsv"

# The fake clock is a file of whole seconds; the fake sleep adds to it.
# shellcheck disable=SC2016 # expanded by the fake sleep, not here
printf '#!/usr/bin/env bash\necho $(( $(cat "%s/clock") + $1 )) >"%s/clock"\n' "$T" "$T" >"$T/bin/fake-sleep"
# The fake ssh: call k (counted in $T/calls) adds FAKE_COST (default 1)
# seconds to the clock, saves its stdin, then answers per FAKE_<k> or else
# FAKE_DEFAULT: "<rows name>" (exit 0), "<rows name>:<exit>", ":<exit>"
# (no rows), "late:<rows name>" (moves the clock past any deadline first),
# "hang" (the real sleep, 30s).
cat >"$T/bin/fake-ssh" <<EOF
#!/usr/bin/env bash
k=\$((\$(cat "$T/calls") + 1)); echo "\$k" >"$T/calls"
cat >"$T/stdin"
echo \$(( \$(cat "$T/clock") + \${FAKE_COST:-1} )) >"$T/clock"
var="FAKE_\$k"; answer="\${!var:-\$FAKE_DEFAULT}"
case "\$answer" in
  hang) exec sleep 30 ;;
  late:*) echo 100000 >"$T/clock"; answer="\${answer#late:}" ;;
esac
name="\${answer%%:*}"; code=0
[ "\$answer" = "\${answer#*:}" ] || code="\${answer#*:}"
[ -z "\$name" ] || cat "$T/\$name.tsv"
exit "\$code"
EOF
chmod +x "$T/bin/fake-sleep" "$T/bin/fake-ssh"

fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

# run <name> <want exit> <want ssh calls> <grep -E pattern> <start rows> [env...]
run() {
  local name="$1" want="$2" calls="$3" pattern="$4" start="$5"; shift 5
  local out status=0 began
  echo 0 >"$T/calls"; echo 1000 >"$T/clock"; : >"$T/stdin"
  cp "$T/$start.tsv" "$T/rows.tsv"
  began="$(date +%s)"
  out="$(env CELL_WAIT_CLOCK="cat $T/clock" CELL_WAIT_SLEEP="$T/bin/fake-sleep" "$@" \
    bash "$wait_sh" "$T/rows.tsv" "$remote_sh" "${cells[@]}" -- "$T/bin/fake-ssh" -p 22 host "CELLS='x' bash -s" 2>&1)" || status=$?
  ELAPSED=$(( $(date +%s) - began ))
  printf -- '--- %s (exit %s, %s ssh calls, clock %s)\n%s\n' "$name" "$status" "$(cat "$T/calls")" "$(cat "$T/clock")" "$out"
  if [ "$status" -ne "$want" ]; then fail "$name: exit $status, want $want"; fi
  if [ "$(cat "$T/calls")" -ne "$calls" ]; then fail "$name: $(cat "$T/calls") ssh calls, want $calls"; fi
  if ! grep -qE -- "$pattern" <<<"$out"; then fail "$name: output does not match: $pattern"; fi
  LAST_OUT="$out"
}

run "healthy at once: no collection" 0 0 '^desktop-cell-2 .*ready=true' healthy
run "another failure at once: no collection" 1 0 "desktop-cell-2: not ready" not-ready
run "missing cell at once: no collection" 1 0 "desktop-cell-2: no answer was collected" one-cell

run "checked on the second collection" 0 2 '^desktop-cell-1 .*"checked_at":"2026-12-22T10:00:00\+00:00"' pending \
  FAKE_DEFAULT=pending FAKE_2=healthy
# shellcheck disable=SC2016 # a literal $entry
grep -q 'collect_cell "\$entry" 1' "$T/stdin" || fail "the collection does not get the host script on stdin"
if grep -q '::error' <<<"$LAST_OUT"; then fail "checked on the second collection: printed an error"; fi
grep -q '^Waiting for the first flow store check of a cell (0s of 60s)$' <<<"$LAST_OUT" || fail "no waiting line"

run "a new failure while waiting" 1 1 "desktop-cell-2: not ready" pending FAKE_DEFAULT=not-ready

# Never checked: every collection costs 1s, every wait 5s, and nothing
# runs past the deadline (60s after 1000).
run "still pending after 60s" 1 10 "^::error title=Elsa cell health::desktop-cell-1: $pending\. $hint$" pending \
  FAKE_DEFAULT=pending
[ "$(cat "$T/clock")" -le 1060 ] || fail "still pending after 60s: the clock ran to $(cat "$T/clock")"

run "a late result is not used" 1 1 "^::error title=Elsa cell health::desktop-cell-1: $pending\. $hint$" pending \
  FAKE_DEFAULT=late:healthy
grep -q '^The last collection of the Elsa cells ended after the 60s wait; it is not used\.$' <<<"$LAST_OUT" \
  || fail "a late result: not said"
# 54s budget, rounds of 5s + 1s: the ninth collection ends at the deadline.
run "a result at the deadline is not used" 1 9 "desktop-cell-1: $pending\." pending \
  FAKE_DEFAULT=pending FAKE_9=healthy CELL_WAIT_BUDGET=54

collect_err="^::error title=Elsa cell health::Could not collect the Elsa cells again while waiting for their first flow store check"
run "a timeout with no rows" 1 1 "$collect_err \(exit 124, no rows\)\. $hint$" pending FAKE_DEFAULT=:124
run "no rows, exit 0" 1 1 "$collect_err \(exit 0, no rows\)\. $hint$" pending FAKE_DEFAULT=:0
run "rows with exit 255" 1 1 "$collect_err \(exit 255\)\. $hint$" pending FAKE_DEFAULT=healthy:255
if grep -q '^desktop-cell-1 ' <<<"$LAST_OUT"; then fail "rows with exit 255: the rows were used"; fi
run "a failed collection after a good one" 1 2 "$collect_err \(exit 1, no rows\)\." pending \
  FAKE_DEFAULT=:1 FAKE_1=pending
run "rows missing a cell" 1 1 "desktop-cell-2: no answer was collected" pending FAKE_DEFAULT=one-cell

# A hung ssh, on the real clock: killed at the deadline, and its result
# (none) not used. 3s budget, 1s waits.
run "a hung ssh" 1 1 "desktop-cell-1: $pending\." pending \
  FAKE_DEFAULT=hang CELL_WAIT_CLOCK="date +%s" CELL_WAIT_SLEEP=sleep CELL_WAIT_BUDGET=3 CELL_WAIT_INTERVAL=1
grep -q '^The last collection of the Elsa cells ended after the 3s wait; it is not used\.$' <<<"$LAST_OUT" \
  || fail "a hung ssh: not said"
[ "$ELAPSED" -le 10 ] || fail "a hung ssh: took ${ELAPSED}s"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all cell health wait checks passed"
