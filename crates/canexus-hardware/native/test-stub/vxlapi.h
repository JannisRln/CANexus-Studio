// TEST-ONLY STUB written by CANexus for the compile-only CI check of vector.cpp.
// It is NOT the Vector header and carries no vendor content; names and
// signatures are approximations. The real-header build is the first check.
#pragma once
#include <stdint.h>
typedef uint64_t XLaccess; typedef long XLportHandle; typedef short XLstatus; typedef uint64_t XLuint64;
#define XL_SUCCESS 0
#define XL_ERR_QUEUE_IS_EMPTY 10
#define XL_ERR_QUEUE_IS_FULL 11
#define XL_ERR_HW_NOT_PRESENT 129
#define XL_INVALID_PORTHANDLE (-1)
#define XL_CONFIG_MAX_CHANNELS 64
#define XL_BUS_ACTIVE_CAP_CAN 1
#define XL_HWTYPE_VIRTUAL 1
#define XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT 1
#define XL_CAN_EXT_MSG_ID 0x80000000u
#define XL_INTERFACE_VERSION 3
#define XL_INTERFACE_VERSION_V4 4
#define XL_BUS_TYPE_CAN 1
#define XL_OUTPUT_MODE_SILENT 0
#define XL_OUTPUT_MODE_NORMAL 1
#define XL_ACTIVATE_NONE 0
#define XL_CAN_QUEUE_OVERFLOW 0x100
#define XL_CAN_EV_TAG_CHIP_STATE 1
#define XL_CAN_EV_TAG_RX_OK 2
#define XL_CAN_EV_TAG_TX_OK 3
#define XL_CAN_EV_TAG_RX_ERROR 4
#define XL_CAN_EV_TAG_TX_ERROR 5
#define XL_CAN_EV_TAG_TX_MSG 6
#define XL_CHIPSTAT_BUSOFF 1
#define XL_CAN_RXMSG_FLAG_EF 1
#define XL_CAN_RXMSG_FLAG_EDL 2
#define XL_CAN_RXMSG_FLAG_BRS 4
#define XL_CAN_RXMSG_FLAG_ESI 8
#define XL_CAN_RXMSG_FLAG_RTR 16
#define XL_CAN_RXMSG_FLAG_TE 32
#define XL_CAN_TXMSG_FLAG_EDL 2
#define XL_CAN_TXMSG_FLAG_BRS 4
#define XL_CAN_TXMSG_FLAG_RTR 16
#define XL_EVENT_FLAG_OVERRUN 1
#define XL_CHIP_STATE 1
#define XL_RECEIVE_MSG 2
#define XL_TRANSMIT_MSG 10
#define XL_CAN_MSG_FLAG_ERROR_FRAME 1
#define XL_CAN_MSG_FLAG_TX_REQUEST 2
#define XL_CAN_MSG_FLAG_TX_COMPLETED 4
#define XL_CAN_MSG_FLAG_REMOTE_FRAME 8
struct XLchan { unsigned channelIndex, serialNumber, hwChannel, channelBusCapabilities, hwType, channelCapabilities; };
struct XLdriverConfig { unsigned channelCount; XLchan channel[64]; };
struct XLcanFdConf { unsigned arbitrationBitRate, sjwAbr, tseg1Abr, tseg2Abr, dataBitRate, sjwDbr, tseg1Dbr, tseg2Dbr; };
struct XLcanMsg { uint32_t canId, msgFlags; uint8_t dlc; uint8_t data[64]; };
struct XLcanRxEvent { unsigned short tag; unsigned flagsChip; XLuint64 timeStampSync; union { struct { unsigned busStatus; } canChipState; XLcanMsg canRxOkMsg, canTxOkMsg; } tagData; };
struct XLcanTxEvent { unsigned short tag, transId; union { XLcanMsg canMsg; } tagData; };
struct XLevent { unsigned char tag; unsigned flags; XLuint64 timeStamp; union { struct { unsigned busStatus; } chipState; struct { unsigned id, flags; unsigned short dlc; uint8_t data[8]; } msg; } tagData; };
XLstatus xlOpenDriver(); XLstatus xlCloseDriver(); XLstatus xlGetDriverConfig(XLdriverConfig*);
XLstatus xlOpenPort(XLportHandle*, char*, XLaccess, XLaccess*, unsigned, unsigned, unsigned);
XLstatus xlClosePort(XLportHandle); XLstatus xlCanFdSetConfiguration(XLportHandle, XLaccess, XLcanFdConf*);
XLstatus xlCanSetChannelBitrate(XLportHandle, XLaccess, unsigned long);
XLstatus xlCanSetChannelOutput(XLportHandle, XLaccess, unsigned char);
XLstatus xlCanSetChannelMode(XLportHandle, XLaccess, int, int);
XLstatus xlActivateChannel(XLportHandle, XLaccess, unsigned, unsigned); XLstatus xlDeactivateChannel(XLportHandle, XLaccess);
XLstatus xlCanReceive(XLportHandle, XLcanRxEvent*); XLstatus xlReceive(XLportHandle, unsigned*, XLevent*);
XLstatus xlCanTransmitEx(XLportHandle, XLaccess, unsigned, unsigned*, XLcanTxEvent*);
XLstatus xlCanTransmit(XLportHandle, XLaccess, unsigned*, void*);
XLstatus xlCanRequestChipState(XLportHandle, XLaccess);
