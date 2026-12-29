#!/usr/bin/env python3
"""Tests of deploy/hetzner/compare-backups.py, and the made-up stores for the test
with Docker (test-compare-backups.sh).

    test-compare-backups.py [Class.test]             the unit tests
    test-compare-backups.py sql <from|to> <cell> <all|clean>
    test-compare-backups.py redis <from|to> <all|clean>      commands for redis-cli
    test-compare-backups.py log <all|clean>                  the deletion log
    test-compare-backups.py counts <file>    keys for the stand-in for Redis, to the
                                             file, and the lines count-stores.sh must print
    test-compare-backups.py ids                                  every made-up id
    test-compare-backups.py times                                both times, in seconds

"clean" leaves out what is not in the log, expired or old enough. Every made-up id has the
word "madeup" in it, or is one of the run ids below.
"""

import hmac
import importlib.util
import io
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from collections import Counter
from contextlib import redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CODE = Path(os.environ.get("COMPARE_BACKUPS_PY") or ROOT / "deploy/hetzner/compare-backups.py")
spec = importlib.util.spec_from_file_location("compare_backups", CODE)
cb = importlib.util.module_from_spec(spec)
sys.dont_write_bytecode = True
spec.loader.exec_module(cb)

H = cb.HOUR
# A whole second, some days ago; stable for a day so that the parts of a test agree.
T0 = int(os.environ.get("COMPARE_TEST_T0") or time.time() // 86400 * 86400 - 4 * 86400) * 1000
T1 = T0 + 24 * H
P = "tamma:brain:v1:"
RUN = {name: f"{n:08x}-0000-4000-8000-0000feedface" for n, name in enumerate(
    ("idle", "old", "erased", "waiting", "plain", "kept", "child", "ended"), 1)}


def scope(name):
    return "{" + RUN[name].replace("-", "") + "}"


def directive(**d):
    return json.dumps(d)


AWAITS = directive(kind="await_human", stageId="s", bookmarkId="b")
MIN = 60_000


def instance(name, created, updated, seat="kept", pool="desktop", parent=None, status="Running", what=None, **props):
    p = {"Tamma:BrainCell:TenantId": f"madeup-t-{seat}", "Tamma:BrainCell:SeatId": f"madeup-s-{seat}",
         "Tamma:BrainCell:Pool": pool, "Tamma:BrainCell:RunId": RUN.get(name, "") if pool == "desktop" else ""}
    if what:
        p["Tamma:BrainCell:Directive"] = what
    p |= {f"Tamma:BrainCell:{k}": v for k, v in props.items()}
    return {"id": f"madeup-{pool}-{name}", "parent": parent and f"madeup-{pool}-{parent}", "status": status,
            "created": T0 + created * H, "updated": T0 + updated * H,
            # A text with a \u0000, as the cell may store one.
            "data": json.dumps({"status": status, "note": "a\u0000b", "properties": p})}


def claim(name, at, pool="desktop", number=None):
    """One of the second backup has a later number than one of the first, as after a delete."""
    return {f"madeup-{pool}-{name}": (f"madeup-{pool}-{name}", int(T0 + at * H), number or (2 if at > 0 else 1))}


def dev(seat, what):
    return f"{P}dev:{{madeup-t-{seat}/madeup-s-{seat}}}:{what}"


def entry(at, seat, tenant=None, kind="erase"):
    return {"name": f"{kind}/{int(at):013d}/madeup-t-{tenant or seat}/madeup-s-{seat}", "expiration": 0}


def scenario(clean=False):
    """{"from": side, "to": side, "log": [...]}; a side has cells and keys."""
    kept = instance("kept", -5, -1)
    gone = [
        instance("idle", -40, -30),
        instance("idle-child", -39, -30, parent="idle"),
        instance("old", -150, -1),
        instance("erased", -3, -1, seat="erased"),
    ]
    saas_kept, saas_gone = instance("kept", -500, -400, pool="saas"), [instance("erased", -9, -8, "erased", "saas")]
    if not clean:
        gone += [instance("waiting", -120, -100, what=AWAITS), instance("plain", -3, -1)]
        # As idle as the Desktop's, but this cell has no such rule.
        saas_gone.append(instance("idle", -400, -300, pool="saas"))

    def rows(instances, pool, extra):
        out = {cb.INSTANCES: {}, "Elsa.Bookmarks": {}, "Elsa.ActivityExecutionRecords": {}, "Elsa.WorkflowExecutionLogRecords": {},
               cb.CLAIMS: {}, "Elsa.WorkflowDefinitions": {}, "Elsa.KeyValuePairs": {}}
        for i in instances:
            out[cb.INSTANCES][i["id"]] = (i["id"],)
            out["Elsa.Bookmarks"]["madeup-b-" + i["id"]] = (i["id"],)
        out["Elsa.WorkflowDefinitions"] = {f"madeup-{pool}-def-{n}": (None,) for n in range(3)}
        for table, more in extra.items():
            out[table] |= more
        return out

    first = {"desktop": ([kept, *gone], rows([kept, *gone], "desktop", {
        cb.CLAIMS: claim("idle", -30) | claim("long-gone", -160),
        "Elsa.KeyValuePairs": {} if clean else {"madeup-pair": (None,)}})),
        "saas": ([saas_kept, *saas_gone], rows([saas_kept, *saas_gone], "saas", {}))}
    # Who deletes a run takes the claim of each of its instances.
    second = {"desktop": ([kept], rows([kept], "desktop", {
        cb.CLAIMS: claim("idle", 20) | claim("idle-child", 20) | claim("old", 17) | claim("erased", 23.4)})),
              "saas": ([saas_kept], rows([saas_kept], "saas", {cb.CLAIMS: claim("erased", 23.4, "saas")}))}

    # name -> (type, expiry in hours after T0 or None, content)
    was = {
        f"{P}dpop:{'0a' * 32}": ("string", 2, "1"),
        # Past at the first save already, an hour before it, and at it.
        f"{P}dpop:{'0b' * 32}": ("string", -2, "1"),
        f"{P}dpop:{'0c' * 32}": ("string", -1, "1"),
        f"{P}dpop:{'0d' * 32}": ("string", 0, "1"),
        f"{P}hwm:{scope('kept')}": ("string", 40, "1"),
        f"{P}pos:{scope('kept')}": ("string", None, "x"),
        dev("kept", "active"): ("hash", None, ["madeup-d-1", "madeup-d-2"]),
        dev("erased", "active"): ("hash", None, ["madeup-d-3"]),
        f"{P}pin:{{desktop}}:madeup-t-kept": ("string", None, "cell"),
        f"{P}pin:{{desktop}}:madeup-t-erased": ("string", None, "cell"),
        f"{P}cells:{{cells}}:map": ("hash", None, ["cell"]),
        f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds": ("zset", None, T0 + 3 * H),
        f"{P}gh:seat:{{madeup-t-erased/madeup-s-erased}}:links": ("set", None, ["1"]),
    }
    now = {k: v for k, v in was.items() if "kept" in k or "cells" in k}
    del now[f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds"]
    now |= {f"{P}hwm:{scope('kept')}": was[f"{P}hwm:{scope('kept')}"], f"{P}pos:{scope('kept')}": ("string", None, "y"),
            f"{P}term:{scope('ended')}": ("string", None, "x"),
            dev("erased", "revoked"): ("set", 24.5, ["!erased", "madeup-d-3"])}
    if not clean:
        was |= {
            # A link the erased seat made, with its reverse index.
            f"{P}gh:inst:{{1}}:links": ("hash", None, ["madeup-t-erased"]),
            f"{P}gh:inst:{{1}}:seen": ("hash", None, ["madeup-t-erased"]),
            f"{P}gh:inst:{{1}}:allow:madeup-t-erased": ("set", None, ["7"]),
            f"{P}gh:tenant:{{madeup-t-erased}}:insts": ("set", None, ["1"]),
            f"{P}pos:{scope('ended')}": ("string", None, "x"),
            f"{P}head:{scope('ended')}": ("string", None, "x"),
            f"{P}hwm:{scope('plain')}": ("string", 40, "1"),
            f"{P}pos:{scope('plain')}": ("string", None, "x"),
            f"{P}pos:{scope('idle')}": ("string", None, "x"),
            f"{P}pos:{scope('child')}": ("string", None, "x"),
            dev("kept", "active"): ("hash", None, [f"madeup-d-{n}" for n in (1, 2, 4, 5)]),
            dev("unlisted", "active"): ("hash", None, ["madeup-d-6"]),
            f"{P}pin:{{saas}}:madeup-t-unlisted": ("string", None, "cell"),
            "madeup:thing": ("string", None, "x"),
        }
        now |= {dev("kept", "revoked"): ("set", None, ["madeup-d-4"])}
    log = [entry(T0 + 23.5 * H, "erased"), entry(T0 - 5 * H, "unlisted"), entry(T0 - 5 * H, "kept")]
    return {"from": {"cells": first, "keys": was}, "to": {"cells": second, "keys": now}, "log": log}


# --- The scenario as the files compare-backups.sh writes ------------------------


def device_line(keys):
    return f"devices {sum(len(c) for k, (_, _, c) in keys.items() if cb.kind_of(k)[0] == 'dev-active')}"


def write(folder, s):
    for side, at in (("from", T0), ("to", T1)):
        d = folder / side
        d.mkdir(parents=True)
        d.joinpath("manifest.json").write_text(json.dumps({"taken_at_ms": at - s.get("dumps", MIN), "objects": []}))
        d.joinpath("redis.time").write_text(f"{at // 1000}\n")
        counts = [f"time {at}"]
        for pool, (instances, rows) in s[side]["cells"].items():
            d.joinpath(f"{pool}.instances").write_text("".join(json.dumps(i) + "\n" for i in instances) + "end\n")
            made = [{"t": t, "k": json.dumps([k]), "i": i, "a": more[0] if more else None, "g": more[1] if more else None}
                    for t, rs in rows.items() for k, (i, *more) in rs.items()]
            d.joinpath(f"{pool}.rows").write_text("".join(json.dumps(r) + "\n" for r in made) + "end\n")
            counts += [f"table {pool} {t} {len(rs)}" for t, rs in rows.items()] + [f"ok {pool}"]
        keys = []
        for name, (kind, expiry, content) in s[side]["keys"].items():
            key = {"k": name, "t": kind, "e": -1 if expiry is None else int(T0 + expiry * H)}
            key |= {"hash": {"fields": content}, "set": {"members": content}, "zset": {"score": str(content)}}.get(kind, {})
            keys.append(key)
        d.joinpath("redis.keys").write_text("".join(json.dumps(k) + "\n" for k in keys) + "end\n")
        kinds = Counter(f"keys {cb.kind_of(k['k'])[0]} {'none' if k['e'] < 0 else 'expiry'}" for k in keys)
        d.joinpath("redis.total").write_text(f"{len(keys)}\n")
        counts += [f"{k} {n}" for k, n in kinds.items()] + [device_line(s[side]["keys"]), "ok redis", "end"]
        d.joinpath("counts").write_text("\n".join(counts) + "\n")
    folder.joinpath("live").write_text((folder / "to/counts").read_text())
    folder.joinpath("deletion-log.json").write_text(json.dumps(s["log"]))


def sql(rows_of, instances):
    lit = lambda v: "null" if v is None else "'" + str(v).replace("'", "''") + "'"
    at = lambda ms: "null" if ms is None else f"to_timestamp({ms / 1000})"
    out = ['create schema "Elsa";',
           'create table "Elsa"."WorkflowInstances" ("Id" text primary key, "ParentWorkflowInstanceId" text, "Status" text not null,'
           ' "SubStatus" text not null default \'Suspended\', "CreatedAt" timestamptz not null, "UpdatedAt" timestamptz not null, "Data" text);',
           'create table "Elsa"."Bookmarks" ("Id" text primary key, "WorkflowInstanceId" text);',
           'create table "Elsa"."WorkflowDefinitions" ("Id" text primary key);',
           'create table "Elsa"."KeyValuePairs" ("Id" text primary key, "SerializedValue" text);',
           'create table "Elsa".tamma_brain_run_claims (instance_id text primary key, generation bigint not null, updated_at timestamptz not null);',
           'create table "Elsa"."ActivityExecutionRecords" ("Id" text primary key, "WorkflowInstanceId" text);',
           'create table "Elsa"."WorkflowExecutionLogRecords" ("Id" text primary key, "WorkflowInstanceId" text);',
           'create table "Elsa"."Empty" ("Id" text);']
    out += [f'insert into "Elsa"."WorkflowInstances" values ({lit(i["id"])}, {lit(i["parent"])}, {lit(i["status"])}, \'Suspended\','
            f' {at(i["created"])}, {at(i["updated"])}, {lit(i["data"])});' for i in instances]
    for table, values in (("Bookmarks", lambda k, i: f"{lit(k)}, {lit(i)}"), ("WorkflowDefinitions", lambda k, i: lit(k)),
                          ("KeyValuePairs", lambda k, i: f"{lit(k)}, 'x'"), ("tamma_brain_run_claims", lambda k, i, a, g: f"{lit(k)}, {g}, {at(a)}")):
        out += [f'insert into "Elsa"."{table}" values ({values(k, *row)});' for k, row in rows_of["Elsa." + table].items()]
    return "\n".join(out)


def redis_commands(keys):
    for name, (kind, expiry, content) in keys.items():
        if kind == "hash":
            yield f"HSET {name} " + " ".join(f"{f} v" for f in content)
        elif kind == "set":
            yield f"SADD {name} " + " ".join(content)
        elif kind == "zset":
            yield f"ZADD {name} {content} m"
        else:
            yield f"SET {name} {content}"
        if expiry is not None:
            yield f"PEXPIREAT {name} {int(T0 + expiry * H)}"


def ids():
    s = scenario()
    found = set(RUN.values()) | {r.replace("-", "") for r in RUN.values()} | {"madeup"}
    for side in ("from", "to"):
        found |= {i["id"] for cell, _ in s[side]["cells"].values() for i in cell}
    return found


def stand_in(path):
    """One key of each kind and more, with what count-stores.sh must say about them."""
    keys = {}
    for name, (kind, expiry, content) in scenario()["from"]["keys"].items():
        keys[name] = {"ttl": -1 if expiry is None else 5000, "len": len(content) if kind == "hash" else 0}
    seat, x = "{madeup-t/madeup-s}", "ab" * 32
    for rest in (f"idem:{{{x[:32]}}}:next:7", f"term:{{{x[:32]}}}", f"dev:{seat}:revoked", "cell_cnt:{saas}", "cells:{cells}:ver",
                 f"gh:dlv:{x}", f"gh:state:{x}", f"gh:pending:{x}", "gh:inst:{1}:links", "gh:inst:{1}:seen", "gh:inst:{1}:allow:madeup-t",
                 "gh:inst:{1}:repos", "gh:inst:{1}:repo:2", f"gh:seat:{seat}:links", f"gh:seat:{seat}:q", f"gh:seat:{seat}:seq",
                 f"gh:seat:{seat}:gap", f"gh:seat:{seat}:pushed:{x}", "gh:tenant:{madeup-t}:insts",
                 # Nearly a kind, and none.
                 f"dpop:{x}0", f"dpop:{x.upper()}", "pin:{other}:madeup-t", f"dev:{seat}:active:x", "term:{ab}", "gh:inst:{x}:links"):
        keys[P + rest] = {"ttl": -1, "len": 0}
    keys |= {name: {"ttl": 7, "len": 0} for name in (f"other:{P}term:{{{x[:32]}}}", f"tamma:brain:v2:dev:{seat}:active", f"dpop:{x}",
                                                     # An empty name, and odd ones. Each is a key.
                                                     "", "madeup; a name\twith more", 'madeup "\\\n x\n"', f"{P}pin:{{desktop}}:a b", "madeup \x00\xe9")}
    keys[f"tamma:brain:v2:dev:{seat}:active"]["len"] = 3
    assert {cb.kind_of(k)[0] for k in keys} == set(cb.KINDS) | {"other", "other-prefix"}
    was = scenario()["from"]["keys"]
    print("\n".join(f"keys {k} {n}" for k, n in Counter(
        f"{cb.kind_of(k)[0]} {'none' if v['ttl'] < 0 else 'expiry'}" for k, v in keys.items()).items()))
    print(device_line(was))
    for cell in ("desktop", "saas"):
        print(f"table {cell} Elsa.Bookmarks 4\ntable {cell} Elsa.WorkflowInstances 2\nok {cell}")
    print("ok redis\nend")
    Path(path).write_text(json.dumps(keys))


# --- The tests --------------------------------------------------------------------

UNREAD, LEFT, AGAINST, NEAR = "could not be read", "leftovers found", "contradiction found", "too close to tell"
LOGGED, EXPIRED, OLD, NONE = "in the deletion log", "expired by its own time", "old enough by the rule", "none of these"
IDS = ids()


def add(s, side, *instances, pool="desktop"):
    """More instances in one of the backups."""
    listed, rows = s[side]["cells"][pool]
    for i in instances:
        listed.append(i)
        rows[cb.INSTANCES][i["id"]] = (i["id"],)


def claims(s, side, *rows, pool="desktop"):
    for r in rows:
        s[side]["cells"][pool][1][cb.CLAIMS] |= r


def key(name):
    return f"{P}gh:{name}"


class Base(unittest.TestCase):
    """Each test starts from made-up stores in which each thing that went has a clean group, and changes one thing."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.top, self.n = Path(tmp.name), 0

    def run_it(self, s, spoil=lambda d: None):
        """Runs the program, and keeps kind -> thing -> (group, two reasons, notes) in "kinds"."""
        self.n += 1
        self.dir = self.top / str(self.n)
        write(self.dir, s)
        spoil(self.dir)
        made = []
        real = cb.Kind.__init__
        cb.Kind.__init__ = lambda kind, *a: (made.append(kind), real(kind, *a))[1]
        old, sys.argv = sys.argv, ["x", str(self.dir), str(self.dir / "report.md")]
        out = io.StringIO()
        try:
            with redirect_stdout(out):
                cb.main()
        finally:
            sys.argv, cb.Kind.__init__ = old, real
        self.output, self.report = out.getvalue(), (self.dir / "report.md").read_text()
        for text, what in ((self.output, "output"), (self.report, "report")):
            for i in IDS:
                self.assertNotIn(i, text, f"an id in the {what}")
        # Public, so it is the same whatever was found.
        self.assertEqual(self.output, "The answers are in the report.\n")
        self.assertIn("The groups of each kind add up to what went.", self.report)
        self.assertNotRegex(self.report.lower(), "covered|explain|verdict")
        self.kinds = {k.name: k.placed for k in made}
        return self.kinds

    def group(self, change=lambda s: None, spoil=lambda d: None, kind="runs, desktop", thing="madeup-desktop-x"):
        s = scenario(clean=True)
        change(s)
        placed = self.run_it(s, spoil)[kind]
        self.assertIn(thing, placed)
        return placed[thing][0]

    def notes(self, kind="runs, desktop", thing="madeup-desktop-x"):
        return [text for text, _ in self.kinds[kind][thing][2]]


class Report(Base):
    def counts(self, kind):
        return {thing: group for thing, (group, _, _) in self.kinds[kind].items()}

    def test_every_kind_of_thing(self):
        self.run_it(scenario())
        name = "madeup-desktop-{}".format
        self.assertEqual(self.counts("runs, desktop"), {
            name("idle"): OLD, name("old"): OLD, name("erased"): LOGGED, name("waiting"): NONE, name("plain"): NONE})
        self.assertEqual(self.counts("runs, saas"), {"madeup-saas-erased": LOGGED, "madeup-saas-idle": NONE})
        of = lambda kind: Counter(self.counts(kind).values())
        self.assertEqual(of("Elsa.KeyValuePairs, desktop"), {NONE: 1})
        self.assertEqual(of(f"{cb.CLAIMS}, desktop"), {OLD: 1})
        self.assertEqual(of("Elsa.Bookmarks, desktop"), {OLD: 3, LOGGED: 1, NONE: 2})
        self.assertEqual(of("seats"), {LOGGED: 1, NONE: 1})
        self.assertEqual(of("devices"), {LOGGED: 1, NONE: 3})
        for kind, want in {"dpop": {EXPIRED: 4}, "hwm": {NONE: 1}, "pos": {NONE: 4}, "head": {NONE: 1}, "pin": {LOGGED: 1, NONE: 1},
                           "gh-seat-binds": {EXPIRED: 1}, "other": {NONE: 1}, "gh-inst-links": {NONE: 1}, "gh-inst-seen": {NONE: 1},
                           "gh-inst-allow": {NONE: 1}, "gh-seat-links": {LOGGED: 1}, "gh-tenant-insts": {NONE: 1}}.items():
            self.assertEqual(of(f"keys {kind}"), want, kind)
        for line in ("| runs, desktop | 6 | 1 | 5 | 0 | 0 | 0 | 0 | 1 | 0 | 2 | 2 | 0 |", "| devices | 6 | 2 | 4 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 3 | 0 |",
                     "| keys pos | none of these | end record only in the second backup | 1 |", "| keys pos | none of these | no end record | 3 |",
                     "| devices | none of these | revoked in the second backup | 1 |", "| runs, desktop | none of these | waits without a deadline | 1 |",
                     "| workflow instances that went, desktop | 6 |", "Live counts: finished."):
            self.assertIn(line + "\n", self.report)

    def test_the_clean_stores(self):
        self.run_it(scenario(clean=True))
        for kind, placed in self.kinds.items():
            self.assertLessEqual({g for g, _, _ in placed.values()}, {LOGGED, EXPIRED, OLD}, kind)
        self.assertEqual(self.look(), [])

    def look(self):
        part = self.report.split("| kind | number | group | facts |\n|---|---|---|---|\n")[1]
        return [line[2:-2].split(" | ") for line in part.split("\n## ")[0].splitlines() if line.startswith("|")]

    def test_the_first_group_that_fits(self):
        self.assertEqual(cb.GROUPS, (UNREAD, LEFT, AGAINST, NEAR, LOGGED, EXPIRED, OLD, NONE))
        for n, group in enumerate(cb.GROUPS):
            kind = cb.Kind("x", {1}, set())
            kind.add(1, set(cb.GROUPS[n:]))
            self.assertEqual(kind.groups(), {group: 1})
            self.assertEqual(kind.placed[1][1], group in (LOGGED, EXPIRED))

    def test_two_reasons(self):
        def change(s):
            add(s, "from", instance("x", -40, -30, seat="erased"))
            claims(s, "to", claim("x", 23.4))
        self.assertEqual(self.group(change), LOGGED)
        self.assertRegex(self.report, r"\| runs, desktop \| 5 \| 1 \| 4 \| 0 \| 0 \| 0 \| 0 \| 2 \| 0 \| 2 \| 0 \| 1 \|")

    def test_numbers_that_do_not_add_up(self):
        real = cb.Kind.add
        for what, broken in {"one is left out": lambda k, t, *a: None if "idle" in str(t) else real(k, t, *a),
                             "one is counted twice": lambda k, t, *a: (real(k, t, *a), real(k, t, *a)),
                             "one is in no group": lambda k, t, *a: (real(k, t, *a), k.placed.update({t: ("x", False, ())}))}.items():
            with self.subTest(what):
                cb.Kind.add = broken
                try:
                    with self.assertRaises(AssertionError):
                        self.run_it(scenario(clean=True))
                finally:
                    cb.Kind.add = real
                self.assertRegex(self.report, r"The numbers don't add up\*\* for: runs, desktop")

    def test_look_at_this(self):
        self.run_it(scenario())
        listed = self.look()
        wanted = sum(g not in (LOGGED, EXPIRED, OLD) for placed in self.kinds.values() for g, _, _ in placed.values())
        self.assertEqual(len(listed), wanted)
        self.assertIn(["waits without a deadline"], [line[3].split(", ")[1:] for line in listed if line[0] == "runs, desktop"])
        # As the report says it: the number of a thing can be found again, by who has its id.
        value = re.search(r"the text `([0-9a-f]{32})`", self.report)[1]
        for kind, things in self.kinds.items():
            order = sorted(things, key=lambda t: hmac.new(value.encode(), f"{kind}\0{t}".encode(), "sha256").hexdigest())
            for name, number, group, _ in (line for line in listed if line[0] == kind):
                self.assertEqual(things[order[int(number) - 1]][0], group)
        first = self.report
        self.run_it(scenario())
        self.assertNotIn(value, self.report)
        self.assertNotEqual(first, self.report)

    def test_what_it_does_not_look_for(self):
        self.run_it(scenario())
        self.assertLess(self.report.index("does not look for"), 60)
        for word in ("value that changed", "missing from a key", "child runs", "exceptions", "Contradictions other than", "Accounts and subscriptions"):
            self.assertIn(word, self.report[:2500])

    def test_no_judgement_in_the_program(self):
        for f in (*(ROOT / "deploy/hetzner").glob("compare-backups.*"), ROOT / ".github/workflows/compare-backups.yml"):
            self.assertNotRegex(f.read_text().lower(), r"covered|\bexplain|verdict", f.name)

    def test_what_cannot_be_read(self):
        def cut(name):
            return lambda d: (d / name).write_text((d / name).read_text()[:-10])

        def put(name, text):
            return lambda d: (d / name).write_text(text)

        def twice(name, a, b, n=1):
            """Line b is replaced by line a: as many lines, one thing less."""
            def spoil(d):
                lines = (d / name).read_text().splitlines()
                pick = lambda part: next(i for i, line in enumerate(lines) if part in line)
                lines[pick(b)] = lines[pick(a)]
                (d / name).write_text("\n".join(lines) + "\n")
            return spoil
        db, redis, every = ["database desktop"], ["Redis"], ["database desktop", "database saas", "Redis"]
        kept, idle = '"id": "madeup-desktop-kept"', '"id": "madeup-desktop-idle"'
        for name, (spoil, broken) in {
            "an export is cut": (cut("from/desktop.instances"), db),
            "rows are cut": (cut("to/desktop.rows"), db),
            "an export is gone": (lambda d: (d / "to/desktop.rows").rename(d / "x"), db),
            "the counts differ from the export": (lambda d: (d / "from/counts").write_text(
                (d / "from/counts").read_text().replace("table desktop Elsa.Bookmarks 5", "table desktop Elsa.Bookmarks 6")), db),
            "an instance twice, another one missing": (twice("from/desktop.instances", kept, idle), db),
            "a row twice, another one missing": (twice("from/desktop.rows", "madeup-b-madeup-desktop-kept", "madeup-b-madeup-desktop-old"), db),
            "a claim without its number": (lambda d: (d / "from/desktop.rows").write_text(
                re.sub(r'"g": \d+', '"g": null', (d / "from/desktop.rows").read_text())), db),
            "a key twice, another one missing": (twice("from/redis.keys", "0a0a", "0b0b"), redis),
            "the counts have no end": (cut("from/counts"), every),
            "keys are cut": (cut("to/redis.keys"), redis),
            "the time of Redis is of another day": (put("to/redis.time", str(T1 // 1000 + 86400)), redis),
            "Redis was not read": (lambda d: (d / "from/redis.time").rename(d / "x"), redis),
            "no manifest": (lambda d: (d / "from/manifest.json").rename(d / "x"), every),
            "the wrong way round": (put("from/manifest.json", json.dumps({"taken_at_ms": T1 + H})), every),
        }.items():
            with self.subTest(name):
                self.run_it(scenario(clean=True), spoil)
                self.assertIn(f"nothing of it is counted below: {', '.join(broken)}.\n", self.report)

    def test_without_the_log(self):
        """What the log could say something about has no group without it."""
        for spoil in (lambda d: (d / "deletion-log.json").rename(d / "x"),
                      lambda d: (d / "deletion-log.json").write_text("{}"),
                      lambda d: (d / "deletion-log.json").write_text(json.dumps(scenario()["log"] + [{"name": "erase/5/madeup-t/madeup-s"}]))):
            self.run_it(scenario(clean=True), spoil)
            for kind in ("runs, desktop", "runs, saas", "seats", "devices", "keys pin", "keys gh-seat-links"):
                self.assertEqual(set(self.counts(kind).values()), {UNREAD}, kind)
            self.assertEqual(set(self.counts("keys dpop").values()), {EXPIRED})
        # Nor when the first backup does not say from when on the log counts.
        self.run_it(scenario(clean=True), lambda d: (d / "from/redis.time").rename(d / "x"))
        self.assertEqual(set(self.counts("runs, desktop").values()), {UNREAD})

    def test_the_log_must_reach(self):
        entries = scenario()["log"]
        for now in (T0 + 31 * 24 * H, T1 + 1000):
            with self.assertRaises(cb.Unreadable):
                cb.DeletionLog(entries, T0, T1, now)
        log = cb.DeletionLog(entries, T0, T1, T1 + H)
        self.assertEqual(log.seat(("madeup-t-erased", "madeup-s-erased")), [T0 + 23.5 * H])

    def test_a_table_without_a_primary_key(self):
        def spoil(d):
            f = d / "from/desktop.rows"
            f.write_text('{"t": "Elsa.Loose", "k": null, "i": null, "a": null, "g": null}\n' + f.read_text())
            c = d / "from/counts"
            c.write_text(c.read_text().replace("ok desktop", "table desktop Elsa.Loose 1\nok desktop"))
        self.assertEqual(self.group(spoil=spoil, kind="Elsa.Loose, desktop", thing="from 0"), UNREAD)

    def test_live_differences_are_listed(self):
        def spoil(d):
            f = d / "live"
            f.write_text(f.read_text().replace("table saas Elsa.Bookmarks 1", "table saas Elsa.Bookmarks 8"))
        self.run_it(scenario(), spoil)
        self.assertIn("| table saas Elsa.Bookmarks | 1 | 8 | +7 |", self.report)

    def test_live_counts_that_cannot_be(self):
        for a, b in (("devices 2\n", ""), ("devices 2\n", "devices 2\ndevices 2\n")):
            def spoil(d):
                text = (d / "live").read_text()
                self.assertIn(a, text)
                (d / "live").write_text(text.replace(a, b))
            self.run_it(scenario(), spoil)
            self.assertIn("Live counts: not finished.", self.report)

    def test_a_failure_shows_nothing(self):
        r = subprocess.run([sys.executable, "-I", str(CODE), "/madeup/x", "/madeup/y"], capture_output=True, text=True)
        self.assertEqual((r.returncode, r.stdout, r.stderr), (1, "::error::The comparison could not be made.\n", ""))

    def test_further_apart_than_the_idle_limit(self):
        global T1
        self.run_it(scenario())
        self.assertNotIn("further apart than", self.report)
        old, T1 = T1, T0 + 48 * H
        try:
            self.run_it(scenario())
        finally:
            T1 = old
        self.assertIn("further apart than 46 hours", self.report)

    # The same lists in three places.

    def test_every_documented_key_has_a_kind(self):
        found = 0
        for name in ("keys.rs", "github.rs"):
            for row, of in re.findall(r"^//! \| `<p>:([^`]+)` \| (\w+) \|", (ROOT / "crates/tamma-brain-redis/src" / name).read_text(), re.M):
                for form, value in (("<hex proof id>", "a" * 64), ("<hex scope>", "a" * 32), ("<op>", "next"), ("<step_seq>", "1"),
                                    ("<pool>", "saas"), ("<sha256 hex>", "a" * 64), ("<id>", "1"), ("<repo>", "1"),
                                    ("<tenant>", "t"), ("<seat>", "s")):
                    row = row.replace(form, value)
                kind = cb.kind_of(P + row)[0]
                self.assertEqual(cb.TYPES.get(kind), of, row)
                self.assertEqual({cb.kind_of(p + row)[0] for p in ("", "tamma:brain:v2:", "x:" + P, "tamma:brain:v1x:")}, {"other-prefix"}, row)
                found += 1
        self.assertGreaterEqual(found, 24)
        self.assertEqual({cb.kind_of(n)[0] for n in ("", "a b", P, P + "dpop:x", "madeup:thing", P + "pin:{desktop}:a b")}, {"other"})

    def test_the_time_of_grace_is_the_gateways(self):
        auth = (ROOT / "crates/tamma-brain-core/src/auth.rs").read_text()
        ms = lambda name: eval(re.search(rf"const {name}: \w+ = ([0-9_ *]+);", auth)[1])  # numbers and * only
        self.assertEqual(cb.GRACE_MS, ms("MAX_SEAT_BEARER_TTL_S") * 1000 + ms("SEAT_ERASE_CLOCK_SKEW_MS"))
        self.assertIn(f'ERASED_SEAT_MARKER: &str = "{cb.ERASED}";', auth)
        self.assertEqual(cb.TYPES.keys(), cb.KINDS.keys())

    def test_the_limits_are_not_changed_in_the_deployment(self):
        for f in (ROOT / "deploy").rglob("*"):
            if f.is_file() and not f.name.startswith("compare-backups"):
                self.assertNotRegex(f.read_text(errors="replace"), "RUN_RETENTION_HOURS|RUN_MAX_AGE_HOURS|RunRetentionHours|RunMaxAgeHours", f.name)


class Runs(Base):
    def x(self, *instances, claimed=20, **k):
        """The group of the run "x", of which nothing is left."""
        def change(s):
            add(s, "from", *instances)
            for i in instances:
                claims(s, "to", claim(i["id"][len("madeup-desktop-"):], claimed))
        return self.group(change, **k)

    def idle(self, what=None, updated=-30, **k):
        return instance("x", -40, updated, what=what, **k)

    def test_old_enough(self):
        self.assertEqual(self.x(self.idle()), OLD)
        self.assertEqual(self.x(instance("x", -160, -1)), OLD)
        self.assertEqual(self.x(instance("x", -140, -1)), NONE)
        # One fresh instance keeps the run, and so does the end of a wait.
        self.assertEqual(self.x(self.idle(), instance("x-child", -40, -1, parent="x")), NONE)
        self.assertEqual(self.x(self.idle(AnsweredAt=str(T0 - H))), NONE)
        self.assertEqual(self.x(self.idle(directive(kind="await_human", stageId="s", expiresAtMs=T0))), OLD)
        self.assertEqual(self.x(self.idle(directive(kind="retry_wait", stageId="s", retryAtMs=T0))), NONE)
        # A newer cell's run stays.
        self.assertEqual(self.x(self.idle(RequiresEngine="29")), OLD)
        self.assertEqual(self.x(self.idle(), instance("x-child", -40, -30, parent="x", RequiresEngine="30")), NONE)
        self.assertIn("needs a newer cell", self.notes())
        # Another pool's run is never swept.
        self.assertEqual(self.x(self.idle(pool="saas") | {"id": "madeup-desktop-x"}), NONE)

    def test_old_enough_too_late(self):
        """The dump may have been made at any time from the start of the backup to the save of Redis."""
        for minutes, group in ((-36, OLD), (-34, NEAR), (-20, NEAR), (3, NEAR), (7, NONE)):
            with self.subTest(minutes):
                def change(s):
                    s["dumps"] = 30 * MIN
                    add(s, "from", instance("x", -40, 24 - 46 + minutes / 60 - 0.0001))
                    claims(s, "to", claim("x", 23.9))
                self.assertEqual(self.group(change), group)

    def test_waits_without_a_deadline(self):
        step = lambda **p: json.dumps({"exact_calls": [{"action": "forge.pr.checks.wait", "params": p}]})
        execute = lambda **d: directive(kind="execute", stageId="s", bookmarkId="b", **d)
        for run in ([self.idle(AWAITS)], [self.idle(directive(kind="retry_wait", stageId="s"))], [self.idle(execute(), StepWait="b|5")],
                    [self.idle(execute(stepJson=step(), sentAtMs=T0))],
                    [self.idle('{"Kind": "await_human", "StageId": "s"}')], [self.idle('{"KIND": "retry_wait", "stageid": "s"}')],
                    # Too large for the cell's number type: it reads no deadline.
                    [self.idle(execute(stepJson=step(deadline_minutes=2 ** 31), sentAtMs=5))],
                    [self.idle(), instance("x-child", -40, -30, parent="x", what=AWAITS)]):
            self.assertEqual(self.x(*run), NONE)
            self.assertIn("waits without a deadline", self.notes())
        for run in ([self.idle(AWAITS, status="Finished")], [self.idle(execute(), StepWait="c|5")],
                    [self.idle(execute(stepJson=step(deadline_minutes=60), sentAtMs=T0 - 30 * H))],
                    # A wait of a child counts only while its parent can still get to it.
                    [self.idle(status="Finished"), instance("x-child", -40, -30, parent="x", what=AWAITS)]):
            self.assertEqual(self.x(*run), OLD)
        self.assertEqual(self.x(self.idle(execute(stepJson=step(deadline_minutes=60), sentAtMs=T0))), NONE)
        self.assertNotIn("waits without a deadline", self.notes())

    def test_a_directive_the_cell_reads_otherwise(self):
        ok = dict(kind="execute", stageId="s", bookmarkId="b", sentAtMs=5)
        call = lambda params: json.dumps({"exact_calls": [{"action": "forge.pr.checks.wait", "params": params}]})
        for good in (ok, ok | {"stepJson": call({"deadline_minutes": 5})}, ok | {"awaitAll": False, "countTargets": None, "options": [], "question": "x",
                                                                                "retryAttempt": "3", "document": {"id": 1}}):
            self.assertEqual(self.x(self.idle(directive(**good))), OLD, good)
        broken = ["{madeup", "[]", "5", '"x"', '{"kind": "execute"}', '{"stageId": "s"}', '{"kind": null, "stageId": "s"}',
                  '{"kind": "execute", "Kind": "await_human", "stageId": "s"}', '{"kind": "a new kind", "stageId": "s"}',
                  '{"kind": "execute", "stageId": "s", "sentAtMs": NaN}', {"kind": "execute", "stageId": "s"}]
        broken += [directive(**ok | more) for more in (
            {"sentAtMs": True}, {"sentAtMs": 1.5}, {"sentAtMs": "x"}, {"retryAtMs": [5]}, {"retryAtMs": 2 ** 63}, {"bookmarkId": 5}, {"stepJson": 5},
            {"awaitAll": 42}, {"awaitAll": None}, {"allowAutoAnswer": "true"}, {"assumed": 1}, {"question": 5}, {"options": {"a": 1}},
            {"document": "x"}, {"document": []}, {"retryAttempt": 2 ** 31}, {"pollIntervalMs": -1},
            {"stepJson": "{madeup forge.pr.checks.wait"}, {"stepJson": '["forge.pr.checks.wait"]'},
            {"stepJson": '{"exact_calls": "forge.pr.checks.wait"}'}, {"stepJson": '{"exact_calls": ["forge.pr.checks.wait"]}'},
            {"stepJson": call([])}, {"stepJson": call({"deadline_minutes": True})}, {"stepJson": call({"deadline_minutes": "5"})},
            {"stepJson": call({"deadline_minutes": 1.5})},
            # A deadline before any date the cell can have.
            {"sentAtMs": T0, "stepJson": call({"deadline_minutes": -2 ** 31})})]
        for what in broken:
            with self.subTest(str(what)[:90]):
                self.assertEqual(self.x(self.idle(what)), UNREAD)
        for props in (dict(what=directive(**ok), StepWait="b|soon"), dict(AnsweredAt="soon"), dict(RequiresEngine="thirty")):
            self.assertEqual(self.x(self.idle(**props)), UNREAD)

    def test_a_state_that_is_not_known(self):
        def said(row, state):
            i = self.idle(AWAITS)
            data = json.loads(i["data"])
            data["status"] = state
            if state is None:
                del data["status"]
            return i | {"status": row, "data": json.dumps(data)}
        for row, state in (("running", "Running"), ("Finished", "Running"), ("Suspended", "Suspended"), ("Running", None), ("Running", 1), ("Running", 7)):
            with self.subTest(f"{row} {state}"):
                self.assertEqual(self.x(said(row, state)), UNREAD)
        self.assertEqual(self.x(said("Running", 0)), NONE)
        self.assertEqual(self.x(said("Finished", "Finished")), OLD)
        self.assertEqual(self.x(self.idle() | {"data": "{madeup"}), UNREAD)
        self.assertEqual(self.x(self.idle(), instance("x-child", -40, -30, parent="x") | {"data": "{madeup"}), UNREAD)

    def test_a_date_that_cannot_be(self):
        for i in (instance("x", -40, 3), instance("x", 3, 3), instance("x", -30, -40), self.idle(AnsweredAt=str(T0 + 3 * H)), self.idle() | {"created": 0}):
            self.assertEqual(self.x(i), UNREAD)
        self.assertEqual(self.x(self.idle(), claimed=24 + 20), UNREAD)

    def test_a_circle_of_parents(self):
        self.assertEqual(self.x(instance("x", -40, -30, parent="x")), UNREAD)
        self.assertEqual(self.x(instance("x", -40, -30, parent="y"), instance("y", -40, -30, parent="x"), instance("z", -40, -30, parent="y")), UNREAD)
        self.assertEqual(self.x(self.idle(parent="long-ago"), thing="madeup-desktop-long-ago"), OLD)

    # What is left of a run.

    def gone_with(self, change, seat="kept", updated=-30, pool="desktop"):
        def f(s):
            add(s, "from", instance("x", -40, updated, seat=seat, pool=pool), pool=pool)
            claims(s, "to", claim("x", 23.4, pool), pool=pool)
            change(s)
        return self.group(f, kind=f"runs, {pool}", thing=f"madeup-{pool}-x")

    def test_leftovers_in_the_other_tables(self):
        for what, k in {"old enough": {}, "in the log": dict(seat="erased", updated=-1), "in the log, saas": dict(seat="erased", updated=-1, pool="saas")}.items():
            pool = k.get("pool", "desktop")
            for table in ("Elsa.Bookmarks", "Elsa.ActivityExecutionRecords", "Elsa.WorkflowExecutionLogRecords"):
                for sides in (("from", "to"), ("to",)):
                    with self.subTest(f"{what} {table} {sides}"):
                        def change(s):
                            for side in sides:
                                s[side]["cells"][pool][1][table]["madeup-left"] = (f"madeup-{pool}-x",)
                        self.assertEqual(self.gone_with(change, **k), LEFT)
        self.assertEqual(self.gone_with(lambda s: None), OLD)
        # Without such a table in the second backup nobody can say.
        self.assertEqual(self.gone_with(lambda s: s["to"]["cells"]["desktop"][1].pop("Elsa.ActivityExecutionRecords")), UNREAD)

    def test_leftovers_of_instances(self):
        child = instance("x-child", -40, -30, parent="x")
        self.assertEqual(self.gone_with(lambda s: (add(s, "from", child), add(s, "to", child))), LEFT)
        self.assertEqual(self.gone_with(lambda s: add(s, "to", instance("new", 5, 6, parent="x"))), LEFT)
        self.assertEqual(self.gone_with(lambda s: (add(s, "from", child), add(s, "to", instance("deeper", 5, 6, parent="new"), instance("new", 5, 6, parent="x-child")))), LEFT)
        # Its parent was gone before the first backup; now it has another child.
        orphan = lambda s: (add(s, "from", instance("y", -40, -30, parent="long-ago")), add(s, "to", instance("z", 5, 6, parent="long-ago")))
        self.assertEqual(self.group(orphan, thing="madeup-desktop-long-ago"), LEFT)

    def test_a_new_part_whose_parent_nobody_knows(self):
        self.assertEqual(self.gone_with(lambda s: add(s, "to", instance("new", 5, 6, parent="unknown"))), OLD)
        self.assertIn("| new instances whose parent is in neither backup, desktop | 1 |", self.report)

    # The log.

    def test_when_an_erase_counts(self):
        for at, group in ((T0 - 40 * MIN, NONE), (T0 - 33 * MIN, NEAR), (T0 - 10 * MIN, NEAR), (T0 + 3 * MIN, NEAR), (T0 + 6 * MIN, LOGGED), (T1 - 36 * MIN, LOGGED),
                          (T1 - 33 * MIN, NEAR), (T1 - 20 * MIN, NEAR), (T1 + 8 * MIN, NONE)):
            with self.subTest((at - T0) / MIN):
                def change(s):
                    s["dumps"] = 30 * MIN
                    add(s, "from", instance("x", -40, -1, seat="late"))
                    claims(s, "to", claim("x", 23))
                    s["log"].append(entry(at, "late"))
                self.assertEqual(self.group(change), group)

    def test_every_instance_must_be_the_seats(self):
        root = instance("x", -3, -1, seat="erased")
        self.assertEqual(self.x(root, instance("x-child", -3, -1, seat="erased", parent="x"), claimed=23.4), LOGGED)
        for other in (dict(seat="kept"), dict(seat="erased", TenantId="madeup-t-other"), dict(seat="erased", SeatId="madeup-s-other"), dict(seat="erased", pool="saas")):
            child = instance("x-child", -3, -1, **other) | {"id": "madeup-desktop-x-child", "parent": "madeup-desktop-x"}
            self.assertEqual(self.x(root, child, claimed=23.4), NONE)
        # Of one the log says it surely, of the other nearly.
        def change(s):
            add(s, "from", root, instance("x-child", -3, -1, seat="late", parent="x"))
            s["log"].append(entry(T1 - 3 * MIN, "late"))
        self.assertEqual(self.group(change), NEAR)

    # The claims.

    def test_an_unchanged_claim(self):
        def change(before, after, seat="kept", updated=-30, child=False):
            def f(s):
                add(s, "from", instance("x", -40, updated, seat=seat))
                name = "x"
                if child:
                    add(s, "from", instance("x-child", -40, updated, seat=seat, parent="x"))
                    claims(s, "to", claim("x", 23.4))
                    name = "x-child"
                if before:
                    claims(s, "from", claim(name, *before))
                if after:
                    claims(s, "to", claim(name, *after))
            return f
        same, none, touched = "claim unchanged", "no claim", "claim touched after the first backup"
        for what, before, after, group, note in (
                ("the same", (-30, "desktop", 3), (-30, "desktop", 3), AGAINST, same),
                ("only a new time", (-30, "desktop", 3), (20, "desktop", 3), AGAINST, same),
                ("only a new number", (-30, "desktop", 3), (-30, "desktop", 4), AGAINST, same),
                ("an older number", (-30, "desktop", 3), (20, "desktop", 2), AGAINST, same),
                ("not there, then an old one", None, (-30, "desktop", 3), AGAINST, same),
                ("none any more", (-30, "desktop", 3), None, "clean", none), ("none at all", None, None, "clean", none),
                ("taken", (-30, "desktop", 3), (20, "desktop", 4), "clean", touched), ("a new one", None, (20, "desktop", 1), "clean", touched)):
            for reason, k in ((OLD, {}), (LOGGED, dict(seat="erased", updated=-1))):
                for child in (False, True):
                    with self.subTest(f"{what}, {reason}, {child}"):
                        self.assertEqual(self.group(change(before, after, child=child, **k)), reason if group == "clean" else group)
                        self.assertEqual(self.notes(), [note])
                        # A clean group, and no claim: worth a look.
                        self.assertEqual(note != touched, any(line[0] == "runs, desktop" for line in Report.look(self)))
            # The claim alone puts a run in no group.
            self.assertEqual(self.group(change(before, after, updated=-1)), NONE)
            self.assertEqual(self.notes(), [note])

    def test_no_claim_after_seven_days(self):
        """By then the engine has removed it."""
        global T0, T1
        old, T0 = (T0, T1), T0 - 10 * 24 * H
        T1 = T0 + 8 * 24 * H
        try:
            def change(s):
                add(s, "from", self.idle())
            self.assertEqual(self.group(change), OLD)
            self.assertEqual(self.notes(), ["no claim"])
            self.assertEqual([line for line in Report.look(self) if line[0] == "runs, desktop"], [])
        finally:
            T0, T1 = old

    def test_no_table_of_claims(self):
        def change(s):
            del s["to"]["cells"]["desktop"][1][cb.CLAIMS]
        self.assertEqual(self.group(change, thing="madeup-desktop-idle"), OLD)
        self.assertEqual(self.notes(thing="madeup-desktop-idle"), ["claims not read"])
        self.assertEqual(len([line for line in Report.look(self) if line[0] == "runs, desktop"]), 3)

    # Rows.

    def test_a_claim_that_went(self):
        row = lambda name: dict(kind=f"{cb.CLAIMS}, desktop", thing=json.dumps([f"madeup-desktop-{name}"]))
        for what, i, at, group in (("fresh", "before", -1, NONE), ("seven days old at the dump", "before", 24 - 168, NEAR),
                                   ("seven days old just before it", "before", 24 - 168 - 3 / 60, NEAR),
                                   ("old", "before", 24 - 169, OLD), ("of an instance that is there", "kept", -160, NONE),
                                   # Its delete set a time that nobody knows, whatever this one says.
                                   ("of an instance that went since", "old", -160, NONE)):
            with self.subTest(what):
                def change(s):
                    claims(s, "from", claim(i, at))
                    s["to"]["cells"]["desktop"][1][cb.CLAIMS].pop(f"madeup-desktop-{i}", None)
                self.assertEqual(self.group(change, **row(i)), group)
        there = lambda s: (claims(s, "from", claim("new", -160)), add(s, "to", instance("new", 5, 6)))
        self.assertEqual(self.group(there, **row("new")), NONE)

    def test_a_row_goes_with_its_run(self):
        row = dict(kind="Elsa.Bookmarks, desktop", thing='["madeup-row"]')
        for name, group in (("idle", OLD), ("erased", LOGGED), ("idle-child", OLD), ("kept", NONE), ("unknown", NONE)):
            with self.subTest(name):
                self.assertEqual(self.group(lambda s: s["from"]["cells"]["desktop"][1]["Elsa.Bookmarks"].update(
                    {"madeup-row": (f"madeup-desktop-{name}",)}), **row), group)
        self.assertEqual(self.notes(**row), ["belongs to no run"])


class Keys(Base):
    def k(self, change, kind, thing):
        return self.group(change, kind=f"keys {kind}", thing=thing)

    def test_the_expiry(self):
        name, binds = f"{P}hwm:{scope('waiting')}", key("inst:{3}:repo:8")
        for minutes, group in ((-6, EXPIRED), (-2, NEAR), (2, NEAR), (6, NONE)):
            with self.subTest(minutes):
                self.assertEqual(self.k(lambda s: s["from"]["keys"].update({name: ("string", 24 + minutes / 60, "1")}), "hwm", name), group)
                self.assertEqual(self.k(lambda s: s["from"]["keys"].update({binds: ("zset", None, T1 + minutes * MIN)}), "gh-inst-repo", binds), group)

    def test_the_log_near_the_save_of_redis(self):
        name = f"{P}pin:{{saas}}:madeup-t-late"
        for minutes, group in ((-6, LOGGED), (-3, NEAR), (3, NEAR), (6, NONE)):
            with self.subTest(minutes):
                self.assertEqual(self.k(lambda s: (s["from"]["keys"].update({name: ("string", None, "x")}),
                                                   s["log"].append(entry(T1 + minutes * MIN, "late"))), "pin", name), group)

    def test_the_github_keys_of_a_seat(self):
        for part, (of, content) in {"q": ("list", "x"), "seq": ("string", "1"), "gap": ("string", "1"), "links": ("set", ["9"]),
                                    "binds": ("zset", T1 + 9 * H), "pushed:ab": ("string", "1")}.items():
            for seat, group in (("erased", LOGGED), ("off", LOGGED), ("plain", NONE)):
                with self.subTest(f"{part} {seat}"):
                    name = key(f"seat:{{madeup-t-{seat}/madeup-s-{seat}}}:{part}")
                    # Neither an erase nor a disconnect deletes the mark of a push.
                    self.assertEqual(self.k(lambda s: (s["from"]["keys"].update({name: (of, None, content)}),
                                                       s["log"].append(entry(T0 + 5 * H, "off", kind="github-disconnect"))),
                                            cb.kind_of(name)[0], name), NONE if part == "pushed:ab" else group)

    def test_a_position(self):
        """Whatever the record of the run's end says, it is only a count."""
        for kind in ("pos", "head"):
            name, end = f"{P}{kind}:{scope('idle')}", f"{P}term:{scope('idle')}"
            for sides, note in (((), "no end record"), (("to",), "end record only in the second backup"), (("from", "to"), "end record in both backups")):
                def change(s):
                    s["from"]["keys"][name] = ("string", None, "x")
                    for side in sides:
                        s[side]["keys"][end] = ("string", None, "x")
                self.assertEqual(self.k(change, kind, name), NONE)
                self.assertEqual(self.notes(f"keys {kind}", name), [note])

    def test_a_key_under_another_prefix(self):
        name = "tamma:brain:v2:dev:{madeup-t-x/madeup-s-x}:active"
        self.assertEqual(self.k(lambda s: s["from"]["keys"].update({name: ("hash", None, ["madeup-d-1"])}), "other-prefix", name), UNREAD)
        self.assertIn("| keys other-prefix none | 1 | not there | -1 |", self.report)

    def test_a_deployment_with_another_prefix(self):
        """The prefix is one setting. A device that is missing from a key that is there is found with it."""
        def spoil(d):
            for f in d.rglob("*"):
                if f.is_file():
                    f.write_text(f.read_text().replace(P, "tamma:brain:v2:"))
        write(self.top / "v2", scenario())
        spoil(self.top / "v2")
        for prefix, line in (("tamma:brain:v2", "| devices | 6 | 2 | 4 |"), ("a b", None)):
            r = subprocess.run([sys.executable, "-I", str(CODE), str(self.top / "v2"), str(self.top / "v2.md")], capture_output=True, text=True,
                               env=os.environ | {"COUNT_PREFIX": prefix})
            self.assertEqual(r.returncode, 0 if line else 1)
            if line:
                self.assertIn(line, (self.top / "v2.md").read_text())

    # Seats and devices.

    def erased(self, minutes, revoked, active=(), was=("madeup-d-3", "madeup-d-7"), expiry=25):
        """The log says "erased" that long before the second save."""
        def change(s):
            keys = s["to"]["keys"]
            s["log"][0] = entry(T1 - minutes * MIN, "erased")
            s["from"]["keys"][dev("erased", "active")] = ("hash", None, list(was))
            keys.pop(dev("erased", "revoked"))
            if revoked:
                keys[dev("erased", "revoked")] = ("set", expiry, revoked)
            if active:
                keys[dev("erased", "active")] = ("hash", None, list(active))
        return change

    def test_an_erased_seat_and_its_marks(self):
        two = ["madeup-d-3", "madeup-d-7"]
        for what, args, first, second in (
                ("both revoked", (10, ["!erased", *two]), LOGGED, LOGGED), ("one is not", (10, ["!erased", "madeup-d-7"]), AGAINST, LOGGED),
                ("the other is not", (10, ["!erased", "madeup-d-3"]), LOGGED, AGAINST),
                ("no mark", (10, two), AGAINST, AGAINST), ("no set", (10, None), AGAINST, AGAINST),
                ("a set that ended before the save", (30, ["!erased", *two], (), two, 24 - 12 / 60), AGAINST, AGAINST),
                ("a set without an end", (30, ["!erased", *two], (), two, None), AGAINST, AGAINST),
                ("the 65 minutes are nearly over", (63, None), NEAR, NEAR), ("just over", (67, None), NEAR, NEAR), ("over", (75, None), LOGGED, LOGGED)):
            with self.subTest(what):
                for device, group in ((3, first), (7, second)):
                    self.assertEqual(self.group(self.erased(*args), kind="devices", thing=f"madeup-t-erased/madeup-s-erased/madeup-d-{device}"), group)
                self.assertEqual(self.kinds["seats"][dev("erased", "active")][0], AGAINST if AGAINST in (first, second) else first)

    def test_an_erased_seat_that_has_a_device(self):
        """Counted beside the groups. The device that went counts once."""
        for active, went in ((["madeup-d-3"], 0), (["madeup-d-9"], 1)):
            self.run_it((lambda s: (self.erased(30, ["!erased", "madeup-d-3"], active, ["madeup-d-3"])(s), s)[1])(scenario(clean=True)))
            self.assertIn("| erased seats that still have a device | 1 |", self.report)
            self.assertEqual([g for g, _, _ in self.kinds["devices"].values()], [AGAINST] * went)
            self.assertEqual(self.kinds["seats"], {})
            self.assertRegex(self.report, rf"\| devices \| 3 \| 3 \| {went} \| 0 \| 0 \| {went} \|" if not went else rf"\| devices \| 3 \| 3 \| 1 \| 0 \| 0 \| 1 \|")
        # After the 65 minutes a seat may have a device again.
        self.run_it((lambda s: (self.erased(75, None, ["madeup-d-9"], ["madeup-d-3"])(s), s)[1])(scenario(clean=True)))
        self.assertIn("| erased seats that still have a device | 0 |", self.report)

    def test_a_set_of_revoked_devices_that_went(self):
        name = dev("erased", "revoked")
        for minutes, expiry, group in ((10, None, AGAINST), (10, 5, AGAINST), (63, None, NEAR), (75, None, LOGGED), (75, 5, LOGGED)):
            with self.subTest(f"{minutes} {expiry}"):
                self.assertEqual(self.k(lambda s: (self.erased(minutes, None)(s), s["from"]["keys"].update({name: ("set", expiry, ["madeup-d-9"])})),
                                        "dev-revoked", name), group)

    # An export that is not whole.

    def test_an_export_that_is_not_whole(self):
        def edit(name, f):
            def spoil(d):
                path = d / "from/redis.keys"
                lines = path.read_text().splitlines()
                n = next(n for n, line in enumerate(lines) if name in line)
                k = json.loads(lines[n])
                f(k)
                lines[n] = json.dumps(k)
                path.write_text("\n".join(lines) + "\n")
            return spoil
        active, binds = "erased}:active", ":binds"
        for what, spoil in {
            "no fields": edit(active, lambda k: k.pop("fields")),
            "empty fields": edit(active, lambda k: k.update(fields={})),
            "fields that are no texts": edit(active, lambda k: k.update(fields=[5])),
            "a field less": edit("kept}:active", lambda k: k["fields"].pop()),
            "no type": edit(active, lambda k: k.pop("t")),
            "another type": edit("pin:", lambda k: k.update(t="hash", fields=["x"])),
            "no members": edit("erased}:links", lambda k: k.pop("members")),
            "no score": edit(binds, lambda k: k.pop("score")),
            "a score that is no number": edit(binds, lambda k: k.update(score="nan")),
            "an expiry that is no number": edit("0a0a", lambda k: k.update(e=True)),
            "a key that went while it was read": edit("0a0a", lambda k: k.update(e=-2)),
            "another number of devices": lambda d: (d / "from/counts").write_text((d / "from/counts").read_text().replace("devices 3", "devices 2")),
            "fewer keys than in the file": lambda d: (d / "from/redis.total").write_text(f"{int((d / 'from/redis.total').read_text()) + 1}\n"),
            "a key twice": lambda d: (lambda f: f.write_text(f.read_text().split("\n")[0] + "\n" + f.read_text()))(d / "from/redis.keys"),
            "no number of keys": lambda d: (d / "from/redis.total").rename(d / "x"),
        }.items():
            with self.subTest(what):
                self.run_it(scenario(clean=True), spoil)
                self.assertIn("nothing of it is counted below: Redis.\n", self.report)
                self.assertNotIn("devices", self.kinds)


class Edge(unittest.TestCase):
    """The steps of the workflow as the runner starts them, each stopped while it is at work.
    Every program they call writes a madeup word to both outputs and then hangs."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        self.work = self.dir / "compare/work"
        for side in ("from", "to"):
            (self.work / side / "enc").mkdir(parents=True)
            (self.work / side / "manifest.json").write_text("{}")
            (self.work / side / "enc/redis.rdb.gz.age").write_text("x")
        self.program("timeout", None)
        for name in ("wrangler", "age", "docker", "ssh"):
            self.program(name, f"echo madeup-out 12345; echo madeup-err 12345 >&2; echo $$ >> {self.dir}/pids; : > {self.dir}/started; exec sleep 60")
        self.env = os.environ | {
            "PATH": f"{self.bin}:{os.environ['PATH']}", "RUNNER_TEMP": str(self.dir), "COMPARE_DIR": str(self.dir / "compare"),
            "FROM_DATE": "2026-01-01", "TO_DATE": "2026-01-02", "REPORT_KEY": "age1" + "q" * 58, "BUCKET": "b", "WRANGLER": "wrangler",
            "BACKUP_AGE_PRIVATE_KEY": "x", "HETZNER_HOST": "madeup-host", "HETZNER_SSH_PRIVATE_KEY": "x", "HETZNER_SSH_HOST_KEY": "x"}

    def program(self, name, script):
        if script is None:
            if shutil.which(name):
                return
            # A Mac has no timeout: as much of it as is used here.
            script = f"exec {sys.executable} -B {Path(__file__).resolve()} timeout \"$@\""
        path = self.bin / name
        path.write_text(f"#!/bin/sh\n{script}\n")
        path.chmod(0o755)

    @staticmethod
    def steps():
        """name -> its command, as it is in the workflow."""
        text = (ROOT / ".github/workflows/compare-backups.yml").read_text()
        return {m[2]: m[1].replace('"$RUNNER_TEMP/compare"', '"$COMPARE_DIR"')
                for m in re.finditer(r"^ +(?:run: )?(\S.*compare-backups\.sh (\w+))$", text, re.M)}

    def stop(self, step, how, command=None, started=None):
        """The public output of a step that is stopped at work."""
        (self.dir / "started").unlink(missing_ok=True)
        script = self.dir / "step.sh"
        script.write_text(command or self.steps()[step])
        p = subprocess.Popen(["bash", "-e", str(script)], cwd=ROOT, env=self.env, start_new_session=True,
                             stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                             # Started in the background, these tests would hand on "ignore INT".
                             preexec_fn=lambda: signal.signal(signal.SIGINT, signal.SIG_DFL))
        try:
            wait = time.monotonic() + 20
            while not (started() if started else (self.dir / "started").exists()):
                self.assertLess(time.monotonic(), wait, "it did not start")
                time.sleep(0.05)
            if how in ("INT", "TERM"):  # the runner signals the step's process
                p.send_signal(getattr(signal, "SIG" + how))
            elif how:  # a terminal, or the end of the job, signals all of them
                os.killpg(p.pid, getattr(signal, "SIG" + how.split()[0]))
            out, _ = p.communicate(timeout=20)
        finally:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        self.assertNotEqual(p.returncode, 0)
        return out

    def quiet(self, out, last):
        allowed = set(re.findall(r'^  "(.+)"$', (ROOT / "deploy/hetzner/quietly.sh").read_text(), re.M))
        lines = out.splitlines()
        self.assertEqual(lines[-1:], [last], out)
        self.assertLessEqual(set(lines[:-1]), allowed, out)
        self.assertNotRegex(out, "madeup|12345|Traceback|line [0-9]|Killed|Terminated")
        self.assertEqual([f.name for f in self.dir.glob("step.*")], ["step.sh"], "a log is left")
        end = time.monotonic() + 2
        while left := [pid for pid in self.pids() if self.runs(pid)]:
            self.assertLess(time.monotonic(), end, f"{len(left)} still at work")
            time.sleep(0.05)

    def pids(self):
        path = self.dir / "pids"
        return [int(line) for line in path.read_text().split()] if path.exists() else []

    @staticmethod
    def runs(pid):
        try:
            os.kill(pid, 0)
            return True
        except ProcessLookupError:
            return False

    def test_6_a_signal(self):
        for step in ("download", "read", "live", "clean"):
            for how in ("INT", "TERM", "INT to all", "TERM to all"):
                with self.subTest(f"{step} {how}"):
                    self.quiet(self.stop(step, how), "::error::The step was stopped.")

    def test_6_it_ends_after_the_command(self):
        """What a stopped command still does is over when the step ends."""
        script = self.dir / "slow"
        script.write_text(f"trap 'sleep 1; : > {self.dir}/late; exit' TERM; : > {self.dir}/started; while :; do sleep 0.1; done")
        for how in ("INT", "TERM"):
            with self.subTest(how):
                self.quiet(self.stop(None, how, f"exec deploy/hetzner/quietly.sh 1 bash {script}"), "::error::The step was stopped.")
                (self.dir / "late").unlink()

    def test_6_a_signal_while_the_report_is_made(self):
        """The real program, waiting for a file: its traceback shows paths and lines."""
        pipe = self.work / "from/counts"
        os.mkfifo(pipe)

        def reads():
            try:
                self.addCleanup(os.close, os.open(pipe, os.O_WRONLY | os.O_NONBLOCK))
                return True
            except OSError:
                return False
        for how in ("INT to all", "TERM to all", "INT"):
            with self.subTest(how):
                out = self.stop("report", how, started=reads)
                pipe.unlink()  # a new one: this still has a writer
                os.mkfifo(pipe)
                self.quiet(out, "::error::The step was stopped.")

    def test_6_the_time_limit(self):
        for step in ("download", "read", "live", "clean"):
            with self.subTest(step):
                command, n = re.subn(r"quietly\.sh [0-9]+ ", "quietly.sh 0.03 ", self.steps()[step])
                self.assertEqual(n, 1, "no time limit")
                self.quiet(self.stop(step, None, command, lambda: True), "::error::The step took too long.")

    def test_6_a_step_that_fails_or_not(self):
        quietly = "deploy/hetzner/quietly.sh 1 "
        run = lambda c: subprocess.run(["bash", "-ec", "exec " + quietly + c], cwd=ROOT, env=self.env, capture_output=True, text=True)
        r = run("sh -c 'echo madeup; echo madeup >&2; echo Download finished.; exit 7'")
        self.assertEqual((r.returncode, r.stdout, r.stderr), (1, "Download finished.\n::error::The step failed.\n", ""))
        r = run("sh -c 'echo madeup; echo madeup Download finished.; echo Download finished. madeup >&2'")
        self.assertEqual((r.returncode, r.stdout, r.stderr), (0, "", ""))
        r = run("sh -c 'kill -SEGV $$'")
        self.assertEqual((r.returncode, r.stdout, r.stderr), (1, "::error::The step failed.\n", ""))

    def test_6_the_live_count_gets_the_prefix(self):
        self.program("ssh", f'for a; do :; done; echo "$a" > {self.dir}/asked')
        for prefix, code in (("tamma:brain:v2", 0), ("x$(id)", 1)):
            r = subprocess.run(["bash", str(ROOT / "deploy/hetzner/compare-backups.sh"), "live"], env=self.env | {"COUNT_PREFIX": prefix}, capture_output=True, text=True)
            self.assertEqual(r.returncode, code, r.stderr)
        self.assertRegex((self.dir / "asked").read_text(), "^COUNT_PREFIX=tamma:brain:v2 timeout ")

    def test_6_every_step_goes_through_it(self):
        self.assertEqual(set(self.steps()), {"check", "download", "read", "live", "report", "clean"})
        for step, command in self.steps().items():
            self.assertRegex(command, r"^(COMPARE_DIR=\S+ )?exec deploy/hetzner/quietly\.sh [0-9]+ deploy/hetzner/compare-backups\.sh \w+$", step)

    def test_6_it_knows_every_sentence(self):
        known = (ROOT / "deploy/hetzner/quietly.sh").read_text()
        found = 0
        for name in ("compare-backups.sh", "get-backup.sh", "compare-backups.py"):
            text = (ROOT / "deploy/hetzner" / name).read_text()
            for sentence in re.findall(r'(?:echo|print\()\s*"([^"]+)"(?!>&2| >&2| >>)', text) + ["::warning::" + m for m in re.findall(r'missing "([^"]+)"', text)]:
                if sentence in ("::warning::$1", "end"):
                    continue
                self.assertIn(f'\n  "{sentence}"\n', known, name)
                self.assertNotIn("$", sentence)
                found += 1
        self.assertGreaterEqual(found, 28)


def timeout(args):
    """timeout -k <seconds> <time> <command...> for a Mac: its own group, TERM, then KILL."""
    group = args[0] != "--foreground"
    args = args if group else args[1:]
    unit = {"m": 60}.get(args[2][-1], 1)
    if group:
        os.setpgid(0, 0)  # as the real one: a signal to the group it came from passes it by
    p = subprocess.Popen(args[3:])
    kill = (lambda sig: os.killpg(0, sig)) if group else p.send_signal
    stopped = []
    for s in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(s, lambda *_: stopped.append(1))
    end = time.monotonic() + float(args[2].rstrip("ms")) * unit
    while p.poll() is None and not stopped and time.monotonic() < end:
        time.sleep(0.02)
    if p.poll() is not None:
        return p.returncode
    code = 143 if stopped else 124
    kill(signal.SIGTERM)
    try:
        p.wait(float(args[1]))
    except subprocess.TimeoutExpired:
        kill(signal.SIGKILL)
    return code


if __name__ == "__main__":
    args = sys.argv[1:]
    if args and args[0] == "timeout":
        sys.exit(timeout(args[1:]) % 256)
    if not args or args[0][0].isupper() or args[0] == "-f":
        unittest.main()
    data = scenario(args[-1] == "clean")
    if args[0] == "sql":
        instances, rows = data[args[1]]["cells"][args[2]]
        print(sql(rows, instances))
    elif args[0] == "redis":
        print("\n".join(redis_commands(data[args[1]]["keys"])))
    elif args[0] == "log":
        print(json.dumps(data["log"]))
    elif args[0] == "counts":
        stand_in(args[1])
    elif args[0] == "ids":
        print("\n".join(sorted(ids())))
    elif args[0] == "times":
        print(T0 // 1000, T1 // 1000)
    else:
        sys.exit(2)
