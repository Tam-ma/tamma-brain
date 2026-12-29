#!/usr/bin/env bash
# Tests the comparison of two backups: deploy/hetzner/compare-backups.sh, .py,
# count-stores.sh, get-backup.sh and quietly.sh, and compare-backups.yml.
#
#   test-compare-backups.sh [--docker]
#
# Without --docker: the groups, the inputs, the download and the counting, with
# stand-ins for wrangler and Docker. With it (CI): made-up stores in real containers,
# backed up with real age, go through the whole run; ssh is a local shell.
# No secret and no server is used.
set -euo pipefail
cd "$(dirname "$0")/.."
root="$PWD"
script="$root/deploy/hetzner/compare-backups.sh"
fixture=(python3 -B "$root/scripts/test-compare-backups.py")
wf=.github/workflows/compare-backups.yml
failures=0
fail() { echo "FAIL: $1"; failures=$((failures + 1)); }

t="$(mktemp -d)"
made=""
cleanup() {
  if [ -n "$made" ]; then
    # shellcheck disable=SC2086 # one word per container
    docker rm -fv $made >/dev/null 2>&1 || true
  fi
  rm -rf -- "${t:?}"
}
trap cleanup EXIT
mkdir "$t/bin"

echo "--- the groups"
"${fixture[@]}" 2>&1 | tail -n 4
[ "${PIPESTATUS[0]}" -eq 0 ] || fail "the unit tests"

echo "--- the inputs"
age-keygen -o "$t/report.key" 2>/dev/null
report_key="$(age-keygen -y "$t/report.key")"
check() { FROM_DATE="$1" TO_DATE="$2" REPORT_KEY="$3" COMPARE_DIR="$t/c" "$script" check; }
check 2026-01-01 2026-01-03 "$report_key" >/dev/null || fail "good inputs are refused"
last="${report_key: -1}"
other=q; [ "$last" != q ] || other=p
while IFS='|' read -r what from to key; do
  if out="$(check "$from" "$to" "$key" 2>&1)"; then fail "$what: not refused"; fi
  [[ "$out" == "::error::"* ]] || fail "$what: no reason given"
done <<CASES
no key|2026-01-01|2026-01-03|
a key of another form|2026-01-01|2026-01-03|age1abc
a private key|2026-01-01|2026-01-03|AGE-SECRET-KEY-1ABC
a mistyped key|2026-01-01|2026-01-03|${report_key%?}$other
a bad date|2026-1-1|2026-01-03|$report_key
a command as a date|2026-01-01|\$(id)|$report_key
the wrong order|2026-01-03|2026-01-01|$report_key
the same day|2026-01-01|2026-01-01|$report_key
CASES
# shellcheck disable=SC2016 # literal
if COUNT_PREFIX='x$(id)' check 2026-01-01 2026-01-03 "$report_key" >/dev/null; then fail "a command as a prefix is taken"; fi
[ ! -e "$t/c" ] || fail "the check wrote something"

echo "--- the download"
# A bucket in a folder. "wrangler" logs an id, as an error of a store could.
cat > "$t/bin/wrangler" <<'STUB'
#!/usr/bin/env bash
echo "madeup-id 12345" >&2
case "$1 $2" in
  "r2 object") cp "$BUCKET_DIR/${4#*/brain/}" "$6" ;;
  "kv key") cat "$BUCKET_DIR/log.json" ;;
esac
STUB
chmod +x "$t/bin/wrangler"
export WRANGLER="$t/bin/wrangler" BUCKET=b BUCKET_DIR="$t/bucket" GET_BACKUP_WAIT=0
manifest() { # manifest <folder> <taken_at_ms>
  (
    cd "$1"
    # shellcheck disable=SC2046 # two words per file
    jq -n --argjson ms "$2" '{taken_at_ms: $ms, objects: [$ARGS.positional as $a | range(0; $a | length; 2) | {name: $a[. + 1], sha256: $a[.]}]}' \
      --args $(sha256sum -- *.age | tr -d '*') > manifest.json
  )
}
mkdir -p "$BUCKET_DIR/2026-01-01"
for f in elsa-desktop.pgdump elsa-saas.pgdump redis.rdb; do echo "$f" > "$BUCKET_DIR/2026-01-01/$f.gz.age"; done
manifest "$BUCKET_DIR/2026-01-01" 1767229200000
get() { "$root/deploy/hetzner/get-backup.sh" 2026-01-01 "$t/got" "$t/get.log" > "$t/out" 2>&1; }
get || fail "a good backup is refused: $(cat "$t/out")"
[ ! -s "$t/out" ] || fail "a good download prints something"
cmp -s "$BUCKET_DIR/2026-01-01/redis.rdb.gz.age" "$t/got/redis.rdb.gz.age" || fail "the download differs"
echo changed >> "$BUCKET_DIR/2026-01-01/redis.rdb.gz.age"
if get; then fail "a file that does not match its hash is taken"; fi
if grep -qE 'madeup|[0-9]{3}' <(sed 's/r2//' "$t/out"); then fail "the download shows the output of wrangler"; fi
manifest "$BUCKET_DIR/2026-01-01" 5
if get; then fail "a manifest without a valid time is taken"; fi

echo "--- the counting, with a stand-in for Docker"
cat > "$t/bin/docker" <<'STUB'
#!/usr/bin/env python3
import json, os, re, sys
args = sys.argv[1:]
# As redis-cli --no-raw prints a name: in quotes, with every odd character escaped.
odd = {"\\": "\\\\", '"': '\\"', "\n": "\\n", "\r": "\\r", "\t": "\\t"}
quoted = lambda name: '"' + "".join(odd.get(c) or (c if " " <= c <= "~" else "\\x%02x" % ord(c)) for c in name) + '"'
with open(os.environ["CALLS"], "a") as f: f.write(json.dumps(args) + "\n")
keys = json.load(open(os.environ["KEYS"]))
if args[0] == "ps":
    print("abc123")
elif any("psql" in a for a in args):
    sql = sys.stdin.read()
    with open(os.environ["CALLS"], "a") as f: f.write(json.dumps(sql) + "\n")
    if os.environ.get("BAD") == "sql": print("ERROR: madeup-id 1"); sys.exit(3)
    print("Elsa.Bookmarks|4\nElsa.WorkflowInstances|2")
else:
    # MOVES: how many commands in all see a changing store, and how it changes.
    how, _, times = os.environ.get("MOVES", ":0").partition(":")
    calls = open(os.environ["CALLS"]).read().count("--no-auth-warning")
    rest = args[args.index("rcli") + 1:]
    if rest == ["PING"]: print("PONG")
    elif rest == ["--no-raw", "--scan"]:
        if how == "new" and calls <= int(times): keys[f"madeup:new:{calls}"] = {}
        if os.environ.get("BAD") == "raw": print("madeup")
        print("\n".join(map(quoted, [*keys, *list(keys)[:2]])))  # SCAN may repeat a key
    elif not rest:
        for line in sys.stdin.read().splitlines():
            with open(os.environ["CALLS"], "a") as f: f.write(json.dumps(line) + "\n")
            command, key = line.split(" ", 1)
            key = {quoted(k): k for k in keys}.get(key, key)
            if os.environ.get("BAD") == "more" and command == "HLEN": print(1)
            if os.environ.get("BAD") == "redis": print("ERR madeup-id")
            elif command == "PTTL": print(-2 if how == "gone" and calls <= int(times) else keys.get(key, {"ttl": -1})["ttl"])
            elif command == "HLEN": print(0 if how == "empty" and calls <= int(times) else keys[key]["len"])
            else: sys.exit(1)
STUB
chmod +x "$t/bin/docker"
export CALLS="$t/calls" KEYS="$t/keys.json"
# The made-up keys, and what compare-backups.py makes of them.
"${fixture[@]}" counts "$KEYS" > "$t/want" || fail "no expected counts"
count() { : > "$CALLS"; PATH="$t/bin:$PATH" "$root/deploy/hetzner/count-stores.sh" 2>&1; }
count | sed '1d' | LC_ALL=C sort > "$t/got-counts"
LC_ALL=C sort "$t/want" | diff - "$t/got-counts" || fail "the two programs count differently"
if grep -q madeup "$t/got-counts"; then fail "the counts have an id"; fi
grep -q 'READ ONLY' "$CALLS" || fail "the transaction is not read-only"
if grep -oE '^"[A-Z]{3,} ' "$CALLS" | sort -u | grep -vE 'PTTL|HLEN|BEGIN'; then fail "another command was sent to Redis"; fi
if grep -qE '"KEYS"|EVAL' "$CALLS"; then fail "KEYS or EVAL was sent"; fi
out="$(BAD=sql count)"
[[ "$out" == *"failed desktop"*"failed saas"*"ok redis"*end ]] || fail "a database that fails: $out"
out="$out$(BAD=redis count)"
[[ "$out" == *"failed redis"*end ]] || fail "a Redis that fails: $out"
if grep -q 'madeup' <<<"$out"; then fail "an error of a store is shown"; fi
[[ "$(BAD="more" count)" == *"failed redis"*end ]] || fail "more answers than questions are taken"
[[ "$(BAD="raw" count)" == *"failed redis"*end ]] || fail "a name without quotes is taken"
# The prefix is a setting. Under another one no key of this gateway is just "other".
got="$(COUNT_PREFIX=tamma:brain:v2 count)"
grep -qx 'keys dev-active expiry 1' <<<"$got" || fail "another prefix is not used"
if grep -qE '^keys (pin|pos|dpop) ' <<<"$got"; then fail "a key under another prefix counts as ours"; fi
[ "$(grep -E '^keys other ' <<<"$got")" = "$(grep -E '^keys other ' "$t/got-counts")" ] || fail "a key under another prefix is called other"
[[ "$(COUNT_PREFIX='a b' count)" == *"failed redis"*end ]] || fail "a prefix that cannot be is taken"
echo '{}' > "$t/none.json"
[[ "$(KEYS="$t/none.json" count)" == *"devices 0"$'\n'"ok redis"*end ]] || fail "an empty Redis is not counted"
# A tool that fails without a word: the part must fail, or not have needed it.
mkdir "$t/broken"
for tool in sort uniq sed wc grep paste tr cat; do
  printf '#!/bin/sh\nexit 1\n' > "$t/broken/$tool"; chmod +x "$t/broken/$tool"
  : > "$CALLS"
  out="$(PATH="$t/broken:$t/bin:$PATH" "$root/deploy/hetzner/count-stores.sh" 2>&1)"
  rm "$t/broken/$tool"
  [[ "$out" == *"failed redis"*end ]] || LC_ALL=C sort <(sed 1d <<<"$out") | cmp -s - "$t/got-counts" || fail "$tool fails, and the counts look complete"
done
# shellcheck disable=SC2016 # expanded there
printf '#!/bin/sh\nread -r a; echo "1 $a"\n' > "$t/broken/uniq"; chmod +x "$t/broken/uniq"
[[ "$(PATH="$t/broken:$t/bin:$PATH" "$root/deploy/hetzner/count-stores.sh" 2>&1)" == *"failed redis"*end ]] || fail "a list that is cut is taken"
rm "$t/broken/uniq"
# A store that changes: read again, and after too often given up. A read has a scan and two questions.
for how in new gone empty; do
  out="$(MOVES="$how:4" count | sed 1d | LC_ALL=C sort)"
  if [ "$how" = new ]; then [[ "$out" == *"ok redis"* ]] || fail "a store that changed once is not read again"
  else [ "$out" = "$(cat "$t/got-counts")" ] || fail "a store that changed once is not read again ($how)"; fi
  out="$(MOVES="$how:99" count)"
  [[ "$out" == *"failed redis"*end ]] || fail "a store that keeps changing is counted ($how)"
  [ "$(grep -c -- '--scan' "$CALLS")" = 4 ] || fail "a store that keeps changing is not read four times ($how)"
done
# What keeps it out of the way of others; the test with Docker shows that it works.
for limit in lock_timeout=500 statement_timeout= idle_in_transaction_session_timeout= client_connection_check_interval= pg_blocking_pids \
  'timeout -k 5 60 psql' 'timeout -k 5 30 redis-cli'; do
  grep -q -- "$limit" <<<"$(PATH="$t/bin:$PATH" count >/dev/null; cat "$CALLS")" || fail "the counting has no $limit"
done

echo "--- the clean-up"
mkdir "$t/clean"
cat > "$t/clean/docker" <<'STUB'
#!/usr/bin/env bash
echo "madeup-id 12345" >&2
case "$DOCKER $1 $2" in
  down*) exit 1 ;;
  blind-*" $1 $2") if [ "$1" = "${DOCKER#blind-}" ] && [[ "$1 $2" =~ ^ps|ls ]]; then exit 1; fi ;;
  "ps ps "* | "volume volume ls" | "image image ls") echo madeup-left ;;
esac
STUB
chmod +x "$t/clean/docker"
clean_with() { # clean_with <what docker does>: the last line, after the exit code
  mkdir -p "$t/c/work/from" "$t/c/out"; echo secret > "$t/c/work/from/x"; echo kept > "$t/c/out/report.md.age"
  local rc=0
  DOCKER="$1" PATH="$t/clean:$PATH" COMPARE_DIR="$t/c" "$script" clean > "$t/out" 2>&1 || rc=$?
  [ ! -e "$t/c/work" ] || fail "the files stay when Docker is: $1"
  [ -s "$t/c/out/report.md.age" ] || fail "the report is gone"
  if grep -q madeup "$t/out"; then fail "the clean-up shows an output"; fi
  echo "$rc $(cat "$t/out")"
}
[ "$(clean_with fine)" = "0 Everything but the encrypted report is removed." ] || fail "a clean-up that worked: $(cat "$t/out")"
for how in down blind-ps blind-volume blind-image; do
  [ "$(clean_with "$how")" = "1 ::error::It could not be seen whether the containers are removed." ] || fail "a clean-up that saw nothing ($how): $(cat "$t/out")"
done
for how in ps volume image; do
  [ "$(clean_with "$how")" = "1 ::error::Not every container could be removed." ] || fail "a clean-up that left something ($how): $(cat "$t/out")"
done
printf '#!/bin/sh\nexit 1\n' > "$t/clean/rm"; chmod +x "$t/clean/rm"
got="$(DOCKER=fine PATH="$t/clean:$PATH" COMPARE_DIR="$t/c" "$script" clean 2>&1)" && fail "files that stay are called removed"
[ "$got" = "::error::Not every file could be removed." ] || fail "files that stay: $got"
rm "$t/clean/rm"

echo "--- the workflows"
grep -q "if: github.ref == 'refs/heads/main'" "$wf" || fail "runs on other branches"
grep -q 'environment: production' "$wf" || fail "no environment"
grep -q 'retention-days: 1$' "$wf" || fail "the report is kept longer"
[ "$(grep -c 'upload-artifact' "$wf")" = 1 ] || fail "more than one artifact"
# shellcheck disable=SC2016 # literal
grep -q 'path: ${{ runner.temp }}/compare/out/report.md.age$' "$wf" || fail "something else is uploaded"
if grep -E '^ +(run|-)?.*\$\{\{ *inputs\.' "$wf" | grep -vE '^      (FROM_DATE|TO_DATE|REPORT_KEY): '; then fail "an input is used in a command"; fi
grep -A1 'Remove everything' "$wf" | grep -q 'if: always()' || fail "the clean-up does not always run"
if grep -nE 'set -[a-z]*x|xtrace' "$wf" deploy/hetzner/*backup*.sh deploy/hetzner/count-stores.sh; then fail "commands are shown"; fi
# The job of these tests: no environment, no secret.
job="$(sed -n '/^  compare-backups:/,/^  [a-z-]*:$/p' .github/workflows/ci.yml)"
[ -n "$job" ] || fail "no CI job"
if grep -nE 'secrets|environment:|vars\.' <<<"$job"; then fail "the CI job sees a secret"; fi

if [ "${1:-}" = --docker ]; then
  echo "--- the whole run, with real stores"
  unset CALLS KEYS
  mkdir "$t/real"
  ln -s "$t/bin/wrangler" "$t/real/wrangler"
  # ssh as a local shell; the live stores are containers with this project's label.
  cat > "$t/real/ssh" <<'STUB'
#!/usr/bin/env bash
echo "madeup-host 12345" >&2
COUNT_PROJECT=compare-test-live exec bash -c "${@: -1}"
STUB
  chmod +x "$t/real/ssh"
  export PATH="$t/real:$PATH"
  read -r t0 t1 < <("${fixture[@]}" times)
  export COMPARE_TEST_T0="$t0"
  age-keygen -o "$t/nightly.key" 2>/dev/null
  nightly="$(age-keygen -y "$t/nightly.key")"
  "${fixture[@]}" ids > "$t/ids"

  image=compare-backups-test-redis
  printf '%s\n' 'FROM redis:7.4' \
    'RUN apt-get update -qq && apt-get install -y -qq faketime && ln -s /usr/lib/*/faketime/libfaketime.so.1 /usr/local/lib/faketime.so' \
    | docker build -q -t "$image" - >/dev/null

  wait_pg() {
    for _ in $(seq 1 90); do
      if grep -q 'init process complete' <<<"$(docker logs "$1" 2>&1)" && docker exec "$1" pg_isready -U elsa -d elsa -q; then return 0; fi
      sleep 1
    done
    fail "PostgreSQL did not start"; exit 1
  }
  wait_redis() {
    for _ in $(seq 1 60); do
      if [ "$(docker exec "$1" redis-cli PING 2>/dev/null)" = PONG ]; then return 0; fi
      sleep 1
    done
    fail "Redis did not start"; exit 1
  }
  pg() { # pg <name> <side> <cell> <all|clean> [docker arguments]
    local name="$1" side="$2" cell="$3" what="$4"; shift 4
    made+=" $name"
    docker run -d --name "$name" --network none "$@" -e POSTGRES_HOST_AUTH_METHOD=trust -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa \
      postgres:16-alpine >/dev/null
    wait_pg "$name"
    "${fixture[@]}" sql "$side" "$cell" "$what" | docker exec -i "$name" psql -X -q -v ON_ERROR_STOP=1 -U elsa -d elsa
  }
  # redis_at <side> <seconds> [docker arguments --] [Redis arguments]: with that clock, and /made.rdb if it is there
  redis_at() {
    local side="$1" at="$2" extra=(); shift 2
    while [ "$#" -gt 0 ] && [ "$1" != -- ]; do extra+=("$1"); shift; done
    [ "$#" -eq 0 ] || shift
    made+=" compare-test-$side-redis"
    # shellcheck disable=SC2016 # expanded in the container
    docker run -d --name "compare-test-$side-redis" --network none "${extra[@]}" -e TZ=UTC \
      -e "FAKE=@$(date -u -d "@$at" '+%Y-%m-%d %H:%M:%S')" --entrypoint sh "$image" -c '
        if [ -e /made.rdb ]; then cp /made.rdb /tmp/dump.rdb; fi
        exec env LD_PRELOAD=/usr/local/lib/faketime.so FAKETIME="$FAKE" FAKETIME_DONT_FAKE_MONOTONIC=1 \
          redis-server --dir /tmp --save "" "$@"' sh "$@" >/dev/null
    wait_redis "compare-test-$side-redis"
  }
  save_redis() { # save_redis <side>: to <side>.rdb, and away with it
    docker exec "compare-test-$1-redis" redis-cli SAVE >/dev/null
    docker exec "compare-test-$1-redis" cat /tmp/dump.rdb > "$t/$1.new"
    docker rm -fv "compare-test-$1-redis" >/dev/null
    mv "$t/$1.new" "$t/$1.rdb"
    chmod 644 "$t/$1.rdb"
  }
  # backup <side> <seconds> <date> <all|clean>: made as backup-stores.sh makes it, at that time.
  backup() {
    local side="$1" at="$2" d="$BUCKET_DIR/$3" what="$4" cell
    rm -rf -- "${d:?}"; mkdir -p "$d"
    for cell in desktop saas; do
      pg "compare-test-$side-$cell" "$side" "$cell" "$what"
      docker exec "compare-test-$side-$cell" pg_dump -U elsa -d elsa -Fc -Z0 | gzip | age -r "$nightly" > "$d/elsa-$cell.pgdump.gz.age"
      docker rm -fv "compare-test-$side-$cell" >/dev/null
    done
    # First at a time long before, when no key has expired. Some expired years before the backup. Then at the time of the backup, as
    # a replica of nobody: that keeps a key whose time is over, as a Redis does until it gets to it.
    redis_at "$side" 946684800
    "${fixture[@]}" redis "$side" "$what" | docker exec -i "compare-test-$side-redis" redis-cli > "$t/redis.out"
    docker exec "compare-test-$side-redis" redis-cli SET "madeup odd" x PXAT $(((at - 366 * 86400) * 1000)) >> "$t/redis.out"
    docker exec "compare-test-$side-redis" redis-cli SET "" x PXAT $(((at - 3000 * 86400) * 1000)) >> "$t/redis.out"
    if grep -qi err "$t/redis.out"; then fail "the made-up keys"; fi
    save_redis "$side"
    redis_at "$side" "$at" -v "$t/$side.rdb:/made.rdb:ro" -- --replicaof 127.0.0.1 1
    save_redis "$side"
    gzip -c "$t/$side.rdb" | age -r "$nightly" > "$d/redis.rdb.gz.age"
    manifest "$d" "$(((at - 60) * 1000))"
  }
  # run <name> <what could not be read>
  run() {
    local name="$1" dir="$t/run" step rc=0
    rm -rf -- "${dir:?}"
    export FROM_DATE=2026-01-01 TO_DATE=2026-01-02 REPORT_KEY="$report_key" COMPARE_DIR="$dir"
    export HETZNER_HOST=madeup-host HETZNER_SSH_USER=root HETZNER_SSH_PORT=22 HETZNER_SSH_PRIVATE_KEY=x HETZNER_SSH_HOST_KEY=x
    : > "$t/public"
    for step in check download read live report clean; do
      BACKUP_AGE_PRIVATE_KEY="$(cat "$t/nightly.key")" RUNNER_TEMP="$t" "$root/deploy/hetzner/quietly.sh" 10 "$script" "$step" >> "$t/public" 2>&1 || { rc=$?; fail "$name: $step ended with $rc"; }
    done
    echo "$name:"; sed 's/^/  /' "$t/public"
    if grep -nFf "$t/ids" "$t/public"; then fail "$name: an id is public"; fi
    if grep -n '[0-9]' "$t/public"; then fail "$name: a number is public"; fi
    [ "$(cd "$dir" && find . -type f)" = ./out/report.md.age ] || fail "$name: files are left: $(cd "$dir" && find . -type f)"
    if ls "$t"/step.* >/dev/null 2>&1; then fail "$name: the output of a step is left"; fi
    if { docker ps -a --format '{{.Names}}'; docker volume ls -q; } | grep -E '^compare-(from|to)-'; then fail "$name: containers or volumes are left"; fi
    age -d -i "$t/report.key" "$dir/out/report.md.age" > "$t/report.md" || fail "$name: the report does not open"
    reported "Not read, so nothing of it is counted below: $2."
    reported "The groups of each kind add up to what went."
    if grep -nFf "$t/ids" "$t/report.md"; then fail "$name: an id is in the report"; fi
  }
  reported() { grep -qxF -- "$1" "$t/report.md" || fail "the report has no line: $1"; }

  # The live stores: the second backup's content, and one row more.
  for cell in desktop saas; do
    pg "compare-test-live-$cell" to "$cell" all --label com.docker.compose.project=compare-test-live --label "com.docker.compose.service=elsa-$cell-db"
  done
  docker exec compare-test-live-saas psql -q -U elsa -d elsa -c "insert into \"Elsa\".\"Bookmarks\" values ('madeup-new', null)"
  made+=" compare-test-live-redis"
  docker run -d --name compare-test-live-redis --network none --label com.docker.compose.project=compare-test-live \
    --label com.docker.compose.service=redis --tmpfs /run/redis --entrypoint sh redis:7.4-alpine \
    -c 'echo "requirepass madeup-pass" > /run/redis/auth.conf; exec redis-server --include /run/redis/auth.conf --save ""' >/dev/null
  live_redis() { docker exec -i -e REDISCLI_AUTH=madeup-pass compare-test-live-redis redis-cli --no-auth-warning "$@"; }
  for _ in $(seq 1 60); do if [ "$(live_redis PING </dev/null 2>/dev/null)" = PONG ]; then break; fi; sleep 1; done
  # The expiries are of some days ago; here each has an hour more.
  "${fixture[@]}" redis to all | sed -E 's/^PEXPIREAT ([^ ]+) .*/PEXPIRE \1 3600000/' | live_redis >/dev/null
  state() { # everything in the live stores, as a hash
    {
      for cell in desktop saas; do docker exec "compare-test-live-$cell" pg_dump -U elsa -d elsa --data-only | grep -vE '^\\(un)?restrict'; done
      live_redis --scan </dev/null | sort | sed -E 's/(.*)/ECHO \1\nDUMP \1\nPEXPIRETIME \1/' | live_redis
      live_redis INFO commandstats </dev/null | grep -oE '^cmdstat_[a-z|]+' | grep -vE 'info|scan|ping|auth|pttl|hlen|hello|command|echo|dump|pexpiretime'
    } | sha256sum
  }

  # It must see another value and another expiry of the same key, set by a command that was there before.
  live_redis SET madeup:state 1 </dev/null >/dev/null
  live_redis PEXPIRE madeup:state 3000000 </dev/null >/dev/null
  one="$(state)"
  [ "$(state)" = "$one" ] || fail "the state changes by itself"
  live_redis SET madeup:state 2 KEEPTTL </dev/null >/dev/null
  two="$(state)"
  live_redis PEXPIRE madeup:state 2000000 </dev/null >/dev/null
  if [ "$one" = "$two" ] || [ "$(state)" = "$two" ]; then fail "a change of the live stores would not be seen"; fi
  live_redis DEL madeup:state </dev/null >/dev/null

  # A Redis that other keys come to all the time is not counted. Afterwards it is again.
  docker exec -d -e REDISCLI_AUTH=madeup-pass compare-test-live-redis sh -c \
    'i=0; while [ ! -e /tmp/stop ]; do i=$((i + 1)); redis-cli SET "madeup:new:$i" x; done; touch /tmp/stopped'
  for _ in $(seq 1 50); do [ "$(live_redis EXISTS madeup:new:5 </dev/null)" = 0 ] || break; sleep 0.1; done
  COUNT_PROJECT=compare-test-live bash "$root/deploy/hetzner/count-stores.sh" > "$t/counted" 2>&1
  grep -qx 'failed redis' "$t/counted" || fail "a Redis that changes all the time is counted"
  docker exec compare-test-live-redis touch /tmp/stop
  for _ in $(seq 1 50); do if docker exec compare-test-live-redis test -e /tmp/stopped; then break; fi; sleep 0.1; done
  live_redis --scan --pattern 'madeup:new:*' </dev/null | sed 's/^/DEL /' | live_redis >/dev/null
  COUNT_PROJECT=compare-test-live bash "$root/deploy/hetzner/count-stores.sh" > "$t/counted" 2>&1
  grep -qx 'ok redis' "$t/counted" || fail "a Redis that does not change is not counted"

  # >>> giving way
  # A migration and the counting want the same tables: the counting ends, the migration does not.
  saas() { docker exec -i compare-test-live-saas psql -X -q -t -A -v ON_ERROR_STOP=1 -U elsa -d elsa "$@"; }
  counting="$root/deploy/hetzner/count-stores.sh"
  # Copies in which each count takes a second, and one that may only take two in all.
  sed 's/count(\*) from %I\.%I/&, pg_sleep(1)/' "$counting" > "$t/slow.sh"
  sed 's/timeout -k 5 60 psql/timeout -k 5 2 psql/' "$t/slow.sh" > "$t/short.sh"
  if cmp -s "$counting" "$t/slow.sh" || cmp -s "$t/slow.sh" "$t/short.sh"; then fail "the copies are no copies"; fi
  COUNT_PROJECT=compare-test-live bash "$counting" > "$t/counted" 2>&1
  grep -qx 'ok saas' "$t/counted" || fail "without a migration the counting fails"
  # It holds the last table and then wants the first one, which the counting has by then.
  saas -c 'begin; lock table "Elsa"."WorkflowInstances" in access exclusive mode; select pg_sleep(3); alter table "Elsa"."Bookmarks" add column madeup1 int; commit' \
    > "$t/ddl" 2>&1 & ddl=$!
  sleep 1
  SECONDS=0
  COUNT_PROJECT=compare-test-live bash "$counting" > "$t/counted" 2>&1
  took=$SECONDS
  grep -qx 'failed saas' "$t/counted" || fail "the counting waits for a lock"
  if grep -q '^table saas' "$t/counted"; then fail "a part that failed has counts"; fi
  [ "$took" -le 3 ] || fail "the counting took $took s to give up"
  wait "$ddl" || fail "the migration failed: $(cat "$t/ddl")"
  # It wants a table that was counted already, while the others still are.
  COUNT_PROJECT=compare-test-live bash "$t/slow.sh" > "$t/counted" 2>&1 & slow=$!
  for _ in $(seq 1 80); do
    [ "$(saas -c "select count(*) from pg_locks where relation = '\"Elsa\".\"Bookmarks\"'::regclass and granted" </dev/null)" = 0 ] || break
    sleep 0.1
  done
  SECONDS=0
  saas -c 'alter table "Elsa"."Bookmarks" add column madeup2 int' </dev/null > "$t/ddl" 2>&1 || fail "the migration failed: $(cat "$t/ddl")"
  took=$SECONDS
  wait "$slow" || true
  [ "$took" -le 3 ] || fail "the migration waited $took s for the counting"
  grep -qx 'failed saas' "$t/counted" || fail "the counting did not give way"
  # The time limit is inside: nothing goes on in the database after it.
  COUNT_PROJECT=compare-test-live bash "$t/short.sh" > "$t/counted" 2>&1
  grep -qx 'failed saas' "$t/counted" || fail "the counting has no time limit"
  sleep 3
  [ "$(saas -c "select count(*) from pg_stat_activity where query like '%pg_sleep(1)%' and pid <> pg_backend_pid()" </dev/null)" = 0 ] \
    || fail "the counting goes on after its time"
  saas -c 'alter table "Elsa"."Bookmarks" drop column madeup1, drop column madeup2' </dev/null
  # <<< giving way

  backup from "$t0" 2026-01-01 all
  backup to "$t1" 2026-01-02 all
  "${fixture[@]}" log all > "$BUCKET_DIR/log.json"

  # Why the clock is so early: an hour before the save, some of its keys are past already.
  chmod 755 "$t"
  redis_at late $((t0 - 3600)) -v "$t/from.rdb:/made.rdb:ro"
  dropped="$(docker exec compare-test-late-redis redis-cli INFO persistence | tr -d '\r' | sed -n 's/^rdb_last_load_keys_expired://p')"
  [ "${dropped:-0}" -gt 0 ] || fail "with the clock an hour early no key was dropped: the test proves nothing"
  docker rm -fv compare-test-late-redis >/dev/null

  before="$(state)"
  sums="$(cat "$BUCKET_DIR"/2026-01-0[12]/* | sha256sum)"
  run "every kind of thing" nothing
  reported "Deletion log: read."
  reported "Live counts: finished."
  for line in "runs, desktop | 6 | 1 | 5 | 0 | 0 | 0 | 0 | 1 | 0 | 2 | 2 | 0" "runs, saas | 3 | 1 | 2 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 1 | 0" \
    "Elsa.tamma_brain_run_claims, desktop | 2 | 4 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 0 | 0" \
    "keys dpop | 4 | 0 | 4 | 0 | 0 | 0 | 0 | 0 | 4 | 0 | 0 | 0" "seats | 3 | 1 | 2 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 1 | 0" \
    "devices | 6 | 2 | 4 | 0 | 0 | 0 | 0 | 1 | 0 | 0 | 3 | 0" "keys pos | none of these | no end record | 3" \
    "runs, desktop | old enough by the rule | claim touched after the first backup | 2" \
    "keys other expiry | 2 | 2 | +0" "table desktop Elsa.Empty | 0 | 0 | +0" "table saas Elsa.Bookmarks | 1 | 2 | +1"; do
    reported "| $line |"
  done
  [ "$(state)" = "$before" ] || fail "the live stores changed"
  [ "$(cat "$BUCKET_DIR"/2026-01-0[12]/* | sha256sum)" = "$sums" ] || fail "the backups changed"

  # A broken file: the hash is right, its content is not.
  d="$BUCKET_DIR/2026-01-02"
  head -c 300 "$t/to.rdb" | gzip | age -r "$nightly" > "$d/redis.rdb.gz.age"
  manifest "$d" "$(((t1 - 60) * 1000))"
  run "a broken Redis file" Redis
  gzip -c "$t/to.rdb" | age -r "$nightly" > "$d/redis.rdb.gz.age"
  echo "no dump" | gzip | age -r "$nightly" > "$d/elsa-desktop.pgdump.gz.age"
  manifest "$d" "$(((t1 - 60) * 1000))"
  run "a broken database file" "database desktop"

  backup from "$t0" 2026-01-01 clean
  backup to "$t1" 2026-01-02 clean
  run "clean groups only" nothing
  if sed -n '/^## Look at this/,/^## All/p' "$t/report.md" | grep -E '^\| .* \| [0-9]+ \|'; then fail "something is to be looked at"; fi
  echo "madeup" > "$BUCKET_DIR/log.json"
  run "a broken deletion log" nothing
  reported "Deletion log: could not be read, or does not reach over both times."
  reported "| runs, desktop | 4 | 1 | 3 | 3 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |"
  docker image rm "$image" >/dev/null 2>&1 || true
fi

if [ "$failures" -gt 0 ]; then echo "$failures failure(s)"; exit 1; fi
echo "compare-backups: all checks passed"
