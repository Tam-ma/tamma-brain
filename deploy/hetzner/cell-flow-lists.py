#!/usr/bin/env python3
"""Parse and print Elsa cell manifests collected over SSH.

Usage:
    python3 -I deploy/hetzner/cell-flow-lists.py [--pending-ok] <service>=<pool>... < rows.tsv

Each non-empty stdin line has 10 tab-separated fields ("-" stands for empty):
    <service> <pool> <status> <image> <image_id> <digest_or_b64_repodigests> <base64_manifest_1> <base64_manifest_2> <read1_secs> <read2_secs>

Prints only the allowed fields per cell (cell, pool, image, digest,
engine_version, whole seconds of both reads, flow_store channel/seq/commit/checked_at/last_failure,
loaded flows flow_id/version/sha256/pools/calls, and left_out
flow_id/version/reason). Flow ids, call targets, and left_out flow ids not in
PUBLIC_DEFINITION_IDS (read from deploy/hetzner/unexpected-runs.sh) are printed
as "<other>" while still compared by their original values across cells in the
same pool. Pools, channels, failure codes, and left_out reasons are restricted
to known engine allowlists; anything else prints as "<unknown code>" (or its
JSON type name) and fails. Unknown fields, left_out.detail, and raw bodies are
never printed.
"""

from __future__ import annotations

import ast
import base64
import binascii
import json
import re
import sys
from pathlib import Path
from typing import Any

CELL_RE = re.compile(r"\A[a-z0-9][a-z0-9-]{0,62}\Z")
IMAGE_RE = re.compile(
    r"\A[a-z0-9][a-z0-9._-]{0,63}(?:/[a-z0-9][a-z0-9._-]{0,63}){0,6}"
    r"(?::[A-Za-z0-9][A-Za-z0-9._-]{0,127})?"
    r"(?:@sha256:[0-9a-f]{64})?\Z"
)
DIGEST_RE = re.compile(r"\Asha256:[0-9a-f]{64}\Z")
COMMIT_RE = re.compile(r"\A[0-9a-f]{40}\Z")
TIMESTAMP_RE = re.compile(
    r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}"
    r"(?:\.[0-9]{1,9})?(?:Z|[+-][0-9]{2}:[0-9]{2})\Z"
)
CODE_RE = re.compile(r"\A[a-z][a-z0-9_.-]{0,63}\Z")
FLOW_ID_RE = re.compile(r"\A[a-z0-9][a-z0-9._-]{0,127}\Z")
VERSION_RE = re.compile(r"\A[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}\Z")
SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
CALL_RANGE_RE = re.compile(r"\A[~^]?[0-9]{1,9}\.[0-9]{1,9}\.[0-9]{1,9}\Z")
B64_RE = re.compile(r"\A[A-Za-z0-9+/=]{1,2097152}\Z")
READ_SECS_RE = re.compile(r"\A(?:0|[1-9][0-9]{0,5})\Z")

MAX_IMAGE_LEN = 256
MAX_MANIFEST_BYTES = 1024 * 1024
MAX_DIGESTS_BYTES = 8192
INT64_MAX = (1 << 63) - 1
MISSING = object()

VALID_STATUSES = frozenset({
    "ok",
    "no_container",
    "multiple_containers",
    "container_changed",
    "read_failed",
})

KNOWN_POOLS = frozenset({
    "desktop",
    "saas",
})

# Known channels from BrainFlowStoreOptions.cs (Tam-ma/tamma 7b9904a13).
KNOWN_CHANNELS = frozenset({
    "production",
    "staging",
})

# Known failure codes from BrainFlowReasons in BrainFlowRefusal.cs (Tam-ma/tamma 7b9904a13).
KNOWN_FAILURE_CODES = frozenset({
    "store_unreachable",
    "store_access_denied",
    "store_empty",
    "store_not_configured",
    "index_malformed",
    "bad_signature",
    "wrong_store",
    "index_went_back",
    "index_changed_without_new_number",
    "definition_missing",
    "wrong_hash",
    "cell_error",
    "store_not_checked_yet",
    "not_in_store",
    "no_valid_version",
})

# Known left_out reason rules from BrainFlowValidator.cs (Tam-ma/tamma 7b9904a13).
KNOWN_LEFT_OUT_REASONS = frozenset({
    "unreadable",
    "schema",
    "unknown_activity",
    "loosened_floor",
    "requires_engine_too_low",
    "needs_newer_engine",
    "requires_engine_mismatch",
    "invalid_catalog_spec",
    "invalid_refusal_routes",
    "invalid_until_answered",
    "invalid_sub_flow",
    "sub_flow_needs_higher_engine",
    "needs_engine_above_caller",
    "does_not_load",
})


def load_public_definition_ids() -> frozenset[str]:
    """Read PUBLIC_DEFINITION_IDS directly from deploy/hetzner/unexpected-runs.sh."""
    src = Path(__file__).resolve().parent / "unexpected-runs.sh"
    text = src.read_text(encoding="utf-8")
    matches = re.findall(
        r"(?ms)^# BEGIN PUBLIC_DEFINITION_IDS\n(.*?)^# END PUBLIC_DEFINITION_IDS\s*$",
        text,
    )
    if len(matches) != 1:
        raise RuntimeError("expected exactly one PUBLIC_DEFINITION_IDS block")
    tree = ast.parse(matches[0], mode="exec")
    if len(tree.body) != 1 or not isinstance(tree.body[0], ast.Assign):
        raise RuntimeError("expected a single assignment in PUBLIC_DEFINITION_IDS block")
    assign = tree.body[0]
    if (
        len(assign.targets) != 1
        or not isinstance(assign.targets[0], ast.Name)
        or assign.targets[0].id != "PUBLIC_DEFINITION_IDS"
    ):
        raise RuntimeError("assignment target must be PUBLIC_DEFINITION_IDS")
    val = assign.value
    if (
        not isinstance(val, ast.Call)
        or not isinstance(val.func, ast.Name)
        or val.func.id != "frozenset"
        or len(val.args) != 1
        or val.keywords
    ):
        raise RuntimeError("expected frozenset({...}) with no keywords")
    items = ast.literal_eval(val.args[0])
    if not isinstance(items, set) or not items or not all(isinstance(x, str) for x in items):
        raise RuntimeError("invalid PUBLIC_DEFINITION_IDS set literal")
    return frozenset(items)


def type_tag(val: Any) -> str:
    if val is MISSING:
        return "<missing>"
    if val is None:
        return "<null>"
    if isinstance(val, bool):
        return "<boolean>"
    if isinstance(val, (int, float)):
        return "<number>"
    if isinstance(val, str):
        return "<string>"
    if isinstance(val, list):
        return "<array>"
    if isinstance(val, dict):
        return "<object>"
    return "<unknown>"


def strict_str(val: Any, pattern: re.Pattern[str], max_len: int | None = None) -> tuple[str, bool]:
    if isinstance(val, str) and (max_len is None or len(val) <= max_len) and pattern.fullmatch(val):
        return val, True
    return type_tag(val), False


def strict_int(val: Any, lo: int, hi: int) -> tuple[str, bool]:
    if isinstance(val, int) and not isinstance(val, bool) and lo <= val <= hi:
        return str(val), True
    return type_tag(val), False


def strict_code(val: Any, allowed: frozenset[str]) -> tuple[str, bool]:
    """Return (printed_value, is_allowed). Valid syntax not in allowlist prints <unknown code>."""
    if not isinstance(val, str):
        return type_tag(val), False
    if val in allowed:
        return val, True
    if CODE_RE.fullmatch(val):
        return "<unknown code>", False
    return "<string>", False


def flow_id_display(val: Any, public_ids: frozenset[str], masked_names: set[str]) -> tuple[str, str, bool]:
    """Return (display_value, raw_value_for_compare, is_valid_syntax)."""
    raw, ok = strict_str(val, FLOW_ID_RE)
    if not ok:
        return raw, raw, False
    if raw in public_ids:
        return raw, raw, True
    masked_names.add(raw)
    return "<other>", raw, True


def split_image_ref(image: str) -> tuple[str, str | None]:
    """Split a validated image reference into (repository, pinned_digest_or_None)."""
    if "@" in image:
        head, pinned = image.split("@", 1)
    else:
        head, pinned = image, None
    last_seg = head.rsplit("/", 1)[-1]
    if ":" in last_seg:
        repo = head.rsplit(":", 1)[0]
    else:
        repo = head
    return repo, pinned


def resolve_digest(image_out: str, image_ok: bool, digest_raw: str) -> tuple[str, bool, str | None]:
    """Resolve the printed digest from raw field ('-', 'none', 'b64:<lines>', or 'sha256:...')."""
    repo, pinned = split_image_ref(image_out) if image_ok else ("", None)

    if digest_raw == "-":
        return "<null>", False, "digest inspect failed"

    if digest_raw == "none":
        if pinned is not None:
            return "<unknown>", False, "pinned digest does not match image RepoDigests"
        return "<unknown>", True, None

    if digest_raw.startswith("b64:"):
        b64_part = digest_raw[4:]
        if not B64_RE.fullmatch(b64_part):
            return "<string>", False, "digest is invalid (<string>)"
        try:
            raw = base64.b64decode(b64_part, validate=True)
            if len(raw) > MAX_DIGESTS_BYTES:
                return "<string>", False, "digest list exceeds limit"
            lines = [ln.strip() for ln in raw.decode("utf-8").splitlines() if ln.strip()]
        except (binascii.Error, UnicodeDecodeError, ValueError):
            return "<string>", False, "digest is invalid (<string>)"

        matching: set[str] = set()
        for entry in lines:
            if "@" not in entry:
                continue
            r, d = entry.rsplit("@", 1)
            if image_ok and r == repo and DIGEST_RE.fullmatch(d):
                matching.add(d)

        if pinned is not None:
            if pinned in matching:
                return pinned, True, None
            return "<unknown>", False, "pinned digest does not match image RepoDigests"
        if len(matching) == 1:
            return next(iter(matching)), True, None
        return "<unknown>", True, None

    d_out, d_ok = strict_str(digest_raw, DIGEST_RE)
    if not d_ok:
        return d_out, False, f"digest is invalid ({d_out})"
    if pinned is not None and pinned != d_out:
        return "<unknown>", False, "pinned digest does not match image RepoDigests"
    return d_out, True, None


def decode_manifest(b64_text: str) -> dict[str, Any] | None:
    if b64_text == "-" or not B64_RE.fullmatch(b64_text):
        return None
    try:
        raw = base64.b64decode(b64_text, validate=True)
        if len(raw) > MAX_MANIFEST_BYTES:
            return None
        text = raw.decode("utf-8")
    except (binascii.Error, UnicodeDecodeError, ValueError):
        return None

    def no_dupes(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
        obj: dict[str, Any] = {}
        for k, v in pairs:
            if k in obj:
                raise ValueError("duplicate key")
            obj[k] = v
        return obj

    def reject_const(_: str) -> Any:
        raise ValueError("non-finite number")

    try:
        parsed = json.loads(text, object_pairs_hook=no_dupes, parse_constant=reject_const)
    except (json.JSONDecodeError, ValueError, RecursionError):
        return None
    if not isinstance(parsed, dict):
        return None
    return parsed


def semver_key(ver: str, ok: bool) -> tuple[int, tuple[int, int, int], str]:
    if ok:
        a, b, c = (int(p) for p in ver.split("."))
        return (0, (a, b, c), ver)
    return (1, (0, 0, 0), ver)


def err(msg: str, errors: list[str]) -> None:
    errors.append(msg)


def validate_manifest(
    manifest: dict[str, Any], pool: str, public_ids: frozenset[str]
) -> dict[str, Any]:
    """Validate one decoded manifest and return lines to print, problems, pending flag, and fingerprint."""
    problems: list[str] = []
    masked_names: set[str] = set()
    lines: list[str] = []
    is_pending = False

    engine_out, engine_ok = strict_int(manifest.get("engine_version", MISSING), 1, 999999)
    if not engine_ok:
        problems.append(f"engine_version is invalid ({engine_out})")

    # flow_store
    store_raw = manifest.get("flow_store", MISSING)
    store_fp: Any = None
    left_out_entries: list[tuple[tuple[Any, ...], str, tuple[Any, ...]]] = []
    left_out_keys: set[tuple[str, str]] = set()
    left_out_valid_container = False
    left_out_tag: str | None = None

    if isinstance(store_raw, dict):
        ch_val = store_raw.get("channel", MISSING)
        ch_out, ch_ok = strict_code(ch_val, KNOWN_CHANNELS)
        if not ch_ok:
            problems.append(f"flow_store.channel is invalid ({ch_out})")

        seq_out, seq_ok = strict_int(store_raw.get("seq", MISSING), 1, INT64_MAX)
        if not seq_ok:
            problems.append(f"flow_store.seq is invalid ({seq_out})")

        commit_out, commit_ok = strict_str(store_raw.get("commit", MISSING), COMMIT_RE)
        if not commit_ok:
            problems.append(f"flow_store.commit is invalid ({commit_out})")

        checked_val = store_raw.get("checked_at", MISSING)
        if checked_val is None:
            checked_out = "<null>"
            is_pending = True
        else:
            checked_out, checked_ok = strict_str(checked_val, TIMESTAMP_RE)
            if not checked_ok:
                problems.append(f"flow_store.checked_at is invalid ({checked_out})")

        lf_val = store_raw.get("last_failure", MISSING)
        if lf_val is None:
            lf_out = "null"
        elif lf_val is MISSING:
            lf_out = "<missing>"
            problems.append("flow_store.last_failure is missing")
        else:
            lf_out, lf_ok = strict_code(lf_val, KNOWN_FAILURE_CODES)
            if lf_ok:
                problems.append(f"flow_store.last_failure is {lf_out}")
            else:
                problems.append(f"flow_store.last_failure is invalid ({lf_out})")

        lines.append(
            f"  store channel={ch_out} seq={seq_out} commit={commit_out} "
            f"checked_at={checked_out} last_failure={lf_out}"
        )
        store_fp = (
            ch_val if isinstance(ch_val, str) else ch_out,
            seq_out,
            commit_out,
            lf_val if isinstance(lf_val, str) else lf_out,
        )

        lo_raw = store_raw.get("left_out", MISSING)
        if isinstance(lo_raw, list):
            left_out_valid_container = True
            for idx, item in enumerate(lo_raw):
                if not isinstance(item, dict):
                    tag = type_tag(item)
                    problems.append(f"flow_store.left_out[{idx}] is invalid ({tag})")
                    left_out_entries.append(((1, idx, tag), f"  left_out {tag}", (1, tag)))
                    continue
                fid_disp, fid_raw, fid_ok = flow_id_display(
                    item.get("flow_id", MISSING), public_ids, masked_names
                )
                ver_out, ver_ok = strict_str(item.get("version", MISSING), VERSION_RE)
                rsn_val = item.get("reason", MISSING)
                rsn_out, rsn_ok = strict_code(rsn_val, KNOWN_LEFT_OUT_REASONS)
                if not fid_ok:
                    problems.append(f"flow_store.left_out[{idx}].flow_id is invalid ({fid_disp})")
                if not ver_ok:
                    problems.append(f"flow_store.left_out[{idx}].version is invalid ({ver_out})")
                if not rsn_ok:
                    problems.append(f"flow_store.left_out[{idx}].reason is invalid ({rsn_out})")
                if fid_ok and ver_ok:
                    left_out_keys.add((fid_raw, ver_out))
                line_txt = f"  left_out {fid_disp} {ver_out} reason={rsn_out}"
                sort_k = (0, fid_disp, semver_key(ver_out, ver_ok), rsn_out)
                fp_item = (0, fid_raw, ver_out, rsn_val if isinstance(rsn_val, str) else rsn_out)
                left_out_entries.append((sort_k, line_txt, fp_item))
        else:
            left_out_tag = type_tag(lo_raw)
            problems.append(f"flow_store.left_out is invalid ({left_out_tag})")
    else:
        st_tag = type_tag(store_raw)
        lines.append(f"  store {st_tag}")
        problems.append(f"flow_store is invalid ({st_tag})")
        store_fp = st_tag

    # flows
    flows_raw = manifest.get("flows", MISSING)
    flow_entries: list[tuple[tuple[Any, ...], str, tuple[Any, ...]]] = []
    loaded_keys: set[tuple[str, str]] = set()
    flows_fp: Any = None
    if isinstance(flows_raw, list):
        if len(flows_raw) == 0:
            problems.append("flows is empty")
        for idx, item in enumerate(flows_raw):
            if not isinstance(item, dict):
                tag = type_tag(item)
                problems.append(f"flows[{idx}] is invalid ({tag})")
                flow_entries.append(((1, idx, tag), f"  flow {tag}", (1, tag)))
                continue
            fid_disp, fid_raw, fid_ok = flow_id_display(
                item.get("flow_id", MISSING), public_ids, masked_names
            )
            ver_out, ver_ok = strict_str(item.get("version", MISSING), VERSION_RE)
            sha_out, sha_ok = strict_str(item.get("sha256", MISSING), SHA256_RE)
            if not fid_ok:
                problems.append(f"flows[{idx}].flow_id is invalid ({fid_disp})")
            if not ver_ok:
                problems.append(f"flows[{idx}].version is invalid ({ver_out})")
            if not sha_ok:
                problems.append(f"flows[{idx}].sha256 is invalid ({sha_out})")
            if fid_ok and ver_ok:
                key = (fid_raw, ver_out)
                if key in loaded_keys:
                    problems.append(f"flows[{idx}] duplicates a loaded flow version")
                else:
                    loaded_keys.add(key)

            pools_raw = item.get("pools", MISSING)
            if isinstance(pools_raw, list):
                rendered_pools: list[str] = []
                raw_pools: list[str] = []
                valid_pools: set[str] = set()
                for pidx, p in enumerate(pools_raw):
                    p_out, p_ok = strict_code(p, KNOWN_POOLS)
                    if not p_ok:
                        problems.append(f"flows[{idx}].pools[{pidx}] is invalid ({p_out})")
                    else:
                        valid_pools.add(p_out)
                    rendered_pools.append(p_out)
                    raw_pools.append(p if isinstance(p, str) else p_out)
                rendered_pools.sort()
                raw_pools.sort()
                pools_txt = "[" + ",".join(rendered_pools) + "]"
                pools_fp: tuple[int, tuple[str, ...]] = (0, tuple(raw_pools))
                if not rendered_pools:
                    problems.append(f"flows[{idx}].pools is empty")
                elif pool not in valid_pools:
                    problems.append(f"flows[{idx}].pools does not include pool {pool}")
            else:
                p_tag = type_tag(pools_raw)
                problems.append(f"flows[{idx}].pools is invalid ({p_tag})")
                pools_txt = p_tag
                pools_fp = (1, (p_tag,))

            calls_raw = item.get("calls", MISSING)
            if isinstance(calls_raw, dict):
                rendered_calls_disp: list[tuple[str, str]] = []
                rendered_calls_fp: list[tuple[str, str]] = []
                for k, v in calls_raw.items():
                    k_disp, k_raw, k_ok = flow_id_display(k, public_ids, masked_names)
                    v_out, v_ok = strict_str(v, CALL_RANGE_RE)
                    if not k_ok:
                        problems.append(f"flows[{idx}].calls key is invalid ({k_disp})")
                    if not v_ok:
                        problems.append(f"flows[{idx}].calls value is invalid ({v_out})")
                    rendered_calls_disp.append((k_disp, v_out))
                    rendered_calls_fp.append((k_raw, v_out))
                rendered_calls_disp.sort()
                rendered_calls_fp.sort()
                calls_txt = "{" + ",".join(f"{k}:{v}" for k, v in rendered_calls_disp) + "}"
                calls_fp: tuple[int, tuple[tuple[str, str], ...]] = (0, tuple(rendered_calls_fp))
            else:
                c_tag = type_tag(calls_raw)
                problems.append(f"flows[{idx}].calls is invalid ({c_tag})")
                calls_txt = c_tag
                calls_fp = (1, ((c_tag, ""),))

            line_txt = (
                f"  flow {fid_disp} {ver_out} sha256={sha_out} "
                f"pools={pools_txt} calls={calls_txt}"
            )
            sort_k = (0, fid_disp, semver_key(ver_out, ver_ok), sha_out)
            fp = (0, fid_raw, ver_out, sha_out, pools_fp, calls_fp)
            flow_entries.append((sort_k, line_txt, fp))

        if loaded_keys & left_out_keys:
            problems.append("a flow version appears in both flows and left_out")

        flow_entries.sort(key=lambda e: e[0])
        if flow_entries:
            for _, line_txt, _ in flow_entries:
                lines.append(line_txt)
        else:
            lines.append("  flow none")
        # Compare by original unmasked values so masking cannot hide differences.
        flows_fp = tuple(sorted(e[2] for e in flow_entries))
    else:
        f_tag = type_tag(flows_raw)
        lines.append(f"  flows {f_tag}")
        problems.append(f"flows is invalid ({f_tag})")
        flows_fp = f_tag

    # Print left_out after flows.
    left_out_fp: Any = None
    if isinstance(store_raw, dict):
        if left_out_valid_container:
            left_out_entries.sort(key=lambda e: e[0])
            if left_out_entries:
                for _, line_txt, _ in left_out_entries:
                    lines.append(line_txt)
            else:
                lines.append("  left_out none")
            left_out_fp = tuple(sorted(e[2] for e in left_out_entries))
        else:
            lines.append(f"  left_out {left_out_tag}")
            left_out_fp = left_out_tag

    if len(masked_names) > 1:
        lines.append("  note: multiple distinct non-public flow ids were masked as <other> on this cell")

    return {
        "engine_out": engine_out,
        "lines": lines,
        "problems": problems,
        "is_pending": is_pending,
        "fp": {
            "engine_version": engine_out,
            "store": store_fp,
            "flows": flows_fp,
            "left_out": left_out_fp,
        },
    }


def main(argv: list[str]) -> int:
    pending_ok = False
    if argv and argv[0] == "--pending-ok":
        pending_ok = True
        argv = argv[1:]

    errors: list[str] = []
    pending_cells: list[tuple[str, str]] = []
    changed_cells: list[tuple[str, str, str]] = []

    if not argv:
        print("::error title=Elsa cell flow lists::no Elsa cells to check")
        return 1

    try:
        public_ids = load_public_definition_ids()
    except Exception:
        print("::error title=Elsa cell flow lists::could not load PUBLIC_DEFINITION_IDS from deploy/hetzner/unexpected-runs.sh")
        return 1

    expected: dict[str, str] = {}
    for entry in argv:
        if "=" not in entry:
            print("::error title=Elsa cell flow lists::invalid expected cell argument")
            return 1
        cell, pool = entry.split("=", 1)
        if not CELL_RE.fullmatch(cell) or pool not in KNOWN_POOLS:
            print("::error title=Elsa cell flow lists::invalid expected cell argument")
            return 1
        expected[cell] = pool

    seen: set[str] = set()
    pool_records: dict[str, list[tuple[str, dict[str, Any]]]] = {}

    row_num = 0
    for line in sys.stdin.read().splitlines():
        row_num += 1
        if not line:
            continue
        fields = line.split("\t")
        if len(fields) != 10 or any(f == "" for f in fields):
            err(f"a collected row is malformed (row {row_num}, {len(fields)} of 10 fields)", errors)
            continue

        (
            cell_raw,
            pool_raw,
            status_raw,
            image_raw,
            img_id_raw,
            digest_raw,
            manifest1_b64,
            manifest2_b64,
            read1_secs_raw,
            read2_secs_raw,
        ) = fields
        if not CELL_RE.fullmatch(cell_raw):
            err(f"a collected row has an invalid cell name (row {row_num})", errors)
            continue
        cell = cell_raw

        want_pool = expected.get(cell)
        if want_pool is None:
            err(f"a collected row is for an unexpected cell (row {row_num})", errors)
            continue
        if cell in seen:
            err(f"{cell}: reported more than once", errors)
            continue
        seen.add(cell)
        if pool_raw != want_pool:
            err(f"{cell}: collected pool does not match expected pool {want_pool} (row {row_num})", errors)
            continue
        pool = want_pool

        if status_raw not in VALID_STATUSES:
            err(f"{cell}: collection status is invalid", errors)
            continue

        if status_raw != "ok":
            status_msgs = {
                "no_container": ("container not running", "container is not running"),
                "multiple_containers": ("multiple running containers", "multiple running containers"),
                "container_changed": ("container changed while reading", "container changed while reading"),
                "read_failed": ("container state could not be read", "container state could not be read"),
            }
            detail_line, err_text = status_msgs[status_raw]
            print(f"cell={cell} pool={pool} image=<null> digest=<null> engine_version=<missing>")
            print(f"  {detail_line}")
            err(f"{cell}: {err_text}", errors)
            continue

        cell_problems: list[str] = []

        if image_raw == "-":
            image_out, image_ok = "<null>", False
            cell_problems.append("image is missing")
        else:
            image_out, image_ok = strict_str(image_raw, IMAGE_RE, MAX_IMAGE_LEN)
            if not image_ok:
                cell_problems.append(f"image is invalid ({image_out})")

        if img_id_raw == "-":
            img_id_fp, img_id_ok = "<null>", False
            cell_problems.append("image_id is missing")
        else:
            img_id_fp, img_id_ok = strict_str(img_id_raw, DIGEST_RE)
            if not img_id_ok:
                cell_problems.append(f"image_id is invalid ({img_id_fp})")

        digest_out, digest_ok, digest_err = resolve_digest(image_out, image_ok, digest_raw)
        if not digest_ok and digest_err:
            cell_problems.append(digest_err)

        read1_out, read1_ok = strict_str(read1_secs_raw, READ_SECS_RE)
        if not read1_ok:
            cell_problems.append(f"read1_secs is invalid ({read1_out})")
        read2_out, read2_ok = strict_str(read2_secs_raw, READ_SECS_RE)
        if not read2_ok:
            cell_problems.append(f"read2_secs is invalid ({read2_out})")

        manifest1 = decode_manifest(manifest1_b64)
        manifest2 = decode_manifest(manifest2_b64)
        if manifest2 is None:
            print(f"cell={cell} pool={pool} image={image_out} digest={digest_out} engine_version=<missing>")
            print(f"  read_secs first={read1_out} second={read2_out}")
            print("  manifest unreadable")
            if manifest1 is None:
                cell_problems.append("manifest could not be read")
            else:
                cell_problems.append("changed_during_read (second manifest could not be read)")
            err(f"{cell}: {'; '.join(cell_problems)}", errors)
            continue

        res2 = validate_manifest(manifest2, pool, public_ids)
        print(f"cell={cell} pool={pool} image={image_out} digest={digest_out} engine_version={res2['engine_out']}")
        print(f"  read_secs first={read1_out} second={read2_out}")
        for out_line in res2["lines"]:
            print(out_line)
        cell_problems.extend(res2["problems"])

        if manifest1 is None:
            cell_problems.append("changed_during_read (first manifest could not be read)")
        else:
            res1 = validate_manifest(manifest1, pool, public_ids)
            if res1["problems"]:
                cell_problems.append("first reading invalid (" + "; ".join(res1["problems"]) + ")")
            diff_parts = [
                part
                for part in ("engine_version", "store", "flows", "left_out")
                if res1["fp"][part] != res2["fp"][part]
            ]
            if res2["is_pending"]:
                if not res1["is_pending"]:
                    cell_problems.append("changed_during_read (second manifest pending)")
                else:
                    pending_cells.append((cell, pool))
                    if diff_parts:
                        changed_cells.append(
                            (cell, pool, f"{cell}: changed_during_read ({', '.join(diff_parts)})")
                        )
            else:
                if diff_parts:
                    changed_cells.append(
                        (cell, pool, f"{cell}: changed_during_read ({', '.join(diff_parts)})")
                    )
                elif res1["is_pending"]:
                    changed_cells.append(
                        (cell, pool, f"{cell}: changed_during_read (first manifest pending)")
                    )

        if cell_problems:
            err(f"{cell}: {'; '.join(cell_problems)}", errors)

        pool_records.setdefault(pool, []).append(
            (
                cell,
                {
                    "image": image_out,
                    "image_id": img_id_fp,
                    "digest": digest_out,
                    "engine_version": res2["fp"]["engine_version"],
                    "store": res2["fp"]["store"],
                    "flows": res2["fp"]["flows"],
                    "left_out": res2["fp"]["left_out"],
                },
            )
        )

    for cell in expected:
        if cell not in seen:
            err(f"{cell}: no answer was collected", errors)

    # Compare cells within each pool (including image_id and unmasked flow/left_out values).
    retry_pools = {p for _, p in pending_cells} | {p for _, p, _ in changed_cells}
    pool_diffs: list[tuple[str, str]] = []
    for pool in sorted(pool_records):
        records = sorted(pool_records[pool], key=lambda item: item[0])
        if len(records) < 2:
            continue
        base_cell, base_fp = records[0]
        for other_cell, other_fp in records[1:]:
            diffs = [
                part
                for part in ("image", "image_id", "digest", "engine_version", "store", "flows", "left_out")
                if base_fp[part] != other_fp[part]
            ]
            if diffs:
                msg = f"pool {pool}: {base_cell} and {other_cell} differ ({', '.join(diffs)})"
                if pool in retry_pools:
                    pool_diffs.append((pool, msg))
                else:
                    err(msg, errors)

    print(
        "note: cells are read one after the other; output shows the state at the time of reading "
        "and covers only what each cell's manifest reports "
        "(flows skipped before loading, such as needing a newer engine, are not listed in left_out)."
    )

    if (pending_cells or changed_cells) and pending_ok and not errors:
        return 3
    for pcell, _ in pending_cells:
        err(f"{pcell}: first flow store check has not finished (checked_at is null)", errors)
    for _, _, cmsg in changed_cells:
        err(cmsg, errors)
    for _, dmsg in pool_diffs:
        err(dmsg, errors)

    for msg in errors:
        print(f"::error title=Elsa cell flow lists::{msg}")

    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
