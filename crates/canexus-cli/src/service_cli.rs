//! `canexus-cli service demo`: the application-service entry point of the CLI.
//!
//! The demo drives a virtual fixture through the same `AppService` contract
//! the desktop uses (DEV-017): connect as [`Origin::Cli`], start a virtual
//! capture, arm one virtual endpoint, transmit, query the trace, disarm and
//! show that a further transmit is refused. No bus or device is touched; the
//! "bus" is an in-memory fixture owned by this module.

use std::{
    process::ExitCode,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, AuditAction, Command, ErrorKind, HostError, Origin, Permission, Reply, Scope,
        SessionHandle, TraceProvider, TraceQuery, TraceRow, TraceSelector, TxArmRequest,
        TxAuthority, TxEndpoint, SERVICE_VERSION,
    },
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{
        provider::{CaptureProviders, ProviderId},
        FlushClock, SessionConfig,
    },
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);
const ENDPOINT: TxEndpoint = TxEndpoint::Virtual(1);
const FRAME_KIND: u32 = 1;
/// Most rows the demo fixture retains.
const MAX_ROWS: usize = 64;

/// Entry point for `canexus-cli service ...`. Exit 0: ok; 1: runtime error;
/// 2: usage error (like the other subcommands).
pub fn run(arguments: &[String], help: &str) -> ExitCode {
    match arguments {
        [command] if command == "demo" => match demo() {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("canexus-cli: {error}");
                ExitCode::FAILURE
            }
        },
        _ => {
            eprintln!("canexus-cli: invalid arguments for `service`\n\n{help}");
            ExitCode::from(2)
        }
    }
}

/// In-memory fixture bus shared by the arming hook and the trace provider.
#[derive(Default)]
struct DemoBus {
    armed: bool,
    rows: Vec<TraceRow>,
}

type SharedBus = Arc<Mutex<DemoBus>>;

fn with_bus<T>(bus: &SharedBus, f: impl FnOnce(&mut DemoBus) -> T) -> T {
    let mut guard = bus.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

struct DemoAuthority(SharedBus);

impl TxAuthority for DemoAuthority {
    fn arm(&mut self, _request: TxArmRequest) -> Result<(), HostError> {
        with_bus(&self.0, |bus| bus.armed = true);
        Ok(())
    }

    fn disarm(&mut self, _session: SessionHandle, _endpoint: TxEndpoint) {
        with_bus(&self.0, |bus| bus.armed = false);
    }

    fn stop_all(&mut self, _project: canexus_core::app_service::ProjectHandle) {
        with_bus(&self.0, |bus| bus.armed = false);
    }
}

struct DemoTrace(SharedBus);

impl TraceProvider for DemoTrace {
    fn query(
        &self,
        _session: SessionHandle,
        query: TraceQuery,
        max_rows: usize,
    ) -> Result<Vec<TraceRow>, HostError> {
        Ok(with_bus(&self.0, |bus| {
            let rows = bus.rows.iter();
            let selected: Vec<TraceRow> = match query.selector {
                TraceSelector::Range { first, last } => rows
                    .filter(|r| r.sequence >= first && r.sequence <= last)
                    .take(max_rows)
                    .cloned()
                    .collect(),
                TraceSelector::After { anchor } => rows
                    .filter(|r| r.sequence > anchor)
                    .take(max_rows)
                    .cloned()
                    .collect(),
                TraceSelector::Before { anchor } => {
                    let mut older: Vec<TraceRow> =
                        rows.filter(|r| r.sequence < anchor).cloned().collect();
                    let skip = older.len().saturating_sub(max_rows);
                    older.drain(..skip);
                    older
                }
                TraceSelector::Newest => {
                    let mut all: Vec<TraceRow> = rows.cloned().collect();
                    let skip = all.len().saturating_sub(max_rows);
                    all.drain(..skip);
                    all
                }
            };
            selected
        }))
    }
}

fn describe<E: std::fmt::Debug>(error: E) -> String {
    format!("{error:?}")
}

/// Runs the demo and returns its deterministic output lines.
fn demo() -> Result<Vec<String>, String> {
    let ingest =
        IngestConfig::new(8, 2, 1).map_err(|e| format!("invalid capture limits: {e:?}"))?;
    let config = SessionConfig {
        ingest,
        flush_after: Duration::from_millis(1),
        stop_grace: Duration::from_secs(2),
        clock: FlushClock::Manual,
    };
    let budget = BoundedIngest::<canexus_core::can::CanFrame>::batch_bytes(ingest)
        .map_err(|e| format!("invalid batch size: {e:?}"))?;
    let bus: SharedBus = Arc::default();
    let mut service = AppService::new(
        CaptureProviders::new(false),
        config,
        BatchBudget::new(budget),
    );
    service.set_tx_authority(Box::new(DemoAuthority(Arc::clone(&bus))));
    service.set_trace_provider(Box::new(DemoTrace(Arc::clone(&bus))));

    let mut out = Vec::new();
    let project = service
        .open_project(&[SOURCE])
        .map_err(|e| format!("cannot open fixture project: {}", describe(e)))?;
    let client = service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .map_err(|e| format!("cannot bind CLI client: {}", describe(e)))?;
    out.push("connect origin=Cli".to_owned());

    service
        .grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .map_err(describe)?;
    let Reply::Started(session) = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .map_err(|e| format!("cannot start virtual capture: {}", describe(e)))?
    else {
        return Err("cannot start virtual capture: unexpected reply".to_owned());
    };
    out.push("capture started provider=virtual-can".to_owned());

    let scope = Scope::Session(session);
    for permission in [
        Permission::ArmTransmit(ENDPOINT),
        Permission::Transmit(ENDPOINT),
        Permission::QueryTrace,
        Permission::StopCapture,
    ] {
        service.grant(client, scope, permission).map_err(describe)?;
    }

    out.push(transmit(&mut service, client, session, &bus, 0));

    let armed = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::ArmTransmit {
                session,
                endpoint: ENDPOINT,
            },
        )
        .map_err(|e| format!("cannot arm: {}", describe(e)))?;
    out.push(format!("arm virtual:1 {armed:?}"));

    out.push(transmit(&mut service, client, session, &bus, 0x11));
    out.push(transmit(&mut service, client, session, &bus, 0x22));

    let Reply::Trace(page) = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::QueryTrace {
                session,
                query: TraceQuery {
                    selector: TraceSelector::Newest,
                    limit: 16,
                },
            },
        )
        .map_err(|e| format!("cannot query trace: {}", describe(e)))?
    else {
        return Err("cannot query trace: unexpected reply".to_owned());
    };
    for row in &page.rows {
        out.push(format!(
            "trace seq={} kind={} data={:02x?}",
            row.sequence, row.kind, row.data
        ));
    }

    let disarmed = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::DisarmTransmit {
                session,
                endpoint: ENDPOINT,
            },
        )
        .map_err(|e| format!("cannot disarm: {}", describe(e)))?;
    out.push(format!("disarm virtual:1 {disarmed:?}"));
    out.push(transmit(&mut service, client, session, &bus, 0x33));

    service
        .dispatch(client, SERVICE_VERSION, Command::StopCapture(session))
        .map_err(|e| format!("cannot stop capture: {}", describe(e)))?;
    out.push("capture stopped".to_owned());

    let commands = service
        .audit()
        .filter(|entry| matches!(entry.action, AuditAction::Command(_)))
        .count();
    let refused = service
        .audit()
        .filter(|entry| entry.outcome.is_err())
        .count();
    out.push(format!("audit commands={commands} refused={refused}"));
    Ok(out)
}

/// One transmit attempt through the operation registry: the service approval
/// is checked when the operation begins and again at dispatch. Returns the
/// printed result line.
fn transmit(
    service: &mut AppService,
    client: canexus_core::app_service::ClientHandle,
    session: SessionHandle,
    bus: &SharedBus,
    byte: u8,
) -> String {
    let scope = Scope::Session(session);
    let id = match service.begin_operation(
        client,
        SERVICE_VERSION,
        scope,
        Permission::Transmit(ENDPOINT),
    ) {
        Ok(id) => id,
        Err(error) => return format!("transmit data={byte:02x} refused {:?}", error.kind()),
    };
    if let Err(error) = service.start_operation(client, id) {
        return format!("transmit data={byte:02x} refused {:?}", error.kind());
    }
    let sequence = with_bus(bus, |bus| {
        if !bus.armed || bus.rows.len() >= MAX_ROWS {
            return None;
        }
        let sequence = bus.rows.len() as u64 + 1;
        bus.rows.push(TraceRow {
            sequence,
            source: SOURCE,
            timestamp_ns: sequence * 1_000_000,
            kind: FRAME_KIND,
            data: vec![byte],
            truncated: false,
        });
        Some(sequence)
    });
    match sequence {
        Some(sequence) => match service.complete_operation(id, scope, vec![byte]) {
            Ok(()) => format!("transmit data={byte:02x} sent seq={sequence}"),
            Err(error) => format!("transmit data={byte:02x} refused {:?}", error.kind()),
        },
        None => {
            // The fixture bus could not take the frame: fail the operation
            // with a real service error kind instead of reporting success.
            let kind = ErrorKind::Unavailable;
            let _ = service.fail_operation(id, scope, kind);
            format!("transmit data={byte:02x} refused {kind:?}")
        }
    }
}
