//! Explicit experimental Classic CAN receive probe for an isolated VN1640A.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        env,
        fs::{self, File},
        io::Read,
        path::Path,
        sync::atomic::AtomicBool,
        time::Duration,
    };

    use canexus_core::{
        can::CanFrame,
        event::ChannelId,
        ingest::{BatchBudget, BoundedIngest, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
        time::ClockDomainId,
        SourceId,
    };
    use canexus_hardware::vn1600::{
        bench::{ChannelConfig, ClassicTiming, Firmware, MultiConfig, MAX_IMAGE},
        discover, native_usb,
        usb::run_multi_bench,
    };

    fn read_image(path: &Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_IMAGE + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.is_empty() || bytes.len() > MAX_IMAGE {
            return Err("invalid firmware image length".into());
        }
        Ok(bytes)
    }

    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() < 14
        || args[0] != "--isolated-bench-confirmed"
        || !(args.len() - 14).is_multiple_of(8)
        || args.len() > 38
    {
        return Err(concat!(
            "usage: vn1640a_bench --isolated-bench-confirmed ",
            "<nusb|libusb-path> <bus> <address> <serial> <bcd-device-hex> ",
            "<main-image> <fpga-image> <physical-channel> ",
            "<bitrate> <brp> <tseg1> <tseg2> <sjw> ",
            "[--channel <physical> <logical> <bitrate> <brp> <tseg1> <tseg2> <sjw>]...\n",
            "Only use verified model/revision-matching images and an isolated CAN bench. ",
            "The example captures for 5 seconds after activation."
        )
        .into());
    }
    let bus = args[2].parse::<u8>()?;
    let address = args[3].parse::<u8>()?;
    let devices = discover().map_err(|error| format!("{error:?}"))?;
    let device = devices
        .iter()
        .find(|device| (device.bus, device.address) == (bus, address))
        .ok_or("selected USB device not found")?;
    let main = read_image(Path::new(&args[6]))?;
    let fpga = read_image(Path::new(&args[7]))?;
    let firmware = Firmware {
        serial: &args[4],
        bcd_device: u16::from_str_radix(&args[5], 16)?,
        main: &main,
        fpga: &fpga,
    };
    let source = SourceId::new(1);
    let first = ChannelConfig {
        physical_channel: args[8].parse()?,
        timing: ClassicTiming {
            bitrate: args[9].parse()?,
            brp: args[10].parse()?,
            tseg1: args[11].parse()?,
            tseg2: args[12].parse()?,
            sjw: args[13].parse()?,
        },
        channel: ChannelId::new(1),
    };
    let mut channels = Vec::with_capacity(4);
    channels.push(first);
    for group in args[14..].as_chunks::<8>().0 {
        if group[0] != "--channel" {
            return Err("expected --channel".into());
        }
        channels.push(ChannelConfig {
            physical_channel: group[1].parse()?,
            channel: ChannelId::new(group[2].parse()?),
            timing: ClassicTiming {
                bitrate: group[3].parse()?,
                brp: group[4].parse()?,
                tseg1: group[5].parse()?,
                tseg2: group[6].parse()?,
                sjw: group[7].parse()?,
            },
        });
    }
    let config = MultiConfig {
        channels: &channels,
        source,
        domain: ClockDomainId::new(1),
        duration: Duration::from_secs(5),
    };
    canexus_hardware::vn1600::bench::validate_multi(device, &firmware, config)
        .map_err(|error| format!("{error:?}"))?;
    let session_config = SessionConfig {
        ingest: IngestConfig::new(256, 64, 1).map_err(|error| format!("{error:?}"))?,
        flush_after: Duration::from_millis(1),
        stop_grace: Duration::from_millis(100),
        clock: FlushClock::RealTime,
    };
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(session_config.ingest)
        .map_err(|e| format!("{e:?}"))?;
    let session = CaptureSession::start(
        session_config,
        BatchBudget::new(batch_bytes * 66),
        &[source],
    )
    .map_err(|error| format!("{error:?}"))?;
    let receiver = session
        .subscribe(source, 64)
        .map_err(|error| format!("{error:?}"))?;
    let path = if args[1] == "nusb" {
        None
    } else {
        Some(fs::canonicalize(&args[1])?)
    };
    let reader = std::thread::spawn(move || loop {
        match receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(batch) => {
                for event in batch.batch.events() {
                    println!("{event:?}");
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    });
    // SAFETY: explicit operator opt-in, exact selected device, isolated bench
    // and locally supplied images. Electrical silence is not yet verified.
    let cancel = AtomicBool::new(false);
    let input = session.input();
    let result = unsafe {
        if let Some(path) = path {
            run_multi_bench(&path, device, &firmware, config, &input, &cancel)
                .map(|outcome| (outcome, None))
                .map_err(|error| format!("{error:?}"))
        } else {
            native_usb::run_multi_bench(device, &firmware, config, &input, &cancel)
                .map(|report| (report.outcome, report.release_error))
                .map_err(|error| format!("{error:?}"))
        }
    };
    drop(input);
    let status = session.stop();
    reader.join().map_err(|_| "reader panicked")?;
    let (outcome, release_error) = result?;
    eprintln!("{outcome:#?}\nSession: {status:#?}");
    if let Some(error) = &release_error {
        eprintln!("USB interface release: {error}");
    }
    if outcome.fault.is_some()
        || outcome.deactivate_fault.is_some()
        || outcome.rx_cleanup.failed_completions != 0
        || outcome.rx_cleanup.unreaped_transfers != 0
        || release_error.is_some()
    {
        return Err("bench protocol or deactivation failed".into());
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("This experimental VN1640A probe requires Linux.");
    std::process::exit(1);
}
