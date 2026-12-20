#!/usr/bin/env bash
# Reads the cells' flow index and the flow files it lists from the store, with
# the credential a deploy would give the cells. Only reads. Prints the index's
# number and commit.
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
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# store ARGS...: a signed curl. The credential and stdin's options go in as a
# config on stdin, so no argument list has them.
store() {
  { printf 'user = "%s:%s"\n' "$FLOWS_STORE_ACCESS_KEY_ID" "$FLOWS_STORE_SECRET_ACCESS_KEY"; cat; } |
    curl -sS -K - --aws-sigv4 aws:amz:auto:s3 --max-time 20 "$@"
}
retry=(--retry 2 --retry-max-time 40)

got="$(store "${retry[@]}" -o "$work/index" -w '%{http_code}' "$url/$bucket/$index" </dev/null || true)"
case "$got" in
  200) ;;
  401 | 403) bad "The store refused the key for $bucket ($got)." ;;
  404) bad "$bucket has no $index." ;;
  *) bad "$bucket did not answer as expected (${got:-no answer})." ;;
esac

# What a cell refuses an index for, except the signature: only the cells check
# that. Writes a curl config that fetches the files.
mkdir "$work/files"
python3 -I - "$work" "$url/$bucket/production" <<'PY' 2>/dev/null || bad "$index is not a signed flow index the cells can use."
import base64, json, re, sys
work, url = sys.argv[1:]
raw = open(f"{work}/index", "rb").read()
assert len(raw) <= 1024 * 1024
e = json.loads(raw)
assert e["schema"] == "tamma.signed-flow-index.v1"
assert e["signatures"] and all(s["key_id"] and s["sig"] for s in e["signatures"])
p = json.loads(base64.urlsafe_b64decode(e["payload"] + "=" * (-len(e["payload"]) % 4)))
assert (p["schema"], p["target"], p["channel"]) == ("tamma.flow-index.v1", "brain", "production")
assert p["flows"]
files = []
for flow in p["flows"].values():
    assert flow["active"] in flow["versions"]
    for v in flow["versions"].values():
        assert re.fullmatch(r"[A-Za-z0-9._/-]+", v["path"]) and ".." not in v["path"]
        assert re.fullmatch(r"[0-9a-f]{64}", v["sha256"]) and 0 < v["size"] <= 4 * 1024 * 1024
        assert isinstance(v["requires"], dict)
        files.append([v["sha256"], v["size"]])
        with open(f"{work}/fetch", "a") as f:
            f.write(f'url = "{url}/{v["path"]}"\noutput = "{work}/files/{len(files) - 1}"\n')
json.dump(files, open(f"{work}/want", "w"))
open(f"{work}/summary", "w").write(
    f"The key reads the cells' flows: index {int(p['seq'])}, commit {p['commit'][:7]}, "
    f"{len(p['flows'])} flows, {len(files)} files.")
PY

# One missing file, and a cell takes nothing from the index.
store "${retry[@]}" --fail --parallel --parallel-max 8 < "$work/fetch" > /dev/null 2>&1 || true
python3 -I - "$work" <<'PY' || bad "Not every file in $index is in $bucket as the index describes it."
import hashlib, json, os, sys
work = sys.argv[1]
wrong = 0
for i, (sha, size) in enumerate(json.load(open(f"{work}/want"))):
    path = f"{work}/files/{i}"
    data = open(path, "rb").read() if os.path.exists(path) else b""
    wrong += len(data) != size or hashlib.sha256(data).hexdigest() != sha
if wrong: sys.exit(f"{wrong} missing or different.")
PY
cat "$work/summary"; echo

# Advice only, so one short try.
if [ "$(store --max-time 10 -o /dev/null -w '%{http_code}' "$url/tamma-flows-lite/$index" </dev/null 2>/dev/null || true)" = 200 ]; then
  echo "::warning::The key also reads tamma-flows-lite. The cells need $bucket only."
fi
