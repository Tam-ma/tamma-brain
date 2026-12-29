#!/usr/bin/env python3
"""Tests of deploy/hetzner/compare-backups.py, and the made-up stores for the test
with Docker (test-compare-backups.sh).

    test-compare-backups.py [Class.test]             the unit tests
    test-compare-backups.py sql <from|to> <cell> <all|explained>
    test-compare-backups.py redis <from|to> <all|explained>      commands for redis-cli
    test-compare-backups.py log <all|explained>                  the deletion log
    test-compare-backups.py counts <file>    keys for the stand-in for Redis, to the
                                             file, and the lines count-stores.sh must print
    test-compare-backups.py ids                                  every made-up id
    test-compare-backups.py times                                both times, in seconds

"explained" leaves out what no rule and no log explains. Every made-up id has the
word "madeup" in it, or is one of the run ids below.
"""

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
    ("idle", "old", "erased", "waiting", "unexplained", "kept", "child", "ended"), 1)}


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


def claim(name, at, pool="desktop"):
    return {f"madeup-{pool}-{name}": (f"madeup-{pool}-{name}", int(T0 + at * H))}


def dev(seat, what):
    return f"{P}dev:{{madeup-t-{seat}/madeup-s-{seat}}}:{what}"


def entry(at, seat, tenant=None, kind="erase"):
    return {"name": f"{kind}/{int(at):013d}/madeup-t-{tenant or seat}/madeup-s-{seat}", "expiration": 0}


def scenario(explained=False):
    """{"from": side, "to": side, "log": [...]}; a side has cells and keys."""
    kept = instance("kept", -5, -1)
    gone = [
        instance("idle", -40, -30),
        instance("idle-child", -39, -30, parent="idle"),
        instance("old", -150, -1),
        instance("erased", -3, -1, seat="erased"),
    ]
    saas_kept, saas_gone = instance("kept", -500, -400, pool="saas"), [instance("erased", -9, -8, "erased", "saas")]
    if not explained:
        gone += [instance("waiting", -120, -100, what=AWAITS), instance("unexplained", -3, -1)]
        # As idle as the Desktop's, but this cell has no such rule.
        saas_gone.append(instance("idle", -400, -300, pool="saas"))

    def rows(instances, pool, extra):
        out = {cb.INSTANCES: {}, "Elsa.Bookmarks": {}, cb.CLAIMS: {}, cb.DEFINITIONS: {}, "Elsa.KeyValuePairs": {}}
        for i in instances:
            out[cb.INSTANCES][i["id"]] = (i["id"], None)
            out["Elsa.Bookmarks"]["madeup-b-" + i["id"]] = (i["id"], None)
        out[cb.DEFINITIONS] = {f"madeup-{pool}-def-{n}": (None, None) for n in range(3)}
        for table, more in extra.items():
            out[table] |= more
        return out

    first = {"desktop": ([kept, *gone], rows([kept, *gone], "desktop", {
        cb.CLAIMS: claim("idle", -30) | claim("long-gone", -160),
        "Elsa.KeyValuePairs": {} if explained else {"madeup-pair": (None, None)}})),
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
        f"{P}pos:{scope('ended')}": ("string", None, "x"),
        f"{P}head:{scope('ended')}": ("string", None, "x"),
        dev("kept", "active"): ("hash", None, ["madeup-d-1", "madeup-d-2"]),
        dev("erased", "active"): ("hash", None, ["madeup-d-3"]),
        f"{P}pin:{{desktop}}:madeup-t-kept": ("string", None, "cell"),
        f"{P}pin:{{desktop}}:madeup-t-erased": ("string", None, "cell"),
        f"{P}cells:{{cells}}:map": ("hash", None, ["cell"]),
        f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds": ("zset", None, T0 + 3 * H),
        # A link the erased seat made, with its reverse index.
        f"{P}gh:inst:{{1}}:links": ("hash", None, ["madeup-t-erased"]),
        f"{P}gh:inst:{{1}}:seen": ("hash", None, ["madeup-t-erased"]),
        f"{P}gh:inst:{{1}}:allow:madeup-t-erased": ("set", None, ["7"]),
        f"{P}gh:seat:{{madeup-t-erased/madeup-s-erased}}:links": ("set", None, ["1"]),
        f"{P}gh:tenant:{{madeup-t-erased}}:insts": ("set", None, ["1"]),
    }
    now = {k: v for k, v in was.items() if "kept" in k or "cells" in k}
    del now[f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds"]
    now |= {f"{P}hwm:{scope('kept')}": was[f"{P}hwm:{scope('kept')}"], f"{P}pos:{scope('kept')}": ("string", None, "y"),
            f"{P}term:{scope('ended')}": ("string", None, "x"),
            dev("erased", "revoked"): ("set", 24.5, ["!erased", "madeup-d-3"])}
    if not explained:
        was |= {
            f"{P}hwm:{scope('unexplained')}": ("string", 40, "1"),
            f"{P}pos:{scope('unexplained')}": ("string", None, "x"),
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


def set_lines(keys):
    active = [c for k, (_, _, c) in keys.items() if k.endswith(":active")]
    tenants = {k.rsplit(":", 1)[1] for k in keys if cb.kind_of(k)[0] == "pin"}
    return [f"set seats {len(active)}", f"set devices {sum(map(len, active))}", f"set tenants {len(tenants)}"]


def write(folder, s):
    for side, at in (("from", T0), ("to", T1)):
        d = folder / side
        d.mkdir(parents=True)
        d.joinpath("manifest.json").write_text(json.dumps({"taken_at_ms": at - s.get("dumps", MIN), "objects": []}))
        d.joinpath("redis.time").write_text(f"{at // 1000}\n")
        counts = [f"time {at}"]
        for pool, (instances, rows) in s[side]["cells"].items():
            d.joinpath(f"{pool}.instances").write_text("".join(json.dumps(i) + "\n" for i in instances) + "end\n")
            made = [{"t": t, "k": json.dumps([k]), "i": i, "a": a} for t, rs in rows.items() for k, (i, a) in rs.items()]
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
        counts += [f"{k} {n}" for k, n in kinds.items()] + set_lines(s[side]["keys"]) + ["ok redis", "end"]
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
           'create table "Elsa".tamma_brain_run_claims (instance_id text primary key, updated_at timestamptz not null);',
           'create table "Elsa"."Empty" ("Id" text);']
    out += [f'insert into "Elsa"."WorkflowInstances" values ({lit(i["id"])}, {lit(i["parent"])}, {lit(i["status"])}, \'Suspended\','
            f' {at(i["created"])}, {at(i["updated"])}, {lit(i["data"])});' for i in instances]
    for table, values in (("Bookmarks", lambda k, i, a: f"{lit(k)}, {lit(i)}"), ("WorkflowDefinitions", lambda k, i, a: lit(k)),
                          ("KeyValuePairs", lambda k, i, a: f"{lit(k)}, 'x'"), ("tamma_brain_run_claims", lambda k, i, a: f"{lit(k)}, {at(a)}")):
        out += [f'insert into "Elsa"."{table}" values ({values(k, i, a)});' for k, (i, a) in rows_of["Elsa." + table].items()]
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
    keys[f"other:{P}term:{{{x[:32]}}}"] = {"ttl": 7, "len": 0}
    assert {cb.kind_of(k)[0] for k in keys} == set(cb.KINDS) | {"other"}
    was = scenario()["from"]["keys"]
    print("\n".join(f"keys {k} {n}" for k, n in Counter(
        f"{cb.kind_of(k)[0]} {'none' if v['ttl'] < 0 else 'expiry'}" for k, v in keys.items()).items()))
    keys["madeup; a name\twith more"] = {"ttl": -1, "len": 0}
    print("\n".join(["keys other unread 1", *set_lines(was)]))
    for cell in ("desktop", "saas"):
        print(f"table {cell} Elsa.Bookmarks 4\ntable {cell} Elsa.WorkflowInstances 2\nok {cell}")
    print("ok redis\nend")
    Path(path).write_text(json.dumps(keys))


# --- The tests --------------------------------------------------------------------

WORDS = {"covered", "not covered", "could not tell", "finished", "not finished"}


IDS = ids()


class Base(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name) / "work"

    def run_it(self, s, spoil=lambda d: None):
        write(self.dir, s)
        spoil(self.dir)
        old, sys.argv = sys.argv, ["x", str(self.dir), str(self.dir / "report.md")]
        out = io.StringIO()
        try:
            with redirect_stdout(out):
                cb.main()
        finally:
            sys.argv = old
        self.output, self.report = out.getvalue(), (self.dir / "report.md").read_text()
        for text, what in ((self.output, "output"), (self.report, "report")):
            for i in IDS:
                self.assertNotIn(i, text, f"an id in the {what}")
        # Public, so it is the same whatever was found.
        self.assertEqual(self.output, "The answers are in the report.\n")
        rows = self.report.split("| check | answer |\n|---|---|\n", 1)[1].split("\n\n", 1)[0].splitlines()
        checks = dict(row.strip("| ").split(" | ") for row in rows)
        self.assertLessEqual(set(checks.values()), WORDS)
        return checks


class Compare(Base):
    def parts(self, s=None):
        write(self.dir, s or scenario())
        first, second = cb.Backup(self.dir / "from"), cb.Backup(self.dir / "to")
        log = cb.DeletionLog(json.loads((self.dir / "deletion-log.json").read_text()), T0, T1, T1 + 24 * H)
        return [cb.Cell(first, second, p, log) for p in ("desktop", "saas")], cb.Redis(first, second, log)

    def test_every_class_of_run(self):
        (desktop, saas), _ = self.parts()
        self.assertEqual(desktop.gone, {
            "madeup-desktop-idle": "idle past the limit",
            "madeup-desktop-old": "older than the hard age",
            "madeup-desktop-erased": "in the deletion log",
            "madeup-desktop-waiting": "waits without a deadline",
            "madeup-desktop-unexplained": "none"})
        self.assertEqual(saas.gone, {"madeup-saas-erased": "in the deletion log", "madeup-saas-idle": "none"})
        self.assertEqual(desktop.gone_instances, 6)
        self.assertEqual(desktop.definitions, (3, 3, 0, 0))

    def test_rows_of_other_tables(self):
        (desktop, _), _ = self.parts()
        self.assertEqual(desktop.rows["Elsa.KeyValuePairs"], Counter({"belongs to no run": 1}))
        self.assertEqual(desktop.rows[cb.CLAIMS], Counter({"old claim record": 1}))
        self.assertEqual(desktop.rows["Elsa.Bookmarks"], Counter({
            "idle past the limit": 2, "older than the hard age": 1, "in the deletion log": 1,
            "waits without a deadline": 1, "none": 1}))

    def test_every_class_of_key(self):
        _, redis = self.parts()
        self.assertEqual(redis.kinds, {
            "dpop": Counter({"expired": 4}), "hwm": Counter({"none": 1}),
            "pos": Counter({"its run ended": 1, "no record of its end": 3}),
            "head": Counter({"its run ended": 1}),
            "dev-active": Counter({"in the deletion log": 1, "none": 1}),
            "pin": Counter({"in the deletion log": 1, "none": 1}),
            **{k: Counter({"in the deletion log": 1}) for k in (
                "gh-inst-links", "gh-inst-seen", "gh-inst-allow", "gh-seat-links", "gh-tenant-insts")},
            "gh-seat-binds": Counter({"expired": 1}), "other": Counter({"none": 1})})
        self.assertEqual(redis.sets["seats"], (3, 1, 2, Counter({"in the deletion log": 1, "none": 1})))
        self.assertEqual(redis.sets["devices"], (6, 2, 4, Counter({
            "in the deletion log": 1, "device revoked, not in the deletion log": 1, "none": 2})))
        self.assertEqual(redis.sets["tenants"], (3, 1, 2, Counter({"in the deletion log": 1, "none": 1})))

    def test_words(self):
        checks = self.run_it(scenario())
        self.assertEqual(checks.pop("live counts"), "finished")
        self.assertEqual(set(checks.values()), {"not covered"})
        self.assertIn("| waits without a deadline | 1 |", self.report)

    def test_words_when_all_is_explained(self):
        checks = self.run_it(scenario(explained=True))
        self.assertEqual(checks.pop("live counts"), "finished")
        self.assertEqual(set(checks.values()), {"covered"})

    def test_each_class_has_one_word(self):
        # Written out here: only these may ever be called covered.
        self.assertEqual(cb.COVERED, {"older than the hard age", "idle past the limit", "in the deletion log", "expired",
                                      "its run ended", "old claim record"})
        self.assertEqual(cb.UNCOVERED, {"waits without a deadline", "part of the run is still there", "none", "its claim says otherwise",
                                        "in the deletion log, but the seat's devices say otherwise", "a claim record that went too early",
                                        "device revoked, not in the deletion log", "belongs to no run"})
        for classes, word in ((cb.COVERED, "covered"), (cb.UNCOVERED, "not covered"), (cb.UNKNOWN, "could not tell")):
            for c in classes:
                self.assertEqual(cb.word(Counter({c: 1})), word, c)
                self.assertNotEqual(cb.word(Counter({c: 1, "none": 1})), "covered")
        self.assertEqual(cb.word(Counter({"a new class": 1})), "could not tell")
        self.assertEqual((cb.word(None), cb.word(Counter())), ("could not tell", "covered"))

    def test_what_cannot_be_read(self):
        """Each broken file, with a scenario in which all is covered otherwise."""
        def cut(name):
            return lambda d: (d / name).write_text((d / name).read_text()[:-10])

        def put(name, text):
            return lambda d: (d / name).write_text(text)

        db, redis = {"runs, desktop", "other rows, desktop"}, {"keys", "seats", "devices", "tenants"}
        # Without the time of its Redis, the first backup does not say from when on the log counts.
        logged = db | {"runs, saas", "other rows, saas"}
        every = db | {"runs, saas", "other rows, saas"} | redis
        cases = {
            "an export is cut": (cut("from/desktop.instances"), db),
            "rows are cut": (cut("to/desktop.rows"), db),
            "an export is gone": (lambda d: (d / "to/desktop.rows").rename(d / "x"), db),
            "the counts differ from the export": (lambda d: (d / "from/counts").write_text(
                (d / "from/counts").read_text().replace("table desktop Elsa.Bookmarks 5", "table desktop Elsa.Bookmarks 6")), db),
            "the counts have no end": (cut("from/counts"), every),
            "keys are cut": (cut("to/redis.keys"), redis),
            "the time of Redis is of another day": (put("to/redis.time", str(T1 // 1000 + 86400)), redis),
            "Redis was not read": (lambda d: (d / "from/redis.time").rename(d / "x"), redis | logged),
            "no manifest": (lambda d: (d / "from/manifest.json").rename(d / "x"), every),
            "the wrong way round": (put("from/manifest.json", json.dumps({"taken_at_ms": T1 + H})), every),
            "no log": (lambda d: (d / "deletion-log.json").rename(d / "x"), every),
            "a log that is no list": (put("deletion-log.json", "{}"), every),
            "a log with an entry of another form": (put("deletion-log.json", json.dumps(
                scenario()["log"] + [{"name": "erase/5/madeup-t/madeup-s"}])), every),
        }
        for name, (spoil, broken) in cases.items():
            with self.subTest(name):
                self.dir = self.dir.parent / name.replace(" ", "-")
                checks = self.run_it(scenario(explained=True), spoil)
                self.assertEqual({c for c, w in checks.items() if w == "could not tell"}, broken)
                self.assertNotIn("not covered", checks.values())

    def test_an_unreadable_run(self):
        s = scenario(explained=True)
        s["from"]["cells"]["desktop"][0][1]["data"] = "{madeup"
        self.assertEqual(self.run_it(s)["runs, desktop"], "could not tell")

    def test_a_table_without_a_primary_key(self):
        def spoil(d):
            f = d / "from/desktop.rows"
            f.write_text('{"t": "Elsa.Loose", "k": null, "i": null, "a": null}\n' + f.read_text())
            c = d / "from/counts"
            c.write_text(c.read_text().replace("ok desktop", "table desktop Elsa.Loose 1\nok desktop"))
        checks = self.run_it(scenario(explained=True), spoil)
        self.assertEqual((checks["runs, desktop"], checks["other rows, desktop"]), ("covered", "could not tell"))

    def test_the_log_must_reach(self):
        entries = scenario()["log"]
        for now in (T0 + 31 * 24 * H, T1 + 1000):
            with self.assertRaises(cb.Unreadable):
                cb.DeletionLog(entries, T0, T1, now)
        log = cb.DeletionLog(entries, T0, T1, T1 + H)
        self.assertEqual(log.seat(("madeup-t-erased", "madeup-s-erased")), [T0 + 23.5 * H])

    def test_live_differences_are_listed(self):
        def spoil(d):
            f = d / "live"
            f.write_text(f.read_text().replace("table saas Elsa.Bookmarks 1", "table saas Elsa.Bookmarks 8"))
        self.assertEqual(self.run_it(scenario(), spoil)["live counts"], "finished")
        self.assertIn("| table saas Elsa.Bookmarks | 1 | 8 | +7 |", self.report)

    def test_a_failure_shows_nothing(self):
        r = subprocess.run([sys.executable, "-I", str(CODE), "/madeup/x", "/madeup/y"], capture_output=True, text=True)
        self.assertEqual((r.returncode, r.stdout, r.stderr), (1, "::error::The comparison could not be made.\n", ""))

    # The rules of the cell, one by one.

    def age(self, *instances, at=T1):
        byid = {i["id"]: cb.Instance(i, "desktop") for i in instances}
        runs = cb.group(byid)
        self.assertEqual(len(runs), 1)
        [(root, run)] = runs.items()
        return cb.age_class(root, run, at)

    def test_age_rules(self):
        idle, none, old, waits = "idle past the limit", "none", "older than the hard age", "waits without a deadline"
        run = lambda what=None, updated=-30, **k: instance("idle", -40, updated, what=what, **k)
        self.assertEqual(self.age(run()), idle)
        self.assertEqual(self.age(run(updated=-22)), none)  # 46 hours to the millisecond: not yet
        self.assertEqual(self.age(instance("old", -142, 0)), none)
        self.assertEqual(self.age(instance("old", -143, 0)), old)
        # One fresh instance keeps the run.
        self.assertEqual(self.age(run(), instance("idle-child", -40, -1, parent="idle")), none)
        # When a wait ended counts like an update.
        self.assertEqual(self.age(run(AnsweredAt=str(T0 - 1 * H))), none)
        self.assertEqual(self.age(run(AWAITS)), waits)
        self.assertEqual(self.age(run(directive(kind="await_human", stageId="s", expiresAtMs=T0))), idle)
        self.assertEqual(self.age(run(AWAITS, status="Finished")), idle)
        self.assertEqual(self.age(run(directive(kind="retry_wait", stageId="s"))), waits)
        self.assertEqual(self.age(run(directive(kind="retry_wait", stageId="s", retryAtMs=T0))), none)
        self.assertEqual(self.age(run(directive(kind="execute", stageId="s", bookmarkId="b"), StepWait="b|5")), waits)
        self.assertEqual(self.age(run(directive(kind="execute", stageId="s", bookmarkId="b"), StepWait="c|5")), idle)
        step = lambda **p: json.dumps({"exact_calls": [{"action": "forge.pr.checks.wait", "params": p}]})
        self.assertEqual(self.age(run(directive(kind="execute", stageId="s", stepJson=step(), sentAtMs=T0))), waits)
        self.assertEqual(self.age(run(directive(kind="execute", stageId="s", stepJson=step(deadline_minutes=60), sentAtMs=T0))), none)
        self.assertEqual(self.age(run(directive(kind="execute", stageId="s", stepJson=step(deadline_minutes=60), sentAtMs=T0 - 30 * H))), idle)
        # A wait of a child counts only while its parent can still get to it.
        child = instance("idle-child", -40, -30, parent="idle", what=AWAITS)
        self.assertEqual(self.age(run(), child), waits)
        self.assertEqual(self.age(run(status="Finished"), child), idle)
        self.assertEqual(self.age(child), idle)  # its parent is gone
        # Another pool's run, or no brain run: the cell never sweeps it.
        self.assertEqual(self.age(instance("idle", -40, -30, pool="saas")), none)

    def test_part_of_a_run(self):
        s = scenario(explained=True)
        s["to"]["cells"]["desktop"][0].append(s["from"]["cells"]["desktop"][0][1])
        s["to"]["cells"]["desktop"][1][cb.INSTANCES]["madeup-desktop-idle"] = ("madeup-desktop-idle", None)
        (desktop, _), _ = self.parts(s)
        self.assertEqual(desktop.gone["madeup-desktop-idle"], "part of the run is still there")

    def test_further_apart_than_the_idle_limit(self):
        """The report must say that "idle" then explains every run that did not wait."""
        self.run_it(scenario())
        self.assertNotIn("further apart than the idle limit", self.report)
        global T1
        self.assertIn("less than 5 minutes from a backup", self.report)
        self.assertNotIn("record of the delete", self.report)
        old, T1 = T1, T0 + 48 * H
        try:
            self.dir = self.dir.parent / "far"
            self.run_it(scenario())
        finally:
            T1 = old
        self.assertIn("further apart than the idle limit", self.report)

    # The same lists in three places.

    def test_every_documented_key_has_a_kind(self):
        found = 0
        for name in ("keys.rs", "github.rs"):
            for row, of in re.findall(r"^//! \| `<p>:([^`]+)` \| (\w+) \|", (ROOT / "crates/tamma-brain-redis/src" / name).read_text(), re.M):
                for form, value in (("<hex proof id>", "a" * 64), ("<hex scope>", "a" * 32), ("<op>", "next"), ("<step_seq>", "1"),
                                    ("<pool>", "saas"), ("<sha256 hex>", "a" * 64), ("<id>", "1"), ("<repo>", "1"),
                                    ("<tenant>", "t"), ("<seat>", "s")):
                    row = row.replace(form, value)
                self.assertNotEqual(cb.kind_of(P + row)[0], "other", row)
                self.assertEqual(cb.TYPES[cb.kind_of(P + row)[0]], of, row)
                found += 1
        self.assertGreaterEqual(found, 24)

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

COULD, NOT, YES = "could not tell", "not covered", "covered"


def add(s, side, *instances, pool="desktop"):
    """More instances in one of the backups."""
    listed, rows = s[side]["cells"][pool]
    for i in instances:
        listed.append(i)
        rows[cb.INSTANCES][i["id"]] = (i["id"], None)


def claims(s, side, *rows, pool="desktop"):
    for r in rows:
        s[side]["cells"][pool][1][cb.CLAIMS] |= r


def key(name):
    return f"{P}gh:{name}"


class Stories(Base):
    """What must never be called covered. Each starts from a scenario in which all is, and changes one thing."""

    def check(self, change, spoil=lambda d: None, **want):
        s = scenario(explained=True)
        change(s)
        self.n = getattr(self, "n", 0) + 1
        self.dir = self.dir.parent / f"story-{self.n}"
        checks = self.run_it(s, spoil)
        for name, word in want.items():
            self.assertEqual(checks[{"runs": "runs, desktop", "rows": "other rows, desktop", "saas": "runs, saas"}.get(name, name)], word, name)

    # 1. Each store has its own time.

    def long_dumps(self, s):
        """The dumps begin half an hour before Redis is saved, and the erase was long before."""
        s["dumps"], s["log"][0] = 30 * MIN, entry(T0 + 20 * H, "erased")
        for pool in ("desktop", "saas"):
            claims(s, "to", claim("erased", 19.9, pool), pool=pool)

    def test_1_a_run_that_is_old_enough_too_late(self):
        for minutes, claimed, word in ((-20, False, COULD), (-32, False, COULD), (-34, True, COULD), (-36, True, YES), (3, False, COULD), (7, False, NOT)):
            with self.subTest(minutes):
                def change(s):
                    self.long_dumps(s)
                    add(s, "from", instance("late", -40, 24 - 46 + minutes / 60 - 0.0001))
                    if claimed:
                        claims(s, "to", claim("late", 24 + minutes / 60 + 0.01))
                self.check(change, runs=word)

    def test_1_an_erase_logged_between_two_saves(self):
        for at, word in ((T1 - 20 * MIN, COULD), (T1 - 33 * MIN, COULD), (T0 - 10 * MIN, COULD), (T0 + 3 * MIN, COULD),
                         (T0 + 6 * MIN, YES), (T1 - 36 * MIN, YES), (T0 - 40 * MIN, NOT), (T1 + 8 * MIN, NOT)):
            with self.subTest((at - T0) / MIN):
                def change(s):
                    self.long_dumps(s)
                    add(s, "from", instance("late", -40, -1, seat="late"))
                    claims(s, "to", claim("late", (at - T0) / H - 0.01))
                    s["log"].append(entry(at, "late"))
                self.check(change, runs=word)

    def test_1_a_key_that_expires_at_the_second_save(self):
        for minutes, word in ((-6, YES), (-2, COULD), (2, COULD), (6, NOT)):
            with self.subTest(minutes):
                def change(s):
                    s["from"]["keys"][f"{P}hwm:{scope('waiting')}"] = ("string", 24 + minutes / 60, "1")
                self.check(change, keys=word)

    # 2. What is left of a run, and whose it is.

    def test_2_a_child_that_is_only_in_the_second_backup(self):
        def change(s):
            add(s, "from", instance("root", -40, -30))
            claims(s, "to", claim("root", 20))
            add(s, "to", instance("new-child", 5, 6, parent="root"))
        self.check(change, runs=NOT)

        def deeper(s):
            change(s)
            add(s, "from", instance("lost-child", -40, -30, parent="root"))
            claims(s, "to", claim("lost-child", 20))
            add(s, "to", instance("grandchild", 5, 6, parent="new-child-2"), instance("new-child-2", 5, 6, parent="lost-child"))
        self.check(deeper, runs=NOT)

    def test_2_a_new_child_without_a_parent(self):
        """Its parent came after the first backup and is gone too: it can be of any run that went."""
        self.check(lambda s: add(s, "to", instance("grandchild", 5, 6, parent="unknown")), runs=COULD, rows=COULD, saas=YES)
        orphan = instance("orphan", -5, -1, parent="long-ago")
        self.check(lambda s: (add(s, "from", orphan), add(s, "to", orphan, instance("orphan2", 5, 6, parent="long-ago"))), runs=YES)

    def test_2_a_new_child_of_a_parent_that_was_gone(self):
        def change(s):
            add(s, "from", instance("orphan", -40, -30, parent="long-ago"))
            claims(s, "to", claim("orphan", 20))
        self.check(change, runs=YES)
        self.check(lambda s: (change(s), add(s, "to", instance("orphan2", 5, 6, parent="long-ago"))), runs=NOT)

    def test_2_an_erase_that_left_a_part(self):
        def change(s):
            child = instance("erased-child", -3, -1, seat="erased", parent="erased")
            add(s, "from", child)
            add(s, "to", child)
        self.check(change, runs=NOT)

    def test_2_a_run_of_another_pool_or_owner(self):
        for made in (dict(seat="erased", pool="saas"), dict(seat="erased", SeatId="madeup-s-other"), dict(seat="erased", TenantId="madeup-t-other")):
            with self.subTest(str(made)):
                def change(s):
                    i = instance("other", -3, -1, **made) | {"id": "madeup-desktop-other"}
                    add(s, "from", i)
                    claims(s, "to", claim("other", 23.4))
                self.check(change, runs=NOT)

    # 3. The directive, as the cell reads it.

    def directive(self, what, word, **props):
        def change(s):
            add(s, "from", instance("asks", -40, -30, what=what, **props))
            claims(s, "to", claim("asks", 20))
        with self.subTest(str(what)[:90]):
            self.check(change, runs=word)

    def test_3_names_in_another_case(self):
        self.directive('{"Kind": "await_human", "StageId": "s", "BookmarkId": "b"}', NOT)
        self.directive('{"KIND": "retry_wait", "stageid": "s"}', NOT)
        self.directive('{"Kind": "execute", "StageId": "s", "BookmarkId": "b"}', NOT, StepWait="b|5")
        self.directive('{"Kind": "await_human", "StageId": "s", "ExpiresAtMs": "5"}', YES)

    def test_3_what_the_cell_would_read_otherwise(self):
        ok = dict(kind="execute", stageId="s", bookmarkId="b", sentAtMs=5)
        call = lambda params: json.dumps({"exact_calls": [{"action": "forge.pr.checks.wait", "params": params}]})
        self.directive(directive(**ok), YES)
        self.directive(directive(**ok, stepJson=call({"deadline_minutes": 5})), YES)
        for broken in (
            "{madeup", "[]", "5", '"x"', '{"kind": "execute"}', '{"stageId": "s"}', '{"kind": null, "stageId": "s"}',
            '{"kind": "execute", "Kind": "await_human", "stageId": "s"}', '{"kind": "a new kind", "stageId": "s"}',
            directive(**ok | {"sentAtMs": True}), directive(**ok | {"sentAtMs": 1.5}), directive(**ok | {"sentAtMs": "x"}),
            directive(kind="retry_wait", stageId="s", retryAtMs=[5]), directive(kind="retry_wait", stageId="s", retryAtMs=2 ** 63),
            directive(**ok | {"bookmarkId": 5}), directive(**ok, stepJson=5),
            '{"kind": "execute", "stageId": "s", "sentAtMs": NaN}',
            directive(**ok, stepJson="{madeup forge.pr.checks.wait"),
            directive(**ok, stepJson='["forge.pr.checks.wait"]'),
            directive(**ok, stepJson='{"exact_calls": "forge.pr.checks.wait"}'),
            directive(**ok, stepJson='{"exact_calls": ["forge.pr.checks.wait"]}'),
            directive(**ok, stepJson=call([])), directive(**ok, stepJson=call({"deadline_minutes": True})),
            directive(**ok, stepJson=call({"deadline_minutes": "5"})), directive(**ok, stepJson=call({"deadline_minutes": 1.5})),
        ):
            self.directive(broken, COULD)
        self.directive({"kind": "execute", "stageId": "s"}, COULD)
        # Too large for the cell's number type: it reads no deadline.
        for n in (2 ** 31, -2 ** 31 - 1):
            self.directive(directive(**ok, stepJson=call({"deadline_minutes": n})), NOT)
        self.directive(directive(**ok), COULD, StepWait="b|soon")
        self.directive(directive(**ok), COULD, AnsweredAt="soon")
        self.directive(directive(**ok), COULD, RequiresEngine="30")

    def test_3_a_state_that_says_something_else_than_its_row(self):
        def change(s):
            i = instance("asks", -40, -30, what=AWAITS)
            add(s, "from", i | {"status": "Finished"})
            claims(s, "to", claim("asks", 20))
        self.check(change, runs=COULD)

    # 4. A seat in the log, and its devices.

    def erased(self, s, minutes, was, revoked, active=()):
        """The log says "erased" that long before the second save."""
        s["log"][0] = entry(T1 - minutes * MIN, "erased")
        claims(s, "to", claim("erased", 24 - minutes / 60 - 0.01))
        claims(s, "to", claim("erased", 24 - minutes / 60 - 0.01, "saas"), pool="saas")
        s["from"]["keys"][dev("erased", "active")] = ("hash", None, was)
        if revoked is None:
            del s["to"]["keys"][dev("erased", "revoked")]
        else:
            s["to"]["keys"][dev("erased", "revoked")] = ("set", 25, revoked)
        if active:
            s["to"]["keys"][dev("erased", "active")] = ("hash", None, list(active))

    def test_4_a_device_without_its_tombstone(self):
        two = ["madeup-d-3", "madeup-d-7"]
        for what, minutes, revoked, word in (
            ("both revoked", 10, ["!erased", *two], YES),
            ("one is missing", 10, ["!erased", "madeup-d-7"], NOT),
            ("no mark of the erase", 10, two, NOT),
            ("no set", 10, None, NOT),
            ("the time of grace is nearly over", 63, None, COULD),
            ("the time of grace is just over", 67, None, COULD),
            ("the time of grace is over", 75, None, YES),
        ):
            with self.subTest(what):
                self.check(lambda s: self.erased(s, minutes, two, revoked), devices=word, seats=word, keys=word)

    def test_4_a_device_that_is_still_active(self):
        for minutes, word in ((10, NOT), (63, COULD), (75, YES)):
            with self.subTest(minutes):
                self.check(lambda s: self.erased(s, minutes, ["madeup-d-3"], ["!erased"] if minutes < 65 else None, ["madeup-d-3"]),
                           devices=word, seats=word, keys=word)

    def test_4_a_revoked_set_that_is_gone_too_early(self):
        for minutes, word in ((10, NOT), (63, COULD), (75, YES)):
            with self.subTest(minutes):
                def change(s):
                    self.erased(s, minutes, ["madeup-d-3"], None)
                    del s["from"]["keys"][dev("erased", "active")]
                    s["from"]["keys"][dev("erased", "revoked")] = ("set", None, ["madeup-d-9"])
                self.check(change, keys=word)

    # 5. The claim of a run that went.

    def test_5_a_claim_that_does_not_fit(self):
        def change(before, after):
            def f(s):
                add(s, "from", instance("idle2", -40, -30))
                if before is not None:
                    claims(s, "from", claim("idle2", before))
                if after is not None:
                    claims(s, "to", claim("idle2", after))
            return f
        # Old enough to go from 16 hours after the first save on.
        for what, before, after, word in (
            ("not touched", -30, -30, NOT), ("touched too early", -30, 1, NOT), ("touched just too early", -30, 15.95, COULD),
            ("touched at the first save", -30, 0, COULD), ("a claim that is gone", -30, None, NOT), ("no claim at all", None, None, COULD),
            ("touched when it could go", -30, 17, YES), ("a new one, then", None, 17, YES),
        ):
            with self.subTest(what):
                self.check(change(before, after), runs=word)

    def test_5_every_instance_has_its_claim(self):
        def change(s):
            claims(s, "from", claim("idle-child", -30))
            claims(s, "to", claim("idle-child", -30))
        self.check(change, runs=NOT)

    def test_5_no_table_of_claims(self):
        for sides in (("from", "to"), ("to",)):
            def change(s):
                for side in sides:
                    del s[side]["cells"]["desktop"][1][cb.CLAIMS]
            self.check(change, runs=COULD)

    def test_doubt_is_no_contradiction(self):
        """The rule of age says no, and the log may explain it."""
        def change(s):
            add(s, "from", instance("asks", -40, -30, seat="late", what=AWAITS))
            claims(s, "to", claim("asks", 23.8))
            s["log"].append(entry(T1 - 3 * MIN, "late"))
        self.check(change, runs=COULD)
        self.check(change, lambda d: (d / "deletion-log.json").rename(d / "x"), runs=COULD)

    def test_5_the_claim_of_an_erased_run(self):
        for at, word in ((-2, NOT), (0, COULD), (23.4, YES), (23.7, NOT)):
            with self.subTest(at):
                def change(s):
                    claims(s, "from", claim("erased", -2))
                    claims(s, "to", claim("erased", at))
                self.check(change, runs=word)

    def test_5_a_claim_row_that_went(self):
        for what, i, at, word in (("fresh", "gone-before", -1, NOT), ("seven days old at the dump", "gone-before", 24 - 168, COULD),
                                  ("old", "gone-before", 24 - 169, YES), ("of a run that is there", "kept", -160, NOT)):
            with self.subTest(what):
                self.check(lambda s: claims(s, "from", claim(i, at)), rows=word)

        def with_its_run(s):
            del s["to"]["cells"]["desktop"][1][cb.CLAIMS]["madeup-desktop-idle"]
        self.check(with_its_run, rows=NOT)
        self.check(with_its_run, runs=NOT)

    # 7. Whose link it is, and how a position ends.

    def test_7_a_link_of_another_seat(self):
        for kind in ("erase", "github-disconnect"):
            def change(s):
                s["log"].append(entry(T0 + 5 * H, "a", "shared", kind))
                s["from"]["keys"] |= {key("inst:{2}:links"): ("hash", None, ["madeup-t-shared"]),
                                      key("inst:{2}:seen"): ("hash", None, ["madeup-t-shared"]),
                                      key("inst:{2}:allow:madeup-t-shared"): ("set", None, ["7"]),
                                      key("tenant:{madeup-t-shared}:insts"): ("set", None, ["2"])}
            owner = lambda *seats: {key(f"seat:{{madeup-t-shared/madeup-s-{x}}}:links"): ("set", None, ["2"]) for x in seats}
            for what, seats, word in (("the other seat's", "b", NOT), ("its own", "a", YES), ("both say so", "ab", COULD), ("nobody's", "", COULD)):
                with self.subTest(f"{kind}, {what}"):
                    def both(s):
                        change(s)
                        s["from"]["keys"] |= {key("seat:{madeup-t-shared/madeup-s-a}:links"): ("set", None, ["9"])} | owner(*seats)
                        s["to"]["keys"] |= {k: v for k, v in owner(*seats).items() if "madeup-s-b" in k}
                    self.check(both, keys=word)

    def test_7_a_position_without_a_record_of_its_end(self):
        for kind in ("pos", "head"):
            for run in ("idle", "erased", "kept", "child"):
                with self.subTest(f"{kind} {run}"):
                    def change(s):
                        s["from"]["keys"][f"{P}{kind}:{scope(run)}"] = ("string", None, "x")
                        s["to"]["keys"].pop(f"{P}{kind}:{scope(run)}", None)
                    self.check(change, keys=COULD)

    def test_7_the_repos_of_an_installation(self):
        repos, repo = key("inst:{3}:repos"), key("inst:{3}:repo:8")
        for what, keys, word in (
            ("all bindings expired", {repo: ("zset", None, T0 + 3 * H)}, YES),
            ("a binding that had not", {repo: ("zset", None, T1 + 3 * H)}, COULD),
            ("a repo without its bindings", {}, COULD)):
            with self.subTest(what):
                self.check(lambda s: s["from"]["keys"].update(keys | {repos: ("set", None, ["8"])}), keys=word)

    # 8 and 10. An export that is not whole.

    def test_8_an_export_that_is_not_whole(self):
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

        def swap(file, a, b):
            def spoil(d):
                text = (d / file).read_text()
                assert a in text, a
                (d / file).write_text(text.replace(a, b))
            return spoil
        active, revoked, links, binds = "erased}:active", "erased}:links", "{1}:links", ":binds"
        for what, spoil in {
            "no fields": edit(active, lambda k: k.pop("fields")),
            "empty fields": edit(active, lambda k: k.update(fields={})),
            "fields that are no texts": edit(active, lambda k: k.update(fields=[5])),
            "a field less": edit("kept}:active", lambda k: k["fields"].pop()),
            "no type": edit(active, lambda k: k.pop("t")),
            "another type": edit("pin:", lambda k: k.update(t="hash", fields=["x"])),
            "no fields of a link": edit(links, lambda k: k.pop("fields")),
            "no members": edit("}:insts", lambda k: k.pop("members")),
            "no score": edit(binds, lambda k: k.pop("score")),
            "a score that is no number": edit(binds, lambda k: k.update(score="nan")),
            "an expiry that is no number": edit("0a0a", lambda k: k.update(e=True)),
            "a key that went while it was read": edit("0a0a", lambda k: k.update(e=-2)),
            "another number of seats": swap("from/counts", "set seats 2", "set seats 1"),
            "another number of devices": swap("from/counts", "set devices 3", "set devices 2"),
            "another number of tenants": swap("from/counts", "set tenants 2", "set tenants 1"),
            "no number of tenants": swap("from/counts", "set tenants 2\n", ""),
            "a number twice": swap("from/counts", "set tenants 2\n", "set tenants 2\nset tenants 2\n"),
            "fewer keys than in the file": lambda d: (d / "from/redis.total").write_text(f"{int((d / 'from/redis.total').read_text()) + 1}\n"),
            "no number of keys": lambda d: (d / "from/redis.total").rename(d / "x"),
        }.items():
            with self.subTest(what):
                self.check(lambda s: None, spoil, keys=COULD, seats=COULD, devices=COULD, tenants=COULD)

    def test_8_live_counts_that_cannot_be(self):
        for a, b in (("set seats 1", "set seats 0"), ("set devices 2", "set devices 0"), ("set tenants 1", "set tenants 9"), ("set seats 1\n", "")):
            with self.subTest(b):
                def spoil(d):
                    text = (d / "live").read_text()
                    assert a in text, a
                    (d / "live").write_text(text.replace(a, b))
                s = scenario(explained=True)
                self.dir = self.dir.parent / b.strip().replace(" ", "-") / a.strip().replace(" ", "-")
                self.assertEqual(self.run_it(s, spoil)["live counts"], "not finished")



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
    if not args or args[0][0].isupper():
        unittest.main()
    data = scenario(args[-1] == "explained")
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
