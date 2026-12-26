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
#   skipped: <cell> <n> x <id>
#   ::warning title=Elsa flow skipped::<cell>: <n> x <id>
#       for lines in the cell's exact format ([HH:MM:SS INF|WRN|ERR] Brain
#       flow ...), grouped by definition ID from the single fixed public
#       definition ID allowlist in deploy/hetzner/unexpected-runs.sh (every
#       other valid slug is mapped to "<other>"; never prints version suffix,
#       hash, or skip reason text). At most 20 distinct labels per cell; any
#       remainder is counted only.
#   skipped: <cell> <n> x skipped (unparsed)
#       other lines that mention "Brain flow" and "skipped": a count only.
#   errors (before last start): <cell> <n> x <label>
#   errors (since last start): <cell> <n> x <label>
#       lines at Serilog level ERR or FTL, split at the last start of the app
#       in the window ("Now listening on:" or "Application started."), by a
#       fixed label (see category() below: HTTP 5xx with the checked status,
#       Brain cell, sweeps, flow store, seeding, startup/background services,
#       the known platform_events poller), else "other (<exception type>)" from the next 5 lines of the
#       entry: only a listed .NET type name (listed() below), else
#       "other (unlisted type)" or "other (no type)". The start is a full
#       "[HH:MM:SS INF] Now listening on:" or "Application started." header.
#       Most frequent first, at most 15 lines each (14 labels and one for the
#       rest); never the message, the path or the exception message.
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

run_with_timeout() {
  local secs="${1%s}"; shift
  if command -v timeout >/dev/null 2>&1; then
    timeout --kill-after=5s "${secs}s" "$@" </dev/null 2>/dev/null
    return $?
  elif command -v gtimeout >/dev/null 2>&1; then
    gtimeout --kill-after=5s "${secs}s" "$@" </dev/null 2>/dev/null
    return $?
  elif command -v python3 >/dev/null 2>&1; then
    python3 -c '
import os, signal, subprocess, sys
secs = int(sys.argv[1])
p = subprocess.Popen(sys.argv[2:], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
try:
    sys.exit(p.wait(timeout=secs))
except subprocess.TimeoutExpired:
    try: os.killpg(p.pid, signal.SIGTERM)
    except ProcessLookupError: pass
    try: p.wait(timeout=5)
    except subprocess.TimeoutExpired:
        try: os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError: pass
        p.wait()
    sys.exit(124)
' "$secs" "$@"
    return $?
  else
    echo "cell-log-summary: needs timeout (GNU coreutils) or python3" >&2
    return 127
  fi
}

if [ "${1:-}" = "--" ]; then
  shift
  [ "$#" -gt 0 ] || unknown
  log="$(run_with_timeout "$limit" "$@")" || unknown
elif [ "$#" -eq 0 ]; then
  log="$(cat)" || unknown
else
  unknown
fi

if [ "${#log}" -gt "$max_bytes" ]; then
  echo "log summary: $cell truncated"
  exit 0
fi

# Load the single shared public definition ID allowlist from unexpected-runs.sh
# next to this script (no environment override; fail-closed to empty -> <other>).
script_dir="$(cd "$(dirname "$0")" && pwd)"
pub_ids_src="${script_dir}/unexpected-runs.sh"
pub_ids=""
if [ -r "$pub_ids_src" ]; then
  pub_ids="$(awk '
    /^# BEGIN PUBLIC_DEFINITION_IDS$/ { on = 1; next }
    /^# END PUBLIC_DEFINITION_IDS$/   { on = 0; exit }
    on && /^[[:space:]]*"[a-z0-9][a-z0-9._-]*",[[:space:]]*$/ {
      s = $0; sub(/^[[:space:]]*"/, "", s); sub(/",[[:space:]]*$/, "", s)
      printf "%s%s", (n++ ? " " : ""), s
    }
  ' "$pub_ids_src" 2>/dev/null || true)"
fi

out="$(awk -v cell="$cell" -v pub_list="$pub_ids" '
BEGIN {
  ell = sprintf("%c%c%c", 226, 128, 166)   # U+2026, as the cell writes it
  tail = ell ") skipped: "
  ansi = sprintf("%c", 27) "\\[[0-9;]*m"
  shown = 0; strict = 0; unparsed = 0; errors = 0
  split(pub_list, p_arr, " ")
  for (i in p_arr) if (p_arr[i] != "") pub[p_arr[i]] = 1
  # Fixed categories: the first that matches names the error.
  ncat = 6
  pat[1] = "platform_events";               label[1] = "platform_events (known)"
  pat[2] = "Failed executing DbCommand";    label[2] = "DbCommand failed"
  pat[3] = "Brain flow store";              label[3] = "Brain flow store"
  pat[4] = "TenantCleanupRequestedTrigger"; label[4] = "TenantCleanupRequestedTrigger"
  pat[5] = "TenantDeleteRequestedTrigger";  label[5] = "TenantDeleteRequestedTrigger"
  pat[6] = "nalytics rollup";               label[6] = "analytics rollup"
  # Fixed list of exact exception type names allowed in public log summaries.
  # No namespace wildcards; any other exception type becomes "<other exception>".
  split("TaskCanceledException OperationCanceledException TimeoutException InvalidOperationException ArgumentException ArgumentNullException NullReferenceException HttpRequestException DbUpdateException DbUpdateConcurrencyException NpgsqlException PostgresException IOException SocketException JsonException FormatException NotSupportedException ObjectDisposedException UnauthorizedAccessException AggregateException System.TaskCanceledException System.Threading.Tasks.TaskCanceledException System.OperationCanceledException System.TimeoutException System.InvalidOperationException System.ArgumentException System.ArgumentNullException System.NullReferenceException System.AggregateException System.FormatException System.NotSupportedException System.ObjectDisposedException System.UnauthorizedAccessException System.IO.IOException System.Net.Http.HttpRequestException System.Net.Sockets.SocketException System.Text.Json.JsonException Microsoft.EntityFrameworkCore.DbUpdateException Microsoft.EntityFrameworkCore.DbUpdateConcurrencyException Npgsql.NpgsqlException Npgsql.PostgresException Elsa.Workflows.Exceptions.WorkflowGraphNotFoundException Elsa.Workflows.Exceptions.TypeConversionException", t, " ")
  for (i in t) allowed_exc[t[i]] = 1
}
# skip_line(line): the allowed definition ID (or "<other>") if line matches the
# exact cell format, or "" otherwise. Never returns version, hash, or reason text.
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
  return (id in pub) ? id : "<other>"
}
{ L[NR] = $0 }
# body(line): the line without the compose prefix, colour codes and CR.
function body(line) {
  gsub(ansi, "", line)
  sub(/\r$/, "", line)
  sub(/^[A-Za-z0-9._-]+ +\| /, "", line)
  return line
}
# is_start(i): line i is the start line of the app, with a full INF header.
function is_start(i,    t) {
  t = body(L[i])
  return t ~ /^\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] INF\] (Now listening on: |Application started\.)/
}
# is_entry(i, levels): line i starts a Serilog entry at one of levels.
function is_entry(i, levels) {
  return body(L[i]) ~ ("^\\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (" levels ")\\]")
}
# poller_known(i): platform_events in the 15 lines after line i, before
# the app starts again or the next ERR/FTL entry (INF entries are crossed:
# the SQL comes on later lines).
function poller_known(i,    j) {
  for (j = i + 1; j <= i + 15 && j <= NR; j++) {
    if (is_start(j) || is_entry(j, "ERR|FTL")) return 0
    if (index(L[j], "platform_events")) return 1
  }
  return 0
}
# exc_type(i): for the 5 lines after line i, in the same entry: the first
# token ending in "Exception" at the start of a trimmed line (or right after
# a leading "---> "), followed by a boundary. Its exact name if in the fixed
# allowlist, "<other exception>" if not, "no type" if there is none.
function exc_type(i,    j, t, tok) {
  for (j = i + 1; j <= i + 5 && j <= NR; j++) {
    if (is_entry(j, "[A-Z][A-Z][A-Z]")) break
    t = body(L[j])
    sub(/^[ \t]+/, "", t)
    if (index(t, "---> ") == 1) t = substr(t, 6)
    if (!match(t, /^[A-Za-z0-9_.]+/)) continue
    tok = substr(t, 1, RLENGTH)
    if (tok !~ /.Exception$/) continue
    return (tok in allowed_exc) ? tok : "<other exception>"
  }
  return "no type"
}
# category(i, msg): the fixed label of the error on line i, whose message
# (after the level) is msg.
function category(i, msg,    rest, st, k) {
  if (index(msg, "HTTP ") == 1) {
    if (msg !~ /^HTTP [A-Z]+ [^ \t]+ responded [^ \t]+( |$)/) return "HTTP unparsed"
    rest = substr(msg, index(msg, " responded ") + 11)
    st = rest; sub(/ .*$/, "", st)
    if (st !~ /^5[0-9][0-9]$/) return "HTTP not 5xx"
    k = substr(msg, 6); sub(/^[A-Z]+ /, "", k); sub(/ responded .*$/, "", k)
    return (k == "/internal/brain/v1/health" ? "HTTP 5xx health " : "HTTP 5xx other-route ") st
  }
  if (index(msg, "platform_events")) return "platform_events (known)"
  if (index(msg, "An exception occurred while iterating") == 1)
    return poller_known(i) ? "platform_events (known)" : "exception while iterating"
  if (index(msg, "Failed executing DbCommand") == 1)
    return poller_known(i) ? "platform_events (known)" : "DbCommand failed"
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
  if (msg ~ /^analytics\.rollup\.disabled_missing_data_seam( |$)/) return "analytics rollup missing data seam"
  if (msg ~ /^adl\.loop\.stalled( |$)/) return "ADL loop stalled"
  if (msg ~ /^adl\.loop\.rearm_skipped( |$)/) return "ADL loop rearm skipped"
  if (msg ~ /^adl\.loop\.rearm_failed( |$)/) return "ADL loop rearm failed"
  if (msg ~ /^adl\.cycle\.orphaned( |$)/) return "orphaned ADL cycle"
  if (index(msg, "Failed to terminate orphaned instance ") == 1) return "orphaned cycle terminate failed"
  if (msg ~ /^Scheduled task .+ failed \([A-Za-z][A-Za-z0-9_]*\)(; it will be tried again)?$/) return "scheduled task failed"
  if (msg ~ /^pg\.advisory_lock\.connection_string_malformed( |$)/) return "advisory lock connection string malformed"
  if (msg ~ /^pg\.advisory_lock\.lost( |$)/) return "advisory lock lost"
  return "other (" exc_type(i) ")"
}
# report(which, cnt): "errors (<which>): ..." lines, most frequent first,
# then by name: at most 15 in all, 14 labels and one line for the rest when
# there are more. Bounded work: 14 passes, however many labels.
function report(which, cnt,    k, n, nm, i, j, best, t, rest, shown) {
  n = 0
  for (k in cnt) nm[++n] = k
  shown = (n <= 15) ? n : 14
  for (i = 1; i <= shown; i++) {
    best = i
    for (j = i + 1; j <= n; j++)
      if (cnt[nm[j]] > cnt[nm[best]] || (cnt[nm[j]] == cnt[nm[best]] && nm[j] < nm[best])) best = j
    t = nm[i]; nm[i] = nm[best]; nm[best] = t
    print "errors (" which "): " cell " " cnt[nm[i]] " x " nm[i]
  }
  if (n > shown) {
    rest = 0
    for (j = shown + 1; j <= n; j++) rest += cnt[nm[j]]
    print "errors (" which "): " cell " " rest " x (" (n - shown) " more labels)"
  }
}
END {
  # The last start of the app in the window, if any.
  start = 0
  for (i = 1; i <= NR; i++) {
    if (is_start(i)) start = i
  }
  since = 0
  for (i = 1; i <= NR; i++) {
    s = skip_line(L[i])
    if (s != "") {
      strict++
      skip_cnt[s]++
      continue
    }
    if (index(L[i], "Brain flow") && index(L[i], "skipped")) unparsed++
    b = body(L[i])
    if (match(b, /^\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (ERR|FTL)\] ?/)) {
      errors++
      k = category(i, substr(b, RLENGTH + 1))
      if (i > start) { since++; after[k]++ } else { before[k]++ }
    }
  }
  sn = 0
  for (k in skip_cnt) snm[++sn] = k
  sshown = (sn <= 20) ? sn : 20
  for (i = 1; i <= sshown; i++) {
    best = i
    for (j = i + 1; j <= sn; j++)
      if (skip_cnt[snm[j]] > skip_cnt[snm[best]] || (skip_cnt[snm[j]] == skip_cnt[snm[best]] && snm[j] < snm[best])) best = j
    stmp = snm[i]; snm[i] = snm[best]; snm[best] = stmp
    print "skipped: " cell " " skip_cnt[snm[i]] " x " snm[i]
    print "::warning title=Elsa flow skipped::" cell ": " skip_cnt[snm[i]] " x " snm[i]
  }
  if (sn > sshown) {
    srest = 0
    for (j = sshown + 1; j <= sn; j++) srest += skip_cnt[snm[j]]
    print "skipped: " cell " " srest " x (" (sn - sshown) " more flows)"
  }
  if (unparsed) print "skipped: " cell " " unparsed " x skipped (unparsed)"
  report("before last start", before)
  report("since last start", after)
  print "log summary: " cell " skipped=" (strict + unparsed) " errors=" errors " errors_since_start=" since \
    (start ? "" : " last start not in window")
}' <<<"$log")" || unknown

[[ "$out" == *"log summary: $cell skipped="* ]] || unknown
printf '%s\n' "$out"
