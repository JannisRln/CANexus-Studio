#ifndef CANEXUS_TRACE_VIEW_H
#define CANEXUS_TRACE_VIEW_H
#include "canexus_capture.h"

/** Limits of the experimental Trace View contract, schema version 1. */
#define CX_TRACE_MAX_ROWS 64u
#define CX_TRACE_MAX_VALUE_COLUMNS 8u
/** Smallest max_request_bytes a trace_view.rows action may declare. */
#define CX_TRACE_ROWS_REQUEST_BYTES 8186u

/** Open a trace_view.rows request: view ID (u16 length, UTF-8), then one
 * CXB2 CAN chunk. The view ID is not NUL-terminated. All pointers borrow the
 * request. The chunk names no source, session or counters (all zero).
 */
static inline cx_status cx_trace_rows_open(const uint8_t *p, size_t n,
    const char **view, uint32_t *view_len, cx_capture_cursor *rows) {
    if (!p || !view || !view_len || !rows || n < 2) return CX_ERR_ARGUMENT;
    uint32_t length = (uint32_t)p[0] | ((uint32_t)p[1] << 8);
    if (!length || length > n - 2) return CX_ERR_ARGUMENT;
    cx_status status = cx_capture_open(p + 2 + length, n - 2 - length, rows);
    if (status != CX_OK) return status;
    if (rows->transport != 1 || rows->events > CX_TRACE_MAX_ROWS)
        return CX_ERR_ARGUMENT;
    *view = (const char *)(p + 2);
    *view_len = length;
    return CX_OK;
}
#endif
