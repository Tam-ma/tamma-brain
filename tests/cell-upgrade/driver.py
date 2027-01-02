#!/usr/bin/env python3
"""
HTTP client driver for tests/cell-upgrade/rehearse.sh.
Speaks real Ed25519 seat JWT + DPoP + device registration against the live
tamma-brain gateway (stdlib + openssl CLI only; never prints tokens or secrets).
"""

from __future__ import annotations

import base64
import concurrent.futures
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
import uuid
from pathlib import Path
from typing import Any

CAP_BASE = "optional_max_turns"
CAP_BY_RUN_ID = "optional_max_turns, open_runs, step_waits_for_person, continue_run, for_each, for_each_flows"

# Single place for closed-pool request wait budget:
# Gateway holds requests to an intentionally closed pool for up to 45s before
# answering 503 CELL.UNAVAILABLE (#167). Keep concurrent requests per seat <= 8
# (per-seat waiter cap is 8; above 8 the gateway answers 503 immediately).
CLOSED_POOL_HOLD_SECONDS = int(os.environ.get("CLOSED_POOL_HOLD_SECONDS", "45"))
CLOSED_POOL_REQUEST_TIMEOUT = CLOSED_POOL_HOLD_SECONDS + 25


def b64u(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def sha256_bytes(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def sha256_hex(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def gen_ed25519(pem_path: Path) -> bytes:
    subprocess.run(
        ["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(pem_path)],
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    os.chmod(pem_path, 0o600)
    return pubkey_raw(pem_path)


def pubkey_raw(pem_path: Path) -> bytes:
    der = subprocess.check_output(
        ["openssl", "pkey", "-in", str(pem_path), "-pubout", "-outform", "DER"],
        stderr=subprocess.DEVNULL,
    )
    if len(der) != 44:
        raise RuntimeError(f"unexpected Ed25519 SPKI DER length: {len(der)}")
    return der[-32:]


def sign_ed25519(pem_path: Path, message: bytes) -> bytes:
    with tempfile.NamedTemporaryFile(delete=False) as tf:
        tf.write(message)
        msg_path = tf.name
    try:
        sig = subprocess.check_output(
            ["openssl", "pkeyutl", "-sign", "-inkey", str(pem_path), "-rawin", "-in", msg_path],
            stderr=subprocess.DEVNULL,
        )
        if len(sig) != 64:
            raise RuntimeError(f"unexpected Ed25519 signature length: {len(sig)}")
        return sig
    finally:
        os.unlink(msg_path)


def err_code(obj: Any) -> str:
    """Return ONLY a short error/decision code, never the full response body."""
    if not isinstance(obj, dict):
        return "none"
    for k in ("code", "error"):
        v = obj.get(k)
        if isinstance(v, str) and v:
            return v
    dec = obj.get("decision")
    if isinstance(dec, dict) and isinstance(dec.get("kind"), str):
        return f"decision={dec['kind']}"
    return "none"


class SeatClient:
    def __init__(
        self,
        gateway_url: str,
        issuer_pem: Path,
        device_pem: Path,
        tenant: str,
        seat: str,
        device_id: str,
        surface: str,
    ) -> None:
        self.gateway_url = gateway_url.rstrip("/")
        self.issuer_pem = issuer_pem
        self.device_pem = device_pem
        self.device_pub = pubkey_raw(device_pem)
        self.tenant = tenant
        self.seat = seat
        self.device_id = device_id
        self.surface = surface
        self.bearer = self._mint_bearer()

    def _mint_bearer(self) -> str:
        now_s = int(time.time())
        header = b64u(
            json.dumps({"alg": "EdDSA", "typ": "JWT", "kid": "rehearsal"}, separators=(",", ":")).encode()
        )
        claims = {
            "iss": "tamma-desktop-id",
            "aud": "tamma-brain",
            "sub": self.seat,
            "tid": self.tenant,
            "iat": now_s,
            "exp": now_s + 3000,
            "seat_tier": "pro",
            "tamma_ai_enabled": True,
            "cnf": {"jkt": b64u(sha256_bytes(self.device_pub))},
            "surface": self.surface,
        }
        payload = b64u(json.dumps(claims, separators=(",", ":")).encode())
        signing_input = f"{header}.{payload}".encode("ascii")
        sig = b64u(sign_ed25519(self.issuer_pem, signing_input))
        return f"{header}.{payload}.{sig}"

    def _dpop(self, method: str, path: str, bearer: str) -> str:
        claims = {
            "htm": method,
            "htu": path,
            "iat_ms": int(time.time() * 1000),
            "jti": uuid.uuid4().hex,
            "device_id": self.device_id,
            "ath": b64u(sha256_bytes(bearer.encode("ascii"))),
        }
        payload = b64u(json.dumps(claims, separators=(",", ":")).encode())
        sig = b64u(sign_ed25519(self.device_pem, payload.encode("ascii")))
        return f"{payload}.{sig}"

    def request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None = None,
        caps: str | None = None,
        retries: int = 1,
        timeout: int = 20,
    ) -> tuple[int, dict[str, str], dict[str, Any]]:
        last_status = 0
        last_headers: dict[str, str] = {}
        last_body: dict[str, Any] = {}
        for attempt in range(retries):
            bearer = self._mint_bearer()
            headers = {
                "Authorization": f"Bearer {bearer}",
                "X-Tamma-DPoP": self._dpop(method, path, bearer),
            }
            if caps is not None:
                headers["X-Tamma-Client-Capabilities"] = caps
            data = None
            if body is not None:
                headers["Content-Type"] = "application/json"
                data = json.dumps(body).encode("utf-8")
            req = urllib.request.Request(
                f"{self.gateway_url}{path}", data=data, headers=headers, method=method
            )
            try:
                with urllib.request.urlopen(req, timeout=timeout) as resp:
                    raw = resp.read()
                    parsed = json.loads(raw.decode("utf-8")) if raw else {}
                    hdrs = {k.lower(): v for k, v in resp.headers.items()}
                    return resp.status, hdrs, parsed
            except urllib.error.HTTPError as e:
                raw = e.read()
                try:
                    parsed = json.loads(raw.decode("utf-8")) if raw else {}
                except Exception:
                    parsed = {"raw_status": e.code}
                hdrs = {k.lower(): v for k, v in e.headers.items()} if e.headers else {}
                last_status, last_headers, last_body = e.code, hdrs, parsed
                if e.code in (502, 503, 504) and attempt + 1 < retries:
                    time.sleep(1.5)
                    continue
                return last_status, last_headers, last_body
            except Exception as e:
                last_status, last_headers, last_body = 0, {}, {"error": str(e)}
                if attempt + 1 < retries:
                    time.sleep(1.5)
                    continue
                raise
        return last_status, last_headers, last_body

    def register_device(self) -> None:
        st, _, body = self.request(
            "POST",
            "/v1/devices/register",
            {
                "device_id": self.device_id,
                "public_key": b64u(self.device_pub),
                "label": f"rehearsal-{self.seat}",
            },
            retries=5,
        )
        if st not in (200, 201):
            raise RuntimeError(f"register_device({self.seat}) failed HTTP {st} code={err_code(body)}")


def make_issue(title: str, labels: list[str]) -> dict[str, Any]:
    return {
        "title": title,
        "summary": "Synthetic whole-pool move rehearsal task.",
        "labels": labels,
        "language": "rust",
    }


# DocumentKind in crates/tamma-brain-protocol/src/v1.rs.
DOCUMENT_KINDS = frozenset({"plan", "patch", "review", "test_report", "summary", "other"})


def make_receipt(doc_kinds: list[str], executed_role: str | None = None) -> dict[str, Any]:
    unknown = set(doc_kinds) - DOCUMENT_KINDS
    if unknown:
        raise ValueError(f"unknown document kind(s): {sorted(unknown)}")
    r: dict[str, Any] = {
        "status": "succeeded",
        "documents": [
            {"kind": k, "sha256": sha256_hex(k), "byte_len": 10, "summary": f"{k} done"}
            for k in doc_kinds
        ],
        "tests_passed": True,
        "lint_passed": True,
        "review_approved": True,
    }
    if executed_role:
        r["executed_role"] = executed_role
    return r


def cursor_from_start(body: dict[str, Any]) -> dict[str, Any]:
    return {
        "run_id": body["run_id"],
        "run_token": body["run_token"],
        "step_seq": body["directive"]["step_seq"],
        "stage_id": body["directive"]["stage_id"],
    }


def assert_ok(label: str, status: int, body: dict[str, Any], workflow_id: str | None = None) -> None:
    if status != 200:
        wf = f" flow={workflow_id}" if workflow_id else ""
        raise RuntimeError(f"{label}{wf} failed HTTP {status} code={err_code(body)}")


def assert_pool_closed(
    label: str,
    status: int,
    headers: dict[str, str],
    body: dict[str, Any],
    elapsed_s: float,
) -> None:
    if status != 503:
        raise RuntimeError(f"[closed-pool] {label}: expected HTTP 503, got HTTP {status} code={err_code(body)}")
    if body.get("code") != "CELL.UNAVAILABLE":
        raise RuntimeError(f"[closed-pool] {label}: expected code CELL.UNAVAILABLE, got code={err_code(body)}")
    ra_ms = body.get("retry_after_ms")
    if not isinstance(ra_ms, int) or ra_ms <= 0:
        raise RuntimeError(f"[closed-pool] {label}: expected positive retry_after_ms, got code={err_code(body)}")
    ra_hdr = headers.get("retry-after", "")
    if not ra_hdr.isdigit() or int(ra_hdr) < 1:
        raise RuntimeError(f"[closed-pool] {label}: expected numeric Retry-After >= 1 header")
    if CLOSED_POOL_HOLD_SECONDS > 0 and elapsed_s + 1.0 < CLOSED_POOL_HOLD_SECONDS:
        raise RuntimeError(
            f"[closed-pool] {label}: answered in {elapsed_s:.1f}s, expected >= {CLOSED_POOL_HOLD_SECONDS}s hold"
        )
    print(
        f">>> [closed-pool] {label}: HTTP 503 code=CELL.UNAVAILABLE "
        f"retry_after_ms={ra_ms} Retry-After={ra_hdr} (waited {elapsed_s:.1f}s)"
    )


def run_closed_pool_checks(
    d: SeatClient, checks: list[tuple[str, str, dict[str, Any]]]
) -> None:
    def one(item: tuple[str, str, dict[str, Any]]) -> None:
        label, path, payload = item
        t0 = time.monotonic()
        st, hdrs, body = d.request(
            "POST",
            path,
            payload,
            caps=CAP_BY_RUN_ID,
            retries=1,
            timeout=CLOSED_POOL_REQUEST_TIMEOUT,
        )
        assert_pool_closed(label, st, hdrs, body, time.monotonic() - t0)

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(checks)) as pool:
        futs = [pool.submit(one, item) for item in checks]
        for fut in futs:
            fut.result()


def build_clients(gateway_url: str, key_dir: Path) -> dict[str, SeatClient]:
    issuer = key_dir / "issuer.pem"
    dev_d = key_dir / "dev-desktop.pem"
    dev_o = key_dir / "dev-desktop-other.pem"
    dev_s = key_dir / "dev-saas.pem"
    clients = {
        "desktop": SeatClient(gateway_url, issuer, dev_d, "rehearsal-tenant", "seat-desktop", "dev-desktop", "desktop"),
        "saas": SeatClient(gateway_url, issuer, dev_s, "rehearsal-tenant", "seat-saas", "dev-saas", "saas"),
    }
    if dev_o.is_file():
        clients["desktop_other"] = SeatClient(
            gateway_url, issuer, dev_o, "rehearsal-tenant", "seat-desktop-other", "dev-desktop-other", "desktop"
        )
    return clients


def cmd_gen_keys(key_dir: Path) -> None:
    key_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(key_dir, 0o700)
    issuer_pub = gen_ed25519(key_dir / "issuer.pem")
    gen_ed25519(key_dir / "dev-desktop.pem")
    gen_ed25519(key_dir / "dev-desktop-other.pem")
    gen_ed25519(key_dir / "dev-saas.pem")
    print(f"rehearsal:{b64u(issuer_pub)}")


def verify_seed_finished_events(pre_ev: dict[str, Any]) -> None:
    fin_evs = [e for e in pre_ev.get("events", []) if isinstance(e, dict) and e.get("kind") == "run.finished"]
    if len(fin_evs) != 1 or fin_evs[0].get("outcome") != "completed":
        raise RuntimeError(
            f"seed finished_run expected 1 completed run.finished event, got {len(fin_evs)}"
        )


def assert_continue_outcome(label: str, body: dict[str, Any]) -> None:
    if body.get("outcome") != "continued":
        raise RuntimeError(f"{label} did not return outcome=continued")


def receipt_for_cycle_stage(stage_id: str) -> dict[str, Any]:
    if stage_id == "plan":
        return make_receipt(["plan"])
    if stage_id == "implement":
        return make_receipt(["patch"])
    if stage_id == "verify":
        return make_receipt(["test_report"])
    if stage_id == "review":
        return make_receipt(["review"])
    if stage_id == "sync":
        r = make_receipt([])
        r["action_outcome"] = "done"
        r["changed"] = False
        return r
    if stage_id in ("push", "open_pull_request", "merge"):
        r = make_receipt([])
        r["action_key"] = stage_id
        r["action_outcome"] = "done"
        return r
    if stage_id == "accept":
        r = make_receipt([])
        r["acceptance"] = {"criteria": 1, "met": 1, "unmet": 0, "untested": 0}
        return r
    return make_receipt([])


def drive_cycle_to_complete(
    d: SeatClient,
    run_token: str,
    step_seq: int,
    stage_id: str,
    label: str,
    max_steps: int = 20,
) -> list[str]:
    """Advance a desktop-issue-cycle run from its current step to complete, asserting each stage."""
    stages = [stage_id]
    cur_tok = run_token
    cur_seq = step_seq
    cur_stage = stage_id
    for _ in range(max_steps):
        st, _, body = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": cur_tok,
                "step_seq": cur_seq,
                "stage_id": cur_stage,
                "receipt": receipt_for_cycle_stage(cur_stage),
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"{label} step {cur_stage}", st, body)
        cur_tok = body["run_token"]
        dec = body["decision"]
        kind = dec["kind"]
        if kind == "complete":
            stages.append("complete")
            return stages
        if kind == "await_human":
            wait_id = dec["body"]["wait_id"]
            st_r, _, b_r = d.request(
                "POST",
                "/v1/workflows/respond",
                {
                    "run_token": cur_tok,
                    "wait_id": wait_id,
                    "choice": "approve",
                    "answered_by": "user",
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok(f"{label} approve at {cur_stage}", st_r, b_r)
            cur_tok = b_r["run_token"]
            dec = b_r["decision"]
            kind = dec["kind"]
            if kind == "complete":
                stages.append("complete")
                return stages
        if kind != "execute":
            raise RuntimeError(f"{label} at {cur_stage} unexpected {err_code(body)}")
        cur_seq = dec["body"]["step_seq"]
        cur_stage = dec["body"]["stage_id"]
        stages.append(cur_stage)
    raise RuntimeError(f"{label} did not reach complete within {max_steps} steps")


def drive_hold_notes_to_complete(
    d: SeatClient,
    run_token: str,
    step_seq: int,
    stage_id: str,
    label: str,
) -> list[str]:
    """Advance a hold-notes run from its current step to complete, asserting each stage."""
    stages = [stage_id]
    cur_tok, cur_seq, cur_stage = run_token, step_seq, stage_id
    for _ in range(6):
        st, _, body = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": cur_tok,
                "step_seq": cur_seq,
                "stage_id": cur_stage,
                "receipt": make_receipt([], executed_role="developer"),
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"{label} step {cur_stage}", st, body)
        cur_tok = body["run_token"]
        kind = body["decision"]["kind"]
        if kind == "complete":
            stages.append("complete")
            return stages
        if kind != "execute":
            raise RuntimeError(f"{label} at {cur_stage} unexpected {err_code(body)}")
        cur_seq = body["decision"]["body"]["step_seq"]
        cur_stage = body["decision"]["body"]["stage_id"]
        stages.append(cur_stage)
    raise RuntimeError(f"{label} did not reach complete within 6 steps")


def catalog_delivers_changes(d: SeatClient, workflow_id: str, label: str) -> bool:
    st, _, body = d.request("GET", "/v1/workflows/catalog", None, caps=CAP_BY_RUN_ID, retries=5)
    assert_ok(f"{label} /v1/workflows/catalog", st, body)
    workflows = body.get("workflows")
    if not isinstance(workflows, list):
        raise RuntimeError(f"{label} catalog missing workflows list")
    for entry in workflows:
        if isinstance(entry, dict) and entry.get("id") == workflow_id:
            val = entry.get("delivers_changes")
            if not isinstance(val, bool):
                raise RuntimeError(f"{label} catalog {workflow_id} missing bool delivers_changes")
            return val
    raise RuntimeError(f"{label} catalog missing {workflow_id}")


# The gateway keeps the answer to a start this long (IDEMPOTENCY_TTL_MS in tamma-brain-server). Only until then
# does the same start again give the same run.
START_ANSWER_KEPT_S = 15 * 60
# The rehearsal has to send it again within this time, so that a slow machine is never taken for a fault.
START_REPEAT_WITHIN_S = 14 * 60


def start_read_notes(d: SeatClient, label: str, issue: dict[str, Any], request_id: str | None = None) -> dict[str, Any]:
    """Start read-notes on 7b9904a, which says that it delivers changes (engine 29 says it does not, #939)."""
    if catalog_delivers_changes(d, "read-notes", label) is not True:
        raise RuntimeError(f"{label} expected read-notes catalog delivers_changes=True on 7b9904a")
    req: dict[str, Any] = {"workflow_id": "read-notes", "issue": issue, "protocol_version": "v2"}
    if request_id is not None:
        req["client_request_id"] = request_id
    st, _, body = d.request("POST", "/v1/workflows/start", req, caps=CAP_BY_RUN_ID)
    assert_ok(f"{label} read-notes start", st, body, workflow_id="read-notes")
    if body.get("delivers_changes") is not True:
        raise RuntimeError(f"{label} expected read-notes start delivers_changes=True on 7b9904a")
    return cursor_from_start(body)


def repeated_start_fault(same_run: bool, delivers_changes: Any, age_s: float) -> str | None:
    """What is wrong with the answer to a start sent again age_s seconds after the first one, or None."""
    if age_s > START_REPEAT_WITHIN_S:
        return (
            f"came {age_s / 60:.1f} min after the first one, but the gateway keeps the answer to a start for "
            f"{START_ANSWER_KEPT_S // 60} min only: the rehearsal was too slow for this check (it allows "
            f"{START_REPEAT_WITHIN_S // 60} min), which says nothing about the gateway or the cells"
        )
    if not same_run:
        return "returned a different run_id"
    if delivers_changes is not True:
        return f"delivers_changes={delivers_changes!r}, expected True"
    return None


def cmd_start_repeat(gateway_url: str, key_dir: Path, state_path: Path, name: str) -> None:
    """Right before a move: a start of its own, which verify-repeat sends again once the pool is open."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]
    issue = make_issue(f"Repeated start {name}", [])
    started_at = time.time()
    cur = start_read_notes(d, f"[{name}]", issue, f"rehearsal-repeat-{name}")
    state.setdefault("repeat_starts", {})[name] = {**cur, "issue": issue, "started_at": started_at}
    state_path.write_text(json.dumps(state), encoding="utf-8")
    print(f">>> [{name}] read-notes started, to be sent again after the move")


def cmd_verify_repeat(gateway_url: str, key_dir: Path, state_path: Path, name: str) -> None:
    """The same start again gives the same run and the first answer, on either engine. Then the run is finished."""
    rn = json.loads(state_path.read_text(encoding="utf-8"))["repeat_starts"][name]
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "read-notes",
            "issue": rn["issue"],
            "protocol_version": "v2",
            "client_request_id": f"rehearsal-repeat-{name}",
        },
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{name}] read-notes repeated start", st, body)
    age_s = time.time() - rn["started_at"]
    print(f">>> [{name}] read-notes start sent again after {age_s / 60:.1f} min, limit {START_REPEAT_WITHIN_S // 60} min")
    fault = repeated_start_fault(body.get("run_id") == rn["run_id"], body.get("delivers_changes"), age_s)
    if fault:
        raise RuntimeError(f"[{name}] read-notes repeated start {fault}")
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": rn["run_token"],
            "step_seq": rn["step_seq"],
            "stage_id": rn["stage_id"],
            "receipt": make_receipt([], executed_role="developer"),
        },
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{name}] repeated read-notes finish", st, body)
    if body["decision"]["kind"] != "complete":
        raise RuntimeError(f"[{name}] repeated read-notes expected complete, got {err_code(body)}")
    print(f">>> [{name}] read-notes start sent again: same run, delivers_changes=True")


def cmd_seed(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    clients = build_clients(gateway_url, key_dir)
    for c in clients.values():
        c.register_device()
    d = clients["desktop"]
    s = clients["saas"]

    state: dict[str, Any] = {}

    # SaaS control run (other pool stays live throughout)
    st, _, body = s.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hosted-notes", "issue": make_issue("SaaS control run", []), "protocol_version": "v2"},
        caps=CAP_BASE,
    )
    assert_ok("seed saas", st, body, workflow_id="hosted-notes")
    state["saas_run"] = cursor_from_start(body)

    # Desktop run 1: paused at step wait (used for next-step closed-pool & post-move/restore checks)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Step wait run", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed step_run", st, body, workflow_id="desktop-issue-cycle")
    state["step_run"] = cursor_from_start(body)

    # Desktop run 2: paused at human wait (used for respond closed-pool & post-move/restore checks)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Human wait run", ["docs", "plan-approval"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed human_run start", st, body, workflow_id="desktop-issue-cycle")
    hr = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": hr["run_token"],
            "step_seq": hr["step_seq"],
            "stage_id": hr["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed human_run step", st, body)
    if body["decision"]["kind"] != "await_human":
        raise RuntimeError(f"expected await_human, got {err_code(body)}")
    state["human_run"] = {
        "run_id": hr["run_id"],
        "run_token": body["run_token"],
        "wait_id": body["decision"]["body"]["wait_id"],
    }

    # Desktop run 3: paused at step wait (dedicated target for /v1/workflows/continue)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hold-notes", "issue": make_issue("Continue target run", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed continue_run", st, body, workflow_id="hold-notes")
    state["continue_run"] = cursor_from_start(body)

    # Desktop run 3b: an interrupted resume (rehearse.sh removes its Elsa.Bookmarks row). It goes
    # on after the move, with TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true.
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hold-notes", "issue": make_issue("Interrupted resume run", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed interrupted_resume_run", st, body, workflow_id="hold-notes")
    state["interrupted_resume_run"] = cursor_from_start(body)

    # Desktop run 3c: issue cycle waiting for its subtasks (fanout:2).
    # After the move /continue returns its children and the whole cycle advances past fan-in (#908).
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Fanout cycle run", ["docs", "fanout:2"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed fanout_cycle_run start", st, body, workflow_id="desktop-issue-cycle")
    fc = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": fc["run_token"],
            "step_seq": fc["step_seq"],
            "stage_id": fc["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed fanout_cycle_run spawn", st, body)
    if body["decision"]["kind"] != "spawn_sub_workflows":
        raise RuntimeError(f"expected spawn_sub_workflows for fanout_cycle_run, got {err_code(body)}")
    state["fanout_cycle_run"] = {"run_id": fc["run_id"]}

    # Desktop run 3d: nested sub-flow (split-work -> Nx contract-part children).
    def seed_split_work(label: str, targets: int = 2) -> dict[str, Any]:
        st_s, _, b_s = d.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "split-work", "issue": make_issue(label, []), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        assert_ok(f"seed {label} start", st_s, b_s, workflow_id="split-work")
        cur_s = cursor_from_start(b_s)
        role_s = b_s["directive"].get("role", "architect")
        rcpt_s = make_receipt([], executed_role=role_s)
        rcpt_s["targets"] = targets
        st_n, _, b_n = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": cur_s["run_token"],
                "step_seq": cur_s["step_seq"],
                "stage_id": cur_s["stage_id"],
                "receipt": rcpt_s,
            },
            caps=CAP_BY_RUN_ID,
        )
        assert_ok(f"seed {label} spawn", st_n, b_n)
        if b_n["decision"]["kind"] != "spawn_sub_workflows":
            raise RuntimeError(f"expected spawn_sub_workflows for {label}, got {err_code(b_n)}")
        dec_body = b_n["decision"]["body"]
        kids = []
        for ch in dec_body["children"]:
            kids.append(
                {
                    "child_run_id": ch["child_run_id"],
                    "run_token": ch["child_run_token"],
                    "step_seq": ch["directive"]["step_seq"],
                    "stage_id": ch["directive"]["stage_id"],
                    "role": ch["directive"].get("role", "developer"),
                    "target": ch.get("target"),
                }
            )
        if len(kids) != targets:
            raise RuntimeError(f"expected {targets} children for {label}, got {len(kids)}")
        return {
            "run_id": cur_s["run_id"],
            "run_token": b_n["run_token"],
            "step_seq": dec_body["step_seq"],
            "stage_id": dec_body["stage_id"],
            "children": kids,
        }

    state["nested_subflow_run"] = seed_split_work("Nested sub-flow move")
    state["cancel_parent_run"] = seed_split_work("Cancel parent with children", targets=2)

    # Widest fan-out run (desktop-issue-cycle with fanout:8 -> 8 children) for DB connection peak check.
    st_w, _, b_w = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Wide fan-out cancel run", ["docs", "fanout:8"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed cancel_wide_run start", st_w, b_w, workflow_id="desktop-issue-cycle")
    w_cur = cursor_from_start(b_w)
    st_w2, _, b_w2 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": w_cur["run_token"],
            "step_seq": w_cur["step_seq"],
            "stage_id": w_cur["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed cancel_wide_run spawn", st_w2, b_w2)
    if b_w2["decision"]["kind"] != "spawn_sub_workflows":
        raise RuntimeError(f"expected spawn_sub_workflows for cancel_wide_run, got {err_code(b_w2)}")
    w_kids = [
        {"child_run_id": ch["child_run_id"], "run_token": ch["child_run_token"]}
        for ch in b_w2["decision"]["body"]["children"]
    ]
    if len(w_kids) != 8:
        raise RuntimeError(f"expected 8 children for cancel_wide_run, got {len(w_kids)}")
    state["cancel_wide_run"] = {"run_id": w_cur["run_id"], "children": w_kids}

    # Case (e): 3-level tree (tree-root -> tree-mid -> contract-part); rehearse.sh marks tree-mid
    # finished normally while contract-part stays live before testing explicit cancel after the move.
    st_3r, _, b_3r = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "tree-root", "issue": make_issue("Three-level cancel tree", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed cancel_3level_run start", st_3r, b_3r, workflow_id="tree-root")
    c3_root = cursor_from_start(b_3r)
    rcpt_3r = make_receipt([], executed_role=b_3r["directive"].get("role", "architect"))
    st_3m, _, b_3m = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": c3_root["run_token"],
            "step_seq": c3_root["step_seq"],
            "stage_id": c3_root["stage_id"],
            "receipt": rcpt_3r,
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed cancel_3level_run spawn mid", st_3m, b_3m)
    mid_ch = b_3m["decision"]["body"]["children"][0]
    rcpt_3m = make_receipt([], executed_role=mid_ch["directive"].get("role", "architect"))
    rcpt_3m["targets"] = 1
    st_3g, _, b_3g = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": mid_ch["child_run_token"],
            "step_seq": mid_ch["directive"]["step_seq"],
            "stage_id": mid_ch["directive"]["stage_id"],
            "receipt": rcpt_3m,
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed cancel_3level_run spawn leaf", st_3g, b_3g)
    leaf_ch = b_3g["decision"]["body"]["children"][0]
    state["cancel_3level_run"] = {
        "run_id": c3_root["run_id"],
        "mid_run_id": mid_ch["child_run_id"],
        "leaf_run_id": leaf_ch["child_run_id"],
        "leaf_run_token": leaf_ch["child_run_token"],
    }

    # Case (d): parent tree where one subtask ended normally (recently) while root & sibling stay open.
    pc_run = seed_split_work("Time-limit partial close tree", targets=2)
    pc_ch0 = pc_run["children"][0]
    st_pc0, _, b_pc0 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": pc_ch0["run_token"],
            "step_seq": pc_ch0["step_seq"],
            "stage_id": pc_ch0["stage_id"],
            "receipt": make_receipt([], executed_role=pc_ch0["role"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_partial_close_run finish child0", st_pc0, b_pc0)
    if b_pc0["decision"]["kind"] != "complete":
        raise RuntimeError(f"expected complete for tl_partial_close_run child0, got {err_code(b_pc0)}")
    state["tl_partial_close_run"] = pc_run

    # Reading flow (read-notes, git_read/forge_read/web): stays open across the move and ends on engine 29.
    state["read_notes_run"] = start_read_notes(d, "[seed]", make_issue("Reading flow delivery check", []))

    # Time-limit parity runs (all started on 7b9904a, UpdatedAt aged while stopped):
    # (a) waiting at a question, >24h old
    st_tq, _, b_tq = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Time-limit question run", ["docs", "plan-approval"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_question_run start", st_tq, b_tq, workflow_id="desktop-issue-cycle")
    tq_cur = cursor_from_start(b_tq)
    st_tq2, _, b_tq2 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": tq_cur["run_token"],
            "step_seq": tq_cur["step_seq"],
            "stage_id": tq_cur["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_question_run await_human", st_tq2, b_tq2)
    if b_tq2["decision"]["kind"] != "await_human":
        raise RuntimeError(f"expected await_human for tl_question_run, got {err_code(b_tq2)}")
    state["tl_question_run"] = {
        "run_id": tq_cur["run_id"],
        "run_token": b_tq2["run_token"],
        "wait_id": b_tq2["decision"]["body"]["wait_id"],
    }

    # (b1) parent with parked subtasks just under 24h; (b2) root >24h with recent child
    state["tl_parent_under_run"] = seed_split_work("Time-limit parent under 24h", targets=2)
    state["tl_parent_recent_child_run"] = seed_split_work("Time-limit parent recent child", targets=2)

    # (b3) parent >24h where one subtask waits for a person (>24h)
    st_th, _, b_th = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Time-limit parent human child", ["docs", "fanout:2"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_parent_human_child_run start", st_th, b_th, workflow_id="desktop-issue-cycle")
    th_cur = cursor_from_start(b_th)
    st_th2, _, b_th2 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": th_cur["run_token"],
            "step_seq": th_cur["step_seq"],
            "stage_id": th_cur["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_parent_human_child_run spawn", st_th2, b_th2)
    if b_th2["decision"]["kind"] != "spawn_sub_workflows":
        raise RuntimeError(f"expected spawn_sub_workflows for tl_parent_human_child_run, got {err_code(b_th2)}")
    th_children = b_th2["decision"]["body"]["children"]
    ch0 = th_children[0]
    st_ch0, _, b_ch0 = d.request(
        "POST",
        "/v1/workflows/respond",
        {
            "run_token": ch0["child_run_token"],
            "resume_state": "interrupted",
            "step_waits_for_person": True,
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed tl_parent_human_child_run child0 step_waits_for_person", st_ch0, b_ch0)
    if b_ch0["decision"]["kind"] != "execute":
        raise RuntimeError(
            f"expected child0 execute (step_waits_for_person) for tl_parent_human_child_run, got {err_code(b_ch0)}"
        )
    state["tl_parent_human_child_run"] = {
        "run_id": th_cur["run_id"],
        "children": [
            {"child_run_id": ch0["child_run_id"], "run_token": b_ch0["run_token"]},
            {"child_run_id": th_children[1]["child_run_id"]},
        ],
    }

    # (c) single run close to 24h limit + 3 idle-sweep control runs (30h, closed as run_expired)
    for key, title in (
        ("tl_close_to_limit_run", "Time-limit close to 24h"),
        ("tl_control_pre_run", "Time-limit control pre-move"),
        ("tl_control_restore_run", "Time-limit control restore"),
        ("tl_control_move_run", "Time-limit control move"),
    ):
        st_tl, _, b_tl = d.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "hold-notes", "issue": make_issue(title, []), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        assert_ok(f"seed {key}", st_tl, b_tl, workflow_id="hold-notes")
        state[key] = cursor_from_start(b_tl)

    # 3 Desktop retention control runs: finished at seed time so parked-run sweep ignores them
    # and Desktop retention (>46h idle) deterministically deletes them on both versions.
    for key, title in (
        ("tl_ret_control_pre_run", "Retention control pre-move"),
        ("tl_ret_control_restore_run", "Retention control restore"),
        ("tl_ret_control_move_run", "Retention control move"),
    ):
        st_tl, _, b_tl = d.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "hold-notes", "issue": make_issue(title, []), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        assert_ok(f"seed {key}", st_tl, b_tl, workflow_id="hold-notes")
        cur_ret = cursor_from_start(b_tl)
        st_c, _, b_c = d.request(
            "POST",
            "/v1/workflows/open/cancel",
            {"run_id": cur_ret["run_id"]},
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"seed {key} finish", st_c, b_c)
        state[key] = cur_ret

    # Desktop runs 4, 5 & 6: untouched during after-move so they verify cleanly after backup restore
    # without colliding with Redis position high-water marks from after-move.
    state["restore_nested_run"] = seed_split_work("Nested sub-flow restore")
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Restore step wait", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed restore_step_run", st, body)
    state["restore_step_run"] = cursor_from_start(body)

    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Restore human wait", ["docs", "plan-approval"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed restore_human_run start", st, body)
    rhr = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": rhr["run_token"],
            "step_seq": rhr["step_seq"],
            "stage_id": rhr["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed restore_human_run step", st, body)
    if body["decision"]["kind"] != "await_human":
        raise RuntimeError(f"expected await_human for restore_human_run, got {err_code(body)}")
    state["restore_human_run"] = {
        "run_id": rhr["run_id"],
        "run_token": body["run_token"],
        "wait_id": body["decision"]["body"]["wait_id"],
    }

    # Desktop run 7 (finished-before-move replay + upgraded-cell read proof): drive hold-notes
    # to complete on old cells (without client_request_id, which is not a next-step field) and
    # save the full ending response + pre-move events snapshot.
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hold-notes", "issue": make_issue("Finished pre-move run", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed finished_run start", st, body)
    fr = cursor_from_start(body)
    st, _, s1 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": fr["run_token"],
            "step_seq": fr["step_seq"],
            "stage_id": fr["stage_id"],
            "receipt": make_receipt([], executed_role="developer"),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed finished_run step 1", st, s1)
    if s1["decision"]["kind"] != "execute":
        raise RuntimeError(f"expected execute for finished_run step 1, got {err_code(s1)}")
    last_rcpt = make_receipt([], executed_role="developer")
    last_step_seq = s1["decision"]["body"]["step_seq"]
    last_stage_id = s1["decision"]["body"]["stage_id"]
    st, _, s2 = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": s1["run_token"],
            "step_seq": last_step_seq,
            "stage_id": last_stage_id,
            "receipt": last_rcpt,
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed finished_run finish", st, s2)
    if s2["decision"]["kind"] != "complete":
        raise RuntimeError(f"expected complete for finished_run, got {err_code(s2)}")
    st_ev, _, pre_ev = d.request(
        "POST",
        "/v1/workflows/events",
        {"run_token": s2["run_token"]},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed finished_run /events", st_ev, pre_ev)
    verify_seed_finished_events(pre_ev)
    state["finished_run"] = {
        "run_id": fr["run_id"],
        "last_run_token": s1["run_token"],
        "last_step_seq": last_step_seq,
        "last_stage_id": last_stage_id,
        "last_receipt": last_rcpt,
        "ending_response": s2,
        "ending_run_token": s2["run_token"],
        "pre_move_events": pre_ev.get("events", []),
    }

    # Record pre-move active-list snapshot for core runs (stage, waiting kind, step_seq, child count)
    # so after-move and after-restore verify sweeps did not alter any live run.
    st_act, _, b_act = d.request("POST", "/v1/workflows/active", {}, caps=CAP_BY_RUN_ID, retries=3)
    assert_ok("seed /v1/workflows/active snapshot", st_act, b_act)
    act_by_id = {r["run_id"]: r for r in b_act.get("runs", []) if isinstance(r, dict) and isinstance(r.get("run_id"), str)}
    pre_snap: dict[str, dict[str, Any]] = {}
    for key in ("step_run", "human_run", "fanout_cycle_run", "nested_subflow_run", "restore_step_run", "restore_human_run", "restore_nested_run"):
        rid = state[key]["run_id"]
        entry = act_by_id.get(rid)
        if entry is None:
            raise RuntimeError(f"seed active snapshot missing {key}")
        pre_snap[key] = {
            "stage_id": entry.get("stage_id"),
            "step_seq": entry.get("step_seq"),
            "waiting_for": entry.get("waiting_for"),
            "child_count": len(entry.get("child_states") or []),
        }
    state["pre_move_active_snapshot"] = pre_snap

    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(">>> Seeded desktop runs (move + interrupted resume + fanout + nested + read-notes + cancel + time-limit + finished + restore sets) and SaaS control run")


def cmd_seed_timer(gateway_url: str, key_dir: Path, state_path: Path, timeout_s: int) -> None:
    """Seed a human-wait run with durable DelayFor timeout right before closing the pool."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {
            "workflow_id": "desktop-issue-cycle",
            "issue": make_issue("Overdue timer run", ["docs", "plan-approval", f"wait-timeout:{timeout_s}"]),
            "protocol_version": "v2",
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed timer_run start", st, body)
    tr = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": tr["run_token"],
            "step_seq": tr["step_seq"],
            "stage_id": tr["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed timer_run await_human", st, body)
    if body["decision"]["kind"] != "await_human":
        raise RuntimeError(f"expected await_human for timer_run, got {err_code(body)}")
    exp_ms = body["decision"]["body"].get("expires_at_ms")
    if not isinstance(exp_ms, int) or exp_ms <= int(time.time() * 1000) + 15000:
        raise RuntimeError("timer_run missing future expires_at_ms")
    state["timer_run"] = {
        "run_id": tr["run_id"],
        "run_token": body["run_token"],
        "wait_id": body["decision"]["body"]["wait_id"],
        "expires_at_ms": exp_ms,
    }
    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(f">>> Seeded timer_run (wait-timeout:{timeout_s}s)")


def cmd_verify_timer(gateway_url: str, key_dir: Path, state_path: Path, stop_confirmed_ms: int) -> None:
    """
    Verify overdue timer fired exactly once AFTER both old containers stopped.
    Reads /v1/workflows/events FIRST without calling /continue (which can repair
    a timer itself). Note: the timer may fire when the first new cell starts,
    before the gateway opens; the guarantee is one expiry and one finish after stop.
    """
    state = json.loads(state_path.read_text(encoding="utf-8"))
    tr = state["timer_run"]
    d = build_clients(gateway_url, key_dir)["desktop"]

    def check_events(ev_body: dict[str, Any]) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
        evs = [e for e in ev_body.get("events", []) if isinstance(e, dict)]
        exp = [e for e in evs if e.get("kind") == "run.human_wait_expired"]
        fin = [e for e in evs if e.get("kind") == "run.finished"]
        return exp, fin

    exp_events: list[dict[str, Any]] = []
    fin_events: list[dict[str, Any]] = []
    deadline_s = time.monotonic() + 60.0
    while time.monotonic() < deadline_s:
        st_e, _, ev_body = d.request(
            "POST",
            "/v1/workflows/events",
            {"run_token": tr["run_token"]},
            caps=CAP_BY_RUN_ID,
            retries=3,
        )
        assert_ok("[after-move] timer_run /events poll", st_e, ev_body)
        exp_events, fin_events = check_events(ev_body)
        if exp_events and fin_events:
            break
        time.sleep(1.5)

    if len(exp_events) != 1 or len(fin_events) != 1:
        raise RuntimeError(
            f"[after-move] timer_run expected 1 expiry & 1 finish in /events, "
            f"got expiry={len(exp_events)} finish={len(fin_events)}"
        )
    exp_ev = exp_events[0]
    fin_ev = fin_events[0]
    if exp_ev.get("wait_id") != tr["wait_id"]:
        raise RuntimeError("[after-move] timer_run expiry wait_id mismatch")
    if not isinstance(exp_ev.get("at_ms"), int) or exp_ev["at_ms"] < stop_confirmed_ms:
        raise RuntimeError(
            "[after-move] timer_run expiry timestamp missing or earlier than stop confirmation"
        )
    if fin_ev.get("outcome") != "halted" or fin_ev.get("reason_code") != "wait_expired":
        raise RuntimeError(
            "[after-move] timer_run finish did not have expected outcome halted/wait_expired"
        )
    if not isinstance(fin_ev.get("at_ms"), int) or fin_ev["at_ms"] < stop_confirmed_ms:
        raise RuntimeError(
            "[after-move] timer_run finish timestamp missing or earlier than stop confirmation"
        )

    # Re-read /events 3s later to confirm no second firing occurred across the two cells.
    time.sleep(3.0)
    st_e2, _, ev_body2 = d.request(
        "POST",
        "/v1/workflows/events",
        {"run_token": tr["run_token"]},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    assert_ok("[after-move] timer_run /events re-check", st_e2, ev_body2)
    exp2, fin2 = check_events(ev_body2)
    if len(exp2) != 1 or len(fin2) != 1 or exp2[0].get("wait_id") != tr["wait_id"]:
        raise RuntimeError(
            f"[after-move] timer_run duplicate firing detected: expiry={len(exp2)} finish={len(fin2)}"
        )
    print(
        ">>> [after-move] overdue timer_run /events (no /continue): "
        "1 run.human_wait_expired (matching wait_id) + 1 run.finished (halted/wait_expired), both after stop"
    )


def cmd_verify_finished_cell(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """
    Direct read of finished_run through /v1/workflows/events (which gateway always forwards
    to /internal/brain/v1/workflows/events on the upgraded cell, never served from Redis).
    """
    state = json.loads(state_path.read_text(encoding="utf-8"))
    fin = state["finished_run"]
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/events",
        {"run_token": fin["ending_run_token"]},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    assert_ok("[after-move] finished_run /events (upgraded cell)", st, body)
    if body.get("run_id") != fin["run_id"]:
        raise RuntimeError("[after-move] finished_run /events run_id mismatch")
    if body.get("events") != fin["pre_move_events"]:
        raise RuntimeError("[after-move] finished_run /events on upgraded cell differed from pre-move events")
    print(">>> [after-move] finished_run /events on upgraded cell: exact same instance & complete ending ledger")


def cmd_verify_before_move(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Record the responses before the move for the two runs that go on after it."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]

    # 1. The interrupted resume.
    interrupted = state["interrupted_resume_run"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": interrupted["run_token"],
            "step_seq": interrupted["step_seq"],
            "stage_id": interrupted["stage_id"],
            "receipt": make_receipt([], executed_role="developer"),
        },
        caps=CAP_BY_RUN_ID,
        retries=1,
    )
    if st != 409:
        raise RuntimeError(f"[before-move] expected HTTP 409 for interrupted_resume_run, got HTTP {st} code={err_code(body)}")
    print(f">>> [before-move] interrupted_resume_run: response verified")

    # 2. The issue cycle that waits for its subtasks (7b9904a already has #908).
    fc = state["fanout_cycle_run"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/continue",
        {"run_id": fc["run_id"]},
        caps=CAP_BY_RUN_ID,
        retries=1,
    )
    assert_ok("[before-move] fanout_cycle_run /continue", st, body)
    assert_continue_outcome("[before-move] fanout_cycle_run /continue", body)
    children = body.get("next", {}).get("decision", {}).get("body", {}).get("children", [])
    if len(children) != 2:
        raise RuntimeError(f"[before-move] fanout_cycle_run expected 2 live children, got {len(children)}")
    print(f">>> [before-move] fanout_cycle_run /continue: HTTP 200 outcome=continued (2 live children)")


def cmd_check_saas(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    s = build_clients(gateway_url, key_dir)["saas"]
    st, _, body = s.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hosted-notes", "issue": make_issue("SaaS probe", []), "protocol_version": "v2"},
        caps=CAP_BASE,
        retries=3,
    )
    assert_ok("saas probe start", st, body)
    cur = cursor_from_start(body)
    role = body["directive"].get("role", "developer")
    for _ in range(8):
        st, _, body = s.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": cur["run_token"],
                "step_seq": cur["step_seq"],
                "stage_id": cur["stage_id"],
                "receipt": make_receipt([], executed_role=role),
            },
            caps=CAP_BASE,
            retries=3,
        )
        assert_ok("saas probe step", st, body)
        kind = body["decision"]["kind"]
        if kind in ("complete", "halt", "escalate", "not_delivered"):
            print(f">>> SaaS pool live probe passed ({kind})")
            return
        if kind != "execute":
            raise RuntimeError(f"saas probe unexpected {err_code(body)}")
        nxt = body["decision"]["body"]
        cur = {
            "run_token": body["run_token"],
            "step_seq": nxt["step_seq"],
            "stage_id": nxt["stage_id"],
        }
        role = nxt.get("role", role)
    raise RuntimeError("saas probe did not finish within 8 steps")


def cmd_check_closed_pool(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Verify all 6 Desktop endpoints return 503 CELL.UNAVAILABLE + Retry-After while pool is closed."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]
    sr = state["step_run"]
    hr = state["human_run"]
    cr = state["continue_run"]

    checks = [
        (
            "POST /v1/workflows/start",
            "/v1/workflows/start",
            {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Closed start", ["docs"]), "protocol_version": "v2"},
        ),
        (
            "POST /v1/workflows/next-step",
            "/v1/workflows/next-step",
            {
                "run_token": sr["run_token"],
                "step_seq": sr["step_seq"],
                "stage_id": sr["stage_id"],
                "receipt": make_receipt(["plan"]),
            },
        ),
        (
            "POST /v1/workflows/respond",
            "/v1/workflows/respond",
            {
                "run_token": hr["run_token"],
                "wait_id": hr["wait_id"],
                "choice": "approve",
                "answered_by": "user",
            },
        ),
        ("POST /v1/workflows/continue", "/v1/workflows/continue", {"run_id": cr["run_id"]}),
        ("POST /v1/workflows/active", "/v1/workflows/active", {}),
        ("POST /v1/workflows/open", "/v1/workflows/open", {}),
    ]
    run_closed_pool_checks(d, checks)


def cmd_check_pool_offline(gateway_url: str, key_dir: Path) -> None:
    """Verify desktop pool remains closed (503 CELL.UNAVAILABLE + Retry-After) after a failure drill."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    checks = [
        (
            "POST /v1/workflows/start",
            "/v1/workflows/start",
            {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Closed probe", ["docs"]), "protocol_version": "v2"},
        ),
        ("POST /v1/workflows/active", "/v1/workflows/active", {}),
        ("POST /v1/workflows/open", "/v1/workflows/open", {}),
    ]
    run_closed_pool_checks(d, checks)


def cmd_check_pool_open(gateway_url: str, key_dir: Path) -> None:
    """Verify the desktop pool answers right away after a move went back by itself."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    for path in ("/v1/workflows/active", "/v1/workflows/open"):
        st, _, body = d.request("POST", path, {}, caps=CAP_BY_RUN_ID, retries=5)
        assert_ok(f"[went-back] POST {path}", st, body)
    print(">>> [went-back] desktop pool answers again")


def cmd_check_hold_succeeds(gateway_url: str, key_dir: Path) -> None:
    """Verify requests sent just before reopening are held while closed and return HTTP 200 on reopen."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    checks = [
        ("POST /v1/workflows/active", "/v1/workflows/active", {}),
        ("POST /v1/workflows/open", "/v1/workflows/open", {}),
    ]

    def one(item: tuple[str, str, dict[str, Any]]) -> None:
        label, path, payload = item
        t0 = time.monotonic()
        st, _, body = d.request(
            "POST",
            path,
            payload,
            caps=CAP_BY_RUN_ID,
            retries=1,
            timeout=CLOSED_POOL_REQUEST_TIMEOUT,
        )
        elapsed = time.monotonic() - t0
        assert_ok(f"[hold-reopen] {label}", st, body)
        if elapsed < 1.5:
            raise RuntimeError(f"[hold-reopen] {label}: answered in {elapsed:.1f}s (expected >= 1.5s hold)")
        if len(body.get("runs", [])) < 1:
            raise RuntimeError(f"[hold-reopen] {label}: returned empty runs list")
        print(f">>> [hold-reopen] {label}: held {elapsed:.1f}s -> HTTP 200")

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(checks)) as pool:
        for fut in [pool.submit(one, item) for item in checks]:
            fut.result()


ACTIVE_RUNS_LIMIT = 50


def verify_active_runs(
    body: Any,
    expected_orig: set[str],
    allowed_ids: set[str],
    label: str,
    limit: int = ACTIVE_RUNS_LIMIT,
    aged_orig: frozenset[str] = frozenset(),
) -> set[str]:
    """
    Validate a POST /v1/workflows/active response:
    - refuse incomplete responses
    - enforce the endpoint's 50-run limit (and exact count when total <= limit,
      or full limit when total > limit)
    - refuse duplicate run IDs
    - refuse any run ID outside originals + clones (allowed_ids)
    - require all expected original open run IDs to be present; the list holds the most
      recently updated runs first, so when it is full the runs the rehearsal aged itself
      (aged_orig) may be left out, and only when the answer says `more`
    """
    if not isinstance(body, dict):
        raise RuntimeError(f"{label}: non-object response")
    if body.get("incomplete", False) is not False:
        raise RuntimeError(f"{label}: refused incomplete response")
    runs = body.get("runs")
    if not isinstance(runs, list):
        raise RuntimeError(f"{label}: missing runs list")
    if len(runs) > limit:
        raise RuntimeError(f"{label}: returned {len(runs)} runs, exceeding limit {limit}")
    seen: set[str] = set()
    for entry in runs:
        if not isinstance(entry, dict) or not isinstance(entry.get("run_id"), str) or not entry["run_id"]:
            raise RuntimeError(f"{label}: malformed run entry")
        rid = entry["run_id"]
        if rid in seen:
            raise RuntimeError(f"{label}: duplicate run_id in response")
        seen.add(rid)
    unexpected = seen - allowed_ids
    if unexpected:
        raise RuntimeError(
            f"{label}: {len(unexpected)} unexpected run id(s) outside expected originals + clones"
        )
    want_count = min(len(allowed_ids), limit)
    if len(seen) != want_count:
        raise RuntimeError(
            f"{label}: returned {len(seen)} runs, expected {want_count} (total allowed={len(allowed_ids)}, limit={limit})"
        )
    is_cut = len(allowed_ids) > limit
    if is_cut and body.get("more") is not True:
        raise RuntimeError(f"{label}: a full list did not say that there are more runs")
    missing_orig = expected_orig - seen
    if is_cut:
        missing_orig -= aged_orig
    if missing_orig:
        raise RuntimeError(
            f"{label}: missing {len(missing_orig)} expected original run(s)"
        )
    return seen


def cmd_verify_reopened(
    gateway_url: str,
    key_dir: Path,
    state_path: Path,
    phase: str,
    seed_state_path: Path | None = None,
) -> None:
    """Verify Desktop requests succeed after reopening (or restoring) the pool."""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import seed  # type: ignore

    state = json.loads(state_path.read_text(encoding="utf-8"))
    clients = build_clients(gateway_url, key_dir)
    d = clients["desktop"]
    if phase == "after-restore":
        sr = state["restore_step_run"]
        hr = state["restore_human_run"]
    else:
        sr = state["step_run"]
        hr = state["human_run"]
    cr = state["continue_run"]

    expected_orig = seed.expected_desktop_open_originals(state, phase)
    expected_open = set(expected_orig)
    if seed_state_path is not None and seed_state_path.is_file():
        seed_state = json.loads(seed_state_path.read_text(encoding="utf-8"))
        open_count = int(seed_state["desktop"]["open_count"])
        expected_open.update(
            seed.clone_corr_id("desktop", "open", i) for i in range(1, open_count + 1)
        )

    # 1. /v1/workflows/active: no duplicates, no id outside originals + clones,
    #    respecting the 50-run limit, and every expected original open run present by id.
    st, _, body = d.request("POST", "/v1/workflows/active", {}, caps=CAP_BY_RUN_ID, retries=5)
    assert_ok(f"[{phase}] /v1/workflows/active", st, body)
    active_ids = verify_active_runs(
        body,
        expected_orig,
        expected_open,
        f"[{phase}] /v1/workflows/active",
        limit=ACTIVE_RUNS_LIMIT,
        # Moved 23 to 48 hours back by age_time_limit_runs; /open below lists every one of them.
        aged_orig=frozenset(
            state[key]["run_id"] for key in seed.AGED_DESKTOP_RUN_KEYS if key in state
        ),
    )
    print(
        f">>> [{phase}] POST /v1/workflows/active: HTTP 200 "
        f"({len(active_ids)} unique runs within limit {ACTIVE_RUNS_LIMIT}, "
        f"{len(expected_orig & active_ids)} of {len(expected_orig)} original runs in it, the others are aged ones)"
    )

    # 1b: compare active entries of core runs against pre-move snapshot
    #     (proving sweeps did not close or alter stage/step/waiting/children).
    pre_snap = state.get("pre_move_active_snapshot")
    if isinstance(pre_snap, dict):
        act_by_id = {
            r["run_id"]: r
            for r in body.get("runs", [])
            if isinstance(r, dict) and isinstance(r.get("run_id"), str)
        }
        check_keys = (
            ("restore_step_run", "restore_human_run", "restore_nested_run", "step_run", "human_run", "fanout_cycle_run", "nested_subflow_run")
            if phase == "after-restore"
            else ("step_run", "human_run", "fanout_cycle_run", "nested_subflow_run")
        )
        for key in check_keys:
            if key not in state or key not in pre_snap:
                continue
            rid = state[key]["run_id"]
            entry = act_by_id.get(rid)
            if entry is None:
                raise RuntimeError(f"[{phase}] sweep stability snapshot check: {key} missing from /active")
            want = pre_snap[key]
            got = {
                "stage_id": entry.get("stage_id"),
                "step_seq": entry.get("step_seq"),
                "waiting_for": entry.get("waiting_for"),
                "child_count": len(entry.get("child_states") or []),
            }
            if got != want:
                raise RuntimeError(
                    f"[{phase}] sweep stability snapshot check: {key} changed across move/sweeps "
                    f"(stage/step/waiting/children mismatch)"
                )
        print(f">>> [{phase}] sweep stability: {len(check_keys)} core runs unchanged in stage/step/waiting/children")

    # 2. /v1/workflows/open: page through to the end, refuse incomplete, exact set check.
    def fetch_open_page(after_cursor: dict[str, Any] | None) -> dict[str, Any]:
        req_body: dict[str, Any] = {}
        if after_cursor is not None:
            req_body["after"] = after_cursor
        st_o, _, body_o = d.request(
            "POST", "/v1/workflows/open", req_body, caps=CAP_BY_RUN_ID, retries=5
        )
        assert_ok(f"[{phase}] /v1/workflows/open", st_o, body_o)
        return body_o

    seen_open, open_pages = seed.collect_and_verify_open_runs(
        fetch_open_page, expected_open, f"[{phase}] /v1/workflows/open"
    )
    print(
        f">>> [{phase}] POST /v1/workflows/open: HTTP 200 "
        f"({open_pages} page(s), exact {len(seen_open)} open runs verified)"
    )

    # 2b: ownership isolation — another Desktop seat sees 0 runs in /active & /open,
    #     and SaaS seat sees 0 of Desktop's runs in /active & /open.
    other_d = clients.get("desktop_other")
    if other_d is not None:
        for ep in ("/v1/workflows/active", "/v1/workflows/open"):
            st_od, _, b_od = other_d.request("POST", ep, {}, caps=CAP_BY_RUN_ID, retries=5)
            assert_ok(f"[{phase}] desktop_other {ep}", st_od, b_od)
            if b_od.get("runs"):
                raise RuntimeError(f"[{phase}] #923 ownership isolation: desktop_other saw runs on {ep}")
    saas_c = clients.get("saas")
    if saas_c is not None and expected_orig:
        for ep in ("/v1/workflows/active", "/v1/workflows/open"):
            st_s, _, b_s = saas_c.request("POST", ep, {}, caps=CAP_BY_RUN_ID, retries=5)
            assert_ok(f"[{phase}] saas {ep}", st_s, b_s)
            saas_ids = {r.get("run_id") for r in b_s.get("runs", []) if isinstance(r, dict)}
            if saas_ids & expected_orig:
                raise RuntimeError(f"[{phase}] ownership isolation: saas saw desktop run on {ep}")
        print(f">>> [{phase}] ownership isolation: desktop_other=0 runs, saas=0 desktop runs")

    # 3. /v1/workflows/continue (fresh on after-move; also works on restore_step_run)
    cont_id = cr["run_id"] if phase != "after-restore" else sr["run_id"]
    if phase != "after-restore":
        st, _, body = d.request("POST", "/v1/workflows/continue", {"run_id": cont_id}, caps=CAP_BY_RUN_ID, retries=5)
        assert_ok(f"[{phase}] /v1/workflows/continue", st, body)
        assert_continue_outcome(f"[{phase}] /continue", body)
        print(f">>> [{phase}] POST /v1/workflows/continue: HTTP 200 outcome=continued")

    # 4. /v1/workflows/next-step: drive step_run (or restore_step_run) all the way to complete!
    step_stages = drive_cycle_to_complete(
        d,
        sr["run_token"],
        sr["step_seq"],
        sr["stage_id"],
        f"[{phase}] step_run",
    )
    print(f">>> [{phase}] step_run completed: {' -> '.join(step_stages)}")

    # 5. /v1/workflows/respond: answer human_run (or restore_human_run) and drive all the way to complete!
    st, _, body = d.request(
        "POST",
        "/v1/workflows/respond",
        {
            "run_token": hr["run_token"],
            "wait_id": hr["wait_id"],
            "choice": "approve",
            "answered_by": "user",
        },
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{phase}] /v1/workflows/respond", st, body)
    if body["decision"]["kind"] != "execute":
        raise RuntimeError(f"[{phase}] /respond expected execute, got {err_code(body)}")
    human_stages = drive_cycle_to_complete(
        d,
        body["run_token"],
        body["decision"]["body"]["step_seq"],
        body["decision"]["body"]["stage_id"],
        f"[{phase}] human_run",
    )
    print(f">>> [{phase}] human_run responded & completed: approve -> {' -> '.join(human_stages)}")

    # 5b (Addition 2): reading flow (read-notes) delivers_changes across move & restore.
    if "read_notes_run" in state:
        rn = state["read_notes_run"]
        want_new_delivers = phase == "after-restore"
        # Catalog delivers_changes: false on engine 29 (after-move), true on 7b9904a (after-restore).
        cat_dc = catalog_delivers_changes(d, "read-notes", f"[{phase}]")
        if cat_dc is not want_new_delivers:
            raise RuntimeError(
                f"[{phase}] read-notes catalog delivers_changes={cat_dc!r}, expected {want_new_delivers!r}"
            )
        # New start delivers_changes: false on engine 29, true on 7b9904a.
        st_new, _, b_new = d.request(
            "POST",
            "/v1/workflows/start",
            {
                "workflow_id": "read-notes",
                "issue": make_issue(f"Fresh read-notes {phase}", []),
                "protocol_version": "v2",
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"[{phase}] read_notes new start", st_new, b_new)
        if b_new.get("delivers_changes") is not want_new_delivers:
            raise RuntimeError(
                f"[{phase}] read_notes new start delivers_changes={b_new.get('delivers_changes')!r}, expected {want_new_delivers!r}"
            )
        # Finish the fresh read-notes run so it doesn't linger in /open.
        fresh_cur = cursor_from_start(b_new)
        st_fn, _, b_fn = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": fresh_cur["run_token"],
                "step_seq": fresh_cur["step_seq"],
                "stage_id": fresh_cur["stage_id"],
                "receipt": make_receipt([], executed_role="developer"),
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"[{phase}] fresh read_notes finish", st_fn, b_fn)
        if b_fn["decision"]["kind"] != "complete":
            raise RuntimeError(f"[{phase}] fresh read_notes expected complete, got {err_code(b_fn)}")
        if phase == "after-move":
            # Also finish the original read_notes_run on engine 29.
            st_fo, _, b_fo = d.request(
                "POST",
                "/v1/workflows/next-step",
                {
                    "run_token": rn["run_token"],
                    "step_seq": rn["step_seq"],
                    "stage_id": rn["stage_id"],
                    "receipt": make_receipt([], executed_role="developer"),
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok(f"[{phase}] original read_notes finish", st_fo, b_fo)
            if b_fo["decision"]["kind"] != "complete":
                raise RuntimeError(f"[{phase}] original read_notes expected complete, got {err_code(b_fo)}")
        print(
            f">>> [{phase}] read-notes delivers_changes: catalog={cat_dc} new_start={b_new.get('delivers_changes')}"
        )

    # 6. /v1/workflows/start
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Post-reopen start", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{phase}] /v1/workflows/start", st, body)
    state.setdefault("post_reopen_runs", []).append(body["run_id"])
    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(f">>> [{phase}] POST /v1/workflows/start: HTTP 200 -> {body['directive']['stage_id']}")

    def finish_nested_split_work(label: str, nested: dict[str, Any]) -> None:
        summaries = []
        items = []
        for idx, ch in enumerate(nested["children"]):
            st_c, _, b_c = d.request(
                "POST",
                "/v1/workflows/next-step",
                {
                    "run_token": ch["run_token"],
                    "step_seq": ch["step_seq"],
                    "stage_id": ch["stage_id"],
                    "receipt": make_receipt([], executed_role=ch["role"]),
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok(f"[{phase}] {label} child {idx}", st_c, b_c)
            if b_c["decision"]["kind"] != "complete":
                raise RuntimeError(f"[{phase}] {label} child {idx} expected complete, got {err_code(b_c)}")
            summaries.append(
                {
                    "child_run_id": ch["child_run_id"],
                    "outcome": "completed",
                    "completion_proof": b_c["run_token"],
                }
            )
            items.append({"id": ch["target"], "status": "succeeded"})
        fan_in = make_receipt([])
        fan_in["child_summaries"] = summaries
        fan_in["items"] = items
        st_p, _, b_p = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": nested["run_token"],
                "step_seq": nested["step_seq"],
                "stage_id": nested["stage_id"],
                "receipt": fan_in,
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"[{phase}] {label} parent fan-in", st_p, b_p)
        if b_p["decision"]["kind"] != "complete":
            raise RuntimeError(f"[{phase}] {label} parent expected complete, got {err_code(b_p)}")
        print(f">>> [{phase}] {label} (nested sub-flow): children + parent completed")

    if phase == "after-move":
        # 7. The interrupted resume goes on (#916, TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true).
        interrupted = state["interrupted_resume_run"]
        st, _, body = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": interrupted["run_token"],
                "step_seq": interrupted["step_seq"],
                "stage_id": interrupted["stage_id"],
                "receipt": make_receipt([], executed_role="developer"),
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok("[after-move] interrupted_resume_run recovery", st, body)
        if body["decision"]["kind"] != "execute":
            raise RuntimeError(f"[after-move] interrupted_resume_run expected execute, got {err_code(body)}")
        print(f">>> [after-move] interrupted_resume_run continued after the move: HTTP 200 -> {body['decision']['body']['stage_id']}")

        # 8. Issue cycle waiting for subtasks (#908 proof): /continue returns 200,
        #    both children complete, and parent advances past fan-in to verify.
        fc_id = state["fanout_cycle_run"]["run_id"]
        proofs = []
        for left in (2, 1):
            st, _, body = d.request(
                "POST",
                "/v1/workflows/continue",
                {"run_id": fc_id},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok(f"[after-move] fanout_cycle /continue ({left} left)", st, body)
            assert_continue_outcome("[after-move] fanout_cycle /continue", body)
            dec = body["next"]["decision"]
            children = dec["body"].get("children", [])
            if len(children) != left:
                raise RuntimeError(f"[after-move] fanout_cycle expected {left} live children, got {len(children)}")
            ch = children[0]
            ch_tok = ch["child_run_token"]
            ch_seq = ch["directive"]["step_seq"]
            ch_stage = ch["directive"]["stage_id"]
            st1, _, b1 = d.request(
                "POST",
                "/v1/workflows/next-step",
                {
                    "run_token": ch_tok,
                    "step_seq": ch_seq,
                    "stage_id": ch_stage,
                    "receipt": make_receipt(["patch"]),
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] fanout child implement", st1, b1)
            if b1["decision"]["kind"] != "execute":
                raise RuntimeError(f"[after-move] fanout child expected execute, got {err_code(b1)}")
            st2, _, b2 = d.request(
                "POST",
                "/v1/workflows/next-step",
                {
                    "run_token": b1["run_token"],
                    "step_seq": b1["decision"]["body"]["step_seq"],
                    "stage_id": b1["decision"]["body"]["stage_id"],
                    "receipt": make_receipt(["test_report"]),
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] fanout child verify", st2, b2)
            if b2["decision"]["kind"] != "complete":
                raise RuntimeError(f"[after-move] fanout child expected complete, got {err_code(b2)}")
            proofs.append((ch["child_run_id"], b2["run_token"]))

        st, _, body = d.request(
            "POST",
            "/v1/workflows/continue",
            {"run_id": fc_id},
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok("[after-move] fanout_cycle /continue (fan-in)", st, body)
        nxt = body["next"]
        dec_body = nxt["decision"]["body"]
        if dec_body.get("children"):
            raise RuntimeError("[after-move] fanout_cycle still had live children after both completed")
        join_rcpt = make_receipt([])
        join_rcpt["child_summaries"] = [
            {"child_run_id": cid, "outcome": "completed", "completion_proof": prf}
            for cid, prf in proofs
        ]
        st, _, body = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": nxt["run_token"],
                "step_seq": dec_body["step_seq"],
                "stage_id": dec_body["stage_id"],
                "receipt": join_rcpt,
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok("[after-move] fanout_cycle fan-in", st, body)
        if body["decision"]["kind"] != "execute" or body["decision"]["body"]["stage_id"] != "verify":
            raise RuntimeError(f"[after-move] fanout_cycle fan-in expected verify, got {err_code(body)}")
        fc_stages = drive_cycle_to_complete(
            d,
            body["run_token"],
            body["decision"]["body"]["step_seq"],
            body["decision"]["body"]["stage_id"],
            "[after-move] fanout_cycle_run",
        )
        print(
            f">>> [after-move] fanout_cycle_run /continue -> children completed -> fan-in -> "
            f"{' -> '.join(fc_stages)}"
        )

        # 9. Nested sub-flow (split-work -> contract-part) started on old cells completes on new cells.
        finish_nested_split_work("nested_subflow_run", state["nested_subflow_run"])

        # 9b: Cancel an extra waiting parent with children; children end too;
        #     repeated cancel returns identical outcome, done_actions, and open_actions.
        if "cancel_parent_run" in state:
            cp = state["cancel_parent_run"]
            st_c1, _, b_c1 = d.request(
                "POST",
                "/v1/workflows/open/cancel",
                {"run_id": cp["run_id"]},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] cancel_parent_run 1st cancel", st_c1, b_c1)
            if b_c1.get("outcome") != "cancelled":
                raise RuntimeError(f"[after-move] cancel_parent_run expected cancelled, got {err_code(b_c1)}")
            st_c2, _, b_c2 = d.request(
                "POST",
                "/v1/workflows/open/cancel",
                {"run_id": cp["run_id"]},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] cancel_parent_run 2nd cancel", st_c2, b_c2)
            if (
                b_c2.get("outcome") != b_c1.get("outcome")
                or b_c2.get("done_actions") != b_c1.get("done_actions")
                or b_c2.get("open_actions") != b_c1.get("open_actions")
            ):
                raise RuntimeError("[after-move] repeated cancel differed in outcome/done_actions/open_actions")
            for idx, ch in enumerate(cp["children"]):
                st_ce, _, b_ce = d.request(
                    "POST",
                    "/v1/workflows/events",
                    {"run_token": ch["run_token"]},
                    caps=CAP_BY_RUN_ID,
                    retries=5,
                )
                assert_ok(f"[after-move] cancel_parent child {idx} /events", st_ce, b_ce)
                fin_evs = [
                    e for e in b_ce.get("events", [])
                    if isinstance(e, dict) and e.get("kind") == "run.finished" and e.get("outcome") == "cancelled"
                ]
                if len(fin_evs) != 1:
                    raise RuntimeError(f"[after-move] cancel_parent child {idx} did not end cancelled")
            print(
                ">>> [after-move] cancel_parent_run: parent & 2 children cancelled; "
                "repeated cancel matched outcome, done_actions, and open_actions"
            )

        # Case (e): explicit cancel of 3-level tree where middle subtask finished normally
        # while grandchild stayed live -> every unfinished part ends; repeated cancel matches.
        if "cancel_3level_run" in state:
            c3 = state["cancel_3level_run"]
            st_3c1, _, b_3c1 = d.request(
                "POST",
                "/v1/workflows/open/cancel",
                {"run_id": c3["run_id"]},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] cancel_3level_run 1st cancel", st_3c1, b_3c1)
            if b_3c1.get("outcome") != "cancelled":
                raise RuntimeError(f"[after-move] cancel_3level_run expected cancelled, got {err_code(b_3c1)}")
            st_3c2, _, b_3c2 = d.request(
                "POST",
                "/v1/workflows/open/cancel",
                {"run_id": c3["run_id"]},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] cancel_3level_run 2nd cancel", st_3c2, b_3c2)
            if (
                b_3c2.get("outcome") != b_3c1.get("outcome")
                or b_3c2.get("done_actions") != b_3c1.get("done_actions")
                or b_3c2.get("open_actions") != b_3c1.get("open_actions")
            ):
                raise RuntimeError("[after-move] cancel_3level_run repeated cancel differed")
            st_le, _, b_le = d.request(
                "POST",
                "/v1/workflows/events",
                {"run_token": c3["leaf_run_token"]},
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] cancel_3level_run leaf /events", st_le, b_le)
            leaf_fin = [
                e for e in b_le.get("events", [])
                if isinstance(e, dict) and e.get("kind") == "run.finished" and e.get("outcome") == "cancelled"
            ]
            if len(leaf_fin) != 1:
                raise RuntimeError("[after-move] cancel_3level_run grandchild did not end with 1 cancelled event")
            print(
                ">>> [after-move] case (e) cancel_3level_run: root & live grandchild below finished subtask ended; "
                "repeated cancel matched"
            )

        # 9c (Time-limit parity): answer >24h tl_question_run and finish it;
        #     advance 23h tl_close_to_limit_run to complete.
        if "tl_question_run" in state:
            tq = state["tl_question_run"]
            st_tq, _, b_tq = d.request(
                "POST",
                "/v1/workflows/respond",
                {
                    "run_token": tq["run_token"],
                    "wait_id": tq["wait_id"],
                    "choice": "approve",
                    "answered_by": "user",
                },
                caps=CAP_BY_RUN_ID,
                retries=5,
            )
            assert_ok("[after-move] tl_question_run /respond (>24h)", st_tq, b_tq)
            if b_tq["decision"]["kind"] != "execute":
                raise RuntimeError(f"[after-move] tl_question_run expected execute, got {err_code(b_tq)}")
            tq_stages = drive_cycle_to_complete(
                d,
                b_tq["run_token"],
                b_tq["decision"]["body"]["step_seq"],
                b_tq["decision"]["body"]["stage_id"],
                "[after-move] tl_question_run",
            )
            print(f">>> [after-move] tl_question_run (>24h) answered & completed: {' -> '.join(tq_stages)}")

        if "tl_close_to_limit_run" in state:
            tc = state["tl_close_to_limit_run"]
            tc_stages = drive_hold_notes_to_complete(
                d,
                tc["run_token"],
                tc["step_seq"],
                tc["stage_id"],
                "[after-move] tl_close_to_limit_run",
            )
            print(f">>> [after-move] tl_close_to_limit_run (23h) completed: {' -> '.join(tc_stages)}")

        # 10. Finished-before-move replay proof: repeating its last receipt (next-step has no
        #     client_request_id) returns the EXACT same full ending response JSON.
        fin = state["finished_run"]
        st_f, _, b_f = d.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": fin["last_run_token"],
                "step_seq": fin["last_step_seq"],
                "stage_id": fin["last_stage_id"],
                "receipt": fin["last_receipt"],
            },
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok("[after-move] finished_run replay", st_f, b_f)
        if b_f != fin["ending_response"]:
            raise RuntimeError(
                f"[after-move] finished_run replay differed from saved ending: "
                f"got code={err_code(b_f)} want code={err_code(fin['ending_response'])}"
            )
        print(">>> [after-move] finished_run replay: exact full ending match")
    else:
        # After restore back to old 6ddd6c0: untouched nested sub-flow also still reads & completes!
        finish_nested_split_work("restore_nested_run", state["restore_nested_run"])


def cmd_register_devices(gateway_url: str, key_dir: Path) -> None:
    """The seats' devices, for a part that does not seed (seed registers them itself)."""
    for client in build_clients(gateway_url, key_dir).values():
        client.register_device()


def cmd_start_waiting(gateway_url: str, key_dir: Path) -> None:
    """Start one run on desktop that waits for its first step."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hold-notes", "issue": make_issue("Started during a move", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    assert_ok("[start-waiting] start", st, body)
    print(">>> [start-waiting] one run waits")


def cmd_start_question(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Start one run on desktop that waits for a person, and keep what is needed to answer it."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Waits for a person", ["docs", "plan-approval"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[start-question] start", st, body)
    cur = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {"run_token": cur["run_token"], "step_seq": cur["step_seq"], "stage_id": cur["stage_id"], "receipt": make_receipt(["plan"])},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[start-question] first step", st, body)
    if body["decision"]["kind"] != "await_human":
        raise RuntimeError(f"[start-question] expected await_human, got {err_code(body)}")
    waits = {"run_token": body["run_token"], "wait_id": body["decision"]["body"]["wait_id"]}
    state_path.write_text(json.dumps(waits), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(">>> [start-question] one run waits for a person")


def cmd_answer_question(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Answer the run of start-question and take it to its end."""
    d = build_clients(gateway_url, key_dir)["desktop"]
    waits = json.loads(state_path.read_text(encoding="utf-8"))
    st, _, body = d.request(
        "POST",
        "/v1/workflows/respond",
        {**waits, "choice": "approve", "answered_by": "user"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[answer-question] respond", st, body)
    if body["decision"]["kind"] != "execute":
        raise RuntimeError(f"[answer-question] expected execute, got {err_code(body)}")
    step = body["decision"]["body"]
    stages = drive_cycle_to_complete(d, body["run_token"], step["step_seq"], step["stage_id"], "[answer-question]")
    print(f">>> [answer-question] answered and finished: approve -> {' -> '.join(stages)}")


def cmd_verify_empty(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]
    # Start a run? No, use a seeded run whose token was never consumed in Redis or call /events:
    # /v1/workflows/events checks the cell directly without Redis position replay rejection.
    sr = state["step_run"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/events",
        {"run_token": sr["run_token"]},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    if st != 404:
        raise RuntimeError(f"[reset_empty] expected 404 unknown_instance for old run, got HTTP {st} code={err_code(body)}")
    print(">>> [reset_empty] Old run token returned HTTP 404 (unknown_instance)")

    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Fresh post-reset", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[reset_empty] fresh start", st, body)
    cur = cursor_from_start(body)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": cur["run_token"],
            "step_seq": cur["step_seq"],
            "stage_id": cur["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[reset_empty] fresh step", st, body)
    if body["decision"]["kind"] != "execute":
        raise RuntimeError(f"[reset_empty] fresh run did not advance, got {err_code(body)}")
    state["post_empty_run"] = {
        "run_id": cur["run_id"],
        "run_token": body["run_token"],
        "step_seq": body["decision"]["body"]["step_seq"],
        "stage_id": body["decision"]["body"]["stage_id"],
    }
    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(f">>> [reset_empty] Fresh run started and advanced -> {body['decision']['body']['stage_id']}")


def cmd_verify_post_empty_survived(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Verify the run started after reset_empty B is still alive after stale retry A was refused."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    pr = state["post_empty_run"]
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request("POST", "/v1/workflows/active", {}, caps=CAP_BY_RUN_ID, retries=3)
    assert_ok("[stale-retry] /v1/workflows/active", st, body)
    active_ids = {r.get("run_id") for r in body.get("runs", []) if isinstance(r, dict)}
    if pr["run_id"] not in active_ids:
        raise RuntimeError("[stale-retry] post-reset run disappeared after stale retry A!")
    st, _, ev = d.request(
        "POST",
        "/v1/workflows/events",
        {"run_token": pr["run_token"]},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    assert_ok("[stale-retry] /v1/workflows/events", st, ev)
    print(">>> [stale-retry] Post-reset run survived stale retry A intact (active + events HTTP 200)")


def cmd_cancel_wide(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Cancel the widest fan-out run on target cells while rehearse.sh samples DB connections."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    cw = state["cancel_wide_run"]
    d = build_clients(gateway_url, key_dir)["desktop"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/open/cancel",
        {"run_id": cw["run_id"]},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok("[after-move] cancel_wide_run /open/cancel", st, body)
    if body.get("outcome") != "cancelled":
        raise RuntimeError(f"[after-move] cancel_wide_run expected cancelled, got {err_code(body)}")
    for idx, ch in enumerate(cw["children"]):
        st_ce, _, b_ce = d.request(
            "POST",
            "/v1/workflows/events",
            {"run_token": ch["run_token"]},
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"[after-move] cancel_wide child {idx} /events", st_ce, b_ce)
        fin_evs = [
            e for e in b_ce.get("events", [])
            if isinstance(e, dict) and e.get("kind") == "run.finished" and e.get("outcome") == "cancelled"
        ]
        if len(fin_evs) != 1:
            raise RuntimeError(f"[after-move] cancel_wide child {idx} did not end cancelled")
    print(f">>> [after-move] cancel_wide_run (parent + {len(cw['children'])} children) cancelled")


def _all_open_run_ids(d: "Client") -> set[str]:
    found: set[str] = set()
    after: Any = None
    for _ in range(100):
        req_body: dict[str, Any] = {}
        if after is not None:
            req_body["after"] = after
        st, _, body = d.request("POST", "/v1/workflows/open", req_body, caps=CAP_BY_RUN_ID, retries=5)
        assert_ok("/v1/workflows/open", st, body)
        for item in body.get("runs", []):
            if isinstance(item, dict) and isinstance(item.get("run_id"), str):
                found.add(item["run_id"])
        after = body.get("next_after")
        if not after:
            break
    return found


# /active returns at most this many runs, the newest first; only then may it say `more`.
ACTIVE_PAGE = 50


def _active_run_ids_and_cut(d: "Client") -> tuple[set[str], bool]:
    """The run ids in /active, and whether the answer says it left older runs out (`more`)."""
    st, _, body = d.request("POST", "/v1/workflows/active", {}, caps=CAP_BY_RUN_ID, retries=5)
    assert_ok("/v1/workflows/active", st, body)
    ids = {
        item["run_id"]
        for item in body.get("runs", [])
        if isinstance(item, dict) and isinstance(item.get("run_id"), str)
    }
    more = body.get("more") is True
    if more and not len(ids) == len(body.get("runs", [])) == ACTIVE_PAGE:
        raise AssertionError(f"/active says `more` with {len(body.get('runs', []))} rows, {len(ids)} different runs (want {ACTIVE_PAGE})")
    return ids, more


def _all_active_run_ids(d: "Client") -> set[str]:
    return _active_run_ids_and_cut(d)[0]


def cmd_seed_engine28(gateway_url: str, key_dir: Path, runs_path: Path) -> None:
    d = build_clients(gateway_url, key_dir)["desktop"]
    state = json.loads(runs_path.read_text(encoding="utf-8"))
    specs = (
        ("e28_restore_run", "engine28-notes", "Engine-28 real restore check"),
        ("e28_24h_run", "engine28-notes", "Engine-28 24h idle check"),
        ("e28_ret_idle_run", "engine28-notes", "Engine-28 46h retention idle check"),
        ("e28_ret_age_run", "engine28-notes", "Engine-28 166h retention age check"),
        ("e28_ctrl_24h_run", "hold-notes", "Engine-28 control 24h idle"),
        ("e28_ctrl_ret_idle_run", "hold-notes", "Engine-28 control 46h retention idle"),
        ("e28_ctrl_ret_age_run", "hold-notes", "Engine-28 control 166h retention age"),
    )
    for key, wf_id, title in specs:
        st, _, body = d.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": wf_id, "issue": make_issue(title, []), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
            retries=5,
        )
        assert_ok(f"seed-engine28 {key}", st, body, workflow_id=wf_id)
        cur = cursor_from_start(body)
        if key == "e28_ctrl_ret_idle_run":
            # Finish the 46h idle retention control so parked-run sweep (24h) cannot race with
            # Desktop retention (46h) and refresh UpdatedAt before retention deletes it.
            st_c, _, b_c = d.request(
                "POST", "/v1/workflows/open/cancel", {"run_id": cur["run_id"]}, caps=CAP_BY_RUN_ID, retries=5
            )
            assert_ok(f"seed-engine28 {key} finish", st_c, b_c)
        state[key] = cur
    runs_path.write_text(json.dumps(state, indent=2), encoding="utf-8")
    print(">>> [engine28] seeded 4 engine28-notes runs + 3 hold-notes control runs on engine 28")


def cmd_verify_engine28_after_restore(gateway_url: str, key_dir: Path, runs_path: Path) -> None:
    d = build_clients(gateway_url, key_dir)["desktop"]
    state = json.loads(runs_path.read_text(encoding="utf-8"))
    r = state["e28_restore_run"]
    rid = r["run_id"]
    rtok = r["run_token"]

    in_open = rid in _all_open_run_ids(d)
    in_active = rid in _all_active_run_ids(d)
    st_cont, _, b_cont = d.request(
        "POST", "/v1/workflows/continue", {"run_id": rid}, caps=CAP_BY_RUN_ID, retries=1
    )
    st_can_tok, _, b_can_tok = d.request(
        "POST", "/v1/workflows/cancel", {"run_token": rtok}, caps=CAP_BY_RUN_ID, retries=1
    )
    st_can_id, _, b_can_id = d.request(
        "POST", "/v1/workflows/open/cancel", {"run_id": rid}, caps=CAP_BY_RUN_ID, retries=1
    )
    in_open_after = rid in _all_open_run_ids(d)
    in_active_after = rid in _all_active_run_ids(d)

    print(
        f">>> [engine28-restore] open_before={in_open} active_before={in_active} "
        f"continue={st_cont}:{err_code(b_cont)} "
        f"cancel_tok={st_can_tok}:{err_code(b_can_tok)} "
        f"open_cancel={st_can_id}:{err_code(b_can_id)} "
        f"open_after={in_open_after} active_after={in_active_after}"
    )
    # Every response must be a clear, non-5xx answer (never a transient error that repeats forever).
    for label, st, body in (
        ("continue", st_cont, b_cont),
        ("cancel_tok", st_can_tok, b_can_tok),
        ("open_cancel", st_can_id, b_can_id),
    ):
        if st >= 500 or st == 429:
            raise RuntimeError(
                f"[engine28-restore] {label} returned retryable/server error HTTP {st} ({err_code(body)})"
            )
    if in_open or in_active:
        raise RuntimeError(
            f"[engine28-restore] run started after backup still appeared in open={in_open} active={in_active}"
        )


def cmd_verify_engine28_on_old_cell(gateway_url: str, key_dir: Path, runs_path: Path) -> None:
    d = build_clients(gateway_url, key_dir)["desktop"]
    state = json.loads(runs_path.read_text(encoding="utf-8"))
    open_ids = _all_open_run_ids(d)
    active_ids, active_cut = _active_run_ids_and_cut(d)

    for key in ("e28_24h_run", "e28_ret_idle_run", "e28_ret_age_run"):
        r = state[key]
        rid = r["run_id"]
        vis_open = rid in open_ids
        vis_active = rid in active_ids
        st_cont, _, b_cont = d.request(
            "POST", "/v1/workflows/continue", {"run_id": rid}, caps=CAP_BY_RUN_ID, retries=1
        )
        st_can, _, b_can = d.request(
            "POST",
            "/v1/workflows/open/cancel",
            {"run_id": rid},
            caps=CAP_BY_RUN_ID,
            retries=1,
        )
        print(
            f">>> [engine28-old-cell] case={key} open={vis_open} active={vis_active} active_cut={active_cut} "
            f"continue={st_cont}:{err_code(b_cont)} "
            f"open_cancel={st_can}:{b_can.get('outcome') if isinstance(b_can, dict) and 'outcome' in b_can else err_code(b_can)}"
        )
        # /active lists only the runs updated last: an aged run may be missing there only when
        # the answer says it was cut. /open must always list it.
        if not vis_open or not (vis_active or active_cut):
            raise RuntimeError(f"[engine28-old-cell] {key} not visible: open={vis_open} active={vis_active}")
        # On 7b9904a (engine 27), BrainCellBridgeService returns 409 needs_newer_cell for BOTH
        # ContinueAsync and CancelInstanceAsync (line 2093), which the gateway surfaces as 409 conflict.
        if st_cont != 409 or err_code(b_cont) != "conflict":
            raise RuntimeError(
                f"[engine28-old-cell] {key} continue expected 409 conflict, got {st_cont} {err_code(b_cont)}"
            )
        if st_can != 409 or err_code(b_can) != "conflict":
            raise RuntimeError(
                f"[engine28-old-cell] {key} open_cancel expected 409 conflict on 7b9904a, got {st_can} {err_code(b_can)}"
            )

    open_after = _all_open_run_ids(d)
    active_after, cut_after = _active_run_ids_and_cut(d)
    for key in ("e28_24h_run", "e28_ret_idle_run", "e28_ret_age_run"):
        rid = state[key]["run_id"]
        if rid not in open_after or not (rid in active_after or cut_after):
            raise RuntimeError(f"[engine28-old-cell] {key} disappeared after 409 conflict cancel")


def cmd_verify_run_expired(gateway_url: str, key_dir: Path, runs_path: Path, run_key: str) -> None:
    d = build_clients(gateway_url, key_dir)["desktop"]
    state = json.loads(runs_path.read_text(encoding="utf-8"))
    rtok = state[run_key]["run_token"]
    st, _, body = d.request(
        "POST", "/v1/workflows/events", {"run_token": rtok}, caps=CAP_BY_RUN_ID, retries=5
    )
    assert_ok(f"verify-run-expired {run_key} /events", st, body)
    events = body.get("events", [])
    has_parked = any(
        isinstance(e, dict) and e.get("kind") == "run.parked_expired" for e in events
    )
    fin = [
        e for e in events
        if isinstance(e, dict) and e.get("kind") == "run.finished"
    ]
    reasons = [e.get("reason_code") or e.get("reason") for e in fin]
    if not has_parked and "run_expired" not in reasons:
        raise RuntimeError(
            f"verify-run-expired {run_key}: expected run.parked_expired / run_expired, got fin={fin}"
        )


def main() -> None:
    if len(sys.argv) < 3:
        raise SystemExit("usage: driver.py <gen-keys|seed|seed-timer|seed-engine28|verify-before-move|verify-timer|verify-finished-cell|verify-run-expired|verify-engine28-after-restore|verify-engine28-on-old-cell|cancel-wide|start-repeat|verify-repeat|check-saas|check-closed-pool|check-pool-offline|check-pool-open|check-hold-succeeds|verify-reopened|register-devices|start-waiting|start-question|answer-question|verify-empty|verify-post-empty-survived> ...")
    cmd = sys.argv[1]
    if cmd == "gen-keys":
        cmd_gen_keys(Path(sys.argv[2]))
    elif cmd == "seed":
        cmd_seed(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "seed-timer":
        cmd_seed_timer(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), int(sys.argv[5]))
    elif cmd == "seed-engine28":
        cmd_seed_engine28(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-before-move":
        cmd_verify_before_move(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-timer":
        cmd_verify_timer(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), int(sys.argv[5]))
    elif cmd == "verify-finished-cell":
        cmd_verify_finished_cell(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-run-expired":
        cmd_verify_run_expired(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5])
    elif cmd == "verify-engine28-after-restore":
        cmd_verify_engine28_after_restore(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-engine28-on-old-cell":
        cmd_verify_engine28_on_old_cell(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "start-repeat":
        cmd_start_repeat(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5])
    elif cmd == "verify-repeat":
        cmd_verify_repeat(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5])
    elif cmd == "cancel-wide":
        cmd_cancel_wide(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "check-saas":
        cmd_check_saas(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "check-closed-pool":
        cmd_check_closed_pool(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "check-pool-offline":
        cmd_check_pool_offline(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "check-pool-open":
        cmd_check_pool_open(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "check-hold-succeeds":
        cmd_check_hold_succeeds(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "verify-reopened":
        cmd_verify_reopened(
            sys.argv[2],
            Path(sys.argv[3]),
            Path(sys.argv[4]),
            sys.argv[5],
            Path(sys.argv[6]) if len(sys.argv) > 6 else None,
        )
    elif cmd == "register-devices":
        cmd_register_devices(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "start-waiting":
        cmd_start_waiting(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "start-question":
        cmd_start_question(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "answer-question":
        cmd_answer_question(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-empty":
        cmd_verify_empty(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-post-empty-survived":
        cmd_verify_post_empty_survived(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        raise SystemExit(f"unknown command: {cmd}")


if __name__ == "__main__":
    main()
