#!/usr/bin/env bash
# docs/recovery-copies.yml, the job that encrypts a backup again for the recovery key.
# Its steps run here in order, each with only what the file gives it, on a small set with
# throwaway keys and a folder as the bucket.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
job="$root/docs/recovery-copies.yml"
for tool in age age-keygen ssh-keygen jq python3; do command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed"; exit 1; }; done
real_age="$(command -v age)"
t="$(mktemp -d)"
trap 'rm -rf -- "${t:?}"' EXIT
fail() { echo "FAIL: $1"; [ ! -s "$t/log" ] || sed 's/^/  | /' "$t/log"; exit 1; }

mkdir "$t/bin" "$t/keys" "$t/plain"
# The bucket. No step that talks to it may have the private key.
cat > "$t/bin/wrangler" <<'STUB'
#!/usr/bin/env bash
set -eu
[ -z "${BACKUP_AGE_PRIVATE_KEY+x}" ] || echo "the private key is there for $3" >> "$LEAKS"
[ "${CLOUDFLARE_API_TOKEN:-} ${CLOUDFLARE_ACCOUNT_ID:-}" = "a-token an-account" ] || { echo "no access" >&2; exit 1; }
[ "$1 $2 $5 $7 $8 $9" = "r2 object --file --jurisdiction eu --remote" ] || { echo "unexpected: $*" >&2; exit 1; }
echo "$3 $4" >> "$CALLS"
case "$3" in
  get) cp "$STORE/$4" "$6" ;;
  put) mkdir -p "$(dirname "$STORE/$4")"; cp "$6" "$STORE/$4" ;;
esac
STUB
# The real age. No step that uses it may have access to the bucket.
cat > "$t/bin/age" <<STUB
#!/usr/bin/env bash
[ -z "\${CLOUDFLARE_API_TOKEN+x}\${CLOUDFLARE_ACCOUNT_ID+x}" ] || echo "access to the bucket is there for age" >> "\$LEAKS"
exec "$real_age" "\$@"
STUB
chmod +x "$t/bin/"*
export PATH="$t/bin:$PATH" STORE="$t/store" CALLS="$t/calls" LEAKS="$t/leaks"
unset BACKUP_AGE_PRIVATE_KEY CLOUDFLARE_API_TOKEN CLOUDFLARE_ACCOUNT_ID

# --- What the file says -----------------------------------------------------
step() { # step <name>: its script
  awk -v head="      - name: $1" '
    $0 == head { on = 1; next }
    on && /^      - / { exit }
    on && run { sub(/^          /, ""); print }
    on && /^        run: \|/ { run = 1 }' "$job"
}
given() { # given <name of a step>: "<variable> <where it comes from>" for its env
  awk -v head="      - name: $1" '
    $0 == head { on = 1; next }
    on && /^      - / { exit }
    on && /^          [A-Z_]+: \$\{\{ / { sub(/:$/, "", $1); print $1, $3 }' "$job"
}
top() { sed -n "/^env:/,/^[a-z]/s/^  $1: *//p" "$job"; }
steps=("Check the recovery key" "Download and check" "Encrypt again" "Upload and print the hashes")
for s in "${steps[@]}"; do [ -n "$(step "$s")" ] || fail "the step '$s' is not where expected"; done
[ "$(sed -n 's/^      - name: //p' "$job")" = "$(printf '%s\n' "Install age" "${steps[@]}")" ] || fail "the steps are not the expected ones, in this order"
bucket=$'CLOUDFLARE_API_TOKEN secrets.CLOUDFLARE_API_TOKEN\nCLOUDFLARE_ACCOUNT_ID secrets.CLOUDFLARE_ACCOUNT_ID'
[ "$(given "Check the recovery key")" = "RECOVERY vars.BACKUP_RECOVERY_RECIPIENT" ] || fail "the first step is given something else than the public key"
[ "$(given "Download and check")" = "$bucket" ] || fail "the download is given something else than access to the bucket"
[ "$(given "Encrypt again")" = "BACKUP_AGE_PRIVATE_KEY secrets.BACKUP_AGE_PRIVATE_KEY" ] || fail "encrypting is given something else than the private key"
[ "$(given "Upload and print the hashes")" = "$bucket" ] || fail "the upload is given something else than access to the bucket"
[ "$(grep -c 'secrets\.' "$job")" = 5 ] || fail "a secret is used somewhere else too"
for var in AGE_RECIPIENT BUCKET WRANGLER; do
  value="$(sed -n "s/^  $var: //p" .github/workflows/backup.yml)"
  [ -n "$value" ] && [ "$(top "$var")" = "$value" ] || fail "$var is not the one of backup.yml"
done
grep -q "^    if: github.ref == 'refs/heads/main'$" "$job" || fail "another branch could run it"
grep -q '^    environment: production$' "$job" || fail "it does not run where the key is"

# --- Running it -------------------------------------------------------------
nightly_public="$(age-keygen 2>/dev/null | tee "$t/keys/nightly" | age-keygen -y)"
recovery_public="$(age-keygen 2>/dev/null | tee "$t/keys/recovery" | age-keygen -y)"
other_public="$(age-keygen 2>/dev/null | age-keygen -y)"
name=2026-12-29-nightly
sets="$STORE/$(top BUCKET)"
objects=(elsa-desktop.pgdump.gz.age elsa-saas.pgdump.gz.age redis.rdb.gz.age)
fresh() { # a whole set for the nightly key only
  local o
  rm -rf -- "${t:?}/store" "${t:?}/work"
  mkdir -p "$sets/brain/$name" "$t/work"
  ln -s "$root/deploy" "$t/work/deploy"
  for o in "${objects[@]}"; do
    echo "plain text of $o" > "$t/plain/$o"
    "$real_age" -r "$nightly_public" -o "$sets/brain/$name/$o" "$t/plain/$o"
  done
  (cd "$sets/brain/$name" && for o in "${objects[@]}"; do jq -nc --arg n "$o" --arg s "$(sha256sum "$o" | cut -d' ' -f1)" '{name: $n, sha256: $s}'; done) \
    | jq -s '{taken_at_ms: 1798511459000, objects: .}' > "$t/manifest"
  mv "$t/manifest" "$sets/brain/$name/manifest.json"
}
key="$t/keys/nightly" # what the secret holds
run_job() { # run_job <variable> <confirmed key> [<name of the set>]: ends as the job would
  local s var from vars
  : > "$CALLS"; : > "$LEAKS"; : > "$t/log"
  for s in "${steps[@]}"; do
    step "$s" > "$t/step.sh"
    vars=()
    while read -r var from; do
      case "$from" in
        vars.BACKUP_RECOVERY_RECIPIENT) vars+=("$var=$1") ;;
        secrets.BACKUP_AGE_PRIVATE_KEY) vars+=("$var=$(cat "$key")") ;;
        secrets.CLOUDFLARE_API_TOKEN) vars+=("$var=a-token") ;;
        secrets.CLOUDFLARE_ACCOUNT_ID) vars+=("$var=an-account") ;;
        *) fail "unexpected: $var from $from" ;;
      esac
    done < <(given "$s")
    (cd "$t/work" && env "${vars[@]}" CONFIRMED="$2" SET="${3-$name}" AGE_RECIPIENT="$(top AGE_RECIPIENT)" BUCKET="$(top BUCKET)" \
      WRANGLER=wrangler bash -e "$t/step.sh") >> "$t/log" 2>&1 || return 1
  done
}
quiet() { # nothing private in the log, and nothing given to the wrong step
  if grep -q 'AGE-SECRET-KEY' "$t/log"; then : > "$t/log"; fail "$1: a private key is in the log"; fi
  if grep -q 'plain text' "$t/log"; then fail "$1: something decrypted is in the log"; fi
  if grep -rq 'plain text' "$t/work"; then fail "$1: something decrypted is on the disk"; fi
  [ ! -s "$LEAKS" ] || fail "$1: $(head -n 1 "$LEAKS")"
}

fresh
run_job "$recovery_public" "$recovery_public" || fail "a whole set was not encrypted again"
quiet "a good run"
[ "$(grep -c '^get ' "$CALLS") $(grep -c '^put ' "$CALLS")" = "4 3" ] || fail "not four downloads and three uploads"
for o in "${objects[@]}"; do
  copy="$sets/recovery/$name/$o"
  "$real_age" -d -i "$t/keys/recovery" "$copy" | cmp -s - "$t/plain/$o" || fail "the copy of $o does not open with the recovery key"
  if "$real_age" -d -i "$t/keys/nightly" "$copy" >/dev/null 2>&1; then fail "the copy of $o opens with the nightly key"; fi
done
# The log ends with the hash of each copy, worked out here again, and has each only once.
want="$(for o in "${objects[@]}"; do python3 -I -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest() + "  " + sys.argv[2])' "$sets/recovery/$name/$o" "$o"; done)"
[ "$(tail -n 3 "$t/log")" = "$want" ] || fail "the log does not end with the hashes of the three copies"
[ "$(grep -E '^[0-9a-f]{64} ' "$t/log")" = "$want" ] || fail "a hash is in the log more than once"
[ "$(head -n 1 "$t/work/set.txt")" = 1798511459000 ] || fail "not the time of the original manifest"

# A key that is wrong in any way stops the job before anything is read.
last="${recovery_public: -1}"; [ "$last" = q ] && other=p || other=q
typo="${recovery_public%?}$other"
refused() { # refused <what> <variable> <confirmed key> [<name of the set>]
  local value
  fresh
  if run_job "${@:2}"; then fail "$1: not refused"; fi
  [ ! -s "$CALLS" ] || fail "$1: the bucket was read"
  grep -q '^::error::' "$t/log" || fail "$1: no clear error"
  quiet "$1"
  for value in "$2" "$3"; do
    value="${value%$'\n'}"
    if [ -n "$value" ] && grep -qF -- "$value" "$t/log"; then fail "$1: the value is in the log"; fi
  done
}
refused "no key" "" ""
refused "a key that nobody confirmed" "$recovery_public" ""
refused "no key in the variable" "" "$recovery_public"
refused "another key than the confirmed one" "$other_public" "$recovery_public"
refused "the nightly key" "$(top AGE_RECIPIENT)" "$(top AGE_RECIPIENT)"
refused "a key with a typo" "$typo" "$typo"
for bad in age1short "${recovery_public}q" "$recovery_public $other_public" "$recovery_public"$'\n' "$(tail -n 1 "$t/keys/recovery")"; do
  refused "a key of the wrong form" "$bad" "$bad"
done
# age takes this one too, but it is no recovery key.
ssh-keygen -q -t ed25519 -N "" -C "" -f "$t/keys/ssh"
ssh_public="$(cut -d' ' -f1,2 "$t/keys/ssh.pub")"
"$real_age" -r "$ssh_public" </dev/null >/dev/null 2>&1 || fail "setup: age does not take an SSH key"
refused "a key of another kind" "$ssh_public" "$ssh_public"
refused "no name" "$recovery_public" "$recovery_public" ""
refused "a bad name" "$recovery_public" "$recovery_public" ../2026-12-29
run_job "$(top RECOVERY)" "$(top CONFIRMED)" "$(top SET)" && fail "the file runs before anybody has filled it in"
[ ! -s "$CALLS" ] || fail "the file reads the bucket before anybody has filled it in"

# Later failures upload nothing and say nothing private.
broken() { # broken <what>
  if run_job "$recovery_public" "$recovery_public"; then fail "$1: not refused"; fi
  if grep -q '^put ' "$CALLS"; then fail "$1: something was uploaded"; fi
  quiet "$1"
}
fresh; echo x >> "$sets/brain/$name/redis.rdb.gz.age"; broken "an original that does not match"
fresh; echo other | "$real_age" -r "$nightly_public" > "$sets/brain/$name/redis.rdb.gz.age"; broken "an original that opens but is not the one in the manifest"
fresh; rm -- "${sets:?}/brain/$name/redis.rdb.gz.age"; broken "an original that is not there"
fresh; key="$t/keys/recovery"; broken "a set that the key does not open"

echo "recovery copies: all checks passed"
