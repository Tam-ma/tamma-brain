#!/usr/bin/env bash
# Reads the cells' flow index from the store with the credential a deploy would
# give them. Only reads. Prints the index's number and commit.
#
#   CLOUDFLARE_ACCOUNT_ID, FLOWS_STORE_ACCESS_KEY_ID, FLOWS_STORE_SECRET_ACCESS_KEY
#   FLOWS_STORE_URL  another address, for tests
set -euo pipefail
bucket=tamma-flows-brain
index=production/index.json

bad() { echo "::error::$1" >&2; exit 1; }
missing=()
for name in CLOUDFLARE_ACCOUNT_ID FLOWS_STORE_ACCESS_KEY_ID FLOWS_STORE_SECRET_ACCESS_KEY; do
  [ -n "${!name:-}" ] || missing+=("$name")
done
[ "${#missing[@]}" -eq 0 ] || bad "Not set: ${missing[*]}."
for name in CLOUDFLARE_ACCOUNT_ID FLOWS_STORE_ACCESS_KEY_ID FLOWS_STORE_SECRET_ACCESS_KEY; do
  [[ "${!name}" =~ ^[A-Za-z0-9]+$ ]] || bad "$name has unexpected characters."
done
url="${FLOWS_STORE_URL:-https://$CLOUDFLARE_ACCOUNT_ID.r2.cloudflarestorage.com}"
body="$(mktemp)"
trap 'rm -f "$body"' EXIT

# status BUCKET: the HTTP status of its index. The credential goes in on
# stdin, so it is in no argument list.
status() {
  printf 'user = "%s:%s"\n' "$FLOWS_STORE_ACCESS_KEY_ID" "$FLOWS_STORE_SECRET_ACCESS_KEY" |
    curl -sS -K - --aws-sigv4 aws:amz:auto:s3 --max-time 20 --retry 2 \
      -o "$body" -w '%{http_code}' "$url/$1/$index" || true
}

got="$(status "$bucket")"
case "$got" in
  200) ;;
  401 | 403) bad "The store refused the key for $bucket ($got)." ;;
  404) bad "$bucket has no $index." ;;
  *) bad "$bucket did not answer as expected (${got:-no answer})." ;;
esac
# The cells check the signature. This only shows that it is an index.
python3 -I - "$body" <<'PY' || bad "$index is not a signed flow index for the cells."
import base64, json, sys
e = json.load(open(sys.argv[1]))
assert e["schema"] == "tamma.signed-flow-index.v1"
p = json.loads(base64.urlsafe_b64decode(e["payload"] + "=" * (-len(e["payload"]) % 4)))
assert (p["target"], p["channel"]) == ("brain", "production")
assert p["flows"]
print(f"The key reads the cells' flows: index {int(p['seq'])}, commit {p['commit'][:7]}, {len(p['flows'])} flows.")
PY
if [ "$(status tamma-flows-lite)" = 200 ]; then
  echo "::warning::The key also reads tamma-flows-lite. The cells need $bucket only."
fi
