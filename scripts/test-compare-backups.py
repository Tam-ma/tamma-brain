#!/usr/bin/env python3
"""Tests of deploy/hetzner/compare-backups.py. Every made-up id has the word "madeup" in it."""

import copy
import importlib.util
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from collections import Counter
from contextlib import redirect_stdout
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CODE = Path(os.environ.get("COMPARE_BACKUPS_PY") or ROOT / "deploy/hetzner/compare-backups.py")
sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("compare_backups", CODE)
cb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cb)

H, MIN = 3_600_000, 60_000
T0 = 1_767_229_200_000  # the first backup; the second is a day later, and each saves Redis a minute after its start
T1, SAVED = T0 + 24 * H, T0 + 24 * H + MIN
UNREAD, P = "could not be read", "tamma:brain:v1:"
X = "madeup-x"
SCOPE = "{" + "ab" * 16 + "}"
SEAT = "{madeup-t/madeup-s}"


def iso(ms):
    return datetime.fromtimestamp(ms / 1000, timezone.utc).isoformat()


def props(**more):
    return {"Tamma:BrainCell:" + k: v for k, v in ({"TenantId": "madeup-t", "SeatId": "madeup-s"} | more).items() if v is not None}


def instance(created=-10, updated=-1, properties=None, **row):
    """Hours from the first backup."""
    data = json.dumps({"properties": props() if properties is None else properties, "note": "a\u0000b"})
    return {"Status": "Running", "ParentWorkflowInstanceId": None, "CreatedAt": iso(T0 + created * H), "UpdatedAt": iso(T0 + updated * H), "Data": data} | row


def stores():
    """One of each kind of thing that goes, and one that stays."""
    names = {t: {} for t in cb.PARTS}
    cell = lambda instances, claims, pairs: {
        cb.INSTANCES: {i: (None, instance()) for i in instances}, cb.CLAIMS: {c: (c, {"generation": 1, "updated_at": iso(T0)}) for c in claims},
        "Elsa.KeyValuePairs": {p: (None, None) for p in pairs}, **copy.deepcopy(names)}
    active, dpop = f"{P}dev:{SEAT}:active", f"{P}dpop:{'0a' * 32}"
    return {
        "from": {"desktop": cell([X, "madeup-kept"], [], []), "saas": cell([], [], []),
                 "keys": {active: ("hash", None, ["madeup-d-1", "madeup-d-2"]), dpop: ("string", T0 + H, None)}},
        "to": {"desktop": cell(["madeup-kept"], [], []), "saas": cell([], [], []), "keys": {active: ("hash", None, ["madeup-d-2"])}},
        "log": [], "listed": SAVED + 5 * MIN}


def write(folder, s):
    for side, at in (("from", T0), ("to", T1)):
        d = folder / side
        d.mkdir(parents=True)
        (d / "manifest.json").write_text(json.dumps({"taken_at_ms": at}))
        (d / "redis.time").write_text(f"{at // 1000 + 60}\n")
        for pool in cb.POOLS:
            lines = []
            for t, rows in s[side][pool].items():
                keyed, named = t != "Elsa.Loose", t not in (cb.INSTANCES, "Elsa.KeyValuePairs")
                lines.append({"t": t, "n": len(rows), "key": keyed, "names": named})
                lines += [{"t": t, "k": [k], "i": i, "row": row} for k, (i, row) in rows.items() if keyed]
            (d / f"{pool}.rows").write_text("\n".join([*map(json.dumps, lines), "end\n"]))
        keys = [{"k": k, "t": t, "e": -1 if e is None else e} | ({} if m is None else {"m": m}) for k, (t, e, m) in s[side]["keys"].items()]
        (d / "redis.keys").write_text("\n".join([*map(json.dumps, [{"n": len(keys)}, *keys]), "end\n"]))
    (folder / "deletion-log.json").write_text(json.dumps(s["log"]))
    (folder / "deletion-log.time").write_text(f"{s['listed']}\n")


def edit(name, old, new):
    """Changes a file that was written."""
    def change(d):
        text = (d / name).read_text()
        assert old in text, old
        (d / name).write_text(text.replace(old, new))
    return change


def twice(name, part):
    """Repeats the first line with that part."""
    return lambda d: (d / name).write_text(re.sub(rf"^(.*{part}.*\n)", r"\1\1", (d / name).read_text(), count=1, flags=re.M))


def keyless(side, table):
    """That table of the first database has no primary key, and so no row in the file."""
    def change(d):
        path, out = d / side / "desktop.rows", []
        for line in path.read_text().split("\n")[:-2]:
            line = json.loads(line)
            if line["t"] != table or "n" in line:
                out.append(json.dumps(line | ({"key": False} if line["t"] == table else {})))
        path.write_text("\n".join([*out, "end\n"]))
    return change


class Base(unittest.TestCase):
    def run_it(self, s, spoil=lambda d: None):
        """Runs the program. title -> [totals, lines], each a list of rows."""
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp) / "work"
            write(d, s)
            spoil(d)
            old, sys.argv, out = sys.argv, ["x", str(d), str(d / "report.md")], io.StringIO()
            try:
                with redirect_stdout(out):
                    cb.main()
            finally:
                sys.argv = old
            self.report = (d / "report.md").read_text()
        self.assertEqual(out.getvalue(), "The answers are in the report.\n")
        self.assertNotIn("madeup", self.report)
        self.assertNotIn("abab", self.report)
        found = {}
        for part in self.report.split("\n## ")[1:]:
            tables = re.findall(r"^\|.*\n\|(?: --- \|)+\n((?:\|.*\n)*)", part, re.M)
            found[part.split("\n")[0]] = [[line[2:-2].split(" | ") for line in t.splitlines()] for t in tables] + [[]] * (2 - len(tables))
        for title, (totals, lines) in found.items():
            self.assertEqual(sum(int(t[-2]) for t in totals if t[-2] != "-"), sum(int(line[-1]) for line in lines), title)
        return found

    def x(self, title="Workflow instances", change=lambda s: None, spoil=lambda d: None):
        """The facts of the one thing of that kind that went."""
        s = stores()
        change(s)
        [line] = self.run_it(s, spoil)[title][1]
        self.assertEqual(line[-1], "1")
        return line[:-1]


class Instances(Base):
    COLUMNS = ["database", "status", "parent", "silent", "age", "waiting", "log", "claim", "left"]
    USUAL = ["desktop", "Running", "no", "under 46 h", "under 166 h", "nothing", "no", "none in both", "no"]

    def only(self, column, value, change=lambda s: None, spoil=lambda d: None):
        """This column has the value, and every other one what it had."""
        want = list(self.USUAL)
        want[self.COLUMNS.index(column)] = value
        self.assertEqual(self.x(change=change, spoil=spoil), want)

    def row(self, column, value, **row):
        """The same for an instance with these columns."""
        self.only(column, value, lambda s: s["from"]["desktop"][cb.INSTANCES].update({X: (None, instance(**row))}))

    def test_status(self):
        self.row("status", "Running")
        self.row("status", "Finished", Status="Finished")
        for other in ("running", "madeup", None, 0, False, ["Running"]):
            self.row("status", UNREAD, Status=other)

    def test_parent(self):
        self.row("parent", "yes", ParentWorkflowInstanceId="madeup-p")
        self.row("parent", "no", ParentWorkflowInstanceId="")
        self.row("parent", UNREAD, ParentWorkflowInstanceId=5)

    def test_silent_and_age(self):
        self.row("silent", "46 h or more", updated=-22)
        self.row("silent", "under 46 h", updated=-21.99)
        self.row("age", "166 h or more", created=-142)
        self.row("age", "under 166 h", created=-141.99)
        for bad in (None, True, 5, "madeup", "2026-01-01T00:00:00"):
            self.row("silent", UNREAD, UpdatedAt=bad)
            self.row("age", UNREAD, CreatedAt=bad)

    def test_waiting(self):
        for kind in cb.WAITS:
            self.row("waiting", kind, properties=props(Directive=json.dumps({"stageId": 1, "Kind": kind})))
        self.row("waiting", "retry_wait", properties=props(Directive='{"kind": "retry_wait"}'))
        for bad in ("{madeup", "[]", '"x"', "{}", '{"kind": null}', '{"kind": "madeup"}', '{"kind": ["halt"]}', '{"kind": "halt", "Kind": "execute"}',
                    '[["kind", "halt"]]', {"kind": "halt"}, 5, False):
            self.row("waiting", UNREAD, properties=props(Directive=bad))

    def test_a_state_that_cannot_be_read(self):
        """It takes two columns with it, because both are read from there."""
        for bad in ("{madeup", "[]", "{}", None, '{"properties": []}', json.dumps({"properties": props()})[:-1] + ', "properties": {}}'):
            line = self.x(change=lambda s: s["from"]["desktop"][cb.INSTANCES][X][1].update(Data=bad))
            self.assertEqual(line, ["desktop", "Running", "no", "under 46 h", "under 166 h", UNREAD, UNREAD, "none in both", "no"])

    def log(self, value, *entries, spoil=lambda d: None, listed=None):
        def change(s):
            s["log"] = [e if isinstance(e, dict) else {"name": f"{e[0]}/{int(e[1]):013d}/madeup-t/madeup-{e[2]}"} for e in entries]
            s["listed"] = listed or s["listed"]
        self.only("log", value, change, spoil)

    def test_the_log(self):
        for at, value in ((T0 - 1, "no"), (T0, "yes"), (SAVED, "yes"), (SAVED + 1, "no")):
            self.log(value, ("erase", at, "s"))
        self.log("no", ("erase", T0 + 5, "other"))
        self.log("only a GitHub disconnect", ("github-disconnect", T0 + 5, "s"))
        self.log("yes", ("github-disconnect", T0 + 5, "s"), ("erase", T0 + 5, "s"))
        self.row("log", "names no seat", properties=props(TenantId=None, SeatId=None))
        for bad in (dict(TenantId=None), dict(SeatId=5), dict(SeatId=""), dict(TenantId="made/up")):
            self.row("log", UNREAD, properties=props(**bad))

    def test_a_log_that_cannot_be_used(self):
        good = ("erase", T0 + 5, "s")
        self.log(UNREAD, good, listed=SAVED + 5 * MIN - 1)  # listed too early
        self.log("yes", good, listed=T0 + cb.LOG_KEEPS_MS)
        self.log(UNREAD, good, listed=T0 + cb.LOG_KEEPS_MS + 1)  # it does not reach back
        for bad in ({"name": "erase/5/madeup-t/madeup-s"}, {"name": 5}, {}):
            self.log(UNREAD, good, bad)
        for spoil in (lambda d: (d / "deletion-log.json").unlink(), lambda d: (d / "deletion-log.time").unlink(),
                      lambda d: (d / "deletion-log.json").write_text("{}"), lambda d: (d / "to/redis.time").unlink()):
            self.log(UNREAD, good, spoil=spoil)
        self.assertIn("The deletion log could not be read.", self.report)

    def test_its_claim(self):
        def claims(before, after):
            def change(s):
                for side, n in (("from", before), ("to", after)):
                    if n is not None:
                        s[side]["desktop"][cb.CLAIMS][X] = (X, {"generation": n, "updated_at": iso(T0)})
                if before is not None and after is None:
                    s["to"]["desktop"][cb.CLAIMS].pop(X, None)
            return change
        for before, after, value in ((3, None, "went"), (None, 3, "new"), (3, 3, "same number"), (3, 4, "higher number"), (3, 2, "lower number"),
                                     (3, True, UNREAD), ("3", 4, UNREAD)):
            self.only("claim", value, claims(before, after))
        # A table that is not there has no rows; one without a key can't be asked for one.
        self.only("claim", "went", lambda s: (claims(3, 3)(s), s["to"]["desktop"].pop(cb.CLAIMS)))
        self.only("claim", "new", lambda s: (claims(3, 3)(s), s["from"]["desktop"].pop(cb.CLAIMS)))
        for side in ("from", "to"):
            self.only("claim", UNREAD, spoil=keyless(side, cb.CLAIMS))

    def test_what_is_left_of_it(self):
        for table in cb.PARTS:
            self.only("left", "yes", lambda s: s["to"]["desktop"][table].update({"madeup-r": (X, None)}))
            self.only("left", "no", lambda s: s["to"]["desktop"][table].update({"madeup-r": ("madeup-kept", None)}))
            self.only("left", UNREAD, lambda s: s["to"]["desktop"].pop(table))
            self.only("left", UNREAD, spoil=edit("to/desktop.rows", json.dumps(table) + ', "n": 0, "key": true, "names": true',
                                                 json.dumps(table) + ', "n": 0, "key": true, "names": false'))
        # One table names it, another one is not there: it is known.
        self.only("left", "yes", lambda s: (s["to"]["desktop"][cb.PARTS[0]].update({"madeup-r": (X, None)}), s["to"]["desktop"].pop(cb.PARTS[1])))

    def test_each_instance_is_one(self):
        def change(s):
            s["from"]["desktop"][cb.INSTANCES]["madeup-child"] = (None, instance(ParentWorkflowInstanceId=X))
            s["from"]["saas"][cb.INSTANCES]["madeup-y"] = (None, instance())
            for new in ("madeup-new", "madeup-new2"):
                s["to"]["desktop"][cb.INSTANCES][new] = (None, instance())
        s = stores()
        change(s)
        totals, lines = self.run_it(s)["Workflow instances"]
        self.assertEqual(totals, [["desktop", "3", "3", "1", "2", "2"], ["saas", "1", "0", "0", "1", "0"]])
        self.assertEqual(Counter((line[0], line[2]) for line in lines), {("desktop", "no"): 1, ("desktop", "yes"): 1, ("saas", "no"): 1})


class Others(Base):
    def test_claims(self):
        def claim(at, *there):
            def change(s):
                s["from"]["desktop"][cb.CLAIMS]["madeup-c"] = ("madeup-c", {"generation": 1, "updated_at": at})
                for side in ("from", "to"):
                    if side in there:
                        s[side]["desktop"][cb.INSTANCES]["madeup-c"] = (None, instance())
            return change
        week = T1 - 7 * 24 * H
        for change, facts in ((claim(iso(week)), ["7 days or more", "no", "no"]), (claim(iso(week + 1000), "from"), ["under 7 days", "yes", "no"]),
                              (claim(iso(T0), "to"), ["under 7 days", "no", "yes"]), (claim(None), [UNREAD, "no", "no"]), (claim(True), [UNREAD, "no", "no"])):
            self.assertEqual(self.x("Claims", change), ["desktop", *facts])
        s = stores()
        del s["to"]["saas"][cb.CLAIMS]
        self.assertEqual(self.run_it(s)["Claims"][0], [["desktop", "0", "0", "0", "0", "0"], ["saas", "0", "0", "0", "0", "0"]])
        went = claim(iso(T0), "from", "to")
        self.assertEqual(self.x("Claims", lambda s: (went(s), s["to"]["desktop"].pop(cb.CLAIMS))), ["desktop", "under 7 days", "yes", "yes"])
        # The rows are still counted when the instances can't be matched, and no other column suffers.
        self.assertEqual(self.x("Claims", went, keyless("to", cb.INSTANCES)), ["desktop", "under 7 days", "yes", UNREAD])
        self.assertEqual(self.x("Claims", lambda s: (went(s), s["to"]["desktop"].pop(cb.INSTANCES))), ["desktop", "under 7 days", "yes", "no"])

    def test_rows(self):
        def row(table, i):
            return lambda s: s["from"]["desktop"][table].update({"madeup-r": (i, None)})
        title = "Rows of every other table"
        self.assertEqual(self.x(title, row("Elsa.Bookmarks", X)), ["desktop", "Elsa.Bookmarks", "yes", "no"])
        self.assertEqual(self.x(title, row("Elsa.Bookmarks", "madeup-kept")), ["desktop", "Elsa.Bookmarks", "yes", "yes"])
        for none in (None, ""):
            self.assertEqual(self.x(title, row("Elsa.Bookmarks", none)), ["desktop", "Elsa.Bookmarks", "no", "-"])
        self.assertEqual(self.x(title, row("Elsa.Bookmarks", X), keyless("to", cb.INSTANCES)), ["desktop", "Elsa.Bookmarks", "yes", UNREAD])
        self.assertEqual(self.x(title, row("Elsa.KeyValuePairs", None)), ["desktop", "Elsa.KeyValuePairs", "no column for it", "-"])

    def test_a_table_without_a_primary_key(self):
        s = stores()
        s["from"]["saas"]["Elsa.Loose"] = {1: (None, None), 2: (None, None)}
        s["to"]["saas"]["Elsa.Loose"] = {1: (None, None)}
        totals, lines = self.run_it(s)["Rows of every other table"]
        self.assertIn(["saas", "Elsa.Loose", "2", "1", "-", "-", "-"], totals)
        self.assertEqual(lines, [])
        self.assertIn("without a primary key has totals only", self.report)
        self.assertNotIn("Nothing went", self.report)
        found = self.run_it(stores(), keyless("to", cb.INSTANCES))
        self.assertEqual(found["Workflow instances"][0][0], ["desktop", "2", "1", "-", "-", "-"])

    def test_devices(self):
        """One goes from a hash that stays."""
        active, revoked = f"{P}dev:{SEAT}:active", f"{P}dev:{SEAT}:revoked"
        self.assertEqual(self.x("Devices"), ["none", "no set", "no"])
        self.assertEqual(self.run_it(stores())["Devices"][0], [["2", "1", "1", "1", "0"]])
        both = lambda key: lambda s: (s["from"]["keys"].update({active: ("hash", T0, ["madeup-d-1"])}), s["to"]["keys"].update({revoked: key}))
        self.assertEqual(self.x("Devices", both(("set", None, ["madeup-d-1"]))), ["passed", "yes", "no"])
        self.assertEqual(self.x("Devices", both(("set", None, ["madeup-d-9"]))), ["passed", "no", "no"])
        self.assertEqual(self.x("Devices", both(("hash", None, ["madeup-d-1"]))), ["passed", UNREAD, "no"])
        self.assertEqual(self.x("Devices", lambda s: s["log"].append({"name": f"erase/{T0 + 5}/madeup-t/madeup-s"})), ["none", "no set", "yes"])
        self.assertEqual(self.x("Devices", lambda s: s["to"]["keys"].clear() or s["from"]["keys"].update({active: ("hash", None, ["madeup-d-1"])})),
                         ["none", "no set", "no"])

    def test_keys(self):
        def one(name, expiry=None):
            return lambda s: s["from"].update(keys={P + name: ("string", expiry, None)}) or s["to"].update(keys={})
        dpop = f"dpop:{'0a' * 32}"
        for expiry, value in ((None, "none"), (SAVED, "passed"), (SAVED + 1, "not passed"), (True, UNREAD), (-2, UNREAD), ("5", UNREAD)):
            self.assertEqual(self.x("Redis keys", one(dpop, expiry)), ["`dpop:<hex>`", value, "names no seat"])
        self.assertEqual(self.x("Redis keys", one(f"gh:seat:{SEAT}:q")), ["`gh:seat:{<tenant>/<seat>}:q`", "none", "no"])
        self.assertEqual(self.x("Redis keys", lambda s: (one(f"dev:{SEAT}:revoked")(s), s["log"].append({"name": f"erase/{T0}/madeup-t/madeup-s"}))),
                         ["`dev:{<tenant>/<seat>}:revoked`", "none", "yes"])
        for name in ("madeup", "", "dpop:XY", f"term:{SCOPE}:x", "madeup \x00\n"):
            self.assertEqual(self.x("Redis keys", one(name)), ["`other`", "none", "names no seat"])
        # Without the time of the second save only an expiry has no answer.
        self.assertEqual(self.x("Redis keys", one(dpop, 5), lambda d: (d / "to/redis.time").unlink()), ["`dpop:<hex>`", UNREAD, UNREAD])
        self.assertEqual(self.x("Redis keys", one(dpop), lambda d: (d / "to/redis.time").unlink()), ["`dpop:<hex>`", "none", UNREAD])

    def test_every_documented_key_has_a_kind(self):
        found = set()
        for name in ("keys.rs", "github.rs"):
            for row in re.findall(r"^//! \| `<p>:([^`]+)` \|", (ROOT / "crates/tamma-brain-redis/src" / name).read_text(), re.M):
                for sign, value in (("<hex proof id>", "a" * 64), ("<hex scope>", "a" * 32), ("<op>", "next"), ("<step_seq>", "1"), ("<pool>", "saas"),
                                    ("<sha256 hex>", "a" * 64), ("<id>", "1"), ("<repo>", "1"), ("<tenant>", "t"), ("<seat>", "s")):
                    row = row.replace(sign, value)
                found.add(cb.kind_of(P + row)[0])
        self.assertNotIn("other", found)
        self.assertGreaterEqual(len(found), 24)


class Unreadable(Base):
    def test_one_database(self):
        """The other one and Redis still come, and what was read of this one is still counted."""
        for spoil in (lambda d: (d / "to/desktop.rows").unlink(), edit("to/desktop.rows", "end\n", ""), edit("to/desktop.rows", '"n": 1,', '"n": 2,'),
                      edit("to/desktop.rows", '"n": 1,', '"n": true,'), twice("to/desktop.rows", '"k": \\["madeup-kept'), twice("to/desktop.rows", '"t": "Elsa.Book'),
                      edit("to/desktop.rows", '"i": null', '"i": 5'),
                      edit("to/desktop.rows", '"n": 1,', '"n": 1, "n": 1,')):
            found = self.run_it(stores(), spoil)
            self.assertEqual(found["Workflow instances"], [[["desktop", "2", UNREAD, "-", "-", "-"], ["saas", "0", "0", "0", "0", "0"]], []])
            self.assertEqual(found["Devices"][0], [["2", "1", "1", "1", "0"]])

    def test_redis(self):
        other = lambda name: lambda s: s["to"]["keys"].update({name: ("string", None, None)})
        nothing = lambda s: None
        for change, spoil in ((other("tamma:brain:v2:dpop:0a"), nothing), (other("madeup"), nothing), (other("tamma:brain:v1"), nothing),
                              (other(f"{P}test:dev:{SEAT}:active"), nothing), (other(f"{P}dev:{SEAT}:madeup"), nothing),
                              (nothing, lambda d: (d / "from/redis.keys").unlink()), (nothing, edit("to/redis.keys", "end\n", "")),
                              (nothing, edit("to/redis.keys", '{"n": 1}', '{"n": 2}')), (nothing, edit("to/redis.keys", '{"n": 1}', '{"n": true}')),
                              (nothing, edit("from/redis.keys", '"t": "hash"', '"t": "set"')), (nothing, edit("from/redis.keys", '"m": [', '"m": 5, "x": [')),
                              (nothing, edit("from/redis.keys", '"m": [', '"m": "ab", "x": [')),
                              # A key twice, by either way to count.
                              (nothing, twice("to/redis.keys", '"k"')), (nothing, lambda d: (twice("to/redis.keys", '"k"')(d), edit("to/redis.keys", ': 1}', ': 2}')(d)))):
            s = stores()
            change(s)
            found = self.run_it(s, spoil)
            self.assertIn("Redis could not be compared. Nothing of it is counted.", self.report)
            self.assertEqual(found["Devices and Redis keys"], [[], []])
            self.assertEqual(len(found["Workflow instances"][1]), 1)

    def test_a_backup_that_is_missing(self):
        def gone(d):
            for f in (d / "from").iterdir():
                f.unlink()
        self.assertEqual(self.run_it(stores(), gone)["Workflow instances"][0][0], ["desktop", UNREAD, "1", "-", "-", "-"])
        # Without its time only what is measured from it has no answer.
        line = self.x(spoil=lambda d: (d / "to/manifest.json").write_text('{"taken_at_ms": true}'))
        self.assertEqual(line, ["desktop", "Running", "no", UNREAD, UNREAD, "nothing", "no", "none in both", "no"])

    def test_no_report(self):
        with self.assertRaises(cb.Unusable):
            self.run_it(stores(), edit("to/manifest.json", str(T1), str(T0)))
        # A line less than what went.
        with self.assertRaises(cb.Unusable):
            cb.section("x", [], ["a"], {(): (type("D", (dict,), {"__iter__": lambda d: iter([1])})({1: 1, 2: 2}), {}, lambda key: ("a",))})
        r = subprocess.run([sys.executable, "-I", str(CODE), "/madeup/x", "/madeup/y"], capture_output=True, text=True)
        self.assertEqual((r.returncode, r.stdout, r.stderr), (1, "::error::The comparison could not be made.\n", ""))

    def test_the_words(self):
        self.run_it(stores())
        for words in ("None of them says that something was right or wrong", "values that changed", "made and went between", "other\ndatabases", "live stores",
                      "an entry of the deletion log is right", "without a primary\nkey", "why something went", "46 hours, 166 hours and 7 days", "before the year 2000",
                      "back from the\nstart of the second backup", "the start of the second in which that backup saved Redis"):
            self.assertIn(words, self.report[:1600])
        s = stores()
        for n in range(3):
            s["from"]["desktop"][cb.INSTANCES][f"madeup-{n}"] = (None, instance(Status="Finished"))
        self.assertEqual([line[-1] for line in self.run_it(s)["Workflow instances"][1]], ["3", "1"])


if __name__ == "__main__":
    unittest.main()
