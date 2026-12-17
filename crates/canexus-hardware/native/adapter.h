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

// ABI revision 3.
//
// Read status values: 0 empty/success, 1 frame, 2 overflow (count unknown),
// 3 bus health, 4 other event, 5 PCAN error report, -1 fatal.
// Result 5: Record.ticks = hardware microseconds, id = PCAN error class,
// data[0] = direction (0 TX, 1 RX). Class 0 is counter-only, not an error frame.
// Open modes: CX_MODE_LISTEN_ONLY never transmits; CX_MODE_TRANSMIT opens the
// channel with exclusive configuration rights and normal (acknowledging)
// output: the controller ACKs other nodes' frames from open on, even while
// the host is disarmed, but no frame is ever sent before an explicit arm.
// Listen-only is silent only when init access is granted; in shared mode
// (CX_CAP_NO_INIT) the owner's output mode applies and nothing is changed.
// Timestamps: one clock domain per capture (Vector Classic uses the raw event
// timestamp, FD uses the synchronized one). Open never arms transmission: arming is a host-side session
// decision (DEV-DEC-016); cx_transmit only refuses or executes.
// Transmit status values: 0 accepted by the driver queue (not a bus
// confirmation), 1 driver queue full (nothing queued, never blocks),
// -1 error with a vendor or CX_ERR_* status.
enum : uint32_t {
    CX_MODE_LISTEN_ONLY = 0,
    CX_MODE_TRANSMIT = 1,
};
enum : uint32_t {
    CX_CAP_TX = 1,        // transmission is possible on this handle
    CX_CAP_NO_INIT = 2,   // another application configures the channel; the
                          // requested timing was NOT applied (shared receive)
};
enum : uint32_t {
    CX_ERR_UNSUPPORTED = 0xC0000001u,
    CX_ERR_NO_INIT_ACCESS = 0xC0000002u,
    CX_ERR_NOT_FOUND = 0xC0000003u,
    CX_ERR_BAD_TIMING = 0xC0000004u,
    CX_ERR_TX_DISABLED = 0xC0000005u,
    CX_ERR_BAD_FRAME = 0xC0000006u,
    CX_ERR_BUS_OFF = 0xC0000007u,
    CX_ERR_CAPACITY = 0xC0000008u,
    CX_ERR_DISCONNECTED = 0xC0000009u,
    CX_ERR_IN_USE = 0xC000000Au,
};
// Record flags: 1 extended id, 2 FD, 4 BRS, 8 ESI, 16 TX echo, 32 RTR.
CX_EXPORT uint32_t cx_version();
CX_EXPORT uint32_t cx_vendor();
CX_EXPORT int32_t cx_discover(Device*, uint32_t, uint32_t*, uint32_t*);
CX_EXPORT int32_t cx_open(const Device*, const Timing*, uint32_t mode, void**, uint32_t*);
CX_EXPORT uint32_t cx_caps(void*);
CX_EXPORT int32_t cx_read(void*, Record*, uint32_t*);
CX_EXPORT int32_t cx_transmit(void*, const Record*, uint32_t*);
CX_EXPORT int32_t cx_close(void*, uint32_t*);
