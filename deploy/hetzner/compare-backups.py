#!/usr/bin/env python3
"""Compares two nightly backups: what is in the first and not in the second, and
which rule explains it. compare-backups.sh reads the stores and calls this:

    python3 -I compare-backups.py <folder> <report file>

Standard output is public: one fixed sentence, the same whatever was found. The
report file has a word per check, "covered", "not covered" or "could not tell", and
the counts (still no id); the caller encrypts it.

"Covered" needs proof. Whatever could not be read, or is too close to call, makes its
check "could not tell". What contradicts itself is "not covered".

The rules are those of tamma's DesktopCellRetentionService.cs, BrainCellSeatEraser.cs and
ElsaBrainCellBridgeService.OpenWaitEndsAt, at a9aad36f (7b9904a1 has the same), and of
the gateway's scripts.rs and github.rs here.
"""

import json
import math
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
GRACE_MS = 65 * 60_000  # auth.rs SEAT_ERASE_GRACE_MS: so long an erased seat keeps its tombstones
ENGINE = 29  # BrainEngine.ApiVersion: a run that needs a newer cell is left alone
DUMP_MS = 2 * HOUR  # Redis is saved last; a later time is not of this backup
# So far apart two clocks, or an act and the time noted for it, can be. Nearer than this
# to a save, it cannot be told on which side of it something was.
CLOCK_MARGIN_MS = 5 * 60_000

INSTANCES = "Elsa.WorkflowInstances"
DEFINITIONS = "Elsa.WorkflowDefinitions"
CLAIMS = "Elsa.tamma_brain_run_claims"
PROP = "Tamma:BrainCell:"
ERASED = "!erased"  # what an erase adds to a seat's tombstones
FOREVER = float("inf")

# Why something is gone. The first group is an explanation, the second is not, and
# the third says that it could not be found out.
IDLE, OLD, LOGGED = "idle past the limit", "older than the hard age", "in the deletion log"
EXPIRED, ENDED, OLD_CLAIM = "expired", "its run ended", "old claim record"
COVERED = {IDLE, OLD, LOGGED, EXPIRED, ENDED, OLD_CLAIM}

WAITS, PART, NONE = "waits without a deadline", "part of the run is still there", "none"
CLAIM_AGAINST = "its claim says otherwise"
LOG_AGAINST = "in the deletion log, but the seat's devices say otherwise"
EARLY_CLAIM = "a claim record that went too early"
REVOKED, NO_RUN = "device revoked, not in the deletion log", "belongs to no run"
UNCOVERED = {WAITS, PART, NONE, CLAIM_AGAINST, LOG_AGAINST, EARLY_CLAIM, REVOKED, NO_RUN}

UNREAD, NEAR = "could not be read", "too close to a backup to tell"
NO_CLAIM, NO_END = "no claim to check it by", "no record of its end"
NO_OWNER, NEWER, RUN_THERE = "its owner is not known", "needs a newer cell", "its run is still there"
STRAY = "a new part of some run has no parent"
UNKNOWN = {UNREAD, NEAR, NO_CLAIM, NO_END, NO_OWNER, NEWER, RUN_THERE, STRAY}


class Unreadable(Exception):
    """A file, a log or a rule that could not be read. Its text is never shown."""


def word(classes):
    """The word for a Counter of classes, or for None: not read."""
    if classes is None:
        return "could not tell"
    found = {c for c, n in classes.items() if n}
    if found & UNCOVERED:
        return "not covered"
    return "covered" if found <= COVERED else "could not tell"


def best(classes):
    """Of several possible explanations of one thing: one that holds, else one that may."""
    found = set(classes)
    return min(found - {NONE}, key=lambda c: (0 if c in COVERED else 2 if c in UNCOVERED else 1, c), default=NONE)


def worst(classes):
    """Of the parts of one thing, which all need an explanation."""
    found = set(classes)
    return min(found, key=lambda c: (0 if c in UNCOVERED else 2 if c in COVERED else 1, c), default=UNREAD)


# --- The deletion log ---------------------------------------------------------

LOG_KEY = re.compile(r"(erase|github-disconnect)/([0-9]{13})/([A-Za-z0-9._:-]+)/([A-Za-z0-9._:-]+)")


class Span:
    """What an entry's time says of one store: "in the deletion log" when it is surely after
    the first save of anything and before this store's second save began."""

    def __init__(self, before, first, second, after):
        self.start, self.end = before - CLOCK_MARGIN_MS, after + CLOCK_MARGIN_MS
        self.sure = first + CLOCK_MARGIN_MS, second - CLOCK_MARGIN_MS

    def of(self, times):
        """(class, the last time it goes by)."""
        sure = [t for t in times if self.sure[0] <= t <= self.sure[1]]
        near = [t for t in times if self.start <= t <= self.end]
        return (LOGGED, max(sure)) if sure else (NEAR, max(near)) if near else (NONE, None)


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


class Directive:
    """The mailbox entry, as DesktopStepMailbox.Read has it: names in any case, whole numbers
    also as text. The cell takes a broken one for none. Here it is unreadable: "no wait" must be sure."""

    def __init__(self, source):
        if not isinstance(source, str):
            raise Unreadable
        pairs = json.loads(source, object_pairs_hook=lambda p: p, parse_constant=no_constant)
        # An empty list and an empty object are the same here, and neither has a kind.
        if not isinstance(pairs, list) or not all(isinstance(p, tuple) and p[0].isascii() for p in pairs):
            raise Unreadable
        self.fields = {name.lower(): value for name, value in pairs}
        if len(self.fields) != len(pairs):
            raise Unreadable
        self.kind, self.step, self.bookmark = self.string("kind"), self.string("stepjson"), self.string("bookmarkid")
        if self.kind not in KINDS_OF_STEP or self.string("stageid") is None:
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
            return FOREVER if d.sent is None or not -2 ** 31 <= minutes < 2 ** 31 else d.sent + minutes * 60_000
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
    def __init__(self, row, pool):
        self.id, self.parent = row["id"], row["parent"] or None
        self.running = row["status"] == "Running"
        self.created, self.updated = int(row["created"]), int(row["updated"])
        self.seat = self.ends = self.answered = None
        self.engine = 0
        self.readable = self.brain = False
        try:
            state = json.loads(row["data"])
            props = state["properties"]
            # The cell asks the state whether it runs, and here the row says so.
            said = state.get("status")
            if isinstance(said, str) and said.lower() != row["status"].lower():
                raise Unreadable
            self.brain = bool(text(props.get(PROP + "TenantId"))) and text(props.get(PROP + "Pool")) == pool
            self.seat = (text(props.get(PROP + "TenantId")), text(props.get(PROP + "SeatId")))
            self.engine = whole(props.get(PROP + "RequiresEngine")) or 0
            self.ends = wait_ends(row["status"], props)
            self.answered = whole(props.get(PROP + "AnsweredAt"))
            self.readable = True
        except (ValueError, KeyError, TypeError, AttributeError, RecursionError, Unreadable):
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
        return NONE  # the cell only sweeps runs of its own pool
    if any(i.ends == FOREVER and reachable(i) for i in run):
        return WAITS
    # Such a wait says nothing about the time either: the cell leaves its answer out too.
    answered = max((max(i.ends or 0, i.answered or 0) for i in run if i.ends != FOREVER), default=0)
    if min(i.created for i in run) < at - MAX_AGE_MS and answered < at - MAX_AGE_MS:
        return OLD
    if max(i.updated for i in run) < at - IDLE_MS and answered < at - IDLE_MS:
        return IDLE
    return NONE


class Cell:
    """One database in both backups. Its dumps were made after "taken" and before Redis was
    saved. So the start of the second one is the last moment at which something in it was surely
    gone, and what came up to the save of Redis may have been before the dump or after it."""

    def __init__(self, first, second, pool, log):
        self.first, self.second, self.pool, self.log = first.taken, second.taken, pool, log
        self.after = second.saved or second.taken + DUMP_MS
        self.span = first.saved and Span(first.taken, first.saved, second.taken, self.after)
        self.instances = {r["id"]: Instance(r, pool) for r in first.instances[pool]}
        self.later = {r["id"]: Instance(r, pool) for r in second.instances[pool]}
        before, after = first.rows[pool], second.rows[pool]
        self.claims = None
        if CLAIMS in first.tables[pool] and CLAIMS in second.tables[pool]:
            self.claims = tuple({r["i"]: r["a"] for r in rows[CLAIMS].values()} for rows in (before, after))
        self.gone = {}  # root -> class
        self.root = {}
        runs = group(self.instances)
        for root, run in runs.items():
            for i in run:
                self.root[i.id] = root
        left = self.runs_left(set(runs))
        # Nobody can say whose these are. Who deletes a run deletes all of it.
        self.strays = any(i.parent and i.id not in self.instances and i.parent not in self.root and i.parent not in runs
                          and i.parent not in self.later for i in self.later.values())
        for root, run in runs.items():
            if any(i.id not in self.later for i in run):
                self.gone[root] = PART if root in left else self.run_class(root, run)
        self.classes = Counter(self.gone.values())
        self.gone_instances = sum(i not in self.later for i in self.instances)

        self.definitions = tuple(
            len(s) for s in (before[DEFINITIONS], after[DEFINITIONS],
                             before[DEFINITIONS].keys() - after[DEFINITIONS].keys(),
                             after[DEFINITIONS].keys() - before[DEFINITIONS].keys()))
        self.rows = {}
        for table in sorted(before.keys() - {INSTANCES, DEFINITIONS}):
            row_class = self.claim_row_class if table == CLAIMS else self.row_class
            self.rows[table] = Counter(row_class(before[table][k]) for k in before[table].keys() - after[table].keys())
        for t, n in first.unkeyed[pool].items():
            self.rows[t] = Counter({UNREAD: n})
        self.other = sum(self.rows.values(), Counter())

    def runs_left(self, roots):
        """Runs of the first backup of which the second has anything: an instance that was there, or a new
        one below one that was. A chain of new ones ends at such a one, or at a parent that no backup has."""
        names = {name for i in self.later.values() for name in (i.id, i.parent)}
        return {self.root[name] for name in names & self.root.keys()} | names & roots

    def run_class(self, root, run):
        """A run of which nothing is left."""
        if not all(i.readable for i in run):
            return UNREAD
        found = []
        if self.pool == "desktop":  # no other pool has the sweep
            old = lambda at: age_class(root, run, at)
            sure = old(self.second - CLOCK_MARGIN_MS)
            if sure in COVERED:
                fits = lambda at: LOGGED if old(at) in COVERED else NEAR if old(at + CLOCK_MARGIN_MS) in COVERED else CLAIM_AGAINST
                found.append(NEWER if any(i.engine > ENGINE for i in run) else self.claims_say(run, fits) or sure)
            else:
                found.append(NEAR if old(self.after + CLOCK_MARGIN_MS) in COVERED else sure)
        if self.log is None or self.span is None:
            found.append(UNREAD)
        elif all(i.brain for i in run):  # Owns(): tenant, seat and pool
            entries = [self.span.of(self.log.seat(i.seat)) for i in run]
            logged = worst(why for why, _ in entries)
            if logged == LOGGED:
                last = min(at for _, at in entries) + CLOCK_MARGIN_MS
                found.append(self.claims_say(run, lambda at: LOGGED if at <= last else CLAIM_AGAINST) or LOGGED)
            else:
                found.append(logged)
        why = best(found)
        return STRAY if self.strays and why in COVERED else why

    def claims_say(self, run, fits):
        """Whoever deletes an instance takes its claim, which sets the claim's time and makes a claim
        when there is none. Other work sets it too: a time that fits proves no delete, but one that
        does not fit, or no claim, takes the explanation away. None: every claim fits."""
        if self.claims is None:
            return UNREAD
        before, after = self.claims
        said = set()
        for i in run:
            at = after.get(i.id)
            if at is None:
                # Claims go after seven days. Until then one that was there must still be.
                early = self.after + CLOCK_MARGIN_MS < self.first + CLAIM_MS
                said.add(CLAIM_AGAINST if i.id in before and early else NO_CLAIM)
            elif at <= self.first + CLOCK_MARGIN_MS:
                said.add(CLAIM_AGAINST if at <= self.first - CLOCK_MARGIN_MS else NEAR)
            else:
                said.add(fits(at))
        why = worst(said)
        return None if why == LOGGED else why

    def row_class(self, row):
        if row["i"] in self.root:
            return self.gone.get(self.root[row["i"]], RUN_THERE)
        return NO_RUN

    def claim_row_class(self, row):
        """A claim goes seven days after its time, once its instance is gone."""
        if row["a"] is None:
            return UNREAD
        if row["i"] in self.later:
            return EARLY_CLAIM
        # The delete of an instance of the first backup came after it, and set the time.
        at = max(row["a"], self.first) if row["i"] in self.instances else row["a"]
        if at >= self.after + CLOCK_MARGIN_MS - CLAIM_MS:
            return EARLY_CLAIM
        if row["i"] in self.instances:
            return NO_CLAIM
        return OLD_CLAIM if at < self.second - CLOCK_MARGIN_MS - CLAIM_MS else NEAR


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
    return "other", {}


def devices(keys):
    """((tenant, seat), device) of every active device."""
    return {((at["tenant"], at["seat"]), d) for name, key in keys.items()
            for kind, at in [kind_of(name)] if kind == "dev-active" for d in key["fields"]}


def tenants(keys):
    return {at["tenant"] for kind, at in map(kind_of, keys) if kind == "pin"}


class Redis:
    """The keys in both backups. Each is {"k": name, "t": type, "e": expiry in ms or -1, ...}."""

    def __init__(self, first, second, log):
        self.at, self.log = second.saved, log
        self.span = Span(first.taken, first.saved, second.saved, second.saved)
        self.before, self.after = first.keys, second.keys
        self.links = {(at["tenant"], at["seat"]): set(self.before[name]["members"]) for name in self.before
                      for kind, at in [kind_of(name)] if kind == "gh-seat-links"}
        self.kinds = {}  # kind -> Counter of classes
        for name in self.before.keys() - self.after.keys():
            self.kinds.setdefault(kind_of(name)[0], Counter())[self.key_class(name)] += 1

        was, now = devices(self.before), devices(self.after)
        self.sets = {
            "seats": self.compare({s for s, _ in was}, {s for s, _ in now}, self.seat_class),
            "devices": self.compare(was, now, self.device_class),
            "tenants": self.compare(tenants(self.before), tenants(self.after), self.tenant_class),
        }
        # Nothing went here, but an erased seat has no device while its mark is there.
        for seat in {s for s, _ in now}:
            if why := self.still_active(seat):
                for classes in (self.kinds.setdefault("dev-active", Counter()), self.sets["seats"][3], self.sets["devices"][3]):
                    classes[why] += 1
        self.classes = sum(self.kinds.values(), Counter())

    @staticmethod
    def compare(was, now, class_of):
        """(count in the first, in the second, gone, their classes)."""
        return len(was), len(now), len(was - now), Counter(class_of(x) for x in was - now)

    def logged(self, times):
        return self.span.of(times)[0]

    def erased(self, seat):
        """(class by the log, whether its tombstones must still be there: True, False, or None in between)."""
        if self.log is None:
            return UNREAD, None
        why, at = self.span.of(self.log.seat(seat))
        if why != LOGGED:
            return why, None
        left = at + GRACE_MS - self.at
        return why, True if left > CLOCK_MARGIN_MS else False if left < -CLOCK_MARGIN_MS else None

    def still_active(self, seat):
        why, kept = self.erased(seat)
        return {True: LOG_AGAINST, None: NEAR, False: None}[kept] if why == LOGGED else None

    def tombstones(self, seat):
        return self.after.get("tamma:brain:v1:dev:{%s/%s}:revoked" % seat, {}).get("members", [])

    def device_class(self, device):
        seat, d = device
        dead = self.tombstones(seat)
        why, kept = self.erased(seat)
        if why == NONE:
            return REVOKED if d in dead else NONE
        if why != LOGGED or kept is False or ERASED in dead and d in dead:
            return why
        return LOG_AGAINST if kept else NEAR

    def seat_class(self, seat):
        return worst(self.device_class((seat, d)) for d in self.before["tamma:brain:v1:dev:{%s/%s}:active" % seat]["fields"])

    def tenant_class(self, tenant):
        return UNREAD if self.log is None else self.logged(self.log.tenant(tenant))

    def github_class(self, seat):
        return UNREAD if self.log is None else self.logged(self.log.seat(seat, github=True))

    def link_class(self, inst, tenant):
        """A tenant's link to an installation goes with the seat that made it."""
        owners = [self.github_class(seat) for seat, insts in self.links.items() if seat[0] == tenant and inst in insts]
        return owners[0] if len(set(owners)) == 1 else NO_OWNER

    def past(self, at):
        return EXPIRED if at <= self.at - CLOCK_MARGIN_MS else NEAR if at <= self.at + CLOCK_MARGIN_MS else NONE

    def key_class(self, name):
        kind, at = kind_of(name)
        key = self.before[name]
        by_time = self.past(key["e"]) if key["e"] >= 0 else NONE
        if TYPES.get(kind) == "zset":
            by_time = best([by_time, self.past(float(key["score"]))])  # its members carry the expiry
        return best([by_time, self.rule_class(kind, at, key)])

    def rule_class(self, kind, at, key):
        seat = (at.get("tenant"), at.get("seat"))
        if kind in ("pos", "head"):
            # Of the run's end only this record is proof: a delete in the cell leaves both where they are.
            return ENDED if "tamma:brain:v1:term:{%s}" % at["scope"] in self.after else NO_END
        if kind == "dev-active":
            return self.seat_class(seat)
        if kind == "dev-revoked":
            why, kept = self.erased(seat)
            return why if why != LOGGED else {True: LOG_AGAINST, None: NEAR, False: LOGGED}[kept]
        if kind == "pin":
            return self.tenant_class(at["tenant"])
        if kind.startswith("gh-seat-"):
            return self.github_class(seat)
        if kind == "gh-inst-allow":
            return self.link_class(at["inst"], at["tenant"])
        if kind == "gh-tenant-insts":
            return worst(self.link_class(inst, at["tenant"]) for inst in key["members"])
        if kind in ("gh-inst-links", "gh-inst-seen"):
            return worst(self.link_class(at["inst"], tenant) for tenant in key["fields"])
        if kind == "gh-inst-repo":
            return NO_OWNER  # a binding that had time left; whose is not read
        if kind == "gh-inst-repos":
            # The list goes with the last binding of its last repo.
            names = ["tamma:brain:v1:gh:inst:{%s}:repo:%s" % (at["inst"], repo) for repo in key["members"]]
            return worst(NO_OWNER if n not in self.before else NONE if n in self.after else self.key_class(n) for n in names)
        return NONE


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
                if m[1] in found:
                    return
                found[m[1]] = int(m[2])
            elif m := re.fullmatch(r"(ok|failed) (desktop|saas|redis)", line):
                if m[1] == "ok" and (m[2] != "redis" or self.can_be(found)):
                    parts[m[2]] = found
                found = {}
            else:
                return
        self.parts = parts

    @staticmethod
    def can_be(found):
        """An active hash is a seat, with a device or more. A tenant has a pin, or one in each pool."""
        of = lambda kind: sum(n for k, n in found.items() if k.startswith(f"keys {kind} "))
        seats, devices, tenants = (found.get(f"set {name}") for name in ("seats", "devices", "tenants"))
        return None not in (seats, devices, tenants) and seats == of("dev-active") and devices >= seats \
            and (devices > 0) == (seats > 0) and tenants <= of("pin") <= 2 * tenants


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
        self.instances, self.rows, self.unkeyed, self.tables, self.keys = {}, {}, {}, {}, None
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
        was = devices(keys)
        made += Counter({"set seats": len({s for s, _ in was}), "set devices": len(was), "set tenants": len(tenants(keys))})
        # Two programs named the kinds and counted; they must agree. An "unread" key is in no export.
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
    ordered = None not in (first.taken, second.taken) and first.taken < second.taken \
        and (first.saved is None or first.saved < second.taken)
    log = None
    if ordered:
        try:
            log = DeletionLog(json.loads((folder / "deletion-log.json").read_text()), first.taken - CLOCK_MARGIN_MS,
                              (second.saved or second.taken + DUMP_MS) + CLOCK_MARGIN_MS, now)
        except (OSError, ValueError, TypeError, RecursionError, Unreadable):
            log = None

    cells = {}
    for pool in ("desktop", "saas"):
        readable = ordered and first.instances[pool] is not None and second.instances[pool] is not None
        cells[pool] = Cell(first, second, pool, log) if readable else None
    redis = None
    if ordered and first.keys is not None and second.keys is not None:
        redis = Redis(first, second, log)

    checks = []
    for pool, cell in cells.items():
        checks += [(f"runs, {pool}", word(cell and cell.classes)), (f"other rows, {pool}", word(cell and cell.other))]
    checks.append(("keys", word(redis and redis.classes)))
    for name in ("seats", "devices", "tenants"):
        checks.append((name, word(redis and redis.sets[name][3])))

    out = ["# Two backups compared", "", "Counts only.", ""]
    table(out, ["", "first", "second"], [
        ("taken", when(first.taken), when(second.taken)), ("Redis saved", when(first.saved), when(second.saved))])
    out += [f"Deletion log: {'read' if log else 'could not be read, or does not reach over both times'}.", "",
            "Limits: idle 46 hours, hard age 166 hours, both measured at the start of the second backup. What happened "
            f"less than {CLOCK_MARGIN_MS // 60_000} minutes from a backup, or while it was made, counts as \"too close to tell\".", "",
            "A run is only covered when each of its instances has a claim that was last touched at a time that fits. "
            "Other work touches a claim too, so that time is no record of a delete: \"idle\" and \"older\" say that the "
            "rule allowed the delete and that nothing speaks against it.", ""]
    if ordered and second.taken - first.taken > IDLE_MS:
        out += ["**The two backups are further apart than the idle limit.** So every Desktop run that did not wait in the "
                "first one counts as idle past the limit when it is gone. That class then says little.", ""]
    checks.append(("live counts", "finished" if len(live.parts) == 3 else "not finished"))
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
            (name, was, is_, went, c[LOGGED] if log else "could not tell")
            for name, (was, is_, went, c) in redis.sets.items()])
        out += ["Devices, by reason:", ""]
        why(out, redis.sets["devices"][3])

    out += ["## Live stores beside the second backup", "", f"Read at {when(live.time)}.", ""]
    for part in ("desktop", "saas", "redis"):
        out += [f"### {part}", ""]
        counted(out, second.counts.parts.get(part), live.parts.get(part), ["second", "live"])
    return checks, "\n".join(out)


def main():
    folder, report = Path(sys.argv[1]), Path(sys.argv[2])
    _, body = compare(folder, int(datetime.now(timezone.utc).timestamp() * 1000))
    report.write_text(body + "\n", "utf-8")
    print("The answers are in the report.")


if __name__ == "__main__":
    try:
        main()
    except BaseException:  # a signal too; its text could quote data
        print("::error::The comparison could not be made.")
        sys.exit(1)
