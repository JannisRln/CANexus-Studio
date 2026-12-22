//! Desktop access to Core measurement runtime and widget-only limits.
pub use canexus_core::measurement::runtime::*;

/// Maximum bindings per measurement widget.
/// Equals the DAQ limit of one ECU, so a whole struct fits in one widget.
pub const MAX_SELECTED: usize = 32;

#[cfg(test)]
pub fn live_fixture(hub: &SignalHub) -> (canexus_core::app_service::AppService, SignalFeed) {
    use canexus_core::{
        app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        SourceId,
    };
    use std::time::{Duration, Instant};
    let mut host = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = host.open_project(&[SourceId::new(1)]).unwrap();
    let client = host
        .connect(
            project,
            Origin::Gui,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let Reply::Started(session) = host
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .unwrap()
    else {
        panic!("expected virtual capture session");
    };
    (host, hub.feed(FeedOrigin::Live).bind_live(session).unwrap())
}
