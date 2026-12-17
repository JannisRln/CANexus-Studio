#include "adapter.h"
#ifdef _WIN32
#include <windows.h>
#endif
#include <PCANBasic.h>
#include <cstdio>
#include <cstring>
#include <mutex>
#include <new>

namespace {
struct Context { TPCANHandle channel; bool fd; };
std::mutex gate;
TPCANHandle active[256]{};

TPCANBaudrate classic_rate(uint32_t rate) {
    switch (rate) {
        case 1000000: return PCAN_BAUD_1M;
        case 500000: return PCAN_BAUD_500K;
        case 250000: return PCAN_BAUD_250K;
        case 125000: return PCAN_BAUD_125K;
        case 100000: return PCAN_BAUD_100K;
        case 50000: return PCAN_BAUD_50K;
        case 20000: return PCAN_BAUD_20K;
        case 10000: return PCAN_BAUD_10K;
        default: return 0xffff;
    }
}

int32_t discover(Device* devices, uint32_t capacity, uint32_t* count, uint32_t* status) {
    DWORD n = 0;
    *count = 0;
    *status = CAN_GetValue(PCAN_NONEBUS, PCAN_ATTACHED_CHANNELS_COUNT, &n, sizeof(n));
    if (*status != PCAN_ERROR_OK) return -1;
    if (n > capacity || n > 256) { *status = CX_ERR_CAPACITY; return -1; }
    if (n == 0) return 0;
    TPCANChannelInformation info[256]{};
    *status = CAN_GetValue(PCAN_NONEBUS, PCAN_ATTACHED_CHANNELS, info,
                           n * sizeof(info[0]));
    if (*status != PCAN_ERROR_OK) return -1;
    for (DWORD i = 0; i < n; ++i) {
        devices[i] = {info[i].channel_handle, info[i].device_id,
                      info[i].controller_number,
                      (info[i].device_features & FEATURE_FD_CAPABLE) ? 1u : 0u};
    }
    *count = n;
    return 0;
}

void decode(Record* out, uint32_t id, uint8_t type, uint8_t dlc,
            const uint8_t* data, unsigned size, uint64_t ticks) {
    *out = {};
    out->ticks = ticks;
    out->id = id;
    out->dlc = dlc;
    out->flags = ((type & PCAN_MESSAGE_EXTENDED) ? 1 : 0)
               | ((type & PCAN_MESSAGE_FD) ? 2 : 0)
               | ((type & PCAN_MESSAGE_BRS) ? 4 : 0)
               | ((type & PCAN_MESSAGE_ESI) ? 8 : 0)
               | ((type & PCAN_MESSAGE_ECHO) ? 16 : 0)
               | ((type & PCAN_MESSAGE_RTR) ? 32 : 0);
    std::memcpy(out->data, data, size);
}

int32_t read_status(uint32_t status) {
    if (status == PCAN_ERROR_QRCVEMPTY) return 0;
    if (status & PCAN_ERROR_BUSOFF) return -1;
    if (status & (PCAN_ERROR_QOVERRUN | PCAN_ERROR_OVERRUN)) return 2;
    if ((status & ~(PCAN_ERROR_BUSLIGHT | PCAN_ERROR_BUSHEAVY | PCAN_ERROR_BUSPASSIVE)) == 0)
        return 3;
    return -1;
}
}
CX_EXPORT uint32_t cx_version() { return 3; }
CX_EXPORT uint32_t cx_vendor() { return 2; }

CX_EXPORT int32_t cx_discover(Device* devices, uint32_t capacity, uint32_t* count,
                              uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    return discover(devices, capacity, count, status);
}

CX_EXPORT int32_t cx_open(const Device* device, const Timing* timing, uint32_t mode,
                          void** handle, uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    *handle = nullptr;
    *status = 0;
    // PCAN transmission is intentionally not implemented: the channel is
    // always opened listen-only and verified. Refuse clearly, never silently.
    if (mode != CX_MODE_LISTEN_ONLY) { *status = CX_ERR_UNSUPPORTED; return -1; }
    Device devices[256]{};
    uint32_t count = 0;
    if (discover(devices, 256, &count, status)) return -1;
    bool found = false;
    for (uint32_t i = 0; i < count; ++i) {
        const auto& d = devices[i];
        if (d.channel == device->channel && d.device_id == device->device_id &&
            d.controller == device->controller && (!timing->data_bitrate || d.capabilities))
            found = true;
    }
    if (!found || device->channel > 0xffff || device->channel == PCAN_NONEBUS) {
        *status = CX_ERR_NOT_FOUND;
        return -1;
    }
    auto channel = static_cast<TPCANHandle>(device->channel);
    unsigned slot = 256;
    for (unsigned i = 0; i < 256; ++i) {
        if (active[i] == channel) { *status = CX_ERR_IN_USE; return -1; }
        if (active[i] == 0 && slot == 256) slot = i;
    }
    if (slot == 256) { *status = CX_ERR_CAPACITY; return -1; }
    DWORD condition = 0;
    *status = CAN_GetValue(channel, PCAN_CHANNEL_CONDITION, &condition, sizeof(condition));
    if (*status) return -1;
    if (condition != PCAN_CHANNEL_AVAILABLE) { *status = CX_ERR_IN_USE; return -1; }
    DWORD listen = PCAN_PARAMETER_ON;
    *status = CAN_SetValue(channel, PCAN_LISTEN_ONLY, &listen, sizeof(listen));
    if (*status) return -1;
    const bool fd = timing->data_bitrate != 0;
    if (fd) {
        char config[256];
        int n = std::snprintf(config, sizeof(config),
            "f_clock=%u,nom_brp=%u,nom_tseg1=%u,nom_tseg2=%u,nom_sjw=%u,"
            "data_brp=%u,data_tseg1=%u,data_tseg2=%u,data_sjw=%u",
            timing->clock_hz, timing->nominal_brp, timing->nominal_tseg1,
            timing->nominal_tseg2, timing->nominal_sjw, timing->data_brp,
            timing->data_tseg1, timing->data_tseg2, timing->data_sjw);
        if (n < 0 || static_cast<unsigned>(n) >= sizeof(config)) {
            *status = CX_ERR_BAD_TIMING;
            return -1;
        }
        *status = CAN_InitializeFD(channel, config);
    } else {
        auto baud = classic_rate(timing->nominal_bitrate);
        if (baud == 0xffff) { *status = CX_ERR_BAD_TIMING; return -1; }
        *status = CAN_Initialize(channel, baud, 0, 0, 0);
    }
    if (*status != PCAN_ERROR_OK) {
        if (*status == PCAN_ERROR_CAUTION) CAN_Uninitialize(channel);
        return -1;
    }
    listen = 0;
    *status = CAN_GetValue(channel, PCAN_LISTEN_ONLY, &listen, sizeof(listen));
    if (*status || listen != PCAN_PARAMETER_ON) {
        if (!*status) *status = CX_ERR_UNSUPPORTED;
        CAN_Uninitialize(channel);
        return -1;
    }
    const BYTE allow_errors = PCAN_PARAMETER_ON;
    *status = CAN_SetValue(channel, PCAN_ALLOW_ERROR_FRAMES, &allow_errors, sizeof(allow_errors));
    if (*status != PCAN_ERROR_OK) {
        CAN_Uninitialize(channel);
        return -1;
    }
    auto* context = new (std::nothrow) Context{channel, fd};
    if (!context) { CAN_Uninitialize(channel); *status = CX_ERR_CAPACITY; return -1; }
    active[slot] = channel;
    *handle = context;
    return 0;
}

CX_EXPORT uint32_t cx_caps(void*) { return 0; }

CX_EXPORT int32_t cx_transmit(void*, const Record*, uint32_t* status) {
    *status = CX_ERR_TX_DISABLED;
    return -1;
}

CX_EXPORT int32_t cx_read(void* handle, Record* out, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    if (context->fd) {
        TPCANMsgFD msg{};
        TPCANTimestampFD timestamp{};
        *status = CAN_ReadFD(context->channel, &msg, &timestamp);
        if (*status) return read_status(*status);
        if (msg.MSGTYPE & PCAN_MESSAGE_STATUS) {
            *status = (uint32_t(msg.DATA[0]) << 24) | (uint32_t(msg.DATA[1]) << 16)
                    | (uint32_t(msg.DATA[2]) << 8) | uint32_t(msg.DATA[3]);
            return *status ? read_status(*status) : 3;
        }
        if (msg.MSGTYPE & PCAN_MESSAGE_ERRFRAME) {
            *out = {};
            out->ticks = timestamp;
            out->id = msg.ID;
            out->data[0] = msg.DATA[0];
            return 5;
        }
        decode(out, msg.ID, msg.MSGTYPE, msg.DLC, msg.DATA, 64, timestamp);
    } else {
        TPCANMsg msg{};
        TPCANTimestamp timestamp{};
        *status = CAN_Read(context->channel, &msg, &timestamp);
        if (*status) return read_status(*status);
        if (msg.MSGTYPE & PCAN_MESSAGE_STATUS) {
            *status = (uint32_t(msg.DATA[0]) << 24) | (uint32_t(msg.DATA[1]) << 16)
                    | (uint32_t(msg.DATA[2]) << 8) | uint32_t(msg.DATA[3]);
            return *status ? read_status(*status) : 3;
        }
        const uint64_t ticks = ((uint64_t(timestamp.millis_overflow) << 32)
                              + timestamp.millis) * 1000 + timestamp.micros;
        if (msg.MSGTYPE & PCAN_MESSAGE_ERRFRAME) {
            *out = {};
            out->ticks = ticks;
            out->id = msg.ID;
            out->data[0] = msg.DATA[0];
            return 5;
        }
        decode(out, msg.ID, msg.MSGTYPE, msg.LEN, msg.DATA, 8, ticks);
    }
    return 1;
}

CX_EXPORT int32_t cx_close(void* handle, uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    auto* context = static_cast<Context*>(handle);
    *status = CAN_Uninitialize(context->channel);
    if (*status == PCAN_ERROR_OK)
        for (auto& channel : active)
            if (channel == context->channel) channel = 0;
    delete context;
    return *status == PCAN_ERROR_OK ? 0 : -1;
}
