#!/usr/bin/env bash
# Compare Bloodgres with PostgreSQL 18 on the test-in-a-transaction shape (bench/test-txn):
# BEGIN, 12 statements over 5 tables, ROLLBACK — for 1 worker and 8 workers (one database each).
#
#   scripts/bench-test-txn.sh                      target/release/bloodgres and PostgreSQL 18
#   scripts/bench-test-txn.sh --bin LABEL=PATH     another Bloodgres binary (repeatable, replaces the default)
#   scripts/bench-test-txn.sh --workers "1 8"      worker counts (default "1 8")
#   scripts/bench-test-txn.sh --rounds N           rounds per worker count (default 3)
#   scripts/bench-test-txn.sh --seconds S          duration of each pgbench run (default 4)
#
# Every round visits every server back to back; medians are printed.
# PG_URL names the PostgreSQL server (base URL without database, or ending in /postgres); without it
# one is started in docker (host network, fsync off, tmpfs) and removed. Everything goes over loopback TCP.
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="$ROOT/bench/test-txn"
PGBIN="${PGBIN:-/usr/lib/postgresql/16/bin}"
[ -x "$PGBIN/pgbench" ] || PGBIN="$(dirname "$(command -v pgbench)")"

BINS=() WORKERS="1 8" ROUNDS=3 SECONDS_EACH=4
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) BINS+=("$2"); shift 2 ;;
        --workers) WORKERS=$2; shift 2 ;;
        --rounds) ROUNDS=$2; shift 2 ;;
        --seconds) SECONDS_EACH=$2; shift 2 ;;
        *) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
    esac
done
[ ${#BINS[@]} -gt 0 ] || BINS=("bloodgres=$ROOT/target/release/bloodgres")

MAX=0
for n in $WORKERS; do [ "$n" -gt "$MAX" ] && MAX=$n; done

# PostgreSQL gets the host's network, not a published port: docker's port proxy costs about 75 us a
# round trip, which makes it look two to four times slower than it is on small statements.
pg_start() { # container name, tmpfs size, image -> the server's URL without a database
    local port
    if [ "$(uname -s)" = Linux ]; then
        if [ -n "${PG_PORT:-}" ]; then
            port="$PG_PORT"
        else
            for port in $(shuf -i 20000-60000 -n 50); do (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null || break; done
        fi
        docker run -d --name "$1" --network host -e POSTGRES_HOST_AUTH_METHOD=trust \
            --tmpfs "/var/lib/postgresql:rw,size=$2" "$3" \
            -c fsync=off -c synchronous_commit=off -c full_page_writes=off \
            -c "port=$port" -c listen_addresses=127.0.0.1 >/dev/null
        echo "postgres://postgres@127.0.0.1:$port"
    else
        echo "warning: PostgreSQL is behind docker's port proxy here; small statements look slower than they are" >&2
        docker run -d --name "$1" -e POSTGRES_HOST_AUTH_METHOD=trust -p 127.0.0.1::5432 \
            --tmpfs "/var/lib/postgresql:rw,size=$2" "$3" \
            -c fsync=off -c synchronous_commit=off -c full_page_writes=off >/dev/null
        echo "postgres://postgres@$(docker port "$1" 5432/tcp | head -1)"
    fi
}

TMP=$(mktemp -d "${TMPDIR:-/tmp}/bg-test-txn.XXXXXX")
PIDS=() CONTAINER="" LABELS=() BASES=() OWN_PG_DBS=() PG_ADMIN=""
cleanup() {
    for p in "${PIDS[@]:-}"; do [ -z "$p" ] || kill "$p" 2>/dev/null || true; done
    if [ -n "$PG_ADMIN" ] && [ ${#OWN_PG_DBS[@]} -gt 0 ]; then
        for db in "${OWN_PG_DBS[@]}"; do
            "$PGBIN/psql" "$PG_ADMIN" -X -q -c "drop database if exists $db" >/dev/null 2>&1 || true
        done
    fi
    [ -z "$CONTAINER" ] || docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

DB_PREFIX="bench"
DB_ARGS=()
for i in $(seq "$MAX"); do DB_ARGS+=(--db "${DB_PREFIX}${i}"); done

for spec in "${BINS[@]}"; do
    label=${spec%%=*} bin=${spec#*=}
    "$bin" serve --memory "${DB_ARGS[@]}" --ready-file "$TMP/$label.ready" >"$TMP/$label.log" 2>&1 &
    PIDS+=($!)
    for _ in $(seq 100); do [ -s "$TMP/$label.ready" ] && break; sleep 0.05; done
    base=$(sed -n 's/^TCP_URL=//p' "$TMP/$label.ready" | head -1 | tr -d "'\"" | sed -E 's#/[^/?]*(\?.*)?$##')
    [ -n "$base" ] || { echo "$label did not start" >&2; cat "$TMP/$label.log" >&2; exit 1; }
    LABELS+=("$label") BASES+=("$base")
done

if [ -z "${PG_URL:-}" ]; then
    CONTAINER="bg-test-txn-pg18-$$"
    PG_BASE="$(pg_start "$CONTAINER" 2g pgvector/pgvector:pg18)"
    for _ in $(seq 100); do "$PGBIN/psql" "$PG_BASE/postgres?sslmode=disable" -qAtc 'select 1' >/dev/null 2>&1 && break; sleep 0.2; done
    sleep 1
    for _ in $(seq 100); do "$PGBIN/psql" "$PG_BASE/postgres?sslmode=disable" -qAtc 'select 1' >/dev/null 2>&1 && break; sleep 0.2; done
else
    PG_BASE=$(printf '%s' "$PG_URL" | sed -E 's#/[^/?]*(\?.*)?$##')
    DB_PREFIX="i10_bench_$$_"
    PG_ADMIN="$PG_BASE/postgres?sslmode=disable"
fi
LABELS+=(pg18) BASES+=("$PG_BASE")

sql() { "$PGBIN/psql" "$1" -X -q -At -v ON_ERROR_STOP=1 "${@:2}" 2> >(grep -v NOTICE >&2); }
median() { sort -g | awk '{ v[NR] = $1 } END { if (NR == 0) print "nan"; else print (NR % 2) ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2 }'; }

db_url() { # server index, db number (1..MAX)
    local idx=$1 n=$2 prefix="bench"
    if [ "${LABELS[$idx]}" = pg18 ]; then prefix="$DB_PREFIX"; fi
    echo "${BASES[$idx]}/${prefix}${n}?sslmode=disable"
}

# Load schema and seed into every database; checkpoint and vacuum analyze PostgreSQL so its
# visibility map is set before any measurement.
for idx in "${!LABELS[@]}"; do
    if [ "${LABELS[$idx]}" = pg18 ]; then
        for n in $(seq "$MAX"); do
            sql "${BASES[$idx]}/postgres?sslmode=disable" -c "create database ${DB_PREFIX}${n}" >/dev/null
            [ -z "$PG_ADMIN" ] || OWN_PG_DBS+=("${DB_PREFIX}${n}")
        done
    fi
    for n in $(seq "$MAX"); do
        sql "$(db_url "$idx" "$n")" -f "$DIR/schema.sql" >/dev/null &
    done
    for n in $(seq "$MAX"); do wait -n || { echo "loading ${LABELS[$idx]} failed" >&2; exit 1; }; done
    if [ "${LABELS[$idx]}" = pg18 ]; then
        sql "${BASES[$idx]}/postgres?sslmode=disable" -c checkpoint >/dev/null
        for n in $(seq "$MAX"); do
            sql "$(db_url "$idx" "$n")" -c "vacuum analyze" >/dev/null
        done
    fi
done

run_one() { # server index, worker count
    local idx=$1 w=$2 l=${LABELS[$1]} jobs=() n
    if [ "$l" = pg18 ]; then
        for n in $(seq "$w"); do
            sql "$(db_url "$idx" "$n")" -c "vacuum analyze" >/dev/null
        done
    fi
    for n in $(seq "$w"); do
        "$PGBIN/pgbench" -n -M prepared -c 1 -j 1 -T "$SECONDS_EACH" -f "$DIR/test.sql" "$(db_url "$idx" "$n")" \
            >"$TMP/out.$n" 2>"$TMP/err.$n" &
        jobs+=($!)
    done
    for p in "${jobs[@]}"; do
        wait "$p" || { cat "$TMP"/err.* >&2; exit 1; }
    done
    for n in $(seq "$w"); do
        sed -n 's/^tps = \([0-9.]*\).*/\1/p' "$TMP/out.$n"
    done | awk '{ s += $1 } END { printf "%.1f\n", s }' >>"$TMP/res.$w.$l"
}

for round in $(seq "$ROUNDS"); do
    for w in $WORKERS; do
        for idx in "${!LABELS[@]}"; do
            run_one "$idx" "$w"
        done
    done
done

printf '%-28s' "test-txn (tps)"
for l in "${LABELS[@]}"; do
    if [ "$l" = pg18 ]; then printf ' %12s' "$l"; else printf ' %12s %9s' "$l" "vs pg18"; fi
done
echo
for w in $WORKERS; do
    printf '%-28s' "${w} worker(s)"
    pg=$(median <"$TMP/res.$w.pg18")
    for l in "${LABELS[@]}"; do
        v=$(median <"$TMP/res.$w.$l")
        r=$(awk -v a="$v" -v b="$pg" 'BEGIN { if (a + 0 == 0 || b + 0 == 0) print "-"; else printf "%.2fx", a / b }')
        if [ "$l" = pg18 ]; then printf ' %12s' "$v"; else printf ' %12s %9s' "$v" "$r"; fi
    done
    echo
done
