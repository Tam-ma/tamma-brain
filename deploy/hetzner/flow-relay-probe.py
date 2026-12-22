"""Reads the brain flow store's index through the relay, signed as a cell signs.

    python3 -I flow-relay-probe.py URL CHANNEL [WAIT_SECONDS] < kid:key

URL is the relay's base (https://<host>/v1/lite/flow-store). Exits 0 once the
relay returns the channel's signed index, 1 if it has not within WAIT_SECONDS
(default 0: one try). The key is read on stdin and never printed; the output
names only statuses.

    python3 -I flow-relay-probe.py --sign PATH TS < kid:key

prints the signature for PATH at TS, for the shared test vector.
"""

import base64
import hashlib
import hmac
import json
import re
import sys
import time
import urllib.error
import urllib.request

DOMAIN = "tamma-flow-relay:v1"
KEY_RE = re.compile(r"^([a-z0-9-]{1,32}):([A-Za-z0-9_-]{43})$")


def read_key():
    m = KEY_RE.match(sys.stdin.read().strip())
    if not m:
        sys.exit("::error::the relay key on stdin is not <kid>:<32 bytes base64url>")
    raw = base64.urlsafe_b64decode(m.group(2) + "=")
    return m.group(1), raw


def sign(kid, raw, path, ts):
    msg = "".join(f"{p}\n" for p in (DOMAIN, "GET", path, str(ts), kid))
    return hmac.new(raw, msg.encode(), hashlib.sha256).hexdigest()


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args):
        return None


def once(url, path, kid, raw):
    ts = int(time.time() * 1000)
    req = urllib.request.Request(url, headers={
        "x-tamma-flow-relay-kid": kid,
        "x-tamma-flow-relay-ts": str(ts),
        "x-tamma-flow-relay-sig": sign(kid, raw, path, ts),
        "user-agent": "tamma-brain-deploy",
    })
    opener = urllib.request.build_opener(NoRedirect)
    try:
        with opener.open(req, timeout=10) as r:
            body = r.read(1024 * 1024 + 1)
            if len(body) > 1024 * 1024:
                return "an index over 1 MiB"
            doc = json.loads(body)
            if doc.get("schema") != "tamma.signed-flow-index.v1":
                return "200, but not a signed flow index"
            return None
    except urllib.error.HTTPError as e:
        return f"HTTP {e.code}"
    except (urllib.error.URLError, OSError, ValueError) as e:
        return type(e).__name__


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--sign":
        kid, raw = read_key()
        print(sign(kid, raw, sys.argv[2], int(sys.argv[3])))
        return
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    base, channel = sys.argv[1].rstrip("/"), sys.argv[2]
    wait = int(sys.argv[3]) if len(sys.argv) == 4 else 0
    if not re.fullmatch(r"https://[a-z0-9.-]+(:[0-9]+)?/v1/lite/flow-store", base) and not re.fullmatch(
        r"http://127\.0\.0\.1:[0-9]+/v1/lite/flow-store", base
    ):
        sys.exit("::error::the relay URL is not https://<host>/v1/lite/flow-store")
    if not re.fullmatch(r"[a-z0-9-]+", channel):
        sys.exit("::error::bad channel")
    kid, raw = read_key()
    path = f"/v1/lite/flow-store/{channel}/index.json"
    url = base.removesuffix("/v1/lite/flow-store") + path
    deadline = time.monotonic() + wait
    while True:
        why = once(url, path, kid, raw)
        if why is None:
            print(f"relay: {channel}/index.json read with key {kid}")
            return
        if time.monotonic() >= deadline:
            print(f"::warning::relay: {channel}/index.json with key {kid}: {why}", file=sys.stderr)
            sys.exit(1)
        time.sleep(10)


if __name__ == "__main__":
    main()
