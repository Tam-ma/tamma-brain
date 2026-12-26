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
CAP_BY_RUN_ID = "optional_max_turns, open_runs, step_waits_for_person, continue_run"
CAP_PLAN = "optional_max_turns, for_each, calls_and_fill, open_runs, step_waits_for_person, continue_run"
CAP_FOR_EACH = "optional_max_turns, for_each, for_each_flows"
CAP_CODING = "optional_max_turns, file_issue"
CAP_REQ = "optional_max_turns, reads_stages, marked_answers, requirements_settled_by"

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


def make_receipt(doc_kinds: list[str], executed_role: str | None = None) -> dict[str, Any]:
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


def assert_ok(label: str, status: int, body: dict[str, Any]) -> None:
    if status != 200:
        raise RuntimeError(f"{label} failed HTTP {status} code={err_code(body)}")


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
        raise RuntimeError(f"[closed-pool] {label}: expected numeric Retry-After >= 1 header, got {ra_hdr!r}")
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
    dev_s = key_dir / "dev-saas.pem"
    return {
        "desktop": SeatClient(gateway_url, issuer, dev_d, "rehearsal-tenant", "seat-desktop", "dev-desktop", "desktop"),
        "saas": SeatClient(gateway_url, issuer, dev_s, "rehearsal-tenant", "seat-saas", "dev-saas", "saas"),
    }


def cmd_gen_keys(key_dir: Path) -> None:
    key_dir.mkdir(parents=True, exist_ok=True)
    os.chmod(key_dir, 0o700)
    issuer_pub = gen_ed25519(key_dir / "issuer.pem")
    gen_ed25519(key_dir / "dev-desktop.pem")
    gen_ed25519(key_dir / "dev-saas.pem")
    print(f"rehearsal:{b64u(issuer_pub)}")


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
    assert_ok("seed saas", st, body)
    state["saas_run"] = cursor_from_start(body)

    # Desktop run 1: paused at step wait (used for next-step closed-pool & post-move/restore checks)
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Step wait run", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed step_run", st, body)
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
    assert_ok("seed human_run start", st, body)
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
    assert_ok("seed continue_run", st, body)
    state["continue_run"] = cursor_from_start(body)

    # Desktop runs 4 & 5: untouched during after-move so they verify cleanly after backup restore
    # without colliding with Redis position high-water marks from after-move.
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

    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(">>> Seeded desktop runs (move + restore sets) and SaaS control run")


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


def cmd_verify_reopened(gateway_url: str, key_dir: Path, state_path: Path, phase: str) -> None:
    """Verify Desktop requests succeed after reopening (or restoring) the pool."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = build_clients(gateway_url, key_dir)["desktop"]
    if phase == "after-restore":
        sr = state["restore_step_run"]
        hr = state["restore_human_run"]
    else:
        sr = state["step_run"]
        hr = state["human_run"]
    cr = state["continue_run"]

    # 1. /v1/workflows/active
    st, _, body = d.request("POST", "/v1/workflows/active", {}, caps=CAP_BY_RUN_ID, retries=5)
    assert_ok(f"[{phase}] /v1/workflows/active", st, body)
    if len(body.get("runs", [])) < 2:
        raise RuntimeError(f"[{phase}] /v1/workflows/active returned fewer runs than expected")
    print(f">>> [{phase}] POST /v1/workflows/active: HTTP 200")

    # 2. /v1/workflows/open
    st, _, body = d.request("POST", "/v1/workflows/open", {}, caps=CAP_BY_RUN_ID, retries=5)
    assert_ok(f"[{phase}] /v1/workflows/open", st, body)
    if len(body.get("runs", [])) < 2:
        raise RuntimeError(f"[{phase}] /v1/workflows/open returned fewer runs than expected")
    print(f">>> [{phase}] POST /v1/workflows/open: HTTP 200")

    # 3. /v1/workflows/continue (fresh on after-move; also works on restore_step_run)
    cont_id = cr["run_id"] if phase != "after-restore" else sr["run_id"]
    if phase != "after-restore":
        st, _, body = d.request("POST", "/v1/workflows/continue", {"run_id": cont_id}, caps=CAP_BY_RUN_ID, retries=5)
        assert_ok(f"[{phase}] /v1/workflows/continue", st, body)
        if body.get("outcome") != "continued":
            raise RuntimeError(f"[{phase}] /continue unexpected outcome={body.get('outcome')!r} code={err_code(body)}")
        print(f">>> [{phase}] POST /v1/workflows/continue: HTTP 200 outcome=continued")

    # 4. /v1/workflows/next-step
    st, _, body = d.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": sr["run_token"],
            "step_seq": sr["step_seq"],
            "stage_id": sr["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{phase}] /v1/workflows/next-step", st, body)
    if body["decision"]["kind"] != "execute":
        raise RuntimeError(f"[{phase}] /next-step expected execute, got {err_code(body)}")
    print(f">>> [{phase}] POST /v1/workflows/next-step: HTTP 200 -> {body['decision']['body']['stage_id']}")

    # 5. /v1/workflows/respond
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
    print(f">>> [{phase}] POST /v1/workflows/respond: HTTP 200 -> {body['decision']['body']['stage_id']}")

    # 6. /v1/workflows/start
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Post-reopen start", ["docs"]), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{phase}] /v1/workflows/start", st, body)
    print(f">>> [{phase}] POST /v1/workflows/start: HTTP 200 -> {body['directive']['stage_id']}")


def cmd_verify_empty(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    state = json.loads(state_path.read_text(encoding="utf-8"))
    d = (
        seat_client(gateway_url, key_dir, "elsa-upgrade")
        if "sets" in state
        else build_clients(gateway_url, key_dir)["desktop"]
    )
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


def seat_client(gateway_url: str, key_dir: Path, name: str, surface: str = "desktop") -> SeatClient:
    issuer = key_dir / "issuer.pem"
    dev_pem = key_dir / f"dev-{name}.pem"
    if not dev_pem.exists():
        gen_ed25519(dev_pem)
    c = SeatClient(
        gateway_url,
        issuer,
        dev_pem,
        "rehearsal-tenant",
        f"seat-{name}",
        f"dev-{name}",
        surface,
    )
    c.register_device()
    return c


def coding_design_receipt() -> dict[str, Any]:
    checks = [
        {"id": cid, "status": "done", "evidence": f"ran the project's command for {cid}: ok"}
        for cid in ("conventions", "error_handling", "logging", "observability", "data")
    ]
    return {
        "status": "succeeded",
        "documents": [{"kind": "plan", "sha256": sha256_hex("plan"), "byte_len": 10, "summary": "plan done"}],
        "coding": {"checks": checks},
    }


def cmd_seed_elsa_runs(gateway_url: str, key_dir: Path, state_path: Path, sets_csv: str) -> None:
    """Seed a live 3.5.3 DB through the real gateway and cells with every saved-run kind.

    Each set (e.g. `upgrade`, `restore`) gets its own seat & device so wait IDs and
    Redis position high-water marks never collide across upgrade vs restore verification.
    `repair916` seeds a dedicated mid-step kill target for Tam-ma/tamma#916 verification.

    Collects ALL mismatches across every run kind and prints them together before failing
    so one CI run surfaces every seeding discrepancy at once.
    """
    sets = [s.strip() for s in sets_csv.split(",") if s.strip()]
    state: dict[str, Any] = {"sets": {}}
    mismatches: list[str] = []

    def check(label: str, cond: bool, detail: str) -> bool:
        if not cond:
            mismatches.append(f"{label}: {detail}")
        return cond

    def expect_http(label: str, st: int, body: dict[str, Any]) -> bool:
        return check(label, st == 200, f"expected HTTP 200, got HTTP {st} code={err_code(body)}")

    # Seed SaaS control run so check-saas has a registered SaaS client too.
    build_clients(gateway_url, key_dir)["saas"].register_device()

    full_sets: list[tuple[str, SeatClient]] = []
    for set_name in sets:
        c = seat_client(gateway_url, key_dir, f"elsa-{set_name}")
        bucket: dict[str, Any] = {}

        if set_name == "repair916":
            st, _, body = c.request(
                "POST",
                "/v1/workflows/start",
                {"workflow_id": "desktop-issue-cycle", "issue": make_issue("Repair 916 target", ["docs"]), "protocol_version": "v2"},
                caps=CAP_BY_RUN_ID,
            )
            if expect_http("seed repair916", st, body):
                check("seed repair916 version", body.get("workflow_version") == "desktop-issue-cycle@1", f"got {body.get('workflow_version')!r}")
                check("seed repair916 stage", body.get("directive", {}).get("stage_id") == "plan", f"got {body.get('directive', {}).get('stage_id')!r}")
                bucket["kill_deleted_bookmark"] = cursor_from_start(body)
            state["sets"][set_name] = bucket
            continue

        # 1. Waiting for a step (catalog `plan`: requires `calls_and_fill`, first stage `tidy`, role `developer`, version `plan@1`)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "plan", "issue": make_issue(f"Step wait ({set_name})", []), "protocol_version": "v2"},
            caps=CAP_PLAN,
        )
        if expect_http(f"seed {set_name} step_wait", st, body):
            check(f"seed {set_name} step_wait version", body.get("workflow_version") == "plan@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} step_wait stage", body.get("directive", {}).get("stage_id") == "tidy", f"got {body.get('directive', {}).get('stage_id')!r}")
            check(f"seed {set_name} step_wait role", body.get("directive", {}).get("role") == "developer", f"got {body.get('directive', {}).get('role')!r}")
            check(f"seed {set_name} step_wait after_calls", body.get("directive", {}).get("after_calls") == 2, f"got {body.get('directive', {}).get('after_calls')!r}")
            cur = cursor_from_start(body)
            cur["role"] = body["directive"].get("role", "developer")
            bucket["step_wait"] = cur

        # 2. Waiting for a person (`desktop-issue-cycle@1`: first stage `plan` -> `await_human`)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "desktop-issue-cycle", "issue": make_issue(f"Person wait ({set_name})", ["docs", "plan-approval"]), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        if expect_http(f"seed {set_name} person_wait start", st, body):
            check(f"seed {set_name} person_wait version", body.get("workflow_version") == "desktop-issue-cycle@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} person_wait stage", body.get("directive", {}).get("stage_id") == "plan", f"got {body.get('directive', {}).get('stage_id')!r}")
            pw = cursor_from_start(body)
            st2, _, body2 = c.request(
                "POST",
                "/v1/workflows/next-step",
                {"run_token": pw["run_token"], "step_seq": pw["step_seq"], "stage_id": pw["stage_id"], "receipt": make_receipt(["plan"])},
                caps=CAP_BY_RUN_ID,
            )
            if expect_http(f"seed {set_name} person_wait step", st2, body2):
                dec = body2.get("decision", {})
                if check(f"seed {set_name} person_wait kind", dec.get("kind") == "await_human", f"got {dec.get('kind')!r} code={err_code(body2)}"):
                    wait_id = dec.get("body", {}).get("wait_id")
                    check(f"seed {set_name} person_wait wait_id", bool(wait_id), "missing wait_id")
                    bucket["person_wait"] = {"run_id": pw["run_id"], "run_token": body2["run_token"], "wait_id": wait_id}

        # 3. Coded flow (`desktop-coding@1`: first stage `design`, role `planner`)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {
                "workflow_id": "desktop-coding",
                "issue": make_issue(f"Coded flow ({set_name})", []),
                "protocol_version": "v2",
                "run_context": {"device_id": c.device_id, "thread_id": f"thread-coding-{set_name}", "origin": "chat"},
            },
            caps=CAP_CODING,
        )
        if expect_http(f"seed {set_name} coded_flow", st, body):
            check(f"seed {set_name} coded_flow version", body.get("workflow_version") == "desktop-coding@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} coded_flow stage", body.get("directive", {}).get("stage_id") == "design", f"got {body.get('directive', {}).get('stage_id')!r}")
            check(f"seed {set_name} coded_flow role", body.get("directive", {}).get("role") == "planner", f"got {body.get('directive', {}).get('role')!r}")
            bucket["coded_flow"] = cursor_from_start(body)

        # 4. Parent waiting on subtasks (`split-work@1`: stage `list` role `architect` -> 2 `contract-part` children at `part`)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "split-work", "issue": make_issue(f"Parent subtasks ({set_name})", []), "protocol_version": "v2"},
            caps=CAP_FOR_EACH,
        )
        if expect_http(f"seed {set_name} parent start", st, body):
            check(f"seed {set_name} parent version", body.get("workflow_version") == "split-work@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} parent stage", body.get("directive", {}).get("stage_id") == "list", f"got {body.get('directive', {}).get('stage_id')!r}")
            check(f"seed {set_name} parent count_targets", body.get("directive", {}).get("count_targets") is True, f"got {body.get('directive', {}).get('count_targets')!r}")
            par = cursor_from_start(body)
            par_role = body["directive"].get("role", "architect")
            listed = make_receipt([], executed_role=par_role)
            listed["targets"] = 2
            st2, _, body2 = c.request(
                "POST",
                "/v1/workflows/next-step",
                {"run_token": par["run_token"], "step_seq": par["step_seq"], "stage_id": par["stage_id"], "receipt": listed},
                caps=CAP_FOR_EACH,
            )
            if expect_http(f"seed {set_name} parent spawn", st2, body2):
                dec = body2.get("decision", {})
                if check(f"seed {set_name} parent kind", dec.get("kind") == "spawn_sub_workflows", f"got {dec.get('kind')!r} code={err_code(body2)}"):
                    dec_body = dec.get("body", {})
                    children_raw = dec_body.get("children", [])
                    if check(f"seed {set_name} parent children count", len(children_raw) == 2, f"got {len(children_raw)}"):
                        for idx, ch in enumerate(children_raw):
                            check(f"seed {set_name} child[{idx}] stage", ch.get("directive", {}).get("stage_id") == "part", f"got {ch.get('directive', {}).get('stage_id')!r}")
                        bucket["parent_subtasks"] = {
                            "parent": {
                                "run_id": par["run_id"],
                                "run_token": body2["run_token"],
                                "step_seq": dec_body["step_seq"],
                                "stage_id": dec_body["stage_id"],
                            },
                            "children": [
                                {
                                    "child_run_id": ch["child_run_id"],
                                    "target": ch["target"],
                                    "run_token": ch["child_run_token"],
                                    "step_seq": ch["directive"]["step_seq"],
                                    "stage_id": ch["directive"]["stage_id"],
                                    "role": ch["directive"].get("role", "developer"),
                                }
                                for ch in children_raw
                            ],
                        }

        # 5. Pinned older version (`desktop-requirements@1` for flow 1.0.0: `assess` -> `ask`)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {
                "workflow_id": "desktop-requirements",
                "issue": make_issue(f"Pinned version ({set_name})", []),
                "protocol_version": "v2",
                "run_context": {"device_id": c.device_id, "thread_id": f"thread-req-{set_name}", "origin": "chat"},
            },
            caps=CAP_REQ,
        )
        if expect_http(f"seed {set_name} pinned_version start", st, body):
            check(f"seed {set_name} pinned_version version", body.get("workflow_version") == "desktop-requirements@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} pinned_version stage", body.get("directive", {}).get("stage_id") == "assess", f"got {body.get('directive', {}).get('stage_id')!r}")
            req_cur = cursor_from_start(body)
            st2, _, body2 = c.request(
                "POST",
                "/v1/workflows/next-step",
                {
                    "run_token": req_cur["run_token"],
                    "step_seq": req_cur["step_seq"],
                    "stage_id": req_cur["stage_id"],
                    "receipt": {"status": "succeeded", "documents": [], "requirements": {"verdict": "clarify", "cause_unknown": False}},
                },
                caps=CAP_REQ,
            )
            if expect_http(f"seed {set_name} pinned_version clarify", st2, body2):
                dec = body2.get("decision", {})
                if check(f"seed {set_name} pinned_version ask", dec.get("kind") == "execute" and dec.get("body", {}).get("stage_id") == "ask", f"got kind={dec.get('kind')!r} stage={dec.get('body', {}).get('stage_id')!r}"):
                    bucket["pinned_version"] = {
                        "run_id": req_cur["run_id"],
                        "run_token": body2["run_token"],
                        "step_seq": dec["body"]["step_seq"],
                        "stage_id": dec["body"]["stage_id"],
                    }

        # 6. Mid-step kill target (`desktop-issue-cycle@1`; bookmark row deleted via CorrelationId before stop)
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "desktop-issue-cycle", "issue": make_issue(f"Kill target ({set_name})", ["docs"]), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        if expect_http(f"seed {set_name} kill_deleted_bookmark", st, body):
            check(f"seed {set_name} kill_deleted_bookmark version", body.get("workflow_version") == "desktop-issue-cycle@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} kill_deleted_bookmark stage", body.get("directive", {}).get("stage_id") == "plan", f"got {body.get('directive', {}).get('stage_id')!r}")
            bucket["kill_deleted_bookmark"] = cursor_from_start(body)

        state["sets"][set_name] = bucket
        full_sets.append((set_name, c))

    # 7. Overdue timers seeded LAST across all full sets with wait-timeout:30 so they stay
    #    pending until 3.5.3 stops & backs up, then expire while stopped (overdue on 3.11.3 / restore).
    for set_name, c in full_sets:
        st, _, body = c.request(
            "POST",
            "/v1/workflows/start",
            {
                "workflow_id": "desktop-issue-cycle",
                "issue": make_issue(f"Overdue timer ({set_name})", ["docs", "plan-approval", "wait-timeout:30"]),
                "protocol_version": "v2",
            },
            caps=CAP_BY_RUN_ID,
        )
        if expect_http(f"seed {set_name} overdue_timer start", st, body):
            check(f"seed {set_name} overdue_timer version", body.get("workflow_version") == "desktop-issue-cycle@1", f"got {body.get('workflow_version')!r}")
            check(f"seed {set_name} overdue_timer stage", body.get("directive", {}).get("stage_id") == "plan", f"got {body.get('directive', {}).get('stage_id')!r}")
            ot = cursor_from_start(body)
            st2, _, body2 = c.request(
                "POST",
                "/v1/workflows/next-step",
                {"run_token": ot["run_token"], "step_seq": ot["step_seq"], "stage_id": ot["stage_id"], "receipt": make_receipt(["plan"])},
                caps=CAP_BY_RUN_ID,
            )
            if expect_http(f"seed {set_name} overdue_timer step", st2, body2):
                dec = body2.get("decision", {})
                if check(f"seed {set_name} overdue_timer kind", dec.get("kind") == "await_human", f"got {dec.get('kind')!r} code={err_code(body2)}"):
                    wait_id = dec.get("body", {}).get("wait_id")
                    check(f"seed {set_name} overdue_timer wait_id", bool(wait_id), "missing wait_id")
                    state["sets"][set_name]["overdue_timer"] = {
                        "run_id": ot["run_id"],
                        "run_token": body2["run_token"],
                        "wait_id": wait_id,
                    }

    if mismatches:
        print(f"=== seed-elsa-runs collected {len(mismatches)} mismatch(es) ===", file=sys.stderr)
        for m in mismatches:
            print(f"  - {m}", file=sys.stderr)
        raise RuntimeError(f"seed-elsa-runs failed with {len(mismatches)} mismatch(es)")

    # Keep top-level step_run alias for verify-empty compatibility.
    if "upgrade" in state["sets"]:
        state["step_run"] = state["sets"]["upgrade"]["kill_deleted_bookmark"]

    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(f">>> Seeded all 7 saved-run kinds for sets={sets_csv}")


def cmd_verify_elsa_runs(gateway_url: str, key_dir: Path, state_path: Path, set_name: str, phase: str) -> None:
    """Verify every saved-run kind in `set_name` advances by one real step (usable after upgrade AND after restore)."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    bucket = state["sets"][set_name]
    c = seat_client(gateway_url, key_dir, f"elsa-{set_name}")

    # 1. Step wait (`plan` -> complete)
    sw = bucket["step_wait"]
    plan_rcpt = make_receipt([], executed_role=sw["role"])
    plan_rcpt["calls"] = [{"id": "call-0", "status": "done"}, {"id": "call-1", "status": "done"}]
    st, _, body = c.request(
        "POST",
        "/v1/workflows/next-step",
        {"run_token": sw["run_token"], "step_seq": sw["step_seq"], "stage_id": sw["stage_id"], "receipt": plan_rcpt},
        caps=CAP_PLAN,
        retries=5,
    )
    assert_ok(f"[{phase}] step_wait", st, body)
    if body["decision"]["kind"] != "complete":
        raise RuntimeError(f"[{phase}] step_wait expected complete: {err_code(body)}")
    print(f">>> [{phase}] 1. step_wait (plan): advanced -> complete")

    # 2. Person wait (`desktop-issue-cycle` /respond approve -> execute)
    pw = bucket["person_wait"]
    st, _, body = c.request(
        "POST",
        "/v1/workflows/respond",
        {"run_token": pw["run_token"], "wait_id": pw["wait_id"], "choice": "approve", "answered_by": "user"},
        caps=CAP_BY_RUN_ID,
        retries=5,
    )
    assert_ok(f"[{phase}] person_wait", st, body)
    if body["decision"]["kind"] != "execute":
        raise RuntimeError(f"[{phase}] person_wait expected execute: {err_code(body)}")
    print(f">>> [{phase}] 2. person_wait: advanced -> {body['decision']['body']['stage_id']}")

    # 3. Coded flow (`desktop-coding` design -> red)
    cf = bucket["coded_flow"]
    st, _, body = c.request(
        "POST",
        "/v1/workflows/next-step",
        {"run_token": cf["run_token"], "step_seq": cf["step_seq"], "stage_id": cf["stage_id"], "receipt": coding_design_receipt()},
        caps=CAP_CODING,
        retries=5,
    )
    assert_ok(f"[{phase}] coded_flow", st, body)
    if body["decision"]["kind"] != "execute" or body["decision"]["body"]["stage_id"] != "red":
        raise RuntimeError(f"[{phase}] coded_flow expected execute(red): {err_code(body)}")
    print(f">>> [{phase}] 3. coded_flow (desktop-coding): advanced design -> red")

    # 4. Parent waiting on subtasks (`split-work`: 2 children complete -> parent fan-in complete)
    ps = bucket["parent_subtasks"]
    summaries = []
    items = []
    for idx, ch in enumerate(ps["children"]):
        st, _, body = c.request(
            "POST",
            "/v1/workflows/next-step",
            {
                "run_token": ch["run_token"],
                "step_seq": ch["step_seq"],
                "stage_id": ch["stage_id"],
                "receipt": make_receipt([], executed_role=ch["role"]),
            },
            caps=CAP_FOR_EACH,
            retries=5,
        )
        assert_ok(f"[{phase}] subtask[{idx}]", st, body)
        if body["decision"]["kind"] != "complete":
            raise RuntimeError(f"[{phase}] subtask[{idx}] expected complete: {err_code(body)}")
        summaries.append({"child_run_id": ch["child_run_id"], "outcome": "completed", "completion_proof": body["run_token"]})
        items.append({"id": ch["target"], "status": "succeeded"})
    fan_in = make_receipt([])
    fan_in["child_summaries"] = summaries
    fan_in["items"] = items
    par = ps["parent"]
    st, _, body = c.request(
        "POST",
        "/v1/workflows/next-step",
        {"run_token": par["run_token"], "step_seq": par["step_seq"], "stage_id": par["stage_id"], "receipt": fan_in},
        caps=CAP_FOR_EACH,
        retries=5,
    )
    assert_ok(f"[{phase}] parent fan-in", st, body)
    if body["decision"]["kind"] != "complete":
        raise RuntimeError(f"[{phase}] parent fan-in expected complete: {err_code(body)}")
    print(f">>> [{phase}] 4. parent_subtasks (split-work + 2 children): advanced -> complete")

    # 5. Pinned older version (`desktop-requirements@1.0.0` advances ask -> write on 1.0.0 semantics;
    #    on after-upgrade, fresh start also gets active 1.1.0!)
    pv = bucket["pinned_version"]
    st, _, body = c.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": pv["run_token"],
            "step_seq": pv["step_seq"],
            "stage_id": pv["stage_id"],
            "receipt": {"status": "succeeded", "documents": [], "requirements": {"questions": []}},
        },
        caps=CAP_REQ,
        retries=5,
    )
    assert_ok(f"[{phase}] pinned_version", st, body)
    if body["decision"]["kind"] != "execute" or body["decision"]["body"]["stage_id"] != "write":
        raise RuntimeError(f"[{phase}] pinned_version expected execute(write): {err_code(body)}")
    if phase == "after-upgrade":
        fresh_c = seat_client(gateway_url, key_dir, "elsa-req-fresh")
        st, _, fbody = fresh_c.request(
            "POST",
            "/v1/workflows/start",
            {
                "workflow_id": "desktop-requirements",
                "issue": make_issue("Fresh 1.1.0 check", []),
                "protocol_version": "v2",
                "run_context": {"device_id": fresh_c.device_id, "thread_id": "thread-req-fresh", "origin": "chat"},
            },
            caps=CAP_REQ,
            retries=5,
        )
        assert_ok(f"[{phase}] fresh 1.1.0 start", st, fbody)
        if fbody.get("workflow_version") != "desktop-requirements@2":
            raise RuntimeError(f"[{phase}] expected fresh desktop-requirements@2 (flow 1.1.0), got {fbody.get('workflow_version')!r}")
        print(f">>> [{phase}] 5. pinned_version: saved @1 (1.0.0) advanced ask -> write; fresh start got @2 (1.1.0)")
    else:
        print(f">>> [{phase}] 5. pinned_version: saved @1 (1.0.0) advanced ask -> write")

    # 6. Overdue timer: autonomous fire emits run.human_wait_expired + run.finished; late /respond -> halt
    ot = bucket["overdue_timer"]
    fired = False
    for _ in range(120):
        st, _, ev = c.request("POST", "/v1/workflows/events", {"run_token": ot["run_token"]}, caps=CAP_BY_RUN_ID, retries=3)
        assert_ok(f"[{phase}] overdue_timer events", st, ev)
        kinds = {e.get("kind") for e in ev.get("events", [])}
        if "run.human_wait_expired" in kinds and "run.finished" in kinds:
            fired = True
            break
        time.sleep(0.5)
    if not fired:
        raise RuntimeError(f"[{phase}] overdue_timer did not fire autonomously within 60s")
    st, _, body = c.request(
        "POST",
        "/v1/workflows/respond",
        {"run_token": ot["run_token"], "wait_id": ot["wait_id"], "choice": "approve", "answered_by": "user"},
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    assert_ok(f"[{phase}] overdue_timer late respond", st, body)
    if body["decision"]["kind"] != "halt":
        raise RuntimeError(f"[{phase}] overdue_timer late respond expected halt: {err_code(body)}")
    print(f">>> [{phase}] 6. overdue_timer: fired autonomously & late respond -> halt")


def cmd_verify_916_repair(
    gateway_url: str, key_dir: Path, state_path: Path, set_name: str, expect_stuck: bool
) -> None:
    """Reusable check for Tam-ma/tamma#916's repair of mid-step deleted-bookmark stuck runs.

    - With `--expect-stuck` (pre-#916 images): verifies the killed run is rejected with HTTP 409.
    - Without `--expect-stuck` (post-#916 images with TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true):
      verifies the stuck run advances cleanly by one real step via next-step/continue.
    """
    state = json.loads(state_path.read_text(encoding="utf-8"))
    kr = state["sets"][set_name]["kill_deleted_bookmark"]
    c = seat_client(gateway_url, key_dir, f"elsa-{set_name}")
    st, _, body = c.request(
        "POST",
        "/v1/workflows/next-step",
        {
            "run_token": kr["run_token"],
            "step_seq": kr["step_seq"],
            "stage_id": kr["stage_id"],
            "receipt": make_receipt(["plan"]),
        },
        caps=CAP_BY_RUN_ID,
        retries=3,
    )
    if expect_stuck:
        if st != 409:
            raise RuntimeError(f"[verify-916 --expect-stuck] expected HTTP 409, got HTTP {st}: {err_code(body)}")
        print(">>> [verify-916] pre-#916 deleted-bookmark run rejected with HTTP 409 as expected")
        return
    assert_ok("[verify-916] repaired next-step", st, body)
    if body["decision"]["kind"] not in ("execute", "await_human", "complete"):
        raise RuntimeError(f"[verify-916] repaired run did not advance: {err_code(body)}")
    print(f">>> [verify-916] repaired deleted-bookmark run advanced -> {body['decision']['kind']}")


def cmd_dump_kill_sql(state_path: Path, sets_csv: str) -> None:
    """Emit SQL to delete Elsa.Bookmarks rows for seeded kill targets (matched via CorrelationId = run_id)."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    sets = [s.strip() for s in sets_csv.split(",") if s.strip()]
    for s in sets:
        rid = state["sets"][s]["kill_deleted_bookmark"]["run_id"]
        if not all(ch.isalnum() or ch in "-_" for ch in rid):
            raise RuntimeError("unexpected run_id character")
        print(
            "DELETE FROM \"Elsa\".\"Bookmarks\" "
            "WHERE \"WorkflowInstanceId\" IN ("
            f"SELECT \"Id\" FROM \"Elsa\".\"WorkflowInstances\" WHERE \"CorrelationId\" = '{rid}'"
            ") RETURNING 1;"
        )


def cmd_verify_post_empty_survived(gateway_url: str, key_dir: Path, state_path: Path) -> None:
    """Verify the run started after reset_empty B is still alive after stale retry A was refused."""
    state = json.loads(state_path.read_text(encoding="utf-8"))
    pr = state["post_empty_run"]
    d = (
        seat_client(gateway_url, key_dir, "elsa-upgrade")
        if "sets" in state
        else build_clients(gateway_url, key_dir)["desktop"]
    )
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


def main() -> None:
    if len(sys.argv) < 3:
        raise SystemExit(
            "usage: driver.py <gen-keys|seed|seed-elsa-runs|verify-elsa-runs|verify-916-repair|dump-kill-sql|check-saas|check-closed-pool|check-pool-offline|check-hold-succeeds|verify-reopened|verify-empty|verify-post-empty-survived> ..."
        )
    cmd = sys.argv[1]
    if cmd == "gen-keys":
        cmd_gen_keys(Path(sys.argv[2]))
    elif cmd == "seed":
        cmd_seed(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "seed-elsa-runs":
        cmd_seed_elsa_runs(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5])
    elif cmd == "verify-elsa-runs":
        cmd_verify_elsa_runs(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5], sys.argv[6])
    elif cmd == "verify-916-repair":
        expect_stuck = "--expect-stuck" in sys.argv[6:]
        cmd_verify_916_repair(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5], expect_stuck)
    elif cmd == "dump-kill-sql":
        cmd_dump_kill_sql(Path(sys.argv[2]), sys.argv[3])
    elif cmd == "check-saas":
        cmd_check_saas(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "check-closed-pool":
        cmd_check_closed_pool(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "check-pool-offline":
        cmd_check_pool_offline(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "check-hold-succeeds":
        cmd_check_hold_succeeds(sys.argv[2], Path(sys.argv[3]))
    elif cmd == "verify-reopened":
        cmd_verify_reopened(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), sys.argv[5])
    elif cmd == "verify-empty":
        cmd_verify_empty(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-post-empty-survived":
        cmd_verify_post_empty_survived(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        raise SystemExit(f"unknown command: {cmd}")


if __name__ == "__main__":
    main()
