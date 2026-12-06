//! Diagnostic receive-only probe; not a throughput benchmark.

use std::{
    env, fs, thread,
    time::{Duration, Instant},
};

use canexus_core::{event::ChannelId, time::ClockDomainId, SourceId};
use canexus_hardware::{Adapter, Poll, Timing};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.len() != 1 && args.len() != 6 {
        return Err(
            "usage: hardware_probe <trusted-shim> [channel device-id controller bitrate seconds]"
                .into(),
        );
    }
    let path = fs::canonicalize(&args[0])?;
    // SAFETY: the operator explicitly supplies a trusted CANexus ABI library.
    let adapter = unsafe { Adapter::load(&path) }.map_err(|error| format!("{error:?}"))?;
    let devices = adapter
        .discover()
        .map_err(|error| format!("{error:?}"))?;
    if args.len() == 1 {
        println!("{:?}: {devices:#?}", adapter.vendor());
        return Ok(());
    }
    let index = args[1].parse::<u32>()?;
    let id = args[2].parse::<u32>()?;
    let controller = args[3].parse::<u32>()?;
    let timing = Timing {
        nominal_bitrate: args[4].parse()?,
        ..Timing::default()
    };
    let duration = Duration::from_secs(args[5].parse()?);
    let device = devices
        .into_iter()
        .find(|d| d.channel == index && d.device_id == id && d.controller == controller)
        .ok_or("selected channel not found")?;
    let mut port = adapter
        .open(
            device,
            timing,
            SourceId::new(1),
            ChannelId::new(1),
            ClockDomainId::new(1),
        )
        .map_err(|error| format!("{error:?}"))?;
    let start = Instant::now();
    while start.elapsed() < duration {
        match port.poll().map_err(|error| format!("{error:?}"))? {
            Poll::Empty => thread::sleep(Duration::from_millis(1)),
            event => println!("{event:?}"),
        }
    }
    port.close().map_err(|error| format!("{error:?}"))?;
    Ok(())
}
