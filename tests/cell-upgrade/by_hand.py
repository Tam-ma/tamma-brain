#!/usr/bin/env python3
"""Runs the steps of the guide's section "If GitHub fails in the middle of a move", as they stand in the guide.

  by_hand.py [options] <window>:<step> ...

A window is one bash that stays open, as a person's terminal does: "server" or "computer", and with a number behind it
one more of them. Every step's last line says OK or STOP. All steps must say OK, except that with --stops-at TEXT the
last one must say STOP, and TEXT.
  --set NAME=VALUE       what a person fills in for <NAME>. <what step 2 said> and <check sum> come from steps 2 and 3.
  --also-before WINDOW:N=COMMAND   (tests only) something that happens in between: runs in that window before step N
  --first-may-stop       the first step may say STOP (tests only): the person goes on with what it names
  --shows TEXT           the last step's output has this text, too
  --replace OLD=NEW      what is different here from a server (its folders, the address, the Compose files)
  --computer-dir DIR     where the computer's window begins
  --token-file FILE      gets the token that step 3 made (tests only), so that the caller can look for it
  --list                 only prints the numbers of the guide's steps
"""
from __future__ import annotations

import argparse
import os
import re
import signal
import subprocess
import sys
from pathlib import Path

GUIDE = Path(__file__).resolve().parents[2] / "docs/HETZNER-DEPLOYMENT.md"
HEADING = "#### If GitHub fails in the middle of a move"
STEP_LIMIT = 900  # seconds; a step that waits for more input ends here, too


def read_steps() -> dict[str, str]:
    text = GUIDE.read_text(encoding="utf-8")
    if text.count(HEADING + "\n") != 1:
        sys.exit(f"the guide does not have the section '{HEADING}' once")
    section = re.split(r"^#{2,4} ", text.split(HEADING + "\n")[1], maxsplit=1, flags=re.M)[0]
    steps: dict[str, str] = {}
    for block in re.findall(r"^```sh\n(.*?)^```$", section, flags=re.M | re.S):
        number = re.match(r"# step (\d+), ", block)
        if not number or number[1] != str(len(steps) + 1):
            sys.exit(f"a command block has no step number, or a wrong one: {block.splitlines()[0]}")
        steps[number[1]] = block
    return steps


class Window:
    def __init__(self, cwd: str | None) -> None:
        self.bash = subprocess.Popen(["bash"], cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                     stderr=subprocess.STDOUT, text=True, bufsize=1, start_new_session=True)
        # A "!" in a command means something in a person's window that it does not mean in a script.
        self.paste("unset HISTFILE; set -o history -o histexpand\n")

    def paste(self, block: str) -> str:
        assert self.bash.stdin and self.bash.stdout
        self.bash.stdin.write(block + "printf '\\n%s\\n' '--end of step--'\n")
        self.bash.stdin.flush()
        out: list[str] = []
        for line in self.bash.stdout:
            if line == "--end of step--\n":
                return "".join(out)
            out.append(line)
        sys.exit("the window closed in the middle of a step:\n" + "".join(out))

    def close(self) -> None:
        assert self.bash.stdin
        self.bash.stdin.close()
        self.bash.wait()


def too_long(*_: object) -> None:
    raise TimeoutError(f"a step took longer than {STEP_LIMIT}s, or waits for input")


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--set", action="append", default=[])
    p.add_argument("--also-before", action="append", default=[])
    p.add_argument("--first-may-stop", action="store_true")
    p.add_argument("--replace", action="append", default=[])
    p.add_argument("--computer-dir")
    p.add_argument("--token-file")
    p.add_argument("--stops-at")
    p.add_argument("--shows")
    p.add_argument("--list", action="store_true")
    p.add_argument("steps", nargs="*")
    a = p.parse_args()
    steps = read_steps()
    if a.list:
        print("\n".join(steps))
        return
    values: dict[str, str] = {}  # what the steps say; what the caller gives goes first
    given = dict(s.split("=", 1) for s in a.set)
    signal.signal(signal.SIGALRM, too_long)
    windows: dict[str, Window] = {}
    token = ""
    said: list[str] = []
    try:
        for i, name in enumerate(a.steps):
            where, number = name.split(":")
            block = steps[number]
            for key, value in {**values, **given}.items():
                block = block.replace(f"<{key}>", value)
            for pair in a.replace:
                old, new = pair.split("=", 1)
                block = block.replace(old, new)
            if left := re.findall(r"<[a-z][a-z 0-9]*>|/opt/tamma-brain", block):
                sys.exit(f"step {number}: not filled in: {left}")
            if where not in windows:
                windows[where] = Window(a.computer_dir if where.startswith("computer") else None)
            signal.alarm(STEP_LIMIT)
            for extra in a.also_before:
                if extra.split("=", 1)[0] == name:
                    windows[where].paste(extra.split("=", 1)[1] + "\n")
            out = windows[where].paste(block)
            if number == "3" and where.startswith("computer"):
                token = windows[where].paste("printf '%s' \"$ADMIN_TOKEN\"\n").strip()
                if a.token_file:
                    with open(os.open(a.token_file, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as f:
                        f.write(token)
            signal.alarm(0)
            said.append(out)
            last = ([ln for ln in out.split("\n") if ln] or ["nothing"])[-1]
            print(f">>> [by hand] step {number}, {where}: {last}", flush=True)
            want_stop = a.stops_at is not None and i == len(a.steps) - 1
            if want_stop and not (last.startswith("STOP: ") and a.stops_at in last):
                sys.exit(f"step {number} should have said STOP and '{a.stops_at}':\n{out}")
            if not want_stop and not (i == 0 and a.first_may_stop) and not last.startswith("OK: "):
                sys.exit(f"step {number} did not say OK:\n{out}")
            if a.shows is not None and i == len(a.steps) - 1 and a.shows not in out:
                sys.exit(f"step {number} does not show '{a.shows}':\n{out}")
            if number == "2":
                values["what step 2 said"] = last
            if found := re.search(r"check sum is ([0-9a-f]{64})$", last):
                values["check sum"] = found[1]
        if token and any(token in out for out in said):
            sys.exit("a step showed the token")
    finally:
        signal.alarm(0)
        for w in windows.values():
            if sys.exc_info()[0]:
                w.bash.kill()
            w.close()


if __name__ == "__main__":
    main()
