// Hardware-free deterministic fixture for the actual dynamic library boundary.
//
// Listen-only handles replay a fixed receive script. Transmit handles accept
// frames and echo them back as TX records, with special identifiers to force
// the driver error paths:
//   0x7ff  driver queue full (status 1)
//   0x7fe  vendor error 77
//   0x7fd  bus-off (CX_ERR_BUS_OFF)
//   0x7fc  an error frame (form error) instead of the echo
// Listen-only bitrate 222222 selects a passive UDS exchange.
// Timing bitrate 111111 selects the "channel owned by another application"
// case: listen-only opens shared (CX_CAP_NO_INIT), transmit opens fail.
#include "adapter.h"
#include <cstring>
#include <deque>
#include <new>

namespace {
struct Context {
    unsigned next = 0;
    bool transmit = false;
    bool diagnostics = false;
    uint32_t caps = 0;
    std::deque<Record> echo;
    uint64_t sent = 0;
};
constexpr Device channel{42, 123, 1, 1};
constexpr unsigned echo_limit = 64;
}
CX_EXPORT uint32_t cx_version() { return 3; }
CX_EXPORT uint32_t cx_vendor() { return 2; }
CX_EXPORT int32_t cx_discover(Device* devices, uint32_t capacity, uint32_t* count,
                              uint32_t* status) {
    *status = 0;
    *count = 0;
    if (!capacity) return -1;
    devices[0] = channel;
    *count = 1;
    return 0;
}
CX_EXPORT int32_t cx_open(const Device* device, const Timing* timing, uint32_t mode,
                          void** handle, uint32_t* status) {
    *handle = nullptr;
    *status = 0;
    if (device->channel != channel.channel || device->device_id != channel.device_id ||
        device->controller != channel.controller) {
        *status = 99;
        return -1;
    }
    if (mode > CX_MODE_TRANSMIT) { *status = CX_ERR_UNSUPPORTED; return -1; }
    const bool shared = timing->nominal_bitrate == 111111;
    if (mode == CX_MODE_TRANSMIT && shared) { *status = CX_ERR_NO_INIT_ACCESS; return -1; }
    auto* context = new (std::nothrow) Context{};
    if (!context) return -1;
    context->transmit = mode == CX_MODE_TRANSMIT;
    context->diagnostics = timing->nominal_bitrate == 222222;
    context->caps = (context->transmit ? CX_CAP_TX : 0) | (shared ? CX_CAP_NO_INIT : 0);
    *handle = context;
    return 0;
}
CX_EXPORT uint32_t cx_caps(void* handle) { return static_cast<Context*>(handle)->caps; }
CX_EXPORT int32_t cx_read(void* handle, Record* out, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    *out = {};
    *status = 0;
    if (context->transmit) {
        if (context->echo.empty()) return 0;
        *out = context->echo.front();
        context->echo.pop_front();
        if (out->id != 0x7fc) return 1;
        const auto ticks = out->ticks;
        *out = {};
        out->ticks = ticks;
        out->id = 2;
        return 5;
    }
    if (context->diagnostics) {
        constexpr uint8_t frames[][8] = {
            {3, 0x22, 0xf1, 0x90},
            {3, 0x7f, 0x22, 0x78},
            {0x10, 20, 0x62, 0xf1, 0x90, 'A', 'B', 'C'},
            {0x30, 0, 0},
            {0x21, 'D', 'E', 'F', 'G', 'H', 'J', 'K'},
            {0x22, 'L', 'M', 'N', 'P', 'R', 'S', 'T'},
        };
        const auto i = context->next++;
        if (i == 6) return 0;
        if (i > 6) { *status = 99; return -1; }
        out->ticks = 100 + i;
        out->id = (i == 0 || i == 3) ? 0x7e0 : 0x7e8;
        out->dlc = 8;
        std::memcpy(out->data, frames[i], 8);
        return 1;
    }
    switch (context->next++) {
        case 0:
            out->ticks = 100;
            out->id = 0x123;
            out->dlc = 2;
            out->data[0] = 0xab;
            out->data[1] = 0xcd;
            return 1;
        case 1:
            *status = 64;
            return 2;
        case 2:
            out->ticks = 50;
            out->id = 0x1abcde;
            out->flags = 7;
            out->dlc = 15;
            out->data[63] = 0x42;
            return 1;
        case 3:
            out->ticks = 60;
            out->id = 1;
            return 1;
        case 4:
            *status = 8;
            return 3;
        case 5:
            out->ticks = 70;
            out->id = 4;
            out->data[0] = 1;
            return 5;
        case 6:
            out->ticks = 80;
            return 5;
        case 7:
            return 0;
        default:
            *status = 99;
            return -1;
    }
}
CX_EXPORT int32_t cx_transmit(void* handle, const Record* frame, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    *status = 0;
    if (!(context->caps & CX_CAP_TX)) { *status = CX_ERR_TX_DISABLED; return -1; }
    if (frame->id == 0x7ff) return 1;
    if (frame->id == 0x7fe) { *status = 77; return -1; }
    if (frame->id == 0x7fd) { *status = CX_ERR_BUS_OFF; return -1; }
    if (context->echo.size() >= echo_limit) return 1;
    Record echo = *frame;
    echo.ticks = 1000 + context->sent++;
    echo.flags |= 16;
    context->echo.push_back(echo);
    return 0;
}
CX_EXPORT int32_t cx_close(void* handle, uint32_t* status) {
    delete static_cast<Context*>(handle);
    *status = 0;
    return 0;
}
