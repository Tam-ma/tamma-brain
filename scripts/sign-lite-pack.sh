#!/usr/bin/env bash
# Sign a published pack version for Lite and make it the active one.
#
#   scripts/sign-lite-pack.sh <version> <path-to-key> [pack-id]
#
# Takes packs/<pack-id>/pack-<version>.json as committed, signs it, writes its
# bundle and a channel with the next seq (the new version active, the old one
# draining), and checks both as deploy-lite.yml does. It writes only
# deploy/lite/r2/packs/<pack-id>/<version>/bundle.json and
# deploy/lite/r2/channels/lite.json, and only after every check passes.
# Nothing is uploaded or deployed: commit the two files in a normal PR.
#
# The key is only ever passed on as a path: never printed, copied or stored.
# LITE_PACK_PUBKEYS overrides the Worker's trusted keys, to try the script with
# a throwaway key; leave it unset for the real one.
set -euo pipefail

die() { echo "sign-lite-pack: $*" >&2; exit 1; }
[ $# -ge 2 ] && [ $# -le 3 ] || die "usage: $0 <version> <path-to-key> [pack-id]"
version=$1
pack=${3:-reference}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be major.minor.patch"
[[ $pack =~ ^[a-z0-9][a-z0-9-]*$ ]] || die "bad pack id"
[ -f "$2" ] && [ -r "$2" ] || die "cannot read the key file"
key=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")

cd "$(dirname "$0")/.."
case $key in "$PWD"/*) die "the key is inside the repository; move it out first" ;; esac

src=crates/tamma-brain-core/packs/$pack/pack-$version.json
r2=deploy/lite/r2
bundle=packs/$pack/$version/bundle.json
[ -f "$src" ] || die "$src not found"
git ls-files --error-unmatch "$src" >/dev/null 2>&1 && git diff --quiet HEAD -- "$src" \
  || die "$src is not committed as it is now; sign only what was merged"
[ ! -e "$r2/$bundle" ] || die "$r2/$bundle exists; a signed version never changes"
pubkeys=${LITE_PACK_PUBKEYS:-$(sed -n 's/^PACK_PUBKEYS = "\([^"]*\)".*/\1/p' crates/tamma-brain-lite-worker/wrangler.toml | head -1)}
[ -n "$pubkeys" ] || die "PACK_PUBKEYS not found in wrangler.toml"

cargo build -q -p tamma-brain-server --bin tamma-brain-packtool -p tamma-brain-lite --bin tamma-brain-lite-tool
packtool() { cargo run -q -p tamma-brain-server --bin tamma-brain-packtool -- "$@"; }
litetool() { cargo run -q -p tamma-brain-lite --bin tamma-brain-lite-tool -- "$@"; }

# Work on a copy; the real files change only at the end.
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
mkdir "$tmp/pack"
cp "$src" "$tmp/pack/pack.json"
cp -R "$r2" "$tmp/r2"
mkdir -p "$tmp/r2/$(dirname "$bundle")"

echo "== sign $pack@$version"
packtool sign "$tmp/pack" "$key"
echo "== bundle"
litetool bundle "$tmp/pack" "$pubkeys" >"$tmp/r2/$bundle" \
  || die "the bundle was refused: is this the key the Worker trusts?"
echo "== channel"
python3 -I - "$r2/channels/lite.json" "$pack@$version" >"$tmp/channel.json" <<'PY'
import base64, json, sys
payload = json.load(open(sys.argv[1]))["payload"]
ch = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
ch["seq"] += 1
ch["draining"] = [ch["active"]] + ch["draining"]
ch["active"] = sys.argv[2]
ch["bundles"] = {}
json.dump(ch, sys.stdout)
PY
litetool channel "$key" "$tmp/channel.json" "$tmp/r2" >"$tmp/lite.json"
mv "$tmp/lite.json" "$tmp/r2/channels/lite.json"
echo "== check, as deploy-lite.yml does"
litetool check "$tmp/r2/channels/lite.json" "$tmp/r2" "$pubkeys" lite

mkdir -p "$r2/$(dirname "$bundle")"
cp "$tmp/r2/$bundle" "$r2/$bundle"
cp "$tmp/r2/channels/lite.json" "$r2/channels/lite.json"
seq=$(python3 -I -c 'import json,sys; print(json.load(open(sys.argv[1]))["seq"])' "$tmp/channel.json")
echo
echo "Signed. Commit these two files in a PR:"
echo "  $r2/$bundle"
echo "  $r2/channels/lite.json"
echo "In the same PR set MIN_CHANNEL_SEQ to \"$seq\" in crates/tamma-brain-lite-worker/wrangler.toml."
