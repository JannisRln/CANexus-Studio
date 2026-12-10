#ifndef CANEXUS_CAPTURE_H
#define CANEXUS_CAPTURE_H
#include "canexus_plugin.h"
#include <stddef.h>
#include <string.h>

/** Decode unaligned little-endian wire values without native struct casts. */
static inline uint32_t cx_le32(const uint8_t *p) {
    return (uint32_t)p[0] | ((uint32_t)p[1] << 8) |
           ((uint32_t)p[2] << 16) | ((uint32_t)p[3] << 24);
}
static inline uint64_t cx_le64(const uint8_t *p) {
    return (uint64_t)cx_le32(p) | ((uint64_t)cx_le32(p + 4) << 32);
}

/** Validated chunk cursor. All pointers borrow the original callback buffer. */
typedef struct {
    const uint8_t *next;
    size_t remaining;
    uint32_t events;
    uint8_t transport;
    uint64_t generation, subscription, source;
} cx_capture_cursor;

/** Validate framing and every record before exposing any payload. */
static inline cx_status cx_capture_open(const uint8_t *p, size_t n,
                                         cx_capture_cursor *out) {
    if (!p || !out || n < CX_CAPTURE_HEADER_BYTES || n > CX_CAPTURE_MAX_BYTES ||
        memcmp(p, "CXB2", 4) || (p[4] != 1 && p[4] != 2) ||
        p[5] || p[6] || p[7] || cx_le32(p + 44)) return CX_ERR_ARGUMENT;
    uint32_t total = cx_le32(p + 32), offset = cx_le32(p + 36);
    uint32_t count = cx_le32(p + 40);
    if (!count || count > CX_CAPTURE_MAX_EVENTS || offset > total ||
        count > total - offset) return CX_ERR_ARGUMENT;
    size_t left = n - CX_CAPTURE_HEADER_BYTES;
    const uint8_t *record = p + CX_CAPTURE_HEADER_BYTES;
    for (uint32_t i = 0; i < count; ++i) {
        if (left < CX_CAPTURE_RECORD_BYTES) return CX_ERR_ARGUMENT;
        uint32_t length = cx_le32(record + 48);
        if (length > left - CX_CAPTURE_RECORD_BYTES ||
            record[12] > 1 || record[13] > 3 || record[14] > 3 ||
            record[15] || record[58] || record[59] ||
            !cx_le64(record + 40)) return CX_ERR_ARGUMENT;
        if (p[4] == 1) {
            if (length > 64 || record[56] > 31 || record[57] > 15)
                return CX_ERR_ARGUMENT;
        } else if (cx_le32(record + 52) || record[56] || record[57]) {
            return CX_ERR_ARGUMENT;
        }
        size_t step = CX_CAPTURE_RECORD_BYTES + (size_t)length;
        record += step;
        left -= step;
    }
    if (left) return CX_ERR_ARGUMENT;
    *out = (cx_capture_cursor){p + CX_CAPTURE_HEADER_BYTES,
        n - CX_CAPTURE_HEADER_BYTES, count, p[4],
        cx_le64(p + 8), cx_le64(p + 16), cx_le64(p + 24)};
    return CX_OK;
}

/** Borrow a single validated record; returns NULL at end. */
static inline const uint8_t *cx_capture_next(cx_capture_cursor *cursor,
                                             uint32_t *payload_len) {
    if (!cursor || !payload_len || !cursor->events) return NULL;
    const uint8_t *record = cursor->next;
    *payload_len = cx_le32(record + 48);
    size_t step = CX_CAPTURE_RECORD_BYTES + (size_t)*payload_len;
    cursor->next += step;
    cursor->remaining -= step;
    --cursor->events;
    return record;
}
#endif
