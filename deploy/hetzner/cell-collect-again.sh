#!/usr/bin/env bash
# Run on the host by the deploy (ssh ... bash -s, with CELLS set), through
# deploy/hetzner/cell-health-wait.sh: collects every cell's row again, once,
# with the collect_cell the deploy saved in cell-collect.sh, and prints the
# rows. Exits non-zero, printing nothing, if anything fails.
set -euo pipefail
cd /opt/tamma-brain/deploy
# shellcheck source=/dev/null
. ./cell-collect.sh
rm -f cell-health.tsv
for entry in $CELLS; do
  collect_cell "$entry" 1
done
cat cell-health.tsv
