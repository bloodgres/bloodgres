#!/usr/bin/env bash
# Play consecutive synthetic test-suite runs against one long-lived `bloodgres serve --memory`
# process (issue #8) and fail when the last run slows down or resident memory keeps climbing.
#
#   scripts/soak-long-lived.sh                         all 4 start-of-run steps against target/release/bloodgres
#   scripts/soak-long-lived.sh --bin PATH              test another bloodgres binary
#   scripts/soak-long-lived.sh --reset MODE            one of: none, truncate, drop-tables, drop-db, all
#   scripts/soak-long-lived.sh --runs N --tests-per-db M --transport tcp|uds
#   scripts/soak-long-lived.sh --no-drain --pool-size N --wide-schema   extra soak.py stress flags
#   scripts/soak-long-lived.sh --no-fail               print results without failing on thresholds
set -euo pipefail
export LC_ALL=C PGHOST=/nonexistent

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$ROOT/target/release/bloodgres"
RESET=all
RUNS=5
TESTS_PER_DB=200
BULK_EVERY=40
BULK_ROWS=5000
DDL_EVERY=10
ABRUPT_EVERY=12
TRANSPORT=tcp
NO_FAIL=""
EXTRA_ARGS=()

while [ $# -gt 0 ]; do
    case "$1" in
        --bin) BIN=$2; shift 2 ;;
        --reset) RESET=$2; shift 2 ;;
        --runs) RUNS=$2; shift 2 ;;
        --tests-per-db) TESTS_PER_DB=$2; shift 2 ;;
        --bulk-every) BULK_EVERY=$2; shift 2 ;;
        --bulk-rows) BULK_ROWS=$2; shift 2 ;;
        --ddl-every) DDL_EVERY=$2; shift 2 ;;
        --abrupt-every) ABRUPT_EVERY=$2; shift 2 ;;
        --transport) TRANSPORT=$2; shift 2 ;;
        --no-fail) NO_FAIL="--no-fail"; shift ;;
        -h | --help) sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) EXTRA_ARGS+=("$1"); shift ;;
    esac
done

[ -x "$BIN" ] || { echo "soak: binary not executable: $BIN" >&2; exit 2; }

if [ "$RESET" = all ]; then
    MODES=(none truncate drop-tables drop-db)
else
    MODES=("$RESET")
fi

TMP=$(mktemp -d "${TMPDIR:-/tmp}/bg-soak.XXXXXX")
SPID=""
cleanup() {
    if [ -n "$SPID" ]; then
        kill "$SPID" 2>/dev/null || true
        wait "$SPID" 2>/dev/null || true
        SPID=""
    fi
    rm -rf "$TMP"
}
trap cleanup EXIT

rc=0
for mode in "${MODES[@]}"; do
    echo "=== soak: bin=$BIN mode=$mode transport=$TRANSPORT ==="
    ready="$TMP/$mode.ready"
    log="$TMP/$mode.log"
    rm -f "$ready" "$log"
    "$BIN" serve --memory \
        --user app \
        --extension vector --extension unaccent --extension pg_trgm \
        --db soak_1 --db soak_2 --db soak_3 \
        --ready-file "$ready" >"$log" 2>&1 &
    SPID=$!
    for _ in $(seq 400); do [ -s "$ready" ] && break; sleep 0.05; done
    [ -s "$ready" ] || { echo "soak: server did not start" >&2; cat "$log" >&2; exit 2; }

    if [ "$TRANSPORT" = uds ]; then
        URL=$(sed -n 's/^UDS_URL=//p' "$ready" | head -1)
    else
        URL=$(sed -n 's/^TCP_URL=//p' "$ready" | head -1)
    fi
    [ -n "$URL" ] || { echo "soak: missing URL in $ready" >&2; cat "$ready" >&2; exit 2; }

    cmd=(python3 "$ROOT/bench/soak/soak.py"
        --url "$URL"
        --admin-url "$URL"
        --pid "$SPID"
        --dbs "soak_1,soak_2,soak_3"
        --user app
        --extensions "vector,unaccent,pg_trgm"
        --reset "$mode"
        --runs "$RUNS"
        --tests-per-db "$TESTS_PER_DB"
        --bulk-every "$BULK_EVERY"
        --bulk-rows "$BULK_ROWS"
        --ddl-every "$DDL_EVERY"
        --abrupt-every "$ABRUPT_EVERY")
    [ -z "$NO_FAIL" ] || cmd+=("$NO_FAIL")
    [ ${#EXTRA_ARGS[@]} -eq 0 ] || cmd+=("${EXTRA_ARGS[@]}")
    if ! "${cmd[@]}"; then
        rc=1
    fi

    kill "$SPID" 2>/dev/null || true
    wait "$SPID" 2>/dev/null || true
    SPID=""
done

exit "$rc"
