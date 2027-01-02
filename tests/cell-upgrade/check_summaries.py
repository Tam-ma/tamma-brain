#!/usr/bin/env python3
"""Checks what the rehearsal parts wrote down: every refusal case once, with its exact code and result.

  check_summaries.py part <all|part1|part2|part3> <refusals.tsv>   one part's own refusals
  check_summaries.py all <dir>                                     the three downloaded artifacts
  check_summaries.py self-test                                     the checks themselves, and that rehearse.sh
                                                                   and the list of cases below agree
"""
from __future__ import annotations

import re
import sys
import tempfile
from pathlib import Path

# case: (part, code, result). "yes" = pool state unchanged; "closed" = the pool stayed closed.
CASES: dict[str, tuple[str, str, str]] = {
    "1a": ("part1", "engine_change_refused", "yes"),
    "1b": ("part2", "engine_change_refused", "yes"),
    "2a_old": ("part2", "upgrade_to_old_image", "yes"),
    "2a_engine": ("part2", "downgrade_engine_refused", "yes"),
    "2b": ("part2", "downgrade_engine_refused", "yes"),
    "3": ("part1", "unlisted_target_engine", "yes"),
    "4a": ("part1", "still_running", "yes"),
    "4b_cell_2": ("part1", "preflight_old_image_mismatch", "yes"),
    "4b_cell_1": ("part1", "preflight_old_image_mismatch", "yes"),
    "5_empty": ("part1", "restore_move_id_required", "yes"),
    "5_wrong": ("part1", "restore_move_id_mismatch", "yes"),
    "5_other_move": ("part2", "restore_move_id_mismatch", "yes"),
    "5_reopening": ("part1", "other_action", "yes"),
    "5_upgrade_reopening": ("part2", "reopening_locked", "yes"),
    "5_post_open": ("part1", "restore_no_unfinished_move", "yes"),
    "5_blocked_store": ("part1", "restore_flows_stale", "closed"),
    "other_unfinished": ("part2", "other_pool_unfinished", "yes"),
    "other_closed": ("part3", "preflight_gateway", "yes"),
    "db_unfinished": ("part1", "other_action", "yes"),
    "db_image": ("part1", "preflight_db_image", "yes"),
    "db_image_missing": ("part1", "preflight_db_image", "yes"),
    "low_disk": ("part1", "preflight_disk", "yes"),
    "5_after_low_disk": ("part1", "restore_no_unfinished_move", "yes"),
    "5_after_new_runs": ("part2", "restore_no_unfinished_move", "yes"),
    "stopped_cell": ("part3", "preflight_old_image", "yes"),
    "open_desktop": ("part3", "open_runs", "yes"),
    "open_child": ("part3", "open_runs", "yes"),
    "unexpected_desktop": ("part3", "unexpected_runs", "yes"),
    "unexpected_saas": ("part3", "unexpected_runs", "yes"),
    "prior_engine": ("part3", "downgrade_engine_refused", "yes"),
    "stale_retry": ("part3", "retry_refused", "yes"),
    "backup_runs": ("part3", "deploy_locked", "yes"),
    "start_list": ("part1", "newly_startable_flows", "yes"),
}
SECTIONS = (
    "1 2 2b 3a 3b 3c 3d 3e_unread 3d1 3d2 3e_unclean 3f 4a 4b 4c 4d 4d2 4e 4f 4g 5 5b 6 7a 7a2 7b 7c 8 8b 9"
).split()
PARTS = ("part1", "part2", "part3")


def check_refusals(part: str, text: str) -> list[str]:
    """The faults in one part's refusals.tsv (empty when it is complete and exact)."""
    want = {c: v for c, v in CASES.items() if part in ("all", v[0])}
    faults: list[str] = []
    seen: set[str] = set()
    for line in text.splitlines():
        fields = line.split("\t")
        if len(fields) != 3:
            faults.append(f"{part}: unreadable row {line!r}")
            continue
        case, code, result = fields
        print(f"REFUSAL_SUMMARY case={case} code={code} unchanged={result}")
        if case not in want:
            faults.append(f"{part}: refusal case '{case}' does not belong here")
        elif case in seen:
            faults.append(f"{part}: refusal case '{case}' is written down twice")
        elif (code, result) != want[case][1:]:
            faults.append(f"{part}: refusal case '{case}' is {code!r}/{result!r}, expected {want[case][1:]}")
        seen.add(case)
    faults += [f"{part}: refusal case '{c}' did not run" for c in want if c not in seen]
    return faults


def check_all(root: Path) -> list[str]:
    """The faults in the three artifacts together."""
    faults: list[str] = []
    sections: set[str] = set()
    for part in PARTS:
        folder = root / f"rehearsal-summary-{part}"
        for name in ("sections.txt", "refusals.tsv"):
            if not (folder / name).is_file():
                faults.append(f"{part}: {name} is missing")
        if (folder / "sections.txt").is_file():
            found = (folder / "sections.txt").read_text(encoding="utf-8").split("\n")
            if not any(found):
                faults.append(f"{part}: sections.txt is empty")
            sections.update(found)
        if (folder / "refusals.tsv").is_file():
            faults += check_refusals(part, (folder / "refusals.tsv").read_text(encoding="utf-8"))
    return faults + [f"rehearsal section '{s}' is missing" for s in SECTIONS if s not in sections]


# A case name that rehearse.sh puts together, and what it can be.
BUILT_NAMES = {"$mixed_case": ("4b_cell_2", "4b_cell_1"), "$db_case": ("db_image", "db_image_missing")}


def check_producer(script: str) -> list[str]:
    """The differences between the refusals that rehearse.sh writes down and CASES: name, code and result."""
    calls = re.findall(r"^\s*(?:\w+=\S+ )*refused (\S+) (\S+)()", script, re.M)
    calls += re.findall(r"\brecord_refusal (\S+) ([^\s;]+)(?: ([^\s;]+))?", script)
    found: list[tuple[str, str, str]] = []
    for name, code, result in (tuple(word.strip('"') for word in call) for call in calls):
        if name == "$case_id":  # inside the two helpers
            continue
        found += [(case, code, result or "yes") for case in BUILT_NAMES.get(name, (name,))]
    want = [(case, code, result) for case, (_, code, result) in CASES.items()]
    faults = [f"rehearse.sh writes down {row}, which CASES does not have" for row in found if row not in want]
    faults += [f"CASES has {row}, which rehearse.sh does not write down" for row in want if row not in found]
    return faults


def self_test() -> list[str]:
    def rows(part: str) -> str:
        return "".join(f"{c}\t{v[1]}\t{v[2]}\n" for c, v in CASES.items() if v[0] == part)

    def run(change=lambda root: None) -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            for i, part in enumerate(PARTS):
                folder = Path(tmp) / f"rehearsal-summary-{part}"
                folder.mkdir()
                (folder / "sections.txt").write_text("\n".join(SECTIONS[i::3]) + "\n", encoding="utf-8")
                (folder / "refusals.tsv").write_text(rows(part), encoding="utf-8")
            change(Path(tmp))
            return check_all(Path(tmp))

    def edit(part: str, name: str, old: str, new: str):
        def apply(root: Path) -> None:
            path = root / f"rehearsal-summary-{part}" / name
            text = path.read_text(encoding="utf-8")
            assert old in text, f"self-test text {old!r} not found"
            path.write_text(text.replace(old, new, 1), encoding="utf-8")
        return apply

    def drop(part: str, name: str):
        return lambda root: (root / f"rehearsal-summary-{part}" / name).unlink()

    row = "4a\tstill_running\tyes\n"
    bad = {
        "blank result": edit("part1", "refusals.tsv", row, "4a\tstill_running\t\n"),
        "changed state": edit("part1", "refusals.tsv", row, "4a\tstill_running\tno\n"),
        "other code": edit("part1", "refusals.tsv", row, "4a\tunknown\tyes\n"),
        "row twice": edit("part1", "refusals.tsv", row, row + row),
        "row missing": edit("part1", "refusals.tsv", row, ""),
        "row in another part": edit("part2", "refusals.tsv", "1b\t", row + "1b\t"),
        "closed written as yes": edit("part1", "refusals.tsv", "\tclosed\n", "\tyes\n"),
        "no refusals file": drop("part3", "refusals.tsv"),
        "no sections file": drop("part2", "sections.txt"),
        "section missing": edit("part1", "sections.txt", "3a\n", "") if "3a" in SECTIONS[0::3]
        else edit("part2" if "3a" in SECTIONS[1::3] else "part3", "sections.txt", "3a\n", ""),
    }
    faults = [f"complete summaries were refused: {f}" for f in run()]
    faults += [f"'{name}' was accepted" for name, change in bad.items() if not run(change)]
    script = Path(__file__).with_name("rehearse.sh").read_text(encoding="utf-8")
    faults += check_producer(script)
    new_case = "refused another_case open_runs desktop full op upgrade tag 0\n"
    if len(check_producer(script + new_case)) != len(check_producer(script)) + 1:
        faults.append("a new case in rehearse.sh was not noticed")
    return faults


def main(argv: list[str]) -> int:
    if len(argv) == 3 and argv[0] == "part" and argv[1] in ("all", *PARTS):
        faults = check_refusals(argv[1], Path(argv[2]).read_text(encoding="utf-8"))
        done = f"{argv[1]}: every expected refusal case is there once, with its exact code and result."
    elif len(argv) == 2 and argv[0] == "all":
        faults = check_all(Path(argv[1]))
        done = f"All {len(SECTIONS)} rehearsal sections and {len(CASES)} refusal cases verified."
    elif argv == ["self-test"]:
        faults, done = self_test(), "check_summaries self-test passed."
    else:
        print(__doc__, file=sys.stderr)
        return 2
    for fault in faults:
        print(f"::error::{fault}", file=sys.stderr)
    if not faults:
        print(done)
    return 1 if faults else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
