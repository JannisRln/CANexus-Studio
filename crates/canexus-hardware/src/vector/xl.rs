//! Rust definitions of the Vector XL Driver Library ABI used by the direct
//! backend. Nothing here comes from Vector's proprietary headers: layouts and
//! constants are mirrored from python-can's `ctypes` bindings
//! (`can/interfaces/vector/{xlclass,xldefine,xldriver}.py`, python-can 4.6.1),
//! which are known to work against `vxlapi64.dll`.
//!
//! Target ABI: 64-bit Windows (LLP64: `c_ulong` and `c_long` are 32 bit,
//! `XLuint64`/`XLaccess` are 64 bit). The layout tests below compute the
//! expected sizes and offsets by hand from the ctypes rules and run on every
//! platform because Rust's `repr(C)` of these integer-only structs does not
//! depend on the host OS.
//!
//! Naming follows the vendor/python-can names (camel case fields) so the
//! definitions stay greppable against the reference; `non_snake_case` is
//! allowed for that reason only.
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals)]

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::mem;

pub type XLstatus = i16;
pub type XLaccess = u64;
pub type XLportHandle = i32;

pub const XL_SUCCESS: XLstatus = 0;
pub const XL_ERR_QUEUE_IS_EMPTY: XLstatus = 10;
pub const XL_ERR_QUEUE_IS_FULL: XLstatus = 11;
pub const XL_ERR_HW_NOT_PRESENT: XLstatus = 129;

pub const XL_INVALID_PORTHANDLE: XLportHandle = -1;
pub const XL_CONFIG_MAX_CHANNELS: usize = 64;
pub const MAX_MSG_LEN: usize = 8;
pub const XL_CAN_MAX_DATA_LEN: usize = 64;

pub const XL_INTERFACE_VERSION_V3: c_uint = 3;
pub const XL_INTERFACE_VERSION_V4: c_uint = 4;
pub const XL_BUS_TYPE_CAN: c_uint = 1;
pub const XL_ACTIVATE_NONE: c_uint = 0;
pub const XL_OUTPUT_MODE_SILENT: u8 = 0;
pub const XL_OUTPUT_MODE_NORMAL: u8 = 1;

/// `XL_BUS_ACTIVE_CAP_CAN` (`XL_BUS_COMPATIBLE_CAN << 16`), tested against
/// `channelBusCapabilities` as python-can does.
pub const XL_BUS_ACTIVE_CAP_CAN: u32 = 1 << 16;
pub const XL_HWTYPE_VIRTUAL: u8 = 1;
pub const XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT: u32 = 0x8000_0000;

pub const XL_CAN_EXT_MSG_ID: u32 = 0x8000_0000;
pub const XL_CHIPSTAT_BUSOFF: u32 = 1;
pub const XL_CHIPSTAT_ERROR_PASSIVE: u32 = 2;
pub const XL_CHIPSTAT_ERROR_WARNING: u32 = 4;
pub const XL_CHIPSTAT_ERROR_ACTIVE: u32 = 8;

// V3 (classic) events.
pub const XL_RECEIVE_MSG: u8 = 1;
pub const XL_CHIP_STATE: u8 = 4;
pub const XL_TRANSMIT_MSG: u8 = 10;
pub const XL_EVENT_FLAG_OVERRUN: u8 = 1;
pub const XL_CAN_MSG_FLAG_ERROR_FRAME: u16 = 1;
pub const XL_CAN_MSG_FLAG_REMOTE_FRAME: u16 = 16;
pub const XL_CAN_MSG_FLAG_TX_COMPLETED: u16 = 64;
pub const XL_CAN_MSG_FLAG_TX_REQUEST: u16 = 128;

// V4 (CAN FD) events.
pub const XL_CAN_EV_TAG_RX_OK: u16 = 1024;
pub const XL_CAN_EV_TAG_RX_ERROR: u16 = 1025;
pub const XL_CAN_EV_TAG_TX_ERROR: u16 = 1026;
pub const XL_CAN_EV_TAG_TX_OK: u16 = 1028;
pub const XL_CAN_EV_TAG_CHIP_STATE: u16 = 1033;
pub const XL_CAN_EV_TAG_TX_MSG: u16 = 1088;
pub const XL_CAN_RXMSG_FLAG_EDL: u32 = 1;
pub const XL_CAN_RXMSG_FLAG_BRS: u32 = 2;
pub const XL_CAN_RXMSG_FLAG_ESI: u32 = 4;
pub const XL_CAN_RXMSG_FLAG_RTR: u32 = 16;
pub const XL_CAN_RXMSG_FLAG_EF: u32 = 512;
pub const XL_CAN_RXMSG_FLAG_TE: u32 = 16384;
pub const XL_CAN_TXMSG_FLAG_EDL: u32 = 1;
pub const XL_CAN_TXMSG_FLAG_BRS: u32 = 2;
pub const XL_CAN_TXMSG_FLAG_RTR: u32 = 16;
/// `XL_CAN_QUEUE_OVERFLOW` in `flagsChip`. NOT part of python-can's
/// bindings: the value is taken from the vendor header from memory and is
/// UNVERIFIED until a real-driver run; a wrong value only affects overflow
/// reporting, never frame decoding.
pub const XL_CAN_QUEUE_OVERFLOW: u16 = 0x100;

// ---- V3 event (`XLevent`, 48 bytes) -------------------------------------

/// `s_xl_can_msg` (XL_RECEIVE_MSG / XL_TRANSMIT_MSG). `id` is `c_ulong`
/// (32 bit on Windows).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_msg {
    pub id: u32,
    pub flags: u16,
    pub dlc: u16,
    pub res1: u64,
    pub data: [u8; MAX_MSG_LEN],
    pub res2: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_chip_state {
    pub busStatus: u8,
    pub txErrorCounter: u8,
    pub rxErrorCounter: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_sync_pulse {
    pub pulseCode: u8,
    pub time: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union s_xl_tag_data {
    pub msg: s_xl_can_msg,
    pub chipState: s_xl_chip_state,
    pub syncPulse: s_xl_sync_pulse,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct XLevent {
    pub tag: u8,
    pub chanIndex: u8,
    pub transId: u16,
    pub portHandle: u16,
    pub flags: u8,
    pub reserved: u8,
    pub timeStamp: u64,
    pub tagData: s_xl_tag_data,
}

// ---- V4 receive event (`XLcanRxEvent`, 128 bytes) -------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_ev_rx_msg {
    pub canId: u32,
    pub msgFlags: u32,
    pub crc: u32,
    pub reserved1: [u8; 12],
    pub totalBitCnt: u16,
    pub dlc: u8,
    pub reserved: [u8; 5],
    pub data: [u8; XL_CAN_MAX_DATA_LEN],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_ev_tx_request {
    pub canId: u32,
    pub msgFlags: u32,
    pub dlc: u8,
    pub txAttemptConf: u8,
    pub reserved: u16,
    pub data: [u8; XL_CAN_MAX_DATA_LEN],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_ev_error {
    pub errorCode: u8,
    pub reserved: [u8; 95],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_ev_chip_state {
    pub busStatus: u8,
    pub txErrorCounter: u8,
    pub rxErrorCounter: u8,
    pub reserved: u8,
    pub reserved0: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_ev_sync_pulse {
    pub triggerSource: u32,
    pub reserved: u32,
    pub time: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union s_rxTagData {
    pub canRxOkMsg: s_xl_can_ev_rx_msg,
    pub canTxOkMsg: s_xl_can_ev_rx_msg,
    pub canTxRequest: s_xl_can_ev_tx_request,
    pub canError: s_xl_can_ev_error,
    pub canChipState: s_xl_can_ev_chip_state,
    pub canSyncPulse: s_xl_can_ev_sync_pulse,
}

/// python-can names the last timestamp `timeStamp`; the vendor header calls
/// it `timeStampSync` (offset 24 in both).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XLcanRxEvent {
    pub size: i32,
    pub tag: u16,
    pub chanIndex: u8,
    pub reserved: u8,
    pub userHandle: i32,
    pub flagsChip: u16,
    pub reserved0: u16,
    pub reserved1: u64,
    pub timeStampSync: u64,
    pub tagData: s_rxTagData,
}

// ---- V4 transmit event (`XLcanTxEvent`, 88 bytes) -------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_can_tx_msg {
    pub canId: u32,
    pub msgFlags: u32,
    pub dlc: u8,
    pub reserved: [u8; 7],
    pub data: [u8; XL_CAN_MAX_DATA_LEN],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union s_txTagData {
    pub canMsg: s_xl_can_tx_msg,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct XLcanTxEvent {
    pub tag: u16,
    pub transId: u16,
    pub chanIndex: u8,
    pub reserved: [u8; 3],
    pub tagData: s_txTagData,
}

// ---- CAN FD configuration (`XLcanFdConf`, 40 bytes) -----------------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct XLcanFdConf {
    pub arbitrationBitRate: u32,
    pub sjwAbr: u32,
    pub tseg1Abr: u32,
    pub tseg2Abr: u32,
    pub dataBitRate: u32,
    pub sjwDbr: u32,
    pub tseg1Dbr: u32,
    pub tseg2Dbr: u32,
    pub reserved: u8,
    pub options: u8,
    pub reserved1: [u8; 2],
    pub reserved2: u8,
}

// ---- driver configuration -------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_bus_params_data_can {
    pub bitRate: u32,
    pub sjw: u8,
    pub tseg1: u8,
    pub tseg2: u8,
    pub sam: u8,
    pub outputMode: u8,
    pub reserved: [u8; 7],
    pub canOpMode: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct s_xl_bus_params_data_canfd {
    pub arbitrationBitRate: u32,
    pub sjwAbr: u8,
    pub tseg1Abr: u8,
    pub tseg2Abr: u8,
    pub samAbr: u8,
    pub outputMode: u8,
    pub sjwDbr: u8,
    pub tseg1Dbr: u8,
    pub tseg2Dbr: u8,
    pub dataBitRate: u32,
    pub canOpMode: u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union s_xl_bus_params_data {
    pub can: s_xl_bus_params_data_can,
    pub canFD: s_xl_bus_params_data_canfd,
    pub most: [u8; 12],
    pub flexray: [u8; 12],
    pub ethernet: [u8; 12],
    pub a429: [u8; 28],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct XLbusParams {
    pub busType: u32,
    pub data: s_xl_bus_params_data,
}

/// `_pack_ = 1` in python-can. Fields of a packed struct must be copied by
/// value (never referenced); the discovery code only reads scalars.
#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct XLchannelConfig {
    pub name: [u8; 32],
    pub hwType: u8,
    pub hwIndex: u8,
    pub hwChannel: u8,
    pub transceiverType: u16,
    pub transceiverState: u16,
    pub configError: u16,
    pub channelIndex: u8,
    pub channelMask: u64,
    pub channelCapabilities: u32,
    pub channelBusCapabilities: u32,
    pub isOnBus: u8,
    pub connectedBusType: u32,
    pub busParams: XLbusParams,
    pub doNotUse: u32,
    pub driverVersion: u32,
    pub interfaceVersion: u32,
    pub raw_data: [u32; 10],
    pub serialNumber: u32,
    pub articleNumber: u32,
    pub transceiverName: [u8; 32],
    pub specialCabFlags: u32,
    pub dominantTimeout: u32,
    pub dominantRecessiveDelay: u8,
    pub recessiveDominantDelay: u8,
    pub connectionInfo: u8,
    pub currentlyAvailableTimestamps: u8,
    pub minimalSupplyVoltage: u16,
    pub maximalSupplyVoltage: u16,
    pub maximalBaudrate: u32,
    pub fpgaCoreCapabilities: u8,
    pub specialDeviceStatus: u8,
    pub channelBusActiveCapabilities: u16,
    pub breakOffset: u16,
    pub delimiterOffset: u16,
    pub reserved: [u32; 3],
}

/// python-can does not pack `XLdriverConfig`; its members (all `u32`, plus
/// the byte-aligned packed channel array) give the same offsets either way.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct XLdriverConfig {
    pub dllVersion: u32,
    pub channelCount: u32,
    pub reserved: [u32; 10],
    pub channel: [XLchannelConfig; XL_CONFIG_MAX_CHANNELS],
}

macro_rules! zeroed {
    ($($ty:ty),*) => {$(
        impl $ty {
            /// All-zero value.
            pub fn zeroed() -> Self {
                // SAFETY: the type consists only of integers, integer arrays
                // and unions of such types, for which all-zero is valid.
                unsafe { mem::zeroed() }
            }
        }
    )*};
}
zeroed!(XLevent, XLcanRxEvent, XLcanTxEvent, XLdriverConfig);

// ---- function table -------------------------------------------------------

/// Function pointers of the XL API. `extern "system"` is stdcall on 32-bit
/// Windows and the only convention on x64.
pub type OpenDriver = unsafe extern "system" fn() -> XLstatus;
pub type CloseDriver = unsafe extern "system" fn() -> XLstatus;
pub type GetDriverConfig = unsafe extern "system" fn(*mut XLdriverConfig) -> XLstatus;
pub type OpenPort = unsafe extern "system" fn(
    *mut XLportHandle,
    *const c_char,
    XLaccess,
    *mut XLaccess,
    c_uint,
    c_uint,
    c_uint,
) -> XLstatus;
pub type ClosePort = unsafe extern "system" fn(XLportHandle) -> XLstatus;
pub type CanFdSetConfiguration =
    unsafe extern "system" fn(XLportHandle, XLaccess, *mut XLcanFdConf) -> XLstatus;
pub type CanSetChannelBitrate = unsafe extern "system" fn(XLportHandle, XLaccess, u32) -> XLstatus;
pub type CanSetChannelOutput = unsafe extern "system" fn(XLportHandle, XLaccess, u8) -> XLstatus;
pub type CanSetChannelMode =
    unsafe extern "system" fn(XLportHandle, XLaccess, c_int, c_int) -> XLstatus;
pub type ActivateChannel =
    unsafe extern "system" fn(XLportHandle, XLaccess, c_uint, c_uint) -> XLstatus;
pub type DeactivateChannel = unsafe extern "system" fn(XLportHandle, XLaccess) -> XLstatus;
pub type CanReceive = unsafe extern "system" fn(XLportHandle, *mut XLcanRxEvent) -> XLstatus;
pub type Receive = unsafe extern "system" fn(XLportHandle, *mut c_uint, *mut XLevent) -> XLstatus;
pub type CanTransmitEx = unsafe extern "system" fn(
    XLportHandle,
    XLaccess,
    c_uint,
    *mut c_uint,
    *mut XLcanTxEvent,
) -> XLstatus;
pub type CanTransmit =
    unsafe extern "system" fn(XLportHandle, XLaccess, *mut c_uint, *mut c_void) -> XLstatus;
pub type CanRequestChipState = unsafe extern "system" fn(XLportHandle, XLaccess) -> XLstatus;

/// The XL functions the backend needs.
#[derive(Clone, Copy)]
pub struct XlTable {
    pub open_driver: OpenDriver,
    pub close_driver: CloseDriver,
    pub get_driver_config: GetDriverConfig,
    pub open_port: OpenPort,
    pub close_port: ClosePort,
    pub can_fd_set_configuration: CanFdSetConfiguration,
    pub can_set_channel_bitrate: CanSetChannelBitrate,
    pub can_set_channel_output: CanSetChannelOutput,
    pub can_set_channel_mode: CanSetChannelMode,
    pub activate_channel: ActivateChannel,
    pub deactivate_channel: DeactivateChannel,
    pub can_receive: CanReceive,
    pub receive: Receive,
    pub can_transmit_ex: CanTransmitEx,
    pub can_transmit: CanTransmit,
    pub can_request_chip_state: CanRequestChipState,
}

#[cfg(test)]
mod layout {
    //! Expected values derived from python-can's ctypes definitions on
    //! 64-bit Windows (LLP64). Derivations (natural alignment unless noted):
    //!
    //! * `XLevent`: tag@0 chanIndex@1 transId@2 portHandle@4 flags@6
    //!   reserved@7 timeStamp@8 (u64) tagData@16. Union members: msg =
    //!   id@0 flags@4 dlc@6 res1@8 data@16 res2@24 = 32 bytes, align 8;
    //!   chipState 3; syncPulse 16. Union 32, total 48 (= `XLEVENT_SIZE`).
    //! * `s_xl_can_ev_rx_msg`: canId@0 msgFlags@4 crc@8 reserved1@12
    //!   totalBitCnt@24 dlc@26 reserved@27 data@32 = 96, align 4.
    //!   `s_rxTagData` = max(96, tx_request 76, error 96, chip 8, sync 16)
    //!   = 96, align 8.
    //! * `XLcanRxEvent`: size@0 tag@4 chanIndex@6 reserved@7 userHandle@8
    //!   flagsChip@12 reserved0@14 reserved1@16 timeStamp@24 tagData@32 =
    //!   128.
    //! * `s_xl_can_tx_msg`: canId@0 msgFlags@4 dlc@8 reserved@9 data@16 = 80
    //!   (align 4). `XLcanTxEvent`: tag@0 transId@2 chanIndex@4 reserved@5
    //!   tagData@8 = 88.
    //! * `XLcanFdConf`: 8 x u32 = 32, reserved@32 options@33 reserved1@34
    //!   reserved2@36 -> 37 rounded to align 4 = 40.
    //! * `XLbusParams`: busType@0, union@4. `can` = 20 (canOpMode@16),
    //!   `canFD` = 20, `a429` = 28 -> union 28, align 4; struct = 32.
    //! * `XLchannelConfig` (`_pack_ = 1`, no padding): name@0 hwType@32
    //!   hwIndex@33 hwChannel@34 transceiverType@35 transceiverState@37
    //!   configError@39 channelIndex@41 channelMask@42 channelCapabilities
    //!   @50 channelBusCapabilities@54 isOnBus@58 connectedBusType@59
    //!   busParams@63 (32 bytes) doNotUse@95 driverVersion@99
    //!   interfaceVersion@103 raw_data@107 serialNumber@147 articleNumber
    //!   @151 transceiverName@155 specialCabFlags@187 dominantTimeout@191
    //!   dominantRecessiveDelay@195 recessiveDominantDelay@196
    //!   connectionInfo@197 currentlyAvailableTimestamps@198
    //!   minimalSupplyVoltage@199 maximalSupplyVoltage@201 maximalBaudrate
    //!   @203 fpgaCoreCapabilities@207 specialDeviceStatus@208
    //!   channelBusActiveCapabilities@209 breakOffset@211 delimiterOffset
    //!   @213 reserved@215 -> 227 bytes.
    //! * `XLdriverConfig`: dllVersion@0 channelCount@4 reserved@8 channel@48
    //!   (align 1), 48 + 64 * 227 = 14576.
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn classic_event() {
        assert_eq!(size_of::<s_xl_can_msg>(), 32);
        assert_eq!(size_of::<s_xl_tag_data>(), 32);
        assert_eq!(size_of::<XLevent>(), 48);
        assert_eq!(align_of::<XLevent>(), 8);
        assert_eq!(offset_of!(XLevent, tag), 0);
        assert_eq!(offset_of!(XLevent, chanIndex), 1);
        assert_eq!(offset_of!(XLevent, transId), 2);
        assert_eq!(offset_of!(XLevent, portHandle), 4);
        assert_eq!(offset_of!(XLevent, flags), 6);
        assert_eq!(offset_of!(XLevent, reserved), 7);
        assert_eq!(offset_of!(XLevent, timeStamp), 8);
        assert_eq!(offset_of!(XLevent, tagData), 16);
        assert_eq!(offset_of!(s_xl_can_msg, id), 0);
        assert_eq!(offset_of!(s_xl_can_msg, flags), 4);
        assert_eq!(offset_of!(s_xl_can_msg, dlc), 6);
        assert_eq!(offset_of!(s_xl_can_msg, res1), 8);
        assert_eq!(offset_of!(s_xl_can_msg, data), 16);
        assert_eq!(offset_of!(s_xl_can_msg, res2), 24);
        assert_eq!(size_of::<s_xl_chip_state>(), 3);
        assert_eq!(size_of::<s_xl_sync_pulse>(), 16);
    }

    #[test]
    fn can_fd_receive_event() {
        assert_eq!(size_of::<s_xl_can_ev_rx_msg>(), 96);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, canId), 0);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, msgFlags), 4);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, crc), 8);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, reserved1), 12);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, totalBitCnt), 24);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, dlc), 26);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, reserved), 27);
        assert_eq!(offset_of!(s_xl_can_ev_rx_msg, data), 32);
        assert_eq!(size_of::<s_xl_can_ev_tx_request>(), 76);
        assert_eq!(size_of::<s_xl_can_ev_error>(), 96);
        assert_eq!(size_of::<s_xl_can_ev_chip_state>(), 8);
        assert_eq!(size_of::<s_xl_can_ev_sync_pulse>(), 16);
        assert_eq!(size_of::<s_rxTagData>(), 96);
        assert_eq!(size_of::<XLcanRxEvent>(), 128);
        assert_eq!(align_of::<XLcanRxEvent>(), 8);
        assert_eq!(offset_of!(XLcanRxEvent, size), 0);
        assert_eq!(offset_of!(XLcanRxEvent, tag), 4);
        assert_eq!(offset_of!(XLcanRxEvent, chanIndex), 6);
        assert_eq!(offset_of!(XLcanRxEvent, reserved), 7);
        assert_eq!(offset_of!(XLcanRxEvent, userHandle), 8);
        assert_eq!(offset_of!(XLcanRxEvent, flagsChip), 12);
        assert_eq!(offset_of!(XLcanRxEvent, reserved0), 14);
        assert_eq!(offset_of!(XLcanRxEvent, reserved1), 16);
        assert_eq!(offset_of!(XLcanRxEvent, timeStampSync), 24);
        assert_eq!(offset_of!(XLcanRxEvent, tagData), 32);
    }

    #[test]
    fn can_fd_transmit_event_and_config() {
        assert_eq!(size_of::<s_xl_can_tx_msg>(), 80);
        assert_eq!(offset_of!(s_xl_can_tx_msg, canId), 0);
        assert_eq!(offset_of!(s_xl_can_tx_msg, msgFlags), 4);
        assert_eq!(offset_of!(s_xl_can_tx_msg, dlc), 8);
        assert_eq!(offset_of!(s_xl_can_tx_msg, reserved), 9);
        assert_eq!(offset_of!(s_xl_can_tx_msg, data), 16);
        assert_eq!(size_of::<XLcanTxEvent>(), 88);
        assert_eq!(offset_of!(XLcanTxEvent, tag), 0);
        assert_eq!(offset_of!(XLcanTxEvent, transId), 2);
        assert_eq!(offset_of!(XLcanTxEvent, chanIndex), 4);
        assert_eq!(offset_of!(XLcanTxEvent, reserved), 5);
        assert_eq!(offset_of!(XLcanTxEvent, tagData), 8);
        assert_eq!(size_of::<XLcanFdConf>(), 40);
        assert_eq!(offset_of!(XLcanFdConf, tseg2Dbr), 28);
        assert_eq!(offset_of!(XLcanFdConf, reserved), 32);
        assert_eq!(offset_of!(XLcanFdConf, options), 33);
        assert_eq!(offset_of!(XLcanFdConf, reserved1), 34);
        assert_eq!(offset_of!(XLcanFdConf, reserved2), 36);
    }

    #[test]
    fn driver_configuration() {
        assert_eq!(size_of::<s_xl_bus_params_data_can>(), 20);
        assert_eq!(size_of::<s_xl_bus_params_data_canfd>(), 20);
        assert_eq!(size_of::<s_xl_bus_params_data>(), 28);
        assert_eq!(size_of::<XLbusParams>(), 32);
        assert_eq!(offset_of!(XLbusParams, data), 4);
        assert_eq!(align_of::<XLchannelConfig>(), 1);
        assert_eq!(size_of::<XLchannelConfig>(), 227);
        let expected = [
            (offset_of!(XLchannelConfig, name), 0),
            (offset_of!(XLchannelConfig, hwType), 32),
            (offset_of!(XLchannelConfig, hwIndex), 33),
            (offset_of!(XLchannelConfig, hwChannel), 34),
            (offset_of!(XLchannelConfig, transceiverType), 35),
            (offset_of!(XLchannelConfig, transceiverState), 37),
            (offset_of!(XLchannelConfig, configError), 39),
            (offset_of!(XLchannelConfig, channelIndex), 41),
            (offset_of!(XLchannelConfig, channelMask), 42),
            (offset_of!(XLchannelConfig, channelCapabilities), 50),
            (offset_of!(XLchannelConfig, channelBusCapabilities), 54),
            (offset_of!(XLchannelConfig, isOnBus), 58),
            (offset_of!(XLchannelConfig, connectedBusType), 59),
            (offset_of!(XLchannelConfig, busParams), 63),
            (offset_of!(XLchannelConfig, doNotUse), 95),
            (offset_of!(XLchannelConfig, driverVersion), 99),
            (offset_of!(XLchannelConfig, interfaceVersion), 103),
            (offset_of!(XLchannelConfig, raw_data), 107),
            (offset_of!(XLchannelConfig, serialNumber), 147),
            (offset_of!(XLchannelConfig, articleNumber), 151),
            (offset_of!(XLchannelConfig, transceiverName), 155),
            (offset_of!(XLchannelConfig, specialCabFlags), 187),
            (offset_of!(XLchannelConfig, dominantTimeout), 191),
            (offset_of!(XLchannelConfig, dominantRecessiveDelay), 195),
            (offset_of!(XLchannelConfig, recessiveDominantDelay), 196),
            (offset_of!(XLchannelConfig, connectionInfo), 197),
            (
                offset_of!(XLchannelConfig, currentlyAvailableTimestamps),
                198,
            ),
            (offset_of!(XLchannelConfig, minimalSupplyVoltage), 199),
            (offset_of!(XLchannelConfig, maximalSupplyVoltage), 201),
            (offset_of!(XLchannelConfig, maximalBaudrate), 203),
            (offset_of!(XLchannelConfig, fpgaCoreCapabilities), 207),
            (offset_of!(XLchannelConfig, specialDeviceStatus), 208),
            (
                offset_of!(XLchannelConfig, channelBusActiveCapabilities),
                209,
            ),
            (offset_of!(XLchannelConfig, breakOffset), 211),
            (offset_of!(XLchannelConfig, delimiterOffset), 213),
            (offset_of!(XLchannelConfig, reserved), 215),
        ];
        for (actual, wanted) in expected {
            assert_eq!(actual, wanted);
        }
        assert_eq!(offset_of!(XLdriverConfig, dllVersion), 0);
        assert_eq!(offset_of!(XLdriverConfig, channelCount), 4);
        assert_eq!(offset_of!(XLdriverConfig, reserved), 8);
        assert_eq!(offset_of!(XLdriverConfig, channel), 48);
        assert_eq!(size_of::<XLdriverConfig>(), 14576);
    }
}
