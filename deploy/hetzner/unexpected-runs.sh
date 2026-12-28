#!/usr/bin/env bash
# Checks one Elsa cell pool (stopped during a whole-pool move, or running
# during a read-only normal-deploy report) for unfinished workflow instances
# that are NOT of the expected kind:
#
#   a) non-brain:      unfinished instance whose DefinitionId is not a Brain flow
#                      in the flow store the cells use (e.g. legacy Elsa workflows)
#   b) disabled-brain: unfinished Brain run (root OR child) whose flow is switched
#                      off ("enabled": false) in the flow store the cells use
#
#   unexpected-runs.sh <compose file> <pool>
#
# Public stdout prints ONLY fixed verdict lines (plus sorted unique definition
# IDs from the fixed public allowlist below when a verdict is "some", mapping
# every other ID to "<other>" — never private names, run IDs, counts, or raw
# database/relay error text):
#
#   unexpected runs (non-brain): <pool> none|some|unknown
#   unexpected runs (non-brain) definitions: <pool> <id1,id2>        (only when some)
#   unexpected runs (disabled-brain): <pool> none|some|unknown
#   unexpected runs (disabled-brain) definitions: <pool> <id1,id2>   (only when some)
#
# Exits 0 ONLY when both verdicts are "none"; exits 1 when either is "some" or
# "unknown". Safe against a running pool: pure MVCC SELECT in a read-only
# transaction, no row or advisory locks, bounded timeouts (25s SIGTERM / 5s
# SIGKILL on both DB and relay calls, 15s statement_timeout, 5s lock_timeout),
# local Postgres socket without passwords, and closes FD 9 (deploy.lock).
set -uo pipefail

compose_file="${1:?usage: unexpected-runs.sh <compose file> <pool>}"
pool="${2:?usage: unexpected-runs.sh <compose file> <pool>}"

limit="${UNEXPECTED_RUNS_TIMEOUT:-25s}" kill_after="${UNEXPECTED_RUNS_KILL_AFTER:-5s}"
[[ "$limit" =~ ^[0-9]{1,3}s$ ]] || limit=25s
[[ "$kill_after" =~ ^[0-9]{1,3}s$ ]] || kill_after=5s

if [[ ! "$pool" =~ ^[a-z0-9]+$ ]]; then
  echo "unexpected runs reason: runs query" >&2
  echo "unexpected runs (non-brain): <invalid> unknown"
  echo "unexpected runs (disabled-brain): <invalid> unknown"
  exit 1
fi

emit() {
  if [ -n "${3:-}" ]; then
    echo "unexpected runs reason: $3" >&2
  fi
  echo "unexpected runs (non-brain): ${pool} $1"
  if [ "$1" = "some" ] && [ -n "${4:-}" ]; then
    echo "unexpected runs (non-brain) definitions: ${pool} $4"
  fi
  echo "unexpected runs (disabled-brain): ${pool} $2"
  if [ "$2" = "some" ] && [ -n "${5:-}" ]; then
    echo "unexpected runs (disabled-brain) definitions: ${pool} $5"
  fi
  [ "$1" = "none" ] && [ "$2" = "none" ] && exit 0
  exit 1
}

compose_dir="$(cd "$(dirname "$compose_file")" && pwd)"
env_file="${compose_dir}/.env"
pool_upper="$(tr '[:lower:]' '[:upper:]' <<<"$pool")"

get_env() {
  if [ -f "$env_file" ]; then
    grep -m1 "^${1}=" "$env_file" 2>/dev/null | cut -d= -f2- | tr -d '\r' || true
  fi
}

channel="$(get_env FLOWS_CHANNEL)"
[ -n "$channel" ] || channel="production"
[[ "$channel" =~ ^[a-z0-9-]+$ ]] || emit unknown unknown "flow list unreadable"

relay_url="$(get_env "FLOWS_${pool_upper}_RELAY_URL")"
relay_kid="$(get_env "FLOWS_${pool_upper}_RELAY_KEY_ID")"
relay_key="$(get_env "FLOWS_${pool_upper}_RELAY_KEY")"

ask_db() {
  local dc=(docker compose)
  if [ -n "${COMPOSE_PROJECT_NAME:-}" ]; then dc+=(-p "$COMPOSE_PROJECT_NAME"); fi
  # shellcheck disable=SC2016 # container expands POSTGRES_USER and POSTGRES_DB
  printf '%s\n' "$1" | timeout --kill-after="$kill_after" "$limit" \
    "${dc[@]}" -f "$compose_file" exec -T \
    -e PGOPTIONS='-c default_transaction_read_only=on -c statement_timeout=15000 -c lock_timeout=5000' \
    "elsa-${pool}-db" sh -c 'exec psql -X -q -v ON_ERROR_STOP=1 -t -A -U "$POSTGRES_USER" -d "$POSTGRES_DB"' \
    2>/dev/null 9>&-
}

# 1. Read the flow store index the cells use:
#    - Host-reachable signed relay (https://... or http://127.0.0.1:...) when configured
#    - Otherwise the cell's kept verified index in "Elsa"."KeyValuePairs" (PK column "Id" since Elsa 3.3)
index_raw=""
if [[ "$relay_url" =~ ^https://[a-z0-9.-]+(:[0-9]+)?/v1/lite/flow-store$ ]] \
   || [[ "$relay_url" =~ ^http://127\.0\.0\.1:[0-9]+/v1/lite/flow-store$ ]]; then
  [ -n "$relay_kid" ] && [ -n "$relay_key" ] || emit unknown unknown "relay"
  index_raw="$(printf '%s:%s' "$relay_kid" "$relay_key" | RELAY_URL="$relay_url" CHANNEL="$channel" \
    timeout --kill-after="$kill_after" "$limit" python3 -c '
import base64, hashlib, hmac, os, re, sys, time, urllib.request
m = re.match(r"^([a-z0-9-]{1,32}):([A-Za-z0-9_-]{43})$", sys.stdin.read().strip())
if not m:
    sys.exit(1)
kid, raw = m.group(1), base64.urlsafe_b64decode(m.group(2) + "=")
base = os.environ["RELAY_URL"].rstrip("/")
channel = os.environ["CHANNEL"]
path = f"/v1/lite/flow-store/{channel}/index.json"
url = base.removesuffix("/v1/lite/flow-store") + path
ts = str(int(time.time() * 1000))
msg = f"tamma-flow-relay:v1\nGET\n{path}\n{ts}\n{kid}\n".encode()
sig = hmac.new(raw, msg, hashlib.sha256).hexdigest()
class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *a): return None
req = urllib.request.Request(url, headers={
    "x-tamma-flow-relay-kid": kid,
    "x-tamma-flow-relay-ts": ts,
    "x-tamma-flow-relay-sig": sig,
    "user-agent": "tamma-brain-deploy",
})
with urllib.request.build_opener(NoRedirect).open(req, timeout=10) as r:
    data = r.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        sys.exit(1)
    sys.stdout.write(data.decode("utf-8"))
' 2>/dev/null 9>&-)" || emit unknown unknown "relay"
else
  kv_sql="SELECT \"SerializedValue\" FROM \"Elsa\".\"KeyValuePairs\" WHERE \"Id\" IN ('tamma:brain-flows:${channel}:index', 'tamma:brain-flows:test-store:${channel}:index') ORDER BY CASE WHEN \"Id\" = 'tamma:brain-flows:${channel}:index' THEN 0 ELSE 1 END LIMIT 1;"
  index_raw="$(ask_db "$kv_sql")" || emit unknown unknown "database"
fi
[ -n "$index_raw" ] || emit unknown unknown "flow list missing"

# 2. Query ALL unfinished workflow instances (roots AND children, so a switched-off
#    child under an unfinished enabled parent is caught as disabled-brain).
runs_sql='SELECT '\''D|'\'' || COALESCE("DefinitionId", '\'''\'')
FROM (
  SELECT DISTINCT "DefinitionId"
  FROM "Elsa"."WorkflowInstances"
  WHERE "Status" IS DISTINCT FROM '\''Finished'\''
) AS u
UNION ALL
SELECT '\''END|OK'\'';'
runs_raw="$(ask_db "$runs_sql")" || emit unknown unknown "runs query"

# 3. Validate index + classify unfinished DefinitionIds strictly in Python. The index and
#    the runs go in on stdin with a NUL between them so size is not capped by command-line
#    or environment limits.
classify="$(cat <<'PY'
import base64, json, os, sys

# Fixed allowlist of definition IDs that are already public:
# - Built-in Elsa workflow DefinitionIds in Tam-ma/tamma (apps/tamma-elsa/src/)
# - Coded Brain flow IDs in Tam-ma/tamma (BrainCellBridgeService.cs RootWorkflows + ChildWorkflows)
# - Public Brain catalog / contract-test flow IDs in Tam-ma/tamma-brain (tests/cell-contract/flows*)
# Every definition ID not in this set is printed as "<other>" so private flow
# names can never leak into public deploy or pool-move logs.
# BEGIN PUBLIC_DEFINITION_IDS
PUBLIC_DEFINITION_IDS = frozenset({
    # Built-in Elsa workflows (Tam-ma/tamma)
    "acceptance-criteria-authoring",
    "add-logging",
    "adl-orchestrator",
    "adr-authoring",
    "ambiguity-scoring",
    "assessment",
    "backlog-prioritization",
    "blocker-diagnosis",
    "branch-cleanup",
    "branch-creation",
    "branch-sync",
    "ci-health",
    "ci-with-debug-retry",
    "clarifying-questions",
    "clean-up-failed-tenant",
    "code-review",
    "code-review-panel",
    "context-gathering",
    "create-issues",
    "create-tenant",
    "db",
    "debug-by-environment",
    "debug-diagnosis",
    "debug-without-data",
    "debugging",
    "delete-tenant",
    "dependency-updates",
    "deployment-pipeline",
    "design-proposal",
    "design-proposal-delivery",
    "diff-review",
    "docs-task",
    "document-lifecycle",
    "document-review",
    "emergency-rollback",
    "exploratory-charter",
    "final-acceptance",
    "hosting",
    "hourly-analytics-rollup",
    "incident-diagnosis",
    "incident-postmortem",
    "incident-response",
    "incident-response-plan",
    "issue-decomposition",
    "issue-triage",
    "llm-call",
    "mentorship",
    "merge",
    "merge-approval",
    "plan-generation",
    "plan-review",
    "pr-review-feedback",
    "prod-logging-setup",
    "project-setup",
    "pull-request",
    "release",
    "research",
    "review-panel",
    "review-single-reviewer",
    "rotate-secret",
    "security-scan",
    "server-access",
    "single-issue-cycle",
    "split-parent-acceptance",
    "standup-synthesis",
    "status-answer",
    "task-creation",
    "task-review",
    "tdd-cycle",
    "tdd-with-debug-retry",
    "tech-debt-item-triage",
    "tech-debt-triage",
    "test-case-creation",
    "test-plan-authoring",
    "testing-pipeline",
    "threat-model",
    "triage-ambiguity",
    "triage-context-gathering",
    "triage-item-cycle",
    "triage-po-decision",
    "triage-split",
    "update-issue-status",
    "user-data-access",
    # Coded Brain flows (Tam-ma/tamma BrainCellBridgeService.cs)
    "desktop-coding",
    "desktop-debug",
    "desktop-issue-cycle",
    "desktop-requirements",
    "desktop-subtask",
    "desktop-triage",
    "git-commit-push",
    "repo-hygiene",
    # Public catalog & contract-test Brain flows (Tam-ma/tamma-brain tests/cell-contract/flows*)
    "accept-findings",
    "answer-reviews",
    "commit-notes",
    "commit-plain",
    "contract-part",
    "drop-preview",
    "engine28-notes",
    "file-issues",
    "fix-and-check",
    "hold-notes",
    "hosted-notes",
    "hosted-summary",
    "local-notes",
    "look-first",
    "merge-when-green",
    "plan",
    "publish-release",
    "read-notes",
    "release-part",
    "requirement-question",
    "review-changes",
    "sample-repositories",
    "sample-repository",
    "ship-release",
    "short-hold",
    "sort-out",
    "spec",
    "spike",
    "split-work",
    "tidy-branches",
    "tool-availability",
    "tree-mid",
    "tree-root",
})
# END PUBLIC_DEFINITION_IDS

def fmt_defs(items):
    cleaned = sorted({d if d in PUBLIC_DEFINITION_IDS else "<other>" for d in items})
    if len(cleaned) > 20:
        cleaned = cleaned[:20] + ["<more>"]
    return ",".join(cleaned)

index_raw, _, runs_raw = sys.stdin.buffer.read().decode("utf-8", "replace").partition("\0")
try:
    env = json.loads(index_raw)
    if not isinstance(env, dict) or env.get("schema") != "tamma.signed-flow-index.v1":
        raise ValueError("bad envelope")
    b64 = env.get("payload")
    if not isinstance(b64, str) or not b64:
        raise ValueError("bad payload")
    pad = "=" * (-len(b64) % 4)
    doc = json.loads(base64.urlsafe_b64decode(b64 + pad).decode("utf-8"))
    if not isinstance(doc, dict) or doc.get("schema") != "tamma.flow-index.v1":
        raise ValueError("bad payload schema")
    if doc.get("target") != "brain" or doc.get("channel") != os.environ["CHANNEL"]:
        raise ValueError("wrong store/channel")
    flows = doc.get("flows")
    if not isinstance(flows, dict) or len(flows) == 0:
        raise ValueError("empty flows")
    brain_flows = set()
    disabled_flows = set()
    for fid, meta in flows.items():
        if not isinstance(fid, str) or not fid or not isinstance(meta, dict):
            raise ValueError("bad flow entry")
        enabled = meta.get("enabled", True)
        if not isinstance(enabled, bool):
            raise ValueError("non-bool enabled")
        brain_flows.add(fid)
        if not enabled:
            disabled_flows.add(fid)
    # A pool move asks for the number of the list that was read here.
    if os.environ.get("FLOW_SEQ_OUT") and type(doc.get("seq")) is int:
        with open(os.environ["FLOW_SEQ_OUT"], "w", encoding="ascii") as fh:
            fh.write(str(doc["seq"]))
except Exception:
    print("unknown|unknown|flow list unreadable||")
    sys.exit(0)

lines = [ln.rstrip("\r") for ln in runs_raw.splitlines() if ln.strip() != ""]
if not lines:
    print("unknown|unknown|runs query||")
    sys.exit(0)

seen_end = 0
defs = []
unreadable = False
for ln in lines:
    if ln == "END|OK":
        seen_end += 1
    elif ln.startswith("D|"):
        d = ln[2:]
        if not d:
            unreadable = True
        else:
            defs.append(d)
    else:
        print("unknown|unknown|runs query||")
        sys.exit(0)

if seen_end != 1:
    print("unknown|unknown|runs query||")
    sys.exit(0)

non_brain_defs = [d for d in defs if d not in brain_flows]
disabled_defs = [d for d in defs if d in disabled_flows]
nb = "some" if non_brain_defs else ("unknown" if unreadable else "none")
db = "some" if disabled_defs else ("unknown" if unreadable else "none")
reason = "runs query" if (nb == "unknown" or db == "unknown") else ""
print(f"{nb}|{db}|{reason}|{fmt_defs(non_brain_defs)}|{fmt_defs(disabled_defs)}")
PY
)"
verdicts="$(printf '%s\0%s' "$index_raw" "$runs_raw" | CHANNEL="$channel" python3 -c "$classify" 2>/dev/null 9>&-)" \
  || emit unknown unknown "runs query"

IFS='|' read -r nb_v db_v reason_v nb_defs db_defs <<<"$verdicts"
if [[ ! "$nb_v" =~ ^(none|some|unknown)$ ]] || [[ ! "$db_v" =~ ^(none|some|unknown)$ ]]; then
  nb_v=unknown; db_v=unknown; reason_v="runs query"; nb_defs=""; db_defs=""
fi
emit "$nb_v" "$db_v" "$reason_v" "$nb_defs" "$db_defs"
