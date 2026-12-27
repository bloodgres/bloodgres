#include "bloodgres_client.h" /* single-header C11 client over the in-process C ABI */
#include <stdio.h>

int main(void) {
    bg_db_t *db = bg_open_memory();
    bg_exec(db, "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)");
    bg_exec(db, "INSERT INTO kv VALUES ('greeting', 'hello')");

    bg_result_t *res = bg_query(db, "SELECT v FROM kv WHERE k = 'greeting'");
    if (bg_result_ok(res)) {
        printf("%s\n", bg_result_value(res, 0, 0));
    }
    bg_result_free(res);
    bg_close(db);
    return 0;
}
