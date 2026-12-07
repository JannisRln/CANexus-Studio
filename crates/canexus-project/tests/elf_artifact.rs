//! DEV-029 / REQ-XCP-ELF-001: project-backed artifact lifetime and XCP host.

use std::{fs, path::Path, time::Duration};

use canexus_core::{
    can::{CanFormat, CanId},
    event::ChannelId,
    transmit::{TargetKind, TxAuthorization, TxConfig, TxScheduler},
    xcp::{
        calibration::{Config as CalibrationConfig, TxContext},
        can_host::{CanHost, Error, Failure},
        can_lifecycle::{Operation, Timeouts},
        can_transport::{CanEndpoint, Config, TxPadding},
        dwarf::Limits,
        metadata::Definitions,
        Padding, State,
    },
    SourceId,
};
use canexus_project::{load, ElfArtifact, ElfArtifactError, LoadedProject, MAX_ELF_BYTES};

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
        ElfArtifact::load(&loaded, 0, MAX_ELF_BYTES + 1),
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
fn failed_byte_verification_permanently_revokes_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let loaded = project(dir.path());
    let artifact = ElfArtifact::load(&loaded, 0, 1024).unwrap();
    let monitor = artifact.monitor();
    fs::write(monitor.path(), [0; 64]).unwrap();
    assert!(artifact.verify_contents().is_err());
    assert!(!monitor.is_current());
    assert!(!monitor.check());
}
