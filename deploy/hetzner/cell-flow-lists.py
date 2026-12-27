#!/usr/bin/env python3
"""Parse and print Elsa cell manifests collected over SSH.

Usage:
    python3 -I deploy/hetzner/cell-flow-lists.py <service>=<pool>... < rows.tsv

Each non-empty stdin line has 5 tab-separated fields ("-" stands for empty):
    <service> <pool> <image> <digest> <base64-encoded manifest JSON>

Prints only the allowed fields per cell (cell, pool, image, digest,
engine_version, flow_store channel/seq/commit/checked_at/last_failure,
loaded flows flow_id/version/sha256/pools/calls, and left_out
flow_id/version/reason). Unknown fields, left_out.detail, and raw bodies are
never printed. Any value outside its expected type or strict pattern is
printed as its JSON type name (<string>, <number>, <boolean>, <array>,
<object>, <null>, or <missing>) and fails the run.
"""

from __future__ import annotations

import base64
import binascii
import json
import re
import sys
from typing import Any

CELL_RE = re.compile(r"\A[a-z0-9][a-z0-9-]{0,62}\Z")
POOL_RE = re.compile(r"\A[a-z][a-z0-9_-]{0,31}\Z")
IMAGE_RE = re.compile(
    r"\A[a-z0-9][a-z0-9._-]{0,63}(?:/[a-z0-9][a-z0-9._-]{0,63}){0,6}"
    r"(?::[A-Za-z0-9][A-Za-z0-9._-]{0,127})?"
    r"(?:@sha256:[0-9a-f]{64})?\Z"
)
DIGEST_RE = re.compile(r"\Asha256:[0-9a-f]{64}\Z")
CHANNEL_RE = re.compile(r"\A[a-z0-9][a-z0-9._-]{0,63}\Z")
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
B64_RE = re.compile(r"\A[A-Za-z0-9+/=]{1,4194304}\Z")

MAX_IMAGE_LEN = 256
MISSING = object()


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


def decode_manifest(b64_text: str) -> dict[str, Any] | None:
    if b64_text == "-" or not B64_RE.fullmatch(b64_text):
        return None
    try:
        raw = base64.b64decode(b64_text, validate=True)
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


def main(argv: list[str]) -> int:
    errors: list[str] = []
    if not argv:
        print("::error title=Elsa cell flow lists::no Elsa cells to check")
        return 1

    expected: dict[str, str] = {}
    for entry in argv:
        if "=" not in entry:
            print("::error title=Elsa cell flow lists::invalid expected cell argument")
            return 1
        cell, pool = entry.split("=", 1)
        if not CELL_RE.fullmatch(cell) or not POOL_RE.fullmatch(pool):
            print("::error title=Elsa cell flow lists::invalid expected cell argument")
            return 1
        expected[cell] = pool

    seen: set[str] = set()
    # pool -> list of (cell, fingerprint)
    pool_records: dict[str, list[tuple[str, dict[str, Any]]]] = {}

    row_num = 0
    for line in sys.stdin.read().splitlines():
        row_num += 1
        if not line:
            continue
        fields = line.split("\t")
        if len(fields) != 5 or any(f == "" for f in fields):
            err(f"a collected row is malformed (row {row_num}, {len(fields)} of 5 fields)", errors)
            continue

        cell_raw, pool_raw, image_raw, digest_raw, manifest_b64 = fields
        if not CELL_RE.fullmatch(cell_raw) or not POOL_RE.fullmatch(pool_raw):
            err(f"a collected row has an invalid cell or pool name (row {row_num})", errors)
            continue
        cell, pool = cell_raw, pool_raw

        want_pool = expected.get(cell)
        if want_pool is None:
            err(f"a collected row is for {cell}, not an expected cell", errors)
            continue
        if cell in seen:
            err(f"{cell}: reported more than once", errors)
            continue
        seen.add(cell)
        if pool != want_pool:
            err(f"{cell}: collected as pool {pool}, expected {want_pool}", errors)
            continue

        cell_problems: list[str] = []

        if image_raw == "-":
            image_out, image_ok = "<null>", False
            cell_problems.append("image is missing")
        else:
            image_out, image_ok = strict_str(image_raw, IMAGE_RE, MAX_IMAGE_LEN)
            if not image_ok:
                cell_problems.append(f"image is invalid ({image_out})")

        if digest_raw == "-":
            digest_out, digest_ok = "<null>", False
            cell_problems.append("digest is missing")
        else:
            digest_out, digest_ok = strict_str(digest_raw, DIGEST_RE)
            if not digest_ok:
                cell_problems.append(f"digest is invalid ({digest_out})")

        manifest = decode_manifest(manifest_b64)
        if manifest is None:
            print(f"cell={cell} pool={pool} image={image_out} digest={digest_out} engine_version=<missing>")
            print("  manifest unreadable")
            cell_problems.append("manifest could not be read")
            err(f"{cell}: {'; '.join(cell_problems)}", errors)
            continue

        engine_out, engine_ok = strict_int(manifest.get("engine_version", MISSING), 1, 999999)
        if not engine_ok:
            cell_problems.append(f"engine_version is invalid ({engine_out})")

        print(f"cell={cell} pool={pool} image={image_out} digest={digest_out} engine_version={engine_out}")

        # flow_store
        store_raw = manifest.get("flow_store", MISSING)
        store_fp: Any = None
        left_out_lines: list[tuple[tuple[Any, ...], str, tuple[str, str, str]]] = []
        left_out_valid_container = False
        left_out_tag: str | None = None

        if isinstance(store_raw, dict):
            ch_out, ch_ok = strict_str(store_raw.get("channel", MISSING), CHANNEL_RE)
            if not ch_ok:
                cell_problems.append(f"flow_store.channel is invalid ({ch_out})")

            seq_out, seq_ok = strict_int(store_raw.get("seq", MISSING), 1, 999999999999)
            if not seq_ok:
                cell_problems.append(f"flow_store.seq is invalid ({seq_out})")

            commit_out, commit_ok = strict_str(store_raw.get("commit", MISSING), COMMIT_RE)
            if not commit_ok:
                cell_problems.append(f"flow_store.commit is invalid ({commit_out})")

            checked_out, checked_ok = strict_str(store_raw.get("checked_at", MISSING), TIMESTAMP_RE)
            if not checked_ok:
                cell_problems.append(f"flow_store.checked_at is invalid ({checked_out})")

            lf_val = store_raw.get("last_failure", MISSING)
            if lf_val is None:
                lf_out = "null"
            elif lf_val is MISSING:
                lf_out = "<missing>"
                cell_problems.append("flow_store.last_failure is missing")
            else:
                lf_out, lf_ok = strict_str(lf_val, CODE_RE)
                if lf_ok:
                    cell_problems.append(f"flow_store.last_failure is {lf_out}")
                else:
                    cell_problems.append(f"flow_store.last_failure is invalid ({lf_out})")

            print(
                f"  store channel={ch_out} seq={seq_out} commit={commit_out} "
                f"checked_at={checked_out} last_failure={lf_out}"
            )
            store_fp = (ch_out, seq_out, commit_out, lf_out)

            lo_raw = store_raw.get("left_out", MISSING)
            if isinstance(lo_raw, list):
                left_out_valid_container = True
                for idx, item in enumerate(lo_raw):
                    if not isinstance(item, dict):
                        tag = type_tag(item)
                        cell_problems.append(f"flow_store.left_out[{idx}] is invalid ({tag})")
                        left_out_lines.append(((1, idx, tag), f"  left_out {tag}", (tag, "", "")))
                        continue
                    fid_out, fid_ok = strict_str(item.get("flow_id", MISSING), FLOW_ID_RE)
                    ver_out, ver_ok = strict_str(item.get("version", MISSING), VERSION_RE)
                    rsn_out, rsn_ok = strict_str(item.get("reason", MISSING), CODE_RE)
                    if not fid_ok:
                        cell_problems.append(f"flow_store.left_out[{idx}].flow_id is invalid ({fid_out})")
                    if not ver_ok:
                        cell_problems.append(f"flow_store.left_out[{idx}].version is invalid ({ver_out})")
                    if not rsn_ok:
                        cell_problems.append(f"flow_store.left_out[{idx}].reason is invalid ({rsn_out})")
                    line_txt = f"  left_out {fid_out} {ver_out} reason={rsn_out}"
                    sort_k = (0, fid_out, semver_key(ver_out, ver_ok), rsn_out)
                    left_out_lines.append((sort_k, line_txt, (fid_out, ver_out, rsn_out)))
            else:
                left_out_tag = type_tag(lo_raw)
                cell_problems.append(f"flow_store.left_out is invalid ({left_out_tag})")
        else:
            st_tag = type_tag(store_raw)
            print(f"  store {st_tag}")
            cell_problems.append(f"flow_store is invalid ({st_tag})")
            store_fp = st_tag

        # flows
        flows_raw = manifest.get("flows", MISSING)
        flow_entries: list[tuple[tuple[Any, ...], str, tuple[Any, ...]]] = []
        flows_fp: Any = None
        if isinstance(flows_raw, list):
            for idx, item in enumerate(flows_raw):
                if not isinstance(item, dict):
                    tag = type_tag(item)
                    cell_problems.append(f"flows[{idx}] is invalid ({tag})")
                    flow_entries.append(((1, idx, tag), f"  flow {tag}", (tag,)))
                    continue
                fid_out, fid_ok = strict_str(item.get("flow_id", MISSING), FLOW_ID_RE)
                ver_out, ver_ok = strict_str(item.get("version", MISSING), VERSION_RE)
                sha_out, sha_ok = strict_str(item.get("sha256", MISSING), SHA256_RE)
                if not fid_ok:
                    cell_problems.append(f"flows[{idx}].flow_id is invalid ({fid_out})")
                if not ver_ok:
                    cell_problems.append(f"flows[{idx}].version is invalid ({ver_out})")
                if not sha_ok:
                    cell_problems.append(f"flows[{idx}].sha256 is invalid ({sha_out})")

                pools_raw = item.get("pools", MISSING)
                if isinstance(pools_raw, list):
                    rendered_pools: list[str] = []
                    for pidx, p in enumerate(pools_raw):
                        p_out, p_ok = strict_str(p, POOL_RE)
                        if not p_ok:
                            cell_problems.append(f"flows[{idx}].pools[{pidx}] is invalid ({p_out})")
                        rendered_pools.append(p_out)
                    rendered_pools.sort()
                    pools_txt = "[" + ",".join(rendered_pools) + "]"
                    pools_fp: Any = tuple(rendered_pools)
                    if not rendered_pools:
                        cell_problems.append(f"flows[{idx}].pools is empty")
                else:
                    p_tag = type_tag(pools_raw)
                    cell_problems.append(f"flows[{idx}].pools is invalid ({p_tag})")
                    pools_txt = p_tag
                    pools_fp = p_tag

                calls_raw = item.get("calls", MISSING)
                if isinstance(calls_raw, dict):
                    rendered_calls: list[tuple[str, str]] = []
                    for k, v in calls_raw.items():
                        k_out, k_ok = strict_str(k, FLOW_ID_RE)
                        v_out, v_ok = strict_str(v, CALL_RANGE_RE)
                        if not k_ok:
                            cell_problems.append(f"flows[{idx}].calls key is invalid ({k_out})")
                        if not v_ok:
                            cell_problems.append(f"flows[{idx}].calls value is invalid ({v_out})")
                        rendered_calls.append((k_out, v_out))
                    rendered_calls.sort()
                    calls_txt = "{" + ",".join(f"{k}:{v}" for k, v in rendered_calls) + "}"
                    calls_fp: Any = tuple(rendered_calls)
                else:
                    c_tag = type_tag(calls_raw)
                    cell_problems.append(f"flows[{idx}].calls is invalid ({c_tag})")
                    calls_txt = c_tag
                    calls_fp = c_tag

                line_txt = (
                    f"  flow {fid_out} {ver_out} sha256={sha_out} "
                    f"pools={pools_txt} calls={calls_txt}"
                )
                sort_k = (0, fid_out, semver_key(ver_out, ver_ok), sha_out)
                fp = (fid_out, ver_out, sha_out, pools_fp, calls_fp)
                flow_entries.append((sort_k, line_txt, fp))

            flow_entries.sort(key=lambda e: e[0])
            if flow_entries:
                for _, line_txt, _ in flow_entries:
                    print(line_txt)
            else:
                print("  flow none")
            flows_fp = tuple(e[2] for e in flow_entries)
        else:
            f_tag = type_tag(flows_raw)
            print(f"  flows {f_tag}")
            cell_problems.append(f"flows is invalid ({f_tag})")
            flows_fp = f_tag

        # Print left_out after flows.
        left_out_fp: Any = None
        if isinstance(store_raw, dict):
            if left_out_valid_container:
                left_out_lines.sort(key=lambda e: e[0])
                if left_out_lines:
                    for _, line_txt, _ in left_out_lines:
                        print(line_txt)
                else:
                    print("  left_out none")
                left_out_fp = tuple(e[2] for e in left_out_lines)
            else:
                print(f"  left_out {left_out_tag}")
                left_out_fp = left_out_tag

        if cell_problems:
            err(f"{cell}: {'; '.join(cell_problems)}", errors)

        pool_records.setdefault(pool, []).append(
            (
                cell,
                {
                    "image": image_out,
                    "digest": digest_out,
                    "engine_version": engine_out,
                    "store": store_fp,
                    "flows": flows_fp,
                    "left_out": left_out_fp,
                },
            )
        )

    for cell in expected:
        if cell not in seen:
            err(f"{cell}: no answer was collected", errors)

    # Compare cells within each pool.
    for pool in sorted(pool_records):
        records = sorted(pool_records[pool], key=lambda item: item[0])
        if len(records) < 2:
            continue
        base_cell, base_fp = records[0]
        for other_cell, other_fp in records[1:]:
            diffs = [
                part
                for part in ("image", "digest", "engine_version", "store", "flows", "left_out")
                if base_fp[part] != other_fp[part]
            ]
            if diffs:
                err(
                    f"pool {pool}: {base_cell} and {other_cell} differ ({', '.join(diffs)})",
                    errors,
                )

    for msg in errors:
        print(f"::error title=Elsa cell flow lists::{msg}")

    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
