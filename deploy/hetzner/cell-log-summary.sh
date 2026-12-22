#!/usr/bin/env bash
# Prints a short summary of one Elsa cell's recent container logs. Only
# fields it builds itself: never any message text.
#
#   cell-log-summary.sh <cell> [-- <command>...]
#
# The log is the output of <command> (the deploy passes the ssh that runs
# `docker compose logs`), run under a wall-clock timeout (CELL_LOG_TIMEOUT,
# default 45s, then SIGKILL 5s later), or stdin when there is no command.
# It is read whole into a variable first: nothing stops reading early, so a
# writer never gets SIGPIPE. Prints, in this order:
#
#   skipped: <cell> Brain flow <id>@<version> (<hex>…) skipped: <reason>
#   ::warning title=Elsa flow skipped::<cell>: Brain flow <id>@<version> (<hex>…) skipped: <reason>
#       for a line in the cell's exact format ([HH:MM:SS INF|WRN|ERR] Brain
#       flow ...), rebuilt from its checked fields: id [a-z0-9-]{1,64},
#       version semver, hash prefix [0-9a-f]{6,16}, reason [a-z_]{1,40}.
#       At most 20 per cell; the rest are counted only.
#   skipped: <cell> <n> x skipped (unparsed)
#       other lines that mention "Brain flow" and "skipped": a count only.
#   errors: <cell> <n> x <category>
#       lines at Serilog level ERR or FTL, by a fixed category (below) or
#       "other"; most frequent first.
#   log summary: <cell> skipped=<n> errors=<n>
#
# or only "log summary: <cell> unknown" (the command failed or timed out, or
# any other error) or "log summary: <cell> truncated" (more than
# CELL_LOG_MAX_BYTES, default 4 MiB). It always exits 0: a summary never
# stops a deploy.
set -uo pipefail
export LC_ALL=C

cell="${1:-}"
if [[ ! "$cell" =~ ^[A-Za-z0-9._-]{1,64}$ ]]; then
  echo "log summary: invalid-cell unknown"
  exit 0
fi
shift
unknown() { echo "log summary: $cell unknown"; exit 0; }

max_bytes="${CELL_LOG_MAX_BYTES:-4194304}"
[[ "$max_bytes" =~ ^[0-9]{1,10}$ ]] || max_bytes=4194304
limit="${CELL_LOG_TIMEOUT:-45s}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=45s

if [ "${1:-}" = "--" ]; then
  shift
  [ "$#" -gt 0 ] || unknown
  log="$(timeout --kill-after=5s "$limit" "$@" </dev/null 2>/dev/null)" || unknown
elif [ "$#" -eq 0 ]; then
  log="$(cat)" || unknown
else
  unknown
fi

if [ "${#log}" -gt "$max_bytes" ]; then
  echo "log summary: $cell truncated"
  exit 0
fi

out="$(awk -v cell="$cell" '
BEGIN {
  ell = sprintf("%c%c%c", 226, 128, 166)   # U+2026, as the cell writes it
  tail = ell ") skipped: "
  ansi = sprintf("%c", 27) "\\[[0-9;]*m"
  shown = 0; strict = 0; unparsed = 0; errors = 0
  # Fixed categories: the first that matches names the error.
  ncat = 6
  pat[1] = "platform_events";               label[1] = "platform_events (known)"
  pat[2] = "Failed executing DbCommand";    label[2] = "DbCommand failed"
  pat[3] = "Brain flow store";              label[3] = "Brain flow store"
  pat[4] = "TenantCleanupRequestedTrigger"; label[4] = "TenantCleanupRequestedTrigger"
  pat[5] = "TenantDeleteRequestedTrigger";  label[5] = "TenantDeleteRequestedTrigger"
  pat[6] = "nalytics rollup";               label[6] = "analytics rollup"
}
# skip_line(line): the rebuilt "Brain flow ..." text, or "" if it is not
# exactly the cell format.
function skip_line(line,    rest, at, sp, el, id, ver, hex, reason) {
  rest = line
  gsub(ansi, "", rest)
  sub(/\r$/, "", rest)
  sub(/^[A-Za-z0-9._-]+ +\| /, "", rest)
  if (rest !~ /^\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (INF|WRN|ERR)\] Brain flow /) return ""
  rest = substr(rest, 27)
  at = index(rest, "@"); if (at < 2) return ""
  id = substr(rest, 1, at - 1); rest = substr(rest, at + 1)
  sp = index(rest, " ("); if (sp < 2) return ""
  ver = substr(rest, 1, sp - 1); rest = substr(rest, sp + 2)
  el = index(rest, tail); if (el < 2) return ""
  hex = substr(rest, 1, el - 1); reason = substr(rest, el + length(tail))
  if (id !~ /^[a-z0-9-]+$/ || length(id) > 64) return ""
  if (ver !~ /^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$/ || length(ver) > 40) return ""
  if (hex !~ /^[0-9a-f]+$/ || length(hex) < 6 || length(hex) > 16) return ""
  if (reason !~ /^[a-z_]+$/ || length(reason) > 40) return ""
  return "Brain flow " id "@" ver " (" hex ell ") skipped: " reason
}
{
  s = skip_line($0)
  if (s != "") {
    strict++
    if (shown < 20) {
      shown++
      print "skipped: " cell " " s
      print "::warning title=Elsa flow skipped::" cell ": " s
    }
    next
  }
  if (index($0, "Brain flow") && index($0, "skipped")) unparsed++
  if ($0 ~ /\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (ERR|FTL)\]/) {
    errors++
    k = "other"
    for (i = 1; i <= ncat; i++) if (index($0, pat[i])) { k = label[i]; break }
    count[k]++
  }
}
END {
  if (strict > shown) print "skipped: " cell " " (strict - shown) " x skipped (not shown)"
  if (unparsed) print "skipped: " cell " " unparsed " x skipped (unparsed)"
  n = 0
  for (k in count) names[++n] = k
  # Most frequent first, then by name (at most 7 categories).
  for (i = 1; i <= n; i++) {
    best = i
    for (j = i + 1; j <= n; j++)
      if (count[names[j]] > count[names[best]] || (count[names[j]] == count[names[best]] && names[j] < names[best])) best = j
    t = names[i]; names[i] = names[best]; names[best] = t
    print "errors: " cell " " count[names[i]] " x " names[i]
  }
  print "log summary: " cell " skipped=" (strict + unparsed) " errors=" errors
}' <<<"$log")" || unknown

[[ "$out" == *"log summary: $cell skipped="* ]] || unknown
printf '%s\n' "$out"
