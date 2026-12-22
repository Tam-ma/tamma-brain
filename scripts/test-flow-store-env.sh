#!/usr/bin/env bash
# Checks how a deploy gives the Elsa cells their images and the flow-store
# relay (deploy/hetzner/flow-store-env.sh and the compose file), and the
# deploy's signed relay probe (deploy/hetzner/flow-relay-probe.py), with
# made-up values. --network also starts the Desktop forwarder and checks that
# a container on the pool's internal store network reaches the relay's host
# through it, and no other.
set -euo pipefail
cd "$(dirname "$0")/.."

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

# Made-up relay key: bytes 0..31, the shared test vector's.
KID=r-test
KEY=AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8 # made-up test vector; gitleaks:allow
URL=https://brain.tamma.dev/v1/lite/flow-store
old=sha-65fa001 new=sha-0123abc
image=ghcr.io/tam-ma/tamma-elsa
built_in="TAMMA_ELSA_DESKTOP_IMAGE=$image:$old
TAMMA_ELSA_SAAS_IMAGE=$image:$old"
saas_relay="TAMMA_ELSA_DESKTOP_IMAGE=$image:$old
TAMMA_ELSA_SAAS_IMAGE=$image:$new
FLOWS_SAAS_RELAY_HOST=brain.tamma.dev
FLOWS_SAAS_RELAY_URL=$URL
FLOWS_SAAS_RELAY_KEY_ID=$KID
FLOWS_SAAS_RELAY_KEY=$KEY
FLOWS_SAAS_REFRESH_MINUTES=1"
creds=(FLOW_RELAY_KEY_ID="$KID" FLOW_RELAY_KEY="$KEY")

mapping; expect "$built_in" "nothing set"
mapping "${creds[@]}"; expect "$built_in" "the key alone changes no pool"
mapping ELSA_TAG_SAAS="$new" "${creds[@]}"; expect "$saas_relay" "one pool on a newer image"
# refused NAME: the mapping failed, wrote nothing and named NAME, not a value.
refused() {
  [ ! -s "$work/out" ] || fail "wrote settings without a good $1"
  grep -q "^::error.*$1" "$work/err" || fail "the error does not name $1"
  if grep -q "$KEY\|testvalue" "$work/err"; then fail "the error shows a value"; fi
}
for drop in 0 1; do
  some=("${creds[@]}"); name="${some[$drop]%%=*}"; unset "some[$drop]"
  mapping "${some[@]}"; expect "$built_in" "the built-in image does not need $name"
  if mapping ELSA_TAG_SAAS="$new" "${some[@]}"; then fail "a newer image without $name"; fi
  refused "$name"
done
# Values that cannot be right, and tags that move.
for bad in FLOW_RELAY_KEY_ID='R-Test' FLOW_RELAY_KEY=testvalue FLOW_RELAY_KEY=$'testvalue\nCELL_KEY_SAAS=x' \
           FLOW_RELAY_URL=http://brain.tamma.dev/v1/lite/flow-store FLOW_RELAY_URL="$URL?x=1"; do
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
check() { python3 -I - "$work/config.json" "$KEY" "$@" <<'PY'
import json, sys
config = json.load(open(sys.argv[1]))
key = sys.argv[2]
want = dict(p.split("=") for p in sys.argv[3:])
services, networks = config["services"], config["networks"]
for pool, source in want.items():
    for n in (1, 2):
        cell = services[f"{pool}-cell-{n}"]
        env = cell["environment"]
        assert "TAMMA_BRAIN_FLOWS_SOURCE" not in env
        assert not [k for k in env if k.startswith("TAMMA_BRAIN_FLOWS_S3_")], (pool, n, "S3 settings")
        assert cell["image"] == f"ghcr.io/tam-ma/tamma-elsa:{source}", (pool, n, cell["image"])
        on = source != "sha-65fa001"
        assert env["TAMMA_BRAIN_FLOWS_CHANNEL"] == "production"
        assert env["TAMMA_BRAIN_FLOWS_REFRESH_MINUTES"] == ("1" if on else "5"), (pool, n, "refresh")
        relay = [env[f"TAMMA_BRAIN_FLOWS_RELAY_{k}"] for k in ("URL", "KEY_ID", "KEY")]
        assert relay == (["https://brain.tamma.dev/v1/lite/flow-store", "r-test", key] if on else ["", "", ""]), (pool, n)
        # A cell has no way out of its own.
        assert all(networks[name].get("internal") for name in cell["networks"]), (pool, n, "network")
    proxy = services[f"flow-store-{pool}"]
    assert set(proxy["networks"]) == {f"store-{pool}", f"flows-{pool}"}, pool
    on_network = {name for name, s in services.items() if f"store-{pool}" in (s.get("networks") or {})}
    assert on_network == {f"{pool}-cell-1", f"{pool}-cell-2", f"flow-store-{pool}"}, on_network
    assert not proxy.get("ports"), pool
    if on:
        assert proxy["networks"][f"store-{pool}"]["aliases"] == ["brain.tamma.dev"], pool
        assert proxy["environment"] == {"STORE_HOST": "brain.tamma.dev"}, pool
# The key reaches the cells of that pool and nothing else.
holders = {name for name, s in services.items() if key in json.dumps(s)}
assert holders == {f"{p}-cell-{n}" for p, s in want.items() if s != "sha-65fa001" for n in (1, 2)}, holders
PY
}
# Compose restarts a service when its hash changes.
hashes() { "${compose[@]}" --profile "*" config --hash '*' | grep "^$1-cell-" | sort; }
mapping; render; check desktop="$old" saas="$old"
before="$(hashes desktop)"; [ "$(wc -l <<<"$before")" -eq 2 ] || fail "no hashes"
mapping ELSA_TAG_SAAS="$new" "${creds[@]}"; render; check desktop="$old" saas="$new"
[ "$(hashes desktop)" = "$before" ] || fail "moving SaaS restarts the Desktop cells"
mapping ELSA_TAG_DESKTOP="$new" ELSA_TAG_SAAS="$new" "${creds[@]}"; render; check desktop="$new" saas="$new"
echo "flow store mapping: ok"

# The deploy's probe: the shared signature vector, then a stand-in relay that
# checks signatures as the Worker does.
probe=deploy/hetzner/flow-relay-probe.py
sig="$(printf '%s:%s' "$KID" "$KEY" | python3 -I "$probe" --sign /v1/lite/flow-store/production/index.json 1800000000000)"
[ "$sig" = bc6de0133c46585a88b0ecdbb2075bf75669d864c09a787344005ed8afc7d9a8 ] || fail "the probe signs differently: $sig"
cat > "$work/relay.py" <<'PY'
import base64, hashlib, hmac, http.server, json, os, sys, time
work, key = sys.argv[1], base64.urlsafe_b64decode(sys.argv[2] + "=")
class Relay(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_GET(self):
        mode = open(f"{work}/mode").read().strip()
        kid, ts, sig = (self.headers.get(f"x-tamma-flow-relay-{h}", "") for h in ("kid", "ts", "sig"))
        msg = "".join(f"{p}\n" for p in ("tamma-flow-relay:v1", "GET", self.path, ts, kid)).encode()
        ok = kid == "r-test" and ts.isdigit() and abs(int(ts) - time.time() * 1000) < 120000 \
            and hmac.compare_digest(hmac.new(key, msg, hashlib.sha256).hexdigest(), sig)
        code, body = 200, json.dumps({"schema": "tamma.signed-flow-index.v1", "payload": "x", "signatures": []})
        if not ok or mode == "refuse": code, body = 401, '{"code":"UNAUTHORIZED"}'
        elif self.path != "/v1/lite/flow-store/production/index.json" or mode == "empty": code, body = 404, "{}"
        elif mode == "busy": code, body = 503, "{}"
        elif mode == "junk": body = "<html>"
        elif mode == "moved": code = 302
        self.send_response(code)
        if code == 302: self.send_header("location", "https://example.invalid/")
        self.end_headers(); self.wfile.write(body.encode())
s = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Relay)
open(f"{work}/port.new", "w").write(str(s.server_port)); os.rename(f"{work}/port.new", f"{work}/port")
s.serve_forever()
PY
echo ok > "$work/mode"
python3 -I "$work/relay.py" "$work" "$KEY" & stub=$!
for _ in $(seq 50); do [ -e "$work/port" ] && break; sleep 0.1; done
relay_probe() {
  printf '%s' "${1:-$KID:$KEY}" | python3 -I "$probe" "http://127.0.0.1:$(cat "$work/port")/v1/lite/flow-store" production \
    > "$work/out" 2> "$work/err"
}
relay_probe || fail "a good key: $(cat "$work/err")"
grep -q "read with key $KID" "$work/out" || fail "a good key: $(cat "$work/out")"
# no MODE WHAT [KEY]: refused, with WHAT in the warning and no key shown.
no() {
  echo "$1" > "$work/mode"
  if relay_probe "${3:-}"; then fail "passed: $1"; fi
  grep -q "$2" "$work/err" || fail "$1: $(cat "$work/err")"
  if grep -q "$KEY" "$work/out" "$work/err"; then fail "$1: the key was shown"; fi
}
no ok "HTTP 401" "$KID:$(printf 'A%.0s' $(seq 43))"
no ok "HTTP 401" "r-other:$KEY"
no refuse "HTTP 401"
no empty "HTTP 404"
no busy "HTTP 503"
no junk "not a signed flow index\|ValueError\|JSONDecodeError"
no moved "HTTP 302"
no ok "not <kid>" "not-a-key"
kill "$stub"; wait "$stub" 2>/dev/null || true; stub=
no ok "URLError\|ConnectionRefusedError\|OSError"
echo "flow relay probe: ok"

[ "${1:-}" = --network ] || exit 0
# A stand-in for the relay's host, on the same edge as OTHER, so only the
# forwarder can be what refuses OTHER.
HOST=www.cloudflare.com
OTHER=developers.cloudflare.com
sed "s/^FLOWS_DESKTOP_RELAY_HOST=.*/FLOWS_DESKTOP_RELAY_HOST=$HOST/" "$work/env" > "$work/env.net"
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
