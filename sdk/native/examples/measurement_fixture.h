/* Independent virtual source for the experimental CXM0/0.1 command contract.
 * No capture callback, hardware access, GUI, TX or host pointers retained. */
#ifndef CX_MEASUREMENT_FIXTURE_H
#define CX_MEASUREMENT_FIXTURE_H
#include <stdbool.h>

#define MEAS_MAX_RECORDS 256u
#define MEAS_HEADER 20u
#define MEAS_RECORD 32u

static void meas_put(uint8_t *p, uint64_t value, unsigned len) {
    for (unsigned i = 0; i < len; ++i) p[i] = (uint8_t)(value >> (i * 8));
}
static uint64_t meas_get(const uint8_t *p, unsigned len) {
    uint64_t value = 0;
    for (unsigned i = 0; i < len; ++i) value |= (uint64_t)p[i] << (i * 8);
    return value;
}
static void meas_header(uint8_t *p, uint8_t kind, uint32_t len, uint64_t lease) {
    memcpy(p, "CXM0", 4);
    p[4] = 0; p[5] = 1; p[6] = kind; p[7] = 0;
    meas_put(p + 8, len - MEAS_HEADER, 4);
    meas_put(p + 12, lease, 8);
}
static uint8_t *meas_string(uint8_t *p, const char *s) {
    size_t n = strlen(s);
    *p++ = (uint8_t)n;
    memcpy(p, s, n);
    return p + n;
}
static uint8_t *meas_object(uint8_t *p, uint32_t id, const char *name, const char *unit, uint8_t kind) {
    meas_put(p, id, 4); p += 4;
    p = meas_string(p, "virtual-ecu");
    p = meas_string(p, name);
    p = meas_string(p, unit);
    *p++ = kind;
    meas_put(p, 7, 8); p += 8; /* Provider-local synthetic clock. */
    meas_put(p, 1000000, 8); p += 8;
    meas_put(p, 1, 8); p += 8;
    meas_put(p, 250, 8); p += 8; /* Declared uncertainty, not host correlation. */
    return p;
}
static cx_status meas_discovery(uint8_t *out, uint32_t cap, uint32_t *written) {
    uint8_t bytes[256] = {0};
    uint8_t *p = bytes + MEAS_HEADER;
    *p++ = 1; /* Passive-only capability. */
    p = meas_string(p, "org.canexus.sdk.measurement");
    meas_put(p, 2, 2); p += 2;
    p = meas_object(p, 1, "counter", "count", 2);
    p = meas_object(p, 2, "temperature", "degC", 3);
    uint32_t len = (uint32_t)(p - bytes);
    meas_header(bytes, 1, len, 0);
    return write_reply(bytes, len, out, cap, written);
}
static cx_status meas_poll(state *s, uint16_t credits, uint8_t *out, uint32_t cap, uint32_t *written) {
    if (!s->measurement_active) return CX_ERR_HANDLE;
    if (!credits || credits > MEAS_MAX_RECORDS || s->measurement_sequence > UINT64_MAX - credits) return CX_ERR_LIMIT;
    uint32_t len = MEAS_HEADER + 2u + MEAS_RECORD * credits;
    if (len > cap || !out) return CX_ERR_BUFFER;
    meas_header(out, 2, len, s->measurement_lease);
    meas_put(out + MEAS_HEADER, credits, 2);
    for (uint16_t i = 0; i < credits; ++i) {
        uint64_t seq = s->measurement_sequence++;
        uint8_t *p = out + MEAS_HEADER + 2 + i * MEAS_RECORD;
        uint32_t id = (uint32_t)(seq % 2 + 1);
        uint8_t quality = seq % 7 == 6 ? 4 : 0;
        meas_put(p, id, 4);
        meas_put(p + 4, seq, 8);
        meas_put(p + 12, seq, 8);
        p[20] = quality;
        p[21] = quality ? 0 : (id == 1 ? 2 : 3);
        p[22] = 0; p[23] = 0;
        meas_put(p + 24, quality ? 0 : (id == 1 ? UINT64_MAX - seq : UINT64_C(0x41c80000)), 8);
    }
    *written = len;
    return CX_OK;
}
static cx_status measurement_command(state *s, const uint8_t *action, uint32_t action_len,
    const uint8_t *request, uint32_t request_len, uint8_t *reply, uint32_t capacity, uint32_t *written) {
    if (action_is(action, action_len, "measurement.discover") && !request_len)
        return meas_discovery(reply, capacity, written);
    if (action_is(action, action_len, "measurement.start") && request_len == 8) {
        uint64_t lease = meas_get(request, 8);
        if (s->measurement_active || lease <= s->measurement_lease) return CX_ERR_HANDLE;
        s->measurement_lease = lease;
        s->measurement_sequence = 0;
        s->measurement_active = true;
        return CX_OK;
    }
    if (action_is(action, action_len, "measurement.poll") && request_len == 2)
        return meas_poll(s, (uint16_t)meas_get(request, 2), reply, capacity, written);
    if (action_is(action, action_len, "measurement.cancel") && request_len == 8) {
        if (!s->measurement_active || meas_get(request, 8) != s->measurement_lease) return CX_ERR_HANDLE;
        s->measurement_active = false;
        return CX_OK;
    }
    return CX_ERR_ACTION;
}
#endif
