#!/usr/bin/env bash
# Compare the window functions of Bloodgres with those of PostgreSQL 18 on bench/window/statements.sql.
#
#   scripts/bench-window.sh                     target/release/bloodgres and PostgreSQL
#   scripts/bench-window.sh --bin LABEL=PATH    another Bloodgres binary (repeatable, replaces the default)
#   scripts/bench-window.sh --rounds N          best of N runs of each statement (default 5), one of those that take
#                                               a second (PostgreSQL goes over every row of some frames)
#
# Three tables: the time of each statement; the window step, which is that minus the time of statement
# 14, the same subquery without a window; and the step against a control, which sums the values the
# window computes, read from a table shaped as that of the statement, so that the price of adding them
# up is not counted. A step near or below 0 is lost in the noise. The ratio is the time of Bloodgres
# over that of PostgreSQL. Every answer is compared as well.
# PG_URL names the PostgreSQL server (it gets the tables big and answer1 to answer12); without it one is started
# in docker (fsync off, tmpfs) and removed.
set -euo pipefail
export LC_ALL=C

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DIR="$ROOT/bench/window"
BINS=() ROUNDS=5
while [ $# -gt 0 ]; do
    case "$1" in
        --bin) BINS+=("$2"); shift 2 ;;
        --rounds) ROUNDS=$2; shift 2 ;;
        *) sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
    esac
done
[ ${#BINS[@]} -gt 0 ] || BINS=("bloodgres=$ROOT/target/release/bloodgres")

TMP=$(mktemp -d "${TMPDIR:-/tmp}/bg-window.XXXXXX")
PIDS=() CONTAINER="" LABELS=() URLS=()
cleanup() {
    for p in "${PIDS[@]:-}"; do [ -z "$p" ] || kill "$p" 2>/dev/null || true; done
    [ -z "$CONTAINER" ] || docker rm -f "$CONTAINER" >/dev/null 2>&1 || true
    rm -rf "${TMP:?}"
}
trap cleanup EXIT

if [ -z "${PG_URL:-}" ]; then
    CONTAINER="bg-window-pg18-$$"
    docker run -d --name "$CONTAINER" -e POSTGRES_HOST_AUTH_METHOD=trust -p 127.0.0.1::5432 \
        --tmpfs /var/lib/postgresql:rw,size=1g pgvector/pgvector:pg18 \
        -c fsync=off -c synchronous_commit=off -c full_page_writes=off >/dev/null
    PG_URL="postgres://postgres@$(docker port "$CONTAINER" 5432/tcp | head -1)/postgres?sslmode=disable"
    # The server restarts once while it sets itself up; over TCP only the second one answers.
    for _ in $(seq 150); do psql "$PG_URL" -XqAtc 'select 1' >/dev/null 2>&1 && break; sleep 0.2; done
fi
LABELS+=(pg18) URLS+=("$PG_URL")
for spec in "${BINS[@]}"; do
    label=${spec%%=*} bin=${spec#*=}
    "$bin" serve --memory --db bench --ready-file "$TMP/$label.ready" >"$TMP/$label.log" 2>&1 &
    PIDS+=($!)
    for _ in $(seq 100); do [ -s "$TMP/$label.ready" ] && break; sleep 0.05; done
    LABELS+=("$label") URLS+=("$(sed -n 's/^TCP_URL=//p' "$TMP/$label.ready" | tr -d "'\"")")
done

for i in "${!URLS[@]}"; do
    psql "${URLS[$i]}" -Xq -v ON_ERROR_STOP=1 -f "$DIR/setup.sql" 2> >(grep -v NOTICE >&2)
done
# The controls follow the statements; every round visits every server.
cat "$DIR/statements.sql" "$DIR/controls.sql" >"$TMP/all"
for l in "${LABELS[@]}"; do seq "$(wc -l <"$TMP/all")" >"$TMP/lines.$l"; done
for round in $(seq "$ROUNDS"); do
    for i in "${!URLS[@]}"; do
        l=${LABELS[$i]}
        { echo '\timing on'; awk 'NR == FNR { run[$1] = 1; next } FNR in run' "$TMP/lines.$l" "$TMP/all"; } >"$TMP/run.sql"
        psql "${URLS[$i]}" -XAt -v ON_ERROR_STOP=1 -f "$TMP/run.sql" >"$TMP/out"
        awk '/^Time:/ { print $2 }' "$TMP/out" | paste -d ' ' "$TMP/lines.$l" - >"$TMP/now"
        cat "$TMP/now" >>"$TMP/ms.$l"
        [ "$round" = 1 ] || continue
        awk '$2 < 1000 { print $1 }' "$TMP/now" >"$TMP/lines.$l"
        grep -v '^T' "$TMP/out" >"$TMP/answers.$l"
        cmp -s "$TMP/answers.pg18" "$TMP/answers.$l" || { echo "$l answers differently:" >&2; diff "$TMP/answers.pg18" "$TMP/answers.$l" >&2 || true; exit 1; }
    done
done

# One column per server: the best time of each line.
for l in "${LABELS[@]}"; do
    awk '!($1 in m) || $2 < m[$1] { m[$1] = $2 } END { for (i = 1; i in m; i++) print m[i] }' "$TMP/ms.$l" >"$TMP/best.$l"
done
paste -d ' ' $(printf "$TMP/best.%s " "${LABELS[@]}") >"$TMP/best"
awk -v labels="${LABELS[*]}" -v rounds="$ROUNDS" '
    function table(title, last, kind,    i, j, x, pg) {
        printf "\n%-32s", title
        for (j = 1; j <= n; j++) printf j == 1 ? " %10s" : " %10s  ratio", name[j]
        print ""
        for (i = 1; i <= last; i++) {
            printf "%2d %-29s", i, what[i]
            for (j = 1; j <= n; j++) {
                x = ms[i, j] - (kind == 1 ? ms[14, j] : kind == 2 ? ms[i + 14, j] : 0)
                if (j == 1) { pg = x; printf " %10.1f", x } else printf " %10.1f %6s", x, (pg > 0 ? sprintf("%.2f", x / pg) : "-")
            }
            print ""
        }
    }
    BEGIN { n = split(labels, name, " ") }
    NR == FNR { what[FNR] = $0; next }
    { for (j = 1; j <= n; j++) ms[FNR, j] = $j }
    END {
        print "best of " rounds " runs, in ms"
        table("statement", 14, 0)
        table("window step: minus 14", 12, 1)
        table("window step: minus control", 12, 2)
    }' "$DIR/names.txt" "$TMP/best"
