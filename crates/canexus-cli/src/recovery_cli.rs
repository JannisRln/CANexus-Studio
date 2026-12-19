//! Headless offline recording inspection and recovery commands.

use std::{path::Path, sync::atomic::AtomicBool};

use canexus_core::{
    interchange::mdf4::recovery as mdf4,
    recording::recovery::{self, RunState, ScanReport},
};

pub(crate) fn inspect(path: &str) -> Result<(), String> {
    let report = recovery::inspect_file(Path::new(path), &AtomicBool::new(false))
        .map_err(|error| format!("cannot inspect recording `{path}`: {error}"))?;
    print_scan("inspection", report);
    if report.clean_eof() {
        Ok(())
    } else {
        Err(format!(
            "recording `{path}` has no clean native PCAPNG structure"
        ))
    }
}

pub(crate) fn inspect_run(directory: &str) -> Result<(), String> {
    let report = recovery::inspect_run(Path::new(directory), &AtomicBool::new(false))
        .map_err(|error| format!("cannot inspect run `{directory}`: {error}"))?;
    println!(
        "run\tstate={:?}\tsealed_segments={}\tsealed_packets={}\tsealed_valid_bytes={}\thighest_sealed_index={}\tmissing_sealed_segments={}\tdamaged_segments={}\tpending_segments={}\tpending_packets={}\tpending_valid_bytes={}\tdamaged_pending_segments={}\tunexpected_entries={}\tpending_marker={}",
        report.state,
        report.sealed_segments,
        report.sealed_packets,
        report.sealed_valid_bytes,
        report.highest_sealed_index,
        report.missing_sealed_segments,
        report.damaged_segments,
        report.pending_segments,
        report.pending_packets,
        report.pending_valid_bytes,
        report.damaged_pending_segments,
        report.unexpected_entries,
        report.pending_marker
    );
    if let Some(marker) = report.marker {
        println!(
            "marker\tsegments={}\trecorded={}\tfiltered={}\tbytes={}",
            marker.segments, marker.recorded, marker.filtered, marker.bytes
        );
    }
    if report.state == RunState::Committed {
        Ok(())
    } else {
        Err(format!("recording run `{directory}` is {:?}", report.state))
    }
}

pub(crate) fn recover(source: &str, destination: &str) -> Result<(), String> {
    let report = recovery::recover_file(
        Path::new(source),
        Path::new(destination),
        &AtomicBool::new(false),
    )
    .map_err(|error| format!("cannot recover recording `{source}` to `{destination}`: {error}"))?;
    print_scan("recovered", report);
    Ok(())
}

fn print_scan(label: &str, report: ScanReport) {
    println!(
        "{label}\tend={:?}\treadable={}\tvalid_bytes={}\tpackets={}\tinterfaces={}",
        report.end,
        report.readable(),
        report.valid_bytes,
        report.packets,
        report.interfaces
    );
}

pub(crate) fn inspect_mdf4(path: &str) -> Result<(), String> {
    let report = mdf4::inspect_file(Path::new(path), &AtomicBool::new(false))
        .map_err(|error| format!("cannot inspect unfinalized MDF4 `{path}`: {error}"))?;
    print_mdf4("inspection", report);
    if report.end == mdf4::RecoveryEnd::EndOfFile && report.frames() != 0 {
        Ok(())
    } else {
        Err("unfinalized MDF4 has an incomplete or empty record prefix".into())
    }
}

pub(crate) fn recover_mdf4(source: &str, destination: &str) -> Result<(), String> {
    let report = mdf4::recover_file(
        Path::new(source),
        Path::new(destination),
        &AtomicBool::new(false),
    )
    .map_err(|error| format!("cannot recover MDF4 `{source}` to `{destination}`: {error}"))?;
    print_mdf4("recovered", report);
    Ok(())
}

pub(crate) fn salvage_mdf4_provenance(source: &str, destination: &str) -> Result<(), String> {
    let report = canexus_core::recording::mdf4::provenance::salvage_companion(
        Path::new(source),
        Path::new(destination),
        &canexus_core::recording::reader::CancelToken::new(),
    )
    .map_err(|error| {
        format!("cannot salvage MDF4 provenance `{source}` to `{destination}`: {error}")
    })?;
    println!(
        "MDF4 provenance salvage artifact: {} records, {} bytes, stopped at {:?}",
        report.records, report.valid_bytes, report.end
    );
    Ok(())
}

fn print_mdf4(label: &str, report: mdf4::RecoveryReport) {
    println!(
        "{label}\tformat=MDF4\toriginal_unfinalized=true\tend={:?}\tencoding={:?}\tvalid_bytes={}\tframes={}\tdata_frames={}\tremote_frames={}",
        report.end,
        report.time,
        report.valid_bytes,
        report.frames(),
        report.data_frames,
        report.remote_frames
    );
}

pub(crate) fn inspect_mdf4_run(directory: &str) -> Result<(), String> {
    use canexus_core::recording::mdf4::inventory;

    let report = inventory::inspect_run(Path::new(directory), &AtomicBool::new(false))
        .map_err(|error| format!("cannot inspect MDF4 run `{directory}`: {error}"))?;
    println!(
        "run\tformat=MDF4\tstate={:?}\tsealed_segments={}\tsealed_frames={}\tsealed_bytes={}\thighest_sealed_index={}\tmissing_segments={}\treadable_prefix_segments={}\tdamaged_segments={}\tpending_segments={}\tfinalized_pending_segments={}\tunfinalized_pending_segments={}\tdamaged_pending_segments={}\tunexpected_entries={}\tpending_marker={}",
        report.state, report.sealed_segments, report.sealed_frames, report.sealed_bytes,
        report.highest_sealed_index, report.missing_segments, report.readable_prefix_segments,
        report.damaged_segments, report.pending_segments, report.finalized_pending_segments,
        report.unfinalized_pending_segments, report.damaged_pending_segments,
        report.unexpected_entries, report.pending_marker
    );
    if let Some(marker) = report.marker {
        println!(
            "marker\tsegments={}\trecorded={}\tfiltered={}\tbytes={}",
            marker.segments, marker.recorded, marker.filtered, marker.bytes
        );
    }
    if report.state == inventory::RunState::Committed {
        Ok(())
    } else {
        Err(format!("MDF4 run `{directory}` is {:?}", report.state))
    }
}
