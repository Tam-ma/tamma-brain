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
#   errors (before last start): <cell> <n> x <label>
#   errors (since last start): <cell> <n> x <label>
#       lines at Serilog level ERR or FTL, split at the last start of the app
#       in the window ("Now listening on:" or "Application started."), by a
#       fixed label (see category() below: HTTP 5xx with the checked status,
#       Brain cell, sweeps, flow store, seeding, the known platform_events
#       poller), else "other (<exception type>)" from the next 5 lines of the
#       entry, or "other (no type)". Most frequent first, at most 15 lines
#       each; never the message, the path or the exception message.
#   log summary: <cell> skipped=<n> errors=<n> errors_since_start=<n> [last start not in window]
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
{ L[NR] = $0 }
# body(line): the line without the compose prefix, colour codes and CR.
function body(line) {
  gsub(ansi, "", line)
  sub(/\r$/, "", line)
  sub(/^[A-Za-z0-9._-]+ +\| /, "", line)
  return line
}
# mentions(i, n, text): one of the n lines after line i contains text.
function mentions(i, n, text,    j) {
  for (j = i + 1; j <= i + n && j <= NR; j++) if (index(L[j], text)) return 1
  return 0
}
# exc_type(i): the exception type at the start of one of the 5 lines after
# line i (or after "---> "), in the same entry; "" if none.
function exc_type(i,    j, t, k) {
  for (j = i + 1; j <= i + 5 && j <= NR; j++) {
    t = body(L[j])
    if (t ~ /^\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] [A-Z][A-Z][A-Z]\]/) return ""
    sub(/^[ \t]+/, "", t)
    k = index(t, "---> ")
    if (k) t = substr(t, k + 5)
    if (match(t, /^[A-Za-z0-9_.]+Exception/) && RLENGTH - 9 <= 120) return substr(t, 1, RLENGTH)
  }
  return ""
}
# category(i, msg): the fixed label of the error on line i, whose message
# (after the level) is msg.
function category(i, msg,    f, st, k) {
  if (index(msg, "platform_events")) return "platform_events (known)"
  if (msg ~ /^HTTP [A-Z]+ [^ ]+ responded /) {
    split(msg, f, " ")
    st = f[5]
    if (st ~ /^5[0-9][0-9]$/) {
      if (f[3] == "/internal/brain/v1/health") return "HTTP 5xx health " st
      return "HTTP 5xx other-route " st
    }
    return "HTTP not 5xx"
  }
  if (index(msg, "An exception occurred while iterating") == 1)
    return mentions(i, 15, "platform_events") ? "platform_events (known)" : "exception while iterating"
  if (index(msg, "Failed executing DbCommand") == 1)
    return mentions(i, 15, "platform_events") ? "platform_events (known)" : "DbCommand failed"
  if (index(msg, "Brain cell start of") == 1) return "Brain cell start"
  if (index(msg, "Brain cell fan-out of instance") == 1) return "Brain cell fan-out"
  if (index(msg, "Brain cell could not start the sub-flow") == 1) return "Brain cell sub-flow start"
  if (index(msg, "Brain cell instance ") == 1 && index(msg, "faulted on resume")) return "Brain cell faulted on resume"
  if (index(msg, "Brain cell cannot start") == 1) return "Brain cell cannot start"
  if (index(msg, "Brain cell parked-run sweep failed") == 1) return "parked-run sweep"
  if (index(msg, "Desktop run retention sweep failed") == 1) return "retention sweep"
  if (index(msg, "Brain flow store check failed") == 1) return "Brain flow store check"
  if (index(msg, "Workflow seeding failed after") == 1) return "workflow seeding"
  if (index(msg, "Failed to seed JSON workflow from") == 1) return "JSON workflow seed"
  for (k = 2; k <= ncat; k++) if (index(msg, pat[k])) return label[k]
  k = exc_type(i)
  return k == "" ? "other (no type)" : "other (" k ")"
}
# report(which, cnt): "errors (<which>): ..." lines, most frequent first,
# then by name.
function report(which, cnt,    k, n, nm, i, j, best, t, rest) {
  n = 0
  for (k in cnt) nm[++n] = k
  for (i = 1; i <= n; i++) {
    best = i
    for (j = i + 1; j <= n; j++)
      if (cnt[nm[j]] > cnt[nm[best]] || (cnt[nm[j]] == cnt[nm[best]] && nm[j] < nm[best])) best = j
    t = nm[i]; nm[i] = nm[best]; nm[best] = t
    if (i <= 15) print "errors (" which "): " cell " " cnt[nm[i]] " x " nm[i]
    else rest += cnt[nm[i]]
  }
  if (n > 15) print "errors (" which "): " cell " " rest " x (" (n - 15) " more labels)"
}
END {
  # The last start of the app in the window, if any.
  start = 0
  for (i = 1; i <= NR; i++) {
    b = body(L[i])
    if (index(b, "Now listening on:") || index(b, "Application started.")) start = i
  }
  since = 0
  for (i = 1; i <= NR; i++) {
    s = skip_line(L[i])
    if (s != "") {
      strict++
      if (shown < 20) {
        shown++
        print "skipped: " cell " " s
        print "::warning title=Elsa flow skipped::" cell ": " s
      }
      continue
    }
    if (index(L[i], "Brain flow") && index(L[i], "skipped")) unparsed++
    if (match(L[i], /\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (ERR|FTL)\] ?/)) {
      errors++
      k = category(i, substr(L[i], RSTART + RLENGTH))
      sub(/\r$/, "", k)
      if (i > start) { since++; after[k]++ } else { before[k]++ }
    }
  }
  if (strict > shown) print "skipped: " cell " " (strict - shown) " x skipped (not shown)"
  if (unparsed) print "skipped: " cell " " unparsed " x skipped (unparsed)"
  report("before last start", before)
  report("since last start", after)
  print "log summary: " cell " skipped=" (strict + unparsed) " errors=" errors " errors_since_start=" since \
    (start ? "" : " last start not in window")
}' <<<"$log")" || unknown

[[ "$out" == *"log summary: $cell skipped="* ]] || unknown
printf '%s\n' "$out"
