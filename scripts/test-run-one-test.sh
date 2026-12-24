#!/usr/bin/env bash
# Checks scripts/run-one-test.sh against a real Rust test binary: only a run
# in which exactly one test ran and passed is a pass. Also checks that the
# real-cell script runs its tests through it.
set -euo pipefail
cd "$(dirname "$0")/.."

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

cat > "$tmp/sample.rs" <<'RS'
#[test]
#[ignore]
fn passes() { println!("said by the test"); }
#[test]
#[ignore]
fn fails() { panic!("on purpose"); }
#[test]
fn not_ignored() {}
mod inner {
    #[test]
    #[ignore]
    fn nested() {}
}
RS
rustc --edition 2021 --test -o "$tmp/sample" "$tmp/sample.rs"

# expect <name> <exit code> <text in the output> <command>...
expect() {
  local name="$1" want="$2" text="$3" status=0; shift 3
  bash scripts/run-one-test.sh "$@" > "$tmp/out" 2>&1 || status=$?
  if [ "$status" -ne "$want" ]; then fail "$name: exit $status, want $want: $(cat "$tmp/out")"; return; fi
  if ! grep -qF -- "$text" "$tmp/out"; then fail "$name: no '$text' in: $(cat "$tmp/out")"; return; fi
  echo "ok: $name"
}
none="not exactly one test ran and passed"
expect "one match passes" 0 "said by the test" "$tmp/sample" passes --ignored --exact --nocapture
expect "one match in a module passes" 0 "1 passed" "$tmp/sample" inner::nested --ignored --exact
expect "a quiet run passes" 0 "1 passed" "$tmp/sample" passes --ignored --exact -q
expect "no match fails (a test in a module, without it)" 1 "$none" "$tmp/sample" nested --ignored --exact --nocapture
expect "a test that is only ignored fails" 1 "$none" "$tmp/sample" passes --exact
expect "two matches fail" 1 "$none" "$tmp/sample" n --include-ignored --skip passes
expect "a failing test keeps its exit code" 101 "on purpose" "$tmp/sample" fails --ignored --exact --nocapture
# shellcheck disable=SC2016 # the inner bash expands its $0
expect "two test binaries fail" 1 "$none" bash -c '"$0" passes --ignored --exact; "$0" passes --ignored --exact' "$tmp/sample"
expect "no result line fails" 1 "$none" echo "1 passed"
expect "another exit code is kept" 7 "bye" bash -c 'echo bye; exit 7'
expect "no command fails" 2 "usage"

# The output comes as it is written, not at the end.
# shellcheck disable=SC2016 # the inner bash expands its $0
bash scripts/run-one-test.sh bash -c 'echo early; for _ in $(seq 100); do [ -e "$0" ] && exit 9; sleep 0.1; done; exit 8' "$tmp/go" > "$tmp/live" 2>&1 &
pid=$!
for _ in $(seq 50); do grep -q early "$tmp/live" && break; sleep 0.1; done
grep -q early "$tmp/live" || fail "the output is held back"
touch "$tmp/go"
status=0; wait "$pid" || status=$?
if [ "$status" -eq 9 ]; then echo "ok: live output"; else fail "live output: exit $status"; fi

# Every cargo test of the real-cell script goes through it, with --exact. That
# the name is a full one shows only when it runs: another matches no test.
script=tests/cell-contract/run.sh
calls="$(grep -cE '^[^#]*cargo test' "$script" || true)"
guarded="$(grep -cE '^ +scripts/run-one-test\.sh cargo test .* -- --ignored --exact --nocapture$' "$script" || true)"
[ "$calls" -ge 5 ] || fail "$script has $calls cargo test calls, expected 5 or more"
[ "$calls" = "$guarded" ] || fail "$script: $guarded of $calls cargo test calls go through scripts/run-one-test.sh"

if [ "$failures" -ne 0 ]; then echo "$failures check(s) failed"; exit 1; fi
echo "all run-one-test checks passed"
