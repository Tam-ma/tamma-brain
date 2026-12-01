#!/bin/bash
# Docker Compose host only (run by install.sh; not bundled into K3s
# cloud-init, which has no Docker). Sets the Docker daemon's default log
# options to json-file, 10 MB x 3 files, for containers started outside
# Compose. The Compose services set the same options themselves.
#
# Docker reads daemon.json only when it starts, so this applies at its next
# restart (for example a reboot or package upgrade). It deliberately does not
# restart Docker, because that would restart every container. Idempotent:
# rewrites the file only when its content would change, and keeps any other
# keys in it. It does override an existing "max-size" / "max-file" (the
# 30-day rule relies on these bounds) and leaves a non-json-file log-driver
# alone.
#
# A daemon.json that Docker rejects would stop Docker at its next start, so the
# new file is checked first: it is not written if the docker unit already
# passes --log-driver/--log-opt (Docker refuses a setting given both as a flag
# and in daemon.json), or if `dockerd --validate` rejects it.
set -euo pipefail
CONF=/etc/docker/daemon.json
command -v python3 >/dev/null 2>&1 || { echo "python3 missing; $CONF not updated" >&2; exit 1; }
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
python3 - "$CONF" "$tmp" <<'PY'
import json, os, sys
src, out = sys.argv[1], sys.argv[2]
cfg = {}
if os.path.exists(src):
    with open(src) as f:
        text = f.read().strip()
    cfg = json.loads(text) if text else {}
driver = cfg.get("log-driver", "json-file")
if driver != "json-file":
    # tamma-log-retention cleans only json-file logs.
    sys.exit(f"docker log-driver is {driver}; {src} left unchanged")
cfg["log-driver"] = driver
opts = dict(cfg.get("log-opts") or {})
opts.update({"max-size": "10m", "max-file": "3"})
cfg["log-opts"] = opts
with open(out, "w") as f:
    json.dump(cfg, f, indent=2, sort_keys=True)
    f.write("\n")
PY
if [ -f "$CONF" ] && cmp -s -- "$tmp" "$CONF"; then
  exit 0
fi
if systemctl cat docker.service 2>/dev/null | grep -Eq -- '--log-(driver|opt)'; then
  echo "docker.service sets --log-driver/--log-opt; $CONF left unchanged" >&2
  exit 1
fi
if dockerd --help 2>&1 | grep -q -- '--validate'; then
  if ! out=$(dockerd --validate --config-file "$tmp" 2>&1); then
    echo "dockerd rejected the new daemon.json; $CONF left unchanged: $out" >&2
    exit 1
  fi
fi
install -D -m 0644 -- "$tmp" "$CONF"
echo "installed $CONF (applies at Docker's next restart)"
