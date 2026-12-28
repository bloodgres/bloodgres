#!/usr/bin/env bash
# Print the bulk scenario as a psql script: an import of 5,000 rows in one transaction, its duplicate
# checks, and its undo, once by DELETE and once by ROLLBACK. Lines "@ phase time" separate the phases;
# all other output is the answers, which every server must give alike.
set -euo pipefail
awk '
function phase(n) { printf "\\echo @ %s `date +%%s.%%N`\n", n }
function row(i, tag) { return sprintf("(%d, %d, %d, %d, '\''%s%d'\'', '\''2026-06-%02d'\'', %d.%02d, '\''memo %d'\'', '\''{\"n\": %d}'\'')", 1 + i % 20, 1 + i % 1000, 1 + i % 200, tag == "S" ? 1 : 2, tag, i, 1 + i % 28, i, i % 100, i, i) }
function cols() { return "(firm_id, partner_id, account_id, import_id, doc, booked, amount, memo, meta)" }
function import_rows(    i, j) {
    phase("insert_single_row")
    for (i = 1; i <= 2500; i++) printf "insert into ledger %s values %s;\n", cols(), row(i, "S")
    phase("insert_multi_row")
    for (i = 2501; i <= 5000; i += 100) {
        printf "insert into ledger %s values ", cols()
        for (j = i; j < i + 100; j++) printf "%s%s", (j > i ? ", " : ""), row(j, "M")
        print ";"
    }
    phase("insert_select_tags")
    print "insert into ledger_tags (ledger_id, tag) select id, '\''new'\'' from ledger where import_id in (1, 2);"
}
function checks(    i, k, n) {
    phase("duplicate_check_per_row")
    for (i = 1; i <= 5000; i++) printf "select id > 0 from ledger where firm_id = %d and doc = '\''%s%d'\'';\n", 1 + i % 20, (i % 2 ? "OLD" : (i <= 2500 ? "S" : "M")), i
    phase("duplicate_check_any")
    for (n = 250; n <= 4000; n *= 2) {
        printf "select count(*) from ledger where firm_id = 3 and doc = any($1) \\bind '\''{"
        for (k = 1; k <= n; k++) printf "%sOLD%d", (k > 1 ? "," : ""), k * 3
        print "}'\'' \\g"
        printf "select count(*), sum(amount) from ledger where id = any($1::bigint[]) \\bind '\''{"
        for (k = 1; k <= n; k++) printf "%s%d", (k > 1 ? "," : ""), (k * 7919) % 20000 + 1
        print "}'\'' \\g"
        printf "select count(*) from ledger where memo = any($1) \\bind '\''{"
        for (k = 1; k <= n; k++) printf "%smemo %d", (k > 1 ? "," : ""), k * 5
        print "}'\'' \\g"
    }
    phase("on_conflict_do_nothing")
    for (i = 1; i <= 1000; i++) printf "insert into ledger %s values %s on conflict (firm_id, doc) do nothing;\n", cols(), row(i, "S")
}
function changes(    i) {
    phase("update_per_row")
    for (i = 1; i <= 1000; i++) printf "update ledger set memo = '\''changed'\'', amount = amount + 1 where firm_id = %d and doc = '\''S%d'\'';\n", 1 + i % 20, i
    phase("update_bulk")
    print "update ledger set amount = amount * 2 where import_id = 2;"
    phase("savepoint_per_row")
    for (i = 1; i <= 500; i++) printf "savepoint s;\nupdate ledger set memo = '\''tried'\'' where firm_id = %d and doc = '\''S%d'\'';\nrollback to savepoint s;\nrelease savepoint s;\n", 1 + i % 20, i
}
function answer() { print "select count(*), sum(amount), count(distinct doc) from ledger;\nselect count(*) from ledger_tags;" }
BEGIN {
    print "begin;"
    import_rows(); checks(); changes()
    phase("report"); answer()
    phase("undo_by_delete")
    print "delete from ledger_tags where ledger_id in (select id from ledger where import_id in (1, 2));"
    print "delete from ledger where import_id in (1, 2);"
    print "commit;"
    phase("after_delete"); answer()
    print "begin;"
    import_rows()
    phase("undo_by_rollback")
    print "rollback;"
    phase("after_rollback"); answer()
    phase("end")
}'
