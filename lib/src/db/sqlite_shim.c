// Safe C shims for gymclaw's Blood FFI:
// 1. Copy SQLite column/value/changeset bytes into Blood-owned slices (eliminating std.Unsafe).
// 2. Real SQLite engine-level read-only authorizer (blocks personal_calendar_state, masks user_profile.ics_token even through CTEs/aliases).
#include <sqlite3.h>
#include <stdint.h>
#include <stddef.h>
#include <string.h>
#include <strings.h>

int64_t gymclaw_sqlite_column_copy(uint64_t stmt_raw, int32_t col, uint8_t *dst, size_t cap) {
    sqlite3_stmt *stmt = (sqlite3_stmt *)(uintptr_t)stmt_raw;
    if (!stmt || !dst || cap == 0) return 0;
    int kind = sqlite3_column_type(stmt, col);
    int n = sqlite3_column_bytes(stmt, col);
    if (n <= 0) return 0;
    size_t to_copy = (size_t)n < cap ? (size_t)n : cap;
    const void *src = (kind == SQLITE_TEXT)
        ? (const void *)sqlite3_column_text(stmt, col)
        : sqlite3_column_blob(stmt, col);
    if (!src) return 0;
    memcpy(dst, src, to_copy);
    return (int64_t)to_copy;
}

int64_t gymclaw_sqlite_value_copy(uint64_t val_raw, uint8_t *dst, size_t cap) {
    sqlite3_value *val = (sqlite3_value *)(uintptr_t)val_raw;
    if (!val || !dst || cap == 0) return 0;
    int kind = sqlite3_value_type(val);
    int n = sqlite3_value_bytes(val);
    if (n <= 0) return 0;
    size_t to_copy = (size_t)n < cap ? (size_t)n : cap;
    const void *src = (kind == SQLITE_TEXT)
        ? (const void *)sqlite3_value_text(val)
        : sqlite3_value_blob(val);
    if (!src) return 0;
    memcpy(dst, src, to_copy);
    return (int64_t)to_copy;
}

int64_t gymclaw_sqlite_copy_bytes(uint64_t src_addr, uint8_t *dst, size_t len) {
    if (!src_addr || !dst || len == 0) return 0;
    const void *src = (const void *)(uintptr_t)src_addr;
    memcpy(dst, src, len);
    return (int64_t)len;
}

static int gymclaw_readonly_authorizer(
    void *user_data,
    int action,
    const char *arg1,
    const char *arg2,
    const char *db_name,
    const char *trigger_or_view
) {
    (void)user_data;
    (void)db_name;
    (void)trigger_or_view;
    switch (action) {
        case SQLITE_SELECT:
        case SQLITE_FUNCTION:
        case SQLITE_RECURSIVE:
            return SQLITE_OK;
        case SQLITE_READ:
            if (arg1 && strcasecmp(arg1, "personal_calendar_state") == 0) {
                return SQLITE_DENY;
            }
            if (arg1 && arg2 &&
                strcasecmp(arg1, "user_profile") == 0 &&
                strcasecmp(arg2, "ics_token") == 0) {
                return SQLITE_IGNORE;
            }
            return SQLITE_OK;
        case SQLITE_PRAGMA:
            if (arg1 && (
                strcasecmp(arg1, "table_info") == 0 ||
                strcasecmp(arg1, "table_xinfo") == 0 ||
                strcasecmp(arg1, "table_list") == 0 ||
                strcasecmp(arg1, "index_list") == 0 ||
                strcasecmp(arg1, "index_info") == 0 ||
                strcasecmp(arg1, "foreign_key_list") == 0
            )) {
                return SQLITE_OK;
            }
            return SQLITE_DENY;
        default:
            return SQLITE_DENY;
    }
}

int32_t gymclaw_sqlite_set_readonly_authorizer(uint64_t db_raw) {
    sqlite3 *db = (sqlite3 *)(uintptr_t)db_raw;
    if (!db) return SQLITE_MISUSE;
    return sqlite3_set_authorizer(db, gymclaw_readonly_authorizer, NULL);
}

int32_t gymclaw_sqlite_clear_authorizer(uint64_t db_raw) {
    sqlite3 *db = (sqlite3 *)(uintptr_t)db_raw;
    if (!db) return SQLITE_MISUSE;
    return sqlite3_set_authorizer(db, NULL, NULL);
}
