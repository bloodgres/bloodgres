/*
 * bloodgres_client.h — Official single-header C11 in-process Bloodgres connector.
 *
 * Wraps the native Bloodgres C ABI (`bloodgres.h` + `libbloodgres.a`) with:
 *   - Safe per-call refcounted `_Thread_local` `bloodgres_thread_enter()` / `bloodgres_thread_leave()`
 *     (never tied to movable handles; safe across translation units and OS threads; optional
 *     `BLOODGRES_CLIENT_EXTERN` + `BLOODGRES_CLIENT_IMPLEMENTATION` for shared multi-TU pinning)
 *   - Atomic refcounted shared engine handle (`bg_engine_t`) with shared trap poisoning across
 *     all sessions opened via `bg_open_session()`
 *   - Automatic PostgreSQL v3.0 StartupMessage handshake + `BackendKeyData` capture
 *   - Simple Query execution with full `BLOODGRES_BUF_SMALL` / `BLOODGRES_WOULD_BLOCK` handling
 *   - RowDescription / DataRow / CommandComplete / ErrorResponse (SQLSTATE) parsing
 *   - Copy-on-Write `bg_snapshot()` / `bg_branch()`
 *   - Consistent image `bg_dump_image()` / `bg_load_image()`
 *   - Query cancellation `bg_cancel_query()` and durable `bg_checkpoint()`
 *
 * Usage (single TU — default):
 *   #include "bloodgres_client.h"
 *
 * Usage (multi-TU with shared TLS refcount pinning):
 *   // In every TU:   #define BLOODGRES_CLIENT_EXTERN
 *   // In one .c TU:  #define BLOODGRES_CLIENT_IMPLEMENTATION
 *   #include "bloodgres_client.h"
 *
 * Compile & link (Linux):
 *   cc -std=c11 -O2 -I../../blood/target/include app.c \
 *      ../../blood/target/libbloodgres.a -lpthread -ldl -lm
 *
 * License: MIT
 */

#ifndef BLOODGRES_CLIENT_H
#define BLOODGRES_CLIENT_H

/* `bloodgres.h` is generated next to the library, and normally found with -I. In the source tree
 * of Bloodgres this header also finds it on its own once the library is built. */
#if defined(__has_include)
#if !__has_include("bloodgres.h") && __has_include("../../blood/target/include/bloodgres.h")
#include "../../blood/target/include/bloodgres.h"
#else
#include "bloodgres.h"
#endif
#else
#include "bloodgres.h"
#endif

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#if defined(__cplusplus)
#include <atomic>
#else
#include <stdatomic.h>
#endif

#if defined(_WIN32)
#include <windows.h>
#else
#include <sys/types.h>
#include <unistd.h>
#endif

#if defined(_WIN32) || (defined(_POSIX_C_SOURCE) && (_POSIX_C_SOURCE >= 199309L))
/* Sleep() or nanosleep() */
#elif !defined(__cplusplus) && !defined(__STDC_NO_THREADS__) && \
      defined(__STDC_VERSION__) && (__STDC_VERSION__ >= 201112L)
#include <threads.h>
#define BG__HAVE_C11_THRD_SLEEP 1
#endif

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GLIBC__) && !defined(__cplusplus) && !defined(__USE_XOPEN_EXTENDED) && !defined(__USE_XOPEN2K)
/* glibc hides it with -std=c11, and the check for symlinks in bg_open() must not depend on that. */
extern ssize_t readlink(const char *path, char *buf, size_t len);
#endif

/* --- Limits & status codes --- */

#define BG_INITIAL_RX_BYTES    4096u
#define BG_MAX_RESPONSE_BYTES  (64u * 1024u * 1024u)
#define BG_INITIAL_IMAGE_BYTES (64u * 1024u)
#define BG_MAX_IMAGE_BYTES     (256u * 1024u * 1024u)
#define BG_MAX_QUERY_BYTES     (64u * 1024u * 1024u)
#define BG_MAX_STARTUP_BYTES   (64u * 1024u)

typedef enum bg_status {
    BG_OK = 0,
    BG_ERR_SQL = 1,
    BG_ERR_ABI = 2,
    BG_ERR_TRAP = 3,
    BG_ERR_NOMEM = 4,
    BG_ERR_PROTOCOL = 5,
    BG_ERR_INVALID = 6,
    BG_ERR_NOT_FOUND = 7,
    BG_ERR_POISONED = 8,
    BG_ERR_THREAD = 9
} bg_status_t;

typedef struct bg_snapshot {
    uint64_t id;
} bg_snapshot_t;

typedef struct bg_column {
    char *name;
    uint32_t type_oid;
} bg_column_t;

typedef struct bg_cell {
    char *data; /* NULL when SQL NULL; otherwise NUL-terminated UTF-8 text */
    size_t len;
} bg_cell_t;

typedef struct bg_row {
    bg_cell_t *cells;
    size_t ncols;
} bg_row_t;

typedef struct bg_result {
    bg_status_t status;
    int32_t abi_code;
    char tx_status; /* 'I' idle, 'T' in tx, 'E' failed tx, 0 unknown */
    char sqlstate[6];
    char severity[16];
    char routine[64];
    char *error_message;
    char *detail;
    char *hint;
    char *command_tag;
    bg_column_t *cols;
    size_t ncols;
    bg_row_t *rows;
    size_t nrows;
    size_t rows_cap;
} bg_result_t;

#if defined(__cplusplus)
typedef std::atomic<size_t> bg__atomic_size_t;
typedef std::atomic<bool> bg__atomic_bool_t;
#define BG__ATOMIC_SET_INIT(p, v) (p)->store((v), std::memory_order_relaxed)
#define BG__ATOMIC_LOAD(p, mo) (p)->load(mo)
#define BG__ATOMIC_STORE(p, v, mo) (p)->store((v), (mo))
#define BG__ATOMIC_FETCH_ADD(p, v, mo) (p)->fetch_add((v), (mo))
#define BG__ATOMIC_FETCH_SUB(p, v, mo) (p)->fetch_sub((v), (mo))
#define BG__MO_RELAXED std::memory_order_relaxed
#define BG__MO_ACQUIRE std::memory_order_acquire
#define BG__MO_RELEASE std::memory_order_release
#define BG__MO_ACQ_REL std::memory_order_acq_rel
#else
typedef atomic_size_t bg__atomic_size_t;
typedef atomic_bool bg__atomic_bool_t;
#define BG__ATOMIC_SET_INIT(p, v) atomic_init((p), (v))
#define BG__ATOMIC_LOAD(p, mo) atomic_load_explicit((p), (mo))
#define BG__ATOMIC_STORE(p, v, mo) atomic_store_explicit((p), (v), (mo))
#define BG__ATOMIC_FETCH_ADD(p, v, mo) atomic_fetch_add_explicit((p), (v), (mo))
#define BG__ATOMIC_FETCH_SUB(p, v, mo) atomic_fetch_sub_explicit((p), (v), (mo))
#define BG__MO_RELAXED memory_order_relaxed
#define BG__MO_ACQUIRE memory_order_acquire
#define BG__MO_RELEASE memory_order_release
#define BG__MO_ACQ_REL memory_order_acq_rel
#endif

/* Shared, atomically refcounted engine box so child sessions never dangle or miss traps. */
typedef struct bg_engine {
    uint64_t handle;
    bg__atomic_size_t refs;
    bg__atomic_bool_t poisoned;
} bg_engine_t;

typedef struct bg_db {
    bg_engine_t *eng;
    uint64_t session;
    int32_t backend_pid;
    int32_t backend_secret;
    char tx_status;
    char last_sqlstate[6];
    char last_error[512];
    uint8_t *rx_buf;
    size_t rx_cap;
} bg_db_t;

/* --- Thread-local Blood runtime registration (per-call refcounted, never handle-bound) --- */

#if defined(__cplusplus)
#define BG_THREAD_LOCAL thread_local
#else
#define BG_THREAD_LOCAL _Thread_local
#endif

#if defined(BLOODGRES_CLIENT_EXTERN)
extern int bg_thread_retain(void);
extern void bg_thread_release(void);
#if defined(BLOODGRES_CLIENT_IMPLEMENTATION)
static BG_THREAD_LOCAL size_t bg__tls_refcount = 0;

int bg_thread_retain(void) {
    if (bg__tls_refcount == 0) {
        int32_t rc = bloodgres_thread_enter();
        if (rc != 0) {
            return (int)rc;
        }
    }
    bg__tls_refcount++;
    return 0;
}

void bg_thread_release(void) {
    if (bg__tls_refcount == 0) {
        return;
    }
    bg__tls_refcount--;
    if (bg__tls_refcount == 0) {
        bloodgres_thread_leave();
    }
}
#endif
#else
static BG_THREAD_LOCAL size_t bg__tls_refcount = 0;

/*
 * Retain Blood runtime registration on the current OS thread.
 * Note: `bloodgres_thread_enter()` returns `0` on success (unlike other ABI calls
 * where `BLOODGRES_OK == 1` and `BLOODGRES_TRAP == 0`).
 *
 * Every API call balances its own retain/release, so handles may be freely passed
 * across translation units or OS threads without corrupting TLS refcounts. Callers
 * running tight query loops on one thread may optionally wrap the loop in
 * `bg_thread_retain()` / `bg_thread_release()` to keep the Blood arena warm.
 */
static inline int bg_thread_retain(void) {
    if (bg__tls_refcount == 0) {
        int32_t rc = bloodgres_thread_enter();
        if (rc != 0) {
            return (int)rc;
        }
    }
    bg__tls_refcount++;
    return 0;
}

static inline void bg_thread_release(void) {
    if (bg__tls_refcount == 0) {
        return;
    }
    bg__tls_refcount--;
    if (bg__tls_refcount == 0) {
        bloodgres_thread_leave();
    }
}
#endif

/* --- Internal helpers --- */

static inline uint16_t bg__read_u16_be(const uint8_t *p) {
    return (uint16_t)(((uint16_t)p[0] << 8) | (uint16_t)p[1]);
}

static inline uint32_t bg__read_u32_be(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) |
           ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) |
           (uint32_t)p[3];
}

static inline int32_t bg__read_i32_be(const uint8_t *p) {
    uint32_t u = bg__read_u32_be(p);
    int32_t v = 0;
    memcpy(&v, &u, sizeof(v));
    return v;
}

static inline void bg__write_u32_be(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)((v >> 24) & 0xFFu);
    p[1] = (uint8_t)((v >> 16) & 0xFFu);
    p[2] = (uint8_t)((v >> 8) & 0xFFu);
    p[3] = (uint8_t)(v & 0xFFu);
}

static inline char *bg__strndup(const char *src, size_t len) {
    if (len == SIZE_MAX) {
        return NULL;
    }
    char *copy = (char *)malloc(len + 1u);
    if (!copy) {
        return NULL;
    }
    if (len > 0) {
        memcpy(copy, src, len);
    }
    copy[len] = '\0';
    return copy;
}

static inline void bg__copy_str(char *dst, size_t dst_cap, const char *src) {
    if (!dst || dst_cap == 0) {
        return;
    }
    if (!src) {
        dst[0] = '\0';
        return;
    }
    size_t n = strlen(src);
    if (n >= dst_cap) {
        n = dst_cap - 1u;
    }
    memcpy(dst, src, n);
    dst[n] = '\0';
}

static inline void bg__sleep_1ms(void) {
#if defined(_WIN32)
    Sleep(1);
#elif defined(_POSIX_C_SOURCE) && (_POSIX_C_SOURCE >= 199309L)
    struct timespec ts;
    ts.tv_sec = 0;
    ts.tv_nsec = 1000000L;
    (void)nanosleep(&ts, NULL);
#elif defined(BG__HAVE_C11_THRD_SLEEP)
    struct timespec ts;
    ts.tv_sec = 0;
    ts.tv_nsec = 1000000L;
    (void)thrd_sleep(&ts, NULL);
#else
    /* Bounded fallback for exotic hosts lacking both POSIX nanosleep and C11 <threads.h>. */
    struct timespec start;
    struct timespec now;
    if (timespec_get(&start, TIME_UTC) != TIME_UTC) {
        return;
    }
    for (unsigned i = 0; i < 100000u; i++) {
        if (timespec_get(&now, TIME_UTC) != TIME_UTC) {
            break;
        }
        int64_t elapsed_ns = ((int64_t)now.tv_sec - (int64_t)start.tv_sec) * 1000000000LL +
                             ((int64_t)now.tv_nsec - (int64_t)start.tv_nsec);
        if (elapsed_ns < 0 || elapsed_ns >= 1000000LL) {
            break;
        }
    }
#endif
}

/* --- Shared engine refcount helpers --- */

static inline bool bg__engine_is_poisoned(const bg_engine_t *eng) {
    return !eng || BG__ATOMIC_LOAD(&eng->poisoned, BG__MO_ACQUIRE);
}

static inline void bg__engine_mark_poisoned(bg_engine_t *eng) {
    if (eng) {
        BG__ATOMIC_STORE(&eng->poisoned, true, BG__MO_RELEASE);
    }
}

/* Allocates a refcounted engine wrapper; closes `handle` immediately if OOM. */
static inline bg_engine_t *bg__engine_create(uint64_t handle) {
    bg_engine_t *eng = (bg_engine_t *)malloc(sizeof(bg_engine_t));
    if (!eng) {
        if (bg_thread_retain() == 0) {
            (void)bloodgres_engine_close(handle);
            bg_thread_release();
        }
        return NULL;
    }
    eng->handle = handle;
    BG__ATOMIC_SET_INIT(&eng->refs, (size_t)1u);
    BG__ATOMIC_SET_INIT(&eng->poisoned, false);
    return eng;
}

static inline bg_engine_t *bg__engine_retain(bg_engine_t *eng) {
    if (eng) {
        (void)BG__ATOMIC_FETCH_ADD(&eng->refs, (size_t)1u, BG__MO_RELAXED);
    }
    return eng;
}

static inline void bg__engine_release(bg_engine_t *eng) {
    if (!eng) {
        return;
    }
    if (BG__ATOMIC_FETCH_SUB(&eng->refs, (size_t)1u, BG__MO_ACQ_REL) == 1u) {
        if (eng->handle != 0 && !bg__engine_is_poisoned(eng)) {
            if (bg_thread_retain() == 0) {
                (void)bloodgres_engine_close(eng->handle);
                bg_thread_release();
            }
        }
        free(eng);
    }
}

static inline void bg__record_trap(bg_db_t *db, bg_result_t *res) {
    int32_t code = bloodgres_last_trap_code();
    const char *msg = bloodgres_last_trap_msg();
    if (!msg) {
        msg = "unknown Blood runtime trap";
    }
    char formatted[512];
    (void)snprintf(formatted, sizeof(formatted), "Blood runtime trap (code %d): %s", (int)code, msg);
    if (db) {
        bg__engine_mark_poisoned(db->eng);
        bg__copy_str(db->last_sqlstate, sizeof(db->last_sqlstate), "XX000");
        bg__copy_str(db->last_error, sizeof(db->last_error), formatted);
    }
    if (res) {
        res->status = BG_ERR_TRAP;
        res->abi_code = BLOODGRES_TRAP;
        bg__copy_str(res->sqlstate, sizeof(res->sqlstate), "XX000");
        bg__copy_str(res->severity, sizeof(res->severity), "FATAL");
        free(res->error_message);
        res->error_message = bg__strndup(formatted, strlen(formatted));
    }
}

/* --- Result cleanup & accessors --- */

static inline void bg__result_clear_rows(bg_result_t *res) {
    if (!res) {
        return;
    }
    for (size_t i = 0; i < res->ncols; i++) {
        free(res->cols[i].name);
    }
    free(res->cols);
    res->cols = NULL;
    res->ncols = 0;

    for (size_t r = 0; r < res->nrows; r++) {
        for (size_t c = 0; c < res->rows[r].ncols; c++) {
            free(res->rows[r].cells[c].data);
        }
        free(res->rows[r].cells);
    }
    free(res->rows);
    res->rows = NULL;
    res->nrows = 0;
    res->rows_cap = 0;
}

static inline void bg_result_free(bg_result_t *res) {
    if (!res) {
        return;
    }
    bg__result_clear_rows(res);
    free(res->error_message);
    free(res->detail);
    free(res->hint);
    free(res->command_tag);
    free(res);
}

static inline bool bg_result_ok(const bg_result_t *res) {
    return res != NULL && res->status == BG_OK;
}

static inline bg_status_t bg_result_status(const bg_result_t *res) {
    return res ? res->status : BG_ERR_INVALID;
}

static inline const char *bg_result_sqlstate(const bg_result_t *res) {
    if (!res || res->sqlstate[0] == '\0') {
        return (res && res->status == BG_OK) ? "00000" : "";
    }
    return res->sqlstate;
}

static inline const char *bg_result_error(const bg_result_t *res) {
    if (!res || !res->error_message) {
        return "";
    }
    return res->error_message;
}

static inline const char *bg_result_command_tag(const bg_result_t *res) {
    if (!res || !res->command_tag) {
        return "";
    }
    return res->command_tag;
}

static inline size_t bg_result_ncols(const bg_result_t *res) {
    return res ? res->ncols : 0u;
}

static inline size_t bg_result_nrows(const bg_result_t *res) {
    return res ? res->nrows : 0u;
}

static inline const char *bg_result_col_name(const bg_result_t *res, size_t col) {
    if (!res || col >= res->ncols) {
        return NULL;
    }
    return res->cols[col].name;
}

static inline uint32_t bg_result_col_oid(const bg_result_t *res, size_t col) {
    if (!res || col >= res->ncols) {
        return 0u;
    }
    return res->cols[col].type_oid;
}

static inline bool bg_result_is_null(const bg_result_t *res, size_t row, size_t col) {
    if (!res || row >= res->nrows || col >= res->rows[row].ncols) {
        return true;
    }
    return res->rows[row].cells[col].data == NULL;
}

static inline const char *bg_result_value(const bg_result_t *res, size_t row, size_t col) {
    if (!res || row >= res->nrows || col >= res->rows[row].ncols) {
        return NULL;
    }
    return res->rows[row].cells[col].data;
}

static inline size_t bg_result_value_len(const bg_result_t *res, size_t row, size_t col) {
    if (!res || row >= res->nrows || col >= res->rows[row].ncols) {
        return 0u;
    }
    return res->rows[row].cells[col].len;
}

/* --- PG v3.0 wire encoding & response decoding --- */

typedef enum bg__frame_state {
    BG__FRAME_INCOMPLETE = 0,
    BG__FRAME_READY = 1,
    BG__FRAME_MALFORMED = 2
} bg__frame_state_t;

/* `copy_in` tells whether the server waits for the data of a COPY FROM STDIN. */
static inline bg__frame_state_t bg__scan_frames(const uint8_t *buf, size_t len, bool *copy_in) {
    size_t pos = 0;
    bool saw_ready = false;
    *copy_in = false;
    while (pos < len) {
        if (len - pos < 5u) {
            return BG__FRAME_INCOMPLETE;
        }
        uint8_t tag = buf[pos];
        uint32_t msg_len = bg__read_u32_be(buf + pos + 1u);
        if (msg_len < 4u || msg_len > BG_MAX_RESPONSE_BYTES) {
            return BG__FRAME_MALFORMED;
        }
        if ((size_t)msg_len > len - pos - 1u) {
            return BG__FRAME_INCOMPLETE;
        }
        if (tag == (uint8_t)'Z') {
            if (msg_len != 5u) {
                return BG__FRAME_MALFORMED;
            }
            saw_ready = true;
        }
        if (tag == (uint8_t)'G') { /* CopyInResponse */
            *copy_in = true;
        } else if (tag == (uint8_t)'E' || tag == (uint8_t)'C' || tag == (uint8_t)'Z') {
            *copy_in = false;
        }
        pos += 1u + (size_t)msg_len;
    }
    return saw_ready ? BG__FRAME_READY : BG__FRAME_INCOMPLETE;
}

static inline bg_status_t bg__parse_row_description(
    bg_result_t *res,
    const uint8_t *body,
    size_t body_len
) {
    if (body_len < 2u) {
        return BG_ERR_PROTOCOL;
    }
    bg__result_clear_rows(res);
    uint16_t ncols = bg__read_u16_be(body);
    size_t pos = 2u;
    if (ncols == 0) {
        return BG_OK;
    }
    res->cols = (bg_column_t *)calloc((size_t)ncols, sizeof(bg_column_t));
    if (!res->cols) {
        return BG_ERR_NOMEM;
    }
    res->ncols = (size_t)ncols;
    for (uint16_t i = 0; i < ncols; i++) {
        const void *nul = memchr(body + pos, 0, body_len - pos);
        if (!nul) {
            return BG_ERR_PROTOCOL;
        }
        size_t name_len = (size_t)((const uint8_t *)nul - (body + pos));
        res->cols[i].name = bg__strndup((const char *)(body + pos), name_len);
        if (!res->cols[i].name) {
            return BG_ERR_NOMEM;
        }
        pos += name_len + 1u;
        /* table_oid (4) + attnum (2) + type_oid (4) + typlen (2) + atttypmod (4) + format (2) = 18 */
        if (body_len - pos < 18u) {
            return BG_ERR_PROTOCOL;
        }
        res->cols[i].type_oid = bg__read_u32_be(body + pos + 6u);
        pos += 18u;
    }
    return BG_OK;
}

static inline bg_status_t bg__parse_data_row(
    bg_result_t *res,
    const uint8_t *body,
    size_t body_len
) {
    if (body_len < 2u) {
        return BG_ERR_PROTOCOL;
    }
    uint16_t nvals = bg__read_u16_be(body);
    size_t pos = 2u;

    if (res->nrows == res->rows_cap) {
        size_t next_cap = 16u;
        if (res->rows_cap > 0) {
            if (res->rows_cap > SIZE_MAX / 2u / sizeof(bg_row_t)) {
                return BG_ERR_NOMEM;
            }
            next_cap = res->rows_cap * 2u;
        }
        bg_row_t *grown = (bg_row_t *)realloc(res->rows, next_cap * sizeof(bg_row_t));
        if (!grown) {
            return BG_ERR_NOMEM;
        }
        res->rows = grown;
        res->rows_cap = next_cap;
    }

    bg_cell_t *cells = NULL;
    if (nvals > 0) {
        cells = (bg_cell_t *)calloc((size_t)nvals, sizeof(bg_cell_t));
        if (!cells) {
            return BG_ERR_NOMEM;
        }
    }

    for (uint16_t i = 0; i < nvals; i++) {
        if (body_len - pos < 4u) {
            for (uint16_t j = 0; j < i; j++) {
                free(cells[j].data);
            }
            free(cells);
            return BG_ERR_PROTOCOL;
        }
        int32_t vlen = bg__read_i32_be(body + pos);
        pos += 4u;
        if (vlen == -1) {
            cells[i].data = NULL;
            cells[i].len = 0;
        } else if (vlen < -1) {
            for (uint16_t j = 0; j < i; j++) {
                free(cells[j].data);
            }
            free(cells);
            return BG_ERR_PROTOCOL;
        } else {
            size_t ulen = (size_t)vlen;
            if (body_len - pos < ulen) {
                for (uint16_t j = 0; j < i; j++) {
                    free(cells[j].data);
                }
                free(cells);
                return BG_ERR_PROTOCOL;
            }
            cells[i].data = bg__strndup((const char *)(body + pos), ulen);
            if (!cells[i].data) {
                for (uint16_t j = 0; j < i; j++) {
                    free(cells[j].data);
                }
                free(cells);
                return BG_ERR_NOMEM;
            }
            cells[i].len = ulen;
            pos += ulen;
        }
    }

    res->rows[res->nrows].cells = cells;
    res->rows[res->nrows].ncols = (size_t)nvals;
    res->nrows++;
    return BG_OK;
}

static inline bg_status_t bg__parse_error_response(
    bg_db_t *db,
    bg_result_t *res,
    const uint8_t *body,
    size_t body_len
) {
    size_t pos = 0;
    bool has_v = false;
    while (pos < body_len && body[pos] != 0) {
        uint8_t field = body[pos++];
        const void *nul = memchr(body + pos, 0, body_len - pos);
        if (!nul) {
            break;
        }
        size_t flen = (size_t)((const uint8_t *)nul - (body + pos));
        const char *val = (const char *)(body + pos);
        switch (field) {
            case 'V':
                bg__copy_str(res->severity, sizeof(res->severity), val);
                has_v = true;
                break;
            case 'S':
                if (!has_v) {
                    bg__copy_str(res->severity, sizeof(res->severity), val);
                }
                break;
            case 'C':
                bg__copy_str(res->sqlstate, sizeof(res->sqlstate), val);
                break;
            case 'M':
                free(res->error_message);
                res->error_message = bg__strndup(val, flen);
                if (!res->error_message) {
                    return BG_ERR_NOMEM;
                }
                break;
            case 'D':
                free(res->detail);
                res->detail = bg__strndup(val, flen);
                if (!res->detail) {
                    return BG_ERR_NOMEM;
                }
                break;
            case 'H':
                free(res->hint);
                res->hint = bg__strndup(val, flen);
                if (!res->hint) {
                    return BG_ERR_NOMEM;
                }
                break;
            case 'R':
                bg__copy_str(res->routine, sizeof(res->routine), val);
                break;
            default:
                break;
        }
        pos += flen + 1u;
    }
    res->status = BG_ERR_SQL;
    if (db) {
        bg__copy_str(db->last_sqlstate, sizeof(db->last_sqlstate), res->sqlstate);
        bg__copy_str(db->last_error, sizeof(db->last_error),
                     res->error_message ? res->error_message : "PostgreSQL error");
    }
    return BG_OK;
}

static inline bg_status_t bg__parse_messages(
    bg_db_t *db,
    bg_result_t *res,
    const uint8_t *buf,
    size_t len
) {
    size_t pos = 0;
    while (pos + 5u <= len) {
        uint8_t tag = buf[pos];
        uint32_t msg_len = bg__read_u32_be(buf + pos + 1u);
        if (msg_len < 4u || (size_t)msg_len > len - pos - 1u) {
            return BG_ERR_PROTOCOL;
        }
        const uint8_t *body = buf + pos + 5u;
        size_t body_len = (size_t)msg_len - 4u;

        switch (tag) {
            case 'K': /* BackendKeyData */
                if (body_len >= 8u && db) {
                    db->backend_pid = bg__read_i32_be(body);
                    db->backend_secret = bg__read_i32_be(body + 4u);
                }
                break;
            case 'T': { /* RowDescription */
                bg_status_t st = bg__parse_row_description(res, body, body_len);
                if (st != BG_OK) {
                    return st;
                }
                break;
            }
            case 'D': { /* DataRow */
                bg_status_t st = bg__parse_data_row(res, body, body_len);
                if (st != BG_OK) {
                    return st;
                }
                break;
            }
            case 'C': /* CommandComplete */
                if (body_len > 0) {
                    size_t tag_len = body_len;
                    if (body[tag_len - 1u] == 0) {
                        tag_len--;
                    }
                    free(res->command_tag);
                    res->command_tag = bg__strndup((const char *)body, tag_len);
                    if (!res->command_tag) {
                        return BG_ERR_NOMEM;
                    }
                }
                break;
            case 'E': { /* ErrorResponse */
                bg_status_t st = bg__parse_error_response(db, res, body, body_len);
                if (st != BG_OK) {
                    return st;
                }
                break;
            }
            case 'Z': /* ReadyForQuery */
                if (body_len >= 1u) {
                    res->tx_status = (char)body[0];
                    if (db) {
                        db->tx_status = (char)body[0];
                    }
                }
                break;
            case 'R': /* AuthenticationOk */
            case 'S': /* ParameterStatus */
            case 'N': /* NoticeResponse */
            case 'I': /* EmptyQueryResponse */
            default:
                break;
        }
        pos += 1u + (size_t)msg_len;
    }
    return BG_OK;
}

/* Send `input` and read the reply up to ReadyForQuery. COPY FROM STDIN is ended with CopyFail, as
 * there is no way to give it data: it fails with SQLSTATE 57014 and the session stays usable. */
static inline bg_result_t *bg__exchange(
    bg_db_t *db,
    const uint8_t *input,
    size_t input_len
) {
    bg_result_t *res = (bg_result_t *)calloc(1u, sizeof(bg_result_t));
    if (!res) {
        return NULL;
    }
    res->status = BG_OK;
    res->abi_code = BLOODGRES_OK;

    if (!db || !db->eng || db->eng->handle == 0 || db->session == 0) {
        res->status = BG_ERR_INVALID;
        res->error_message = bg__strndup("invalid Bloodgres handle", 24u);
        return res;
    }
    if (bg__engine_is_poisoned(db->eng)) {
        res->status = BG_ERR_POISONED;
        res->error_message = bg__strndup("engine is poisoned after a Blood runtime trap", 45u);
        return res;
    }

    /* Reset stale error state before starting a new exchange. */
    db->last_sqlstate[0] = '\0';
    db->last_error[0] = '\0';

    if (bg_thread_retain() != 0) {
        res->status = BG_ERR_THREAD;
        res->error_message = bg__strndup("bloodgres_thread_enter failed", 29u);
        return res;
    }

    if (!db->rx_buf) {
        db->rx_buf = (uint8_t *)malloc(BG_INITIAL_RX_BYTES);
        if (!db->rx_buf) {
            bg_thread_release();
            res->status = BG_ERR_NOMEM;
            return res;
        }
        db->rx_cap = BG_INITIAL_RX_BYTES;
    }

    uint8_t *acc = NULL;
    size_t acc_len = 0;
    size_t acc_cap = 0;

    static const uint8_t empty_byte = 0;
    const uint8_t *cur_in = (input && input_len > 0) ? input : &empty_byte;
    size_t cur_in_len = (input && input_len > 0) ? input_len : 0u;

    static const char copy_fail_reason[] = "COPY FROM STDIN is not supported by this connector";
    uint8_t copy_fail[5u + sizeof(copy_fail_reason)];
    copy_fail[0] = (uint8_t)'f';
    bg__write_u32_be(copy_fail + 1u, (uint32_t)(4u + sizeof(copy_fail_reason)));
    memcpy(copy_fail + 5u, copy_fail_reason, sizeof(copy_fail_reason));
    bool copy_failed = false;
    bg_status_t parse_st = BG_OK;

    for (;;) {
        uint64_t needed = 0;
        int32_t st = bloodgres_session_feed(
            db->session, cur_in, cur_in_len, db->rx_buf, db->rx_cap, &needed
        );

        for (unsigned grow_attempt = 0; st == BLOODGRES_BUF_SMALL && grow_attempt < 4u; grow_attempt++) {
            if (needed == 0 || needed > (uint64_t)BG_MAX_RESPONSE_BYTES) {
                res->status = BG_ERR_PROTOCOL;
                res->abi_code = st;
                res->error_message = bg__strndup("response exceeds 64 MiB limit", 29u);
                goto cleanup;
            }
            size_t new_cap = (size_t)needed;
            uint8_t *grown = (uint8_t *)realloc(db->rx_buf, new_cap);
            if (!grown) {
                res->status = BG_ERR_NOMEM;
                goto cleanup;
            }
            db->rx_buf = grown;
            db->rx_cap = new_cap;
            /* Drain the already-buffered response without re-feeding `input`. */
            needed = 0;
            cur_in = &empty_byte;
            cur_in_len = 0u;
            st = bloodgres_session_feed(
                db->session, cur_in, cur_in_len, db->rx_buf, db->rx_cap, &needed
            );
        }

        if (st == BLOODGRES_TRAP) {
            bg__record_trap(db, res);
            goto cleanup;
        }
        if (st == BLOODGRES_WOULD_BLOCK) {
            cur_in = &empty_byte;
            cur_in_len = 0u;
            bg__sleep_1ms();
            continue;
        }
        if (st == BLOODGRES_TERMINATED) {
            res->status = BG_ERR_PROTOCOL;
            res->abi_code = st;
            res->error_message = bg__strndup("session terminated unexpectedly", 31u);
            goto cleanup;
        }
        /* NEED_MORE comes with output as well, which tells whether it is for a COPY. */
        if (st != BLOODGRES_OK && st != BLOODGRES_NEED_MORE) {
            res->status = BG_ERR_ABI;
            res->abi_code = st;
            res->error_message = bg__strndup("bloodgres_session_feed returned ABI error", 41u);
            goto cleanup;
        }

        if (needed > (uint64_t)db->rx_cap) {
            res->status = BG_ERR_PROTOCOL;
            res->error_message = bg__strndup("engine reported more bytes than buffer capacity", 47u);
            goto cleanup;
        }
        size_t written = (size_t)needed;
        cur_in = &empty_byte;
        cur_in_len = 0u;

        if (written == 0 && st == BLOODGRES_OK) {
            res->status = BG_ERR_PROTOCOL;
            res->error_message = bg__strndup("empty response before ReadyForQuery", 35u);
            goto cleanup;
        }
        if (written > BG_MAX_RESPONSE_BYTES - acc_len) {
            res->status = BG_ERR_PROTOCOL;
            res->error_message = bg__strndup("accumulated response exceeds 64 MiB limit", 41u);
            goto cleanup;
        }
        if (acc_len + written > acc_cap) {
            size_t required = acc_len + written;
            size_t next_cap = acc_cap;
            if (next_cap == 0 || next_cap > BG_MAX_RESPONSE_BYTES / 2u) {
                next_cap = required;
            } else {
                next_cap *= 2u;
                if (next_cap < required) {
                    next_cap = required;
                }
            }
            uint8_t *grown = (uint8_t *)realloc(acc, next_cap);
            if (!grown) {
                res->status = BG_ERR_NOMEM;
                goto cleanup;
            }
            acc = grown;
            acc_cap = next_cap;
        }
        if (written > 0) {
            memcpy(acc + acc_len, db->rx_buf, written);
            acc_len += written;
        }

        bool copy_in = false;
        bg__frame_state_t fstate = bg__scan_frames(acc, acc_len, &copy_in);
        if (fstate == BG__FRAME_READY) {
            break;
        }
        if (fstate == BG__FRAME_MALFORMED) {
            res->status = BG_ERR_PROTOCOL;
            res->error_message = bg__strndup("malformed PostgreSQL backend frame", 34u);
            goto cleanup;
        }
        if (copy_in && !copy_failed) {
            copy_failed = true;
            cur_in = copy_fail;
            cur_in_len = sizeof(copy_fail);
            continue;
        }
        if (st == BLOODGRES_NEED_MORE) {
            res->status = BG_ERR_PROTOCOL;
            res->abi_code = st;
            res->error_message = bg__strndup("incomplete PostgreSQL message", 29u);
            goto cleanup;
        }
    }

    parse_st = bg__parse_messages(db, res, acc, acc_len);
    if (parse_st != BG_OK && res->status == BG_OK) {
        res->status = parse_st;
    }

cleanup:
    /* Reclaim oversized scratch buffers after large results. */
    if (db->rx_cap > 64u * 1024u) {
        uint8_t *shrunk = (uint8_t *)realloc(db->rx_buf, BG_INITIAL_RX_BYTES);
        if (shrunk) {
            db->rx_buf = shrunk;
            db->rx_cap = BG_INITIAL_RX_BYTES;
        }
    }
    free(acc);
    bg_thread_release();
    return res;
}

/* Takes ownership of one reference on `eng` (releases it on failure). */
static inline bg_db_t *bg__wrap_engine(
    bg_engine_t *eng,
    const char *user,
    const char *database
) {
    if (!eng || bg__engine_is_poisoned(eng)) {
        bg__engine_release(eng);
        return NULL;
    }
    if (!user || user[0] == '\0') {
        user = "postgres";
    }
    if (!database || database[0] == '\0') {
        database = "postgres";
    }

    size_t ulen = strlen(user);
    size_t dlen = strlen(database);
    /* Bound StartupMessage strictly <= 64 KiB before computing 32-bit wire length. */
    if (ulen > 32000u || dlen > 32000u) {
        bg__engine_release(eng);
        return NULL;
    }
    /* 4 (len) + 4 (proto 196608) + "user\0" (5) + ulen+1 + "database\0" (9) + dlen+1 + "\0" (1) */
    size_t frame_len = 4u + 4u + 5u + ulen + 1u + 9u + dlen + 1u + 1u;
    if (frame_len > BG_MAX_STARTUP_BYTES) {
        bg__engine_release(eng);
        return NULL;
    }

    bg_db_t *db = (bg_db_t *)calloc(1u, sizeof(bg_db_t));
    if (!db) {
        bg__engine_release(eng);
        return NULL;
    }
    db->eng = eng;

    if (bg_thread_retain() != 0) {
        bg__engine_release(eng);
        free(db);
        return NULL;
    }

    uint64_t sess = 0;
    int32_t st = bloodgres_session_open(eng->handle, &sess);
    if (st == BLOODGRES_TRAP) {
        bg__engine_mark_poisoned(eng);
    }
    bg_thread_release();
    if (st != BLOODGRES_OK || sess == 0) {
        bg__engine_release(eng);
        free(db);
        return NULL;
    }
    db->session = sess;

    uint8_t *startup = (uint8_t *)malloc(frame_len);
    if (!startup) {
        if (!bg__engine_is_poisoned(eng) && bg_thread_retain() == 0) {
            (void)bloodgres_session_close(db->session);
            bg_thread_release();
        }
        bg__engine_release(eng);
        free(db);
        return NULL;
    }
    size_t p = 0;
    bg__write_u32_be(startup + p, (uint32_t)frame_len);
    p += 4u;
    bg__write_u32_be(startup + p, 196608u);
    p += 4u;
    memcpy(startup + p, "user", 5u);
    p += 5u;
    memcpy(startup + p, user, ulen + 1u);
    p += ulen + 1u;
    memcpy(startup + p, "database", 9u);
    p += 9u;
    memcpy(startup + p, database, dlen + 1u);
    p += dlen + 1u;
    startup[p++] = 0u;

    bg_result_t *r = bg__exchange(db, startup, frame_len);
    free(startup);

    if (!r || !bg_result_ok(r)) {
        bg_result_free(r);
        if (!bg__engine_is_poisoned(eng) && bg_thread_retain() == 0) {
            if (bloodgres_session_close(db->session) == BLOODGRES_TRAP) {
                bg__engine_mark_poisoned(eng);
            }
            bg_thread_release();
        }
        free(db->rx_buf);
        bg__engine_release(eng);
        free(db);
        return NULL;
    }
    bg_result_free(r);
    return db;
}

/* --- Public Database API --- */

static inline uint32_t bg_abi_version(void) {
    if (bg_thread_retain() != 0) {
        return 0u;
    }
    uint32_t v = bloodgres_abi_version();
    bg_thread_release();
    return v;
}

/* Whether `path` itself is a symbolic link, also when it is written as `link/` or `link/.`.
 * True as well if that cannot be found out for lack of memory. */
static inline bool bg__is_symlink(const char *path) {
    size_t len = strlen(path);
#if defined(_WIN32)
#define BG__IS_SEP(c) ((c) == '/' || (c) == '\\')
#else
#define BG__IS_SEP(c) ((c) == '/')
#endif
    for (;;) {
        if (len > 1u && BG__IS_SEP(path[len - 1u])) {
            len -= 1u;
        } else if (len > 2u && path[len - 1u] == '.' && BG__IS_SEP(path[len - 2u])) {
            len -= 2u;
        } else {
            break;
        }
    }
#undef BG__IS_SEP
    char *entry = bg__strndup(path, len);
    if (!entry) {
        return true;
    }
    bool is_link = false;
#if defined(_WIN32)
    int wide_len = MultiByteToWideChar(CP_UTF8, 0, entry, -1, NULL, 0);
    wchar_t *wide = wide_len > 0 ? (wchar_t *)malloc((size_t)wide_len * sizeof(wchar_t)) : NULL;
    if (!wide) {
        free(entry);
        return true;
    }
    (void)MultiByteToWideChar(CP_UTF8, 0, entry, -1, wide, wide_len);
    WIN32_FIND_DATAW found;
    HANDLE search = FindFirstFileW(wide, &found);
    if (search != INVALID_HANDLE_VALUE) {
        /* dwReserved0 is the reparse tag: IO_REPARSE_TAG_SYMLINK or IO_REPARSE_TAG_MOUNT_POINT */
        is_link = (found.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 &&
                  (found.dwReserved0 == 0xA000000CuL || found.dwReserved0 == 0xA0000003uL);
        (void)FindClose(search);
    }
    free(wide);
#else
    char target;
    is_link = readlink(entry, &target, 1u) >= 0; /* fails with EINVAL for anything but a link */
#endif
    free(entry);
    return is_link;
}

/* Open a database directory, or one in memory for NULL, "" or ":memory:". Returns NULL on failure,
 * and if the directory is a symbolic link: its files would be written somewhere else. */
static inline bg_db_t *bg_open_ex(const char *path, const char *user, const char *database) {
    const char *effective = (path && path[0] != '\0') ? path : ":memory:";
    if (strcmp(effective, ":memory:") != 0 && bg__is_symlink(effective)) {
        return NULL;
    }
    if (bg_thread_retain() != 0) {
        return NULL;
    }
    uint64_t handle = 0;
    int32_t st = bloodgres_engine_open(
        (const uint8_t *)effective, strlen(effective), &handle
    );
    bg_thread_release();
    if (st != BLOODGRES_OK || handle == 0) {
        return NULL;
    }
    bg_engine_t *eng = bg__engine_create(handle);
    if (!eng) {
        return NULL;
    }
    return bg__wrap_engine(eng, user, database);
}

static inline bg_db_t *bg_open(const char *path) {
    return bg_open_ex(path, "postgres", "postgres");
}

static inline bg_db_t *bg_open_memory(void) {
    return bg_open_ex(":memory:", "postgres", "postgres");
}

/* Open an additional independent PG v3.0 session sharing the parent's refcounted engine. */
static inline bg_db_t *bg_open_session(bg_db_t *parent, const char *user, const char *database) {
    if (!parent || !parent->eng || bg__engine_is_poisoned(parent->eng)) {
        return NULL;
    }
    bg_engine_t *eng = bg__engine_retain(parent->eng);
    return bg__wrap_engine(eng, user, database);
}

static inline void bg_close(bg_db_t *db) {
    if (!db) {
        return;
    }
    if (db->session != 0 && !bg__engine_is_poisoned(db->eng) && bg_thread_retain() == 0) {
        int32_t st = bloodgres_session_close(db->session);
        if (st == BLOODGRES_TRAP) {
            bg__engine_mark_poisoned(db->eng);
        }
        bg_thread_release();
    }
    bg__engine_release(db->eng);
    free(db->rx_buf);
    free(db);
}

static inline int32_t bg_backend_pid(const bg_db_t *db) {
    return db ? db->backend_pid : 0;
}

static inline int32_t bg_backend_secret(const bg_db_t *db) {
    return db ? db->backend_secret : 0;
}

static inline const char *bg_last_sqlstate(const bg_db_t *db) {
    return db ? db->last_sqlstate : "";
}

static inline const char *bg_last_error(const bg_db_t *db) {
    return db ? db->last_error : "";
}

static inline bool bg_is_poisoned(const bg_db_t *db) {
    return !db || bg__engine_is_poisoned(db->eng);
}

static inline bg_result_t *bg_query(bg_db_t *db, const char *sql) {
    if (!db || !sql) {
        bg_result_t *res = (bg_result_t *)calloc(1u, sizeof(bg_result_t));
        if (res) {
            res->status = BG_ERR_INVALID;
            res->error_message = bg__strndup("NULL db or sql pointer", 22u);
        }
        return res;
    }
    size_t sql_len = strlen(sql);
    if (sql_len > BG_MAX_QUERY_BYTES - 6u) {
        bg_result_t *res = (bg_result_t *)calloc(1u, sizeof(bg_result_t));
        if (res) {
            res->status = BG_ERR_INVALID;
            res->error_message = bg__strndup("SQL query exceeds 64 MiB limit", 30u);
        }
        return res;
    }
    size_t frame_len = 1u + 4u + sql_len + 1u;
    uint8_t *frame = (uint8_t *)malloc(frame_len);
    if (!frame) {
        bg_result_t *res = (bg_result_t *)calloc(1u, sizeof(bg_result_t));
        if (res) {
            res->status = BG_ERR_NOMEM;
        }
        return res;
    }
    frame[0] = (uint8_t)'Q';
    bg__write_u32_be(frame + 1u, (uint32_t)(4u + sql_len + 1u));
    memcpy(frame + 5u, sql, sql_len + 1u);

    bg_result_t *res = bg__exchange(db, frame, frame_len);
    free(frame);
    return res;
}

static inline bg_status_t bg_exec(bg_db_t *db, const char *sql) {
    bg_result_t *res = bg_query(db, sql);
    if (!res) {
        return BG_ERR_NOMEM;
    }
    bg_status_t st = res->status;
    bg_result_free(res);
    return st;
}

/* --- COW Snapshots, Branching, Images, Cancel & Checkpoint --- */

static inline bg_status_t bg_snapshot(bg_db_t *db, bg_snapshot_t *out_snap) {
    if (!db || !out_snap || !db->eng || db->eng->handle == 0) {
        return BG_ERR_INVALID;
    }
    if (bg__engine_is_poisoned(db->eng)) {
        return BG_ERR_POISONED;
    }
    if (bg_thread_retain() != 0) {
        return BG_ERR_THREAD;
    }
    uint64_t snap_id = 0;
    int32_t st = bloodgres_engine_snapshot(db->eng->handle, &snap_id);
    if (st == BLOODGRES_TRAP) {
        bg__record_trap(db, NULL);
        bg_thread_release();
        return BG_ERR_TRAP;
    }
    bg_thread_release();
    if (st == BLOODGRES_ERR_NOT_FOUND) {
        return BG_ERR_NOT_FOUND;
    }
    if (st != BLOODGRES_OK) {
        return BG_ERR_ABI;
    }
    out_snap->id = snap_id;
    return BG_OK;
}

static inline bg_db_t *bg_branch_ex(
    bg_db_t *db,
    bg_snapshot_t snap,
    const char *user,
    const char *database
) {
    if (!db || !db->eng || db->eng->handle == 0 || bg__engine_is_poisoned(db->eng)) {
        return NULL;
    }
    if (bg_thread_retain() != 0) {
        return NULL;
    }
    uint64_t child = 0;
    int32_t st = bloodgres_engine_branch(db->eng->handle, snap.id, &child);
    if (st == BLOODGRES_TRAP) {
        bg__record_trap(db, NULL);
        bg_thread_release();
        return NULL;
    }
    bg_thread_release();
    if (st != BLOODGRES_OK || child == 0) {
        return NULL;
    }
    bg_engine_t *eng = bg__engine_create(child);
    if (!eng) {
        return NULL;
    }
    return bg__wrap_engine(eng, user, database);
}

static inline bg_db_t *bg_branch(bg_db_t *db, bg_snapshot_t snap) {
    return bg_branch_ex(db, snap, "postgres", "postgres");
}

static inline bg_status_t bg_dump_image(bg_db_t *db, uint8_t **out_buf, size_t *out_len) {
    if (!db || !out_buf || !out_len || !db->eng || db->eng->handle == 0) {
        return BG_ERR_INVALID;
    }
    *out_buf = NULL;
    *out_len = 0;
    if (bg__engine_is_poisoned(db->eng)) {
        return BG_ERR_POISONED;
    }
    if (bg_thread_retain() != 0) {
        return BG_ERR_THREAD;
    }

    size_t cap = BG_INITIAL_IMAGE_BYTES;
    uint8_t *buf = (uint8_t *)malloc(cap);
    if (!buf) {
        bg_thread_release();
        return BG_ERR_NOMEM;
    }

    bg_status_t final_status = BG_ERR_ABI;
    for (unsigned attempt = 0; attempt < 16u; attempt++) {
        uint64_t needed = 0;
        int32_t st = bloodgres_engine_dump_image(db->eng->handle, buf, cap, &needed);
        if (st == BLOODGRES_TRAP) {
            bg__record_trap(db, NULL);
            final_status = BG_ERR_TRAP;
            break;
        }
        if (st == BLOODGRES_OK) {
            if (needed > (uint64_t)cap) {
                final_status = BG_ERR_PROTOCOL;
                break;
            }
            size_t written = (size_t)needed;
            uint8_t *exact = written > 0 ? (uint8_t *)realloc(buf, written) : buf;
            *out_buf = exact ? exact : buf;
            *out_len = written;
            bg_thread_release();
            return BG_OK;
        }
        if (st == BLOODGRES_BUF_SMALL) {
            if (needed <= (uint64_t)cap || needed > (uint64_t)BG_MAX_IMAGE_BYTES) {
                final_status = BG_ERR_PROTOCOL;
                break;
            }
            size_t target = (size_t)needed;
            if (attempt > 0) {
                size_t headroom = target / 8u;
                if (headroom < 4096u) {
                    headroom = 4096u;
                }
                if (target <= BG_MAX_IMAGE_BYTES - headroom) {
                    target += headroom;
                } else {
                    target = BG_MAX_IMAGE_BYTES;
                }
            }
            uint8_t *grown = (uint8_t *)realloc(buf, target);
            if (!grown) {
                final_status = BG_ERR_NOMEM;
                break;
            }
            buf = grown;
            cap = target;
            continue;
        }
        final_status = (st == BLOODGRES_ERR_NOT_FOUND) ? BG_ERR_NOT_FOUND : BG_ERR_ABI;
        break;
    }

    free(buf);
    bg_thread_release();
    return final_status;
}

static inline void bg_free_image(uint8_t *buf) {
    free(buf);
}

static inline bg_db_t *bg_load_image_ex(
    const uint8_t *data,
    size_t len,
    const char *user,
    const char *database
) {
    if (!data || len == 0) {
        return NULL;
    }
    if (bg_thread_retain() != 0) {
        return NULL;
    }
    uint64_t handle = 0;
    int32_t st = bloodgres_engine_load_image(data, len, &handle);
    bg_thread_release();
    if (st != BLOODGRES_OK || handle == 0) {
        return NULL;
    }
    bg_engine_t *eng = bg__engine_create(handle);
    if (!eng) {
        return NULL;
    }
    return bg__wrap_engine(eng, user, database);
}

static inline bg_db_t *bg_load_image(const uint8_t *data, size_t len) {
    return bg_load_image_ex(data, len, "postgres", "postgres");
}

static inline bg_status_t bg_cancel_query(bg_db_t *db, int32_t pid, int32_t secret_key) {
    if (!db || !db->eng || db->eng->handle == 0) {
        return BG_ERR_INVALID;
    }
    if (bg__engine_is_poisoned(db->eng)) {
        return BG_ERR_POISONED;
    }
    if (bg_thread_retain() != 0) {
        return BG_ERR_THREAD;
    }
    int32_t st = bloodgres_engine_cancel_query(db->eng->handle, pid, secret_key);
    if (st == BLOODGRES_TRAP) {
        bg__record_trap(db, NULL);
        bg_thread_release();
        return BG_ERR_TRAP;
    }
    bg_thread_release();
    if (st == BLOODGRES_OK) {
        return BG_OK;
    }
    if (st == BLOODGRES_ERR_NOT_FOUND) {
        return BG_ERR_NOT_FOUND;
    }
    return BG_ERR_ABI;
}

static inline bg_status_t bg_checkpoint(bg_db_t *db) {
    if (!db || !db->eng || db->eng->handle == 0) {
        return BG_ERR_INVALID;
    }
    if (bg__engine_is_poisoned(db->eng)) {
        return BG_ERR_POISONED;
    }
    if (bg_thread_retain() != 0) {
        return BG_ERR_THREAD;
    }
    int32_t st = bloodgres_engine_checkpoint(db->eng->handle);
    if (st == BLOODGRES_TRAP) {
        bg__record_trap(db, NULL);
        bg_thread_release();
        return BG_ERR_TRAP;
    }
    bg_thread_release();
    if (st == BLOODGRES_OK) {
        return BG_OK;
    }
    if (st == BLOODGRES_ERR_NOT_FOUND) {
        return BG_ERR_NOT_FOUND;
    }
    return BG_ERR_ABI;
}

static inline uint64_t bg_wal_bytes(bg_db_t *db) {
    if (!db || !db->eng || db->eng->handle == 0 || bg__engine_is_poisoned(db->eng)) {
        return 0u;
    }
    if (bg_thread_retain() != 0) {
        return 0u;
    }
    uint64_t bytes = bloodgres_engine_wal_bytes(db->eng->handle);
    bg_thread_release();
    return bytes;
}

#ifdef __cplusplus
}
#endif

#endif /* BLOODGRES_CLIENT_H */
