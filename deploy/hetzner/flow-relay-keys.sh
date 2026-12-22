#!/usr/bin/env bash
# The flow-store relay key: the Elsa cells sign their reads of the brain flow
# store with it, and the Lite Worker accepts it (secret FLOW_RELAY_KEYS, up to
# two keys). Only the Hetzner deploy makes, sets and rotates it
# (docs/HETZNER-DEPLOYMENT.md, "The flow-store relay key").
#
#   flow-relay-keys.sh prepare OUT   before the cells change
#   flow-relay-keys.sh finish  OUT   after every cell is healthy
#
# The state is kept on the server (0600): `current=<kid>:<key>`, the key the
# cells use, and `pending=<kid>:<key>`, a new key on its way in. It is never
# printed, never passed in argv, and reaches the hooks on stdin only.
#
# Hooks (executables; each reads its input on stdin):
#   RELAY_READ_STATE    prints the saved state: nothing only on a first
#                       deploy; fails if the state cannot be read, or is
#                       missing while the cells already hold a relay key
#   RELAY_SAVE_STATE    saves the state it reads
#   RELAY_SET_WORKER    sets the Worker's FLOW_RELAY_KEYS to what it reads
#   RELAY_PROBE         exits 0 if a read signed with the `<kid>:<key>` it
#                       reads gets the channel's index through the relay
# ROTATE=1 brings in a new key even when the current one is fine.
#
# prepare writes OUT (0600): FLOW_RELAY_KEY_ID, FLOW_RELAY_KEY (the key the
# cells get), RELAY_PROBED (1 or empty) and the state for finish.
#
# The rule that keeps every cell readable: whenever a pending key exists, the
# Worker accepts both it and the current key, so a cell holding either one is
# served. A run that fails anywhere leaves the pending key in the state; the
# next run takes it up again instead of making another. finish makes the
# pending key current only after the cells hold it, then drops the old one.
set -euo pipefail

bad() { echo "::error::$1" >&2; exit 1; }
KEY_RE='^[a-z0-9-]{1,32}:[A-Za-z0-9_-]{43}$'

cmd="${1:-}"
out="${2:-}"
[ -n "$out" ] || bad "usage: flow-relay-keys.sh prepare|finish OUT"
for hook in RELAY_READ_STATE RELAY_SAVE_STATE RELAY_SET_WORKER RELAY_PROBE; do
  [ -x "${!hook:-}" ] || bad "$hook is not set to an executable."
done
umask 077

# state_get NAME STATE: the NAME line's value, checked; empty if absent.
state_get() {
  local v
  v="$(sed -n "s/^$1=//p" <<<"$2" | head -1)"
  if [ -n "$v" ] && [[ ! "$v" =~ $KEY_RE ]]; then
    # Never echo it: it may be a key. Never replace it either: cells may hold
    # it, and a new key alone would lock them out. Fix the file by hand.
    bad "The saved relay state's $1 key is malformed; nothing was changed."
  fi
  printf '%s' "$v"
}

new_key() {
  local kid key
  # The time names it; the random part keeps two ids apart.
  kid="r-$(date -u +%Y%m%d-%H%M%S)-$(od -An -N2 -tx1 /dev/urandom | tr -d ' \n')"
  key="$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=\n')"
  printf '%s:%s' "$kid" "$key"
}

# keys A [B]: the Worker's list, without empties or a repeat.
keys() {
  if [ -n "${2:-}" ] && [ "$2" != "$1" ]; then printf '%s,%s' "$1" "$2"; else printf '%s' "$1"; fi
}

case "$cmd" in
prepare)
  state="$("$RELAY_READ_STATE" </dev/null)" || bad "Could not read the saved relay state."
  current="$(state_get current "$state")"
  pending="$(state_get pending "$state")"
  if [ -n "$state" ] && [ -z "$current$pending" ]; then
    bad "The saved relay state has no key; nothing was changed."
  fi
  if [ "$pending" = "$current" ]; then pending=""; fi
  if [ -z "$pending" ] && { [ -z "$current" ] || [ "${ROTATE:-}" = 1 ]; }; then
    pending="$(new_key)"
  fi
  # Saved before the Worker hears of it, so no later failure can lose it.
  if [ -n "$pending" ]; then
    printf 'current=%s\npending=%s\n' "$current" "$pending" | "$RELAY_SAVE_STATE" \
      || bad "Could not save the pending relay key."
  fi
  if [ -n "$current" ]; then worker="$(keys "$current" "$pending")"; else worker="$pending"; fi
  printf '%s' "$worker" | "$RELAY_SET_WORKER" || bad "Could not set the Worker's FLOW_RELAY_KEYS."
  # The cells move to the pending key only once the relay is seen to take it.
  cell="${pending:-$current}"
  probed=""
  if printf '%s' "$cell" | "$RELAY_PROBE"; then
    probed=1
  elif [ -n "$pending" ] && [ -n "$current" ] && printf '%s' "$current" | "$RELAY_PROBE"; then
    # The relay is up but does not take the new key yet: the cells keep the
    # current one, and the next run tries the pending one again.
    echo "::warning::The relay does not accept the new key yet; the cells keep the current one." >&2
    cell="$current"
    probed=1
  fi
  {
    printf 'FLOW_RELAY_KEY_ID=%s\n' "${cell%%:*}"
    printf 'FLOW_RELAY_KEY=%s\n' "${cell#*:}"
    printf 'RELAY_PROBED=%s\n' "$probed"
    printf 'RELAY_STATE_CURRENT=%s\n' "$current"
    printf 'RELAY_STATE_PENDING=%s\n' "$pending"
  } > "$out"
  ;;
finish)
  current="$(sed -n 's/^RELAY_STATE_CURRENT=//p' "$out")"
  pending="$(sed -n 's/^RELAY_STATE_PENDING=//p' "$out")"
  cell_kid="$(sed -n 's/^FLOW_RELAY_KEY_ID=//p' "$out")"
  probed="$(sed -n 's/^RELAY_PROBED=//p' "$out")"
  # Only a key the cells now hold, and the relay took, becomes current.
  if [ -n "$pending" ] && [ "$probed" = 1 ] && [ "$cell_kid" = "${pending%%:*}" ]; then
    printf 'current=%s\n' "$pending" | "$RELAY_SAVE_STATE" || bad "Could not save the relay key."
    current="$pending"
    pending=""
  fi
  if [ -z "$pending" ] && [ -n "$current" ]; then
    printf '%s' "$current" | "$RELAY_SET_WORKER" || bad "Could not drop the old relay key."
  fi
  ;;
*) bad "usage: flow-relay-keys.sh prepare|finish OUT" ;;
esac
