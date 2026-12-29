#!/usr/bin/env python3
"""Compares two nightly backups: counts what is in the first and not in the second, and
puts each such thing in one group. compare-backups.sh reads the stores and calls this:

    python3 -I compare-backups.py <folder> <report file>

Standard output is public: one fixed sentence, the same whatever was found. The report
file has counts and no id; the caller encrypts it. It draws no conclusion: a group says
which fact fits a thing, and people read the numbers.

The rules are those of tamma's DesktopCellRetentionService.cs, BrainCellSeatEraser.cs and
ElsaBrainCellBridgeService.OpenWaitEndsAt, at a9aad36f (7b9904a1 has the same), and of
the gateway's scripts.rs and github.rs here.
"""

import hashlib
import hmac
import json
import math
import os
import re
import secrets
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
GRACE_MS = 65 * 60_000  # auth.rs SEAT_ERASE_GRACE_MS: so long an erased seat keeps its tombstones
ENGINE = 29  # BrainEngine.ApiVersion: a run that needs a newer cell is left alone
DUMP_MS = 2 * HOUR  # Redis is saved last; a later time is not of this backup
# So far apart two clocks, or an act and the time noted for it, can be. Nearer than this
# to a save, it cannot be told on which side of it something was.
CLOCK_MARGIN_MS = 5 * 60_000

INSTANCES = "Elsa.WorkflowInstances"
CLAIMS = "Elsa.tamma_brain_run_claims"
# What the cell deletes together with an instance.
PARTS = ("Elsa.Bookmarks", "Elsa.ActivityExecutionRecords", "Elsa.WorkflowExecutionLogRecords")
PROP = "Tamma:BrainCell:"
ERASED = "!erased"  # what an erase adds to a seat's tombstones
FOREVER = float("inf")

# The groups. The first that fits a thing is the one it counts in.
UNREAD, LEFT, AGAINST, NEAR = "could not be read", "leftovers found", "contradiction found", "too close to tell"
LOGGED, EXPIRED, OLD, NONE = "in the deletion log", "expired by its own time", "old enough by the rule", "none of these"
GROUPS = (UNREAD, LEFT, AGAINST, NEAR, LOGGED, EXPIRED, OLD, NONE)
CLEAN = {LOGGED, EXPIRED, OLD}


class Unreadable(Exception):
    """A file, a log or a rule that could not be read. Its text is never shown."""


class Kind:
    """The things of one kind that went, each in one group."""

    def __init__(self, name, was, now):
        self.name, self.was, self.now = name, len(was), len(now)
        self.went = self.was - len(was & now)
        self.placed = {}  # id -> (group, whether two clean reasons fit, notes)
        self.added = 0

    def add(self, thing, found, *notes):
        """Notes are (text, whether it speaks against a clean group)."""
        group = next((g for g in GROUPS if g in found), NONE)
        self.placed[thing] = group, group in CLEAN and len(found & CLEAN) > 1, notes
        self.added += 1

    def groups(self):
        return Counter(group for group, _, _ in self.placed.values())

    def adds_up(self):
        return self.went == self.added == sum(self.groups()[g] for g in GROUPS)

    def look(self, value):
        """(number, group, notes) of what is worth a look. The numbers follow a hash made with a value of this run."""
        order = sorted(self.placed, key=lambda t: hmac.new(value.encode(), f"{self.name}\0{t}".encode("utf-8", "surrogateescape"), hashlib.sha256).digest())
        for n, thing in enumerate(order, 1):
            group, _, notes = self.placed[thing]
            if group not in CLEAN or any(against for _, against in notes):
                yield n, group, ", ".join(text for text, _ in notes)


def every(parts):
    """What the log says of a thing with several parts, which must all be in it."""
    parts = list(parts)
    if any(UNREAD in p for p in parts):
        return {UNREAD}
    return set() if not parts or not all(parts) else {LOGGED} if all(LOGGED in p for p in parts) else {NEAR}


# --- The deletion log ---------------------------------------------------------

LOG_KEY = re.compile(r"(erase|github-disconnect)/([0-9]{13})/([A-Za-z0-9._:-]+)/([A-Za-z0-9._:-]+)")


class Span:
    """What the log says of one store: an entry counts when its time is surely after the
    first save of anything and before this store's second save began."""

    def __init__(self, before, first, second, after):
        self.start, self.end = before - CLOCK_MARGIN_MS, after + CLOCK_MARGIN_MS
        self.sure = first + CLOCK_MARGIN_MS, second - CLOCK_MARGIN_MS

    def last(self, times):
        return max((t for t in times if self.sure[0] <= t <= self.sure[1]), default=None)

    def of(self, times):
        if self.last(times) is not None:
            return {LOGGED}
        return {NEAR} if any(self.start <= t <= self.end for t in times) else set()


class DeletionLog:
    """Every entry, with its time. One entry of another form spoils the log, and it must
    reach over the whole time asked about."""

    def __init__(self, entries, start, end, now):
        if not isinstance(entries, list) or start < now - LOG_KEEPS_MS or end > now - LOG_LAG_MS:
            raise Unreadable
        self.erased, self.disconnected = defaultdict(list), defaultdict(list)  # (tenant, seat) -> times
        for entry in entries:
            m = LOG_KEY.fullmatch(entry["name"]) if isinstance(entry, dict) and isinstance(entry.get("name"), str) else None
            if not m:
                raise Unreadable
            (self.erased if m[1] == "erase" else self.disconnected)[m[3], m[4]].append(int(m[2]))

    def seat(self, seat, github=False):
        return self.erased.get(seat, []) + (self.disconnected.get(seat, []) if github else [])

    def tenant(self, tenant):
        return [t for (of, _), times in self.erased.items() if of == tenant for t in times]


# --- Runs ---------------------------------------------------------------------


def text(value):
    """DesktopStepMailbox.ExtractString."""
    return value if value is None or isinstance(value, str) else json.dumps(value)


INT64 = 2 ** 63 - 1
LAST_MS = 253_402_300_799_999  # DateTimeOffset.MaxValue
KINDS_OF_STEP = {"execute", "spawn_request", "await_children", "await_human", "retry_wait",
                 "complete", "not_delivered", "escalate", "halt"}  # DesktopDirectiveKinds


def whole(value):
    """A time the cell wrote as plain digits; None without one."""
    s = text(value)
    if s is None or s == "":
        return None
    if not re.fullmatch(r"[0-9]{1,18}", s) or int(s) > LAST_MS:
        raise Unreadable
    return int(s)


def no_constant(_):
    raise Unreadable  # NaN and Infinity: not JSON for the cell


# The other fields of DesktopStepDirective: one of another type breaks the entry for the cell.
NEVER_NULL = {"awaitall", "subflow", "answerstayslocal", "allowautoanswer", "replayending"}
FIELDS = {name: made for made, names in {
    bool: "awaitall subflow answerstayslocal allowautoanswer replayending counttargets assumed",
    str: "foreachjson outputjson flowoutcome waitid waitkind waitreasoncode question actionkey assumptionreason assumptionsjson "
         "nextworkflowid nextflowid codingresultjson deferraljson childdeferralsjson reasoncode message",
    list: "childrequests childinstanceids options questions openactions",
    tuple: "document fix regressiontest",
}.items() for name in names.split()}
NUMBERS = {"retryattempt": (-2 ** 31, 2 ** 31 - 1), "retrymaxattempts": (-2 ** 31, 2 ** 31 - 1), "pollintervalms": (0, LAST_MS)}


class Directive:
    """The mailbox entry, as DesktopStepMailbox.Read has it: names in any case, whole numbers
    also as text. The cell takes a broken one for none. Here it is unreadable: "no wait" must be sure."""

    def __init__(self, source):
        if not isinstance(source, str):
            raise Unreadable
        pairs = json.loads(source, object_pairs_hook=tuple, parse_constant=no_constant)
        # An object is a tuple here, and a list a list.
        if not isinstance(pairs, tuple) or not all(name.isascii() for name, _ in pairs):
            raise Unreadable
        self.fields = {name.lower(): value for name, value in pairs}
        if len(self.fields) != len(pairs):
            raise Unreadable
        self.kind, self.step, self.bookmark = self.string("kind"), self.string("stepjson"), self.string("bookmarkid")
        if self.kind not in KINDS_OF_STEP or self.string("stageid") is None:
            raise Unreadable
        for name, value in self.fields.items():
            if name in FIELDS and not (value is None and name not in NEVER_NULL or isinstance(value, FIELDS[name])):
                raise Unreadable
        for name, limits in NUMBERS.items():
            n = self.time(name)
            if n is not None and not limits[0] <= n <= limits[1]:
                raise Unreadable
        self.sent, self.retry, self.expires = self.time("sentatms"), self.time("retryatms"), self.time("expiresatms")

    def string(self, name):
        value = self.fields.get(name)
        if value is not None and not isinstance(value, str):
            raise Unreadable
        return value

    def time(self, name):
        value = self.fields.get(name)
        if isinstance(value, str) and re.fullmatch(r"-?[0-9]{1,18}", value):
            value = int(value)
        if value is None:
            return None
        if type(value) is not int or abs(value) > LAST_MS:
            raise Unreadable
        return value


def checks_wait_ends(d):
    """ChecksWaitOf: a step that waits for the checks of a pull request. Here names have one case."""
    if d.step is None or "forge.pr.checks.wait" not in d.step:
        return None
    step = json.loads(d.step, parse_constant=no_constant)
    if not isinstance(step, dict):
        raise Unreadable
    calls = step.get("exact_calls", [])
    if not isinstance(calls, list) or not all(isinstance(c, dict) for c in calls):
        raise Unreadable
    for call in calls:
        if call.get("action") == "forge.pr.checks.wait":
            given = call.get("params", {})
            if not isinstance(given, dict):
                raise Unreadable
            if "deadline_minutes" not in given:
                return FOREVER
            minutes = given["deadline_minutes"]
            if type(minutes) is not int:
                raise Unreadable
            if d.sent is None or not -2 ** 31 <= minutes < 2 ** 31:
                return FOREVER
            ends = d.sent + minutes * 60_000
            if not 0 <= ends <= LAST_MS:
                raise Unreadable  # no date
            return ends
    return None


def wait_ends(status, props):
    """OpenWaitEndsAt: until when a run may wait; FOREVER without a deadline; None at no such wait."""
    source = props.get(PROP + "Directive")
    if status != "Running" or source is None or isinstance(source, str) and not source.strip():
        return None
    d = Directive(source)
    if d.kind == "await_human":
        return FOREVER if d.expires is None else None
    if d.kind == "retry_wait":
        return d.retry if d.retry is not None and d.retry > 0 else FOREVER
    if d.kind != "execute":
        return None
    since = (text(props.get(PROP + "StepWait")) or "").split("|")
    if d.bookmark is not None and len(since) == 2 and since[0] == d.bookmark:
        if whole(since[1]) is None:
            raise Unreadable
        return FOREVER
    return checks_wait_ends(d)


class Instance:
    def __init__(self, row, pool, end):
        self.id, self.parent = row["id"], row["parent"] or None
        self.running = row["status"] == "Running"
        self.created, self.updated = int(row["created"]), int(row["updated"])
        self.seat = self.ends = self.answered = None
        self.engine = 0
        self.readable = self.brain = False
        try:
            state = json.loads(row["data"])
            props = state["properties"]
            # The cell asks the state whether it runs, and here the row says so. They must agree.
            said = state["status"]
            said = said.lower() if isinstance(said, str) else {0: "running", 1: "finished"}[said]
            if row["status"] not in ("Running", "Finished") or said != row["status"].lower():
                raise Unreadable
            self.brain = bool(text(props.get(PROP + "TenantId"))) and text(props.get(PROP + "Pool")) == pool
            self.seat = (text(props.get(PROP + "TenantId")), text(props.get(PROP + "SeatId")))
            self.engine = whole(props.get(PROP + "RequiresEngine")) or 0
            self.ends = wait_ends(row["status"], props)
            self.answered = whole(props.get(PROP + "AnsweredAt"))
            # Nothing in a backup is from after it.
            self.readable = 0 < self.created <= self.updated + CLOCK_MARGIN_MS and max(self.updated, self.answered or 0) <= end
        except (ValueError, KeyError, TypeError, AttributeError, RecursionError, Unreadable):
            pass


def group(instances):
    """(instances by the root of their run, the roots that are in a circle of parents).
    A parent that is gone still names the run."""
    runs, circles = defaultdict(list), set()
    for i in instances.values():
        root, seen = i.id, []
        while root in instances and instances[root].parent and root not in seen:
            seen.append(root)
            root = instances[root].parent
        if root in seen:
            root = min(seen[seen.index(root):])
            circles.add(root)
        runs[root].append(i)
    return runs, circles


def waits(root, run):
    """Whether somebody can still answer a wait without a deadline: the cell keeps such a run."""
    byid = {i.id: i for i in run}

    def reachable(i):
        while i.id != root:
            i = byid.get(i.parent)
            if i is None or not i.running:
                return False
        return True
    return any(i.ends == FOREVER and reachable(i) for i in run)


def expired(run, at):
    """DesktopRunRetention.IsExpired at a time, for a run without such a wait."""
    # A wait nobody can reach says nothing about the time either: the cell leaves its answer out too.
    answered = max((max(i.ends or 0, i.answered or 0) for i in run if i.ends != FOREVER), default=0)
    return min(i.created for i in run) < at - MAX_AGE_MS and answered < at - MAX_AGE_MS \
        or max(i.updated for i in run) < at - IDLE_MS and answered < at - IDLE_MS


TOUCHED, SAME, NO_CLAIM = "claim touched after the first backup", "claim unchanged", "no claim"
WAITS, NEWER = "waits without a deadline", "needs a newer cell"
RUN_THERE, NO_RUN = "its run is still there", "belongs to no run"


class Cell:
    """One database in both backups. Its dumps were made after "taken" and before Redis was
    saved. So the start of the second one is the last moment at which something in it was surely
    gone, and what came up to the save of Redis may have been before the dump or after it."""

    def __init__(self, first, second, pool, log):
        self.first, self.second, self.pool, self.log = first.taken, second.taken, pool, log
        self.after = second.saved or second.taken + DUMP_MS
        self.span = first.saved and Span(first.taken, first.saved, second.taken, self.after)
        end = (first.saved or first.taken + DUMP_MS) + CLOCK_MARGIN_MS
        self.instances = {r["id"]: Instance(r, pool, end) for r in first.instances[pool]}
        later = {r["id"]: r["parent"] or None for r in second.instances[pool]}
        before, after = first.rows[pool], second.rows[pool]
        self.later = later
        self.claims = None
        if CLAIMS in first.tables[pool] and CLAIMS in second.tables[pool]:
            self.claims = tuple({r["i"]: (r["a"], r["g"]) for r in rows[CLAIMS].values()} for rows in (before, after))
        # Without one of these tables nobody can say whether something of a run is left in it.
        self.whole = second.tables[pool] >= set(PARTS)
        # Everything the second backup still names: an instance, a parent of one, or the owner of a row.
        self.named = {n for pair in later.items() for n in pair} | {r["i"] for t in PARTS for r in after[t].values()}

        runs, self.circles = group(self.instances)
        root_of = {i.id: root for root, run in runs.items() for i in run}
        gone = {root: run for root, run in runs.items() if any(i.id not in later for i in run)}
        kind = Kind(f"runs, {pool}", set(runs), runs.keys() - gone.keys())
        self.kinds = [kind]
        found = {}
        for root, run in gone.items():
            found[root], notes = self.run(root, run)
            kind.add(root, found[root], *notes)
        self.gone_instances = len(self.instances.keys() - later.keys())
        # Whose these are nobody can say.
        self.strays = sum(p is not None and i not in self.instances and p not in later and p not in root_of and p not in runs
                          for i, p in later.items())

        for table in sorted(before.keys() - {INSTANCES}):
            kind = Kind(f"{table}, {pool}", before[table].keys(), after[table].keys())
            for k in before[table].keys() - after[table].keys():
                i = before[table][k]["i"]
                root = root_of.get(i)
                if before[table][k]["k"] is None:
                    kind.add(k, {UNREAD})
                elif table == CLAIMS:
                    kind.add(k, self.claim_row(before[table][k]), *[(RUN_THERE, False)] * (i in later))
                elif root in gone:
                    kind.add(k, found[root])
                else:
                    kind.add(k, set(), (NO_RUN if root is None else RUN_THERE, False))
            self.kinds.append(kind)

    def run(self, root, run):
        """(the groups that fit a run of which something went, its notes)."""
        claims = [self.claim(i.id) for i in run]
        said = next((c for c in (SAME, NO_CLAIM, TOUCHED) if c in claims), "claims not read")
        # After seven days the claim of an instance that is gone goes too.
        notes = [(said, said != TOUCHED and (said != NO_CLAIM or self.after < self.first + CLAIM_MS))]
        found = {LEFT} if self.named & {root, *(i.id for i in run)} else set()
        late = self.claims and any(self.claims[1].get(i.id, (0, 0))[0] > self.after + CLOCK_MARGIN_MS for i in run)
        if late or not self.whole or root in self.circles or not all(i.readable for i in run) or self.log is None or self.span is None:
            return found | {UNREAD}, notes
        if not all(i.brain for i in run):
            return found, notes  # neither the sweep nor an erase takes it
        found |= every(self.span.of(self.log.seat(i.seat)) for i in run)
        if self.pool == "desktop":  # no other pool has the sweep
            if waits(root, run):
                notes.append((WAITS, False))
            elif any(i.engine > ENGINE for i in run):
                notes.append((NEWER, False))
            elif expired(run, self.second - CLOCK_MARGIN_MS):
                found.add(OLD)
            elif expired(run, self.after + CLOCK_MARGIN_MS):
                found.add(NEAR)
        # The sweep and the erase both take the claim of an instance before they delete it, and that
        # raises its number and its time. So neither of them deleted one with an unchanged claim.
        if said == SAME and found & CLEAN:
            found.add(AGAINST)
        return found, notes

    def claim(self, i):
        if self.claims is None:
            return None
        before, after = (claims.get(i) for claims in self.claims)
        if after is None:
            return NO_CLAIM
        if after[0] <= self.first - CLOCK_MARGIN_MS or before and after[1] <= before[1]:
            return SAME
        return TOUCHED

    def claim_row(self, row):
        """A claim goes seven days after its time, once its instance is gone. The delete of an instance
        of the first backup came after that backup and set a time that nobody knows now."""
        if row["i"] in self.later or row["i"] in self.instances:
            return set()
        at = row["a"] + CLAIM_MS
        return {OLD} if at < self.second - CLOCK_MARGIN_MS else {NEAR} if at < self.after + CLOCK_MARGIN_MS else set()


# --- Redis --------------------------------------------------------------------

PREFIX = os.environ.get("COUNT_PREFIX", "tamma:brain:v1")  # compare-backups.sh checks it and gives both readers the same
ID, HEX = r"[A-Za-z0-9._:-]+", r"[0-9a-f]"
SEAT = rf"\{{(?P<tenant>{ID})/(?P<seat>{ID})\}}"
SCOPE = rf"\{{(?P<scope>{HEX}{{32}})\}}"
INST = r"\{(?P<inst>[0-9]+)\}"
# The same kinds as in count-stores.sh.
SHAPES = {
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
}
KINDS = {k: re.compile(re.escape(PREFIX) + ":" + v) for k, v in SHAPES.items()}
# A key like ours that is not under the prefix: it could be ours.
ELSEWHERE = re.compile("(?:.*:)?(?:" + "|".join(re.sub(r"\?P<\w+>", "", v) for v in SHAPES.values()) + ")", re.S)


# Redis's type of each kind, from the same two lists.
TYPES = {k: t for t, kinds in {
    "string": "dpop idem term hwm pos head pin cells-ver gh-delivery gh-state gh-pending gh-seat-seq gh-seat-gap gh-seat-pushed",
    "hash": "dev-active cell-count cells-map gh-inst-links gh-inst-seen",
    "set": "dev-revoked gh-inst-allow gh-inst-repos gh-seat-links gh-tenant-insts",
    "zset": "gh-inst-repo gh-seat-binds",
    "list": "gh-seat-queue",
}.items() for k in kinds.split()}


def kind_of(name):
    """(kind, its parts). A name of another form is "other"."""
    for kind, form in KINDS.items():
        if m := form.fullmatch(name):
            return kind, m.groupdict()
    return "other-prefix" if ELSEWHERE.fullmatch(name) else "other", {}


def devices(keys):
    """((tenant, seat), device) of every active device."""
    return {((at["tenant"], at["seat"]), d) for name, key in keys.items()
            for kind, at in [kind_of(name)] if kind == "dev-active" for d in key["fields"]}


# What an erase or a disconnect deletes of a seat. The mark of a push only ever expires.
SEAT_KEYS = {"gh-seat-binds", "gh-seat-links", "gh-seat-queue", "gh-seat-seq", "gh-seat-gap"}


class Redis:
    """The keys in both backups. Each is {"k": name, "t": type, "e": expiry in ms or -1, ...}."""

    def __init__(self, first, second, log):
        self.at, self.log = second.saved, log
        self.span = Span(first.taken, first.saved, second.saved, second.saved)
        self.before, self.after = first.keys, second.keys
        was, now = devices(self.before), devices(self.after)
        kind = Kind("devices", was, now)
        for seat, d in was - now:
            dead = d in self.revoked(seat).get("members", [])
            kind.add(f"{'/'.join(seat)}/{d}", self.seat(seat, d), ("revoked in the second backup" if dead else "not revoked in the second backup", False))
        names = defaultdict(lambda: (set(), set()))
        for side, keys in enumerate((self.before, self.after)):
            for name in keys:
                names[kind_of(name)[0]][side].add(name)
        self.kinds = [kind]
        for name, (was, now) in sorted(names.items()):
            # A seat is there as long as its key of active devices.
            kind = Kind("seats" if name == "dev-active" else f"keys {name}", was, now)
            for k in was - now:
                kind.add(k, self.key(k), *self.end_record(k))
            self.kinds.append(kind)
        # Nothing went here, but an erased seat gets no device while its mark is there.
        self.still_active = sum(AGAINST in self.seat(seat) for seat in {s for s, _ in devices(self.after)})

    @staticmethod
    def active(seat):
        return "%s:dev:{%s/%s}:active" % (PREFIX, *seat)

    def revoked(self, seat):
        return self.after.get("%s:dev:{%s/%s}:revoked" % (PREFIX, *seat), {})

    def end_record(self, name):
        """The gateway writes one when it deletes a run's position, but not each time."""
        kind, at = kind_of(name)
        if kind not in ("pos", "head"):
            return []
        end = "%s:term:{%s}" % (PREFIX, at["scope"])
        return [("no end record" if end not in self.after else "end record in both backups" if end in self.before
                 else "end record only in the second backup", False)]

    def logged(self, times):
        return {UNREAD} if self.log is None else self.span.of(times(self.log))

    def seat(self, seat, device=None):
        """What an erase of the seat says. For 65 minutes after it the mark and every device are in the
        set of revoked ones, and no device is active."""
        found = self.logged(lambda log: log.seat(seat))
        if LOGGED in found:
            left = self.span.last(self.log.seat(seat)) + GRACE_MS - self.at
            dead = self.revoked(seat)
            fits = {ERASED, device or ERASED} <= set(dead.get("members", [])) and dead["e"] >= self.at and self.active(seat) not in self.after
            if not fits and left >= -CLOCK_MARGIN_MS:
                found.add(AGAINST if left > CLOCK_MARGIN_MS else NEAR)
        return found

    def key(self, name):
        """The groups that fit a key that went."""
        kind, at = kind_of(name)
        key = self.before[name]
        if kind == "other-prefix":
            return {UNREAD}
        ends = [key["e"]] if key["e"] >= 0 else []
        if TYPES.get(kind) == "zset":
            ends.append(float(key["score"]))  # its members carry the expiry
        found = {EXPIRED if e <= self.at - CLOCK_MARGIN_MS else NEAR for e in ends if e <= self.at + CLOCK_MARGIN_MS}
        seat = (at.get("tenant"), at.get("seat"))
        if kind == "dev-active":
            found = found.union(*(self.seat(seat, d) for d in key["fields"]))
        elif kind == "dev-revoked":
            found |= self.seat(seat)
        elif kind == "pin":
            found |= self.logged(lambda log: log.tenant(at["tenant"]))
        elif kind in SEAT_KEYS:
            found |= self.logged(lambda log: log.seat(seat, github=True))
        return found


# --- Reading the folder ---------------------------------------------------------

COUNT = re.compile(r"(table (?:desktop|saas) [A-Za-z0-9_]+\.[A-Za-z0-9_]+"
                   r"|keys [a-z-]+ (?:expiry|none)|devices) ([0-9]{1,15})")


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
                if m[1] in found:
                    return
                found[m[1]] = int(m[2])
            elif m := re.fullmatch(r"(ok|failed) (desktop|saas|redis)", line):
                if m[1] == "ok" and (m[2] != "redis" or "devices" in found):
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
        self.instances, self.rows, self.tables, self.keys = {}, {}, {}, None
        self.taken = None
        try:
            taken = json.loads((folder / "manifest.json").read_text())["taken_at_ms"]
            self.taken = taken if type(taken) is int and 1e12 <= taken < 1e13 else None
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
        made = Counter()
        for r in lines_of(folder / f"{pool}.rows"):
            if r["t"] == CLAIMS and not type(r["a"]) is type(r["g"]) is int:
                raise Unreadable
            # Rows without a primary key cannot be told apart: each is one of this backup only.
            k = f"{folder.name} {sum(made.values())}" if r["k"] is None else r["k"]
            if k in rows[r["t"]]:
                raise Unreadable
            rows[r["t"]][k] = r
            made[f"table {pool} {r['t']}"] += 1
        counted = {k: n for k, n in self.counts.parts[pool].items() if n}
        instances = lines_of(folder / f"{pool}.instances")
        # The same instances in both exports, not only as many.
        if made != Counter(counted) or sorted(json.dumps([i["id"]]) for i in instances) != sorted(json.dumps(json.loads(k)) for k in rows[INSTANCES]) \
                or f"table {pool} {INSTANCES}" not in self.counts.parts[pool]:
            raise Unreadable
        self.instances[pool], self.rows[pool] = instances, rows
        self.tables[pool] = {k.split(" ")[2] for k in self.counts.parts[pool]}

    def read_keys(self, folder):
        exported = lines_of(folder / "redis.keys")
        keys = {k["k"]: k for k in exported}
        # As many as the file has, by the word of the program that checks it.
        if not len(keys) == len(exported) == int((folder / "redis.total").read_text()):
            raise Unreadable
        for name, key in keys.items():
            self.check_key(kind_of(name)[0], key)
        made = Counter(f"keys {kind_of(n)[0]} {'none' if k['e'] < 0 else 'expiry'}" for n, k in keys.items())
        made["devices"] = len(devices(keys))
        # Two programs named the kinds and counted; they must agree.
        if made != +Counter(self.counts.parts["redis"]):
            raise Unreadable
        return keys

    @staticmethod
    def check_key(kind, key):
        texts = {"hash": "fields", "set": "members"}.get(key["t"])
        listed = key[texts] if texts else ["-"]
        if type(key["e"]) is not int or key["e"] < -1 or TYPES.get(kind, key["t"]) != key["t"] \
                or not isinstance(listed, list) or not listed or not all(isinstance(x, str) for x in listed) \
                or len(set(listed)) != len(listed) or key["t"] == "zset" and not math.isfinite(float(key["score"])):
            raise Unreadable


# --- The report -----------------------------------------------------------------

NOT_LOOKED_FOR = """**What this report does not look for.** "Nothing found" here never means "nothing lost".

- A value that changed in a row or key that is in both backups.
- A field or member that is missing from a key that is still there. Only devices are compared one by one.
- Something made after the first backup and gone before the second. Neither backup has it.
- Which seat made a link between a tenant and GitHub. A link that went with an erased seat is in "none of these", up to four keys each.
- Which run a key belongs to. The keys of runs, and of child runs, are counted as keys only.
- The engine's own exceptions: a run that it could not lock or did not get to, or settings other than its defaults.
- Contradictions other than two: a run that a rule or the log fits while its claim is unchanged, and an erased seat that still has a device or whose devices are not marked as erased.
- Whether an entry of the deletion log is right, and who asked for it.
- Accounts and subscriptions. They are not in these stores.
- Tables that Elsa or PostgreSQL keeps outside of the two databases, and views, indexes and settings in them.
- Between the second backup and the live stores: only the numbers are compared, so one thing lost and one new thing look like no change.

A group says which fact fits. It does not say that this is why the thing is gone."""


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


def compare(folder, now, value):
    """The report's text. The value is of this run only."""
    first, second = Backup(folder / "from"), Backup(folder / "to")
    live = Counts(folder / "live")
    ordered = None not in (first.taken, second.taken) and first.taken < second.taken \
        and (first.saved is None or first.saved < second.taken)
    log = None
    if ordered:
        try:
            log = DeletionLog(json.loads((folder / "deletion-log.json").read_text()), first.taken - CLOCK_MARGIN_MS,
                              (second.saved or second.taken + DUMP_MS) + CLOCK_MARGIN_MS, now)
        except (OSError, ValueError, TypeError, RecursionError, Unreadable):
            log = None

    kinds, beside, unread = [], [], []
    for pool in ("desktop", "saas"):
        if ordered and first.instances[pool] is not None and second.instances[pool] is not None:
            cell = Cell(first, second, pool, log)
            kinds += cell.kinds
            beside += [(f"workflow instances that went, {pool}", cell.gone_instances),
                       (f"new instances whose parent is in neither backup, {pool}", cell.strays)]
        else:
            unread.append(f"database {pool}")
    if ordered and first.keys is not None and second.keys is not None:
        redis = Redis(first, second, log)
        kinds += redis.kinds
        beside.append(("erased seats that still have a device", redis.still_active))
    else:
        unread.append("Redis")

    out = ["# Two backups compared", "", NOT_LOOKED_FOR, ""]
    table(out, ["", "first", "second"], [
        ("taken", when(first.taken), when(second.taken)), ("Redis saved", when(first.saved), when(second.saved))])
    out += [f"Deletion log: {'read' if log else 'could not be read, or does not reach over both times'}.", "",
            f"Not read, so nothing of it is counted below: {', '.join(unread) or 'nothing'}.", "",
            f"Live counts: {'finished' if len(live.parts) == 3 else 'not finished'}.", "",
            "## What went", "",
            "Everything that is in the first backup and not in the second, each thing once, in the first group that fits. "
            "A run went when one of its instances did. A row counts in the group of its run. "
            "\"Old enough\" is 46 hours idle or 166 hours old for a run, seven days for a claim. "
            f"\"Too close to tell\" is less than {CLOCK_MARGIN_MS // 60_000} minutes from a backup, or while it was made. "
            "\"Two reasons\" is how many in a group from the log, the expiry or the rule had a second of these three.", ""]
    if ordered and second.taken - first.taken > IDLE_MS:
        out += ["The two backups are further apart than 46 hours. So every Desktop run of the first one that did not wait "
                "is old enough by the rule.", ""]
    table(out, ["kind", "first", "second", "went", *GROUPS, "two reasons"], [
        (k.name, k.was, k.now, k.went, *(k.groups()[g] for g in GROUPS), sum(twice for _, twice, _ in k.placed.values())) for k in kinds])
    wrong = [k.name for k in kinds if not k.adds_up()]
    out += [f"**The numbers don't add up** for: {', '.join(wrong)}." if wrong else "The groups of each kind add up to what went.", ""]

    out += ["## Beside the groups", "", "Other facts about the same things. They did not decide the group, except that an "
            "unchanged claim is a contradiction to the log and to the rule.", ""]
    notes = Counter((k.name, group, text) for k in kinds for group, _, said in k.placed.values() for text, _ in said)
    table(out, ["kind", "group", "fact", "count"], [(*of, n) for of, n in sorted(notes.items())])
    table(out, ["also", "count"], beside)

    out += ["## Look at this", "", "Everything that is not in the log, expired or old enough, and what is but has a fact that speaks against it.", ""]
    table(out, ["kind", "number", "group", "facts"], [(k.name, *line) for k in kinds for line in k.look(value)])
    out += ["The numbers are of this report only. To find a thing again, somebody who can open the backups has to read both "
            "once more. The things of one kind that went, all groups together, are sorted by HMAC-SHA256 and numbered from 1. "
            f"The key of the HMAC is the text `{value}`. The message is the kind as written above, a zero byte, and the id: of a run "
            "its root instance, of a row its primary key as a JSON list of texts, of a seat or a key its full name in Redis, "
            "of a device tenant/seat/device.", ""]

    out += ["## All counts", ""]
    for part in ("desktop", "saas", "redis"):
        a, b, c = (counts.parts.get(part) for counts in (first.counts, second.counts, live))
        if part == "redis":
            a, b = (counts if backup.keys is not None else None for counts, backup in ((a, first), (b, second)))
        out += [f"### {part}", ""]
        counted(out, a, b, ["first", "second"])
        out += [f"The live stores beside the second backup, read at {when(live.time)}:", ""]
        counted(out, b, c, ["second", "live"])
    return "\n".join(out)


def main():
    folder, report = Path(sys.argv[1]), Path(sys.argv[2])
    if not re.fullmatch(r"[A-Za-z0-9._:-]{1,64}", PREFIX):
        raise Unreadable
    report.write_text(compare(folder, int(datetime.now(timezone.utc).timestamp() * 1000), secrets.token_hex(16)) + "\n", "utf-8")
    print("The answers are in the report.")


if __name__ == "__main__":
    try:
        main()
    except BaseException:  # a signal too; its text could quote data
        print("::error::The comparison could not be made.")
        sys.exit(1)
