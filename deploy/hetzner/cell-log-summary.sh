#!/usr/bin/env bash
# Prints a short summary of one Elsa cell's recent container logs, read on
# stdin (the deploy feeds it `docker compose logs --no-color --since 30m`).
#
#   cell-log-summary.sh <cell> < log
#
# Prints, in this order:
#
#   skipped: <cell> <line>          each "Brain flow <id> ... skipped" line,
#   ::warning title=Elsa flow skipped::<cell>: <line>
#                                   control characters removed, cut to 300
#                                   characters (these lines carry only a flow
#                                   id, version, hash prefix and reason)
#   errors: <cell> <count> x <kind> lines at Serilog level ERR or FTL, by
#                                   kind: the text after the level up to the
#                                   first ":", "(" or "=", cut to 80 characters,
#                                   then only [A-Za-z0-9 ._-]. At most 10
#                                   kinds, most frequent first. A line that
#                                   mentions platform_events (a known issue)
#                                   counts as "platform_events (known)".
#   log summary: <cell> skipped=<n> errors=<n>
#
# Never a message body, a stack trace or anything after the kind. On any
# error it prints only "log summary: <cell> unknown". It always exits 0: a
# summary never stops a deploy.
set -uo pipefail
export LC_ALL=C

cell="${1:-}"
if [[ ! "$cell" =~ ^[A-Za-z0-9._-]{1,64}$ ]]; then
  echo "log summary: invalid-cell unknown"
  exit 0
fi
unknown() { echo "log summary: $cell unknown"; exit 0; }

# The whole log first: a reader that stops early would SIGPIPE the writer.
log="$(cat)" || unknown

out="$(awk -v cell="$cell" '
BEGIN {
  esc = sprintf("%c", 27)
  ansi = esc "\\[[0-9;?]*[A-Za-z]"
  # A UTF-8 lead byte, and what may follow it, left at the end by a cut.
  partial = "[" sprintf("%c", 192) "-" sprintf("%c", 255) "][" sprintf("%c", 128) "-" sprintf("%c", 191) "]*$"
  skipped = 0; errors = 0; n = 0
}
{
  line = $0
  gsub(ansi, "", line)
  gsub(/[[:cntrl:]]/, " ", line)

  if (line ~ /Brain flow [^ ]+ .*skipped/) {
    skipped++
    if (length(line) > 300) { line = substr(line, 1, 300); sub(partial, "", line) }
    print "skipped: " cell " " line
    data = line
    gsub(/%/, "%25", data)
    print "::warning title=Elsa flow skipped::" cell ": " data
    next
  }

  if (match(line, /\[[0-9][0-9]:[0-9][0-9]:[0-9][0-9] (ERR|FTL)\] ?/)) {
    errors++
    if (line ~ /platform_events/) {
      kind = "platform_events (known)"
    } else {
      rest = substr(line, RSTART + RLENGTH)
      if (match(rest, /[:(=]/)) rest = substr(rest, 1, RSTART - 1)
      kind = substr(rest, 1, 80)
      gsub(/[^A-Za-z0-9 ._-]/, "", kind)
      gsub(/  +/, " ", kind)
      sub(/^ +/, "", kind); sub(/ +$/, "", kind)
      if (kind == "") kind = "unknown"
    }
    if (!(kind in count)) { kinds[++n] = kind; count[kind] = 0 }
    count[kind]++
  }
}
END {
  # Most frequent first, then by name; at most 10 (ten passes, however
  # many kinds there are).
  for (i = 1; i <= n && i <= 10; i++) {
    best = i
    for (j = i + 1; j <= n; j++) {
      a = kinds[best]; b = kinds[j]
      if (count[b] > count[a] || (count[b] == count[a] && b < a)) best = j
    }
    a = kinds[i]; kinds[i] = kinds[best]; kinds[best] = a
    print "errors: " cell " " count[kinds[i]] " x " kinds[i]
  }
  print "log summary: " cell " skipped=" skipped " errors=" errors
}' <<<"$log")" || unknown

[[ "$out" == *"log summary: $cell skipped="* ]] || unknown
printf '%s\n' "$out"
