"""Reads Cloudflare's list of a backup's name, or a backup's manifest.json, strictly.

  python3 -I strict-json.py empty-list <file>   ends with 0 only if it is one whole, clearly empty list
  python3 -I strict-json.py manifest <file>     prints taken_at_ms, then "<sha256>  <name>" for each of
                                                the three objects; prints nothing if anything is wrong

The file is read as bytes and must be one JSON document in UTF-8 without a doubled field.
"""
import json
import re
import sys

OBJECTS = ["elsa-desktop.pgdump.gz.age", "elsa-saas.pgdump.gz.age", "redis.rdb.gz.age"]


def need(true, what):
    if not true:
        sys.exit("not good: " + what)


def once(pairs):
    fields = dict(pairs)
    need(len(fields) == len(pairs), "a field is there twice")
    return fields


def no_number(word):
    sys.exit("not good: not a JSON number")


def read(path):
    with open(path, "rb") as file:
        text = file.read().decode("utf-8")
    answer = json.loads(text, object_pairs_hook=once, parse_constant=no_number)
    need(isinstance(answer, dict), "not an object")
    return answer


def empty_list(answer):
    info = answer.get("result_info")
    info = {} if info is None else info
    need(isinstance(info, dict), "result_info")
    need(answer.get("success") is True, "success")
    need(answer.get("errors") in (None, "", []), "errors")
    need(answer.get("result") == [], "result")
    need(info.get("is_truncated", False) is False, "is_truncated")
    need(info.get("cursor") in (None, "", []), "cursor")
    need(info.get("delimited") in (None, "", []), "delimited")


def manifest(answer):
    taken, objects = answer.get("taken_at_ms"), answer.get("objects")
    need(type(taken) is int and len(str(taken)) == 13 and taken > 0, "taken_at_ms")
    need(isinstance(objects, list) and all(isinstance(o, dict) for o in objects), "objects")
    need(all(isinstance(o.get("name"), str) for o in objects), "a name")
    need(sorted(o["name"] for o in objects) == OBJECTS, "not the three objects")
    for o in objects:
        need(isinstance(o.get("sha256"), str) and re.fullmatch("[0-9a-f]{64}", o["sha256"]), "a hash")
    print(taken)
    for o in objects:
        print(o["sha256"] + "  " + o["name"])


if __name__ == "__main__":
    modes = {"empty-list": empty_list, "manifest": manifest}
    if len(sys.argv) != 3 or sys.argv[1] not in modes:
        sys.exit("usage: strict-json.py empty-list|manifest <file>")
    try:
        answer = read(sys.argv[2])
    except (OSError, ValueError, RecursionError) as error:
        sys.exit("not good: " + type(error).__name__)
    modes[sys.argv[1]](answer)
