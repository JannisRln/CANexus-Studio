// Vector XL Driver Library adapter (ABI revision 2).
//
// Written against the documented vxlapi.h semantics; it has NOT been compiled
// or run against the real SDK or hardware in this repository's CI (no SDK is
// redistributable). See docs/development/DEV-010-vector-pcan.md for the
// hardware acceptance checklist.
//
// Threading: the host calls cx_read / cx_transmit / cx_close for one handle
// from one worker thread. The process-wide driver lease is guarded by `gate`.
// Reception is polled (xlReceive / xlCanReceive return XL_ERR_QUEUE_IS_EMPTY);
// no notification event is used, the host sleeps at most ~1 ms between polls.
#include "adapter.h"
#include <windows.h>
#include <vxlapi.h>
#include <cstring>
#include <mutex>
#include <new>

namespace {
// `v4` ports use XLcanRxEvent / xlCanTransmitEx (CAN FD capable); other ports
// use XLevent / xlCanTransmit. xlCanTransmitEx requires a V4 port, therefore
// Classic-only ports transmit through xlCanTransmit.
struct Context {
    XLportHandle port;
    XLaccess mask;
    bool v4;
    uint32_t caps;
    bool bus_off;
    // An overflow indication arrives on a valid event. The event is returned
    // first; the overflow is reported by the next cx_read call.
    bool overflow_pending;
    uint32_t overflow_status;
};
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
        if (*count == capacity) { *status = CX_ERR_CAPACITY; return -1; }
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

unsigned fd_length(unsigned dlc) {
    static const unsigned table[16] = {0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64};
    return table[dlc & 15];
}
}
CX_EXPORT uint32_t cx_version() { return 2; }
CX_EXPORT uint32_t cx_vendor() { return 1; }
CX_EXPORT int32_t cx_discover(Device* devices, uint32_t capacity, uint32_t* count,
                              uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    if (!acquire(status)) return -1;
    const auto result = discover(devices, capacity, count, status);
    release();
    return result;
}

CX_EXPORT int32_t cx_open(const Device* device, const Timing* timing, uint32_t mode,
                          void** handle, uint32_t* status) {
    std::lock_guard<std::mutex> lock(gate);
    *handle = nullptr;
    *status = 0;
    if (mode != CX_MODE_LISTEN_ONLY && mode != CX_MODE_TRANSMIT) {
        *status = CX_ERR_UNSUPPORTED;
        return -1;
    }
    const bool tx = mode == CX_MODE_TRANSMIT;
    const bool fd = timing->data_bitrate != 0;
    if (!timing->nominal_bitrate || (fd && timing->clock_hz != 80000000)) {
        *status = CX_ERR_BAD_TIMING;
        return -1;
    }
    if (!acquire(status)) return -1;
    Device devices[64]{};
    uint32_t count = 0;
    bool found = false;
    if (!discover(devices, 64, &count, status)) {
        for (uint32_t i = 0; i < count; ++i) {
            const auto& d = devices[i];
            if (d.channel == device->channel && d.device_id == device->device_id &&
                d.controller == device->controller && (!fd || d.capabilities))
                found = true;
        }
        if (!found) *status = CX_ERR_NOT_FOUND;
    }
    if (!found || device->channel >= 64) {
        if (!*status) *status = CX_ERR_NOT_FOUND;
        release();
        return -1;
    }
    // XL channel masks are 1 << channelIndex.
    XLaccess mask = XLaccess(1) << device->channel;
    // Request init access (permission mask). The driver grants it only when
    // no other application (for example CANoe) already owns the channel.
    XLaccess permission = mask;
    XLportHandle port = XL_INVALID_PORTHANDLE;
    *status = xlOpenPort(&port, const_cast<char*>("CANexus"), mask, &permission,
                         fd ? 262144 : 16384,
                         fd ? XL_INTERFACE_VERSION_V4 : XL_INTERFACE_VERSION,
                         XL_BUS_TYPE_CAN);
    if (*status != XL_SUCCESS) { release(); return -1; }
    const auto fail = [&]() {
        xlClosePort(port);
        release();
        return -1;
    };
    uint32_t caps = tx ? uint32_t(CX_CAP_TX) : 0u;
    if ((permission & mask) == mask) {
        // Init access: this application owns bitrate and output mode.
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
        // Silent mode is set explicitly for listening and normal mode
        // explicitly for transmission: the driver may keep a previous mode.
        *status = xlCanSetChannelOutput(port, mask,
                                        tx ? XL_OUTPUT_MODE_NORMAL : XL_OUTPUT_MODE_SILENT);
        if (*status != XL_SUCCESS) return fail();
        // Transmit receipts (TX echo events) for V3 and V4 ports alike
        // (tx = 1, txrq = 0), as the vendor examples and python-can do.
        if (tx) {
            *status = xlCanSetChannelMode(port, mask, 1, 0);
            if (*status != XL_SUCCESS) return fail();
        }
    } else if (tx) {
        // Transmission without init access would depend on another
        // application's bus configuration and ACK behaviour: refuse clearly.
        *status = CX_ERR_NO_INIT_ACCESS;
        return fail();
    } else {
        // Shared listen: join the channel as configured by its owner. The
        // requested timing is not applied; the host reports CX_CAP_NO_INIT.
        caps |= CX_CAP_NO_INIT;
    }
    *status = xlActivateChannel(port, mask, XL_BUS_TYPE_CAN, XL_ACTIVATE_NONE);
    if (*status != XL_SUCCESS) return fail();
    // Best effort: request the chip state so a channel that is already
    // bus-off at open is reported by the first CHIP_STATE event. A failure
    // here only delays that detection, so it is not fatal.
    xlCanRequestChipState(port, mask);
    auto* context = new (std::nothrow) Context{port, mask, fd, caps, false, false, 0};
    if (!context) { xlDeactivateChannel(port, mask); return fail(); }
    *handle = context;
    return 0;
}

CX_EXPORT uint32_t cx_caps(void* handle) { return static_cast<Context*>(handle)->caps; }

CX_EXPORT int32_t cx_read(void* handle, Record* out, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    if (context->overflow_pending) {
        context->overflow_pending = false;
        *status = context->overflow_status;
        return 2;
    }
    if (context->v4) {
        XLcanRxEvent event{};
        *status = xlCanReceive(context->port, &event);
        if (*status == XL_ERR_QUEUE_IS_EMPTY) return 0;
        if (*status != XL_SUCCESS) return -1;
        // XL_CAN_QUEUE_OVERFLOW is UNVERIFIED (not used by python-can): check
        // against the real header. The event itself is still valid and is
        // returned; the overflow follows on the next call.
        if (event.flagsChip & XL_CAN_QUEUE_OVERFLOW) {
            context->overflow_pending = true;
            context->overflow_status = event.flagsChip;
        }
        if (event.tag == XL_CAN_EV_TAG_CHIP_STATE) {
            *status = event.tagData.canChipState.busStatus;
            context->bus_off = (*status & XL_CHIPSTAT_BUSOFF) != 0;
            return 3;
        }
        if (event.tag == XL_CAN_EV_TAG_RX_ERROR || event.tag == XL_CAN_EV_TAG_TX_ERROR) {
            *status = event.tag;
            return 3;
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
        // A TX_OK carrying the TE flag is a failed transmission, not a frame
        // that reached the bus: report health instead of a Tx echo.
        if (event.tag == XL_CAN_EV_TAG_TX_OK && (msg.msgFlags & XL_CAN_RXMSG_FLAG_TE)) {
            *status = msg.msgFlags;
            return 3;
        }
        const bool edl = (msg.msgFlags & XL_CAN_RXMSG_FLAG_EDL) != 0;
        const auto flags = (edl ? 2 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_BRS) ? 4 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_ESI) ? 8 : 0)
                         | ((event.tag == XL_CAN_EV_TAG_TX_OK) ? 16 : 0)
                         | ((msg.msgFlags & XL_CAN_RXMSG_FLAG_RTR) ? 32 : 0);
        // Classic DLC codes 9..15 mean 8 data bytes.
        const uint8_t dlc = (!edl && msg.dlc > 8) ? 8 : static_cast<uint8_t>(msg.dlc & 15);
        decode(out, msg.canId, static_cast<uint8_t>(flags), dlc,
               msg.data, 64, event.timeStampSync);
    } else {
        XLevent event{};
        unsigned int count = 1;
        *status = xlReceive(context->port, &count, &event);
        if (*status == XL_ERR_QUEUE_IS_EMPTY) return 0;
        if (*status != XL_SUCCESS) return -1;
        if (!count) return 0;
        if (event.flags & XL_EVENT_FLAG_OVERRUN) {
            context->overflow_pending = true;
            context->overflow_status = event.flags;
        }
        if (event.tag == XL_CHIP_STATE) {
            *status = event.tagData.chipState.busStatus;
            context->bus_off = (*status & XL_CHIPSTAT_BUSOFF) != 0;
            return 3;
        }
        if (event.tag != XL_RECEIVE_MSG) { *status = event.tag; return 4; }
        const auto& msg = event.tagData.msg;
        if (msg.flags & XL_CAN_MSG_FLAG_ERROR_FRAME) {
            *status = msg.flags;
            return 3;
        }
        if (msg.flags & XL_CAN_MSG_FLAG_TX_REQUEST) {
            // Not a bus event yet; the completion event follows.
            *status = msg.flags;
            return 4;
        }
        const auto flags = ((msg.flags & XL_CAN_MSG_FLAG_TX_COMPLETED) ? 16 : 0)
                         | ((msg.flags & XL_CAN_MSG_FLAG_REMOTE_FRAME) ? 32 : 0);
        // Classic DLC codes 9..15 mean 8 data bytes; clamping keeps a legal
        // frame from faulting the whole capture.
        const uint8_t dlc = msg.dlc > 8 ? 8 : static_cast<uint8_t>(msg.dlc);
        decode(out, msg.id, static_cast<uint8_t>(flags), dlc,
               msg.data, 8, event.timeStamp);
    }
    return 1;
}

// Non-blocking: hands one frame to the driver transmit queue. The result is
// acceptance by the queue, not bus completion; the completion arrives through
// cx_read as an echo record (flag 16) when the driver delivers it.
CX_EXPORT int32_t cx_transmit(void* handle, const Record* frame, uint32_t* status) {
    auto* context = static_cast<Context*>(handle);
    *status = 0;
    if (!(context->caps & CX_CAP_TX)) { *status = CX_ERR_TX_DISABLED; return -1; }
    if (context->bus_off) { *status = CX_ERR_BUS_OFF; return -1; }
    const bool ext = frame->flags & 1, fdf = frame->flags & 2, brs = frame->flags & 4,
               rtr = frame->flags & 32;
    const bool bad = (frame->flags & ~(1u | 2u | 4u | 32u)) || frame->reserved[0] ||
                     frame->reserved[1] || frame->id > (ext ? 0x1fffffffu : 0x7ffu) ||
                     (fdf && !context->v4) || (brs && !fdf) || (rtr && fdf) ||
                     frame->dlc > (fdf ? 15 : 8);
    if (bad) { *status = CX_ERR_BAD_FRAME; return -1; }
    const unsigned length = rtr ? 0 : (fdf ? fd_length(frame->dlc) : frame->dlc);
    const uint32_t id = frame->id | (ext ? XL_CAN_EXT_MSG_ID : 0);
    XLstatus result;
    unsigned int sent = 0;
    if (context->v4) {
        XLcanTxEvent event{};
        event.tag = XL_CAN_EV_TAG_TX_MSG;
        event.transId = 0xFFFF;
        event.tagData.canMsg.canId = id;
        event.tagData.canMsg.msgFlags = (fdf ? XL_CAN_TXMSG_FLAG_EDL : 0)
                                      | (brs ? XL_CAN_TXMSG_FLAG_BRS : 0)
                                      | (rtr ? XL_CAN_TXMSG_FLAG_RTR : 0);
        event.tagData.canMsg.dlc = frame->dlc;
        std::memcpy(event.tagData.canMsg.data, frame->data, length);
        result = xlCanTransmitEx(context->port, context->mask, 1, &sent, &event);
    } else {
        XLevent event{};
        event.tag = XL_TRANSMIT_MSG;
        event.tagData.msg.id = id;
        event.tagData.msg.flags = rtr ? XL_CAN_MSG_FLAG_REMOTE_FRAME : 0;
        event.tagData.msg.dlc = frame->dlc;
        std::memcpy(event.tagData.msg.data, frame->data, length);
        sent = 1;
        result = xlCanTransmit(context->port, context->mask, &sent, &event);
    }
    if (result == XL_ERR_QUEUE_IS_FULL) return 1;
    if (result == XL_ERR_HW_NOT_PRESENT) { *status = CX_ERR_DISCONNECTED; return -1; }
    if (result != XL_SUCCESS) { *status = result; return -1; }
    return sent == 1 ? 0 : 1;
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
