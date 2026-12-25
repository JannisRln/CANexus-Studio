/* A Trace View with columns computed by the plugin. The host draws the table
 * and asks for the values of displayed frames only. A value depends on
 * nothing but its frame: frames arrive in any order and may repeat. */
#include "canexus_trace_view.h"
#include <stdarg.h>
#include <stdio.h>

static const char trace_views[] =
    "{\"schema_version\":1,\"views\":[{\"id\":\"checksum\",\"title\":\"XOR checksum\","
    "\"settings_version\":1,\"modes\":[\"fixed\",\"chronological\"],\"columns\":["
    "{\"field\":\"time\"},{\"field\":\"id\"},{\"field\":\"name\"},"
    "{\"value\":{\"id\":\"checksum\",\"kind\":\"text\"},\"title\":\"Checksum\"},"
    "{\"value\":{\"id\":\"supply\",\"kind\":\"number\",\"unit\":\"V\",\"decimals\":2},"
    "\"title\":\"Supply\"},{\"field\":\"data\"}]}]}";

typedef struct { uint8_t *out; uint32_t capacity, length; bool failed; } text_buffer;

static void append(text_buffer *text, const char *format, ...) {
    char part[96];
    va_list args;
    va_start(args, format);
    int length = vsnprintf(part, sizeof part, format, args);
    va_end(args);
    if (length < 0 || (size_t)length >= sizeof part ||
        (uint32_t)length > text->capacity - text->length) {
        text->failed = true;
        return;
    }
    memcpy(text->out + text->length, part, (size_t)length);
    text->length += (uint32_t)length;
}

static cx_status trace_rows(const uint8_t *request, uint32_t request_len,
                            uint8_t *reply, uint32_t capacity, uint32_t *written) {
    const char *view;
    uint32_t view_len, length;
    cx_capture_cursor rows;
    cx_status status = cx_trace_rows_open(request, request_len, &view, &view_len, &rows);
    if (status != CX_OK) return status;
    if (view_len != 8 || memcmp(view, "checksum", 8) || !reply) return CX_ERR_ARGUMENT;
    text_buffer text = {reply, capacity, 0, false};
    const uint8_t *record;
    append(&text, "{\"rows\":[");
    for (bool first = true; (record = cx_capture_next(&rows, &length)); first = false) {
        const uint8_t *data = record + CX_CAPTURE_RECORD_BYTES;
        append(&text, first ? "[" : ",[");
        /* Last byte: XOR of the bytes before it. */
        if (length < 2) {
            append(&text, "null");
        } else {
            uint8_t expected = 0;
            for (uint32_t i = 0; i + 1 < length; ++i) expected ^= data[i];
            if (expected == data[length - 1]) append(&text, "\"OK\"");
            else append(&text, "{\"invalid\":\"expected %02X\"}", (unsigned)expected);
        }
        /* CAN ID 0x123: 16-bit little-endian supply in 10 mV steps. Written
         * with integers so that no locale can change the decimal point. */
        if (cx_le32(record + 52) == 0x123 && !(record[56] & 0x11) && length >= 2) {
            unsigned raw = (unsigned)data[0] | ((unsigned)data[1] << 8);
            append(&text, ",%u.%02u]", raw / 100, raw % 100);
        } else {
            append(&text, ",null]");
        }
    }
    append(&text, "]}");
    if (text.failed) return CX_ERR_BUFFER;
    *written = text.length;
    return CX_OK;
}
