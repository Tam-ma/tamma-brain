#!/usr/bin/env bash
# The database backups a whole-pool cell move leaves in the state folder:
# list them, encrypt them, and remove the originals of checked encrypted copies.
# Runs on the server (.github/workflows/move-backups.yml).
#
#   list                      names, sizes, dates, owner and mode; changes nothing
#   encrypt <recipient>...    writes <name>.age beside each original and prints
#                             "FILE <name> <sha256> <sha256 of the .age> <recorded>"
#   send <name>               prints <name>.age
#   remove <name>:<sha256>:<sha256 of the .age>...
#                             removes those originals, after hashing both files again;
#                             each .age must open with two keys
#   expire                    removes encrypted copies of dumps older than 14 days
#
# The hashes are for the caller, not for a public log. encrypt, remove and expire
# take deploy.lock like deploys, backups and moves, and stop while a move is
# unfinished: a move needs its own backup as it is.
set -euo pipefail

state_dir="${TAMMA_STATE_DIR:-/opt/tamma-brain/upgrade-state}"
action="${1:-}"
[ "$#" -eq 0 ] || shift
die() { echo "::error::$1" >&2; exit 1; }
sha() { sha256sum "$1" | cut -d' ' -f1; }
reserve_kib=$((512 * 1024))   # what a move keeps free at least
if stat --version >/dev/null 2>&1; then   # GNU; macOS has no --version
  access() { stat -c 'owner %U, mode %a' "$1"; }
else
  access() { stat -f 'owner %Su, mode %Lp' "$1"; }
fi
bytes() { wc -c < "$1" | tr -d ' '; }
# age's header has one "-> X25519" line per key, before the line "---".
keys_in() { LC_ALL=C sed -n '/^---/q; /^-> X25519 /p' "$1" | wc -l | tr -d ' '; }
name_ok() { [[ "$1" =~ ^elsa-(desktop|saas)-[A-Za-z0-9._-]+\.pgdump\.gz$ ]]; }
plain_file() { [ -f "$1" ] && [ ! -L "$1" ]; }

case "$action" in list|encrypt|send|remove|expire) ;; *) die "usage: move-backups.sh list|encrypt|send|remove|expire" ;; esac
[ -d "$state_dir" ] || die "no state folder"
cd "$state_dir"
state_dir="$(pwd -P)"   # removals name the whole path, also when a relative one was given

if [ "$action" != list ] && [ "$action" != send ]; then
  if { [ -e deploy.lock ] || [ -L deploy.lock ]; } && ! plain_file deploy.lock; then die "deploy.lock is not a file"; fi
  exec 9>>deploy.lock   # never empties what is there
  flock -w "${LOCK_WAIT:-600}" 9 || die "a deploy, backup or move is still running"
  for pool in desktop saas; do
    if [ -e "move-$pool.env" ] || [ -L "move-$pool.env" ]; then die "a move of pool $pool is unfinished"; fi
  done
fi

# Whether the pool's last move recorded this file: "yes" with this hash, "no" if it
# recorded another file or there is no record. A record that can't be read, or that
# has another hash for this file, stops everything.
recorded=""
check_record() {
  local f="$1" want="$2" pool record file have
  pool="${f#elsa-}"; pool="${pool%%-*}"
  recorded=no
  if [ ! -e "done-$pool.env" ] && [ ! -L "done-$pool.env" ]; then return; fi
  plain_file "done-$pool.env" || die "the record of pool $pool is not a file"
  record="$(cat "done-$pool.env")" || die "the record of pool $pool can't be read"
  [ "$(grep -c '^BACKUP_FILE=' <<<"$record")" = 1 ] && [ "$(grep -c '^BACKUP_SHA256=' <<<"$record")" = 1 ] \
    || die "the record of pool $pool is incomplete"
  file="$(sed -n 's/^BACKUP_FILE=//p' <<<"$record")"
  have="$(sed -n 's/^BACKUP_SHA256=//p' <<<"$record")"
  [ "${file##*/}" = "$f" ] || return 0
  [ "$have" = "$want" ] || die "$f is not the file its move recorded"
  recorded=yes
}

originals() {
  local f
  for f in elsa-*.pgdump.gz; do
    [ -e "$f" ] || [ -L "$f" ] || continue
    if ! plain_file "$f" || ! name_ok "$f"; then die "unexpected entry among the backups"; fi
    printf '%s\n' "$f"
  done
}

case "$action" in
  list)
    who="$(access .)" || die "the owner of the folder can't be read"
    echo "FOLDER $who"
    other=0
    for f in *pgdump* .*pgdump*; do
      [ -e "$f" ] || [ -L "$f" ] || continue
      if plain_file "$f" && name_ok "${f%.age}"; then
        who="$(access "$f")" || die "the owner of $f can't be read"
        echo "BACKUP $f $(bytes "$f") bytes, $(date -u -r "$f" +%FT%TZ), $who"
      else
        other=$((other + 1))
      fi
    done
    echo "other entries: $other"
    ;;
  encrypt)
    [ "$#" -ge 1 ] || die "no recipient"
    to=()
    for r in "$@"; do
      [[ "$r" =~ ^age1[a-z0-9]{58}$ ]] || die "bad recipient"
      # age would write two header lines for the same key.
      case " ${to[*]:-} " in *" $r "*) die "the same recipient twice" ;; esac
      to+=(-r "$r")
    done
    command -v age >/dev/null 2>&1 || die "age is not installed"
    list="$(originals)"
    [ -n "$list" ] || die "no backup to encrypt"
    umask 077
    tmp=""
    trap 'if [ -n "$tmp" ]; then rm -f -- "${tmp:?}"; fi' EXIT
    while IFS= read -r f; do
      before="$(sha "$f")"
      check_record "$f" "$before"
      gzip -t "$f" || die "$f is damaged"
      free="$(df -Pk . | awk 'NR==2 {print $4}')" || die "the free space can't be read"
      [[ "$free" =~ ^[0-9]+$ ]] || die "the free space can't be read"
      [ "$free" -ge $(( $(bytes "$f") / 1024 + 1 + reserve_kib )) ] || die "not enough free space to encrypt $f"
      # A new file of its own: never a path that something else may already use.
      tmp="$(mktemp ./.move-backup-encrypting.XXXXXXXX)"
      age "${to[@]}" "$f" > "$tmp"
      [ "$(sha "$f")" = "$before" ] || die "$f changed while it was encrypted"
      touch -r "$f" "$tmp"   # expire counts from the dump's time
      sync
      if { [ -e "$f.age" ] || [ -L "$f.age" ]; } && ! plain_file "$f.age"; then die "$f.age is not a file"; fi
      if [ -e "$f.age" ]; then
        keys="$(keys_in "$f.age")" || die "$f.age can't be read"
        [ "$keys" -le "$#" ] || die "$f.age opens with more keys than the new copy would"
      fi
      mv -f -- "$tmp" "$f.age"
      tmp=""
      echo "FILE $f $before $(sha "$f.age") $recorded"
    done <<<"$list"
    ;;
  send)
    if [ "$#" -ne 1 ] || ! name_ok "$1" || ! plain_file "$1.age"; then die "no such encrypted copy"; fi
    cat "$1.age"
    ;;
  remove)
    [ "$#" -ge 1 ] || die "nothing named to remove"
    # Everything is checked before the first removal.
    for line in "$@"; do
      IFS=: read -r f want enc extra <<<"$line"
      if ! name_ok "$f" || [[ ! "$want" =~ ^[0-9a-f]{64}$ || ! "$enc" =~ ^[0-9a-f]{64}$ || -n "$extra" ]]; then die "bad argument"; fi
      for x in "$f" "$f.age"; do
        plain_file "$x" || die "$x is missing"
      done
      [ "$(sha "$f")" = "$want" ] || die "$f is not the file that was checked"
      [ "$(sha "$f.age")" = "$enc" ] || die "$f.age is not the file that was checked"
      # encrypt refuses the same key twice, and the hash above ties this copy to it.
      keys="$(keys_in "$f.age")" || die "$f.age can't be read"
      [ "$keys" -ge 2 ] || die "$f.age opens with one key only"
    done
    for line in "$@"; do
      f="${line%%:*}"
      rm -f -- "${state_dir:?}/${f:?}"
      echo "REMOVED $f"
    done
    ;;
  expire)
    # Shell patterns, not lines of text: a name may hold a line break. Everything is
    # checked before the first removal.
    old=()
    for f in elsa-*.pgdump.gz.age; do
      [ -e "$f" ] || [ -L "$f" ] || continue
      if ! plain_file "$f" || ! name_ok "${f%.age}"; then die "unexpected entry among the encrypted copies"; fi
      hit="$(find "./$f" -maxdepth 0 -mtime +13)" || die "the date of $f can't be read"
      [ -z "$hit" ] || old+=("$f")
    done
    for f in ${old[@]+"${old[@]}"}; do
      [[ "$f" == *.pgdump.gz.age ]] || die "not an encrypted copy"
      rm -f -- "${state_dir:?}/${f:?}"
      echo "EXPIRED $f"
    done
    # What a cut-off run of encrypt left; this script holds the lock.
    for f in .move-backup-encrypting.*; do
      if plain_file "$f" && [[ "$f" =~ ^\.move-backup-encrypting\.[A-Za-z0-9]{8}$ ]]; then rm -f -- "${state_dir:?}/${f:?}"; fi
    done
    ;;
esac
