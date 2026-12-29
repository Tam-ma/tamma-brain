#!/usr/bin/env python3
"""Puts facts about two nightly backups side by side: what is in the first one and not in
the second. compare-backups.sh reads the stores and calls this:

    python3 -I compare-backups.py <folder> <report file>

Standard output is public: one fixed sentence. The report has counts and no id; the caller encrypts it.
"""

import json
import re
import sys
from collections import Counter
from datetime import datetime, timezone
from pathlib import Path

HOUR = 3_600_000
PREFIX = "tamma:brain:v1:"
POOLS = ("desktop", "saas")
INSTANCES, CLAIMS = "Elsa.WorkflowInstances", "Elsa.tamma_brain_run_claims"
PARTS = ("Elsa.Bookmarks", "Elsa.ActivityExecutionRecords", "Elsa.WorkflowExecutionLogRecords")
PROP = "Tamma:BrainCell:"
WAITS = {"execute", "spawn_request", "await_children", "await_human", "retry_wait",
         "complete", "not_delivered", "escalate", "halt"}  # DesktopDirectiveKinds in tamma
LOG_KEEPS_MS = (30 * 24 - 2) * HOUR  # erasure_log::RETENTION_S less COVERAGE_MARGIN_MS
LOG_LAG_MS = 5 * 60_000  # a listing can lag new entries by a minute or more
UNREAD = "could not be read"

# The kinds of key the gateway writes: crates/tamma-brain-redis/src/keys.rs and github.rs.
KINDS = """dpop:<hex> idem:{<hex>}:<op>:<n> term:{<hex>} hwm:{<hex>} pos:{<hex>} head:{<hex>}
    dev:{<tenant>/<seat>}:active dev:{<tenant>/<seat>}:revoked pin:{<pool>}:<tenant> cell_cnt:{<pool>} cells:{cells}:map cells:{cells}:ver
    gh:dlv:<hex> gh:state:<hex> gh:pending:<hex> gh:inst:{<n>}:links gh:inst:{<n>}:seen gh:inst:{<n>}:allow:<tenant> gh:inst:{<n>}:repos
    gh:inst:{<n>}:repo:<n> gh:seat:{<tenant>/<seat>}:binds gh:seat:{<tenant>/<seat>}:links gh:seat:{<tenant>/<seat>}:q
    gh:seat:{<tenant>/<seat>}:seq gh:seat:{<tenant>/<seat>}:gap gh:seat:{<tenant>/<seat>}:pushed:<hex> gh:tenant:{<tenant>}:insts""".split()
ID = "[A-Za-z0-9._:-]+"
SIGNS = {"<hex>": "[0-9a-f]+", "<n>": "[0-9]+", "<op>": "(?:start|next|respond|cancel)", "<pool>": "(?:desktop|saas)",
         "<tenant>": f"(?P<tenant>{ID})", "<seat>": f"(?P<seat>{ID})"}
FORMS = {kind: re.compile(re.sub("<[a-z]+>", lambda m: SIGNS[m[0]], kind.replace("{", r"\{").replace("}", r"\}"))) for kind in KINDS}
ACTIVE, REVOKED = "dev:{<tenant>/<seat>}:active", "dev:{<tenant>/<seat>}:revoked"

TEXT = """This report puts facts side by side. **The lines are facts. None of them says that something was right or wrong.**

Not looked at: values that changed in something that is in both backups; what was made and went between the two; other
databases; the live stores; whether an entry of the deletion log is right; which rows went from a table without a primary
key; why something went. A key that expired before the year 2000 makes Redis unreadable; it is not left out in silence.

The first table of each part has totals. The second has one line for each combination of facts among the things that went,
and its lines add up to "went". 46 hours, 166 hours and 7 days are only borders. They are counted back from the
start of the second backup. "passed" means at or before the start of the second in which that backup saved Redis, and the
deletion log counts from the start of the first backup to that moment.
A fact that could not be read says so in its own column. A table that is not there has 0 rows."""


class Unusable(Exception):
    """A file that is not whole or not of the expected form. Its text is never shown."""


def need(true):
    if not true:
        raise Unusable


def fact(read, *of):
    """What one place says. Whatever is wrong there stays in this one column."""
    try:
        return read(*of)
    except Exception:
        return UNREAD


def load(source):
    """JSON in which no name comes twice: with two, the later one would win in silence."""
    def once(pairs):
        need(len(dict(pairs)) == len(pairs))
        return dict(pairs)
    return json.loads(source, object_pairs_hook=once)


def yes(true):
    return "yes" if true else "no"


def number(value):
    need(type(value) is int)
    return value


def text(value):
    need(value is None or isinstance(value, str))
    return value


def lines_of(path):
    lines = path.read_text("utf-8", errors="surrogateescape").split("\n")
    need(lines[-2:] == ["end", ""])
    return [load(line) for line in lines[:-2]]


# --- The databases --------------------------------------------------------------


def database(path):
    """table -> {"key": whether it has a primary key, "names": whether a column names an instance, "rows": key -> row,
    or only their number without a key}. The number "n" is PostgreSQL's own, from the same snapshot."""
    tables = {}
    for line in lines_of(path):
        if "n" in line:
            need(line["t"] not in tables)
            tables[line["t"]] = line | {"rows": {}}
        else:
            rows, key = tables[line["t"]]["rows"], tuple(line["k"])
            text(line["i"])
            need(key not in rows)
            rows[key] = line
    for table in tables.values():
        need(number(table["n"]) == len(table["rows"]) or not table["key"])
        table["rows"] = table["rows"] if table["key"] else table["n"]
    return tables


def side(tables, name):
    return None if tables is None else tables.get(name, {"rows": {}})["rows"]


def since(then, at, hours, border):
    made = datetime.fromisoformat(then)
    need(made.tzinfo)
    return f"under {border}" if at - made.timestamp() * 1000 < hours * HOUR else f"{border} or more"


def waiting(props):
    source = props.get(PROP + "Directive")
    if source is None or source == "":
        return "nothing"
    directive = json.loads(source, object_pairs_hook=tuple)
    need(isinstance(directive, tuple))
    [kind] = [value for name, value in directive if name.lower() == "kind"]
    need(kind in WAITS)
    return kind


def claim(before, after, key):
    a, b = (side(t, CLAIMS).get(key) for t in (before, after))
    if a is None or b is None:
        return "none in both" if a is b else "went" if b is None else "new"
    a, b = (number(row["row"]["generation"]) for row in (a, b))
    return "same number" if a == b else "higher number" if b > a else "lower number"


def instance_facts(before, after, at, log):
    # Once for all: which instances the second backup still names.
    parts = [after[t]["rows"] for t in PARTS if t in after and after[t]["names"] and after[t]["key"]]
    named = {row["i"] for rows in parts for row in rows.values()}

    def facts(key):
        row = before[INSTANCES]["rows"][key]["row"]
        props = fact(lambda: load(row["Data"])["properties"])
        return (
            fact(lambda: {"Running": "Running", "Finished": "Finished"}[row["Status"]]),
            fact(lambda: yes(text(row["ParentWorkflowInstanceId"]))),
            fact(lambda: since(row["UpdatedAt"], at, 46, "46 h")), fact(lambda: since(row["CreatedAt"], at, 166, "166 h")),
            fact(waiting, props), fact(lambda: log(props.get(PROP + "TenantId"), props.get(PROP + "SeatId"))),
            fact(claim, before, after, key),
            "yes" if key[0] in named else "no" if len(parts) == len(PARTS) else UNREAD)
    return facts


# --- Redis and the deletion log ---------------------------------------------------


def redis(path):
    """name -> key. The number is that of redis-check-rdb."""
    total, *keys = lines_of(path)
    found = {k["k"]: k for k in keys}
    need(number(total["n"]) == len(keys) == len(found))
    # Devices under a longer prefix would be missing without a word.
    need(all(name.startswith(PREFIX) and (":dev:{" not in name or kind_of(name)[0] != "other") for name in found))
    return found


def kind_of(name):
    """(kind, tenant, seat). Without a seat in the name both are None."""
    for kind, form in FORMS.items():
        if m := form.fullmatch(name[len(PREFIX):]):
            return (kind, m["tenant"], m["seat"]) if "<seat>" in kind else (kind, None, None)
    return "other", None, None


def devices(keys):
    """(tenant, seat, device) -> the key it is a field of."""
    found = {}
    for name, key in keys.items():
        kind, tenant, seat = kind_of(name)
        if kind == ACTIVE:
            need(key["t"] == "hash" and isinstance(key["m"], list))
            found |= {(tenant, seat, device): key for device in key["m"]}
    return found


def expiry(key, saved):
    need(number(key["e"]) >= 0 or key["e"] == -1)
    return "none" if key["e"] == -1 else "passed" if key["e"] <= saved else "not passed"


def revoked(keys, tenant, seat, device):
    key = keys.get(PREFIX + REVOKED.replace("<tenant>", tenant).replace("<seat>", seat))
    if key is None:
        return "no set"
    need(key["t"] == "set" and isinstance(key["m"], list))
    return yes(device in key["m"])


ENTRY = re.compile(rf"(erase|github-disconnect)/([0-9]{{13}})/({ID})/({ID})")


def deletion_log(folder, start, end):
    """A function: what the log says of a seat. It fails when the log is not usable."""
    def read():
        listed, entries = int((folder / "deletion-log.time").read_text()), load((folder / "deletion-log.json").read_text())
        need(isinstance(entries, list) and listed >= end + LOG_LAG_MS and start >= listed - LOG_KEEPS_MS)
        found = {}
        for entry in entries:
            kind, at, *seat = ENTRY.fullmatch(entry["name"]).groups()
            if start <= int(at) <= end:
                found.setdefault(tuple(seat), set()).add(kind)
        return found
    entries = fact(read)

    def says(tenant, seat):
        need(entries != UNREAD)
        if tenant is None and seat is None:
            return "names no seat"
        need(re.fullmatch(ID, tenant) and re.fullmatch(ID, seat))
        kinds = entries.get((tenant, seat), ())
        return "yes" if "erase" in kinds else "only a GitHub disconnect" if kinds else "no"
    return says


# --- The report -----------------------------------------------------------------


def table(head, rows):
    return ["| " + " | ".join(map(str, row)) + " |" for row in (head, ["---"] * len(head), *rows)] + [""]


def section(title, labels, columns, parts):
    """parts: label -> (first, second, facts of a key). A side is a dict, a number of rows without
    a key, or None: not read."""
    totals, lines = [], Counter()
    for label, (first, second, facts) in parts.items():
        row = [UNREAD if s is None else s if type(s) is int else len(s) for s in (first, second)]
        if isinstance(first, dict) and isinstance(second, dict):
            both = len(first.keys() & second.keys())
            found = Counter((*label, *facts(key)) for key in first if key not in second)
            need(sum(found.values()) == len(first) - both)
            lines += found
            row += [both, len(first) - both, len(second) - both]
        else:
            row += ["-"] * 3
        totals.append([*label, *row])
    out = [f"## {title}", "", *table([*labels, "first backup", "second backup", "in both", "went", "new"], totals)]
    if any(type(s) is int for first, second, _ in parts.values() for s in (first, second)):
        out += ["A table without a primary key has totals only: its rows can't be matched.", ""]
    return out + (table([*labels, *columns, "count"], [(*of, n) for of, n in sorted(lines.items(), key=lambda x: (-x[1], x[0]))])
                  if lines else [])


def compare(folder):
    def time_of(name, read):
        return fact(lambda: number(read((folder / name).read_text())))
    taken = [time_of(f"{s}/manifest.json", lambda text: load(text)["taken_at_ms"]) for s in ("from", "to")]
    saved = [time_of(f"{s}/redis.time", lambda text: int(text) * 1000) for s in ("from", "to")]
    need(UNREAD in taken or taken[0] < taken[1])
    log = deletion_log(folder, taken[0], saved[1])
    logged = "The deletion log " + ("could not be read" if fact(log, None, None) == UNREAD else "was read") + "."

    def when(ms):
        return ms if ms == UNREAD else datetime.fromtimestamp(ms / 1000, timezone.utc).strftime("%Y-%m-%d %H:%M:%S UTC")
    out = ["# Two backups side by side", "", TEXT, "",
           *table(["", "first backup", "second backup"], [["taken", *map(when, taken)], ["Redis saved", *map(when, saved)]]), logged, ""]

    instances, claims, rows = {}, {}, {}
    for pool in POOLS:
        a, b = (t if t != UNREAD else None for t in (fact(database, folder / s / f"{pool}.rows") for s in ("from", "to")))
        there = [side(t, INSTANCES) for t in (a, b)]
        instances[pool,] = side(a, INSTANCES), side(b, INSTANCES), a and b and instance_facts(a, b, taken[1], log)

        def claim_facts(key, a=a, there=there):
            row = a[CLAIMS]["rows"][key]["row"]
            return fact(lambda: since(row["updated_at"], taken[1], 168, "7 days")), *(fact(lambda: yes(key in t)) for t in there)
        claims[pool,] = side(a, CLAIMS), side(b, CLAIMS), claim_facts
        for name in sorted({*(a or ()), *(b or ())} - {INSTANCES, CLAIMS}):
            def row_facts(key, table=(a or {}).get(name), there=there[1]):
                if not table["names"]:
                    return "no column for it", "-"
                named = table["rows"][key]["i"]
                return ("yes", fact(lambda: yes((named,) in there))) if named else ("no", "-")
            rows[pool, name] = side(a, name), side(b, name), row_facts
    out += section("Workflow instances", ["database"], [
        "status", "has a parent", "silent for", "age", "stored directive", "its seat in the deletion log", "its claim",
        "named in bookmarks, activity records or workflow logs of the second backup"], instances)
    out += section("Claims", ["database"], ["age of its time", "its instance in the first backup", "in the second"], claims)
    out += section("Rows of every other table", ["database", "table"], ["names an instance", "that instance in the second backup"], rows)

    first, second = (fact(redis, folder / s / "redis.keys") for s in ("from", "to"))
    held = [fact(devices, keys) for keys in (first, second)]
    if UNREAD in held:
        return out + ["## Devices and Redis keys", "", "Redis could not be compared. Nothing of it is counted.", ""]
    out += section("Devices", [], ["expiry of its key", "in the second backup's revoked set", "its seat in the deletion log"], {
        (): (*held, lambda d: (fact(expiry, held[0][d], saved[1]), fact(revoked, second, *d), fact(log, *d[:2])))})
    kinds = {}
    for n, keys in enumerate((first, second)):
        for name, key in keys.items():
            kinds.setdefault(kind_of(name)[0], ({}, {}))[n][name] = key
    return out + section("Redis keys", ["kind"], ["expiry", "its seat in the deletion log"], {
        (f"`{kind}`",): (*sides, lambda name: (fact(expiry, first[name], saved[1]), fact(log, *kind_of(name)[1:])))
        for kind, sides in sorted(kinds.items())})


def main():
    Path(sys.argv[2]).write_text("\n".join(compare(Path(sys.argv[1]))) + "\n", "utf-8")
    print("The answers are in the report.")


if __name__ == "__main__":
    try:
        main()
    except BaseException:  # a signal too; its text could quote data
        print("::error::The comparison could not be made.")
        sys.exit(1)
