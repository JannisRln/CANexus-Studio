// Hardware-free deterministic fixture for the actual dynamic library boundary.
#include "adapter.h"
#include <new>

namespace {
struct Context { unsigned next = 0; };
constexpr Device channel{42, 123, 1, 1};
}
CX_EXPORT uint32_t cx_version() { return 1; }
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
CX_EXPORT int32_t cx_open(const Device* device, const Timing*, void** handle,
                          uint32_t* status) {
    *handle = nullptr;
    *status = 0;
    if (device->channel != channel.channel || device->device_id != channel.device_id ||
        device->controller != channel.controller) {
        *status = 99;
        return -1;
    }
    *handle = new (std::nothrow) Context{};
    return *handle ? 0 : -1;
}
CX_EXPORT int32_t cx_read(void* handle, Record* out, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    *out = {};
    *status = 0;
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
            return 0;
        default:
            *status = 99;
            return -1;
    }
}
CX_EXPORT int32_t cx_close(void* handle, uint32_t* status) {
    delete static_cast<Context*>(handle);
    *status = 0;
    return 0;
}
