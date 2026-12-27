/* A Trace observer. It names the frames of a sample protocol and tells how an
 * answer went; the host draws a good one green and a bad one red.
 *
 * CAN ID 0x240 carries a command: [command]. CAN ID 0x241 carries its answer:
 * [result, command], where result 0 is positive. An answer is good only if it
 * belongs to the last command, which may have come in an earlier request. */
#include "canexus_trace_observer.h"
#include "text_buffer.h"

static const char trace_observer[] =
    "{\"schema_version\":1,\"title\":\"SDK commands\","
    "\"description\":\"Sample protocol of the SDK on CAN IDs 0x240 and 0x241.\"}";

static cx_status trace_observe(state *s, const uint8_t *request, uint32_t request_len,
                               uint8_t *reply, uint32_t capacity, uint32_t *written) {
    bool restart;
    uint32_t length;
    cx_capture_cursor frames;
    cx_status status = cx_trace_observe_open(request, request_len, &restart, &frames);
    if (status != CX_OK) return status;
    if (!reply) return CX_ERR_ARGUMENT;
    if (restart) s->waiting = false;
    text_buffer text = {reply, capacity, 0, false};
    const uint8_t *record;
    const char *separator = "";
    append(&text, "{\"frames\":[");
    for (uint32_t index = 0; (record = cx_capture_next(&frames, &length)); ++index) {
        const uint8_t *data = record + CX_CAPTURE_RECORD_BYTES;
        uint32_t id = cx_le32(record + 52);
        /* Only standard data frames belong to the protocol. */
        if (record[56] & 0x11) continue;
        if (id == 0x240 && length == 1) {
            s->waiting = true;
            s->command = data[0];
            append(&text, "%s{\"index\":%u,\"name\":\"Command %02X\",\"role\":\"request\"}",
                   separator, (unsigned)index, (unsigned)data[0]);
        } else if (id == 0x241 && length == 2) {
            bool matches = s->waiting && s->command == data[1];
            const char *result = !matches ? "caution" : data[0] ? "bad" : "good";
            append(&text, "%s{\"index\":%u,\"name\":\"Answer %02X\",\"role\":\"response\",",
                   separator, (unsigned)index, (unsigned)data[1]);
            append(&text, "\"status\":\"%s\",", result);
            if (!matches) append(&text, "\"text\":\"No matching command\"}");
            else append(&text, "\"text\":\"Result %u\"}", (unsigned)data[0]);
            if (matches) s->waiting = false;
        } else {
            continue;
        }
        separator = ",";
    }
    append(&text, "]}");
    if (text.failed) return CX_ERR_BUFFER;
    *written = text.length;
    return CX_OK;
}
