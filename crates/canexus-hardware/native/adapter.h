#pragma once
#include <stdint.h>

#ifdef _WIN32
#define CX_EXPORT extern "C" __declspec(dllexport)
#else
#define CX_EXPORT extern "C" __attribute__((visibility("default")))
#endif

struct Device {
    uint32_t channel, device_id, controller, capabilities;
};
struct Timing {
    uint32_t nominal_bitrate, data_bitrate, clock_hz;
    uint32_t nominal_brp, nominal_tseg1, nominal_tseg2, nominal_sjw;
    uint32_t data_brp, data_tseg1, data_tseg2, data_sjw;
};
struct Record {
    uint64_t ticks;
    uint32_t id;
    uint8_t flags, dlc, data[64], reserved[2];
};
static_assert(sizeof(Device) == 16);
static_assert(sizeof(Timing) == 44);
static_assert(sizeof(Record) == 80);

// Status values: 0 empty/success, 1 frame, 2 overflow (count unknown),
// 3 bus health, 4 other event, -1 fatal. Open never enables transmission.
CX_EXPORT uint32_t cx_version();
CX_EXPORT uint32_t cx_vendor();
CX_EXPORT int32_t cx_discover(Device*, uint32_t, uint32_t*, uint32_t*);
CX_EXPORT int32_t cx_open(const Device*, const Timing*, void**, uint32_t*);
CX_EXPORT int32_t cx_read(void*, Record*, uint32_t*);
CX_EXPORT int32_t cx_close(void*, uint32_t*);
