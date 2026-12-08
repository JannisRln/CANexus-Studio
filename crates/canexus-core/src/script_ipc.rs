//! Internal, versioned JSON-line IPC for trusted Python workers.
//! Stdout is protocol-only; stderr carries user output.

use crate::app_service::{
    AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply, Scope,
    SessionHandle, TraceQuery, TraceSelector, SERVICE_VERSION,
};
use crate::can::{CanFormat, CanFrame, CanId};
use crate::dbc::{
    import::DbcMessage,
    signal::{DbcRawValue, DbcSignalRaw},
    DbcCatalog,
};
use crate::event::{EventDirection, Observed};
use crate::session::{provider::StartedProvider, CaptureBatch, Subscription};
use crate::SourceId;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Internal IPC revision; independent of the application service revision.
pub const IPC_VERSION: u16 = 1;
/// Maximum request bytes, including the newline.
pub const MAX_REQUEST_BYTES: usize = 4096;
/// Maximum response bytes, including the newline.
pub const MAX_RESPONSE_BYTES: usize = 65536;
/// The script API deliberately exposes smaller pages than the core service.
pub const MAX_SCRIPT_TRACE_ROWS: u32 = 64;

/// Owner-selected access for one script process. No active operations exist
/// in this version. All access is scoped to the supplied project/session.
pub struct ScriptAccess {
    pub service: Arc<Mutex<AppService>>,
    pub project: ProjectHandle,
    pub session: Option<SessionHandle>,
    pub expires_at: Instant,
    pub project_info: bool,
    pub trace: bool,
    /// Optional exact CAN source approved by the owner for live delivery.
    pub can_source: Option<SourceId>,
    /// Immutable host-selected DBC catalog for the approved source.
    pub dbc: Option<Arc<DbcCatalog<DbcMessage>>>,
}

pub(super) struct Binding {
    service: Weak<Mutex<AppService>>,
    client: ClientHandle,
    project: ProjectHandle,
    session: Option<SessionHandle>,
    closed: AtomicBool,
    events: Mutex<Option<CanEvents>>,
    dbc: Option<Arc<DbcCatalog<DbcMessage>>>,
}

impl Binding {
    pub(super) fn connect(access: ScriptAccess) -> Result<Self, ErrorKind> {
        if access
            .session
            .is_some_and(|s| s.project() != access.project)
            || ((access.trace || access.can_source.is_some()) && access.session.is_none())
        {
            return Err(ErrorKind::InvalidScope);
        }
        if access
            .dbc
            .as_ref()
            .is_some_and(|dbc| Some(dbc.channel().source) != access.can_source)
        {
            return Err(ErrorKind::InvalidScope);
        }
        let mut service = access.service.lock().map_err(|_| ErrorKind::Unavailable)?;
        let client = service
            .connect(access.project, Origin::Script, access.expires_at)
            .map_err(|error| error.kind())?;
        let grants = (|| {
            if access.project_info {
                service.grant(
                    client,
                    Scope::Project(access.project),
                    Permission::ProjectInfo,
                )?;
            }
            if access.trace {
                service.grant(
                    client,
                    Scope::Session(access.session.expect("validated trace scope")),
                    Permission::QueryTrace,
                )?;
            }
            if let Some(source) = access.can_source {
                service.grant(
                    client,
                    Scope::Session(access.session.expect("validated CAN scope")),
                    Permission::ReceiveCapture(source),
                )?;
            }
            Ok::<(), crate::app_service::ServiceError>(())
        })();
        if let Err(error) = grants {
            service.disconnect(client);
            return Err(error.kind());
        }
        let events = if let Some(source) = access.can_source {
            let session = access.session.expect("validated CAN scope");
            let subscription = match service.capture(session) {
                Some(StartedProvider::Can(capture)) => capture.subscribe(source, 1),
                _ => {
                    service.disconnect(client);
                    return Err(ErrorKind::InvalidScope);
                }
            };
            match subscription {
                Ok(subscription) => Some(CanEvents {
                    source,
                    subscription,
                    batch: None,
                    offset: 0,
                    last_poll: None,
                }),
                Err(_) => {
                    service.disconnect(client);
                    return Err(ErrorKind::Unavailable);
                }
            }
        } else {
            None
        };
        Ok(Self {
            service: Arc::downgrade(&access.service),
            client,
            project: access.project,
            session: access.session,
            closed: AtomicBool::new(false),
            events: Mutex::new(events),
            dbc: access.dbc,
        })
    }

    // Only the script-control and pipe threads call this. Callers must never
    // hold the shared service lock while starting/stopping a script.
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(service) = self.service.upgrade() {
            if let Ok(mut service) = service.lock() {
                service.disconnect(self.client);
            }
        }
        if let Ok(mut events) = self.events.lock() {
            *events = None;
        }
    }

    fn dispatch(&self, command: Command) -> Result<Reply, ErrorKind> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::UnknownClient);
        }
        let service = self.service.upgrade().ok_or(ErrorKind::Unavailable)?;
        // A busy capture/control service is explicit backpressure. Never
        // queue an unbounded number of script requests or wait for the lock.
        let mut service = service.try_lock().map_err(|_| ErrorKind::Unavailable)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::UnknownClient);
        }
        service
            .dispatch(self.client, SERVICE_VERSION, command)
            .map_err(|error| error.kind())
    }

    fn poll_can(
        &self,
        limit: u32,
        decode: bool,
        selected: Option<&[SignalSelector]>,
    ) -> Result<Value, &'static str> {
        let dbc = if decode {
            Some(self.dbc.as_ref().ok_or("missing_dbc")?)
        } else {
            None
        };
        let session = self.session.ok_or("invalid_scope")?;
        let service = self.service.upgrade().ok_or("unavailable")?;
        let service = service.try_lock().map_err(|_| "unavailable")?;
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        let mut events = self.events.lock().map_err(|_| "unavailable")?;
        let Some(state) = events.as_mut() else {
            return Err("permission_denied");
        };
        if let Err(error) = service.verify_approval(
            self.client,
            session,
            Permission::ReceiveCapture(state.source),
        ) {
            *events = None;
            return Err(error_name(error.kind()));
        }
        if let (Some(dbc), Some(selected)) = (dbc, selected) {
            validate_signal_selection(dbc, selected)?;
        }
        let now = Instant::now();
        if state
            .last_poll
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(10))
        {
            return Err("rate_limited");
        }
        state.last_poll = Some(now);
        // Keep authorization and dequeue under the same service guard.
        // Copy at most one bounded page, then release the service before JSON.
        let (frames, overflow, pending) = state.take(limit as usize)?;
        drop(events);
        drop(service);
        Ok(json!({
            "generation": session.generation().get(),
            "frames": frames.iter().map(|frame| {
                let mut value = can_json(frame);
                if let Some(dbc) = dbc {
                    let (signals, omitted) = decode_signals(dbc, frame, selected);
                    value["signals"] = json!(signals);
                    value["signals_omitted"] = json!(omitted);
                }
                value
            }).collect::<Vec<_>>(),
            "overflow_events": overflow,
            "pending_events": pending,
        }))
    }

    fn execute(&self, request: &Request) -> Result<Value, &'static str> {
        if request.version != IPC_VERSION {
            return Err("incompatible_version");
        }
        match request.method.as_str() {
            "ping" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                Ok(json!({"ipc_version": IPC_VERSION}))
            }
            "project_info" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                match self
                    .dispatch(Command::ProjectInfo(self.project))
                    .map_err(error_name)?
                {
                    Reply::Project(report) => Ok(json!({
                        "name": report.name,
                        "sources": report.sources.iter().map(|s| s.get()).collect::<Vec<_>>(),
                        "generations": report.sessions.iter().map(|s| s.generation().get()).collect::<Vec<_>>(),
                        "truncated": report.truncated,
                    })),
                    _ => Err("unexpected_reply"),
                }
            }
            "trace" => {
                let params: TraceParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=MAX_SCRIPT_TRACE_ROWS).contains(&params.limit) {
                    return Err("invalid_params");
                }
                let session = self.session.ok_or("invalid_scope")?;
                let selector =
                    params
                        .after
                        .map_or(TraceSelector::Newest, |anchor| TraceSelector::After {
                            anchor,
                        });
                match self
                    .dispatch(Command::QueryTrace {
                        session,
                        query: TraceQuery {
                            selector,
                            limit: params.limit,
                        },
                    })
                    .map_err(error_name)?
                {
                    Reply::Trace(page) => Ok(json!({
                        "generation": page.generation.get(),
                        "rows": page.rows.into_iter().map(|row| json!({
                            "sequence": row.sequence,
                            "source": row.source.get(),
                            "timestamp_ns": row.timestamp_ns,
                            "kind": row.kind,
                            "data": row.data,
                            "truncated": row.truncated,
                        })).collect::<Vec<_>>(),
                        "next_after": page.next_after,
                        "truncated": page.truncated,
                    })),
                    _ => Err("unexpected_reply"),
                }
            }
            "poll_can" => {
                let params: PollParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=32).contains(&params.limit) {
                    return Err("invalid_params");
                }
                self.poll_can(params.limit, false, None)
            }
            "poll_signals" => {
                let params: SignalPollParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=4).contains(&params.limit) {
                    return Err("invalid_params");
                }
                self.poll_can(params.limit, true, params.signals.as_deref())
            }
            _ => Err("unsupported_method"),
        }
    }
}

// A single budgeted shared batch may be partially consumed. No per-frame
// allocations occur on the capture path and no extra publisher is installed.
struct CanEvents {
    source: SourceId,
    subscription: Subscription,
    batch: Option<CaptureBatch>,
    offset: usize,
    last_poll: Option<Instant>,
}

type CanPage = (Vec<Observed<CanFrame>>, u64, u64);

impl CanEvents {
    fn take(&mut self, limit: usize) -> Result<CanPage, &'static str> {
        let mut frames = Vec::with_capacity(limit);
        while frames.len() < limit {
            if self.batch.is_none() {
                match self.subscription.recv_timeout(Duration::ZERO) {
                    Ok(batch) => {
                        self.batch = Some(batch);
                        self.offset = 0;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("stale_handle");
                    }
                }
            }
            let batch = self.batch.as_ref().expect("received batch");
            let end = (self.offset + limit - frames.len()).min(batch.batch.len());
            frames.extend_from_slice(&batch.batch.events()[self.offset..end]);
            self.offset = end;
            if end == batch.batch.len() {
                self.batch = None;
                self.offset = 0;
            }
        }
        let status = self.subscription.status().ok_or("stale_handle")?;
        let retained = self
            .batch
            .as_ref()
            .map_or(0, |batch| batch.batch.len() - self.offset);
        Ok((
            frames,
            status.overflow_events,
            status.pending_events.saturating_add(retained as u64),
        ))
    }
}

fn can_json(frame: &Observed<CanFrame>) -> Value {
    let flags = frame.value.flags();
    let time = frame.timestamp;
    json!({
        "source": frame.id.source.get(),
        "sequence": frame.id.sequence,
        "channel": frame.channel.get(),
        "direction": match frame.direction {
            EventDirection::Rx => "rx",
            EventDirection::Tx => "tx",
        },
        "can_id": frame.value.id().raw(),
        "extended": frame.value.id().is_extended(),
        "fd": flags.format == CanFormat::Fd,
        "brs": flags.bit_rate_switch,
        "esi": flags.error_state_indicator,
        "remote": flags.remote,
        "dlc": frame.value.dlc(),
        "data": frame.value.data(),
        "ticks": time.ticks,
        "clock_domain": time.domain.get(),
        "resolution_numerator_ns": time.resolution.numerator_ns(),
        "resolution_denominator": time.resolution.denominator(),
        "timestamp_ns": time.elapsed_ns(),
        "timestamp_origin": time.origin.as_str(),
        "timestamp_quality": format!("{:?}", time.quality),
    })
}

// Four frames * sixteen signal entries * 768 encoded bytes leaves room
// for frame metadata and the envelope under MAX_RESPONSE_BYTES.
const MAX_SIGNALS_PER_FRAME: usize = 16;
const MAX_SIGNAL_BYTES: usize = 768;

fn decode_signals(
    catalog: &DbcCatalog<DbcMessage>,
    frame: &Observed<CanFrame>,
    selected: Option<&[SignalSelector]>,
) -> (Vec<Value>, usize) {
    if selected.is_some_and(|keys| !keys.iter().any(|key| key.id() == Some(frame.value.id()))) {
        return (Vec::new(), 0);
    }
    let Some(interpretation) = catalog.default_interpretation(frame) else {
        return (Vec::new(), 0);
    };
    let message = interpretation.definition;
    let Ok(outcomes) = message.decode_signals(&frame.value) else {
        return (Vec::new(), 0);
    };
    let mut signals = Vec::new();
    let mut omitted = 0;
    for outcome in outcomes {
        if selected.is_some_and(|keys| {
            !keys.iter().any(|key| {
                key.id() == Some(frame.value.id()) && key.name == outcome.signal.name
            })
        }) {
            continue;
        }
        if signals.len() == MAX_SIGNALS_PER_FRAME
            || message.name.len() > 128
            || outcome.signal.name.len() > 128
            || outcome.signal.unit.len() > 128
        {
            omitted += 1;
            continue;
        }
        let mut entry = json!({
            "dbc_source": interpretation.dbc_source.get(),
            "message": message.name,
            "name": outcome.signal.name,
            "unit": outcome.signal.unit,
        });
        match outcome.result {
            Ok(value) => {
                if value.label.is_some_and(|label| label.len() > 256) {
                    omitted += 1;
                    continue;
                }
                let (kind, raw) = match value.raw {
                    DbcSignalRaw::Integer(DbcRawValue::Unsigned(raw)) => ("unsigned", json!(raw)),
                    DbcSignalRaw::Integer(DbcRawValue::Signed(raw)) => ("signed", json!(raw)),
                    DbcSignalRaw::Float(raw) => ("float", json!(raw)),
                };
                entry["raw_kind"] = json!(kind);
                entry["raw"] = raw;
                entry["physical"] = json!(value.physical);
                entry["label"] = json!(value.label);
            }
            Err(error) => {
                entry["error"] = json!(format!("{error:?}"));
            }
        }
        if serde_json::to_vec(&entry).is_ok_and(|bytes| bytes.len() <= MAX_SIGNAL_BYTES) {
            signals.push(entry);
        } else {
            omitted += 1;
        }
    }
    (signals, omitted)
}

// Validate against the same first enabled definition used by decoding.
// Invalid selections never consume a pending capture page.
fn validate_signal_selection(
    catalog: &DbcCatalog<DbcMessage>,
    selected: &[SignalSelector],
) -> Result<(), &'static str> {
    if selected.is_empty() || selected.len() > MAX_SIGNALS_PER_FRAME {
        return Err("invalid_params");
    }
    for (index, key) in selected.iter().enumerate() {
        let id = key.id().ok_or("invalid_params")?;
        if key.name.is_empty() || key.name.len() > 128 || selected[..index].contains(key) {
            return Err("invalid_params");
        }
        let message = catalog
            .sources()
            .iter()
            .filter(|source| source.is_enabled())
            .find_map(|source| source.message(id))
            .ok_or("unknown_signal")?;
        if !message.signals.iter().any(|signal| signal.name == key.name) {
            return Err("unknown_signal");
        }
    }
    Ok(())
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.close();
    }
}

fn error_name(error: ErrorKind) -> &'static str {
    match error {
        ErrorKind::IncompatibleVersion => "incompatible_version",
        ErrorKind::UnknownClient => "unknown_client",
        ErrorKind::ExpiredClient => "expired_client",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::StaleHandle => "stale_handle",
        ErrorKind::InvalidScope => "invalid_scope",
        ErrorKind::InvalidSources => "invalid_sources",
        ErrorKind::LimitReached => "limit_reached",
        ErrorKind::Unavailable => "unavailable",
        ErrorKind::ProviderFailure => "provider_failure",
        ErrorKind::RateLimited => "rate_limited",
        ErrorKind::Unauthenticated => "unauthenticated",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u16,
    id: u64,
    method: String,
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollParams {
    limit: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalPollParams {
    limit: u32,
    signals: Option<Vec<SignalSelector>>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct SignalSelector {
    can_id: u32,
    extended: bool,
    name: String,
}

impl SignalSelector {
    fn id(&self) -> Option<CanId> {
        if self.extended {
            CanId::extended(self.can_id)
        } else {
            CanId::standard(u16::try_from(self.can_id).ok()?)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceParams {
    limit: u32,
    after: Option<u64>,
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut line = Vec::new();
    let count = reader
        .take(MAX_REQUEST_BYTES as u64)
        .read_until(b'\n', &mut line)?;
    if count == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversize or incomplete script request",
        ));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn error_reply(id: u64, code: &str) -> Value {
    json!({"version": IPC_VERSION, "id": id, "error": {"code": code}})
}

fn serve(mut reader: impl BufRead, mut writer: impl Write, binding: &Binding) -> io::Result<()> {
    let mut previous = 0;
    while !binding.closed.load(Ordering::Acquire) {
        let Some(request) = read_request(&mut reader)? else {
            return Ok(());
        };
        if request.id <= previous {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "non-increasing script request ID",
            ));
        }
        previous = request.id;
        let reply = match binding.execute(&request) {
            Ok(result) => json!({"version": IPC_VERSION, "id": request.id, "result": result}),
            Err(code) => error_reply(request.id, code),
        };
        let mut encoded = serde_json::to_vec(&reply)?;
        if encoded.len() >= MAX_RESPONSE_BYTES {
            encoded = serde_json::to_vec(&error_reply(request.id, "response_too_large"))?;
        }
        encoded.push(b'\n');
        writer.write_all(&encoded)?;
        writer.flush()?;
    }
    Ok(())
}

pub(super) struct Bridge {
    binding: Arc<Binding>,
    failed: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Bridge {
    pub(super) fn spawn(
        output: impl Read + Send + 'static,
        input: impl Write + Send + 'static,
        binding: Binding,
    ) -> io::Result<Self> {
        let binding = Arc::new(binding);
        let failed = Arc::new(AtomicBool::new(false));
        let thread_binding = Arc::clone(&binding);
        let thread_failed = Arc::clone(&failed);
        let thread = thread::Builder::new()
            .name("canexus-script-ipc".into())
            .spawn(move || {
                if serve(BufReader::new(output), input, &thread_binding).is_err() {
                    thread_failed.store(true, Ordering::Release);
                }
                thread_binding.close();
            })?;
        Ok(Self {
            binding,
            failed,
            thread,
        })
    }

    pub(super) fn close(&self) {
        self.binding.close();
    }

    pub(super) fn finished(&self) -> bool {
        self.thread.is_finished()
    }

    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rejects_oversize_and_incomplete_requests_without_reading_to_eof() {
        let mut oversized = Cursor::new(vec![b'x'; MAX_REQUEST_BYTES * 2]);
        assert!(read_request(&mut oversized).is_err());
        assert_eq!(oversized.position(), MAX_REQUEST_BYTES as u64);
        assert!(read_request(&mut Cursor::new(b"{}")).is_err());
    }

    #[test]
    fn rejects_extra_envelope_fields_and_duplicate_ids() {
        let mut duplicate =
            Cursor::new(b"{\"version\":1,\"id\":1,\"id\":2,\"method\":\"ping\",\"params\":{}}\n");
        assert!(read_request(&mut duplicate).is_err());
        let mut extra = Cursor::new(
            b"{\"version\":1,\"id\":1,\"method\":\"ping\",\"params\":{},\"project\":7}\n",
        );
        assert!(read_request(&mut extra).is_err());
    }

    #[test]
    fn signal_pages_preserve_priority_scope_and_report_omissions() {
        use crate::can::{CanFrameFlags, CanId};
        use crate::dbc::{import::parse_dbc_source, DbcChannel, DbcSourceId};
        use crate::event::{ChannelId, RawEventId};
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        let mut text = String::from("BO_ 291 Engine: 8 ECU\n");
        for bit in 0..17 {
            use std::fmt::Write as _;
            writeln!(text, " SG_ S{bit} : {bit}|1@1+ (1,0) [0|1] \"\" ECU").unwrap();
        }
        let source = SourceId::new(1);
        let channel = ChannelId::new(2);
        let catalog = DbcCatalog::new(
            DbcChannel { source, channel },
            vec![
                parse_dbc_source(DbcSourceId::new(9), false, &text).unwrap(),
                parse_dbc_source(DbcSourceId::new(7), true, &text).unwrap(),
                parse_dbc_source(DbcSourceId::new(8), true, &text).unwrap(),
            ],
        )
        .unwrap();
        let mut event = Observed {
            id: RawEventId {
                source,
                sequence: 1,
            },
            channel,
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(291).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[255; 8],
            )
            .unwrap(),
        };
        let (signals, omitted) = decode_signals(&catalog, &event, None);
        assert_eq!(signals.len(), 16);
        assert_eq!(omitted, 1);
        assert!(signals.iter().all(|signal| signal["dbc_source"] == 7));
        assert_eq!(signals[0]["raw"], 1);
        let selected = [SignalSelector {
            can_id: 291,
            extended: false,
            name: "S16".into(),
        }];
        assert_eq!(validate_signal_selection(&catalog, &selected), Ok(()));
        let (signals, omitted) = decode_signals(&catalog, &event, Some(&selected));
        assert_eq!(omitted, 0);
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0]["name"], "S16");
        let unknown = [SignalSelector {
            can_id: 291,
            extended: true,
            name: "S16".into(),
        }];
        assert_eq!(
            validate_signal_selection(&catalog, &unknown),
            Err("unknown_signal")
        );
        event.channel = ChannelId::new(3);
        assert_eq!(decode_signals(&catalog, &event, None), (Vec::new(), 0));
        event.channel = channel;
        event.value = CanFrame::new(
            CanId::extended(291).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &[255; 8],
        )
        .unwrap();
        assert_eq!(decode_signals(&catalog, &event, None), (Vec::new(), 0));
    }
}
