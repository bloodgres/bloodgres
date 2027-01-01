/*
 * example.c — Live verification suite for the C11 Bloodgres connector.
 *
 * Exercises:
 *   1. In-memory open, ABI version, BackendKeyData, DDL/DML/NULL handling
 *   2. pgvector HNSW index & cosine nearest-neighbor search (<=>)
 *   3. JSONB operators (@>, ->>, jsonb_set)
 *   4. Large result (> initial 4 KiB rx buffer) triggering BLOODGRES_BUF_SMALL
 *   5. Copy-on-Write bg_snapshot() & bg_branch() isolation
 *   6. Consistent bg_dump_image() & bg_load_image() round-trip + corruption check
 *   7. statement_timeout returning SQLSTATE 57014 + session recovery
 *   8. SQLSTATE errors (23505 unique, 23514 CHECK, 42P01 undefined_table)
 *   9. bg_cancel_query() (wrong secret -> BG_ERR_NOT_FOUND, valid pid/secret -> BG_OK)
 *  10. bg_checkpoint() on both in-memory and durable directory engines
 */

#define _POSIX_C_SOURCE 200809L

#include "bloodgres_client.h"

#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static void *cross_thread_worker(void *arg) {
    bg_db_t *moved = (bg_db_t *)arg;
    bg_result_t *r = bg_query(moved, "SELECT count(*) FROM shared_t");
    assert(r && bg_result_ok(r));
    assert(strcmp(bg_result_value(r, 0, 0), "1") == 0);
    bg_result_free(r);
    bg_close(moved);
    return NULL;
}

static void require_ok(bg_db_t *db, const char *sql, const char *label) {
    bg_result_t *r = bg_query(db, sql);
    if (!r || !bg_result_ok(r)) {
        fprintf(stderr, "FAIL [%s]: status=%d sqlstate=%s error=%s\n",
                label,
                r ? (int)bg_result_status(r) : -1,
                bg_result_sqlstate(r),
                bg_result_error(r));
        bg_result_free(r);
        exit(1);
    }
    bg_result_free(r);
}

int main(void) {
    assert(bg_abi_version() == 1u);

    /* 1. Open in-memory engine */
    bg_db_t *db = bg_open_memory();
    assert(db != NULL);
    assert(bg_backend_pid(db) != 0);
    assert(bg_backend_secret(db) != 0);

    /* 2. pgvector HNSW + JSONB */
    require_ok(
        db,
        "CREATE EXTENSION IF NOT EXISTS vector; "
        "CREATE TABLE docs ("
        "  id BIGSERIAL PRIMARY KEY, "
        "  title TEXT NOT NULL UNIQUE, "
        "  score INT NOT NULL CHECK (score >= 0), "
        "  meta JSONB NOT NULL, "
        "  note TEXT, "
        "  embedding vector(4) NOT NULL"
        "); "
        "CREATE INDEX docs_emb_hnsw ON docs USING hnsw (embedding vector_cosine_ops); "
        "INSERT INTO docs (title, score, meta, note, embedding) VALUES "
        "  ('napa',   10, '{\"region\":\"ca\",\"tags\":[\"wine\",\"valley\"]}', NULL, '[1,0,0,0]'), "
        "  ('sonoma', 20, '{\"region\":\"ca\",\"tags\":[\"coast\"]}',         'ok', '[0,1,0,0]'), "
        "  ('mendocino', 30, '{\"region\":\"ca\",\"tags\":[\"forest\"]}',      NULL, '[0,0,1,0]');",
        "setup_schema"
    );

    bg_result_t *vec = bg_query(
        db,
        "SELECT title, note FROM docs "
        "ORDER BY embedding <=> '[0.95,0.05,0,0]'::vector ASC LIMIT 2"
    );
    assert(vec && bg_result_ok(vec));
    assert(bg_result_nrows(vec) == 2u);
    assert(bg_result_ncols(vec) == 2u);
    assert(strcmp(bg_result_col_name(vec, 0), "title") == 0);
    assert(strcmp(bg_result_value(vec, 0, 0), "napa") == 0);
    assert(bg_result_is_null(vec, 0, 1));
    assert(strcmp(bg_result_value(vec, 1, 0), "sonoma") == 0);
    assert(!bg_result_is_null(vec, 1, 1));
    assert(strcmp(bg_result_value(vec, 1, 1), "ok") == 0);
    bg_result_free(vec);

    /* 3. JSONB query & jsonb_set */
    require_ok(
        db,
        "UPDATE docs SET meta = jsonb_set(meta, '{featured}', 'true'::jsonb) "
        "WHERE title = 'napa'",
        "jsonb_set"
    );
    bg_result_t *js = bg_query(
        db,
        "SELECT title, meta->>'region', meta->>'featured' FROM docs "
        "WHERE meta @> '{\"featured\":true}'::jsonb"
    );
    assert(js && bg_result_ok(js));
    assert(bg_result_nrows(js) == 1u);
    assert(strcmp(bg_result_value(js, 0, 0), "napa") == 0);
    assert(strcmp(bg_result_value(js, 0, 1), "ca") == 0);
    assert(strcmp(bg_result_value(js, 0, 2), "true") == 0);
    bg_result_free(js);

    /* 4. Large result triggering BLOODGRES_BUF_SMALL (> 4 KiB initial buffer) */
    bg_result_t *big = bg_query(
        db,
        "SELECT g, repeat('bloodgres-', 40) AS payload FROM generate_series(1, 150) AS g"
    );
    assert(big && bg_result_ok(big));
    assert(bg_result_nrows(big) == 150u);
    assert(bg_result_value_len(big, 0, 1) == 400u);
    assert(strcmp(bg_result_value(big, 149, 0), "150") == 0);
    bg_result_free(big);

    /* 5. COW bg_snapshot() + bg_branch() isolation */
    bg_snapshot_t snap = {0};
    assert(bg_snapshot(db, &snap) == BG_OK);

    bg_db_t *branch = bg_branch(db, snap);
    assert(branch != NULL);

    /* Mutate branch only */
    require_ok(
        branch,
        "INSERT INTO docs (title, score, meta, embedding) "
        "VALUES ('branch-only', 99, '{}', '[0,0,0,1]')",
        "branch_insert"
    );
    /* Mutate parent after snapshot */
    require_ok(
        db,
        "INSERT INTO docs (title, score, meta, embedding) "
        "VALUES ('parent-only', 88, '{}', '[0,0,0,1]')",
        "parent_insert"
    );

    bg_result_t *b_cnt = bg_query(branch, "SELECT count(*) FROM docs WHERE title = 'parent-only'");
    assert(b_cnt && bg_result_ok(b_cnt));
    assert(strcmp(bg_result_value(b_cnt, 0, 0), "0") == 0);
    bg_result_free(b_cnt);

    bg_result_t *p_cnt = bg_query(db, "SELECT count(*) FROM docs WHERE title = 'branch-only'");
    assert(p_cnt && bg_result_ok(p_cnt));
    assert(strcmp(bg_result_value(p_cnt, 0, 0), "0") == 0);
    bg_result_free(p_cnt);

    /* 6. bg_dump_image() (> 64 KiB image triggering BLOODGRES_BUF_SMALL) + bg_load_image() */
    require_ok(
        branch,
        "CREATE TABLE blobs (id INT PRIMARY KEY, body TEXT NOT NULL); "
        "INSERT INTO blobs SELECT g, repeat('x', 500) FROM generate_series(1, 200) AS g;",
        "seed_large_image"
    );
    uint8_t *img = NULL;
    size_t img_len = 0;
    assert(bg_dump_image(branch, &img, &img_len) == BG_OK);
    assert(img != NULL && img_len > BG_INITIAL_IMAGE_BYTES);
    assert(memcmp(img, "BGDB0001", 8u) == 0);

    bg_db_t *restored = bg_load_image(img, img_len);
    assert(restored != NULL);
    bg_result_t *r_check = bg_query(
        restored,
        "SELECT title FROM docs ORDER BY embedding <=> '[0.99,0.01,0,0]'::vector ASC LIMIT 1"
    );
    assert(r_check && bg_result_ok(r_check));
    assert(strcmp(bg_result_value(r_check, 0, 0), "napa") == 0);
    bg_result_free(r_check);

    bg_result_t *r_branch_row = bg_query(
        restored,
        "SELECT count(*) FROM docs WHERE title = 'branch-only'"
    );
    assert(r_branch_row && bg_result_ok(r_branch_row));
    assert(strcmp(bg_result_value(r_branch_row, 0, 0), "1") == 0);
    bg_result_free(r_branch_row);

    /* Flip a byte -> CRC32C must reject corrupted image */
    img[img_len / 2u] ^= 0xFFu;
    assert(bg_load_image(img, img_len) == NULL);
    bg_free_image(img);
    bg_close(restored);
    bg_close(branch);

    /* 7. statement_timeout returning SQLSTATE 57014 + healthy recovery */
    require_ok(db, "SET statement_timeout = '40ms'", "set_timeout");
    bg_result_t *to = bg_query(
        db,
        "WITH RECURSIVE r(n) AS ("
        "  SELECT 1::bigint UNION ALL SELECT n + 1 FROM r WHERE n < 20000000"
        ") SELECT count(*) FROM r"
    );
    assert(to != NULL && !bg_result_ok(to));
    assert(bg_result_status(to) == BG_ERR_SQL);
    assert(strcmp(bg_result_sqlstate(to), "57014") == 0);
    bg_result_free(to);

    require_ok(db, "SET statement_timeout = 0", "reset_timeout");
    bg_result_t *alive = bg_query(db, "SELECT 42");
    assert(alive && bg_result_ok(alive));
    assert(strcmp(bg_result_value(alive, 0, 0), "42") == 0);
    bg_result_free(alive);

    /* 8. SQLSTATE errors: 23505 (unique), 23514 (check), 42P01 (undefined_table) */
    bg_result_t *e_dup = bg_query(
        db,
        "INSERT INTO docs (title, score, meta, embedding) "
        "VALUES ('napa', 1, '{}', '[1,0,0,0]')"
    );
    assert(e_dup && !bg_result_ok(e_dup));
    assert(strcmp(bg_result_sqlstate(e_dup), "23505") == 0);
    bg_result_free(e_dup);

    bg_result_t *e_chk = bg_query(
        db,
        "INSERT INTO docs (title, score, meta, embedding) "
        "VALUES ('neg', -5, '{}', '[1,0,0,0]')"
    );
    assert(e_chk && !bg_result_ok(e_chk));
    assert(strcmp(bg_result_sqlstate(e_chk), "23514") == 0);
    bg_result_free(e_chk);

    bg_result_t *e_tbl = bg_query(db, "SELECT * FROM no_such_table_xyz");
    assert(e_tbl && !bg_result_ok(e_tbl));
    assert(strcmp(bg_result_sqlstate(e_tbl), "42P01") == 0);
    assert(strcmp(bg_last_sqlstate(db), "42P01") == 0);
    bg_result_free(e_tbl);

    /* Regression (#22): successful query clears stale db->last_sqlstate / db->last_error */
    bg_result_t *cleared = bg_query(db, "SELECT 1");
    assert(cleared && bg_result_ok(cleared));
    assert(strcmp(bg_last_sqlstate(db), "") == 0);
    assert(strcmp(bg_last_error(db), "") == 0);
    bg_result_free(cleared);

    /* Regression (#1, #5): shared refcounted engine survives parent close + cross-thread move */
    {
        bg_db_t *parent = bg_open_memory();
        assert(parent != NULL);
        require_ok(parent, "CREATE TABLE shared_t (id INT PRIMARY KEY); INSERT INTO shared_t VALUES (1);", "shared_setup");
        bg_db_t *child = bg_open_session(parent, "postgres", "postgres");
        assert(child != NULL);
        bg_close(parent); /* Engine must stay alive while child holds a ref */
        assert(bg_checkpoint(child) == BG_OK);
        pthread_t th;
        assert(pthread_create(&th, NULL, cross_thread_worker, child) == 0);
        assert(pthread_join(th, NULL) == 0);
    }

    /* Regression (#22): COPY FROM STDIN fails, also after other output, and the session goes on */
    require_ok(db, "CREATE TABLE tcopy (a INT)", "copy_setup");
    const char *const copies[] = {
        "COPY tcopy FROM STDIN",
        "SELECT repeat('x', 10000); COPY tcopy FROM STDIN; SELECT 1",
    };
    for (size_t i = 0; i < sizeof(copies) / sizeof(copies[0]); i++) {
        bg_result_t *copy = bg_query(db, copies[i]);
        assert(copy && bg_result_status(copy) == BG_ERR_SQL);
        assert(strcmp(bg_result_sqlstate(copy), "57014") == 0);
        bg_result_free(copy);
        bg_result_t *after = bg_query(db, "SELECT 123 + count(*) FROM tcopy");
        assert(after && bg_result_ok(after));
        assert(strcmp(bg_result_value(after, 0, 0), "123") == 0);
        bg_result_free(after);
    }

    /* 9. bg_cancel_query() */
    assert(bg_cancel_query(db, bg_backend_pid(db), bg_backend_secret(db) ^ 0x5555) == BG_ERR_NOT_FOUND);
    assert(bg_cancel_query(db, bg_backend_pid(db), bg_backend_secret(db)) == BG_OK);

    /* 10. bg_checkpoint() on memory engine + durable directory reopen */
    assert(bg_checkpoint(db) == BG_OK);
    bg_close(db);

    char dir_tmpl[] = "/tmp/bloodgres-c11-XXXXXX";
    char *data_dir = mkdtemp(dir_tmpl);
    assert(data_dir != NULL);

    bg_db_t *durable = bg_open(data_dir);
    assert(durable != NULL);
    require_ok(durable, "CREATE TABLE kv (k TEXT PRIMARY KEY, v TEXT)", "durable_ddl");
    require_ok(durable, "INSERT INTO kv VALUES ('lang', 'c11')", "durable_ins");
    assert(bg_checkpoint(durable) == BG_OK);
    bg_close(durable);

    bg_db_t *reopened = bg_open(data_dir);
    assert(reopened != NULL);
    bg_result_t *kv = bg_query(reopened, "SELECT v FROM kv WHERE k = 'lang'");
    assert(kv && bg_result_ok(kv));
    assert(strcmp(bg_result_value(kv, 0, 0), "c11") == 0);
    bg_result_free(kv);
    bg_close(reopened);

    /* Regression (#22): a symlinked database directory is refused, however it is written */
    char path_buf[256];
    char link_path[64];
    (void)snprintf(link_path, sizeof(link_path), "%s.link", data_dir);
    assert(symlink(data_dir, link_path) == 0);
    const char *const link_forms[] = {"", "/", "//", "/.", "/./"};
    for (size_t i = 0; i < sizeof(link_forms) / sizeof(link_forms[0]); i++) {
        (void)snprintf(path_buf, sizeof(path_buf), "%s%s", link_path, link_forms[i]);
        assert(bg_open(path_buf) == NULL);
        (void)snprintf(path_buf, sizeof(path_buf), "%s%s", data_dir, link_forms[i]);
        bg_db_t *direct = bg_open(path_buf);
        assert(direct != NULL);
        bg_close(direct);
    }
    (void)unlink(link_path);

    /* Clean up temporary directory */
    (void)snprintf(path_buf, sizeof(path_buf), "%s/db.bg", data_dir);
    (void)unlink(path_buf);
    (void)snprintf(path_buf, sizeof(path_buf), "%s/wal.bg", data_dir);
    (void)unlink(path_buf);
    (void)rmdir(data_dir);

    printf("C11 Bloodgres connector live verification PASSED (10/10 checks)\n");
    return 0;
}
