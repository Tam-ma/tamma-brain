#!/usr/bin/env python3
"""
Production-size flow store and bulk run seeding/verification for
tests/cell-upgrade/rehearse.sh.

1. build-store: builds a signed flow store at run time from the existing
   contract flows/prompts plus generated made-up flows (most switched off)
   and prompts, asserting >= 125 flows, >= 406 prompts, and envelope >= 250 KiB.
2. seed-runs: clones real driver-created finished and open root runs in bulk
   SQL on both pools (desktop + saas) before the first move, replacing all
   instance/correlation/bookmark/activity/log IDs consistently across every
   column and serialized payload (handling DataCompressionAlgorithm), checks
   cell health (ready + ambiguous_runs=0), stuck runs = none, unexpected runs
   = none, and saves a full-table pre-move snapshot.
3. verify-after-move: checks cell health, stuck runs = none, unexpected runs
   = none, compares every row of every cloned run across all four Elsa tables
   before vs after the move, and verifies a sample of >= 5 cloned open runs
   end to end through the gateway via /v1/workflows/open + /v1/workflows/open/cancel.
   (SQL-cloned runs do not have gateway-sealed run tokens or Redis heads, which
   only /v1/workflows/start creates, so /next-step, /respond, /continue, and
   /events cannot be called for them without forging gateway state; /open and
   /open/cancel authenticate by seat + run_id and exercise the full gateway ->
   cell -> Postgres lock/claim-fence/state/bookmark path.)
4. self-test: local unit tests (no Docker required) for store generation,
   SQL cloning text, ID consistency, and GZip DataCompressionAlgorithm handling.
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
from typing import Any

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
    "split-work",
    "contract-part",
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
# 1. Production-size flow store builder & verifier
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

    template_path = base_flows_dir / "hold-notes" / "1.0.0.json"
    template_flow = json.loads(template_path.read_text(encoding="utf-8"))

    disabled_flows = ["research"]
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
        raise RuntimeError(f"unexpected envelope schema: {envelope.get('schema')!r}")
    payload = json.loads(decode_b64u(envelope["payload"]).decode("utf-8"))
    if payload.get("schema") != "tamma.flow-index.v1":
        raise RuntimeError(f"unexpected index schema: {payload.get('schema')!r}")
    if payload.get("target") != "brain" or payload.get("channel") != channel:
        raise RuntimeError(
            f"unexpected target/channel: {payload.get('target')!r}/{payload.get('channel')!r}"
        )
    if payload.get("seq") != 1:
        raise RuntimeError(f"unexpected index seq: {payload.get('seq')!r}")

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
    raise RuntimeError(f"unsupported DataCompressionAlgorithm: {algo!r}")


def encode_workflow_data(text: str, algo: str | None) -> str:
    alg = (algo or "None").strip()
    if alg in ("", "None"):
        return text
    if alg.lower() == "gzip":
        return base64.b64encode(gzip.compress(text.encode("utf-8"))).decode("ascii")
    raise RuntimeError(f"unsupported DataCompressionAlgorithm: {algo!r}")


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
        raise RuntimeError(f"unexpected template WorkflowInstance Id: {wi_id!r}")
    if not isinstance(corr_id, str) or len(corr_id) < MIN_ID_LEN:
        raise RuntimeError(f"unexpected template CorrelationId: {corr_id!r}")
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
            raise RuntimeError(
                f"open template expected Running/Suspended, got {wi.get('Status')}/{wi.get('SubStatus')}"
            )
        if not bookmarks:
            raise RuntimeError("open template has no rows in Elsa.Bookmarks")
    else:
        if wi.get("Status") != "Finished":
            raise RuntimeError(f"finished template expected Finished, got {wi.get('Status')}")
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
                f"open template directive bookmarkId {directive_bm_id!r} not in Elsa.Bookmarks"
            )

    act_ids: list[str] = []
    seen_act: set[str] = set()

    def add_act(val: Any) -> None:
        if isinstance(val, str) and len(val) >= 16 and val not in seen_act:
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
        if len(a) < 16:
            raise RuntimeError(f"template ID unexpectedly short: {a!r}")
        for idx_b, b in enumerate(all_ids):
            if idx_a != idx_b and a in b:
                raise RuntimeError(f"template ID collision/substring overlap: {a!r} in {b!r}")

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
            f"psql ({pool}) failed (exit {proc.returncode}): {proc.stderr.strip()[:400]}"
        )
    return proc.stdout.strip()


def check_pool_health_and_scripts(
    pool: str, proj: str, work_dir: Path, repo_root: Path, phase: str
) -> None:
    """Assert both cells are ready with ambiguous_runs=0, stuck=none, unexpected=none."""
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
        if health.get("ready") is not True or health.get("ambiguous_runs", 0) != 0:
            raise RuntimeError(
                f"[{phase}] {svc} unhealthy: ready={health.get('ready')!r} "
                f"ambiguous_runs={health.get('ambiguous_runs', 0)!r}"
            )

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
            f"[{phase}] stuck-runs check for {pool} failed: rc={stuck.returncode} out={stuck.stdout.strip()!r}"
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
            f"[{phase}] unexpected-runs check for {pool} failed: rc={unexp.returncode} "
            f"out={unexp.stdout.strip()!r} err={unexp.stderr.strip()!r}"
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
        raise RuntimeError(f"template run not found in {pool} DB for correlation {corr_id!r}")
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

    # Verify every cloned open run really has its directive bookmark row in Elsa.Bookmarks.
    bm_verify_sql = f"""
    SELECT COUNT(*) FROM "Elsa"."WorkflowInstances" w
    JOIN (
      SELECT substr(md5({sql_quote(f'clone:wi:{pool}:open:')} || gs), 1, 16) AS wi_id
      FROM generate_series(1, {open_count}) AS gs
    ) ids ON w."Id" = ids.wi_id
    WHERE w."Status" = 'Running'
      AND w."SubStatus" = 'Suspended'
      AND w."ParentWorkflowInstanceId" IS NULL
      AND EXISTS (
        SELECT 1 FROM "Elsa"."Bookmarks" b
        WHERE b."WorkflowInstanceId" = w."Id"
          AND b."Id" = (
            (w."Data"::jsonb -> 'properties' ->> 'Tamma:BrainCell:Directive')::jsonb ->> 'bookmarkId'
          )
      );
    """
    algo = (open_info["algo"] or "None").strip()
    if algo in ("", "None"):
        matched_open = int(run_psql(proj, work_dir, repo_root, pool, bm_verify_sql))
        if matched_open != open_count:
            raise RuntimeError(
                f"[{pool}] only {matched_open}/{open_count} cloned open runs match their Elsa.Bookmarks row"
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
    seed_state_json: Path,
) -> None:
    if pool not in ("desktop", "saas"):
        raise RuntimeError(f"unknown pool: {pool}")
    seed_state = json.loads(seed_state_json.read_text(encoding="utf-8"))
    pstate = seed_state[pool]
    fin_count = int(pstate["fin_count"])
    open_count = int(pstate["open_count"])

    # 1) Cell readiness (ambiguous_runs=0), stuck runs = none, unexpected runs = none.
    check_pool_health_and_scripts(pool, proj, work_dir, repo_root, f"after-move:{pool}")

    # 2) Exact before-vs-after comparison of ALL rows of ALL cloned runs across all 4 Elsa tables.
    after_snap = snapshot_pool(proj, work_dir, repo_root, pool, fin_count, open_count)
    before_snap = pstate["snapshot"]
    if after_snap != before_snap:
        diffs = [
            f"{k}: before={before_snap.get(k)} after={after_snap.get(k)}"
            for k in sorted(set(before_snap) | set(after_snap))
            if before_snap.get(k) != after_snap.get(k)
        ]
        raise RuntimeError(
            f"[after-move:{pool}] cloned rows changed across move: {'; '.join(diffs)}"
        )

    # 3) End-to-end gateway verification of >= 5 sampled cloned open runs.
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

    seen_open: dict[str, dict[str, Any]] = {}
    after_cursor: dict[str, Any] | None = None
    pages = 0
    while True:
        pages += 1
        if pages > 20:
            raise RuntimeError(f"[after-move:{pool}] /v1/workflows/open pagination exceeded 20 pages")
        req_body: dict[str, Any] = {}
        if after_cursor is not None:
            req_body["after"] = after_cursor
        st, _, body = client.request(
            "POST", "/v1/workflows/open", req_body, caps=driver.CAP_BY_RUN_ID, retries=5
        )
        driver.assert_ok(f"[after-move:{pool}] /v1/workflows/open page {pages}", st, body)
        page_runs = body.get("runs", [])
        for r in page_runs:
            if isinstance(r, dict) and isinstance(r.get("run_id"), str):
                seen_open[r["run_id"]] = r
        if not body.get("more"):
            break
        if not page_runs:
            raise RuntimeError(f"[after-move:{pool}] /v1/workflows/open returned more=true with empty page")
        last = page_runs[-1]
        after_cursor = {
            "waiting_since_ms": last["waiting_since_ms"],
            "run_id": last["run_id"],
        }

    if len(seen_open) < open_count:
        raise RuntimeError(
            f"[after-move:{pool}] /v1/workflows/open returned {len(seen_open)} runs, expected >= {open_count}"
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
                f"[after-move:{pool}] sampled run {s['index']} workflow_id={entry.get('workflow_id')!r}, "
                f"want {s['workflow_id']!r}"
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
                f"[after-move:{pool}] /open/cancel sample {s['index']} got outcome={cbody.get('outcome')!r}"
            )

    # Confirm the 5 cancelled samples are now Finished/Cancelled with 0 bookmarks in Postgres,
    # and the remaining cloned open runs remain Running/Suspended with bookmarks intact.
    sample_wi_list = ", ".join(sql_quote(s["wi_id"]) for s in samples)
    post_cancel_sql = f"""
    SELECT json_build_object(
      'cancelled_finished', (
        SELECT COUNT(*) FROM "Elsa"."WorkflowInstances"
        WHERE "Id" IN ({sample_wi_list}) AND "Status" = 'Finished' AND "SubStatus" = 'Cancelled'
      ),
      'cancelled_bookmarks', (
        SELECT COUNT(*) FROM "Elsa"."Bookmarks"
        WHERE "WorkflowInstanceId" IN ({sample_wi_list})
      ),
      'remaining_open', (
        SELECT COUNT(*) FROM "Elsa"."WorkflowInstances" w
        JOIN (
          SELECT substr(md5({sql_quote(f'clone:wi:{pool}:open:')} || gs), 1, 16) AS wi_id
          FROM generate_series(1, {open_count}) AS gs
        ) ids ON w."Id" = ids.wi_id
        WHERE w."Status" = 'Running' AND w."SubStatus" = 'Suspended'
      )
    )::text;
    """
    pc = json.loads(run_psql(proj, work_dir, repo_root, pool, post_cancel_sql))
    if pc["cancelled_finished"] != len(samples) or pc["cancelled_bookmarks"] != 0:
        raise RuntimeError(f"[after-move:{pool}] post-cancel DB state unexpected: {pc}")
    if pc["remaining_open"] != open_count - len(samples):
        raise RuntimeError(f"[after-move:{pool}] remaining open clones mismatch: {pc}")

    check_pool_health_and_scripts(pool, proj, work_dir, repo_root, f"after-cancel:{pool}")

    print(
        f">>> [after-move:{pool}] verified: all {fin_count} fin + {open_count} open cloned rows "
        f"matched pre-move digest across all 4 tables; /v1/workflows/open paginated {pages} pages "
        f"({len(seen_open)} open runs); {len(samples)} sampled cloned open runs cancelled end-to-end "
        f"through gateway -> cell -> Postgres; {pc['remaining_open']} cloned open runs remain; "
        f"health/stuck/unexpected=OK"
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

    # 2) If relay binary provided, test full store build + verification locally!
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
                    "25",
                ]
                for fid in disabled:
                    cmd.extend(["--disable", fid])
                proc = subprocess.run(cmd, check=True, capture_output=True, text=True)
                assert proc.stdout.strip(), "empty store key"
            stats = verify_built_store(out_dir, "production")
            print(f"self-test store OK: {stats}")

    print("self-test OK")


def main() -> None:
    if len(sys.argv) < 2:
        raise SystemExit(
            "usage: seed.py <build-store|seed-runs|verify-after-move|self-test> ..."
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
