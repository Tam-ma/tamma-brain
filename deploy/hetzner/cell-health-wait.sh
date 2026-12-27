#!/usr/bin/env bash
# Runs the Elsa cell health check, first giving cells time to finish their
# first flow store check, and exits with the strict check's status.
#
#   cell-health-wait.sh <rows file> <stdin file> <service>=<pool>... -- <collect command...>
#
# <rows file> holds the rows deploy/hetzner/cell-health-check.sh reads.
# A cell is ready before its first flow store check ends, and reports no
# checked_at until then (normally seconds). While that is the only problem
# (cell-health-check.sh --pending-ok exits 3), this waits <interval> and
# runs <collect command> (with <stdin file> on its stdin) for a fresh set of
# rows, until <budget> seconds after it started. Then it runs the strict
# check, which fails a cell that still has no checked_at.
#
# Every step is bounded by the deadline: the sleep, and the collect command
# (timeout, then KILL 5s later). A collection that ends at or after the
# deadline is not used: the strict check runs on the rows from before it.
# A collection that exits non-zero or returns no rows before the deadline
# fails at once; its rows, and the earlier ones, are not used.
#
# Environment, for tests: CELL_WAIT_BUDGET (seconds, default 60),
# CELL_WAIT_INTERVAL (default 5), CELL_WAIT_CLOCK (a command printing the
# time in whole seconds, default "date +%s"), CELL_WAIT_SLEEP (default sleep).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
check="$here/cell-health-check.sh"
hint="To go back while a move is still closed, run pool_upgrade_action=restore with its named backup; otherwise fix forward."
budget="${CELL_WAIT_BUDGET:-60}"
interval="${CELL_WAIT_INTERVAL:-5}"
read -r -a clock <<<"${CELL_WAIT_CLOCK:-date +%s}"
read -r -a nap <<<"${CELL_WAIT_SLEEP:-sleep}"

if [ "$#" -lt 4 ]; then
  echo "usage: cell-health-wait.sh <rows file> <stdin file> <service>=<pool>... -- <collect command...>" >&2
  exit 2
fi
rows="$1" input="$2"
shift 2
cells=()
while [ "$#" -gt 0 ] && [ "$1" != "--" ]; do cells+=("$1"); shift; done
if [ "$#" -lt 2 ] || [ "${#cells[@]}" -eq 0 ]; then
  echo "usage: cell-health-wait.sh <rows file> <stdin file> <service>=<pool>... -- <collect command...>" >&2
  exit 2
fi
shift

now() { "${clock[@]}"; }
fresh="$(mktemp)"
trap 'rm -f "$fresh"' EXIT

start="$(now)"
deadline=$((start + budget))
while :; do
  status=0
  bash "$check" --pending-ok "${cells[@]}" <"$rows" >/dev/null 2>&1 || status=$?
  [ "$status" -eq 3 ] || break
  left=$((deadline - $(now)))
  [ "$left" -gt 0 ] || break
  echo "Waiting for the first flow store check of a cell ($((budget - left))s of ${budget}s)"
  "${nap[@]}" "$((left < interval ? left : interval))"
  left=$((deadline - $(now)))
  [ "$left" -gt 0 ] || break
  status=0
  timeout --kill-after=5s "${left}s" "$@" <"$input" >"$fresh" 2>/dev/null || status=$?
  if [ "$(now)" -ge "$deadline" ]; then
    echo "The last collection of the Elsa cells ended after the ${budget}s wait; it is not used."
    break
  fi
  if [ "$status" -ne 0 ] || [ ! -s "$fresh" ]; then
    echo "::error title=Elsa cell health::Could not collect the Elsa cells again while waiting for their first flow store check (exit $status$([ -s "$fresh" ] || echo ", no rows")). $hint"
    exit 1
  fi
  cp "$fresh" "$rows"
done

bash "$check" "${cells[@]}" <"$rows"
