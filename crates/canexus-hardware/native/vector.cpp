#include "adapter.h"
#include <windows.h>
#include <vxlapi.h>
#include <cstring>
#include <mutex>
#include <new>

namespace {
struct Context { XLportHandle port; XLaccess mask; bool fd; };
std::mutex gate;
unsigned users = 0;

// The XL driver is process-wide. Discovery and open/close share a lease.
bool acquire(uint32_t* status) {
    if (!users) {
        *status = xlOpenDriver();
        if (*status != XL_SUCCESS) return false;
    }
    ++users;
    return true;
}
void release() {
    if (--users == 0) xlCloseDriver();
}

int32_t discover(Device* devices, uint32_t capacity, uint32_t* count, uint32_t* status) {
    XLdriverConfig config{};
    *count = 0;
    *status = xlGetDriverConfig(&config);
    if (*status != XL_SUCCESS) return -1;
    for (unsigned i = 0; i < config.channelCount && i < XL_CONFIG_MAX_CHANNELS; ++i) {
        const auto& channel = config.channel[i];
        if (!(channel.channelBusCapabilities & XL_BUS_ACTIVE_CAP_CAN)) continue;
        if (channel.hwType == XL_HWTYPE_VIRTUAL) continue;
        if (*count == capacity) return -1;
        devices[(*count)++] = {channel.channelIndex, channel.serialNumber,
                               channel.hwChannel,
                               (channel.channelCapabilities & XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT)
                                   ? 1u : 0u};
    }
    return 0;
}
void decode(Record* out, uint32_t id, uint8_t flags, uint8_t dlc,
            const uint8_t* data, unsigned size, uint64_t ticks) {
    *out = {};
    out->ticks = ticks;
    out->id = id & 0x1fffffffu;
    out->flags = flags | ((id & XL_CAN_EXT_MSG_ID) ? 1 : 0);
    out->dlc = dlc;
    std::memcpy(out->data, data, size);
}
}
CX_EXPORT uint32_t cx_version() { return 1; }
CX_EXPORT uint32_t cx_vendor() { return 1; }
CX_EXPORT int32_t cx_discover(Device* devices, uint32_t capacity, uint32_t* count,
                              uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    if (!acquire(status)) return -1;
    const auto result = discover(devices, capacity, count, status);
    release();
    return result;
}

CX_EXPORT int32_t cx_open(const Device* device, const Timing* timing, void** handle,
                          uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    *handle = nullptr;
    if (!acquire(status)) return -1;
    Device devices[64]{};
    uint32_t count = 0;
    bool found = false;
    if (!discover(devices, 64, &count, status)) {
        for (uint32_t i = 0; i < count; ++i) {
            const auto& d = devices[i];
            if (d.channel == device->channel && d.device_id == device->device_id &&
                d.controller == device->controller && (!timing->data_bitrate || d.capabilities))
                found = true;
        }
    }
    if (!found || device->channel >= 64) { release(); return -1; }
    const bool fd = timing->data_bitrate != 0;
    if (fd && timing->clock_hz != 80000000) { release(); return -1; }
    XLaccess mask = XLaccess(1) << device->channel;
    XLaccess permission = mask;
    XLportHandle port = XL_INVALID_PORTHANDLE;
    *status = xlOpenPort(&port, const_cast<char*>("CANexus"), mask, &permission,
                         fd ? 16384 : 4096,
                         fd ? XL_INTERFACE_VERSION_V4 : XL_INTERFACE_VERSION,
                         XL_BUS_TYPE_CAN);
    if (*status != XL_SUCCESS) { release(); return -1; }
    const auto fail = [&]() {
        xlClosePort(port);
        release();
        return -1;
    };
    if ((permission & mask) != mask) return fail();
    if (fd) {
        XLcanFdConf config{};
        config.arbitrationBitRate = timing->nominal_bitrate;
        config.sjwAbr = timing->nominal_sjw;
        config.tseg1Abr = timing->nominal_tseg1;
        config.tseg2Abr = timing->nominal_tseg2;
        config.dataBitRate = timing->data_bitrate;
        config.sjwDbr = timing->data_sjw;
        config.tseg1Dbr = timing->data_tseg1;
        config.tseg2Dbr = timing->data_tseg2;
        *status = xlCanFdSetConfiguration(port, mask, &config);
    } else {
        *status = xlCanSetChannelBitrate(port, mask, timing->nominal_bitrate);
    }
    if (*status != XL_SUCCESS) return fail();
    *status = xlCanSetChannelOutput(port, mask, XL_OUTPUT_MODE_SILENT);
    if (*status != XL_SUCCESS) return fail();
    *status = xlActivateChannel(port, mask, XL_BUS_TYPE_CAN, XL_ACTIVATE_NONE);
    if (*status != XL_SUCCESS) return fail();
    auto* context = new (std::nothrow) Context{port, mask, fd};
    if (!context) { xlDeactivateChannel(port, mask); return fail(); }
    *handle = context;
    return 0;
}

CX_EXPORT int32_t cx_read(void* handle, Record* out, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    if (context->fd) {
        XLcanRxEvent event{};
        *status = xlCanReceive(context->port, &event);
        if (*status == XL_ERR_QUEUE_IS_EMPTY) return 0;
        if (*status != XL_SUCCESS) return -1;
        if (event.flagsChip & XL_CAN_QUEUE_OVERFLOW) {
            *status = event.flagsChip;
            return 2;
        }
        if (event.tag == XL_CAN_EV_TAG_CHIP_STATE) {
            *status = event.tagData.canChipState.busStatus;
            return (*status & XL_CHIPSTAT_BUSOFF) ? -1 : 3;
        }
        if (event.tag != XL_CAN_EV_TAG_RX_OK && event.tag != XL_CAN_EV_TAG_TX_OK) {
            *status = event.tag;
            return 4;
        }
        const auto& msg = event.tag == XL_CAN_EV_TAG_RX_OK
                        ? event.tagData.canRxOkMsg : event.tagData.canTxOkMsg;
        if (msg.msgFlags & XL_CAN_RXMSG_FLAG_EF) {
            *status = msg.msgFlags;
            return 3;
        }
        const auto flags = ((msg.msgFlags & XL_CAN_RXMSG_FLAG_EDL) ? 2 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_BRS) ? 4 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_ESI) ? 8 : 0)
                         | ((event.tag == XL_CAN_EV_TAG_TX_OK) ? 16 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_RTR) ? 32 : 0);
        decode(out, msg.canId, static_cast<uint8_t>(flags), msg.dlc,
               msg.data, 64, event.timeStampSync);
    } else {
        XLevent event{};
        unsigned int count = 1;
        *status = xlReceive(context->port, &count, &event);
        if (*status == XL_ERR_QUEUE_IS_EMPTY) return 0;
        if (*status != XL_SUCCESS) return -1;
        if (!count) return 0;
        if (event.flags & XL_EVENT_FLAG_OVERRUN) {
            *status = event.flags;
            return 2;
        }
        if (event.tag == XL_CHIP_STATE) {
            *status = event.tagData.chipState.busStatus;
            return (*status & XL_CHIPSTAT_BUSOFF) ? -1 : 3;
        }
        if (event.tag != XL_RECEIVE_MSG) { *status = event.tag; return 4; }
        const auto& msg = event.tagData.msg;
        if (msg.flags & XL_CAN_MSG_FLAG_ERROR_FRAME) {
            *status = msg.flags;
            return 3;
        }
        if (msg.dlc > 8) { *status = msg.dlc; return -1; }
        const auto flags = ((msg.flags & XL_CAN_MSG_FLAG_TX_COMPLETED) ? 16 : 0)
                         | ((msg.flags & XL_CAN_MSG_FLAG_REMOTE_FRAME) ? 32 : 0);
        decode(out, msg.id, static_cast<uint8_t>(flags), static_cast<uint8_t>(msg.dlc),
               msg.data, 8, event.timeStamp);
    }
    return 1;
}

CX_EXPORT int32_t cx_close(void* handle, uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    auto* context = static_cast<Context*>(handle);
    *status = xlDeactivateChannel(context->port, context->mask);
    const auto close_status = xlClosePort(context->port);
    if (*status == XL_SUCCESS) *status = close_status;
    delete context;
    release();
    return *status == XL_SUCCESS ? 0 : -1;
}
