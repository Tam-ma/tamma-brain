#!/usr/bin/env python3
"""
Generated flow-store and bulk-run fixtures for the pool-move rehearsal.

1. build-store: builds a signed flow store at run time from the existing
   contract flows/prompts plus generated made-up flows (most switched off)
   and prompts, asserting >= 125 flows, >= 406 prompts, and envelope >= 250 KiB.
2. seed-runs: clones real driver-created finished and open root runs in bulk
   SQL on both pools (desktop + saas) before the first move, replacing all
   instance/correlation/bookmark/activity/log IDs consistently across every
   column and serialized payload (handling DataCompressionAlgorithm), checks
   cell readiness (ready == true), stuck runs = none, unexpected runs = none,
   and saves a full-table pre-move snapshot.
3. verify-after-move: runs once per pool after the pool's moves and restores
   (saas after section 3f, desktop after section 4e); checks cell readiness
   (ready == true), stuck runs = none, unexpected runs = none, compares every
   row of every cloned run across all four Elsa tables against the pre-move
   snapshot, pages through /v1/workflows/open to verify the exact set of
   cloned plus original open run IDs (refusing incomplete answers), cancels 5
   sampled cloned open runs end to end through /v1/workflows/open/cancel, and
   verifies directive-to-bookmark integrity for every remaining open clone.
   (SQL-cloned runs do not have gateway-sealed run tokens or Redis heads, which
   only /v1/workflows/start creates, so /next-step, /respond, /continue, and
   /events cannot be called for them without forging gateway state; /open and
   /open/cancel authenticate by seat + run_id and exercise the full gateway ->
   cell -> Postgres lock/claim-fence/state/bookmark path.)
4. self-test: local unit tests (no Docker required) for store generation,
   SQL cloning text, short Elsa IDs, open-runs pagination/exact-set/incomplete
   checks, health ready checks, and uncompressed/compressed directive-bookmark
   validation.
"""

from __future__ import annotations

import base64
import gzip
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any, Callable

# Floors asserted so rehearsal scale can never shrink unnoticed.
MIN_FLOWS = 125
MIN_PROMPTS = 406
MIN_ENVELOPE_BYTES = 256_000  # >= 250 KiB (and > 250 KB)

SYNTH_FLOW_COUNT = 100
SYNTH_PROMPT_ROLES = 16
SYNTH_ACTIONS_PER_ROLE = 25  # 16 * (1 _system + 25 actions) = 416 synthetic prompts

MIN_FINISHED_CLONES = 2_000
MIN_OPEN_CLONES = 200
DEFAULT_FINISHED_CLONES = 2_000
# Seed 205 open clones so after cancelling 5 sampled runs in post-move
# verification, >= 200 open clones still remain for subsequent timing moves.
DEFAULT_OPEN_CLONES = 205
SAMPLE_OPEN_COUNT = 5

REQUIRED_ENABLED_FLOWS = (
    "desktop-issue-cycle",
    "desktop-subtask",
    "desktop-coding",
    "hold-notes",
    "hosted-notes",
    "read-notes",
    "split-work",
    "contract-part",
    "tree-root",
    "tree-mid",
)

ELSA_TABLES = (
    "WorkflowInstances",
    "Bookmarks",
    "ActivityExecutionRecords",
    "WorkflowExecutionLogRecords",
)

TIMESTAMP_COLUMNS = frozenset(
    {"CreatedAt", "UpdatedAt", "FinishedAt", "StartedAt", "CompletedAt", "Timestamp"}
)

SYNTH_PROMPT_VARIABLES = (
    "role, conventions, plan, summary, findings, "
    "verification, branch_name, issue_ref, target_path, review_notes"
)


def md5_hex(text: str) -> str:
    return hashlib.md5(text.encode("utf-8")).hexdigest()


def clone_wi_id(pool: str, kind: str, idx: int) -> str:
    return md5_hex(f"clone:wi:{pool}:{kind}:{idx}")[:16]


def clone_corr_id(pool: str, kind: str, idx: int) -> str:
    h = md5_hex(f"clone:run:{pool}:{kind}:{idx}")
    return f"{h[0:8]}-{h[8:12]}-4{h[13:16]}-8{h[17:20]}-{h[20:32]}"


def clone_bm_id(pool: str, kind: str, idx: int, pos: int) -> str:
    return md5_hex(f"clone:bm:{pool}:{kind}:{idx}:{pos}")[:16]


def clone_act_id(pool: str, kind: str, idx: int, pos: int) -> str:
    return md5_hex(f"clone:act:{pool}:{kind}:{idx}:{pos}")[:16]


def sql_quote(val: str) -> str:
    return "'" + val.replace("'", "''") + "'"


def sql_ident(name: str) -> str:
    return '"' + name.replace('"', '""') + '"'


def decode_b64u(text: str) -> bytes:
    pad = "=" * (-len(text) % 4)
    return base64.urlsafe_b64decode(text + pad)


# ---------------------------------------------------------------------------
# 1. Generated flow-store builder and verifier.
# ---------------------------------------------------------------------------


def stage_synthetic_store_inputs(
    base_flows_dir: Path,
    base_prompts_dir: Path,
    stage_dir: Path,
) -> tuple[Path, Path, list[str]]:
    """Copy contract flows/prompts and add generated made-up flows & prompts."""
    flows_dir = stage_dir / "flows"
    prompts_dir = stage_dir / "prompts"
    flows_dir.mkdir(parents=True, exist_ok=True)
    prompts_dir.mkdir(parents=True, exist_ok=True)

    for entry in sorted(base_flows_dir.iterdir()):
        if entry.is_dir():
            shutil.copytree(entry, flows_dir / entry.name)

    read_notes_src = base_flows_dir.parent / "flows-next" / "read-notes"
    if read_notes_src.is_dir() and not (flows_dir / "read-notes").exists():
        shutil.copytree(read_notes_src, flows_dir / "read-notes")

    # Engine-28 rehearsal flow (requires engine >= 28) for rollback & retention checks.
    hold_tpl = json.loads((base_flows_dir / "hold-notes" / "1.0.0.json").read_text(encoding="utf-8"))
    e28_flow = json.loads(json.dumps(hold_tpl))
    e28_flow["definitionId"] = "engine28-notes"
    e28_flow["name"] = "Rehearsal engine28-notes"
    e28_flow["requires"] = {"engine": ">=28"}
    (flows_dir / "engine28-notes").mkdir(parents=True, exist_ok=True)
    (flows_dir / "engine28-notes" / "1.0.0.json").write_text(
        json.dumps(e28_flow, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )

    # 3-level rehearsal flow (tree-root -> tree-mid -> contract-part) for deep-tree cancel checks.
    # tree-root uses a plain sub_flow stage (not for_each) so tree-mid may use for_each + sub_flow
    # (BrainFlowSubflows forbids nesting for_each+sub_flow inside for_each+sub_flow).
    split_tpl = json.loads((base_flows_dir / "split-work" / "1.0.0.json").read_text(encoding="utf-8"))
    part_tpl = json.loads((base_flows_dir / "contract-part" / "1.0.0.json").read_text(encoding="utf-8"))
    for fid, child_fid in (("tree-mid", "contract-part"), ("tree-root", "tree-mid")):
        flow = json.loads(json.dumps(split_tpl))
        flow["definitionId"] = fid
        flow["name"] = f"Rehearsal {fid}"
        flow["requires"]["flows"] = {child_fid: "1.0.0"}
        if fid == "tree-mid":
            flow["customProperties"]["tamma:subflow"] = json.loads(
                json.dumps(part_tpl["customProperties"]["tamma:subflow"])
            )
        for stg in flow["customProperties"]["tamma:catalogSpec"]["stages"]:
            if isinstance(stg.get("sub_flow"), dict):
                stg["sub_flow"]["workflow_id"] = child_fid
                if fid == "tree-root":
                    stg.pop("for_each", None)
                    stg["sub_flow"]["inputs"] = {}
        out_dir = flows_dir / fid
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "1.0.0.json").write_text(
            json.dumps(flow, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    template_path = base_flows_dir / "hold-notes" / "1.0.0.json"
    template_flow = json.loads(template_path.read_text(encoding="utf-8"))

    disabled_flows = ["research", "engine28-notes"]
    for i in range(1, SYNTH_FLOW_COUNT + 1):
        fid = f"synth-flow-{i:03d}"
        flow = json.loads(json.dumps(template_flow))
        flow["definitionId"] = fid
        flow["name"] = f"Synthetic rehearsal flow {i:03d}"
        out_dir = flows_dir / fid
        out_dir.mkdir(parents=True, exist_ok=True)
        (out_dir / "1.0.0.json").write_text(
            json.dumps(flow, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
        disabled_flows.append(fid)

    for entry in sorted(base_prompts_dir.iterdir()):
        if entry.is_dir():
            shutil.copytree(entry, prompts_dir / entry.name)

    for r in range(1, SYNTH_PROMPT_ROLES + 1):
        role = f"synth_rehearsal_role_{r:02d}"
        rdir = prompts_dir / role
        rdir.mkdir(parents=True, exist_ok=True)
        (rdir / "_system.md").write_text(
            f"---\nversion: 1\nvariables: {SYNTH_PROMPT_VARIABLES}\n---\n\n"
            f"Synthetic rehearsal system prompt for {role} ({{{{role}}}}).\n",
            encoding="utf-8",
        )
        for a in range(1, SYNTH_ACTIONS_PER_ROLE + 1):
            action = f"synth_rehearsal_action_{a:02d}"
            (rdir / f"{action}.md").write_text(
                f"---\nversion: 1\nvariables: {SYNTH_PROMPT_VARIABLES}\n---\n\n"
                f"Synthetic rehearsal prompt for {role}/{action} with {{{{conventions}}}}.\n",
                encoding="utf-8",
            )

    return flows_dir, prompts_dir, disabled_flows


def verify_built_store(store_dir: Path, channel: str) -> dict[str, int]:
    """Assert flow store size, flow/prompt counts, disabled ratio, and files."""
    index_path = store_dir / channel / "index.json"
    if not index_path.is_file():
        raise RuntimeError(f"built flow store index missing: {index_path}")
    raw_bytes = index_path.read_bytes()
    envelope_bytes = len(raw_bytes)
    if envelope_bytes < MIN_ENVELOPE_BYTES:
        raise RuntimeError(
            f"flow store envelope too small: {envelope_bytes} bytes < {MIN_ENVELOPE_BYTES}"
        )

    envelope = json.loads(raw_bytes.decode("utf-8"))
    if envelope.get("schema") != "tamma.signed-flow-index.v1":
        raise RuntimeError("unexpected envelope schema")
    payload = json.loads(decode_b64u(envelope["payload"]).decode("utf-8"))
    if payload.get("schema") != "tamma.flow-index.v1":
        raise RuntimeError("unexpected index schema")
    if payload.get("target") != "brain" or payload.get("channel") != channel:
        raise RuntimeError("unexpected index target or channel")
    if payload.get("seq") != 1:
        raise RuntimeError("unexpected index seq")

    flows = payload.get("flows")
    if not isinstance(flows, dict):
        raise RuntimeError("index missing flows map")
    flow_count = len(flows)
    if flow_count < MIN_FLOWS:
        raise RuntimeError(f"flow count too small: {flow_count} < {MIN_FLOWS}")

    disabled_count = sum(1 for meta in flows.values() if meta.get("enabled") is False)
    if disabled_count <= flow_count // 2:
        raise RuntimeError(
            f"expected most flows switched off, got {disabled_count}/{flow_count} disabled"
        )
    if flows.get("research", {}).get("enabled") is not False:
        raise RuntimeError("expected 'research' flow to remain disabled")
    for req_fid in REQUIRED_ENABLED_FLOWS:
        meta = flows.get(req_fid)
        if not isinstance(meta, dict) or meta.get("enabled") is False:
            raise RuntimeError(f"required rehearsal flow '{req_fid}' missing or disabled")

    prompts = payload.get("prompts")
    if not isinstance(prompts, dict):
        raise RuntimeError("index missing prompts map")
    prompt_count = len(prompts)
    if prompt_count < MIN_PROMPTS:
        raise RuntimeError(f"prompt count too small: {prompt_count} < {MIN_PROMPTS}")
    for req_prompt in ("contract_role/_system", "contract_role/probe"):
        if req_prompt not in prompts:
            raise RuntimeError(f"required contract prompt '{req_prompt}' missing")

    chan_dir = store_dir / channel
    for fid, meta in flows.items():
        for ver, vmeta in meta.get("versions", {}).items():
            fpath = chan_dir / vmeta["path"]
            if not fpath.is_file() or fpath.stat().st_size != vmeta["size"]:
                raise RuntimeError(f"missing or mismatched flow file for {fid}@{ver}")
    for pname, pmeta in prompts.items():
        ppath = chan_dir / pmeta["path"]
        if not ppath.is_file() or ppath.stat().st_size != pmeta["size"]:
            raise RuntimeError(f"missing or mismatched prompt file for {pname}")

    return {
        "envelope_bytes": envelope_bytes,
        "flows": flow_count,
        "disabled_flows": disabled_count,
        "prompts": prompt_count,
    }


def cmd_build_store(
    relay_bin: str,
    base_flows_dir: Path,
    base_prompts_dir: Path,
    out_store_dir: Path,
    channel: str,
    max_engine: int,
) -> None:
    with tempfile.TemporaryDirectory(prefix="rehearsal-store-") as tmp:
        flows_dir, prompts_dir, disabled_flows = stage_synthetic_store_inputs(
            base_flows_dir, base_prompts_dir, Path(tmp)
        )
        cmd = [
            relay_bin,
            "build",
            "--flows",
            str(flows_dir),
            "--prompts",
            str(prompts_dir),
            "--out",
            str(out_store_dir),
            "--channel",
            channel,
            "--max-engine",
            str(max_engine),
        ]
        for fid in disabled_flows:
            cmd.extend(["--disable", fid])
        # Monotonic publishes for rehearsal flow-guard drills:
        # seq 2: engine28-notes enabled (preflight refusal on engine 27)
        # seq 3: engine28-notes disabled again (clean 27->29 moves)
        # seq 4: local-notes disabled (blocked-store restore drill)
        # seq 5: engine28-notes enabled (post-start planted check)
        # seq 6: engine28-notes disabled again (the corrected list after that check)
        # seq 7: engine28-notes enabled (engine-28-floor rollback)
        cmd.extend(["--next-enable", "engine28-notes"])
        cmd.extend(["--next-disable", "engine28-notes"])
        cmd.extend(["--next-disable", "local-notes"])
        cmd.extend(["--next-enable", "engine28-notes"])
        cmd.extend(["--next-disable", "engine28-notes"])
        cmd.extend(["--next-enable", "engine28-notes"])
        proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
        store_key = proc.stdout.strip()
        if not store_key:
            raise RuntimeError("cell_contract_store build produced empty store key")

    stats = verify_built_store(out_store_dir, channel)
    print(
        f">>> [flow-store] verified: envelope={stats['envelope_bytes']} bytes "
        f"(>={MIN_ENVELOPE_BYTES}), flows={stats['flows']} (>={MIN_FLOWS}, "
        f"disabled={stats['disabled_flows']}), prompts={stats['prompts']} (>={MIN_PROMPTS})",
        file=sys.stderr,
    )
    print(store_key)


# ---------------------------------------------------------------------------
# 2. DataCompressionAlgorithm + ID extraction + bulk SQL generation
# ---------------------------------------------------------------------------


def decode_workflow_data(data: str, algo: str | None) -> str:
    alg = (algo or "None").strip()
    if alg in ("", "None"):
        return data
    if alg.lower() == "gzip":
        return gzip.decompress(base64.b64decode(data)).decode("utf-8")
    raise RuntimeError("unsupported DataCompressionAlgorithm")


def encode_workflow_data(text: str, algo: str | None) -> str:
    alg = (algo or "None").strip()
    if alg in ("", "None"):
        return text
    if alg.lower() == "gzip":
        return base64.b64encode(gzip.compress(text.encode("utf-8"))).decode("ascii")
    raise RuntimeError("unsupported DataCompressionAlgorithm")


def _unwrap_elsa_list(val: Any) -> list[Any]:
    if isinstance(val, list):
        return val
    if isinstance(val, dict) and isinstance(val.get("$values"), list):
        return val["$values"]
    return []


# Long enough that replacing an id never touches other text.
MIN_ID_LEN = 10


def extract_template_ids(
    wi: dict[str, Any],
    bookmarks: list[dict[str, Any]],
    activities: list[dict[str, Any]],
    logs: list[dict[str, Any]],
    expected_open: bool,
) -> dict[str, Any]:
    """Validate a template run and extract every ID that must be replaced."""
    wi_id = wi.get("Id")
    corr_id = wi.get("CorrelationId")
    # Elsa ids are hex without leading zeros, so some have fewer than 16 characters.
    if not isinstance(wi_id, str) or len(wi_id) < MIN_ID_LEN:
        wi_len = len(wi_id) if isinstance(wi_id, str) else 0
        raise RuntimeError(
            f"extract_template_ids: WorkflowInstance Id length {wi_len} below minimum {MIN_ID_LEN}"
        )
    if not isinstance(corr_id, str) or len(corr_id) < MIN_ID_LEN:
        corr_len = len(corr_id) if isinstance(corr_id, str) else 0
        raise RuntimeError(
            f"extract_template_ids: CorrelationId length {corr_len} below minimum {MIN_ID_LEN}"
        )
    if wi.get("ParentWorkflowInstanceId"):
        raise RuntimeError("template run must be a root run (ParentWorkflowInstanceId IS NULL)")

    algo = wi.get("DataCompressionAlgorithm")
    raw_data = wi.get("Data")
    if not isinstance(raw_data, str) or not raw_data:
        raise RuntimeError("template WorkflowInstance missing Data")
    state_text = decode_workflow_data(raw_data, algo)
    state = json.loads(state_text)

    if expected_open:
        if wi.get("Status") != "Running" or wi.get("SubStatus") != "Suspended":
            raise RuntimeError("open template did not have expected Running/Suspended state")
        if not bookmarks:
            raise RuntimeError("open template has no rows in Elsa.Bookmarks")
    else:
        if wi.get("Status") != "Finished":
            raise RuntimeError("finished template did not have expected Finished state")
        if bookmarks:
            raise RuntimeError(f"finished template has {len(bookmarks)} bookmark rows, expected 0")

    if not activities:
        raise RuntimeError("template has no rows in Elsa.ActivityExecutionRecords")
    if not logs:
        raise RuntimeError("template has no rows in Elsa.WorkflowExecutionLogRecords")

    bm_ids: list[str] = []
    seen_bm: set[str] = set()
    for b in bookmarks:
        bid = b.get("Id")
        if isinstance(bid, str) and bid and bid not in seen_bm:
            seen_bm.add(bid)
            bm_ids.append(bid)
    for sb in _unwrap_elsa_list(state.get("bookmarks")):
        if isinstance(sb, dict):
            bid = sb.get("id")
            if isinstance(bid, str) and bid and bid not in seen_bm:
                seen_bm.add(bid)
                bm_ids.append(bid)

    directive_raw = (state.get("properties") or {}).get("Tamma:BrainCell:Directive")
    directive_bm_id = None
    if isinstance(directive_raw, str) and directive_raw:
        directive = json.loads(directive_raw)
        if isinstance(directive, dict) and isinstance(directive.get("bookmarkId"), str):
            directive_bm_id = directive["bookmarkId"]
    if expected_open:
        if not directive_bm_id or directive_bm_id not in {b.get("Id") for b in bookmarks}:
            raise RuntimeError(
                f"extract_template_ids: open template directive bookmark missing from Elsa.Bookmarks (bookmark_count={len(bookmarks)})"
            )

    act_ids: list[str] = []
    seen_act: set[str] = set()

    def add_act(val: Any) -> None:
        if isinstance(val, str) and val and val not in seen_act:
            seen_act.add(val)
            act_ids.append(val)

    for a in activities:
        add_act(a.get("Id"))
    for b in bookmarks:
        add_act(b.get("ActivityInstanceId"))
    for lg in logs:
        add_act(lg.get("ActivityInstanceId"))
        add_act(lg.get("ParentActivityInstanceId"))
    for ctx in _unwrap_elsa_list(state.get("activityExecutionContexts")):
        if isinstance(ctx, dict):
            add_act(ctx.get("id"))
            add_act(ctx.get("parentContextId"))
    for sb in _unwrap_elsa_list(state.get("bookmarks")):
        if isinstance(sb, dict):
            add_act(sb.get("activityInstanceId"))

    # Safety check: all IDs to replace must be distinct and non-overlapping substrings.
    all_ids = [wi_id, corr_id, *bm_ids, *act_ids]
    if len(set(all_ids)) != len(all_ids):
        raise RuntimeError("template IDs are not distinct across wi/corr/bm/act")
    for idx_a, a in enumerate(all_ids):
        if len(a) < MIN_ID_LEN:
            raise RuntimeError(
                f"extract_template_ids: template ID length {len(a)} below minimum {MIN_ID_LEN} (id_count={len(all_ids)})"
            )
        for idx_b, b in enumerate(all_ids):
            if idx_a != idx_b and a in b:
                raise RuntimeError(
                    f"extract_template_ids: template ID substring overlap detected (id_count={len(all_ids)})"
                )

    return {
        "wi_id": wi_id,
        "corr_id": corr_id,
        "bm_ids": bm_ids,
        "act_ids": act_ids,
        "algo": algo,
        "state_text": state_text,
        "data_len": len(raw_data),
        "workflow_id": wi.get("DefinitionId"),
    }


def _nested_replace_sql(expr: str, pairs: list[tuple[str, str]]) -> str:
    for old_val, new_expr in pairs:
        expr = f"replace({expr}, {sql_quote(old_val)}, {new_expr})"
    return expr


def _case_map_sql(col_expr: str, mapping: list[tuple[str, str]]) -> str:
    if not mapping:
        return col_expr
    clauses = " ".join(
        f"WHEN {sql_quote(old_v)} THEN {new_expr}" for old_v, new_expr in mapping
    )
    return f"CASE {col_expr} {clauses} ELSE {col_expr} END"


def _is_text_type(data_type: str) -> bool:
    return data_type in ("text", "character varying", "character")


def _used_pairs(
    rows: list[dict[str, Any]], col: str, pairs: list[tuple[str, str]]
) -> list[tuple[str, str]]:
    vals = [r.get(col) for r in rows if isinstance(r.get(col), str) and r.get(col)]
    if not vals:
        return []
    return [(old, new_expr) for old, new_expr in pairs if any(old in v for v in vals)]


def build_bulk_clone_sql(
    pool: str,
    kind: str,
    count: int,
    tpl_info: dict[str, Any],
    columns_by_table: dict[str, list[tuple[str, str]]],
    wi_row: dict[str, Any],
    bm_rows: list[dict[str, Any]],
    act_rows: list[dict[str, Any]],
    log_rows: list[dict[str, Any]],
) -> tuple[str, list[tuple[int, str]] | None]:
    """
    Build a single bulk SQL statement block (using generate_series) that clones
    one template run `count` times across all 4 Elsa tables with 100% consistent
    ID replacement.

    When DataCompressionAlgorithm is 'None'/empty/NULL, Data replacement happens
    purely inside PostgreSQL SQL. When it is 'GZip', Python decompresses, replaces
    IDs, recompresses, and returns COPY rows for a temp table joined into the
    exact same bulk INSERT.
    """
    wi_id = tpl_info["wi_id"]
    corr_id = tpl_info["corr_id"]
    bm_ids: list[str] = tpl_info["bm_ids"]
    act_ids: list[str] = tpl_info["act_ids"]
    algo = (tpl_info["algo"] or "None").strip()
    is_compressed = algo not in ("", "None")

    param_cols = [
        "gs AS i",
        f"substr(md5({sql_quote(f'clone:wi:{pool}:{kind}:')} || gs), 1, 16) AS new_wi_id",
        "(substr(rh,1,8)||'-'||substr(rh,9,4)||'-4'||substr(rh,14,3)||'-8'||substr(rh,18,3)||'-'||substr(rh,21,12)) AS new_corr_id",
    ]
    all_pairs: list[tuple[str, str]] = [
        (wi_id, "p.new_wi_id"),
        (corr_id, "p.new_corr_id"),
    ]
    bm_map: list[tuple[str, str]] = []
    for idx, bid in enumerate(bm_ids):
        cname = f"new_bm_{idx}"
        param_cols.append(
            f"substr(md5({sql_quote(f'clone:bm:{pool}:{kind}:')} || gs || {sql_quote(f':{idx}')}), 1, 16) AS {cname}"
        )
        all_pairs.append((bid, f"p.{cname}"))
        bm_map.append((bid, f"p.{cname}"))

    act_map: list[tuple[str, str]] = []
    for idx, aid in enumerate(act_ids):
        cname = f"new_act_{idx}"
        param_cols.append(
            f"substr(md5({sql_quote(f'clone:act:{pool}:{kind}:')} || gs || {sql_quote(f':{idx}')}), 1, 16) AS {cname}"
        )
        all_pairs.append((aid, f"p.{cname}"))
        act_map.append((aid, f"p.{cname}"))

    params_cte = (
        f"WITH params AS (\n"
        f"  SELECT {', '.join(param_cols)}\n"
        f"  FROM generate_series(1, {count}) AS gs\n"
        f"  CROSS JOIN LATERAL (SELECT md5({sql_quote(f'clone:run:{pool}:{kind}:')} || gs) AS rh) AS r\n"
        f")\n"
    )

    stmts: list[str] = []
    compressed_rows: list[tuple[int, str]] | None = None
    tmp_tbl = f"_clone_data_{pool}_{kind}"

    if is_compressed:
        # Prepare recompressed Data rows in Python for bulk COPY into temp table.
        state_text: str = tpl_info["state_text"]
        compressed_rows = []
        for i in range(1, count + 1):
            s = state_text
            s = s.replace(wi_id, clone_wi_id(pool, kind, i))
            s = s.replace(corr_id, clone_corr_id(pool, kind, i))
            for idx, bid in enumerate(bm_ids):
                s = s.replace(bid, clone_bm_id(pool, kind, i, idx))
            for idx, aid in enumerate(act_ids):
                s = s.replace(aid, clone_act_id(pool, kind, i, idx))
            compressed_rows.append((i, encode_workflow_data(s, algo)))

    # 1) WorkflowInstances
    wi_cols = columns_by_table["WorkflowInstances"]
    wi_select: list[str] = []
    for col, dtype in wi_cols:
        qcol = f"t.{sql_ident(col)}"
        if col == "Id":
            wi_select.append("p.new_wi_id")
        elif col == "CorrelationId":
            wi_select.append("p.new_corr_id")
        elif col == "Data":
            if is_compressed:
                wi_select.append("cd.data")
            else:
                used = _used_pairs([wi_row], "Data", all_pairs)
                wi_select.append(_nested_replace_sql(qcol, used))
        elif col in TIMESTAMP_COLUMNS:
            wi_select.append(
                f"CASE WHEN {qcol} IS NOT NULL THEN {qcol} - (p.i * interval '1 second') END"
            )
        elif _is_text_type(dtype):
            used = _used_pairs([wi_row], col, all_pairs)
            wi_select.append(_nested_replace_sql(qcol, used) if used else qcol)
        else:
            wi_select.append(qcol)

    wi_col_list = ", ".join(sql_ident(c) for c, _ in wi_cols)
    join_cd = f'JOIN "{tmp_tbl}" cd ON cd.i = p.i\n' if is_compressed else ""
    stmts.append(
        f"{params_cte}"
        f'INSERT INTO "Elsa"."WorkflowInstances" ({wi_col_list})\n'
        f"SELECT {', '.join(wi_select)}\n"
        f'FROM params p\n{join_cd}'
        f'CROSS JOIN "Elsa"."WorkflowInstances" t\n'
        f'WHERE t."Id" = {sql_quote(wi_id)};'
    )

    # 2) Bookmarks (only when template has bookmarks, i.e. open runs)
    if bm_rows:
        bm_cols = columns_by_table["Bookmarks"]
        bm_select: list[str] = []
        for col, dtype in bm_cols:
            qcol = f"t.{sql_ident(col)}"
            if col == "Id":
                bm_select.append(_case_map_sql(qcol, bm_map))
            elif col == "WorkflowInstanceId":
                bm_select.append("p.new_wi_id")
            elif col == "CorrelationId":
                bm_select.append("p.new_corr_id")
            elif col == "ActivityInstanceId":
                bm_select.append(_case_map_sql(qcol, act_map))
            elif col in TIMESTAMP_COLUMNS:
                bm_select.append(
                    f"CASE WHEN {qcol} IS NOT NULL THEN {qcol} - (p.i * interval '1 second') END"
                )
            elif _is_text_type(dtype):
                used = _used_pairs(bm_rows, col, all_pairs)
                bm_select.append(_nested_replace_sql(qcol, used) if used else qcol)
            else:
                bm_select.append(qcol)
        bm_col_list = ", ".join(sql_ident(c) for c, _ in bm_cols)
        stmts.append(
            f"{params_cte}"
            f'INSERT INTO "Elsa"."Bookmarks" ({bm_col_list})\n'
            f"SELECT {', '.join(bm_select)}\n"
            f'FROM params p\n'
            f'CROSS JOIN "Elsa"."Bookmarks" t\n'
            f'WHERE t."WorkflowInstanceId" = {sql_quote(wi_id)};'
        )

    # 3) ActivityExecutionRecords
    act_cols = columns_by_table["ActivityExecutionRecords"]
    act_select: list[str] = []
    for col, dtype in act_cols:
        qcol = f"t.{sql_ident(col)}"
        if col == "Id":
            act_select.append(_case_map_sql(qcol, act_map))
        elif col == "WorkflowInstanceId":
            act_select.append("p.new_wi_id")
        elif col in TIMESTAMP_COLUMNS:
            act_select.append(
                f"CASE WHEN {qcol} IS NOT NULL THEN {qcol} - (p.i * interval '1 second') END"
            )
        elif _is_text_type(dtype):
            used = _used_pairs(act_rows, col, all_pairs)
            act_select.append(_nested_replace_sql(qcol, used) if used else qcol)
        else:
            act_select.append(qcol)
    act_col_list = ", ".join(sql_ident(c) for c, _ in act_cols)
    stmts.append(
        f"{params_cte}"
        f'INSERT INTO "Elsa"."ActivityExecutionRecords" ({act_col_list})\n'
        f"SELECT {', '.join(act_select)}\n"
        f'FROM params p\n'
        f'CROSS JOIN "Elsa"."ActivityExecutionRecords" t\n'
        f'WHERE t."WorkflowInstanceId" = {sql_quote(wi_id)};'
    )

    # 4) WorkflowExecutionLogRecords
    log_cols = columns_by_table["WorkflowExecutionLogRecords"]
    log_select: list[str] = []
    for col, dtype in log_cols:
        qcol = f"t.{sql_ident(col)}"
        if col == "Id":
            log_select.append(
                f"substr(md5({sql_quote(f'clone:log:{pool}:{kind}:')} || p.i || ':' || t.\"Id\"), 1, 16)"
            )
        elif col == "WorkflowInstanceId":
            log_select.append("p.new_wi_id")
        elif col in ("ActivityInstanceId", "ParentActivityInstanceId"):
            log_select.append(_case_map_sql(qcol, act_map))
        elif col in TIMESTAMP_COLUMNS:
            log_select.append(
                f"CASE WHEN {qcol} IS NOT NULL THEN {qcol} - (p.i * interval '1 second') END"
            )
        elif _is_text_type(dtype):
            used = _used_pairs(log_rows, col, all_pairs)
            log_select.append(_nested_replace_sql(qcol, used) if used else qcol)
        else:
            log_select.append(qcol)
    log_col_list = ", ".join(sql_ident(c) for c, _ in log_cols)
    stmts.append(
        f"{params_cte}"
        f'INSERT INTO "Elsa"."WorkflowExecutionLogRecords" ({log_col_list})\n'
        f"SELECT {', '.join(log_select)}\n"
        f'FROM params p\n'
        f'CROSS JOIN "Elsa"."WorkflowExecutionLogRecords" t\n'
        f'WHERE t."WorkflowInstanceId" = {sql_quote(wi_id)};'
    )

    return "\n".join(stmts), compressed_rows


def build_snapshot_sql(pool: str, fin_count: int, open_count: int) -> str:
    """Compute exact row counts and full-row MD5 digests across all 4 Elsa tables."""
    parts: list[str] = []
    for kind, count in (("fin", fin_count), ("open", open_count)):
        prefix = sql_quote(f"clone:wi:{pool}:{kind}:")
        for tbl in ELSA_TABLES:
            id_col = '"Id"' if tbl == "WorkflowInstances" else '"WorkflowInstanceId"'
            parts.append(
                f"SELECT {sql_quote(kind)} AS kind, {sql_quote(tbl)} AS tbl, "
                f"COUNT(*)::bigint AS cnt, "
                f"COALESCE(md5(string_agg(md5(row_to_json(t)::text), ',' ORDER BY t.\"Id\")), '') AS digest\n"
                f'FROM "Elsa".{sql_ident(tbl)} AS t\n'
                f"JOIN (\n"
                f"  SELECT substr(md5({prefix} || gs), 1, 16) AS wi_id\n"
                f"  FROM generate_series(1, {count}) AS gs\n"
                f") AS ids ON t.{id_col} = ids.wi_id"
            )
    return (
        "SELECT json_agg(r ORDER BY r.kind, r.tbl)::text FROM (\n"
        + "\nUNION ALL\n".join(parts)
        + "\n) AS r;"
    )


# ---------------------------------------------------------------------------
# 3. Docker Compose / psql / health / stuck / unexpected helpers
# ---------------------------------------------------------------------------


def dc_base(proj: str, work_dir: Path, repo_root: Path) -> list[str]:
    return [
        "docker",
        "compose",
        "-p",
        proj,
        "-f",
        str(work_dir / "docker-compose.cells.yml"),
        "-f",
        str(repo_root / "tests/cell-upgrade/compose.yml"),
        "-f",
        str(repo_root / "tests/cell-contract/flow-store.yml"),
        "--profile",
        "shared-stores",
    ]


def run_psql(
    proj: str,
    work_dir: Path,
    repo_root: Path,
    pool: str,
    sql: str,
    tuples_only: bool = True,
    operation: str = "psql",
) -> str:
    cmd = dc_base(proj, work_dir, repo_root) + [
        "exec",
        "-T",
        f"elsa-{pool}-db",
        "psql",
        "-X",
        "-q",
        "-v",
        "ON_ERROR_STOP=1",
        "-U",
        "elsa",
        "-d",
        "elsa",
    ]
    if tuples_only:
        cmd.extend(["-t", "-A"])
    proc = subprocess.run(cmd, input=sql, text=True, capture_output=True)
    if proc.returncode != 0:
        raise RuntimeError(
            f"pool={pool} operation={operation} failed (exit {proc.returncode})"
        )
    return proc.stdout.strip()


def check_health_payload(svc: str, payload: Any, phase: str) -> None:
    """Fail unless the cell health JSON reports ready: true."""
    if not isinstance(payload, dict) or payload.get("ready") is not True:
        raise RuntimeError(f"[{phase}] {svc} unhealthy: ready is not true")


def collect_and_verify_open_runs(
    fetch_page: Callable[[dict[str, Any] | None], dict[str, Any]],
    expected_ids: set[str],
    label: str,
    max_pages: int = 20,
) -> tuple[dict[str, dict[str, Any]], int]:
    """
    Page through POST /v1/workflows/open to the end, refuse any page marked
    incomplete, and require the returned run IDs to equal expected_ids exactly
    (none missing, none unexpected, no duplicates).
    """
    seen: dict[str, dict[str, Any]] = {}
    after_cursor: dict[str, Any] | None = None
    pages = 0
    while True:
        pages += 1
        if pages > max_pages:
            raise RuntimeError(f"{label}: pagination exceeded {max_pages} pages")
        body = fetch_page(after_cursor)
        if not isinstance(body, dict):
            raise RuntimeError(f"{label} page {pages}: non-object response")
        if body.get("incomplete", False) is not False:
            raise RuntimeError(f"{label} page {pages}: refused incomplete response")
        page_runs = body.get("runs")
        if not isinstance(page_runs, list):
            raise RuntimeError(f"{label} page {pages}: missing runs list")
        for r in page_runs:
            if not isinstance(r, dict) or not isinstance(r.get("run_id"), str) or not r["run_id"]:
                raise RuntimeError(f"{label} page {pages}: malformed run entry")
            rid = r["run_id"]
            if rid in seen:
                raise RuntimeError(f"{label} page {pages}: duplicate run_id returned across pages")
            seen[rid] = r
        if not body.get("more"):
            break
        if not page_runs:
            raise RuntimeError(f"{label} page {pages}: more=true with empty runs page")
        last = page_runs[-1]
        after_cursor = {
            "waiting_since_ms": last["waiting_since_ms"],
            "run_id": last["run_id"],
        }

    returned_ids = set(seen.keys())
    missing = expected_ids - returned_ids
    unexpected = returned_ids - expected_ids
    if missing or unexpected:
        raise RuntimeError(
            f"{label}: open run ID set mismatch "
            f"(returned={len(returned_ids)}, expected={len(expected_ids)}, "
            f"missing={len(missing)}, unexpected={len(unexpected)})"
        )
    return seen, pages


def verify_open_rows_directive_bookmarks(
    rows: list[dict[str, Any]], expected_wi_ids: set[str], label: str
) -> None:
    """
    Decode every open row's Data (handling DataCompressionAlgorithm; never
    skipping on compressed or corrupt data) and assert that its directive
    bookmarkId is present both in WorkflowState.bookmarks and in Elsa.Bookmarks.
    """
    seen_ids: set[str] = set()
    for row in rows:
        wi_id = row.get("wi_id")
        if not isinstance(wi_id, str) or not wi_id:
            raise RuntimeError(f"{label}: row missing wi_id")
        if wi_id in seen_ids:
            raise RuntimeError(f"{label}: duplicate row for wi_id")
        seen_ids.add(wi_id)

        if row.get("status") != "Running" or row.get("sub_status") != "Suspended":
            raise RuntimeError(
                f"{label}: open row did not have expected Running/Suspended state"
            )
        if row.get("parent_id") is not None:
            raise RuntimeError(f"{label}: open root clone unexpectedly has ParentWorkflowInstanceId set")

        raw_data = row.get("data")
        if not isinstance(raw_data, str) or not raw_data:
            raise RuntimeError(f"{label}: row missing serialized Data")
        try:
            state_text = decode_workflow_data(raw_data, row.get("algo"))
            state = json.loads(state_text)
        except Exception as exc:
            raise RuntimeError(f"{label}: failed to decode workflow Data ({type(exc).__name__})") from exc
        if not isinstance(state, dict):
            raise RuntimeError(f"{label}: decoded workflow Data is not a JSON object")

        directive_raw = (state.get("properties") or {}).get("Tamma:BrainCell:Directive")
        if not isinstance(directive_raw, str) or not directive_raw:
            raise RuntimeError(f"{label}: row missing Tamma:BrainCell:Directive")
        try:
            directive = json.loads(directive_raw)
        except Exception as exc:
            raise RuntimeError(f"{label}: invalid directive JSON ({type(exc).__name__})") from exc
        bm_id = directive.get("bookmarkId") if isinstance(directive, dict) else None
        if not isinstance(bm_id, str) or not bm_id:
            raise RuntimeError(f"{label}: directive missing bookmarkId")

        state_bm_ids = {
            sb.get("id")
            for sb in _unwrap_elsa_list(state.get("bookmarks"))
            if isinstance(sb, dict) and isinstance(sb.get("id"), str)
        }
        if bm_id not in state_bm_ids:
            raise RuntimeError(f"{label}: directive bookmarkId missing from WorkflowState.bookmarks")

        db_bm_ids = row.get("bookmark_ids")
        if not isinstance(db_bm_ids, list) or bm_id not in db_bm_ids:
            raise RuntimeError(f"{label}: directive bookmarkId missing from Elsa.Bookmarks")

    missing = expected_wi_ids - seen_ids
    unexpected = seen_ids - expected_wi_ids
    if missing or unexpected:
        raise RuntimeError(
            f"{label}: open row set mismatch "
            f"(seen={len(seen_ids)}, expected={len(expected_wi_ids)}, "
            f"missing={len(missing)}, unexpected={len(unexpected)})"
        )


def fetch_and_verify_open_directive_bookmarks(
    proj: str,
    work_dir: Path,
    repo_root: Path,
    pool: str,
    open_count: int,
    exclude_wi_ids: set[str],
    label: str,
) -> None:
    """Fetch all non-excluded cloned open runs and verify their decoded directive-bookmark link."""
    expected_wi_ids = {
        clone_wi_id(pool, "open", i) for i in range(1, open_count + 1)
    } - exclude_wi_ids
    excl_clause = ""
    if exclude_wi_ids:
        excl_list = ", ".join(sql_quote(wid) for wid in sorted(exclude_wi_ids))
        excl_clause = f'WHERE w."Id" NOT IN ({excl_list})'
    sql = f"""
    SELECT COALESCE(json_agg(row_to_json(x)), '[]'::json)::text FROM (
      SELECT
        w."Id" AS wi_id,
        w."Status" AS status,
        w."SubStatus" AS sub_status,
        w."ParentWorkflowInstanceId" AS parent_id,
        w."Data" AS data,
        w."DataCompressionAlgorithm" AS algo,
        COALESCE(
          (SELECT json_agg(b."Id" ORDER BY b."Id")
           FROM "Elsa"."Bookmarks" b
           WHERE b."WorkflowInstanceId" = w."Id"),
          '[]'::json
        ) AS bookmark_ids
      FROM "Elsa"."WorkflowInstances" w
      JOIN (
        SELECT substr(md5({sql_quote(f'clone:wi:{pool}:open:')} || gs), 1, 16) AS wi_id
        FROM generate_series(1, {open_count}) AS gs
      ) ids ON w."Id" = ids.wi_id
      {excl_clause}
    ) x;
    """
    rows = json.loads(run_psql(proj, work_dir, repo_root, pool, sql))
    verify_open_rows_directive_bookmarks(rows, expected_wi_ids, label)


# Open runs that age_time_limit_runs in rehearse.sh moves back by 23 to 48 hours.
AGED_DESKTOP_RUN_KEYS = (
    "tl_question_run",
    "tl_parent_under_run",
    "tl_parent_recent_child_run",
    "tl_parent_human_child_run",
    "tl_close_to_limit_run",
    "tl_partial_close_run",
)


def expected_desktop_open_originals(runs: dict[str, Any], phase: str) -> set[str]:
    """Exact set of driver-seeded open root run IDs on Desktop at a given rehearsal point."""
    stay_open_keys = [
        "continue_run",
        "interrupted_resume_run",
        "tl_parent_under_run",
        "tl_parent_recent_child_run",
        "tl_parent_human_child_run",
        "tl_partial_close_run",
    ]
    move_finish_keys = [
        "step_run",
        "human_run",
        "fanout_cycle_run",
        "nested_subflow_run",
        "read_notes_run",
        "cancel_parent_run",
        "cancel_wide_run",
        "cancel_3level_run",
        "tl_question_run",
        "tl_close_to_limit_run",
    ]
    restore_finish_keys = [
        "restore_step_run",
        "restore_human_run",
        "restore_nested_run",
        "tl_control_move_run",
    ]
    if phase == "after-restore":
        # Before verify-reopened(after-restore) finishes restore_* runs.
        # tl_control_pre_run and tl_control_restore_run were already closed by sweeps.
        keys = stay_open_keys + move_finish_keys + restore_finish_keys
        post_reopen: list[str] = []
    elif phase == "after-move":
        # At the start of verify-reopened(after-move): restore_* runs are finished,
        # tl_control_move_run was closed by target startup sweep, timer_run expired,
        # and after-restore started one post_reopen run.
        keys = stay_open_keys + move_finish_keys
        post_reopen = list(runs.get("post_reopen_runs", []))
    elif phase == "post-verify-after-move":
        # After verify-reopened(after-move) finished move_finish_keys and started
        # a second post_reopen run.
        keys = stay_open_keys
        post_reopen = list(runs.get("post_reopen_runs", []))
    else:
        raise RuntimeError(f"unknown desktop phase: {phase!r}")

    ids = {runs[k]["run_id"] for k in keys if k in runs}
    ids.update(r for r in post_reopen if isinstance(r, str) and r)
    return ids


def expected_pool_open_originals(pool: str, runs: dict[str, Any]) -> set[str]:
    """Exact set of driver-seeded open root run IDs when verify-after-move runs."""
    if pool == "desktop":
        return expected_desktop_open_originals(runs, "post-verify-after-move")
    if pool == "saas":
        return {runs["saas_run"]["run_id"]}
    raise RuntimeError(f"unknown pool: {pool!r}")


def check_pool_health_and_scripts(
    pool: str, proj: str, work_dir: Path, repo_root: Path, phase: str
) -> None:
    """Assert both cells report ready: true, stuck runs = none, unexpected runs = none."""
    base = dc_base(proj, work_dir, repo_root)
    for idx in (1, 2):
        svc = f"{pool}-cell-{idx}"
        proc = subprocess.run(
            base
            + [
                "exec",
                "-T",
                svc,
                "curl",
                "--http2-prior-knowledge",
                "-fsS",
                "--max-time",
                "10",
                "http://localhost:8080/internal/brain/v1/health",
            ],
            capture_output=True,
            text=True,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"[{phase}] {svc} health request failed (exit {proc.returncode})")
        health = json.loads(proc.stdout)
        check_health_payload(svc, health, phase)

    env = os.environ.copy()
    env["COMPOSE_PROJECT_NAME"] = proj
    compose_file = str(work_dir / "docker-compose.cells.yml")

    stuck = subprocess.run(
        ["bash", str(repo_root / "deploy/hetzner/stuck-runs.sh"), compose_file, pool],
        env=env,
        capture_output=True,
        text=True,
    )
    want_stuck = f"stuck runs: {pool} none"
    if stuck.returncode != 0 or want_stuck not in stuck.stdout.splitlines():
        raise RuntimeError(
            f"[{phase}] pool={pool} operation=stuck-runs failed (exit {stuck.returncode})"
        )

    unexp = subprocess.run(
        ["bash", str(repo_root / "deploy/hetzner/unexpected-runs.sh"), compose_file, pool],
        env=env,
        capture_output=True,
        text=True,
    )
    unexp_lines = unexp.stdout.splitlines()
    want_nb = f"unexpected runs (non-brain): {pool} none"
    want_db = f"unexpected runs (disabled-brain): {pool} none"
    if unexp.returncode != 0 or want_nb not in unexp_lines or want_db not in unexp_lines:
        raise RuntimeError(
            f"[{phase}] pool={pool} operation=unexpected-runs failed (exit {unexp.returncode})"
        )


def fetch_schema_columns(
    proj: str, work_dir: Path, repo_root: Path, pool: str
) -> dict[str, list[tuple[str, str]]]:
    tables_list = ", ".join(sql_quote(t) for t in ELSA_TABLES)
    sql = (
        "SELECT json_agg(row_to_json(x))::text FROM ("
        "  SELECT table_name, column_name, data_type "
        "  FROM information_schema.columns "
        f" WHERE table_schema = 'Elsa' AND table_name IN ({tables_list}) "
        "  ORDER BY table_name, ordinal_position"
        ") x;"
    )
    rows = json.loads(run_psql(proj, work_dir, repo_root, pool, sql))
    out: dict[str, list[tuple[str, str]]] = {t: [] for t in ELSA_TABLES}
    for r in rows:
        out[r["table_name"]].append((r["column_name"], r["data_type"]))
    for t in ELSA_TABLES:
        if not out[t]:
            raise RuntimeError(f"table Elsa.{t} not found in {pool} database")
    return out


def fetch_template_bundle(
    proj: str, work_dir: Path, repo_root: Path, pool: str, corr_id: str
) -> dict[str, Any]:
    q_corr = sql_quote(corr_id)
    sql = f"""
    WITH wi AS (
      SELECT * FROM "Elsa"."WorkflowInstances"
      WHERE "CorrelationId" = {q_corr} AND "ParentWorkflowInstanceId" IS NULL
      LIMIT 1
    )
    SELECT json_build_object(
      'wi', (SELECT row_to_json(wi) FROM wi),
      'bookmarks', COALESCE((SELECT json_agg(row_to_json(b) ORDER BY b."Id") FROM "Elsa"."Bookmarks" b JOIN wi ON b."WorkflowInstanceId" = wi."Id"), '[]'::json),
      'activities', COALESCE((SELECT json_agg(row_to_json(a) ORDER BY a."Id") FROM "Elsa"."ActivityExecutionRecords" a JOIN wi ON a."WorkflowInstanceId" = wi."Id"), '[]'::json),
      'logs', COALESCE((SELECT json_agg(row_to_json(l) ORDER BY l."Id") FROM "Elsa"."WorkflowExecutionLogRecords" l JOIN wi ON l."WorkflowInstanceId" = wi."Id"), '[]'::json)
    )::text;
    """
    bundle = json.loads(run_psql(proj, work_dir, repo_root, pool, sql))
    if not bundle.get("wi"):
        raise RuntimeError(f"fetch_template_bundle: template run not found in {pool} DB (count=0)")
    return bundle


def snapshot_pool(
    proj: str, work_dir: Path, repo_root: Path, pool: str, fin_count: int, open_count: int
) -> dict[str, dict[str, Any]]:
    raw = run_psql(proj, work_dir, repo_root, pool, build_snapshot_sql(pool, fin_count, open_count))
    rows = json.loads(raw)
    out: dict[str, dict[str, Any]] = {}
    for r in rows:
        out[f"{r['kind']}:{r['tbl']}"] = {"cnt": int(r["cnt"]), "digest": r["digest"]}
    return out


def execute_pool_seed(
    pool: str,
    proj: str,
    work_dir: Path,
    repo_root: Path,
    fin_corr_id: str,
    open_corr_id: str,
    fin_count: int,
    open_count: int,
) -> dict[str, Any]:
    cols = fetch_schema_columns(proj, work_dir, repo_root, pool)
    fin_bundle = fetch_template_bundle(proj, work_dir, repo_root, pool, fin_corr_id)
    open_bundle = fetch_template_bundle(proj, work_dir, repo_root, pool, open_corr_id)

    fin_info = extract_template_ids(
        fin_bundle["wi"],
        fin_bundle["bookmarks"],
        fin_bundle["activities"],
        fin_bundle["logs"],
        expected_open=False,
    )
    open_info = extract_template_ids(
        open_bundle["wi"],
        open_bundle["bookmarks"],
        open_bundle["activities"],
        open_bundle["logs"],
        expected_open=True,
    )

    fin_sql, fin_copy = build_bulk_clone_sql(
        pool,
        "fin",
        fin_count,
        fin_info,
        cols,
        fin_bundle["wi"],
        fin_bundle["bookmarks"],
        fin_bundle["activities"],
        fin_bundle["logs"],
    )
    open_sql, open_copy = build_bulk_clone_sql(
        pool,
        "open",
        open_count,
        open_info,
        cols,
        open_bundle["wi"],
        open_bundle["bookmarks"],
        open_bundle["activities"],
        open_bundle["logs"],
    )

    script_parts = ["BEGIN;"]
    for kind, copy_rows in (("fin", fin_copy), ("open", open_copy)):
        if copy_rows is not None:
            tmp_tbl = f"_clone_data_{pool}_{kind}"
            script_parts.append(f'CREATE TEMP TABLE "{tmp_tbl}" (i integer PRIMARY KEY, data text NOT NULL) ON COMMIT DROP;')
            script_parts.append(f'COPY "{tmp_tbl}" (i, data) FROM STDIN;')
            for i, data_val in copy_rows:
                # Base64 gzip contains only [A-Za-z0-9+/=], safe for COPY text format.
                script_parts.append(f"{i}\t{data_val}")
            script_parts.append("\\.")
    script_parts.append(fin_sql)
    script_parts.append(open_sql)
    script_parts.append("COMMIT;")
    script_parts.append('ANALYZE "Elsa"."WorkflowInstances", "Elsa"."Bookmarks", "Elsa"."ActivityExecutionRecords", "Elsa"."WorkflowExecutionLogRecords";')

    run_psql(proj, work_dir, repo_root, pool, "\n".join(script_parts) + "\n", tuples_only=False)

    snap = snapshot_pool(proj, work_dir, repo_root, pool, fin_count, open_count)

    # Assert exact cloned row counts & zero bookmarks on finished runs.
    if snap["fin:WorkflowInstances"]["cnt"] != fin_count:
        raise RuntimeError(f"[{pool}] fin WorkflowInstances={snap['fin:WorkflowInstances']['cnt']} != {fin_count}")
    if snap["fin:Bookmarks"]["cnt"] != 0:
        raise RuntimeError(f"[{pool}] fin Bookmarks={snap['fin:Bookmarks']['cnt']} != 0")
    if snap["fin:ActivityExecutionRecords"]["cnt"] < fin_count:
        raise RuntimeError(f"[{pool}] fin ActivityExecutionRecords too low: {snap['fin:ActivityExecutionRecords']['cnt']}")
    if snap["fin:WorkflowExecutionLogRecords"]["cnt"] < fin_count:
        raise RuntimeError(f"[{pool}] fin WorkflowExecutionLogRecords too low: {snap['fin:WorkflowExecutionLogRecords']['cnt']}")

    if snap["open:WorkflowInstances"]["cnt"] != open_count:
        raise RuntimeError(f"[{pool}] open WorkflowInstances={snap['open:WorkflowInstances']['cnt']} != {open_count}")
    if snap["open:Bookmarks"]["cnt"] < open_count:
        raise RuntimeError(f"[{pool}] open Bookmarks={snap['open:Bookmarks']['cnt']} < {open_count}")
    if snap["open:ActivityExecutionRecords"]["cnt"] < open_count:
        raise RuntimeError(f"[{pool}] open ActivityExecutionRecords too low: {snap['open:ActivityExecutionRecords']['cnt']}")
    if snap["open:WorkflowExecutionLogRecords"]["cnt"] < open_count:
        raise RuntimeError(f"[{pool}] open WorkflowExecutionLogRecords too low: {snap['open:WorkflowExecutionLogRecords']['cnt']}")

    # Verify every cloned open run decodes cleanly (including compressed data) and
    # has its directive bookmark row present in both WorkflowState.bookmarks and Elsa.Bookmarks.
    algo = (open_info["algo"] or "None").strip()
    fetch_and_verify_open_directive_bookmarks(
        proj, work_dir, repo_root, pool, open_count, set(), f"[before-move:{pool}]"
    )

    db_size_bytes = int(
        run_psql(proj, work_dir, repo_root, pool, "SELECT pg_database_size('elsa');")
    )

    check_pool_health_and_scripts(pool, proj, work_dir, repo_root, "before-move")

    # Pick 5 cloned open runs spread across the 205 clones so /v1/workflows/open
    # pagination is exercised across pages 1, 2, and 3.
    sample_indices = sorted(
        {
            1,
            max(2, open_count // 4),
            max(3, open_count // 2),
            max(4, (3 * open_count) // 4),
            open_count,
        }
    )
    if len(sample_indices) < SAMPLE_OPEN_COUNT:
        raise RuntimeError("sample_indices smaller than SAMPLE_OPEN_COUNT")
    samples = [
        {
            "index": idx,
            "wi_id": clone_wi_id(pool, "open", idx),
            "run_id": clone_corr_id(pool, "open", idx),
            "workflow_id": open_info["workflow_id"],
        }
        for idx in sample_indices
    ]

    print(
        f">>> [seed-runs] pool={pool}: fin={fin_count} (tpl_data={fin_info['data_len']}B, "
        f"act={snap['fin:ActivityExecutionRecords']['cnt']}, log={snap['fin:WorkflowExecutionLogRecords']['cnt']}, bm=0), "
        f"open={open_count} (tpl_data={open_info['data_len']}B, bm={snap['open:Bookmarks']['cnt']}, "
        f"act={snap['open:ActivityExecutionRecords']['cnt']}, log={snap['open:WorkflowExecutionLogRecords']['cnt']}), "
        f"db_size={db_size_bytes}B, algo={algo}, health/stuck/unexpected=OK"
    )
    return {
        "fin_count": fin_count,
        "open_count": open_count,
        "snapshot": snap,
        "samples": samples,
        "db_size_bytes": db_size_bytes,
        "fin_tpl_data_bytes": fin_info["data_len"],
        "open_tpl_data_bytes": open_info["data_len"],
        "compression_algo": algo,
    }


def cmd_seed_runs(
    proj: str, work_dir: Path, repo_root: Path, runs_json: Path, seed_state_json: Path
) -> None:
    fin_count = int(os.environ.get("REHEARSAL_FINISHED_RUNS", str(DEFAULT_FINISHED_CLONES)))
    open_count = int(os.environ.get("REHEARSAL_OPEN_RUNS", str(DEFAULT_OPEN_CLONES)))
    if fin_count < MIN_FINISHED_CLONES:
        raise RuntimeError(f"REHEARSAL_FINISHED_RUNS={fin_count} < {MIN_FINISHED_CLONES}")
    if open_count < MIN_OPEN_CLONES:
        raise RuntimeError(f"REHEARSAL_OPEN_RUNS={open_count} < {MIN_OPEN_CLONES}")

    runs = json.loads(runs_json.read_text(encoding="utf-8"))
    desktop_fin_corr = runs["finished_run"]["run_id"]
    desktop_open_corr = runs["step_run"]["run_id"]
    saas_open_corr = runs["saas_run"]["run_id"]
    saas_fin_corr = run_psql(
        proj,
        work_dir,
        repo_root,
        "saas",
        """
        SELECT "CorrelationId" FROM "Elsa"."WorkflowInstances"
        WHERE "Status" = 'Finished'
          AND "DefinitionId" = 'hosted-notes'
          AND "ParentWorkflowInstanceId" IS NULL
          AND "CorrelationId" IS NOT NULL
        ORDER BY "FinishedAt" DESC NULLS LAST
        LIMIT 1;
        """,
    )
    if not saas_fin_corr:
        raise RuntimeError("no finished hosted-notes template run found in saas DB (run check-saas first)")

    state = {
        "desktop": execute_pool_seed(
            "desktop", proj, work_dir, repo_root, desktop_fin_corr, desktop_open_corr, fin_count, open_count
        ),
        "saas": execute_pool_seed(
            "saas", proj, work_dir, repo_root, saas_fin_corr, saas_open_corr, fin_count, open_count
        ),
    }
    seed_state_json.write_text(json.dumps(state, indent=2), encoding="utf-8")
    os.chmod(seed_state_json, 0o600)


# ---------------------------------------------------------------------------
# 4. Post-move verification (row comparison + gateway end-to-end sample)
# ---------------------------------------------------------------------------


def cmd_verify_after_move(
    pool: str,
    proj: str,
    work_dir: Path,
    repo_root: Path,
    gateway_url: str,
    key_dir: Path,
    runs_json: Path,
    seed_state_json: Path,
) -> None:
    if pool not in ("desktop", "saas"):
        raise RuntimeError(f"unknown pool: {pool}")
    runs = json.loads(runs_json.read_text(encoding="utf-8"))
    seed_state = json.loads(seed_state_json.read_text(encoding="utf-8"))
    pstate = seed_state[pool]
    fin_count = int(pstate["fin_count"])
    open_count = int(pstate["open_count"])

    # 1) Cell readiness (ready == true), stuck runs = none, unexpected runs = none.
    check_pool_health_and_scripts(pool, proj, work_dir, repo_root, f"after-move:{pool}")

    # 2) Exact comparison of all cloned rows across all 4 Elsa tables against the pre-move snapshot.
    after_snap = snapshot_pool(proj, work_dir, repo_root, pool, fin_count, open_count)
    before_snap = pstate["snapshot"]
    if after_snap != before_snap:
        diffs = [
            f"{k}: before={before_snap.get(k)} after={after_snap.get(k)}"
            for k in sorted(set(before_snap) | set(after_snap))
            if before_snap.get(k) != after_snap.get(k)
        ]
        raise RuntimeError(
            f"[after-move:{pool}] cloned rows changed across moves/restores: {'; '.join(diffs)}"
        )

    # 3) Page through /v1/workflows/open to the end, refuse incomplete responses,
    #    compare returned IDs against exact (clones + expected originals), and
    #    cancel 5 sampled cloned open runs end to end through the gateway.
    #    SQL-cloned runs do not have gateway-sealed run tokens or Redis heads (only
    #    POST /v1/workflows/start creates those), so /next-step, /respond, /continue,
    #    and /events cannot be called for them. POST /v1/workflows/open and
    #    POST /v1/workflows/open/cancel authenticate by seat + run_id and exercise
    #    the full gateway -> upgraded cell -> Postgres lock/claim-fence/state-load/
    #    bookmark-delete/cancel path end-to-end.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import driver  # type: ignore

    client = driver.build_clients(gateway_url, key_dir)[pool]
    samples = pstate["samples"]
    if len(samples) < SAMPLE_OPEN_COUNT:
        raise RuntimeError(f"[after-move:{pool}] expected >= {SAMPLE_OPEN_COUNT} sampled open runs")

    expected_clone_ids = {clone_corr_id(pool, "open", i) for i in range(1, open_count + 1)}
    expected_orig_ids = expected_pool_open_originals(pool, runs)
    expected_all_open_ids = expected_clone_ids | expected_orig_ids

    def fetch_open_page(after_cursor: dict[str, Any] | None) -> dict[str, Any]:
        req_body: dict[str, Any] = {}
        if after_cursor is not None:
            req_body["after"] = after_cursor
        st, _, body = client.request(
            "POST", "/v1/workflows/open", req_body, caps=driver.CAP_BY_RUN_ID, retries=5
        )
        driver.assert_ok(f"[after-move:{pool}] /v1/workflows/open", st, body)
        return body

    seen_open, pages = collect_and_verify_open_runs(
        fetch_open_page, expected_all_open_ids, f"[after-move:{pool}] /v1/workflows/open"
    )

    for s in samples:
        rid = s["run_id"]
        entry = seen_open.get(rid)
        if entry is None:
            raise RuntimeError(
                f"[after-move:{pool}] sampled cloned open run {s['index']} missing from /v1/workflows/open"
            )
        if entry.get("workflow_id") != s["workflow_id"]:
            raise RuntimeError(
                f"[after-move:{pool}] sampled run {s['index']} workflow_id mismatch"
            )
        st, _, cbody = client.request(
            "POST",
            "/v1/workflows/open/cancel",
            {"run_id": rid},
            caps=driver.CAP_BY_RUN_ID,
            retries=5,
        )
        driver.assert_ok(f"[after-move:{pool}] /v1/workflows/open/cancel sample {s['index']}", st, cbody)
        if cbody.get("outcome") != "cancelled":
            raise RuntimeError(
                f"[after-move:{pool}] /open/cancel sample {s['index']} returned unexpected outcome"
            )

    # Confirm the 5 cancelled samples are now Finished/Cancelled with 0 bookmarks in Postgres,
    # and every remaining cloned open run decodes cleanly and keeps its directive bookmark row.
    sample_wi_ids = {s["wi_id"] for s in samples}
    sample_wi_list = ", ".join(sql_quote(wid) for wid in sorted(sample_wi_ids))
    post_cancel_sql = f"""
    SELECT json_build_object(
      'cancelled_finished', (
        SELECT COUNT(*) FROM "Elsa"."WorkflowInstances"
        WHERE "Id" IN ({sample_wi_list}) AND "Status" = 'Finished' AND "SubStatus" = 'Cancelled'
      ),
      'cancelled_bookmarks', (
        SELECT COUNT(*) FROM "Elsa"."Bookmarks"
        WHERE "WorkflowInstanceId" IN ({sample_wi_list})
      )
    )::text;
    """
    pc = json.loads(run_psql(proj, work_dir, repo_root, pool, post_cancel_sql))
    if pc["cancelled_finished"] != len(samples) or pc["cancelled_bookmarks"] != 0:
        raise RuntimeError(
            f"[after-move:{pool}] post-cancel DB counts mismatch "
            f"(finished={pc['cancelled_finished']}/{len(samples)}, bookmarks={pc['cancelled_bookmarks']})"
        )

    fetch_and_verify_open_directive_bookmarks(
        proj,
        work_dir,
        repo_root,
        pool,
        open_count,
        sample_wi_ids,
        f"[after-cancel:{pool}]",
    )

    check_pool_health_and_scripts(pool, proj, work_dir, repo_root, f"after-cancel:{pool}")

    remaining = open_count - len(samples)
    print(
        f">>> [after-move:{pool}] verified: all {fin_count} fin + {open_count} open cloned rows "
        f"matched pre-move digest across all 4 tables; /v1/workflows/open paginated {pages} pages "
        f"matching exact {len(seen_open)} open runs ({len(expected_orig_ids)} originals + "
        f"{len(expected_clone_ids)} clones); {len(samples)} sampled cloned open runs cancelled "
        f"end-to-end through gateway -> cell -> Postgres; {remaining} remaining open clones "
        f"verified for directive-to-bookmark integrity; ready/stuck/unexpected=OK"
    )


# ---------------------------------------------------------------------------
# 5. Local self-test (runs without Docker)
# ---------------------------------------------------------------------------


def cmd_self_test(repo_root: Path, relay_bin: str | None = None) -> None:
    # 1) Test GZip and None DataCompressionAlgorithm round-trip + ID extraction + SQL generation.
    old_wi = "1111111111111111"
    old_corr = "11111111-1111-4111-8111-111111111111"
    old_bm = "2222222222222222"
    old_act1 = "3333333333333333"
    old_act2 = "4444444444444444"
    sample_state = json.dumps(
        {
            "id": old_wi,
            "correlationId": old_corr,
            "bookmarks": [{"id": old_bm, "name": "tamma-brain-step", "activityInstanceId": old_act2}],
            "activityExecutionContexts": [
                {"id": old_act1, "parentContextId": None},
                {"id": old_act2, "parentContextId": old_act1},
            ],
            "properties": {
                "Tamma:BrainCell:RunId": old_corr,
                "Tamma:BrainCell:Directive": json.dumps(
                    {"kind": "execute", "stageId": "plan", "bookmarkId": old_bm}
                ),
            },
        }
    )
    cols = {
        "WorkflowInstances": [
            ("Id", "text"),
            ("DefinitionId", "text"),
            ("Status", "text"),
            ("SubStatus", "text"),
            ("CorrelationId", "text"),
            ("CreatedAt", "timestamp with time zone"),
            ("UpdatedAt", "timestamp with time zone"),
            ("FinishedAt", "timestamp with time zone"),
            ("Data", "text"),
            ("DataCompressionAlgorithm", "text"),
            ("ParentWorkflowInstanceId", "text"),
        ],
        "Bookmarks": [
            ("Id", "text"),
            ("WorkflowInstanceId", "text"),
            ("ActivityInstanceId", "text"),
            ("CorrelationId", "text"),
            ("CreatedAt", "timestamp with time zone"),
        ],
        "ActivityExecutionRecords": [
            ("Id", "text"),
            ("WorkflowInstanceId", "text"),
            ("SerializedActivityState", "text"),
            ("StartedAt", "timestamp with time zone"),
        ],
        "WorkflowExecutionLogRecords": [
            ("Id", "text"),
            ("WorkflowInstanceId", "text"),
            ("ActivityInstanceId", "text"),
            ("ParentActivityInstanceId", "text"),
            ("Timestamp", "timestamp with time zone"),
        ],
    }
    bm_rows = [
        {
            "Id": old_bm,
            "WorkflowInstanceId": old_wi,
            "ActivityInstanceId": old_act2,
            "CorrelationId": old_corr,
        }
    ]
    act_rows = [
        {"Id": old_act1, "WorkflowInstanceId": old_wi, "SerializedActivityState": "{}"},
        {"Id": old_act2, "WorkflowInstanceId": old_wi, "SerializedActivityState": f'{{"wi":"{old_wi}"}}'},
    ]
    log_rows = [
        {
            "Id": "5555555555555555",
            "WorkflowInstanceId": old_wi,
            "ActivityInstanceId": old_act2,
            "ParentActivityInstanceId": old_act1,
        }
    ]

    for algo, raw_data in (("None", sample_state), ("GZip", encode_workflow_data(sample_state, "GZip"))):
        wi_row = {
            "Id": old_wi,
            "DefinitionId": "desktop-issue-cycle",
            "Status": "Running",
            "SubStatus": "Suspended",
            "CorrelationId": old_corr,
            "Data": raw_data,
            "DataCompressionAlgorithm": algo,
            "ParentWorkflowInstanceId": None,
        }
        info = extract_template_ids(wi_row, bm_rows, act_rows, log_rows, expected_open=True)
        sql, copy_rows = build_bulk_clone_sql(
            "desktop", "open", 3, info, cols, wi_row, bm_rows, act_rows, log_rows
        )
        assert 'INSERT INTO "Elsa"."WorkflowInstances"' in sql
        assert 'INSERT INTO "Elsa"."Bookmarks"' in sql
        assert 'INSERT INTO "Elsa"."ActivityExecutionRecords"' in sql
        assert 'INSERT INTO "Elsa"."WorkflowExecutionLogRecords"' in sql
        if algo == "None":
            assert copy_rows is None
            assert old_wi in sql and old_corr in sql and old_bm in sql and old_act2 in sql
        else:
            assert copy_rows is not None and len(copy_rows) == 3
            decoded = json.loads(decode_workflow_data(copy_rows[0][1], "GZip"))
            assert decoded["id"] == clone_wi_id("desktop", "open", 1)
            assert decoded["correlationId"] == clone_corr_id("desktop", "open", 1)
            assert decoded["bookmarks"][0]["id"] == clone_bm_id("desktop", "open", 1, 0)
            assert old_wi not in json.dumps(decoded)
            assert old_corr not in json.dumps(decoded)
            assert old_bm not in json.dumps(decoded)

    snap_sql = build_snapshot_sql("desktop", 2000, 205)
    assert "generate_series(1, 2000)" in snap_sql
    assert "generate_series(1, 205)" in snap_sql

    # 2) Short Elsa IDs (10 to 15 hex chars) accepted & replaced; < 10 rejected.
    short_wi = "a1b2c3d4e5"          # 10 hex chars
    short_bm = "b1c2d3e4f506"        # 12 hex chars
    short_act1 = "c1d2e3f4051627"    # 14 hex chars
    short_act2 = "d1e2f3041526374"   # 15 hex chars
    short_corr = "22222222-2222-4222-8222-222222222222"
    short_state = json.dumps(
        {
            "id": short_wi,
            "correlationId": short_corr,
            "bookmarks": [{"id": short_bm, "name": "tamma-brain-step", "activityInstanceId": short_act2}],
            "activityExecutionContexts": [
                {"id": short_act1, "parentContextId": None},
                {"id": short_act2, "parentContextId": short_act1},
            ],
            "properties": {
                "Tamma:BrainCell:RunId": short_corr,
                "Tamma:BrainCell:Directive": json.dumps(
                    {"kind": "execute", "stageId": "plan", "bookmarkId": short_bm}
                ),
            },
        }
    )
    short_bm_rows = [
        {"Id": short_bm, "WorkflowInstanceId": short_wi, "ActivityInstanceId": short_act2, "CorrelationId": short_corr}
    ]
    short_act_rows = [
        {"Id": short_act1, "WorkflowInstanceId": short_wi, "SerializedActivityState": "{}"},
        {"Id": short_act2, "WorkflowInstanceId": short_wi, "SerializedActivityState": f'{{"wi":"{short_wi}"}}'},
    ]
    short_log_rows = [
        {"Id": "9876543210a", "WorkflowInstanceId": short_wi, "ActivityInstanceId": short_act2, "ParentActivityInstanceId": short_act1}
    ]
    short_wi_row = {
        "Id": short_wi,
        "DefinitionId": "desktop-issue-cycle",
        "Status": "Running",
        "SubStatus": "Suspended",
        "CorrelationId": short_corr,
        "Data": encode_workflow_data(short_state, "GZip"),
        "DataCompressionAlgorithm": "GZip",
        "ParentWorkflowInstanceId": None,
    }
    short_info = extract_template_ids(short_wi_row, short_bm_rows, short_act_rows, short_log_rows, expected_open=True)
    short_sql, short_copy = build_bulk_clone_sql(
        "desktop", "open", 2, short_info, cols, short_wi_row, short_bm_rows, short_act_rows, short_log_rows
    )
    assert short_copy is not None and len(short_copy) == 2
    decoded_short = json.loads(decode_workflow_data(short_copy[0][1], "GZip"))
    for old_short in (short_wi, short_bm, short_act1, short_act2, short_corr):
        assert old_short not in json.dumps(decoded_short), f"short id {old_short} not replaced"
    assert short_bm in short_sql and short_act1 in short_sql and short_act2 in short_sql

    too_short_row = dict(short_wi_row, Id="123456789")  # 9 hex chars -> must fail
    try:
        extract_template_ids(too_short_row, short_bm_rows, short_act_rows, short_log_rows, expected_open=True)
        raise AssertionError("expected too-short 9-char ID to be rejected")
    except RuntimeError:
        pass

    # 3) Health check: ready=True passes; missing/false/non-bool ready fails.
    check_health_payload("desktop-cell-1", {"ready": True}, "self-test")
    for bad_health in ({}, {"ready": False}, {"ready": None}, {"ready": "true"}, {"ready": 1}, []):
        try:
            check_health_payload("desktop-cell-1", bad_health, "self-test")
            raise AssertionError(f"expected bad health {bad_health!r} to fail")
        except RuntimeError:
            pass

    # 4) /v1/workflows/open pagination + exact-set check:
    #    exact match passes; missing clone id, unexpected id, and incomplete=True fail.
    exp_ids = {clone_corr_id("desktop", "open", 1), clone_corr_id("desktop", "open", 2), "orig-run-1"}

    def make_fetcher(pages_list: list[dict[str, Any]]) -> Any:
        it = iter(pages_list)
        return lambda _after: next(it)

    good_pages = [
        {"runs": [{"run_id": clone_corr_id("desktop", "open", 1), "waiting_since_ms": 1}], "more": True},
        {
            "runs": [
                {"run_id": clone_corr_id("desktop", "open", 2), "waiting_since_ms": 2},
                {"run_id": "orig-run-1", "waiting_since_ms": 3},
            ],
            "more": False,
        },
    ]
    seen_ok, n_pages = collect_and_verify_open_runs(make_fetcher(good_pages), exp_ids, "self-test-ok")
    assert set(seen_ok) == exp_ids and n_pages == 2

    # Missing clone id
    missing_pages = [
        {"runs": [{"run_id": clone_corr_id("desktop", "open", 1), "waiting_since_ms": 1}, {"run_id": "orig-run-1", "waiting_since_ms": 3}], "more": False}
    ]
    try:
        collect_and_verify_open_runs(make_fetcher(missing_pages), exp_ids, "self-test-missing")
        raise AssertionError("expected missing clone id to fail")
    except RuntimeError:
        pass

    # Unexpected id
    unexpected_pages = [
        {
            "runs": [
                {"run_id": clone_corr_id("desktop", "open", 1), "waiting_since_ms": 1},
                {"run_id": clone_corr_id("desktop", "open", 2), "waiting_since_ms": 2},
                {"run_id": "orig-run-1", "waiting_since_ms": 3},
                {"run_id": "unexpected-run-9", "waiting_since_ms": 4},
            ],
            "more": False,
        }
    ]
    try:
        collect_and_verify_open_runs(make_fetcher(unexpected_pages), exp_ids, "self-test-unexpected")
        raise AssertionError("expected unexpected id to fail")
    except RuntimeError:
        pass

    # Incomplete answer
    incomplete_pages = [
        {
            "runs": [
                {"run_id": clone_corr_id("desktop", "open", 1), "waiting_since_ms": 1},
                {"run_id": clone_corr_id("desktop", "open", 2), "waiting_since_ms": 2},
                {"run_id": "orig-run-1", "waiting_since_ms": 3},
            ],
            "more": False,
            "incomplete": True,
        }
    ]
    try:
        collect_and_verify_open_runs(make_fetcher(incomplete_pages), exp_ids, "self-test-incomplete")
        raise AssertionError("expected incomplete=True answer to fail")
    except RuntimeError:
        pass

    # 5) Directive-to-bookmark check on uncompressed + compressed data, and failure on decode errors.
    open_row_plain = {
        "wi_id": old_wi,
        "status": "Running",
        "sub_status": "Suspended",
        "parent_id": None,
        "data": sample_state,
        "algo": "None",
        "bookmark_ids": [old_bm],
    }
    open_row_gzip = {
        "wi_id": short_wi,
        "status": "Running",
        "sub_status": "Suspended",
        "parent_id": None,
        "data": encode_workflow_data(short_state, "GZip"),
        "algo": "GZip",
        "bookmark_ids": [short_bm],
    }
    verify_open_rows_directive_bookmarks([open_row_plain, open_row_gzip], {old_wi, short_wi}, "self-test-open")

    # Compressed row with missing bookmark row in Elsa.Bookmarks -> must fail!
    bad_gzip_bm = dict(open_row_gzip, bookmark_ids=[])
    try:
        verify_open_rows_directive_bookmarks([bad_gzip_bm], {short_wi}, "self-test-gzip-no-bm")
        raise AssertionError("expected compressed row without bookmark row to fail")
    except RuntimeError:
        pass

    # Corrupt compressed data -> must fail, never skip!
    corrupt_gzip = dict(open_row_gzip, data="not-valid-base64-gzip!!!")
    try:
        verify_open_rows_directive_bookmarks([corrupt_gzip], {short_wi}, "self-test-corrupt-gzip")
        raise AssertionError("expected corrupt GZip row to fail")
    except RuntimeError:
        pass

    # Unknown compression algorithm -> must fail, never skip!
    unknown_algo = dict(open_row_gzip, algo="Zstd")
    try:
        verify_open_rows_directive_bookmarks([unknown_algo], {short_wi}, "self-test-unknown-algo")
        raise AssertionError("expected unknown compression algorithm to fail")
    except RuntimeError:
        pass

    # 6) Public CI error redaction (Point 7): pool, operation, and exit status only,
    #    never database error text or raw rows.
    from unittest import mock

    secret_db_err = "FATAL: SECRET_DB_ERROR_TOKEN_999 detail=(SECRET_ROW_DATA_999)"
    fake_fail = subprocess.CompletedProcess(["psql"], 2, stdout="SECRET_STDOUT_999", stderr=secret_db_err)
    with mock.patch.object(subprocess, "run", return_value=fake_fail):
        try:
            run_psql("proj", Path("/tmp"), repo_root, "desktop", "SELECT 1;")
            raise AssertionError("expected run_psql to raise RuntimeError")
        except RuntimeError as exc:
            msg = str(exc)
            assert "desktop" in msg and "2" in msg, f"missing pool/exit in run_psql error: {msg!r}"
            assert "SECRET_DB_ERROR_TOKEN_999" not in msg and "SECRET_ROW_DATA_999" not in msg and "SECRET_STDOUT_999" not in msg, (
                f"run_psql leaked DB error text: {msg!r}"
            )

    ok_health = subprocess.CompletedProcess(["curl"], 0, stdout='{"ready":true}', stderr="")
    bad_stuck = subprocess.CompletedProcess(
        ["bash"], 3, stdout="SECRET_STUCK_OUT_888", stderr="SECRET_STUCK_ERR_888"
    )
    with mock.patch.object(subprocess, "run", side_effect=[ok_health, ok_health, bad_stuck]):
        try:
            check_pool_health_and_scripts("desktop", "proj", Path("/tmp"), repo_root, "self-test")
            raise AssertionError("expected stuck-runs failure to raise RuntimeError")
        except RuntimeError as exc:
            msg = str(exc)
            assert "desktop" in msg and "stuck" in msg and "3" in msg, f"missing pool/op/exit: {msg!r}"
            assert "SECRET_STUCK_OUT_888" not in msg and "SECRET_STUCK_ERR_888" not in msg, (
                f"stuck-runs error leaked raw output: {msg!r}"
            )

    ok_stuck = subprocess.CompletedProcess(["bash"], 0, stdout="stuck runs: desktop none\n", stderr="")
    bad_unexp = subprocess.CompletedProcess(
        ["bash"], 4, stdout="SECRET_UNEXP_OUT_777", stderr="SECRET_UNEXP_ERR_777"
    )
    with mock.patch.object(subprocess, "run", side_effect=[ok_health, ok_health, ok_stuck, bad_unexp]):
        try:
            check_pool_health_and_scripts("desktop", "proj", Path("/tmp"), repo_root, "self-test")
            raise AssertionError("expected unexpected-runs failure to raise RuntimeError")
        except RuntimeError as exc:
            msg = str(exc)
            assert "desktop" in msg and "unexpected" in msg and "4" in msg, f"missing pool/op/exit: {msg!r}"
            assert "SECRET_UNEXP_OUT_777" not in msg and "SECRET_UNEXP_ERR_777" not in msg, (
                f"unexpected-runs error leaked raw output: {msg!r}"
            )

    # 6b) Template extraction & lookup error redaction (P11): counts and step names only, never IDs.
    try:
        extract_template_ids(
            {"Id": "SEC_WI", "CorrelationId": "11111111-2222-4333-8444-555555555555"},
            [], [], [], expected_open=False,
        )
        raise AssertionError("expected short wi_id to fail")
    except RuntimeError as exc:
        assert "SEC_WI" not in str(exc), f"wi_id leaked in error: {exc!r}"

    try:
        extract_template_ids(
            {"Id": "a1b2c3d4e5f60708", "CorrelationId": "SEC_CORR"},
            [], [], [], expected_open=False,
        )
        raise AssertionError("expected short corr_id to fail")
    except RuntimeError as exc:
        assert "SEC_CORR" not in str(exc), f"corr_id leaked in error: {exc!r}"

    bad_dir_state = json.dumps(
        {
            "id": "a1b2c3d4e5f60708",
            "bookmarks": [{"id": "bm-present-11111", "activityInstanceId": "act-present-1111"}],
            "activityExecutionContexts": [{"id": "act-present-1111"}],
            "properties": {
                "Tamma:BrainCell:Directive": json.dumps({"kind": "execute", "bookmarkId": "SECRET_BM_MISSING_99"})
            },
        }
    )
    try:
        extract_template_ids(
            {
                "Id": "a1b2c3d4e5f60708",
                "CorrelationId": "11111111-2222-4333-8444-555555555555",
                "Status": "Running",
                "SubStatus": "Suspended",
                "DataCompressionAlgorithm": "None",
                "Data": bad_dir_state,
            },
            [{"Id": "bm-present-11111", "ActivityInstanceId": "act-present-1111"}],
            [{"Id": "act-present-1111"}],
            [{"ActivityInstanceId": "act-present-1111"}],
            expected_open=True,
        )
        raise AssertionError("expected missing directive bookmarkId to fail")
    except RuntimeError as exc:
        assert "SECRET_BM_MISSING_99" not in str(exc), f"bookmarkId leaked in error: {exc!r}"

    short_act_state = json.dumps(
        {
            "id": "a1b2c3d4e5f60708",
            "bookmarks": [{"id": "bm-present-22222", "activityInstanceId": "SEC_ACT"}],
            "activityExecutionContexts": [{"id": "SEC_ACT"}],
            "properties": {
                "Tamma:BrainCell:Directive": json.dumps({"kind": "execute", "bookmarkId": "bm-present-22222"})
            },
        }
    )
    try:
        extract_template_ids(
            {
                "Id": "a1b2c3d4e5f60708",
                "CorrelationId": "11111111-2222-4333-8444-555555555555",
                "Status": "Running",
                "SubStatus": "Suspended",
                "DataCompressionAlgorithm": "None",
                "Data": short_act_state,
            },
            [{"Id": "bm-present-22222", "ActivityInstanceId": "SEC_ACT"}],
            [{"Id": "SEC_ACT"}],
            [{"ActivityInstanceId": "SEC_ACT"}],
            expected_open=True,
        )
        raise AssertionError("expected short activity ID to fail")
    except RuntimeError as exc:
        assert "SEC_ACT" not in str(exc), f"short activity ID leaked in error: {exc!r}"

    overlap_state = json.dumps(
        {
            "id": "a1b2c3d4e5f60708",
            "bookmarks": [{"id": "bm-present-33333", "activityInstanceId": "SECRET_OVERLAP_1"}],
            "activityExecutionContexts": [{"id": "SECRET_OVERLAP_1"}, {"id": "SECRET_OVERLAP_1_EXTRA"}],
            "properties": {
                "Tamma:BrainCell:Directive": json.dumps({"kind": "execute", "bookmarkId": "bm-present-33333"})
            },
        }
    )
    try:
        extract_template_ids(
            {
                "Id": "a1b2c3d4e5f60708",
                "CorrelationId": "11111111-2222-4333-8444-555555555555",
                "Status": "Running",
                "SubStatus": "Suspended",
                "DataCompressionAlgorithm": "None",
                "Data": overlap_state,
            },
            [{"Id": "bm-present-33333", "ActivityInstanceId": "SECRET_OVERLAP_1"}],
            [{"Id": "SECRET_OVERLAP_1"}, {"Id": "SECRET_OVERLAP_1_EXTRA"}],
            [{"ActivityInstanceId": "SECRET_OVERLAP_1"}],
            expected_open=True,
        )
        raise AssertionError("expected overlapping template IDs to fail")
    except RuntimeError as exc:
        assert "SECRET_OVERLAP_1" not in str(exc), f"overlapping ID leaked in error: {exc!r}"

    empty_bundle = subprocess.CompletedProcess(["psql"], 0, stdout='{"wi":null,"bookmarks":[],"activities":[],"logs":[]}', stderr="")
    with mock.patch.object(subprocess, "run", return_value=empty_bundle):
        try:
            fetch_template_bundle("proj", Path("/tmp"), repo_root, "desktop", "SECRET_CORR_LOOKUP_99")
            raise AssertionError("expected missing template bundle to fail")
        except RuntimeError as exc:
            assert "SECRET_CORR_LOOKUP_99" not in str(exc), f"correlation ID leaked in error: {exc!r}"

    # 7) /v1/workflows/active validation (Point 11): no duplicates, no id outside originals|clones,
    #    respecting the 50-run limit.
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import driver  # type: ignore

    # Every stage the driver reports must use a document kind the protocol knows.
    for stage in ("plan", "implement", "verify", "sync", "review", "accept"):
        driver.receipt_for_cycle_stage(stage)
    for stage in ("push", "open_pull_request", "merge"):
        done = driver.receipt_for_cycle_stage(stage)
        assert (done["action_key"], done["action_outcome"]) == (stage, "done"), stage

    orig_set = {"orig-1", "orig-2"}
    clone_set_small = {clone_corr_id("desktop", "open", i) for i in range(1, 4)}
    allowed_small = orig_set | clone_set_small
    driver.verify_active_runs(
        {"runs": [{"run_id": rid} for rid in sorted(allowed_small)]},
        orig_set,
        allowed_small,
        "self-test-active-small",
    )

    clone_set_large = {clone_corr_id("desktop", "open", i) for i in range(1, 60)}
    allowed_large = orig_set | clone_set_large
    capped_runs = [{"run_id": rid} for rid in sorted(orig_set)] + [
        {"run_id": rid} for rid in sorted(clone_set_large)[:48]
    ]
    driver.verify_active_runs(
        {"runs": capped_runs, "more": True},
        orig_set,
        allowed_large,
        "self-test-active-capped-50",
    )

    # Duplicate id must fail
    try:
        driver.verify_active_runs(
            {"runs": [{"run_id": "orig-1"}, {"run_id": "orig-1"}, {"run_id": "orig-2"}]},
            orig_set,
            allowed_small,
            "self-test-active-dup",
        )
        raise AssertionError("expected duplicate run_id in /active to fail")
    except RuntimeError:
        pass

    # Unexpected id outside originals | clones must fail
    try:
        driver.verify_active_runs(
            {"runs": [{"run_id": "orig-1"}, {"run_id": "orig-2"}, {"run_id": "stranger-99"}]},
            orig_set,
            allowed_small,
            "self-test-active-unexpected",
        )
        raise AssertionError("expected unexpected run_id in /active to fail")
    except RuntimeError:
        pass

    # Exceeding 50-run limit must fail
    try:
        too_many = [{"run_id": rid} for rid in sorted(orig_set)] + [
            {"run_id": rid} for rid in sorted(clone_set_large)[:49]
        ]
        driver.verify_active_runs(
            {"runs": too_many, "more": True},
            orig_set,
            allowed_large,
            "self-test-active-over-50",
        )
        raise AssertionError("expected >50 runs in /active to fail")
    except RuntimeError:
        pass

    # Missing original id must fail
    try:
        driver.verify_active_runs(
            {
                "runs": [{"run_id": "orig-1"}] + [{"run_id": rid} for rid in sorted(clone_set_large)[:49]],
                "more": True,
            },
            orig_set,
            allowed_large,
            "self-test-active-missing-orig",
        )
        raise AssertionError("expected missing original run_id in /active to fail")
    except RuntimeError as exc:
        assert "missing 1 expected original" in str(exc), exc

    # A full list may leave out an aged original, and only when it says `more`.
    one_left_out = [{"run_id": "orig-1"}] + [{"run_id": rid} for rid in sorted(clone_set_large)[:49]]
    driver.verify_active_runs(
        {"runs": one_left_out, "more": True},
        orig_set,
        allowed_large,
        "self-test-active-aged",
        aged_orig=frozenset({"orig-2"}),
    )
    for name, answer, allowed, aged in (
        ("full list without more", {"runs": one_left_out}, allowed_large, {"orig-2"}),
        ("another original left out", {"runs": one_left_out, "more": True}, allowed_large, {"orig-1"}),
        ("short list", {"runs": [{"run_id": "orig-1"}], "more": True}, {"orig-1", "orig-2"}, {"orig-2"}),
    ):
        try:
            driver.verify_active_runs(
                answer, orig_set, allowed, "self-test-active-aged", aged_orig=frozenset(aged)
            )
        except RuntimeError:
            continue
        raise AssertionError(f"expected /active to fail: {name}")

    # 7b) Q12: driver.py (696, 749) and seed.py (1387) failure messages use fixed text, never actual values.
    class _FakeClient:
        def __init__(self, responses: list[tuple[int, dict[str, Any]]]) -> None:
            self._responses = list(responses)

        def request(self, *_args: Any, **_kwargs: Any) -> tuple[int, dict[str, Any], dict[str, Any]]:
            st, body = self._responses.pop(0)
            return st, {}, body

    with tempfile.TemporaryDirectory(prefix="rehearsal-q12-") as q12_tmp:
        st_path = Path(q12_tmp) / "runs.json"
        st_path.write_text(
            json.dumps(
                {
                    "timer_run": {"run_token": "tok-t", "wait_id": "expected-wait-id"},
                    "finished_run": {
                        "run_id": "expected-run-id",
                        "ending_run_token": "tok-f",
                        "pre_move_events": [],
                    },
                }
            ),
            encoding="utf-8",
        )
        fake_timer = _FakeClient(
            [
                (
                    200,
                    {
                        "events": [
                            {"kind": "run.human_wait_expired", "wait_id": "SECRET_WAIT_ID_Q12", "at_ms": 2000},
                            {"kind": "run.finished", "outcome": "halted", "reason_code": "wait_expired", "at_ms": 2001},
                        ]
                    },
                )
            ]
        )
        with mock.patch.object(driver, "build_clients", return_value={"desktop": fake_timer}):
            try:
                driver.cmd_verify_timer("http://127.0.0.1:1", Path(q12_tmp), st_path, 1000)
                raise AssertionError("expected wait_id mismatch to fail")
            except RuntimeError as exc:
                assert "SECRET_WAIT_ID_Q12" not in str(exc), f"driver.py:696 leaked wait_id: {exc!r}"

        fake_fin = _FakeClient([(200, {"run_id": "SECRET_RUN_ID_Q12", "events": []})])
        with mock.patch.object(driver, "build_clients", return_value={"desktop": fake_fin}):
            try:
                driver.cmd_verify_finished_cell("http://127.0.0.1:1", Path(q12_tmp), st_path)
                raise AssertionError("expected run_id mismatch to fail")
            except RuntimeError as exc:
                assert "SECRET_RUN_ID_Q12" not in str(exc), f"driver.py:749 leaked run_id: {exc!r}"

        # 7c) R10: driver.py:699,703,708 (at_ms, outcome, reason_code) and seed.py:865 (status/sub_status)
        #     must never print raw response or DB values.
        for bad_ev, secret in [
            (
                [
                    {"kind": "run.human_wait_expired", "wait_id": "expected-wait-id", "at_ms": "SECRET_EXP_AT_R10"},
                    {"kind": "run.finished", "outcome": "halted", "reason_code": "wait_expired", "at_ms": 2001},
                ],
                "SECRET_EXP_AT_R10",
            ),
            (
                [
                    {"kind": "run.human_wait_expired", "wait_id": "expected-wait-id", "at_ms": 2000},
                    {"kind": "run.finished", "outcome": "SECRET_OUTCOME_R10", "reason_code": "SECRET_REASON_R10", "at_ms": 2001},
                ],
                "SECRET_OUTCOME_R10",
            ),
            (
                [
                    {"kind": "run.human_wait_expired", "wait_id": "expected-wait-id", "at_ms": 2000},
                    {"kind": "run.finished", "outcome": "halted", "reason_code": "wait_expired", "at_ms": "SECRET_FIN_AT_R10"},
                ],
                "SECRET_FIN_AT_R10",
            ),
        ]:
            fake_r10 = _FakeClient([(200, {"events": bad_ev})])
            with mock.patch.object(driver, "build_clients", return_value={"desktop": fake_r10}):
                try:
                    driver.cmd_verify_timer("http://127.0.0.1:1", Path(q12_tmp), st_path, 1000)
                    raise AssertionError(f"expected timer check to fail for {secret}")
                except RuntimeError as exc:
                    assert secret not in str(exc), f"driver.py leaked {secret}: {exc!r}"
                    assert "SECRET_REASON_R10" not in str(exc), f"driver.py leaked reason_code: {exc!r}"

    try:
        verify_open_rows_directive_bookmarks(
            [
                {
                    "wi_id": "aaaaaaaaaaaa1111",
                    "status": "SECRET_STATUS_R10",
                    "sub_status": "SECRET_SUBSTATUS_R10",
                    "parent_id": None,
                    "algo": "None",
                    "data": "{}",
                    "bookmark_ids": [],
                }
            ],
            {"aaaaaaaaaaaa1111"},
            "self-test-r10-status",
        )
        raise AssertionError("expected bad status/sub_status to fail")
    except RuntimeError as exc:
        assert "SECRET_STATUS_R10" not in str(exc) and "SECRET_SUBSTATUS_R10" not in str(exc), (
            f"seed.py:865 leaked status/sub_status: {exc!r}"
        )

    # 7d) M9: sentinel tests over all response/DB/store failure paths in seed.py and driver.py.
    for fn, args, sentinel in [
        (decode_workflow_data, ("{}", "SECRET_ALGO_DEC_M9"), "SECRET_ALGO_DEC_M9"),
        (encode_workflow_data, ("{}", "SECRET_ALGO_ENC_M9"), "SECRET_ALGO_ENC_M9"),
        (check_health_payload, ("desktop-cell-1", {"ready": "SECRET_READY_M9"}, "after-move"), "SECRET_READY_M9"),
        (
            collect_and_verify_open_runs,
            (lambda _c: {"incomplete": "SECRET_OPEN_INC_M9", "runs": []}, {"r1"}, "self-test-m9-open"),
            "SECRET_OPEN_INC_M9",
        ),
        (
            extract_template_ids,
            (
                {
                    "Id": "aaaaaaaaaaaa1111",
                    "CorrelationId": "bbbbbbbbbbbb2222",
                    "ParentWorkflowInstanceId": None,
                    "DataCompressionAlgorithm": "None",
                    "Data": "{}",
                    "Status": "SECRET_OPEN_ST_M9",
                    "SubStatus": "SECRET_OPEN_SUB_M9",
                },
                [],
                [],
                [],
                True,
            ),
            "SECRET_OPEN_ST_M9",
        ),
        (
            extract_template_ids,
            (
                {
                    "Id": "aaaaaaaaaaaa1111",
                    "CorrelationId": "bbbbbbbbbbbb2222",
                    "ParentWorkflowInstanceId": None,
                    "DataCompressionAlgorithm": "None",
                    "Data": "{}",
                    "Status": "SECRET_FIN_ST_M9",
                    "SubStatus": "Finished",
                },
                [],
                [],
                [],
                False,
            ),
            "SECRET_FIN_ST_M9",
        ),
        (
            driver.assert_pool_closed,
            ("self-test-m9-hdr", 503, {"retry-after": "SECRET_HDR_M9"}, {"code": "CELL.UNAVAILABLE", "retry_after_ms": 1000}, 50.0),
            "SECRET_HDR_M9",
        ),
        (
            driver.verify_seed_finished_events,
            ({"events": [{"kind": "run.finished", "outcome": "SECRET_SEED_OUT_M9"}]},),
            "SECRET_SEED_OUT_M9",
        ),
        (
            driver.verify_active_runs,
            ({"incomplete": "SECRET_ACT_INC_M9", "runs": []}, {"r1"}, {"r1"}, "self-test-m9-act"),
            "SECRET_ACT_INC_M9",
        ),
    ]:
        try:
            fn(*args)
            raise AssertionError(f"M9: expected {fn.__name__} to fail for {sentinel}")
        except RuntimeError as exc:
            assert sentinel not in str(exc), f"M9: {fn.__name__} leaked {sentinel}: {exc!r}"
            assert "SECRET_OPEN_SUB_M9" not in str(exc), f"M9: leaked SubStatus: {exc!r}"

    # M9: verify_built_store schema/target/channel/seq sentinels
    with tempfile.TemporaryDirectory(prefix="rehearsal-m9-store-") as m9s_tmp:
        m9s_dir = Path(m9s_tmp)
        (m9s_dir / "production").mkdir()
        pad = "x" * MIN_ENVELOPE_BYTES

        def _b64u_json(obj: dict[str, Any]) -> str:
            return base64.urlsafe_b64encode(json.dumps(obj).encode("utf-8")).decode("ascii").rstrip("=")

        for env_obj, sentinel in [
            ({"schema": "SECRET_ENV_SCHEMA_M9", "pad": pad}, "SECRET_ENV_SCHEMA_M9"),
            (
                {
                    "schema": "tamma.signed-flow-index.v1",
                    "payload": _b64u_json({"schema": "SECRET_IDX_SCHEMA_M9", "pad": pad}),
                },
                "SECRET_IDX_SCHEMA_M9",
            ),
            (
                {
                    "schema": "tamma.signed-flow-index.v1",
                    "payload": _b64u_json(
                        {
                            "schema": "tamma.flow-index.v1",
                            "target": "SECRET_TGT_M9",
                            "channel": "SECRET_CHAN_M9",
                            "seq": 1,
                            "pad": pad,
                        }
                    ),
                },
                "SECRET_TGT_M9",
            ),
            (
                {
                    "schema": "tamma.signed-flow-index.v1",
                    "payload": _b64u_json(
                        {
                            "schema": "tamma.flow-index.v1",
                            "target": "brain",
                            "channel": "production",
                            "seq": "SECRET_SEQ_M9",
                            "pad": pad,
                        }
                    ),
                },
                "SECRET_SEQ_M9",
            ),
        ]:
            (m9s_dir / "production" / "index.json").write_text(json.dumps(env_obj), encoding="utf-8")
            try:
                verify_built_store(m9s_dir, "production")
                raise AssertionError(f"M9: verify_built_store did not fail for {sentinel}")
            except RuntimeError as exc:
                assert sentinel not in str(exc) and "SECRET_CHAN_M9" not in str(exc), (
                    f"M9: verify_built_store leaked sentinel: {exc!r}"
                )

    # M9: cmd_seed_timer expires_at_ms & cmd_verify_reopened /continue outcome sentinels
    with tempfile.TemporaryDirectory(prefix="rehearsal-m9-") as m9_tmp:
        m9_state = Path(m9_tmp) / "runs.json"
        m9_state.write_text(
            json.dumps(
                {
                    "step_run": {"run_id": "orig-1", "run_token": "t1", "step_seq": 1, "stage_id": "s1"},
                    "human_run": {"run_id": "orig-2", "run_token": "t2", "wait_id": "w1"},
                    "continue_run": {"run_id": "orig-3"},
                    "interrupted_resume_run": {"run_id": "orig-4", "run_token": "t4", "step_seq": 1, "stage_id": "s4"},
                    "fanout_cycle_run": {"run_id": "orig-5"},
                    "nested_subflow_run": {"run_id": "orig-6", "run_token": "t6", "step_seq": 1, "stage_id": "s6", "children": []},
                    "restore_step_run": {"run_id": "orig-7", "run_token": "t7", "step_seq": 1, "stage_id": "s7"},
                    "restore_human_run": {"run_id": "orig-8", "run_token": "t8", "wait_id": "w8"},
                }
            ),
            encoding="utf-8",
        )
        fake_seed_timer = _FakeClient(
            [
                (200, {"run_id": "r-t", "run_token": "tok-t", "directive": {"step_seq": 1, "stage_id": "s1"}}),
                (200, {"run_token": "tok-t2", "decision": {"kind": "await_human", "body": {"expires_at_ms": "SECRET_EXP_MS_M9", "wait_id": "w"}}}),
            ]
        )
        with mock.patch.object(driver, "build_clients", return_value={"desktop": fake_seed_timer}):
            try:
                driver.cmd_seed_timer("http://127.0.0.1:1", Path(m9_tmp), m9_state, 60)
                raise AssertionError("M9: expected cmd_seed_timer to fail on bad expires_at_ms")
            except RuntimeError as exc:
                assert "SECRET_EXP_MS_M9" not in str(exc), f"M9: cmd_seed_timer leaked expires_at_ms: {exc!r}"

        orig_list = [{"run_id": f"orig-{i}"} for i in range(1, 9)]
        fake_reopen_cont = _FakeClient(
            [
                (200, {"runs": orig_list}),
                (200, {"runs": orig_list, "more": False}),
                (200, {"outcome": "SECRET_CONT_OUT_M9"}),
            ]
        )
        with mock.patch.object(driver, "build_clients", return_value={"desktop": fake_reopen_cont}):
            try:
                driver.cmd_verify_reopened("http://127.0.0.1:1", Path(m9_tmp), m9_state, "after-move")
                raise AssertionError("M9: expected /continue unexpected outcome to fail")
            except RuntimeError as exc:
                assert "SECRET_CONT_OUT_M9" not in str(exc), f"M9: /continue leaked outcome: {exc!r}"

        try:
            driver.assert_continue_outcome("[after-move] fanout_cycle /continue", {"outcome": "SECRET_FAN_OUT_M9"})
            raise AssertionError("M9: expected fanout_cycle /continue unexpected outcome to fail")
        except RuntimeError as exc:
            assert "SECRET_FAN_OUT_M9" not in str(exc), f"M9: fanout_cycle /continue leaked outcome: {exc!r}"

    # R5 & R10 (rehearse.sh + ci.yml): NEW2_TAG is valid hex matching invoke-pool-move.sh:49,
    # validated before build, rehearse.sh does not print ${t_st}, and ci.yml runs seed.py self-test.
    import re

    reh_src = (repo_root / "tests/cell-upgrade/rehearse.sh").read_text(encoding="utf-8")
    m_tag = re.search(r'^NEW2_TAG="\$\{NEW2_TAG:-([^}]+)\}"', reh_src, re.M)
    assert m_tag, "NEW2_TAG default not found in rehearse.sh"
    assert re.fullmatch(r"(sha-[0-9a-f]{7,40}|[0-9]+\.[0-9]+\.[0-9]+)", m_tag.group(1)), (
        f"R5: NEW2_TAG default {m_tag.group(1)!r} does not match invoke-pool-move.sh tag regex"
    )
    assert "sha-[0-9a-f]{7,40}" in reh_src, "R5: rehearse.sh does not validate tag form before building"
    assert "status=${t_st}" not in reh_src, "R10: rehearse.sh still prints raw DB status=${t_st}"
    ci_src = (repo_root / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    assert "tests/cell-upgrade/seed.py self-test" in ci_src, "R10: ci.yml does not run seed.py self-test"

    seed_prod_src = Path(__file__).read_text(encoding="utf-8").split("def cmd_self_test", 1)[0]
    assert "workflow_id={entry.get('workflow_id')!r}" not in seed_prod_src, "seed.py:1387 prints actual workflow_id"
    assert "got outcome={cbody.get('outcome')!r}" not in seed_prod_src, "seed.py prints actual cancel outcome"

    # 8) If relay binary provided, test full store build + verification locally!
    if relay_bin:
        with tempfile.TemporaryDirectory(prefix="rehearsal-selftest-") as out_tmp:
            out_dir = Path(out_tmp) / "store"
            with tempfile.TemporaryDirectory(prefix="rehearsal-stage-") as stage_tmp:
                flows_dir, prompts_dir, disabled = stage_synthetic_store_inputs(
                    repo_root / "tests/cell-contract/flows",
                    repo_root / "tests/cell-contract/prompts",
                    Path(stage_tmp),
                )
                cmd = [
                    relay_bin,
                    "build",
                    "--flows",
                    str(flows_dir),
                    "--prompts",
                    str(prompts_dir),
                    "--out",
                    str(out_dir),
                    "--channel",
                    "production",
                    "--max-engine",
                    "28",
                ]
                for fid in disabled:
                    cmd.extend(["--disable", fid])
                proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
                assert proc.stdout.strip(), "empty store key"
            stats = verify_built_store(out_dir, "production")
            print(f"self-test store OK: {stats}")

    # 8b) Verify make_finished_workflow_data round-trips cleanly for None and GZip.
    for algo in ("None", "GZip"):
        orig_json = json.dumps(
            {
                "status": "Running",
                "subStatus": "Suspended",
                "isExecuting": False,
                "bookmarks": [{"id": "bm1", "name": "tamma-brain-step"}],
                "properties": {
                    "Tamma:BrainCell:Directive": json.dumps({"kind": "execute", "stageId": "parts"}),
                    "Tamma:BrainCell:Events": json.dumps([{"seq": 1, "kind": "run.started", "at_ms": 100}]),
                },
            }
        )
        encoded = encode_workflow_data(orig_json, algo)
        fin_encoded = make_finished_workflow_data(encoded, algo, "2026-01-01T00:00:00.000000Z")
        info = inspect_row_consistency(
            "mid",
            {
                "status": "Finished",
                "sub_status": "Finished",
                "finished_at": "2026-01-01 00:00:00+00",
                "data": fin_encoded,
                "algo": algo,
                "bm_count": 0,
            },
        )
        assert info["status"] == "Finished" and info["sub_status"] == "Finished"
        assert info["data_bm_count"] == 0 and info["directive_kind"] == "complete"
        assert info["finished_outcomes"] == ["completed"]

    print("self-test OK")


def make_finished_workflow_data(raw_data: str, algo: str | None, finished_at_iso: str) -> str:
    """
    Update a serialized Elsa WorkflowState so its in-Data state matches a normally
    completed instance (status/subStatus/finishedAt/bookmarks/Directive/Events),
    preserving DataCompressionAlgorithm and Elsa's $values list wrapper if present.
    """
    state = json.loads(decode_workflow_data(raw_data, algo))
    if not isinstance(state, dict):
        raise RuntimeError("make_finished_workflow_data: decoded Data is not a JSON object")
    state["status"] = "Finished"
    state["subStatus"] = "Finished"
    state["finishedAt"] = finished_at_iso
    if "isExecuting" in state:
        state["isExecuting"] = False
    if isinstance(state.get("bookmarks"), dict) and "$values" in state["bookmarks"]:
        state["bookmarks"]["$values"] = []
    else:
        state["bookmarks"] = []

    props = state.setdefault("properties", {})
    if not isinstance(props, dict):
        raise RuntimeError("make_finished_workflow_data: properties is not a JSON object")
    stage_id = "parts"
    old_dir_raw = props.get("Tamma:BrainCell:Directive")
    if isinstance(old_dir_raw, str) and old_dir_raw:
        try:
            old_dir = json.loads(old_dir_raw)
            if isinstance(old_dir, dict) and isinstance(old_dir.get("stageId"), str) and old_dir["stageId"]:
                stage_id = old_dir["stageId"]
        except Exception:
            pass
    props["Tamma:BrainCell:Directive"] = json.dumps(
        {"kind": "complete", "stageId": stage_id, "summary": "Completed."},
        separators=(",", ":"),
    )
    ev_raw = props.get("Tamma:BrainCell:Events")
    evs: list[dict[str, Any]] = []
    if isinstance(ev_raw, str) and ev_raw:
        parsed_evs = json.loads(ev_raw)
        if isinstance(parsed_evs, list):
            evs = [e for e in parsed_evs if isinstance(e, dict)]
    next_seq = max((int(e.get("seq", 0)) for e in evs), default=0) + 1
    evs.append(
        {
            "seq": next_seq,
            "kind": "run.finished",
            "at_ms": int(os.environ.get("REHEARSAL_NOW_MS", "1700000000000")),
            "stage_id": stage_id,
            "outcome": "completed",
        }
    )
    props["Tamma:BrainCell:Events"] = json.dumps(evs, separators=(",", ":"))
    if isinstance(state.get("output"), dict):
        state["output"]["outcome"] = "completed"
    return encode_workflow_data(json.dumps(state, separators=(",", ":")), algo)


def read_3level_rows(
    proj: str, work_dir: Path, repo_root: Path, root_run_id: str
) -> dict[str, dict[str, Any]]:
    """Fetch root (tree-root), mid (tree-mid), and leaf (contract-part) rows with bookmark counts."""
    q_root = sql_quote(root_run_id)
    sql = f"""
    SELECT COALESCE(json_agg(row_to_json(x)), '[]'::json)::text FROM (
      SELECT
        w."Id" AS wi_id,
        w."DefinitionId" AS def_id,
        w."ParentWorkflowInstanceId" AS parent_id,
        w."Status" AS status,
        w."SubStatus" AS sub_status,
        w."FinishedAt"::text AS finished_at,
        w."Data" AS data,
        w."DataCompressionAlgorithm" AS algo,
        (SELECT COUNT(*) FROM "Elsa"."Bookmarks" b WHERE b."WorkflowInstanceId" = w."Id")::int AS bm_count
      FROM "Elsa"."WorkflowInstances" w
      WHERE w."CorrelationId" = {q_root}
    ) x;
    """
    rows = json.loads(run_psql(proj, work_dir, repo_root, "desktop", sql, operation="read-3level"))
    by_role: dict[str, list[dict[str, Any]]] = {"root": [], "mid": [], "leaf": []}
    for r in rows:
        def_id = r.get("def_id")
        is_root = r.get("parent_id") is None
        if def_id == "tree-root" and is_root:
            by_role["root"].append(r)
        elif def_id == "tree-mid" and not is_root:
            by_role["mid"].append(r)
        elif def_id == "contract-part" and not is_root:
            by_role["leaf"].append(r)
    for role in ("root", "mid", "leaf"):
        if len(by_role[role]) != 1:
            raise RuntimeError(
                f"[case (e)] expected 1 {role} row in cancel_3level_run, got {len(by_role[role])}"
            )
    return {role: by_role[role][0] for role in ("root", "mid", "leaf")}


def inspect_row_consistency(role: str, row: dict[str, Any]) -> dict[str, Any]:
    """Decode Data and return both column and Data state for consistency assertions."""
    state = json.loads(decode_workflow_data(row["data"], row.get("algo")))
    props = state.get("properties") or {}
    dir_raw = props.get("Tamma:BrainCell:Directive")
    directive = json.loads(dir_raw) if isinstance(dir_raw, str) and dir_raw else {}
    ev_raw = props.get("Tamma:BrainCell:Events")
    events = json.loads(ev_raw) if isinstance(ev_raw, str) and ev_raw else []
    fin_outcomes = [
        e.get("outcome")
        for e in events
        if isinstance(e, dict) and e.get("kind") == "run.finished"
    ]
    data_bms = _unwrap_elsa_list(state.get("bookmarks"))
    col_st = row.get("status")
    col_sub = row.get("sub_status")
    data_st = state.get("status")
    data_sub = state.get("subStatus")
    if col_st != data_st or col_sub != data_sub:
        raise RuntimeError(
            f"[case (e)] {role} column/Data mismatch: col={col_st}/{col_sub} data={data_st}/{data_sub}"
        )
    return {
        "status": col_st,
        "sub_status": col_sub,
        "finished_at": row.get("finished_at"),
        "data_finished_at": state.get("finishedAt"),
        "bm_count": int(row.get("bm_count", 0)),
        "data_bm_count": len(data_bms),
        "directive_kind": directive.get("kind") if isinstance(directive, dict) else None,
        "finished_outcomes": fin_outcomes,
    }


def cmd_mark_3level_mid_finished(
    proj: str, work_dir: Path, repo_root: Path, runs_json: Path
) -> None:
    """
    Prepare case (e): mark tree-mid Finished consistently across both PostgreSQL
    columns and serialized WorkflowState Data (handling compression) and delete its
    bookmarks, then read back all 3 rows (root, mid, leaf) and verify both halves agree.
    """
    runs = json.loads(runs_json.read_text(encoding="utf-8"))
    root_run_id = runs["cancel_3level_run"]["run_id"]
    before = read_3level_rows(proj, work_dir, repo_root, root_run_id)
    for role in ("root", "mid", "leaf"):
        info = inspect_row_consistency(role, before[role])
        if info["status"] != "Running" or info["bm_count"] < 1:
            raise RuntimeError(
                f"[case (e) pre-setup] {role} not Running with bookmark (status={info['status']} bm={info['bm_count']})"
            )

    mid = before["mid"]
    ts_iso = run_psql(
        proj, work_dir, repo_root, "desktop",
        "SELECT to_char(NOW() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"');",
        operation="now-iso",
    )
    new_data = make_finished_workflow_data(mid["data"], mid.get("algo"), ts_iso)
    q_mid_id = sql_quote(mid["wi_id"])
    q_ts = sql_quote(ts_iso)
    q_data = sql_quote(new_data)
    upd_sql = f"""
    BEGIN;
    WITH upd AS (
      UPDATE "Elsa"."WorkflowInstances"
      SET "Status" = 'Finished',
          "SubStatus" = 'Finished',
          "FinishedAt" = {q_ts}::timestamptz,
          "IsExecuting" = FALSE,
          "Data" = {q_data}
      WHERE "Id" = {q_mid_id}
      RETURNING "Id"
    ),
    del_bm AS (
      DELETE FROM "Elsa"."Bookmarks"
      WHERE "WorkflowInstanceId" = {q_mid_id}
      RETURNING "Id"
    )
    SELECT (SELECT COUNT(*) FROM upd) || '|' || (SELECT COUNT(*) FROM del_bm);
    COMMIT;
    """
    res = run_psql(proj, work_dir, repo_root, "desktop", upd_sql, operation="mark-3level-mid")
    parts = res.splitlines()[-1].split("|")
    if len(parts) != 2 or parts[0] != "1" or int(parts[1]) < 1:
        raise RuntimeError(
            f"[case (e) setup] unexpected row counts updating tree-mid (updated={parts[0] if parts else '?'} bm_deleted={parts[1] if len(parts) > 1 else '?'})"
        )

    after = read_3level_rows(proj, work_dir, repo_root, root_run_id)
    r_info = inspect_row_consistency("root", after["root"])
    m_info = inspect_row_consistency("mid", after["mid"])
    l_info = inspect_row_consistency("leaf", after["leaf"])
    if r_info["status"] != "Running" or r_info["bm_count"] < 1 or r_info["data_bm_count"] < 1:
        raise RuntimeError(f"[case (e) read-back] root not Running (status={r_info['status']} bm={r_info['bm_count']})")
    if (
        m_info["status"] != "Finished"
        or m_info["sub_status"] != "Finished"
        or not m_info["finished_at"]
        or not m_info["data_finished_at"]
        or m_info["bm_count"] != 0
        or m_info["data_bm_count"] != 0
        or m_info["directive_kind"] != "complete"
        or m_info["finished_outcomes"] != ["completed"]
    ):
        raise RuntimeError(
            f"[case (e) read-back] mid not consistently Finished "
            f"(status={m_info['status']}/{m_info['sub_status']} bm={m_info['bm_count']}/{m_info['data_bm_count']} dir={m_info['directive_kind']})"
        )
    if l_info["status"] != "Running" or l_info["bm_count"] < 1 or l_info["data_bm_count"] < 1:
        raise RuntimeError(f"[case (e) read-back] leaf not Running (status={l_info['status']} bm={l_info['bm_count']})")
    print(
        f">>> [case (e) setup] verified both columns & Data: "
        f"root={r_info['status']}/{r_info['sub_status']}(bm={r_info['bm_count']}), "
        f"mid={m_info['status']}/{m_info['sub_status']}(bm=0,dir=complete,outcomes={m_info['finished_outcomes']}), "
        f"leaf={l_info['status']}/{l_info['sub_status']}(bm={l_info['bm_count']})"
    )


def cmd_verify_3level_after_cancel(
    proj: str, work_dir: Path, repo_root: Path, runs_json: Path
) -> None:
    """
    After explicit cancel of cancel_3level_run, assert both columns & Data:
    - root: Finished/Cancelled, 0 bookmarks
    - mid: UNCHANGED Finished/Finished, 0 bookmarks, directive=complete, outcome=completed (never cancelled)
    - leaf: Finished/Cancelled, 0 bookmarks, 1 run.finished event with outcome=cancelled
    """
    runs = json.loads(runs_json.read_text(encoding="utf-8"))
    root_run_id = runs["cancel_3level_run"]["run_id"]
    rows = read_3level_rows(proj, work_dir, repo_root, root_run_id)
    r_info = inspect_row_consistency("root", rows["root"])
    m_info = inspect_row_consistency("mid", rows["mid"])
    l_info = inspect_row_consistency("leaf", rows["leaf"])

    if r_info["status"] != "Finished" or r_info["sub_status"] != "Cancelled" or r_info["bm_count"] != 0:
        raise RuntimeError(
            f"[case (e) post-cancel] root not Finished/Cancelled (status={r_info['status']}/{r_info['sub_status']} bm={r_info['bm_count']})"
        )
    if (
        m_info["status"] != "Finished"
        or m_info["sub_status"] != "Finished"
        or m_info["bm_count"] != 0
        or m_info["directive_kind"] != "complete"
        or m_info["finished_outcomes"] != ["completed"]
    ):
        raise RuntimeError(
            f"[case (e) post-cancel] mid was altered by cancel "
            f"(status={m_info['status']}/{m_info['sub_status']} bm={m_info['bm_count']} dir={m_info['directive_kind']} outcomes={m_info['finished_outcomes']})"
        )
    if (
        l_info["status"] != "Finished"
        or l_info["sub_status"] != "Cancelled"
        or l_info["bm_count"] != 0
        or l_info["finished_outcomes"] != ["cancelled"]
    ):
        raise RuntimeError(
            f"[case (e) post-cancel] leaf not Finished/Cancelled with 1 cancelled event "
            f"(status={l_info['status']}/{l_info['sub_status']} bm={l_info['bm_count']} outcomes={l_info['finished_outcomes']})"
        )
    print(
        f">>> [case (e) post-cancel] verified both columns & Data: "
        f"root={r_info['status']}/{r_info['sub_status']}(bm=0), "
        f"mid={m_info['status']}/{m_info['sub_status']}(bm=0,dir=complete,outcomes={m_info['finished_outcomes']}), "
        f"leaf={l_info['status']}/{l_info['sub_status']}(bm=0,outcomes={l_info['finished_outcomes']})"
    )


def main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit(
            "usage: seed.py <build-store|seed-runs|verify-after-move|mark-3level-mid-finished|verify-3level-after-cancel|self-test> ..."
        )
    cmd = sys.argv[1]
    if cmd == "build-store":
        cmd_build_store(
            sys.argv[2],
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            Path(sys.argv[5]),
            sys.argv[6],
            int(sys.argv[7]),
        )
    elif cmd == "seed-runs":
        cmd_seed_runs(
            sys.argv[2],
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            Path(sys.argv[5]),
            Path(sys.argv[6]),
        )
    elif cmd == "verify-after-move":
        cmd_verify_after_move(
            sys.argv[2],
            sys.argv[3],
            Path(sys.argv[4]),
            Path(sys.argv[5]),
            sys.argv[6],
            Path(sys.argv[7]),
            Path(sys.argv[8]),
            Path(sys.argv[9]),
        )
    elif cmd == "mark-3level-mid-finished":
        cmd_mark_3level_mid_finished(
            sys.argv[2],
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            Path(sys.argv[5]),
        )
    elif cmd == "verify-3level-after-cancel":
        cmd_verify_3level_after_cancel(
            sys.argv[2],
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            Path(sys.argv[5]),
        )
    elif cmd == "self-test":
        cmd_self_test(
            Path(sys.argv[2]) if len(sys.argv) > 2 else Path(__file__).resolve().parents[2],
            sys.argv[3] if len(sys.argv) > 3 else None,
        )
    else:
        raise SystemExit(f"unknown command: {cmd}")


if __name__ == "__main__":
    main()
