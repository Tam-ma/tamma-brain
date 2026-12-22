#!/usr/bin/env bash
# Checks deploy/hetzner/flow-relay-keys.sh against a made-up world: the
# server's saved state, the Worker's FLOW_RELAY_KEYS and the key the cells
# hold. A deploy is failed at every step of a rotation in turn; at no point
# may the cells hold a key the Worker does not accept, and the next deploy
# must finish the rotation with the same new key.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $1" >&2; exit 1; }
script="$PWD/deploy/hetzner/flow-relay-keys.sh"

# Hooks. Each counts its calls in $W/calls and fails when FAIL_AT names it
# with its call number (hook:n).
mkdir -p "$work/bin"
hook() {
  cat > "$work/bin/$1" <<EOF
#!/usr/bin/env bash
set -euo pipefail
W="\$WORLD"
n=\$(( \$(grep -c "^$1\$" "\$W/calls" 2>/dev/null || true) + 1 ))
echo "$1" >> "\$W/calls"
if [ "\${FAIL_AT:-}" = "$1:\$n" ]; then cat >/dev/null; exit 1; fi
$2
EOF
  chmod +x "$work/bin/$1"
}
# The cells' key must stay accepted whatever the Worker is set to.
hook read_state 'cat "$W/state" 2>/dev/null || true'
hook save_state 'cat > "$W/state"'
hook set_worker 'cat > "$W/worker"
for c in "$W"/cell-*; do
  [ -s "$c" ] || continue
  tr "," "\n" < "$W/worker" | grep -qxF "$(cat "$c")" || echo "cells locked out" >> "$W/violations"
done'
hook probe 'k="$(cat)"
[ -z "${RELAY_DOWN:-}" ] || exit 1
[ -z "${REFUSE:-}" ] || [ "${k%%:*}" != "$REFUSE" ] || exit 1
tr "," "\n" < "$W/worker" | grep -qxF "$k"'

export RELAY_READ_STATE="$work/bin/read_state" RELAY_SAVE_STATE="$work/bin/save_state"
export RELAY_SET_WORKER="$work/bin/set_worker" RELAY_PROBE="$work/bin/probe"

# deploy: one Hetzner deploy with relay pools: prepare, roll the cells (the
# roll fails when FAIL_AT=roll:1), finish. Returns non-zero if it failed.
deploy() {
  local out="$WORLD/out"
  bash "$script" prepare "$out" 2>>"$WORLD/err" || return 1
  grep -q '^RELAY_PROBED=1$' "$out" || return 1
  # Two cells, rolled one at a time: a failure between them leaves the cells
  # on different keys.
  local key n
  key="$(sed -n 's/^FLOW_RELAY_KEY_ID=//p' "$out"):$(sed -n 's/^FLOW_RELAY_KEY=//p' "$out")"
  for n in 1 2; do
    echo "roll" >> "$WORLD/calls"
    if [ "${FAIL_AT:-}" = "roll:$n" ]; then return 1; fi
    printf '%s' "$key" > "$WORLD/cell-$n"
    if ! tr "," "\n" < "$WORLD/worker" | grep -qxF "$key"; then
      echo "cells rolled to a key the Worker refuses" >> "$WORLD/violations"
    fi
  done
  bash "$script" finish "$out" 2>>"$WORLD/err" || return 1
}
new_world() {
  WORLD="$work/w$1"; export WORLD; rm -rf "$WORLD"; mkdir -p "$WORLD"; : > "$WORLD/calls"; : > "$WORLD/err"
}
settled() { # the state has one current key, the Worker only it, the cells it
  local cur; cur="$(sed -n 's/^current=//p' "$WORLD/state")"
  [ -n "$cur" ] || fail "$1: no current key"
  ! grep -q '^pending=.' "$WORLD/state" || fail "$1: a key is still pending"
  [ "$(cat "$WORLD/worker")" = "$cur" ] || fail "$1: the Worker has $(tr -cd ',' < "$WORLD/worker" | wc -c | tr -d ' ') extra keys"
  [ "$(cat "$WORLD/cell-1")" = "$cur" ] && [ "$(cat "$WORLD/cell-2")" = "$cur" ] || fail "$1: the cells do not hold the current key"
  [ ! -s "$WORLD/violations" ] || fail "$1: $(sort -u "$WORLD/violations" | tr '\n' ';')"
  # No key ever reaches stderr.
  if grep -qE '[A-Za-z0-9_-]{43}' "$WORLD/err"; then fail "$1: a key in the log"; fi
}

# First deploy makes a key; later ones keep it.
new_world first; deploy || fail "first deploy"; settled "first deploy"
first="$(cat "$WORLD/cell-1")"
[[ "$first" =~ ^r-[0-9]{8}-[0-9]{6}-[0-9a-f]{4}:[A-Za-z0-9_-]{43}$ ]] || fail "the key's form"
deploy || fail "second deploy"; settled "second deploy"
[ "$(cat "$WORLD/cell-1")" = "$first" ] || fail "a plain deploy changed the key"

# A rotation that succeeds.
ROTATE=1 deploy || fail "rotation"; settled "rotation"
[ "$(cat "$WORLD/cell-1")" != "$first" ] || fail "the rotation kept the old key"

# Count a rotation's steps, then fail at each one in turn.
new_world count; deploy; : > "$WORLD/calls"; ROTATE=1 deploy
steps=()
while IFS= read -r s; do steps+=("$s"); done < <(awk '{ print $0 ":" ++n[$0] }' "$WORLD/calls")
[ "${#steps[@]}" -ge 6 ] || fail "a rotation has only ${#steps[@]} steps"
for step in "${steps[@]}"; do
  new_world "fail-${step/:/-}"; deploy; settled "before failing at $step"
  before="$(cat "$WORLD/cell-1")"; : > "$WORLD/calls"
  # Some failures are survived (a refused probe leaves the cells on the
  # current key); either way the cells must stay readable.
  ROTATE=1 FAIL_AT="$step" deploy || true
  [ ! -s "$WORLD/violations" ] || fail "failed at $step: $(sort -u "$WORLD/violations" | tr '\n' ';')"
  pending="$(sed -n 's/^pending=//p' "$WORLD/state")"
  # The next deploy, rotation asked or not, finishes it.
  deploy || fail "the deploy after a failed $step"
  settled "the deploy after a failed $step"
  if [ -n "$pending" ]; then
    [ "$(cat "$WORLD/cell-1")" = "$pending" ] || fail "the deploy after a failed $step did not reuse the pending key"
  fi
  [ "$(cat "$WORLD/cell-1")" != "$before" ] || [ -z "$pending" ] || fail "failed at $step: rotation lost"
done

# The relay down: nothing moves, the next deploy picks up.
new_world down; deploy; before="$(cat "$WORLD/cell-1")"
if ROTATE=1 RELAY_DOWN=1 deploy; then fail "deployed relay pools with the relay down"; fi
[ "$(cat "$WORLD/cell-1")" = "$before" ] || fail "the cells moved with the relay down"
deploy || fail "the deploy after the relay was down"; settled "after the relay was down"
[ "$(cat "$WORLD/cell-1")" != "$before" ] || fail "the rotation was lost while the relay was down"

# The relay up but not taking the new key: the cells keep the current one.
new_world refuse; deploy; before="$(cat "$WORLD/cell-1")"
ROTATE=1 FAIL_AT=roll:1 deploy || true
pending="$(sed -n 's/^pending=//p' "$WORLD/state")"; [ -n "$pending" ] || fail "no pending key"
REFUSE="${pending%%:*}" deploy || fail "a deploy while the relay refuses the new key"
[ "$(cat "$WORLD/cell-1")" = "$before" ] || fail "the cells moved to a key the relay refuses"
grep -q "^pending=$pending$" "$WORLD/state" || fail "the refused pending key was dropped"
tr "," "\n" < "$WORLD/worker" | grep -qxF "$pending" || fail "the Worker dropped the pending key"
deploy || fail "the deploy after the refusal"; settled "after the refusal"
[ "$(cat "$WORLD/cell-1")" = "$pending" ] || fail "the pending key was not reused"

# A malformed or empty saved state stops the deploy and changes nothing:
# the cells may hold a key, and a new one alone would lock them out.
for bad in "current=r-x:$(printf 'k%.0s' $(seq 42))" "junk"; do
  new_world bad; deploy; good="$(cat "$WORLD/cell-1")"
  printf '%s\n' "$bad" > "$WORLD/state"; cp "$WORLD/worker" "$WORLD/worker.before"
  if deploy; then fail "deployed over a bad saved state"; fi
  [ "$(cat "$WORLD/state")" = "$bad" ] || fail "the bad saved state was rewritten"
  cmp -s "$WORLD/worker" "$WORLD/worker.before" || fail "the Worker changed over a bad saved state"
  [ "$(cat "$WORLD/cell-1")" = "$good" ] || fail "the cells changed over a bad saved state"
  if grep -q 'kkkkkkkk' "$WORLD/err"; then fail "the malformed key was shown"; fi
done
# A state that cannot be read stops the deploy before anything is changed.
new_world unread; deploy; cp "$WORLD/worker" "$WORLD/worker.before"; : > "$WORLD/calls"
if FAIL_AT=read_state:1 deploy; then fail "deployed without reading the state"; fi
cmp -s "$WORLD/worker" "$WORLD/worker.before" || fail "the Worker changed without the state"

# Hooks that are not set.
if env -u RELAY_PROBE bash "$script" prepare "$work/x" 2>/dev/null; then fail "ran without a probe hook"; fi
echo "flow relay keys: ok (${#steps[@]} failure points)"
