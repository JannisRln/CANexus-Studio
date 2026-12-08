//! Internal, versioned JSON-line IPC for trusted Python workers.
//! Stdout is protocol-only; stderr carries user output.

use crate::app_service::{
    AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply, Scope,
    SessionHandle, TraceQuery, TraceSelector, SERVICE_VERSION,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::Instant;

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
}

pub(super) struct Binding {
    service: Weak<Mutex<AppService>>,
    client: ClientHandle,
    project: ProjectHandle,
    session: Option<SessionHandle>,
    closed: AtomicBool,
}

impl Binding {
    pub(super) fn connect(access: ScriptAccess) -> Result<Self, ErrorKind> {
        if access
            .session
            .is_some_and(|s| s.project() != access.project)
            || (access.trace && access.session.is_none())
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
            Ok::<(), crate::app_service::ServiceError>(())
        })();
        if let Err(error) = grants {
            service.disconnect(client);
            return Err(error.kind());
        }
        Ok(Self {
            service: Arc::downgrade(&access.service),
            client,
            project: access.project,
            session: access.session,
            closed: AtomicBool::new(false),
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
            _ => Err("unsupported_method"),
        }
    }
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
}
