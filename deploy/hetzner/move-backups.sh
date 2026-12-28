#!/usr/bin/env bash
# The database backups a whole-pool cell move leaves in the state folder:
# list them, encrypt them, and remove the originals of checked encrypted copies.
# Runs on the server (.github/workflows/move-backups.yml).
#
#   list                                  names, sizes and hashes; changes nothing
#   encrypt <recipient>...                writes <name>.age beside each original
#   remove <name>:<sha256>:<age sha256>...  removes those originals, after hashing
#                                         both files again
#
# Shares deploy.lock with deploys, backups and moves, and stops while a move is
# unfinished: a move needs its own backup as it is.
set -euo pipefail

state_dir="${TAMMA_STATE_DIR:-/opt/tamma-brain/upgrade-state}"
action="${1:-}"
[ "$#" -eq 0 ] || shift
die() { echo "::error::$1" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
bytes() { wc -c < "$1" | tr -d ' '; }
name_ok() { [[ "$1" =~ ^elsa-(desktop|saas)-[A-Za-z0-9_-]+\.pgdump\.gz$ ]]; }

case "$action" in list|encrypt|remove) ;; *) die "usage: move-backups.sh list|encrypt <recipient>...|remove <name>:<sha256>:<age sha256>..." ;; esac
[ -d "$state_dir" ] || die "no state folder"
cd "$state_dir"

if [ "$action" != list ]; then
  exec 9>deploy.lock
  flock -w "${LOCK_WAIT:-600}" 9 || die "a deploy, backup or move is still running"
  for pool in desktop saas; do
    if [ -e "move-$pool.env" ] || [ -L "move-$pool.env" ]; then die "a move of pool $pool is unfinished"; fi
  done
fi

# "yes" if the last move of the pool recorded this file with this hash, "other" if it
# recorded this file with another hash, "no" if it recorded another file or none.
recorded() {
  local f="$1" want="$2" pool file have
  pool="${f#elsa-}"; pool="${pool%%-*}"
  [ -f "done-$pool.env" ] || { echo no; return; }
  file="$(sed -n 's/^BACKUP_FILE=//p' "done-$pool.env")"
  [ "${file##*/}" = "$f" ] || { echo no; return; }
  have="$(sed -n 's/^BACKUP_SHA256=//p' "done-$pool.env")"
  if [ "$have" = "$want" ]; then echo yes; else echo other; fi
}

originals() {
  local f
  for f in elsa-*.pgdump.gz; do
    [ -e "$f" ] || [ -L "$f" ] || continue
    if [ ! -f "$f" ] || [ -L "$f" ] || ! name_ok "$f"; then die "unexpected entry among the backups"; fi
    printf '%s\n' "$f"
  done
}

case "$action" in
  list)
    find . -maxdepth 1 -name '*pgdump*' | LC_ALL=C sort | while IFS= read -r f; do
      f="${f#./}"
      if [ -L "$f" ] || [ ! -f "$f" ]; then echo "ENTRY $f not-a-file"; continue; fi
      echo "ENTRY $f $(bytes "$f") $(sha "$f") $(date -u -r "$f" +%FT%TZ)"
    done
    ;;
  encrypt)
    [ "$#" -ge 1 ] || die "no recipient"
    to=()
    for r in "$@"; do
      [[ "$r" =~ ^age1[a-z0-9]{58}$ ]] || die "bad recipient"
      to+=(-r "$r")
    done
    command -v age >/dev/null 2>&1 || die "age is not installed"
    list="$(originals)"
    [ -n "$list" ] || die "no backup to encrypt"
    umask 077
    while IFS= read -r f; do
      before="$(sha "$f")"
      rec="$(recorded "$f" "$before")"
      [ "$rec" != other ] || die "$f is not the file its move recorded"
      gzip -t "$f" || die "$f is damaged"
      # A cut-off run leaves only this name, which the next run writes again.
      age "${to[@]}" -o "$f.age.partial" "$f"
      [ "$(sha "$f")" = "$before" ] || die "$f changed while it was encrypted"
      sync
      mv -f -- "$f.age.partial" "$f.age"
      echo "FILE $f $(bytes "$f") $before $(bytes "$f.age") $(sha "$f.age") $rec"
    done <<<"$list"
    ;;
  remove)
    [ "$#" -ge 1 ] || die "nothing named to remove"
    # Everything is checked before the first removal.
    for line in "$@"; do
      IFS=: read -r f want enc extra <<<"$line"
      if ! name_ok "$f" || [[ ! "$want" =~ ^[0-9a-f]{64}$ || ! "$enc" =~ ^[0-9a-f]{64}$ || -n "$extra" ]]; then die "bad argument"; fi
      for x in "$f" "$f.age"; do
        if [ ! -f "$x" ] || [ -L "$x" ]; then die "$x is missing"; fi
      done
      [ "$(sha "$f")" = "$want" ] || die "$f is not the file that was checked"
      [ "$(sha "$f.age")" = "$enc" ] || die "$f.age is not the file that was checked"
    done
    for line in "$@"; do
      f="${line%%:*}"
      rm -f -- "${state_dir:?}/${f:?}"
      echo "REMOVED $f"
    done
    ;;
esac
