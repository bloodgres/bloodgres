#!/usr/bin/env bash
# How throughput grows with the number of databases in use: one pgbench client for each of N databases of one
# server, all at once, for bloodgres in memory and for PostgreSQL 18 in a container (issue #2).
#
#   scripts/bench-concurrency.sh
#
# SERVERS   what to measure, as NAME=PATH-TO-bloodgres, NAME=PATH*N for N servers with one database each, or
#           NAME=postgres://...  (default: this checkout's release build, and pg18=docker)
# COUNTS    numbers of databases (default "1 3 8")
# SCRIPTS   of bench/concurrency (default "pk scan txn")
# SECS      length of a run (default 2)
# ROUNDS    runs of each, interleaved; the median counts (default 1)
#
# Needs pgbench and psql, and docker for PostgreSQL. A run needs two cores per database: with fewer the numbers
# show the machine, not the server.
set -euo pipefail
export LC_ALL=C
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PATH="$PATH:$(ls -d /usr/lib/postgresql/*/bin 2>/dev/null | tail -1)"
SERVERS=${SERVERS:-"bloodgres=$ROOT/target/release/bloodgres pg18=docker"}
COUNTS=${COUNTS:-1 3 8}
SCRIPTS=${SCRIPTS:-pk scan txn}
SECS=${SECS:-2}
ROUNDS=${ROUNDS:-1}
IMAGE=${IMAGE:-pgvector/pgvector:pg18}
MAX=0
for n in $COUNTS; do [ "$n" -gt "$MAX" ] && MAX=$n; done

TMP=$(mktemp -d)
CONTAINER=""
PIDS=()
cleanup() {
    for p in "${PIDS[@]:-}"; do [ -n "$p" ] && kill "$p" 2>/dev/null || true; done
    [ -n "$CONTAINER" ] && docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

# start NAME PATH INDEX DB... : a bloodgres server; its URL without the database goes to $TMP/NAME.INDEX.url
start() {
    local name=$1 bin=$2 at=$3 args=() db
    shift 3
    for db in "$@"; do args+=(--db "$db"); done
    "$bin" serve --memory "${args[@]}" --ready-file "$TMP/$name.$at.ready" >"$TMP/$name.$at.log" 2>&1 &
    PIDS+=($!)
    echo $! >>"$TMP/$name.pids"
    for _ in $(seq 100); do [ -s "$TMP/$name.$at.ready" ] && break; sleep 0.1; done
    sed -n 's/^TCP_URL=//p' "$TMP/$name.$at.ready" | head -1 | tr -d "'\"" | sed -E 's#/[^/?]*(\?.*)?$##' >"$TMP/$name.$at.url"
    [ -s "$TMP/$name.$at.url" ] || { echo "$name did not start" >&2; cat "$TMP/$name.$at.log" >&2; exit 1; }
}

# url NAME I : the URL of database I
url() {
    if [ -f "$TMP/$1.each" ]; then echo "$(cat "$TMP/$1.$2.url")/bench$2"; else echo "$(cat "$TMP/$1.0.url")/bench$2"; fi
}

# PostgreSQL gets the host's network, not a published port: docker's port proxy costs about 75 us a
# round trip (`select 1`: 10,000 a second instead of 25,000), which makes it look two to four times
# slower than it is on small statements. Elsewhere than Linux, where docker has no host network, the
# port is published and the numbers of small statements flatter Bloodgres.
pg_start() { # container name, tmpfs size, image -> the server's URL without a database
    local port
    if [ "$(uname -s)" = Linux ]; then
        for port in $(shuf -i 20000-60000 -n 50); do (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null || break; done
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

NAMES=()
for spec in $SERVERS; do
    name=${spec%%=*}
    what=${spec#*=}
    NAMES+=("$name")
    case $what in
        docker)
            CONTAINER=bench-concurrency-$$
            pg_start "$CONTAINER" 2g "$IMAGE" >"$TMP/$name.0.url"
            for _ in $(seq 100); do psql -qtc 'select 1' "$(cat "$TMP/$name.0.url")/postgres" >/dev/null 2>&1 && break; sleep 0.2; done
            sleep 1 # the image restarts the server once
            for _ in $(seq 100); do psql -qtc 'select 1' "$(cat "$TMP/$name.0.url")/postgres" >/dev/null 2>&1 && break; sleep 0.2; done
            ;;
        postgres://* | postgresql://*) echo "${what%/}" >"$TMP/$name.0.url" ;;
        *\**)
            touch "$TMP/$name.each"
            for i in $(seq "$MAX"); do start "$name" "${what%\**}" "$i" "bench$i"; done
            ;;
        *) start "$name" "$what" 0 $(seq -f 'bench%g' "$MAX") ;;
    esac
    if [ ! -f "$TMP/$name.pids" ]; then
        for i in $(seq "$MAX"); do psql -qXc "create database bench$i" "$(cat "$TMP/$name.0.url")/postgres" >/dev/null; done
    fi
    for i in $(seq "$MAX"); do
        PGOPTIONS='-c client_min_messages=warning' psql -qX -v ON_ERROR_STOP=1 -f "$ROOT/bench/concurrency/schema.sql" "$(url "$name" "$i")" >/dev/null &
    done
    for i in $(seq "$MAX"); do wait -n || { echo "loading $name failed" >&2; exit 1; }; [ "$i" ] || true; done 2>/dev/null || true
    for i in $(seq "$MAX"); do
        [ "$(psql -qtAXc 'select count(*) from items' "$(url "$name" "$i")")" = 20000 ] || { echo "$name: bench$i was not loaded" >&2; exit 1; }
    done
done

# CPU time of a server in ticks, 0 if it is not ours to see
ticks() {
    local sum=0 p t
    if [ -f "$TMP/$1.pids" ]; then
        while read -r p; do t=$(awk '{ print $14 + $15 }' "/proc/$p/stat" 2>/dev/null || echo 0); sum=$((sum + t)); done <"$TMP/$1.pids"
    fi
    echo "$sum"
}

# one NAME SCRIPT N : appends "total per-db... cpu" to a file
one() {
    local name=$1 script=$2 n=$3 i before after jobs=()
    before=$(ticks "$name")
    for i in $(seq "$n"); do
        pgbench -n -M prepared -c 1 -j 1 -T "$SECS" -f "$ROOT/bench/concurrency/$script.sql" "$(url "$name" "$i")" >"$TMP/out.$i" 2>"$TMP/err.$i" &
        jobs+=($!)
    done
    for i in "${jobs[@]}"; do wait "$i" || { cat "$TMP"/err.* >&2; exit 1; }; done
    after=$(ticks "$name")
    for i in $(seq "$n"); do sed -n 's/^tps = \([0-9.]*\).*/\1/p' "$TMP/out.$i"; done |
        awk -v t=$((after - before)) -v hz="$(getconf CLK_TCK)" -v secs="$SECS" \
            '{ s += $1; if (min == "" || $1 < min) min = $1; if ($1 > max) max = $1 } END { printf "%.1f %.1f %.1f %.1f\n", s, min, max, t / hz * 1e6 / (s * secs) }' \
            >>"$TMP/res.$name.$script.$n"
}

echo "$(nproc) cores, load $(cut -d' ' -f1 /proc/loadavg), $ROUNDS round(s) of ${SECS}s"
for _ in $(seq "$ROUNDS"); do
    for script in $SCRIPTS; do for n in $COUNTS; do for name in "${NAMES[@]}"; do one "$name" "$script" "$n"; done; done; done
done

median() { sort -n -k1 "$1" | awk '{ l[NR] = $0 } END { print l[int((NR + 1) / 2)] }'; }
printf '%-6s %-12s %4s %12s %8s %22s %12s\n' script server dbs 'total tps' scaling 'per database' 'cpu us/txn'
for script in $SCRIPTS; do
    for name in "${NAMES[@]}"; do
        one_db=""
        for n in $COUNTS; do
            read -r total min max cpu <<<"$(median "$TMP/res.$name.$script.$n")"
            [ -n "$one_db" ] || one_db=$total
            printf '%-6s %-12s %4s %12s %7sx %22s %12s\n' "$script" "$name" "$n" "$total" "$(awk "BEGIN { printf \"%.2f\", $total / $one_db }")" "$min..$max" "$([ -f "$TMP/$name.pids" ] && echo "$cpu" || echo -)"
        done
    done
done
