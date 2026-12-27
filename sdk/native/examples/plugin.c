#include <stdint.h>
#include "descriptor.h"
#include "canexus_capture.h"
#include <string.h>
#include <stdbool.h>

typedef struct {
    cx_instance id;
    uint64_t frames;
    uint8_t last_value;
    uint64_t measurement_lease;
    uint64_t measurement_sequence;
    bool measurement_active;
    /* Last command of the Trace observer example without an answer. */
    uint8_t command;
    bool waiting;
} state;
static state instances[16];
static cx_instance next_id = 1;

static state *find(cx_instance id) {
    if (!id) return NULL;
    for (size_t i = 0; i < 16; ++i)
        if (instances[i].id == id) return &instances[i];
    return NULL;
}

static cx_status write_reply(const uint8_t *data, uint32_t len,
                             uint8_t *out, uint32_t capacity, uint32_t *written) {
    if (!written) return CX_ERR_ARGUMENT;
    *written = 0;
    if (len > capacity || (len && !out)) return CX_ERR_BUFFER;
    if (len) memcpy(out, data, len);
    *written = len;
    return CX_OK;
}

uint32_t CX_CALL cx_plugin_abi_version(void) {
    return CX_EXAMPLE_ABI;
}

cx_status CX_CALL cx_plugin_descriptor(uint8_t *out, uint32_t capacity,
                                        uint32_t *written) {
    return write_reply(cx_descriptor_bytes, (uint32_t)sizeof cx_descriptor_bytes,
                       out, capacity, written);
}

cx_status CX_CALL cx_plugin_create(cx_instance *out) {
    if (!out) return CX_ERR_ARGUMENT;
    *out = 0;
    if (!next_id) return CX_ERR_LIMIT;
    for (size_t i = 0; i < 16; ++i) {
        if (!instances[i].id) {
            instances[i] = (state){.id = next_id++};
            *out = instances[i].id;
            return CX_OK;
        }
    }
    return CX_ERR_LIMIT;
}

cx_status CX_CALL cx_plugin_destroy(cx_instance id) {
    state *s = find(id);
    if (!s) return CX_ERR_HANDLE;
    memset(s, 0, sizeof *s);
    return CX_OK;
}

static int action_is(const uint8_t *p, uint32_t n, const char *name) {
    return p && n == strlen(name) && !memcmp(p, name, n);
}

#ifdef CX_EXAMPLE_MEASUREMENT
#include "measurement_fixture.h"
#endif
#ifdef CX_EXAMPLE_TRACE
#include "trace_view_fixture.h"
#endif
#ifdef CX_EXAMPLE_OBSERVER
#include "trace_observer_fixture.h"
#endif

#ifndef CX_OMIT_INVOKE
cx_status CX_CALL cx_plugin_invoke(cx_instance id, const uint8_t *action,
    uint32_t action_len, const uint8_t *request, uint32_t request_len,
    uint8_t *reply, uint32_t capacity, uint32_t *written) {
    if (!written) return CX_ERR_ARGUMENT;
    *written = 0;
    state *s = find(id);
    if (!s) return CX_ERR_HANDLE;
    if (request_len && !request) return CX_ERR_ARGUMENT;
#if defined(CX_EXAMPLE_MEASUREMENT)
    return measurement_command(s, action, action_len, request, request_len, reply, capacity, written);
#elif defined(CX_EXAMPLE_TRACE)
    if (action_is(action, action_len, "trace_view.describe") && !request_len)
        return write_reply((const uint8_t *)trace_views, sizeof trace_views - 1,
                           reply, capacity, written);
    if (action_is(action, action_len, "trace_view.rows"))
        return trace_rows(request, request_len, reply, capacity, written);
#elif defined(CX_EXAMPLE_OBSERVER)
    if (action_is(action, action_len, "trace_observer.describe") && !request_len)
        return write_reply((const uint8_t *)trace_observer, sizeof trace_observer - 1,
                           reply, capacity, written);
    if (action_is(action, action_len, "trace_observer.observe"))
        return trace_observe(s, request, request_len, reply, capacity, written);
#elif CX_EXAMPLE_KIND == 1
    if (action_is(action, action_len, "sample.read") && !request_len) {
        uint8_t bytes[9];
        for (unsigned i = 0; i < 8; ++i)
            bytes[i] = (uint8_t)(s->frames >> (i * 8));
        bytes[8] = s->last_value;
        return write_reply(bytes, sizeof bytes, reply, capacity, written);
    }
#elif CX_EXAMPLE_KIND == 4
    if (action_is(action, action_len, "panel.describe") && !request_len) {
        static const char json[] =
            "{\"schema_version\":1,\"panels\":["
            "{\"id\":\"overview\",\"title\":\"SDK overview\",\"state_version\":1,"
            "\"controls\":[{\"kind\":\"text\",\"id\":\"info\",\"text\":\"External C plugin\"}]},"
            "{\"id\":\"details\",\"title\":\"SDK details\",\"state_version\":1,"
            "\"controls\":[{\"kind\":\"text\",\"id\":\"info\",\"text\":\"Independent view\"}]}]}";
        return write_reply((const uint8_t *)json, sizeof json - 1,
                           reply, capacity, written);
    }
#elif CX_EXAMPLE_KIND == 3
    /* A bounded byte conversion demonstration, not a registered format handler. */
    if (action_is(action, action_len, "format.encode") ||
        action_is(action, action_len, "format.decode")) {
        if (request_len > 4096 || request_len > capacity ||
            (request_len && !reply)) return CX_ERR_BUFFER;
        for (uint32_t i = 0; i < request_len; ++i)
            reply[i] = request[i] ^ 0x5a;
        *written = request_len;
        return CX_OK;
    }
#elif CX_EXAMPLE_KIND == 5
    if (action_is(action, action_len, "fault.length")) {
        /* Deliberately violates only the reported length, never writes OOB. */
        *written = capacity + 1;
        return CX_OK;
    }
#endif
    return CX_ERR_ACTION;
}
#endif

cx_status CX_CALL cx_plugin_capture(cx_instance id, const uint8_t *chunk,
                                    uint32_t len) {
    state *s = find(id);
    if (!s) return CX_ERR_HANDLE;
    cx_capture_cursor cursor;
    cx_status status = cx_capture_open(chunk, len, &cursor);
    if (status != CX_OK) return status;
    uint32_t length;
    const uint8_t *record;
    while ((record = cx_capture_next(&cursor, &length))) {
        /* Sample protocol: CAN ID 0x123 carries a one-byte unsigned value. */
        if (cursor.transport == 1 && cx_le32(record + 52) == 0x123 &&
            !(record[56] & 0x11) && length) {
            if (s->frames != UINT64_MAX) ++s->frames;
            s->last_value = record[CX_CAPTURE_RECORD_BYTES];
        }
    }
    return CX_OK;
}
