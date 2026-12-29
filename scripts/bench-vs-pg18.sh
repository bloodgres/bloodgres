#!/usr/bin/env bash
# Compare Bloodgres with PostgreSQL 18 on the statements and the bulk import in bench/pg18.
#
#   scripts/bench-vs-pg18.sh                      both parts: target/release/bloodgres and PostgreSQL
#   scripts/bench-vs-pg18.sh --bin LABEL=PATH     another Bloodgres binary (repeatable, replaces the default)
#   scripts/bench-vs-pg18.sh --only TEXT          only statements whose file name contains TEXT
#   scripts/bench-vs-pg18.sh --part statements|bulk
#   scripts/bench-vs-pg18.sh --rounds N --seconds S
#
# Every round visits every server, so that noise of the machine meets all of them; medians are printed.
# PG_URL names the PostgreSQL server; without it one is started in docker (fsync off, tmpfs) and removed.
# Everything goes over loopback TCP. Needs psql and pgbench 16 or newer.
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="$ROOT/bench/pg18"
PGBIN="${PGBIN:-/usr/lib/postgresql/16/bin}"
[ -x "$PGBIN/pgbench" ] || PGBIN="$(dirname "$(command -v pgbench)")"

BINS=() ONLY="" PART=all ROUNDS=3 SECONDS_EACH=1
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) BINS+=("$2"); shift 2 ;;
        --only) ONLY=$2; shift 2 ;;
        --part) PART=$2; shift 2 ;;
        --rounds) ROUNDS=$2; shift 2 ;;
        --seconds) SECONDS_EACH=$2; shift 2 ;;
        *) sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
    esac
done
[ ${#BINS[@]} -gt 0 ] || BINS=("bloodgres=$ROOT/target/release/bloodgres")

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

TMP=$(mktemp -d "${TMPDIR:-/tmp}/bg-bench.XXXXXX")
PIDS=() CONTAINER="" LABELS=() URLS=() SPIDS=()
cleanup() {
    for p in "${PIDS[@]:-}"; do [ -z "$p" ] || kill "$p" 2>/dev/null || true; done
    [ -z "$CONTAINER" ] || docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "$TMP"
}
trap cleanup EXIT

for spec in "${BINS[@]}"; do
    label=${spec%%=*} bin=${spec#*=}
    "$bin" serve --memory --db bench --ready-file "$TMP/$label.ready" >"$TMP/$label.log" 2>&1 &
    PIDS+=($!)
    for _ in $(seq 100); do [ -s "$TMP/$label.ready" ] && break; sleep 0.05; done
    LABELS+=("$label") SPIDS+=($!) URLS+=("$(sed -n 's/^TCP_URL=//p' "$TMP/$label.ready")")
done
if [ -z "${PG_URL:-}" ]; then
    CONTAINER="bg-bench-pg18-$$"
    PG_URL="$(pg_start "$CONTAINER" 2g pgvector/pgvector:pg18)/postgres?sslmode=disable"
    for _ in $(seq 100); do "$PGBIN/psql" "$PG_URL" -qAtc 'select 1' >/dev/null 2>&1 && break; sleep 0.2; done
    sleep 1
fi
LABELS+=(pg18) URLS+=("$PG_URL") SPIDS+=("")

sql() { "$PGBIN/psql" "$1" -X -q -At -v ON_ERROR_STOP=1 "${@:2}" 2> >(grep -v NOTICE >&2); }
median() { sort -g | awk '{ v[NR] = $1 } END { if (NR == 0) print "nan"; else print (NR % 2) ? v[(NR + 1) / 2] : (v[NR / 2] + v[NR / 2 + 1]) / 2 }'; }
mem() { awk -v k="$2:" '$1 == k { printf "%.0f", $2 / 1024 }' "/proc/$1/status"; }
# PostgreSQL marks the rows of a commit as visible to all only once the commit is on disk, and with
# synchronous_commit off that is not at once: a VACUUM straight after the load sets no page of the
# visibility map, index-only scans then go to the table for every row, and PostgreSQL is half as fast
# as it is a minute later on whatever counts or joins by an index. A checkpoint first makes the VACUUM
# count, so that PostgreSQL is measured as a database that has been up for a while.
settled() { # index of a server: vacuum and analyze what was just loaded
    [ "${LABELS[$1]}" != pg18 ] || sql "${URLS[$1]}" -c checkpoint >/dev/null
    sql "${URLS[$1]}" -c "vacuum analyze $2" >/dev/null
}

# One line per measurement; ratio is always "how many times faster than pg18".
report() { # title, file prefix, higher|lower is better
    printf '%-28s' "$1"
    local pg
    pg=$(median <"$2.pg18")
    for l in "${LABELS[@]}"; do
        local v r
        v=$(cat "$2.$l" 2>/dev/null | median)
        r=$(awk -v a="$v" -v b="$pg" -v h="$3" 'BEGIN { if (a + 0 == 0 || b + 0 == 0) print "-"; else printf "%.2fx", h == "higher" ? a / b : b / a }')
        if [ "$l" = pg18 ]; then printf ' %12s' "$v"; else printf ' %12s %9s' "$v" "$r"; fi
    done
    echo
}
header() {
    printf '%-28s' "$1"
    for l in "${LABELS[@]}"; do if [ "$l" = pg18 ]; then printf ' %12s' "$l"; else printf ' %12s %9s' "$l" "vs pg18"; fi; done
    echo
}

if [ "$PART" != bulk ]; then
    for round in $(seq "$ROUNDS"); do
        for f in "$DIR"/statements/*"$ONLY"*.sql; do
            for i in "${!URLS[@]}"; do
                # Every statement meets the table as the load left it. What the updates and inserts of
                # one leave behind is not what the next one reads: PostgreSQL's index-only scans pay
                # for the pages they touched, and it came out up to five times slower on the join.
                sql "${URLS[$i]}" -f "$DIR/schema.sql"; settled "$i" items
                "$PGBIN/pgbench" -n -M prepared -c 1 -T "$SECONDS_EACH" -f "$f" "${URLS[$i]}" 2>"$TMP/err" |
                    awk '/^tps/ { printf "%.0f\n", $3 }' >>"$TMP/s.$(basename "$f" .sql).${LABELS[$i]}" || cat "$TMP/err" >&2
            done
        done
    done
    header "statement (tps)"
    for f in "$DIR"/statements/*"$ONLY"*.sql; do n=$(basename "$f" .sql); report "$n" "$TMP/s.$n" higher; done
fi

if [ "$PART" != statements ]; then
    "$DIR/bulk_import.sh" >"$TMP/bulk.sql"
    phases=()
    for round in $(seq "$ROUNDS"); do
        for i in "${!URLS[@]}"; do
            l=${LABELS[$i]}
            sql "${URLS[$i]}" -f "$DIR/bulk_schema.sql"
            settled "$i" ""
            [ -z "${SPIDS[$i]}" ] || { sleep 0.2; mem "${SPIDS[$i]}" VmRSS >"$TMP/rss0.$l"; echo 5 >"/proc/${SPIDS[$i]}/clear_refs"; }
            # Up to a failure the phases still count, but there is no total then.
            ok=1
            sql "${URLS[$i]}" -f "$TMP/bulk.sql" >"$TMP/out.$l" || { ok=0; echo "bulk: $l failed in phase $(awk '$1 == "@" { p = $2 } END { print p }' "$TMP/out.$l")" >&2; }
            [ -z "${SPIDS[$i]}" ] || { sleep 0.5; echo "$l round $round: RSS MiB before $(cat "$TMP/rss0.$l"), peak $(mem "${SPIDS[$i]}" VmHWM), after $(mem "${SPIDS[$i]}" VmRSS)" >>"$TMP/mem"; }
            grep -v '^@' "$TMP/out.$l" >"$TMP/answers.$l" || true
            awk -v t="$TMP/b" -v l="$l" -v ok="$ok" '$1 == "@" { if (name) { d = $3 - last; printf "%.3f\n", d >> (t "." name "." l); if (name !~ /^reset/) sum += d } name = $2; last = $3 }
                END { if (ok) printf "%.3f\n", sum >> (t ".total." l) }' "$TMP/out.$l"
            cmp -s "$TMP/answers.$l" "$TMP/answers.${LABELS[0]}" || { echo "bulk: $l answers differently from ${LABELS[0]}:" >&2; diff "$TMP/answers.${LABELS[0]}" "$TMP/answers.$l" >&2 || true; }
        done
    done
    header "bulk phase (s)"
    for p in $(awk '$1 == "@" && $2 != "end" { print $2 }' "$TMP/out.pg18") total; do report "$p" "$TMP/b.$p" lower; done
    cat "$TMP/mem"
fi
