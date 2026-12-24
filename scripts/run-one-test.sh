#!/usr/bin/env bash
# Runs one Rust test, and fails unless exactly one test ran and passed.
#
#   run-one-test.sh cargo test -p <package> --test <binary> <full name> -- --ignored --exact ...
#
# cargo exits 0 when no test has the name (`--exact` wants the module too, as
# in `real_engine22::real_cell_disputes`), so its exit code alone does not say
# that the test ran. The output is shown as it comes. A command that fails
# keeps its own exit code.
set -uo pipefail

if [ "$#" -eq 0 ]; then echo "usage: run-one-test.sh <test command>..." >&2; exit 2; fi
log="$(mktemp)" || exit 2
trap 'rm -f "$log"' EXIT

"$@" | tee "$log"
status="${PIPESTATUS[0]}"
[ "$status" -eq 0 ] || exit "$status"

# One result line for each test binary that ran.
results="$(grep '^test result: ' "$log" || true)"
case "$results" in
*$'\n'*) ;;
"test result: ok. 1 passed; 0 failed; "*) exit 0 ;;
esac
echo "::error::not exactly one test ran and passed: $*" >&2
printf '%s\n' "${results:-no test result line}" >&2
exit 1
