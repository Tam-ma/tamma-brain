#!/usr/bin/env python3
"""Tests of deploy/hetzner/compare-backups.py, and the made-up stores for the test
with Docker (test-compare-backups.sh).

    test-compare-backups.py                          the unit tests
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

    claim = lambda name, at: {f"madeup-desktop-{name}": (f"madeup-desktop-{name}", T0 + at * H)}
    first = {"desktop": ([kept, *gone], rows([kept, *gone], "desktop", {
        cb.CLAIMS: claim("idle", -30) | claim("long-gone", -160),
        "Elsa.KeyValuePairs": {} if explained else {"madeup-pair": (None, None)}})),
        "saas": ([saas_kept, *saas_gone], rows([saas_kept, *saas_gone], "saas", {}))}
    second = {"desktop": ([kept], rows([kept], "desktop", {cb.CLAIMS: claim("idle", 20) | claim("old", 17)})),
              "saas": ([saas_kept], rows([saas_kept], "saas", {}))}

    # name -> (type, expiry in hours after T0 or None, content)
    dev = lambda s, k: f"{P}dev:{{madeup-t-{s}/madeup-s-{s}}}:{k}"
    was = {
        f"{P}dpop:{'0a' * 32}": ("string", 2, "1"),
        f"{P}hwm:{scope('kept')}": ("string", 40, "1"),
        f"{P}pos:{scope('kept')}": ("string", None, "x"),
        f"{P}pos:{scope('idle')}": ("string", None, "x"),
        f"{P}head:{scope('ended')}": ("string", None, "x"),
        dev("kept", "active"): ("hash", None, ["madeup-d-1", "madeup-d-2"]),
        dev("erased", "active"): ("hash", None, ["madeup-d-3"]),
        f"{P}pin:{{desktop}}:madeup-t-kept": ("string", None, "cell"),
        f"{P}pin:{{desktop}}:madeup-t-erased": ("string", None, "cell"),
        f"{P}cells:{{cells}}:map": ("hash", None, ["cell"]),
        f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds": ("zset", None, T0 + 3 * H),
    }
    now = {k: v for k, v in was.items() if "kept" in k or "cells" in k}
    del now[f"{P}gh:seat:{{madeup-t-kept/madeup-s-kept}}:binds"]
    now |= {f"{P}hwm:{scope('kept')}": was[f"{P}hwm:{scope('kept')}"], f"{P}pos:{scope('kept')}": ("string", None, "y"),
            f"{P}term:{scope('ended')}": ("string", None, "x"),
            dev("erased", "revoked"): ("set", 30, ["!erased", "madeup-d-3"])}
    if not explained:
        was |= {
            f"{P}hwm:{scope('unexplained')}": ("string", 40, "1"),
            f"{P}pos:{scope('unexplained')}": ("string", None, "x"),
            f"{P}pos:{scope('child')}": ("string", None, "x"),
            dev("kept", "active"): ("hash", None, [f"madeup-d-{n}" for n in (1, 2, 4, 5)]),
            dev("unlisted", "active"): ("hash", None, ["madeup-d-6"]),
            f"{P}pin:{{saas}}:madeup-t-unlisted": ("string", None, "cell"),
            "madeup:thing": ("string", None, "x"),
        }
        now |= {dev("kept", "revoked"): ("set", None, ["madeup-d-4"])}
    log = [{"name": f"erase/{at:013d}/madeup-t-{s}/madeup-s-{s}", "expiration": 0}
           for at, s in ((T0 + 5 * H, "erased"), (T0 - 5 * H, "unlisted"), (T0 - 5 * H, "kept"))]
    return {"from": {"cells": first, "keys": was}, "to": {"cells": second, "keys": now}, "log": log}


# --- The scenario as the files compare-backups.sh writes ------------------------


def write(folder, s):
    for side, at in (("from", T0), ("to", T1)):
        d = folder / side
        d.mkdir(parents=True)
        d.joinpath("manifest.json").write_text(json.dumps({"taken_at_ms": at - 60_000, "objects": []}))
        d.joinpath("redis.time").write_text(f"{at // 1000}\n")
        counts = [f"time {at}"]
        for pool, (instances, rows) in s[side]["cells"].items():
            d.joinpath(f"{pool}.instances").write_text("".join(json.dumps(i) + "\n" for i in instances) + "end\n")
            made = [{"t": t, "k": json.dumps([k]), "i": i, "a": a} for t, rs in rows.items() for k, (i, a) in rs.items()]
            d.joinpath(f"{pool}.rows").write_text("".join(json.dumps(r) + "\n" for r in made) + "end\n")
            counts += [f"table {pool} {t} {len(rs)}" for t, rs in rows.items()] + [f"ok {pool}"]
        keys = []
        for name, (kind, expiry, content) in s[side]["keys"].items():
            key = {"k": name, "e": -1 if expiry is None else T0 + expiry * H}
            key |= {"hash": {"fields": content}, "set": {"members": content}, "zset": {"score": str(content)}}.get(kind, {})
            keys.append(key)
        d.joinpath("redis.keys").write_text("".join(json.dumps(k) + "\n" for k in keys) + "end\n")
        kinds = Counter(f"keys {cb.kind_of(k['k'])[0]} {'none' if k['e'] < 0 else 'expiry'}" for k in keys)
        counts += [f"{k} {n}" for k, n in kinds.items()] + ["ok redis", "end"]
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
            yield f"PEXPIREAT {name} {T0 + expiry * H}"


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
    keys[P + "gone:madeup"] = {"ttl": -2, "len": 0}  # expired between two questions
    keys["madeup; a name\twith more"] = {"ttl": -1, "len": 0}
    seats = {s for s, _ in cb.Redis.devices({k: {"fields": c} for k, (_, _, c) in was.items() if isinstance(c, list)})}
    devices = sum(len(c) for k, (_, _, c) in was.items() if k.endswith(":active"))
    print(f"keys other unread 1\nset seats {len(seats)}\nset devices {devices}\nset tenants {len(cb.Redis.tenants(was))}")
    for cell in ("desktop", "saas"):
        print(f"table {cell} Elsa.Bookmarks 4\ntable {cell} Elsa.WorkflowInstances 2\nok {cell}")
    print("ok redis\nend")
    Path(path).write_text(json.dumps(keys))


# --- The tests --------------------------------------------------------------------

WORDS = {"covered", "not covered", "could not tell", "finished", "not finished"}


class Compare(unittest.TestCase):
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
            for i in ids():
                self.assertNotIn(i, text, f"an id in the {what}")
        # Public, so it is the same whatever was found.
        self.assertEqual(self.output, "The answers are in the report.\n")
        rows = self.report.split("| check | answer |\n|---|---|\n", 1)[1].split("\n\n", 1)[0].splitlines()
        checks = dict(row.strip("| ").split(" | ") for row in rows)
        self.assertLessEqual(set(checks.values()), WORDS)
        return checks

    def parts(self, s=None):
        write(self.dir, s or scenario())
        first, second = cb.Backup(self.dir / "from"), cb.Backup(self.dir / "to")
        log = cb.DeletionLog(json.loads((self.dir / "deletion-log.json").read_text()), T0, T1, T1 + 24 * H)
        cells = [cb.Cell(first, second, p, T1, log) for p in ("desktop", "saas")]
        return cells, cb.Redis(first, second, T1, log, cells)

    def test_every_class_of_run(self):
        (desktop, saas), _ = self.parts()
        self.assertEqual(desktop.gone, {
            "madeup-desktop-idle": "idle past the limit",
            "madeup-desktop-old": "older than the hard age",
            "madeup-desktop-erased": "in the deletion log",
            "madeup-desktop-waiting": "waits without a deadline",
            "madeup-desktop-unexplained": "none"})
        self.assertEqual(saas.gone, {"madeup-saas-erased": "in the deletion log", "madeup-saas-idle": "none"})
        self.assertEqual((desktop.gone_instances, desktop.recorded, desktop.recorded_idle), (6, 2, 2))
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
            "dpop": Counter({"expired": 1}), "hwm": Counter({"none": 1}),
            "pos": Counter({"its run ended": 1, "none": 1, "its run is not known": 1}),
            "head": Counter({"its run ended": 1}),
            "dev-active": Counter({"in the deletion log": 1, "none": 1}),
            "pin": Counter({"in the deletion log": 1, "none": 1}),
            "gh-seat-binds": Counter({"expired": 1}), "other": Counter({"none": 1})})
        self.assertEqual(redis.sets["seats"], (3, 1, Counter({"in the deletion log": 1, "none": 1})))
        self.assertEqual(redis.sets["devices"], (6, 2, Counter({
            "in the deletion log": 1, "device revoked, not in the deletion log": 1, "none": 2})))
        self.assertEqual(redis.sets["tenants"], (3, 1, Counter({"in the deletion log": 1, "none": 1})))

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
        self.assertEqual(cb.UNCOVERED, {"waits without a deadline", "part of the run is still there",
                                        "device revoked, not in the deletion log", "belongs to no run", "none"})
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

        # Whether a run ended, and so its keys, is asked of its database.
        db, redis = {"runs, desktop", "other rows, desktop", "keys"}, {"keys", "seats", "devices", "tenants"}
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
            "Redis was not read": (lambda d: (d / "from/redis.time").rename(d / "x"), redis),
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
        self.assertEqual(log.seats, {("madeup-t-erased", "madeup-s-erased")})

    def test_live_differences_are_listed(self):
        def spoil(d):
            f = d / "live"
            f.write_text(f.read_text().replace("table saas Elsa.Bookmarks 1", "table saas Elsa.Bookmarks 8"))
        self.assertEqual(self.run_it(scenario(), spoil)["live counts"], "finished")
        self.assertIn("| table saas Elsa.Bookmarks | 1 | 8 | +7 |", self.report)

    def test_a_failure_shows_nothing(self):
        import subprocess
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
        self.assertEqual(self.age(run(directive(kind="await_human", expiresAtMs=T0))), idle)
        self.assertEqual(self.age(run(AWAITS, status="Finished")), idle)
        self.assertEqual(self.age(run(directive(kind="retry_wait"))), waits)
        self.assertEqual(self.age(run(directive(kind="retry_wait", retryAtMs=T0))), none)
        self.assertEqual(self.age(run(directive(kind="execute", bookmarkId="b"), StepWait="b|5")), waits)
        self.assertEqual(self.age(run(directive(kind="execute", bookmarkId="b"), StepWait="c|5")), idle)
        step = lambda **p: json.dumps({"exact_calls": [{"action": "forge.pr.checks.wait", "params": p}]})
        self.assertEqual(self.age(run(directive(kind="execute", stepJson=step(), sentAtMs=T0))), waits)
        self.assertEqual(self.age(run(directive(kind="execute", stepJson=step(deadline_minutes=60), sentAtMs=T0))), none)
        self.assertEqual(self.age(run(directive(kind="execute", stepJson=step(deadline_minutes=60), sentAtMs=T0 - 30 * H))), idle)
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
            for row in re.findall(r"^//! \| `<p>:([^`]+)`", (ROOT / "crates/tamma-brain-redis/src" / name).read_text(), re.M):
                for form, value in (("<hex proof id>", "a" * 64), ("<hex scope>", "a" * 32), ("<op>", "next"), ("<step_seq>", "1"),
                                    ("<pool>", "saas"), ("<sha256 hex>", "a" * 64), ("<id>", "1"), ("<repo>", "1"),
                                    ("<tenant>", "t"), ("<seat>", "s")):
                    row = row.replace(form, value)
                self.assertNotEqual(cb.kind_of(P + row)[0], "other", row)
                found += 1
        self.assertGreaterEqual(found, 24)

    def test_the_limits_are_not_changed_in_the_deployment(self):
        for f in (ROOT / "deploy").rglob("*"):
            if f.is_file() and not f.name.startswith("compare-backups"):
                self.assertNotRegex(f.read_text(errors="replace"), "RUN_RETENTION_HOURS|RUN_MAX_AGE_HOURS|RunRetentionHours|RunMaxAgeHours", f.name)


if __name__ == "__main__":
    args = sys.argv[1:]
    if not args:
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
