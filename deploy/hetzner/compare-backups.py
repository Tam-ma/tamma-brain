#!/usr/bin/env python3
"""Compares two nightly backups: what is in the first and not in the second, and
which rule explains it. compare-backups.sh reads the stores and calls this:

    python3 -I compare-backups.py <folder> <report file>

Standard output is public: one fixed word per check, "covered", "not covered" or
"could not tell". No number, no id, no text of an error. The report file has the
counts (still no id) and is encrypted by the caller.

Whatever could not be read makes its check "could not tell", never "covered".

The rules are those of tamma's DesktopCellRetentionService.cs and of
ElsaBrainCellBridgeService.OpenWaitEndsAt, at a9aad36f (7b9904a1 has the same).
"""

import json
import re
import sys
from collections import Counter, defaultdict
from datetime import datetime, timezone
from pathlib import Path

HOUR = 3_600_000
IDLE_MS = 46 * HOUR  # BrainCellOptions.DefaultRunRetentionHours
MAX_AGE_MS = 166 * HOUR  # BrainCellOptions.DefaultRunMaxAgeHours
CLAIM_MS = 7 * 24 * HOUR  # PostgresRunClaimFence.DefaultTombstoneRetention
LOG_KEEPS_MS = (30 * 24 - 2) * HOUR  # erasure_log::RETENTION_S less COVERAGE_MARGIN_MS
LOG_LAG_MS = 5 * 60_000  # a listing of the log can lag new entries by a minute or more
DUMP_MS = 2 * HOUR  # Redis is saved last; a later time is not of this backup

INSTANCES = "Elsa.WorkflowInstances"
DEFINITIONS = "Elsa.WorkflowDefinitions"
CLAIMS = "Elsa.tamma_brain_run_claims"
PROP = "Tamma:BrainCell:"
FOREVER = float("inf")

# Why something is gone. The first group is an explanation, the second is not, and
# the third says that it could not be found out.
COVERED = {
    "older than the hard age",
    "idle past the limit",
    "in the deletion log",
    "expired",
    "its run ended",
    "old claim record",
}
UNCOVERED = {
    "waits without a deadline",
    "part of the run is still there",
    "device revoked, not in the deletion log",
    "belongs to no run",
    "none",
}
UNKNOWN = {"could not be read", "its run is still there", "its run is not known"}


class Unreadable(Exception):
    """A file, a log or a rule that could not be read. Its text is never shown."""


def word(classes):
    """The public word for a Counter of classes, or for None: not read."""
    if classes is None:
        return "could not tell"
    found = {c for c, n in classes.items() if n}
    if found & UNCOVERED:
        return "not covered"
    return "covered" if found <= COVERED else "could not tell"


# --- The deletion log ---------------------------------------------------------

LOG_KEY = re.compile(r"(erase|github-disconnect)/([0-9]{13})/([A-Za-z0-9._:-]+)/([A-Za-z0-9._:-]+)")


class DeletionLog:
    """The entries between two times. One entry of another form spoils the log."""

    def __init__(self, entries, start, end, now):
        if not isinstance(entries, list) or start < now - LOG_KEEPS_MS or end > now - LOG_LAG_MS:
            raise Unreadable
        self.seats, self.disconnected = set(), set()
        for entry in entries:
            m = LOG_KEY.fullmatch(entry["name"]) if isinstance(entry, dict) and isinstance(entry.get("name"), str) else None
            if not m:
                raise Unreadable
            if start <= int(m[2]) <= end:
                (self.seats if m[1] == "erase" else self.disconnected).add((m[3], m[4]))
        self.tenants = {t for t, _ in self.seats}
        self.github = self.seats | self.disconnected
        self.github_tenants = {t for t, _ in self.github}


# --- Runs ---------------------------------------------------------------------


def text(value):
    """DesktopStepMailbox.ExtractString."""
    return value if value is None or isinstance(value, str) else json.dumps(value)


def whole(value):
    s = text(value)
    return int(s) if s and re.fullmatch(r"[0-9]{1,18}", s) else None


def wait_ends(status, props):
    """OpenWaitEndsAt: until when a run may wait; FOREVER without a deadline; None at no such wait."""
    if status != "Running":
        return None
    try:
        d = json.loads(text(props.get(PROP + "Directive")) or "null")
    except ValueError:
        return None  # as the cell reads it
    if not isinstance(d, dict):
        return None
    kind = d.get("kind")
    if kind == "await_human" and d.get("expiresAtMs") is None:
        return FOREVER
    if kind == "retry_wait":
        at = d.get("retryAtMs")
        return at if at and at > 0 else FOREVER
    if kind != "execute":
        return None
    since = (text(props.get(PROP + "StepWait")) or "").split("|")
    if d.get("bookmarkId") is not None and len(since) == 2 and since[0] == d["bookmarkId"] and whole(since[1]) is not None:
        return FOREVER
    step = d.get("stepJson") or ""
    if "forge.pr.checks.wait" not in step:
        return None
    for call in json.loads(step).get("exact_calls") or []:
        if call.get("action") == "forge.pr.checks.wait":
            minutes = (call.get("params") or {}).get("deadline_minutes")
            if isinstance(minutes, int) and d.get("sentAtMs") is not None:
                return d["sentAtMs"] + minutes * 60_000
            return FOREVER
    return None


class Instance:
    def __init__(self, row, pool):
        self.id, self.parent = row["id"], row["parent"] or None
        self.running = row["status"] == "Running"
        self.created, self.updated = int(row["created"]), int(row["updated"])
        self.run_id = self.seat = self.ends = self.answered = None
        self.readable = self.brain = False
        try:
            props = json.loads(row["data"])["properties"]
            self.brain = bool(text(props.get(PROP + "TenantId"))) and text(props.get(PROP + "Pool")) == pool
            self.seat = (text(props.get(PROP + "TenantId")), text(props.get(PROP + "SeatId")))
            self.run_id = (text(props.get(PROP + "RunId")) or "").replace("-", "").lower()
            self.ends = wait_ends(row["status"], props)
            self.answered = whole(props.get(PROP + "AnsweredAt"))
            self.readable = True
        except (ValueError, KeyError, TypeError, AttributeError):
            pass


def group(instances):
    """Instances by the root of their run. A parent that is gone still names the run."""
    runs = defaultdict(list)
    for i in instances.values():
        root, seen = i.id, set()
        while root in instances and instances[root].parent and root not in seen:
            seen.add(root)
            root = instances[root].parent
        runs[root].append(i)
    return runs


def age_class(root, run, at):
    """DesktopRunRetention.IsExpired at a time, with a wait nobody can reach left out."""
    byid = {i.id: i for i in run}

    def reachable(i):
        seen = set()
        while i.id != root:
            i = byid.get(i.parent)
            if i is None or not i.running or i.id in seen:
                return False
            seen.add(i.id)
        return True

    if not all(i.brain for i in run):
        return "none"  # the cell only sweeps runs of its own pool
    if any(i.ends == FOREVER and reachable(i) for i in run):
        return "waits without a deadline"
    # Such a wait says nothing about the time either: the cell leaves its answer out too.
    answered = max((max(i.ends or 0, i.answered or 0) for i in run if i.ends != FOREVER), default=0)
    if min(i.created for i in run) < at - MAX_AGE_MS and answered < at - MAX_AGE_MS:
        return "older than the hard age"
    if max(i.updated for i in run) < at - IDLE_MS and answered < at - IDLE_MS:
        return "idle past the limit"
    return "none"


def run_class(root, run, later, at, log, ages):
    if not all(i.readable for i in run):
        return "could not be read"
    left = any(i.id in later for i in run)
    found = "none" if left or not ages else age_class(root, run, at)
    if found in COVERED:
        return found
    if log is None:
        return "could not be read"  # the log might explain it
    if all(i.seat in log.seats for i in run if i.id not in later):
        return "in the deletion log"
    return "part of the run is still there" if left else found


class Cell:
    """One database in both backups."""

    def __init__(self, first, second, pool, at, log):
        self.instances = {r["id"]: Instance(r, pool) for r in first.instances[pool]}
        self.later = {r["id"]: Instance(r, pool) for r in second.instances[pool]}
        self.gone = {}  # root -> class
        self.root = {}
        runs = group(self.instances)
        for root, run in runs.items():
            for i in run:
                self.root[i.id] = root
            if any(i.id not in self.later for i in run):
                self.gone[root] = run_class(root, run, self.later, at, log, pool == "desktop")
        self.classes = Counter(self.gone.values())
        self.gone_instances = sum(i not in self.later for i in self.instances)

        before, after = first.rows[pool], second.rows[pool]
        self.definitions = tuple(
            len(s) for s in (before[DEFINITIONS], after[DEFINITIONS],
                             before[DEFINITIONS].keys() - after[DEFINITIONS].keys(),
                             after[DEFINITIONS].keys() - before[DEFINITIONS].keys()))
        self.rows = {}
        for table in sorted(before.keys() - {INSTANCES, DEFINITIONS}):
            self.rows[table] = Counter(
                self.row_class(table, before[table][k], at) for k in before[table].keys() - after[table].keys())
        for t, n in first.unkeyed[pool].items():
            self.rows[t] = Counter({"could not be read": n})
        self.other = sum(self.rows.values(), Counter())

        # The claim row of a deleted run stays for days with the time of its delete.
        self.recorded = self.recorded_idle = 0
        claims = {r["i"]: r["a"] for r in after[CLAIMS].values()}
        for root, why in self.gone.items():
            deleted = claims.get(root)
            if why not in COVERED or deleted is None or deleted < first.time:
                continue
            self.recorded += 1
            self.recorded_idle += age_class(root, runs[root], deleted) in COVERED

    def row_class(self, table, row, at):
        if row["i"] in self.root:
            return self.gone.get(self.root[row["i"]], "its run is still there")
        if table == CLAIMS and row["a"] is not None and row["a"] < at - CLAIM_MS:
            return "old claim record"
        return "belongs to no run"

    def run_state(self, scope):
        """Of the run with this id: "ended", "open", "unexplained", or None when it is not here."""
        states = set()
        for i in self.instances.values():
            if i.parent or i.run_id != scope:
                continue
            if i.id in self.later:
                states.add("open" if self.later[i.id].running else "ended")
            elif not i.running or self.gone[self.root[i.id]] in COVERED:
                states.add("ended")
            else:
                states.add("unexplained" if self.gone[self.root[i.id]] in UNCOVERED else "unknown")
        return next((s for s in ("open", "unexplained", "unknown", "ended") if s in states), None)


# --- Redis --------------------------------------------------------------------

ID, HEX = r"[A-Za-z0-9._:-]+", r"[0-9a-f]"
SEAT = rf"\{{(?P<tenant>{ID})/(?P<seat>{ID})\}}"
SCOPE = rf"\{{(?P<scope>{HEX}{{32}})\}}"
INST = r"\{(?P<inst>[0-9]+)\}"
# The same kinds as in count-stores.sh.
KINDS = {k: re.compile("tamma:brain:v1:" + v) for k, v in {
    "dpop": rf"dpop:{HEX}{{64}}",
    "idem": rf"idem:{SCOPE}:(?:start|next|respond|cancel):[0-9]+",
    "term": rf"term:{SCOPE}",
    "hwm": rf"hwm:{SCOPE}",
    "pos": rf"pos:{SCOPE}",
    "head": rf"head:{SCOPE}",
    "dev-active": rf"dev:{SEAT}:active",
    "dev-revoked": rf"dev:{SEAT}:revoked",
    "pin": rf"pin:\{{(?:desktop|saas)\}}:(?P<tenant>{ID})",
    "cell-count": r"cell_cnt:\{(?:desktop|saas)\}",
    "cells-map": r"cells:\{cells\}:map",
    "cells-ver": r"cells:\{cells\}:ver",
    "gh-delivery": rf"gh:dlv:{HEX}{{64}}",
    "gh-state": rf"gh:state:{HEX}{{64}}",
    "gh-pending": rf"gh:pending:{HEX}{{64}}",
    "gh-inst-links": rf"gh:inst:{INST}:links",
    "gh-inst-seen": rf"gh:inst:{INST}:seen",
    "gh-inst-allow": rf"gh:inst:{INST}:allow:(?P<tenant>{ID})",
    "gh-inst-repos": rf"gh:inst:{INST}:repos",
    "gh-inst-repo": rf"gh:inst:{INST}:repo:[0-9]+",
    "gh-seat-binds": rf"gh:seat:{SEAT}:binds",
    "gh-seat-links": rf"gh:seat:{SEAT}:links",
    "gh-seat-queue": rf"gh:seat:{SEAT}:q",
    "gh-seat-seq": rf"gh:seat:{SEAT}:seq",
    "gh-seat-gap": rf"gh:seat:{SEAT}:gap",
    "gh-seat-pushed": rf"gh:seat:{SEAT}:pushed:{HEX}+",
    "gh-tenant-insts": rf"gh:tenant:\{{(?P<tenant>{ID})\}}:insts",
}.items()}


def kind_of(name):
    """(kind, its parts). A name of another form is "other"."""
    for kind, form in KINDS.items():
        if m := form.fullmatch(name):
            return kind, m.groupdict()
    return "other", {}


class Redis:
    """The keys in both backups. Each is {"k": name, "e": expiry in ms or -1, ...}."""

    def __init__(self, first, second, at, log, cells):
        self.at, self.log, self.cells = at, log, cells
        self.before, self.after = first.keys, second.keys
        self.kinds = {}  # kind -> Counter of classes
        self.classes = Counter()
        for name in self.before.keys() - self.after.keys():
            kind, _ = kind_of(name)
            why = self.key_class(name)
            self.kinds.setdefault(kind, Counter())[why] += 1
            self.classes[why] += 1

        was, now = self.devices(self.before), self.devices(self.after)
        self.sets = {
            "seats": self.compare({s for s, _ in was}, {s for s, _ in now}, lambda s: s),
            "devices": self.compare(was, now, lambda d: d[0], self.revoked),
        }
        was, now = self.tenants(self.before), self.tenants(self.after)
        gone = was - now
        self.sets["tenants"] = (len(was), len(now), Counter(
            self.unless_log(t in log.tenants if log else None, "none") for t in gone))

    def unless_log(self, listed, otherwise):
        if self.log is None:
            return "could not be read"
        return "in the deletion log" if listed else otherwise

    @staticmethod
    def devices(keys):
        out = set()
        for name, key in keys.items():
            kind, at = kind_of(name)
            if kind == "dev-active":
                out |= {((at["tenant"], at["seat"]), d) for d in key.get("fields") or []}
        return out

    @staticmethod
    def tenants(keys):
        return {at["tenant"] for kind, at in map(kind_of, keys) if kind == "pin"}

    def revoked(self, device):
        (tenant, seat), d = device
        key = self.after.get(f"tamma:brain:v1:dev:{{{tenant}/{seat}}}:revoked")
        return key is not None and d in (key.get("members") or [])

    def compare(self, was, now, seat_of, revoked=lambda _: False):
        return len(was), len(now), Counter(
            self.unless_log(self.log and seat_of(x) in self.log.seats,
                            "device revoked, not in the deletion log" if revoked(x) else "none")
            for x in was - now)

    def key_class(self, name):
        kind, at = kind_of(name)
        key = self.before[name]
        if key["e"] >= 0 and key["e"] <= self.at:
            return "expired"
        if kind in ("pos", "head"):
            return self.run_key_class(at["scope"])
        log = self.log
        seat = (at.get("tenant"), at.get("seat"))
        if kind in ("gh-seat-binds", "gh-inst-repo") and key.get("score") is not None and float(key["score"]) <= self.at:
            return "expired"  # its members carry the expiry
        if kind == "gh-inst-repos":
            return self.repos_class(at["inst"])
        if kind == "dev-active" and at and key.get("fields") and all(self.revoked((seat, d)) for d in key["fields"]):
            return self.unless_log(log and seat in log.seats, "device revoked, not in the deletion log")
        if kind in ("dev-active", "dev-revoked"):
            return self.unless_log(log and seat in log.seats, "none")
        if kind == "pin":
            return self.unless_log(log and at["tenant"] in log.tenants, "none")
        if kind.startswith("gh-seat-"):
            return self.unless_log(log and seat in log.github, "none")
        if kind in ("gh-inst-allow", "gh-tenant-insts"):
            return self.unless_log(log and at["tenant"] in log.github_tenants, "none")
        if kind in ("gh-inst-links", "gh-inst-seen"):
            fields = key.get("fields") or []
            return self.unless_log(log and fields and all(t in log.github_tenants for t in fields), "none")
        return "none"

    def run_key_class(self, scope):
        """A run's position and head go when it ends. The scope is the run's id."""
        if f"tamma:brain:v1:term:{{{scope}}}" in self.after:
            return "its run ended"
        states = {c.run_state(scope) if c else "unknown" for c in self.cells}
        if states & {"open", "unexplained"}:
            return "none"
        if "unknown" in states:
            return "could not be read"
        # A child run's id is made with a key that only the gateway has.
        return "its run ended" if "ended" in states else "its run is not known"

    def repos_class(self, inst):
        """The repos of an installation go with the last binding of the last one."""
        why = {self.key_class(k) if k not in self.after else "none" for k in self.before
               if k.startswith(f"tamma:brain:v1:gh:inst:{{{inst}}}:repo:")}
        for bad in ("none", "could not be read"):
            if bad in why:
                return bad
        return why.pop() if why else "none"


# --- Reading the folder ---------------------------------------------------------

COUNT = re.compile(r"(table (?:desktop|saas) [A-Za-z0-9_]+\.[A-Za-z0-9_]+"
                   r"|keys [a-z-]+ (?:expiry|none|unread)|set (?:seats|devices|tenants)) ([0-9]{1,15})")


class Counts:
    """The output of count-stores.sh. A part that is not there was not read."""

    def __init__(self, path):
        self.time, self.parts = None, {}
        try:
            lines = path.read_text("ascii").splitlines()
        except (OSError, ValueError):
            return
        if not lines or lines[-1] != "end":
            return
        found, parts = {}, {}
        for line in lines[:-1]:
            if m := re.fullmatch(r"time ([0-9]{13})", line):
                self.time = int(m[1])
            elif m := COUNT.fullmatch(line):
                found[m[1]] = int(m[2])
            elif m := re.fullmatch(r"(ok|failed) (desktop|saas|redis)", line):
                if m[1] == "ok":
                    parts[m[2]] = found
                found = {}
            else:
                return
        self.parts = parts


def lines_of(path):
    """The JSON lines of an export. Its last line says that it is whole."""
    lines = path.read_text("utf-8", errors="surrogateescape").split("\n")
    if lines[-2:] != ["end", ""]:
        raise Unreadable
    return [json.loads(line) for line in lines[:-2]]


class Backup:
    """One date. Every part that cannot be read is None."""

    def __init__(self, folder):
        self.counts = Counts(folder / "counts")
        self.instances, self.rows, self.unkeyed, self.keys = {}, {}, {}, None
        self.taken = self.time = None
        try:
            taken = json.loads((folder / "manifest.json").read_text())["taken_at_ms"]
            self.taken = self.time = taken if isinstance(taken, int) and 1e12 <= taken < 1e13 else None
        except (OSError, ValueError, KeyError, TypeError):
            pass
        # Redis is saved after both dumps: everything in the backup is from before then.
        self.saved = None
        try:
            saved = int((folder / "redis.time").read_text()) * 1000
            # The save has whole seconds.
            if self.taken is not None and self.taken - 1000 <= saved <= self.taken + DUMP_MS:
                self.saved = saved
        except (OSError, ValueError):
            pass
        for pool in ("desktop", "saas"):
            self.instances[pool] = self.rows[pool] = None
            if self.taken is None:
                continue
            try:
                self.read_cell(folder, pool)
            except (OSError, ValueError, KeyError, TypeError, Unreadable):
                self.instances[pool] = self.rows[pool] = None
        try:
            if self.saved is not None:
                self.keys = self.read_keys(folder)
        except (OSError, ValueError, KeyError, TypeError, Unreadable):
            self.keys = None

    def read_cell(self, folder, pool):
        rows = defaultdict(dict)
        made, unkeyed = Counter(), Counter()
        for r in lines_of(folder / f"{pool}.rows"):
            if r["k"] is None:
                unkeyed[r["t"]] += 1  # no primary key: its rows cannot be told apart
            else:
                rows[r["t"]][r["k"]] = r
            made[f"table {pool} {r['t']}"] += 1
        counted = {k: n for k, n in self.counts.parts[pool].items() if n}
        instances = lines_of(folder / f"{pool}.instances")
        if made != Counter(counted) or len(instances) != len(rows[INSTANCES]) \
                or f"table {pool} {INSTANCES}" not in self.counts.parts[pool]:
            raise Unreadable
        self.instances[pool], self.rows[pool], self.unkeyed[pool] = instances, rows, unkeyed

    def read_keys(self, folder):
        keys = {k["k"]: k for k in lines_of(folder / "redis.keys")}
        made = Counter(f"keys {kind_of(n)[0]} {'none' if k['e'] < 0 else 'expiry'}" for n, k in keys.items())
        counted = {k: n for k, n in self.counts.parts["redis"].items() if k.startswith("keys ")}
        # Two programs named the kinds; they must agree.
        if any(k.endswith(" unread") for k in counted) or made != Counter(counted):
            raise Unreadable
        return keys


# --- The report -----------------------------------------------------------------


def when(ms):
    return "not known" if ms is None else datetime.fromtimestamp(ms / 1000, timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")


def table(out, head, rows):
    out += ["| " + " | ".join(head) + " |", "|" + "---|" * len(head)]
    out += ["| " + " | ".join(str(c) for c in r) + " |" for r in rows] + [""]


def counted(out, was, now, names):
    """Counts of the same things at two times, side by side. None: not read."""
    if was is None or now is None:
        out += ["Could not be read on one side or both.", ""]
        return
    keys = sorted(was.keys() | now.keys())
    table(out, ["what", *names, "difference"],
          [(k, was.get(k, "not there"), now.get(k, "not there"), f"{now.get(k, 0) - was.get(k, 0):+d}") for k in keys])


def why(out, classes):
    if classes is None:
        out += ["Could not be read.", ""]
    elif not +classes:
        out += ["Nothing went.", ""]
    else:
        table(out, ["why", "count"], sorted(classes.items()))


def compare(folder, now):
    """(checks as (name, word), the report's text)."""
    first, second = Backup(folder / "from"), Backup(folder / "to")
    live = Counts(folder / "live")
    # Something can have gone until the last store of the second backup was saved.
    at = second.saved or second.taken
    log = None
    if first.time is not None and at is not None and first.time < at:
        try:
            log = DeletionLog(json.loads((folder / "deletion-log.json").read_text()), first.time, at, now)
        except (OSError, ValueError, TypeError, Unreadable):
            log = None
    ordered = first.time is not None and at is not None and first.time < at

    cells = {}
    for pool in ("desktop", "saas"):
        readable = ordered and first.instances[pool] is not None and second.instances[pool] is not None
        cells[pool] = Cell(first, second, pool, at, log) if readable else None
    redis = None
    if ordered and first.keys is not None and second.keys is not None:
        redis = Redis(first, second, at, log, list(cells.values()))

    checks = []
    for pool, cell in cells.items():
        checks += [(f"runs, {pool}", word(cell and cell.classes)), (f"other rows, {pool}", word(cell and cell.other))]
    checks.append(("keys", word(redis and redis.classes)))
    for name in ("seats", "devices", "tenants"):
        checks.append((name, word(redis and redis.sets[name][2])))

    out = ["# Two backups compared", "", "Counts only.", ""]
    table(out, ["", "first", "second"], [
        ("taken", when(first.taken), when(second.taken)), ("Redis saved", when(first.saved), when(second.saved))])
    out += [f"Deletion log: {'read' if log else 'could not be read, or does not reach over both times'}.", "",
            "Limits: idle 46 hours, hard age 166 hours, both measured at the second backup.", ""]
    if ordered and at - first.time > IDLE_MS:
        out += ["**The two backups are further apart than the idle limit.** So every Desktop run that did not wait in the "
                "first one counts as idle past the limit. That class then says only that the rule allows it. See "
                "\"with a record of the delete\" below for what the cell itself noted.", ""]
    table(out, ["check", "answer"], checks)

    for pool, cell in cells.items():
        out += [f"## Database {pool}", "", "Rows per table:", ""]
        prefix = f"table {pool} "
        sides = [{k[len(prefix):]: n for k, n in b.counts.parts[pool].items()} if pool in b.counts.parts else None
                 for b in (first, second)]
        counted(out, *sides, ["first", "second"])
        out += ["Runs that went, by root run:", ""]
        why(out, cell and cell.classes)
        if cell is None:
            continue
        out += [f"Workflow instances that went: {cell.gone_instances}.", ""]
        if pool == "desktop":
            out += [f"Of the runs with an explanation, with a record of the delete: {cell.recorded} "
                    f"(expired by the rules at that very time: {cell.recorded_idle}).", ""]
        out += ["Rows of other tables that went, by the run they belong to:", ""]
        table(out, ["table", "why", "count"], [(t, c, n) for t, cs in cell.rows.items() for c, n in sorted(cs.items())])
        out += ["Workflow definitions: {} in the first, {} in the second, {} went, {} are new.".format(*cell.definitions), ""]

    out += ["## Redis", "", "Keys per kind, with and without an expiry:", ""]
    sides = [b.counts.parts.get("redis") if b.keys is not None else None for b in (first, second)]
    counted(out, *sides, ["first", "second"])
    out += ["Keys that went:", ""]
    if redis is None:
        why(out, None)
    else:
        table(out, ["kind", "why", "count"], [(k, c, n) for k, cs in sorted(redis.kinds.items()) for c, n in sorted(cs.items())])
        table(out, ["set", "first", "second", "went", "in the deletion log"], [
            (name, was, is_, sum(c.values()), c["in the deletion log"] if log else "could not tell")
            for name, (was, is_, c) in redis.sets.items()])
        out += ["Devices that went, by reason:", ""]
        why(out, redis.sets["devices"][2])

    out += ["## Live stores beside the second backup", "", f"Read at {when(live.time)}.", ""]
    for part in ("desktop", "saas", "redis"):
        out += [f"### {part}", ""]
        counted(out, second.counts.parts.get(part), live.parts.get(part), ["second", "live"])
    checks.append(("live counts", "finished" if len(live.parts) == 3 else "not finished"))
    return checks, "\n".join(out)


def main():
    folder, report = Path(sys.argv[1]), Path(sys.argv[2])
    checks, body = compare(folder, int(datetime.now(timezone.utc).timestamp() * 1000))
    report.write_text(body + "\n", "utf-8")
    for name, answer in checks:
        print(f"{name}: {answer}")


if __name__ == "__main__":
    try:
        main()
    except Exception:  # its text could quote data
        print("::error::The comparison could not be made.")
        sys.exit(1)
