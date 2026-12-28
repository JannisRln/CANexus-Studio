//! Names of XCP frames in the Trace.
//!
//! The project's ECU definitions say which CAN IDs carry XCP. The packet
//! identifier, the first payload byte, then names the command or the kind of
//! answer. Commands also show their parameters, and answers their command
//! ([`xcp_commands`]). The meaning of DAQ data depends on earlier frames that a
//! Trace page may not contain, so it is not decoded.

use std::{ops::Deref, sync::Arc};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed},
    observer::{Info, Meaning, Name, Observer, Role, Status},
    protocol_plugin::{builtin::Xcp, ProtocolPlugin},
};

use crate::{
    xcp_commands::{self, Connections},
    xcp_symbols::Symbols,
};

/// XCP on CAN route of one project ECU.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Route {
    pub(crate) ecu: String,
    pub(crate) channel: ChannelId,
    pub(crate) master: CanId,
    pub(crate) slave: CanId,
    /// Variables behind the addresses in its commands.
    pub(crate) symbols: Symbols,
}

/// Routes of all project ECUs, shared by views and background queries.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct XcpNames(Arc<[Route]>);

impl Deref for XcpNames {
    type Target = [Route];

    fn deref(&self) -> &[Route] {
        &self.0
    }
}

impl FromIterator<Route> for XcpNames {
    fn from_iter<T: IntoIterator<Item = Route>>(routes: T) -> Self {
        Self(routes.into_iter().collect())
    }
}

impl XcpNames {
    /// The routes alone, for queries that do not depend on the variables.
    pub(crate) fn without_symbols(&self) -> Self {
        self.iter()
            .cloned()
            .map(|route| Route {
                symbols: Symbols::default(),
                ..route
            })
            .collect()
    }
}

/// Whether the frame uses a CAN ID on which a project ECU speaks XCP.
pub(crate) fn carries_xcp(routes: &[Route], event: &Observed<CanFrame>) -> bool {
    let id = event.value.id();
    routes
        .iter()
        .any(|route| route.channel == event.channel && (id == route.master || id == route.slave))
}

/// Recognizes the frames of these XCP routes.
pub(crate) struct XcpObserver<'a> {
    pub(crate) routes: &'a [Route],
    pub(crate) connections: Option<&'a Connections>,
}

impl<'a> Observer<'a> for XcpObserver<'a> {
    fn info(&self) -> Info<'a> {
        Info {
            id: Xcp::MANIFEST.id,
            title: "XCP",
            description: "Commands, answers and measurement data on the CAN IDs of the project \
                          ECUs.",
        }
    }

    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
        meaning(self.routes, event)
    }

    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        let (route, command) = find_route(self.routes, event)?;
        let layout = self
            .connections
            .and_then(|connections| connections.layout(route, event));
        if command {
            xcp_commands::parameters(event.value.data(), layout, &route.symbols)
        } else {
            xcp_commands::answer(self.connections?, event, layout, &route.symbols)
        }
    }
}

/// The route of a frame and whether the master sent it.
fn find_route<'a>(routes: &'a [Route], event: &Observed<CanFrame>) -> Option<(&'a Route, bool)> {
    let id = event.value.id();
    routes
        .iter()
        .filter(|route| route.channel == event.channel)
        .find_map(|route| {
            let command = id == route.master;
            (command || id == route.slave).then_some((route, command))
        })
}

fn meaning<'a>(routes: &'a [Route], event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
    let (route, command) = find_route(routes, event)?;
    let packet = match (event.value.data(), command) {
        ([], _) => return None,
        ([pid, ..], true) => command_name(*pid),
        ([0xfe, code, ..], false) => error_name(*code),
        ([0xfd, code, ..], false) => event_name(*code),
        ([pid, ..], false) => match pid {
            0xff => "Response",
            0xfe => "Error",
            0xfd => "Event",
            0xfc => "Service request",
            _ => "DAQ",
        },
    };
    let (role, status) = match (event.value.data(), command) {
        // Code 0 answers SYNCH and reports no failure.
        ([0xfe, code, ..], false) if *code != 0 => (Role::Control, Status::Bad),
        ([0xfe], false) => (Role::Control, Status::Bad),
        ([0xfd, 0x06 | 0x07, ..], false) => (Role::Control, Status::Caution),
        ([0..=0xbf, ..], true) | ([0..=0xfb, ..], false) => (Role::Data, Status::Neutral),
        _ => (Role::Control, Status::Neutral),
    };
    Some(Meaning {
        name: Name::pair(&route.ecu, packet),
        role,
        status,
        symbol: None,
    })
}

/// Command names of ASAM MCD-1 XCP; the packet identifier selects them.
pub(crate) const fn command_name(pid: u8) -> &'static str {
    match pid {
        0xff => "CONNECT",
        0xfe => "DISCONNECT",
        0xfd => "GET_STATUS",
        0xfc => "SYNCH",
        0xfb => "GET_COMM_MODE_INFO",
        0xfa => "GET_ID",
        0xf9 => "SET_REQUEST",
        0xf8 => "GET_SEED",
        0xf7 => "UNLOCK",
        0xf6 => "SET_MTA",
        0xf5 => "UPLOAD",
        0xf4 => "SHORT_UPLOAD",
        0xf3 => "BUILD_CHECKSUM",
        0xf2 => "TRANSPORT_LAYER_CMD",
        0xf1 => "USER_CMD",
        0xf0 => "DOWNLOAD",
        0xef => "DOWNLOAD_NEXT",
        0xee => "DOWNLOAD_MAX",
        0xed => "SHORT_DOWNLOAD",
        0xec => "MODIFY_BITS",
        0xeb => "SET_CAL_PAGE",
        0xea => "GET_CAL_PAGE",
        0xe9 => "GET_PAG_PROCESSOR_INFO",
        0xe8 => "GET_SEGMENT_INFO",
        0xe7 => "GET_PAGE_INFO",
        0xe6 => "SET_SEGMENT_MODE",
        0xe5 => "GET_SEGMENT_MODE",
        0xe4 => "COPY_CAL_PAGE",
        0xe3 => "CLEAR_DAQ_LIST",
        0xe2 => "SET_DAQ_PTR",
        0xe1 => "WRITE_DAQ",
        0xe0 => "SET_DAQ_LIST_MODE",
        0xdf => "GET_DAQ_LIST_MODE",
        0xde => "START_STOP_DAQ_LIST",
        0xdd => "START_STOP_SYNCH",
        0xdc => "GET_DAQ_CLOCK",
        0xdb => "READ_DAQ",
        0xda => "GET_DAQ_PROCESSOR_INFO",
        0xd9 => "GET_DAQ_RESOLUTION_INFO",
        0xd8 => "GET_DAQ_LIST_INFO",
        0xd7 => "GET_DAQ_EVENT_INFO",
        0xd6 => "FREE_DAQ",
        0xd5 => "ALLOC_DAQ",
        0xd4 => "ALLOC_ODT",
        0xd3 => "ALLOC_ODT_ENTRY",
        0xd2 => "PROGRAM_START",
        0xd1 => "PROGRAM_CLEAR",
        0xd0 => "PROGRAM",
        0xcf => "PROGRAM_RESET",
        0xce => "GET_PGM_PROCESSOR_INFO",
        0xcd => "GET_SECTOR_INFO",
        0xcc => "PROGRAM_PREPARE",
        0xcb => "PROGRAM_FORMAT",
        0xca => "PROGRAM_NEXT",
        0xc9 => "PROGRAM_MAX",
        0xc8 => "PROGRAM_VERIFY",
        0xc7 => "WRITE_DAQ_MULTIPLE",
        0xc0..=0xc6 => "Command",
        _ => "STIM",
    }
}

const fn error_name(code: u8) -> &'static str {
    match code {
        0x00 => "Error: synchronized",
        0x10 => "Error: busy",
        0x11 => "Error: DAQ active",
        0x12 => "Error: programming active",
        0x20 => "Error: unknown command",
        0x21 => "Error: command syntax",
        0x22 => "Error: out of range",
        0x23 => "Error: write protected",
        0x24 => "Error: access denied",
        0x25 => "Error: access locked",
        0x26 => "Error: page not valid",
        0x27 => "Error: mode not valid",
        0x28 => "Error: segment not valid",
        0x29 => "Error: sequence",
        0x2a => "Error: DAQ configuration",
        0x30 => "Error: memory overflow",
        0x31 => "Error: generic",
        0x32 => "Error: program verify",
        _ => "Error",
    }
}

const fn event_name(code: u8) -> &'static str {
    match code {
        0x00 => "Event: resume mode",
        0x01 => "Event: DAQ lists cleared",
        0x02 => "Event: DAQ lists stored",
        0x03 => "Event: calibration stored",
        0x05 => "Event: command pending",
        0x06 => "Event: DAQ overload",
        0x07 => "Event: session terminated",
        0x08 => "Event: time sync",
        0x09 => "Event: stimulation timeout",
        0x0a => "Event: sleep",
        0x0b => "Event: wake up",
        _ => "Event",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{
        trace_controls::ModeControls, trace_format::ViewContext, trace_projection::TraceRow,
        trace_style::RowKind,
    };
    use canexus_core::can::CanFrameFlags;

    /// `demo_ecu` on channel 0 with 7F0 and 7F1.
    pub(crate) fn routes() -> XcpNames {
        [Route {
            ecu: "demo_ecu".into(),
            channel: ChannelId::new(0),
            master: CanId::standard(0x7f0).unwrap(),
            slave: CanId::standard(0x7f1).unwrap(),
            symbols: Symbols::default(),
        }]
        .into_iter()
        .collect()
    }

    pub(crate) fn frame(id: u16, data: &[u8], sequence: u64) -> Observed<CanFrame> {
        let id = CanId::standard(id).unwrap();
        let length = u8::try_from(data.len()).unwrap();
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, length, data).unwrap();
        crate::signal_store::test_support::observed(frame, 0, sequence, sequence)
    }

    #[test]
    fn packets_of_a_project_ecu_are_named_by_id_and_first_byte() {
        let routes = routes();
        let text = |id, data: &[u8]| {
            meaning(&routes, &frame(id, data, 1)).map(|found| found.name.to_string())
        };
        assert_eq!(text(0x7f0, &[0xff, 0]).as_deref(), Some("demo_ecu CONNECT"));
        assert_eq!(
            text(0x7f0, &[0xf4, 4, 0, 0]).as_deref(),
            Some("demo_ecu SHORT_UPLOAD")
        );
        assert_eq!(
            text(0x7f1, &[0xff, 4]).as_deref(),
            Some("demo_ecu Response")
        );
        assert_eq!(
            text(0x7f1, &[0xfe, 0x24]).as_deref(),
            Some("demo_ecu Error: access denied")
        );
        assert_eq!(
            text(0x7f1, &[0xfd, 6]).as_deref(),
            Some("demo_ecu Event: DAQ overload")
        );
        assert_eq!(text(0x7f1, &[0, 1, 2]).as_deref(), Some("demo_ecu DAQ"));
        assert_eq!(text(0x7f1, &[]), None, "an empty frame is no XCP packet");
        assert_eq!(text(0x7f2, &[0xff]), None);
        let kind = |id, data: &[u8]| {
            meaning(&routes, &frame(id, data, 1)).map(|found| RowKind::of(false, Some(&found)))
        };
        assert_eq!(
            kind(0x7f0, &[0xff, 0]),
            Some(RowKind::Observed(Role::Control, Status::Neutral))
        );
        assert_eq!(
            kind(0x7f0, &[0x01]),
            Some(RowKind::Observed(Role::Data, Status::Neutral))
        );
        assert_eq!(
            kind(0x7f1, &[0xff, 4]),
            Some(RowKind::Observed(Role::Control, Status::Neutral))
        );
        assert_eq!(
            kind(0x7f1, &[0xfe, 0x24]),
            Some(RowKind::Observed(Role::Control, Status::Bad))
        );
        assert_eq!(
            kind(0x7f1, &[0xfe]),
            Some(RowKind::Observed(Role::Control, Status::Bad))
        );
        assert_eq!(
            kind(0x7f1, &[0xfe, 0]),
            Some(RowKind::Observed(Role::Control, Status::Neutral)),
            "the answer to SYNCH is no failure"
        );
        assert_eq!(
            kind(0x7f1, &[0, 1, 2]),
            Some(RowKind::Observed(Role::Data, Status::Neutral))
        );
        let mut other = frame(0x7f0, &[0xff], 1);
        other.channel = ChannelId::new(1);
        assert_eq!(meaning(&routes, &other), None, "same ID on another channel");
    }

    #[test]
    fn diagnostic_frames_are_separated_by_role_and_result() {
        let ctx = ViewContext::default();
        let kind = |id, data: &[u8]| ctx.row_kind(&frame(id, data, 1));
        assert_eq!(
            kind(0x7e0, &[3, 0x22, 0xf1, 0x90]),
            RowKind::Observed(Role::Request, Status::Neutral)
        );
        assert_eq!(
            kind(0x7e8, &[5, 0x62, 0xf1, 0x90, 1, 2]),
            RowKind::Observed(Role::Response, Status::Good)
        );
        assert_eq!(
            kind(0x7e8, &[3, 0x7f, 0x22, 0x78]),
            RowKind::Observed(Role::Response, Status::Caution)
        );
        assert_eq!(
            kind(0x7e8, &[3, 0x7f, 0x22, 0x33]),
            RowKind::Observed(Role::Response, Status::Bad)
        );
        assert_eq!(
            kind(0x7e0, &[0x30, 0, 0]),
            RowKind::Observed(Role::Transport, Status::Neutral)
        );
        assert_eq!(kind(0x123, &[1, 2]), RowKind::Raw);
    }

    #[test]
    fn configured_xcp_takes_priority_over_diagnostic_ids() {
        let event = frame(0x7e8, &[3, 0x7f, 0x22, 0x78], 1);
        let mut route = routes()[0].clone();
        route.slave = event.value.id();
        let routes = [route];
        let ctx = ViewContext {
            xcp: &routes,
            ..ViewContext::default()
        };
        assert_eq!(ctx.frame_name(&event).unwrap().to_string(), "demo_ecu DAQ");
        assert!(ViewContext::default()
            .frame_name(&event)
            .unwrap()
            .to_string()
            .contains("ResponsePending"));
    }

    #[test]
    fn the_name_filter_finds_xcp_frames_by_ecu_and_packet() {
        let controls = |name: &str| ModeControls {
            name: name.into(),
            xcp: routes(),
            ..ModeControls::default()
        };
        let hits = |text: &str| {
            let filters = controls(text).parse_filters_with(&[]).unwrap();
            let ctx = ViewContext {
                xcp: &filters.xcp,
                ..ViewContext::default()
            };
            [
                frame(0x7f0, &[0xff, 0], 1),
                frame(0x7f1, &[0xff, 4], 2),
                frame(0x7f1, &[0, 9], 3),
                frame(0x100, &[0xff], 4),
            ]
            .iter()
            .filter(|event| filters.matches(&TraceRow::new(event), &ctx))
            .map(|event| event.id.sequence)
            .collect::<Vec<_>>()
        };
        assert_eq!(hits("demo_ecu"), [1, 2, 3]);
        assert_eq!(hits("connect"), [1]);
        assert_eq!(hits("ECU daq"), [3]);
        assert_eq!(hits(""), [1, 2, 3, 4]);
    }

    #[test]
    fn hidden_xcp_leaves_only_the_frames_of_other_ids() {
        let mut view = crate::trace_controls::TraceControls::default();
        view.set_xcp_names(&routes());
        let hits = |view: &crate::trace_controls::TraceControls| {
            let controls = view.get(crate::trace_projection::TraceMode::Chronological);
            let filters = controls.parse_filters_with(&[]).unwrap();
            let mut other_channel = frame(0x7f0, &[0xff], 4);
            other_channel.channel = ChannelId::new(1);
            let events = [
                frame(0x7f0, &[0xff, 0], 1),
                frame(0x7f1, &[0, 9], 2),
                frame(0x100, &[0xff], 3),
                other_channel,
            ];
            let ctx = ViewContext::default();
            events
                .iter()
                .filter(|event| filters.matches(&TraceRow::new(event), &ctx))
                .map(|event| event.id.sequence)
                .collect::<Vec<_>>()
        };
        assert_eq!(hits(&view), [1, 2, 3, 4]);
        view.set_hide_xcp(true);
        assert_eq!(hits(&view), [3, 4]);

        // Saved with the view, for both modes; the routes come from the project.
        let mut restored = crate::trace_controls::TraceControls::default();
        restored.restore_preferences(view.preferences());
        for mode in [
            crate::trace_projection::TraceMode::Chronological,
            crate::trace_projection::TraceMode::Fixed,
        ] {
            assert!(restored.get(mode).hide_xcp);
            assert!(
                !restored.get(mode).leaves_out_xcp(),
                "without an ECU nothing is hidden"
            );
        }
        assert_eq!(hits(&restored), [1, 2, 3, 4]);
        restored.set_xcp_names(&routes());
        assert_eq!(hits(&restored), [3, 4]);
    }
}
