#!/usr/bin/env bash
# Checks how a deploy gives the Elsa cells their images and the flow store
# (deploy/hetzner/flow-store-env.sh and the compose file), with made-up values.
# --network also starts the Desktop forwarder and checks that a container on
# the pool's internal store network reaches the store's host through it, and no other.
set -euo pipefail
cd "$(dirname "$0")/.."

ACCOUNT=0123456789abcdef0123456789abcdef
HOST="$ACCOUNT.r2.cloudflarestorage.com"
work="$(mktemp -d)"
project="flow-store-test-$$"
compose=(docker compose -p "$project" --env-file "$work/env" -f deploy/docker-compose.cells.yml)
cleanup() {
  if [ -e "$work/started" ]; then
    "${compose[@]}" --profile flows-desktop down -v --remove-orphans >/dev/null 2>&1 || true
  fi
  [ -z "${stub:-}" ] || kill "$stub" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() { echo "FAIL: $1" >&2; exit 1; }
# mapping NAME=VALUE...: run the mapping with only these settings.
mapping() { env -i PATH="$PATH" "$@" bash deploy/hetzner/flow-store-env.sh > "$work/out" 2> "$work/err"; }
expect() { [ "$(cat "$work/out")" = "$1" ] || fail "$2: got $(cat "$work/out")"; }

old=sha-65fa001 new=sha-0123abc
image=ghcr.io/tam-ma/tamma-elsa
built_in="TAMMA_ELSA_DESKTOP_IMAGE=$image:$old
TAMMA_ELSA_SAAS_IMAGE=$image:$old"
saas_store="TAMMA_ELSA_DESKTOP_IMAGE=$image:$old
TAMMA_ELSA_SAAS_IMAGE=$image:$new
FLOWS_SAAS_S3_HOST=$HOST
FLOWS_SAAS_S3_ACCESS_KEY_ID=testid
FLOWS_SAAS_S3_SECRET_ACCESS_KEY=testvalue"
creds=(CLOUDFLARE_ACCOUNT_ID="$ACCOUNT" FLOWS_STORE_ACCESS_KEY_ID=testid FLOWS_STORE_SECRET_ACCESS_KEY=testvalue)

mapping; expect "$built_in" "nothing set"
mapping "${creds[@]}"; expect "$built_in" "the secrets alone change no pool"
mapping ELSA_TAG_SAAS="$new" "${creds[@]}"; expect "$saas_store" "one pool on a newer image"
# refused NAME: the mapping failed, wrote nothing and named NAME, not a value.
refused() {
  [ ! -s "$work/out" ] || fail "wrote settings without a good $1"
  grep -q "^::error.*$1" "$work/err" || fail "the error does not name $1"
  if grep -q 'testid\|testvalue' "$work/err"; then fail "the error shows a value"; fi
}
for drop in 0 1 2; do
  some=("${creds[@]}"); name="${some[$drop]%%=*}"; unset "some[$drop]"
  mapping "${some[@]}"; expect "$built_in" "the built-in image does not need $name"
  if mapping ELSA_TAG_SAAS="$new" "${some[@]}"; then fail "a newer image without $name"; fi
  refused "$name"
done
# Values that cannot be right, and tags that move.
for bad in CLOUDFLARE_ACCOUNT_ID=not-an-account FLOWS_STORE_ACCESS_KEY_ID='testid$x' \
           FLOWS_STORE_SECRET_ACCESS_KEY=$'testvalue\nCELL_KEY_SAAS=x'; do
  if mapping ELSA_TAG_SAAS="$new" "${creds[@]}" "$bad"; then fail "accepted a bad ${bad%%=*}"; fi
  refused "${bad%%=*}"
done
for tag in main latest 'sha-0123abc;id' "$old@sha256:00"; do
  if mapping ELSA_TAG_DESKTOP="$tag" "${creds[@]}"; then fail "accepted the tag $tag"; fi
  refused DESKTOP
done

# What the cells get from Compose.
for v in $(grep -o '\${[A-Z0-9_]*:?' deploy/docker-compose.cells.yml | tr -d '${:?' | sort -u); do echo "$v=unused"; done > "$work/base"
render() { cat "$work/base" "$work/out" > "$work/env"; "${compose[@]}" --profile "*" config --format json > "$work/config.json"; }
check() { python3 -I - "$work/config.json" "$@" <<'PY'
import json, sys
config = json.load(open(sys.argv[1]))
want = dict(p.split("=") for p in sys.argv[2:])
services, networks = config["services"], config["networks"]
for pool, source in want.items():
    for n in (1, 2):
        cell = services[f"{pool}-cell-{n}"]
        env = cell["environment"]
        assert "TAMMA_BRAIN_FLOWS_SOURCE" not in env
        assert cell["image"] == f"ghcr.io/tam-ma/tamma-elsa:{source}", (pool, n, cell["image"])
        on = source != "sha-65fa001"
        keys = [env[f"TAMMA_BRAIN_FLOWS_S3_{k}"] for k in ("ACCESS_KEY_ID", "SECRET_ACCESS_KEY")]
        assert keys == (["testid", "testvalue"] if on else ["", ""]), (pool, n, "credential")
        # A cell has no way out of its own.
        assert all(networks[name].get("internal") for name in cell["networks"]), (pool, n, "network")
        endpoint = env["TAMMA_BRAIN_FLOWS_S3_ENDPOINT"]
        assert endpoint.startswith("https://") if on else endpoint == "", (pool, n, endpoint)
    proxy = services[f"flow-store-{pool}"]
    assert set(proxy["networks"]) == {f"store-{pool}", f"flows-{pool}"}, pool
    on_network = {name for name, s in services.items() if f"store-{pool}" in (s.get("networks") or {})}
    assert on_network == {f"{pool}-cell-1", f"{pool}-cell-2", f"flow-store-{pool}"}, on_network
    assert not proxy.get("ports"), pool
    if on:
        host = endpoint.removeprefix("https://")
        assert proxy["networks"][f"store-{pool}"]["aliases"] == [host], pool
        assert proxy["environment"] == {"STORE_HOST": host}, pool
# The secret reaches the cells of that pool and nothing else.
holders = {name for name, s in services.items() if "testvalue" in json.dumps(s)}
assert holders == {f"{p}-cell-{n}" for p, s in want.items() if s != "sha-65fa001" for n in (1, 2)}, holders
PY
}
mapping; render; check desktop="$old" saas="$old"
mapping ELSA_TAG_SAAS="$new" "${creds[@]}"; render; check desktop="$old" saas="$new"
mapping ELSA_TAG_DESKTOP="$new" ELSA_TAG_SAAS="$new" "${creds[@]}"; render; check desktop="$new" saas="$new"
echo "flow store mapping: ok"

# The key check, against a stand-in for R2 that knows one key and which
# buckets it may read. It checks the signature as S3 defines it.
cat > "$work/r2.py" <<'PY'
import base64, hashlib, hmac, http.server, json, os, re, sys
work = sys.argv[1]
def envelope(target):
    p = {"schema": "tamma.flow-index.v1", "target": target, "channel": "production",
         "seq": 7, "commit": "a" * 40, "flows": {"sample": {}}}
    payload = base64.urlsafe_b64encode(json.dumps(p).encode()).decode().rstrip("=")
    return json.dumps({"schema": "tamma.signed-flow-index.v1", "payload": payload, "signatures": []})
def h(k, m): return hmac.new(k, m.encode(), hashlib.sha256).digest()
class R2(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def signed(self):
        m = re.fullmatch(r"AWS4-HMAC-SHA256 Credential=testid/(\d{8}/auto/s3/aws4_request), ?"
                         r"SignedHeaders=([^,]+), ?Signature=(\w+)", self.headers.get("authorization", ""))
        if not m: return False
        scope, names, sig = m.groups()
        head = "".join(f"{n}:{self.headers[n].strip()}\n" for n in names.split(";"))
        body = self.headers.get("x-amz-content-sha256") or hashlib.sha256(b"").hexdigest()
        req = "\n".join(["GET", self.path, "", head, names, body])
        text = "\n".join(["AWS4-HMAC-SHA256", self.headers["x-amz-date"], scope, hashlib.sha256(req.encode()).hexdigest()])
        key = b"AWS4testvalue"
        for part in scope.split("/"): key = h(key, part)
        return hmac.compare_digest(h(key, text).hex(), sig)
    def do_GET(self):
        mode = open(f"{work}/mode").read().strip()
        bucket = self.path.split("/")[1]
        target = {"tamma-flows-brain": "brain", "tamma-flows-lite": "lite"}[bucket]
        assert self.path == f"/{bucket}/production/index.json"
        code, body = 200, envelope("lite" if mode == "other" else target)
        if not self.signed() or (target == "lite" and mode != "wide"): code, body = 403, "no"
        elif mode == "empty": code, body = 404, "none"
        elif mode == "junk": body = "<html>"
        self.send_response(code); self.end_headers(); self.wfile.write(body.encode())
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), R2)
open(f"{work}/port.new", "w").write(str(s.server_port)); os.rename(f"{work}/port.new", f"{work}/port")
s.serve_forever()
PY
echo ok > "$work/mode"
python3 -I "$work/r2.py" "$work" & stub=$!
for _ in $(seq 50); do [ -e "$work/port" ] && break; sleep 0.1; done
key_check() {
  env -i PATH="$PATH" FLOWS_STORE_URL="http://127.0.0.1:$(cat "$work/port")" "${creds[@]}" "$@" \
    bash deploy/hetzner/check-flow-store.sh > "$work/out" 2> "$work/err"
}
key_check || fail "a good key: $(cat "$work/err")"
grep -q "index 7, commit aaaaaaa, 1 flows" "$work/out" || fail "a good key: $(cat "$work/out")"
if grep -q warning "$work/out"; then fail "warned about a key for one bucket"; fi
echo wide > "$work/mode"; key_check; grep -q "^::warning.*tamma-flows-lite" "$work/out" || fail "no warning about a wider key"
# no MODE WHAT [NAME=VALUE]: refused, with WHAT in the error and no value.
no() {
  echo "$1" > "$work/mode"; local what="$2"; shift 2
  if key_check "$@"; then fail "passed: $what"; fi
  refused "$what"
}
no ok "refused the key" FLOWS_STORE_SECRET_ACCESS_KEY=testvalueX
no ok "refused the key" FLOWS_STORE_ACCESS_KEY_ID=testidX
no ok "FLOWS_STORE_ACCESS_KEY_ID" FLOWS_STORE_ACCESS_KEY_ID=
no empty "has no production/index.json"
no junk "not a signed flow index"
no other "not a signed flow index"
kill "$stub"; wait "$stub" 2>/dev/null || true
no ok "did not answer"
echo "flow store key check: ok"

[ "${1:-}" = --network ] || exit 0
# A stand-in for the store's host: R2 refuses the TLS handshake for an account
# that does not exist. OTHER is served from the same edge, so only the
# forwarder can be what refuses it.
HOST=www.cloudflare.com
OTHER=developers.cloudflare.com
sed "s/^FLOWS_DESKTOP_S3_HOST=.*/FLOWS_DESKTOP_S3_HOST=$HOST/" "$work/env" > "$work/env.net"
mv "$work/env.net" "$work/env"
touch "$work/started"
"${compose[@]}" --profile flows-desktop up -d --quiet-pull --wait --wait-timeout 60 flow-store-desktop
# ask NETWORK HOST [curl args]: the HTTP status seen from that network.
ask() {
  local network="$1" host="$2"; shift 2
  docker run --rm --quiet --network "$network" curlimages/curl:8.11.1 \
    -s -o /dev/null -w '%{http_code}' --max-time 8 "$@" "https://$host/" || true
}
inside="${project}_store-desktop"
status="$(ask "$inside" "$HOST")"
if [ "$status" = 000 ]; then "${compose[@]}" logs flow-store-desktop; fail "the store's host is not reachable"; fi
# OTHER answers at HOST's address when nothing is in between.
via=(--connect-to "$OTHER:443:$HOST:443")
[ "$(ask bridge "$OTHER" "${via[@]}")" != 000 ] || fail "$OTHER does not answer at all: the checks below would prove nothing"
[ "$(ask "$inside" "$OTHER")" = 000 ] || fail "the cell network reaches the internet directly"
[ "$(ask "$inside" "$OTHER" "${via[@]}")" = 000 ] || fail "the forwarder passes another host"
echo "flow store forwarder: ok (the host answered $status)"
