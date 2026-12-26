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

    # Desktop run 3b: an interrupted resume (rehearse.sh removes its Elsa.Bookmarks row). It goes
    # on after the move, with TAMMA_BRAIN_CELL_RESUME_UNCLAIMED=true.
    st, _, body = d.request(
        "POST",
        "/v1/workflows/start",
        {"workflow_id": "hold-notes", "issue": make_issue("Interrupted resume run", []), "protocol_version": "v2"},
        caps=CAP_BY_RUN_ID,
    )
    assert_ok("seed interrupted_resume_run", st, body)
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
    assert_ok("seed fanout_cycle_run start", st, body)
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

    # Desktop run 3d: nested sub-flow (split-work -> 2x contract-part children).
    def seed_split_work(label: str) -> dict[str, Any]:
        st_s, _, b_s = d.request(
            "POST",
            "/v1/workflows/start",
            {"workflow_id": "split-work", "issue": make_issue(label, []), "protocol_version": "v2"},
            caps=CAP_BY_RUN_ID,
        )
        assert_ok(f"seed {label} start", st_s, b_s)
        cur_s = cursor_from_start(b_s)
        role_s = b_s["directive"].get("role", "architect")
        rcpt_s = make_receipt([], executed_role=role_s)
        rcpt_s["targets"] = 2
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
        if len(kids) != 2:
            raise RuntimeError(f"expected 2 children for {label}, got {len(kids)}")
        return {
            "run_id": cur_s["run_id"],
            "run_token": b_n["run_token"],
            "step_seq": dec_body["step_seq"],
            "stage_id": dec_body["stage_id"],
            "children": kids,
        }

    state["nested_subflow_run"] = seed_split_work("Nested sub-flow move")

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
    fin_evs = [e for e in pre_ev.get("events", []) if isinstance(e, dict) and e.get("kind") == "run.finished"]
    if len(fin_evs) != 1 or fin_evs[0].get("outcome") != "completed":
        got_outcomes = [e.get("outcome") for e in fin_evs]
        raise RuntimeError(
            f"seed finished_run expected 1 completed run.finished event, got {len(fin_evs)} (outcomes={got_outcomes!r})"
        )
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

    state_path.write_text(json.dumps(state), encoding="utf-8")
    os.chmod(state_path, 0o600)
    print(">>> Seeded desktop runs (move + interrupted resume + fanout + nested + finished + restore sets) and SaaS control run")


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
        raise RuntimeError(f"timer_run missing future expires_at_ms: {exp_ms!r}")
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
        raise RuntimeError(f"[after-move] timer_run expiry wait_id mismatch: got {exp_ev.get('wait_id')!r}")
    if not isinstance(exp_ev.get("at_ms"), int) or exp_ev["at_ms"] < stop_confirmed_ms:
        raise RuntimeError(
            f"[after-move] timer_run expiry at_ms={exp_ev.get('at_ms')!r} < stop_confirmed_ms={stop_confirmed_ms}"
        )
    if fin_ev.get("outcome") != "halted" or fin_ev.get("reason_code") != "wait_expired":
        raise RuntimeError(
            f"[after-move] timer_run finish unexpected outcome={fin_ev.get('outcome')!r} "
            f"reason_code={fin_ev.get('reason_code')!r}"
        )
    if not isinstance(fin_ev.get("at_ms"), int) or fin_ev["at_ms"] < stop_confirmed_ms:
        raise RuntimeError(
            f"[after-move] timer_run finish at_ms={fin_ev.get('at_ms')!r} < stop_confirmed_ms={stop_confirmed_ms}"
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
        raise RuntimeError(f"[after-move] finished_run /events run_id mismatch: got {body.get('run_id')!r}")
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

    # 2. The issue cycle that waits for its subtasks.
    fc = state["fanout_cycle_run"]
    st, _, body = d.request(
        "POST",
        "/v1/workflows/continue",
        {"run_id": fc["run_id"]},
        caps=CAP_BY_RUN_ID,
        retries=1,
    )
    if st != 502:
        raise RuntimeError(f"[before-move] expected HTTP 502 for fanout_cycle_run /continue, got HTTP {st} code={err_code(body)}")
    print(f">>> [before-move] fanout_cycle_run /continue: response verified")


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
) -> set[str]:
    """
    Validate a POST /v1/workflows/active response:
    - refuse incomplete responses
    - enforce the endpoint's 50-run limit (and exact count when total <= limit,
      or full limit when total > limit)
    - refuse duplicate run IDs
    - refuse any run ID outside originals + clones (allowed_ids)
    - require all expected original open run IDs to be present
    """
    if not isinstance(body, dict):
        raise RuntimeError(f"{label}: non-object response")
    if body.get("incomplete", False) is not False:
        raise RuntimeError(f"{label}: returned incomplete={body.get('incomplete')!r}")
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
    missing_orig = expected_orig - seen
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
    d = build_clients(gateway_url, key_dir)["desktop"]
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
    )
    print(
        f">>> [{phase}] POST /v1/workflows/active: HTTP 200 "
        f"({len(active_ids)} unique runs within limit {ACTIVE_RUNS_LIMIT}, "
        f"{len(expected_orig)} original runs verified by id)"
    )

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
            if body.get("outcome") != "continued":
                raise RuntimeError(f"[after-move] fanout_cycle /continue outcome={body.get('outcome')!r}")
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
        print(">>> [after-move] fanout_cycle_run /continue returned 200, children completed, parent -> verify")

        # 9. Nested sub-flow (split-work -> contract-part) started on old cells completes on new cells.
        finish_nested_split_work("nested_subflow_run", state["nested_subflow_run"])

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


def main() -> None:
    if len(sys.argv) < 3:
        raise SystemExit("usage: driver.py <gen-keys|seed|seed-timer|verify-before-move|verify-timer|verify-finished-cell|check-saas|check-closed-pool|check-pool-offline|check-pool-open|check-hold-succeeds|verify-reopened|verify-empty|verify-post-empty-survived> ...")
    cmd = sys.argv[1]
    if cmd == "gen-keys":
        cmd_gen_keys(Path(sys.argv[2]))
    elif cmd == "seed":
        cmd_seed(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "seed-timer":
        cmd_seed_timer(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), int(sys.argv[5]))
    elif cmd == "verify-before-move":
        cmd_verify_before_move(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-timer":
        cmd_verify_timer(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]), int(sys.argv[5]))
    elif cmd == "verify-finished-cell":
        cmd_verify_finished_cell(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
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
    elif cmd == "verify-empty":
        cmd_verify_empty(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    elif cmd == "verify-post-empty-survived":
        cmd_verify_post_empty_survived(sys.argv[2], Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        raise SystemExit(f"unknown command: {cmd}")


if __name__ == "__main__":
    main()
