#!/usr/bin/env bash
# Proves that an encrypted move backup is the original and can be restored:
# decrypts it, compares its SHA-256 with the original's, and restores it into a
# throwaway PostgreSQL without a network, first empty, then over itself with the
# flags a real restore uses.
#
#   check-move-backup.sh <file.age> <key-file> <sha256 of the original>
#
# Prints "CHECKED tables=<n> rows=<n>". Runs on the runner, never on the server.
set -euo pipefail
enc="$1" key="$2" want="$3"
umask 077
work="$(mktemp -d)"
c=""
trap 'if [ -n "$c" ]; then docker rm -fv "$c" >/dev/null 2>&1 || true; fi; rm -rf -- "${work:?}"' EXIT
die() { echo "::error::$1" >&2; exit 1; }

age -d -i "$key" -o "$work/dump.gz" "$enc" || die "could not decrypt"
[ "$(sha256sum "$work/dump.gz" | cut -d' ' -f1)" = "$want" ] || die "the decrypted copy differs from the original"
gunzip -c "$work/dump.gz" > "$work/dump" || die "the backup is damaged"

c="$(docker run -d --network none -e POSTGRES_HOST_AUTH_METHOD=trust \
  -e POSTGRES_USER=elsa -e POSTGRES_DB=elsa postgres:16-alpine@sha256:e7642ac3e515e24afb33f63eb6a21f3326e4c0ae6110129f5ef206ee48502c93)"
ready=0
# The image starts a temporary server first, then restarts; wait for the real one.
for _ in $(seq 1 90); do
  logs="$(docker logs "$c" 2>&1)"
  if grep -q 'PostgreSQL init process complete' <<<"$logs" && docker exec "$c" pg_isready -U elsa -d elsa -q; then ready=1; break; fi
  sleep 1
done
[ "$ready" = 1 ] || die "the throwaway database did not start"
# A database message can quote rows, and this log is public: messages go to $work only.
docker exec -i "$c" pg_restore -U elsa -d elsa --no-owner --exit-on-error < "$work/dump" >"$work/log" 2>&1 || die "the restore failed"
docker exec -i "$c" pg_restore -U elsa -d elsa --clean --if-exists --no-owner --exit-on-error < "$work/dump" >"$work/log" 2>&1 \
  || die "the restore over an existing database failed"
# Every table of the archive must be there; rows are counted one by one, not estimated.
counts="$(docker exec "$c" psql -U elsa -d elsa -X -At -v ON_ERROR_STOP=1 -c \
  "select count(*), coalesce(sum((xpath('/row/n/text()', query_to_xml(format('select count(*) as n from %I.%I', schemaname, tablename), false, true, '')))[1]::text::bigint), 0) from pg_tables where schemaname not in ('pg_catalog', 'information_schema')" 2>"$work/log")" || die "could not count the restored rows"
elsa="$(docker exec "$c" psql -U elsa -d elsa -X -At -v ON_ERROR_STOP=1 -c \
  "select count(distinct tablename) from pg_tables where schemaname = 'Elsa' and tablename in ('WorkflowDefinitions', 'WorkflowInstances', 'Bookmarks')" 2>"$work/log")" || die "could not read the restored tables"
tables="${counts%%|*}" rows="${counts##*|}"
listed="$(docker exec -i "$c" pg_restore -l < "$work/dump" 2>"$work/log" | awk '$4 == "TABLE" && $5 != "DATA" { n++ } END { print n + 0 }')"
[[ "$tables" =~ ^[0-9]+$ && "$rows" =~ ^[0-9]+$ ]] || die "could not count the restored rows"
if [ "$tables" -lt 1 ] || [ "$tables" != "$listed" ]; then die "the restore has $tables tables, the backup $listed"; fi
[ "$elsa" = 3 ] || die "the restored database is not an Elsa database"
echo "CHECKED tables=$tables rows=$rows"
