//! DEV-029 / REQ-XCP-ELF-001: project-backed artifact lifetime and XCP host.

use std::{
    fs,
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFormat, CanId},
    event::ChannelId,
    transmit::{TargetKind, TxAuthorization, TxConfig, TxScheduler},
    xcp::{
        calibration::{Config as CalibrationConfig, TxContext},
        can_host::{CanHost, Dispatch, Error, Failure},
        can_lifecycle::{Operation, Timeouts},
        can_transport::{CanEndpoint, Config, TxPadding},
        dwarf::Limits,
        metadata::Definitions,
        Padding, State,
    },
    SourceId,
};
use canexus_project::{
    load, ElfArtifact, ElfArtifactError, ElfWatchError, ElfWatchWorker, LoadedProject,
    MAX_ELF_BYTES, MAX_WATCHED_ELFS,
};

fn project(root: &Path) -> LoadedProject {
    let path = root.join("canexus.toml");
    fs::write(
        &path,
        "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
    )
    .unwrap();
    // Valid little-endian ELF64 executable header with no sections or symbols.
    // Enough to exercise the real XCP registration and scheduler lifecycle.
    let mut elf = [0; 64];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[16] = 2;
    elf[20] = 1;
    elf[52] = 64;
    fs::write(root.join("firmware.elf"), elf).unwrap();
    load(&path).unwrap()
}

fn endpoint() -> CanEndpoint {
    CanEndpoint::new(Config {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        request_id: CanId::standard(0x700).unwrap(),
        response_id: CanId::standard(0x701).unwrap(),
        format: CanFormat::Classic,
        bit_rate_switch: false,
        max_dlc: 8,
        padding: TxPadding::Minimal { byte: 0 },
    })
    .unwrap()
}

fn calibration() -> CalibrationConfig<'static> {
    CalibrationConfig {
        endpoint: 5,
        maps: &[],
        identity_contract: None,
        max_cto: 8,
        max_dto: 8,
        padding: Padding::AllowTrailing,
        dwarf_limits: Limits::default(),
        ieee754_and_canonical_bool: false,
    }
}

const TIMEOUTS: Timeouts = Timeouts {
    queue: Duration::from_secs(1),
    response: Duration::from_secs(1),
};

#[test]
fn project_elf_change_revokes_real_host_job_and_requires_new_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let artifact = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    assert_eq!(artifact.revision().length(), 64);
    artifact.verify_contents().unwrap();
    let monitor = artifact.monitor();
    let mut host = CanHost::new();
    let route = endpoint();
    host.register_guarded(
        route,
        artifact.guarded(),
        Definitions::default(),
        calibration(),
        TIMEOUTS,
    )
    .unwrap();
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    let channel = route.config().channel;
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    let auth = TxAuthorization::new([channel]);
    let tx = TxContext {
        endpoint: 5,
        revision: 1,
        armed: true,
    };
    host.submit(
        Operation::Connect,
        tx,
        &mut scheduler,
        &auth,
        Duration::ZERO,
    )
    .unwrap();
    let request = scheduler.poll(Duration::ZERO).unwrap().pop().unwrap();

    // Replace the file after the scheduler queued a request.
    fs::write(monitor.path(), b"rebuilt firmware").unwrap();
    assert!(!monitor.check());
    assert!(!host.view(5).unwrap().artifact_current);
    assert_eq!(
        host.tick(&mut scheduler, Duration::ZERO),
        vec![Failure {
            endpoint: Some(5),
            error: Error::ArtifactChanged,
        }]
    );
    assert_eq!(scheduler.drain_cancelled(), vec![request.request]);
    assert_eq!(host.view(5).unwrap().state, State::RecoveryRequired);
    assert!(host.tick(&mut scheduler, Duration::ZERO).is_empty());
    assert!(matches!(
        artifact.verify_contents(),
        Err(ElfArtifactError::Changed)
    ));
    let mut new_host = CanHost::new();
    assert_eq!(
        new_host.register_guarded(
            route,
            artifact.guarded(),
            Definitions::default(),
            calibration(),
            TIMEOUTS,
        ),
        Err(Failure {
            endpoint: Some(5),
            error: Error::ArtifactChanged,
        })
    );

    // A new project load gets its own token. The original owner stays revoked.
    let new_project = project(dir.path());
    let new_artifact = ElfArtifact::load(&new_project, 0, 1024).unwrap();
    assert!(new_artifact.monitor().check());
    assert!(!monitor.check());
}

#[test]
fn same_name_different_project_and_explicit_close_are_independent() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let artifact_a = ElfArtifact::load(&project(a.path()), 0, 1024).unwrap();
    let artifact_b = ElfArtifact::load(&project(b.path()), 0, 1024).unwrap();
    let a_monitor = artifact_a.monitor();
    let b_monitor = artifact_b.monitor();
    assert_ne!(a_monitor.path(), b_monitor.path());
    a_monitor.invalidate();
    assert!(!a_monitor.clone().check());
    assert!(b_monitor.check());
    artifact_b.verify_contents().unwrap();
    fs::remove_file(b_monitor.path()).unwrap();
    assert!(!b_monitor.check());
}

#[test]
fn stale_missing_and_oversized_artifacts_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    assert!(matches!(
        ElfArtifact::load(&loaded, 1, 1024),
        Err(ElfArtifactError::UnknownResource)
    ));
    assert!(matches!(
        ElfArtifact::load(&loaded, 0, 0),
        Err(ElfArtifactError::InvalidLimit)
    ));
    assert!(matches!(
        ElfArtifact::load(&loaded, 0, 32),
        Err(ElfArtifactError::TooLarge {
            actual: 64,
            limit: 32
        })
    ));
    fs::write(dir.path().join("firmware.elf"), b"updated").unwrap();
    assert!(matches!(
        ElfArtifact::load(&loaded, 0, 1024),
        Err(ElfArtifactError::Io(_))
    ));
    fs::remove_file(dir.path().join("firmware.elf")).unwrap();
    let missing = load(loaded.instance.project_file()).unwrap();
    assert!(matches!(
        ElfArtifact::load(&missing, 0, 1024),
        Err(ElfArtifactError::Unavailable)
    ));
}

#[test]
fn on_demand_catalog_is_shared_by_project_clones_not_independent_opens() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let first = ElfArtifact::load(&loaded, 0, MAX_ELF_BYTES).unwrap();
    let catalog = first.prepare_catalog().unwrap();
    let bytes = first.bytes().as_ptr();
    drop(first);
    let cloned = loaded.clone();
    let second = ElfArtifact::load(&cloned, 0, MAX_ELF_BYTES).unwrap();
    assert_eq!(bytes, second.bytes().as_ptr());
    assert!(std::sync::Arc::ptr_eq(
        &catalog,
        &second.prepare_catalog().unwrap()
    ));
    let reopened = load(loaded.instance.project_file()).unwrap();
    let independent = ElfArtifact::load(&reopened, 0, MAX_ELF_BYTES).unwrap();
    assert!(!std::sync::Arc::ptr_eq(
        &catalog,
        &independent.prepare_catalog().unwrap()
    ));
    let peer = ElfArtifact::load(&loaded, 0, MAX_ELF_BYTES).unwrap();
    second.monitor().invalidate();
    assert!(peer.monitor().is_current());
    assert!(independent.monitor().is_current());
    fs::write(dir.path().join("firmware.elf"), b"changed").unwrap();
    assert!(!peer.monitor().check());
    assert!(!second.monitor().is_current());
}

#[test]
fn failed_byte_verification_permanently_revokes_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let artifact = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let peer = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    fs::write(monitor.path(), [0; 64]).unwrap();
    assert!(artifact.verify_contents().is_err());
    assert!(!monitor.is_current());
    assert!(!peer.monitor().is_current());
    assert!(!monitor.check());
}

const WATCH_INTERVAL: Duration = Duration::from_millis(20);
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn wait_until(predicate: impl Fn() -> bool) {
    let deadline = Instant::now() + TEST_TIMEOUT;
    while !predicate() {
        assert!(Instant::now() < deadline, "worker did not finish in time");
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn background_monitor_wakes_host_and_withdraws_only_changed_artifact() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    let artifact_a = ElfArtifact::load(&project(a.path()), 0, 1024).unwrap();
    let artifact_b = ElfArtifact::load(&project(b.path()), 0, 1024).unwrap();
    let a_monitor = artifact_a.monitor();
    let b_monitor = artifact_b.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    let mut watch = ElfWatchWorker::start(
        vec![a_monitor.clone(), b_monitor.clone()],
        WATCH_INTERVAL,
        wake,
        || (),
    )
    .unwrap();

    let route_a = endpoint();
    let route_b = CanEndpoint::new(Config {
        source: SourceId::new(2),
        channel: ChannelId::new(3),
        ..route_a.config()
    })
    .unwrap();
    let mut host = CanHost::new();
    for (route, artifact, endpoint) in [(route_a, &artifact_a, 5), (route_b, &artifact_b, 6)] {
        host.register_guarded(
            route,
            artifact.guarded(),
            Definitions::default(),
            CalibrationConfig {
                endpoint,
                ..calibration()
            },
            TIMEOUTS,
        )
        .unwrap();
    }
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    let channels = [route_a.config().channel, route_b.config().channel];
    for channel in channels {
        scheduler
            .register_channel(channel, TargetKind::Virtual)
            .unwrap();
    }
    let auth = TxAuthorization::new(channels);
    let tx_a = TxContext {
        endpoint: 5,
        revision: 1,
        armed: true,
    };
    let tx_b = TxContext {
        endpoint: 6,
        ..tx_a
    };
    let job_a = host
        .submit(
            Operation::Connect,
            tx_a,
            &mut scheduler,
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    let job_b = host
        .submit(
            Operation::Connect,
            tx_b,
            &mut scheduler,
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    let requests = scheduler.poll(Duration::ZERO).unwrap();
    let request_a = requests.iter().find(|r| r.job == job_a).unwrap();
    let request_b = requests.iter().find(|r| r.job == job_b).unwrap();

    // No manual monitor.check() or filesystem operation on the host thread.
    fs::write(a_monitor.path(), b"rebuilt firmware").unwrap();
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();
    assert!(!a_monitor.is_current());
    assert!(b_monitor.is_current());
    assert_eq!(
        host.tick(&mut scheduler, Duration::ZERO),
        vec![Failure {
            endpoint: Some(5),
            error: Error::ArtifactChanged,
        }]
    );
    assert_eq!(scheduler.drain_cancelled(), vec![request_a.request]);
    assert_eq!(host.view(5).unwrap().state, State::RecoveryRequired);
    assert_eq!(
        host.dispatch(
            request_b,
            |_| Some(tx_b),
            &mut scheduler,
            &auth,
            Duration::ZERO,
        ),
        Ok(Dispatch::Xcp { endpoint: 6 })
    );
    // Closing the project scope revokes immediately, before the worker exits.
    watch.stop();
    assert!(watch.is_stopped());
    assert!(!b_monitor.is_current());
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();
    assert_eq!(
        host.tick(&mut scheduler, Duration::ZERO),
        vec![Failure {
            endpoint: Some(6),
            error: Error::ArtifactChanged,
        }]
    );
    assert_eq!(scheduler.drain_cancelled(), vec![request_b.request]);
    wait_until(|| watch.is_finished());
}

#[test]
fn full_wake_queue_cannot_prevent_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = ElfArtifact::load(&project(dir.path()), 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    wake.try_send(()).unwrap();
    let watch = ElfWatchWorker::start(vec![monitor.clone()], WATCH_INTERVAL, wake, || ()).unwrap();
    fs::remove_file(monitor.path()).unwrap();
    wait_until(|| !monitor.is_current());
    // The existing command is enough to wake a host that ticks every loop.
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();
    assert!(!watch.is_stopped());
    drop(watch);
    assert!(!monitor.is_current());
}

#[test]
fn externally_revoked_snapshot_notifies_without_more_file_io() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = ElfArtifact::load(&project(dir.path()), 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    let mut watch =
        ElfWatchWorker::start(vec![monitor.clone()], WATCH_INTERVAL, wake, || ()).unwrap();
    monitor.invalidate();
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();
    assert!(!monitor.is_current());
    // A revoked monitor stays revoked and does not keep flooding the host.
    assert_eq!(
        notifications.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    watch.stop();
    wait_until(|| watch.is_finished());
}

#[test]
fn invalid_worker_configuration_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let artifact = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    assert!(matches!(
        ElfWatchWorker::start(vec![monitor.clone()], Duration::ZERO, wake, || ()),
        Err(ElfWatchError::InvalidInterval)
    ));
    assert!(!monitor.is_current());
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();

    let artifact = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    assert!(matches!(
        ElfWatchWorker::start(
            vec![monitor.clone(); MAX_WATCHED_ELFS + 1],
            WATCH_INTERVAL,
            wake,
            || (),
        ),
        Err(ElfWatchError::InvalidCount)
    ));
    assert!(!monitor.is_current());
    notifications.recv_timeout(TEST_TIMEOUT).unwrap();
}

#[test]
fn dropping_watch_scope_revokes_even_when_host_receiver_has_closed() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = ElfArtifact::load(&project(dir.path()), 0, 1024).unwrap();
    let monitor = artifact.monitor();
    let (wake, notifications) = mpsc::sync_channel(1);
    let watch = ElfWatchWorker::start(vec![monitor.clone()], WATCH_INTERVAL, wake, || ()).unwrap();
    drop(notifications);
    drop(watch);
    assert!(!monitor.is_current());
}

#[test]
fn idle_project_releases_catalog_and_preserves_revision_fence() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let artifact = ElfArtifact::load(&loaded, 0, MAX_ELF_BYTES).unwrap();
    let monitor = artifact.monitor();
    let catalog = artifact.prepare_catalog().unwrap();
    let weak = std::sync::Arc::downgrade(&catalog);
    drop(catalog);
    drop(artifact);
    assert!(weak.upgrade().is_none());
    assert!(monitor.is_current());
    let next = ElfArtifact::load(&loaded, 0, MAX_ELF_BYTES).unwrap();
    assert!(next.prepare_catalog().is_ok());
    next.monitor().invalidate_generation();
    assert!(!monitor.is_current());
}
