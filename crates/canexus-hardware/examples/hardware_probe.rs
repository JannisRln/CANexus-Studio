//! Diagnostic probe for native CAN adapters; not a throughput benchmark.
//!
//! ```text
//! hardware_probe <shim|vector|pcan>
//! hardware_probe <shim|vector|pcan> <channel> <device-id> <controller> <bitrate> <seconds> [--tx [--arm-tx]]
//! ```
//!
//! Without `--tx` the channel is opened listen-only. `--tx` opens it for
//! transmission (this needs exclusive configuration rights on the channel and
//! puts the controller in normal, acknowledging mode). It still starts
//! disarmed: a single test frame (ID 0x123, DE AD BE EF) is only sent with the
//! additional, explicit `--arm-tx`; otherwise the refusal is demonstrated.

use std::{
    env, fs, thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    time::ClockDomainId,
    SourceId,
};
use canexus_hardware::{locate_shim, status, Adapter, Error, OpenMode, Poll, Timing, Vendor};

fn describe(error: &Error) -> String {
    match error {
        Error::Driver(code) => match status::describe(*code) {
            Some(text) => format!("{text} (status {code:#x})"),
            None => format!("vendor driver status {code}"),
        },
        Error::DriverNotFound => {
            "Vector driver library vxlapi64.dll not found: install the Vector driver / XL Driver Library".into()
        }
        other => format!("{other:?}"),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    let transmit = take_flag(&mut args, "--tx");
    let arm = take_flag(&mut args, "--arm-tx");
    if (args.len() != 1 && args.len() != 6) || (arm && !transmit) {
        return Err("usage: hardware_probe <trusted-shim|vector|pcan> \
                    [channel device-id controller bitrate seconds [--tx [--arm-tx]]]"
            .into());
    }
    let adapter = match args[0].as_str() {
        // SAFETY: loads the installed Vector driver library (see the
        // documentation of `load_vector_driver` for the lookup order).
        "vector" => unsafe { Adapter::load_vector_driver() }.map_err(|error| describe(&error))?,
        other => {
            let path = match other {
                "pcan" => {
                    locate_shim(Vendor::Pcan).ok_or("PCAN shim not found (CANEXUS_PCAN_SHIM)")?
                }
                other => fs::canonicalize(other)?,
            };
            // SAFETY: the operator explicitly supplies a trusted CANexus ABI library.
            unsafe { Adapter::load(&path) }.map_err(|error| format!("{error:?}"))?
        }
    };
    let devices = adapter.discover().map_err(|error| describe(&error))?;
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
    let mode = if transmit {
        OpenMode::Transmit
    } else {
        OpenMode::ListenOnly
    };
    let mut port = adapter
        .open_with_mode(
            device,
            timing,
            mode,
            SourceId::new(1),
            ChannelId::new(1),
            ClockDomainId::new(1),
        )
        .map_err(|error| describe(&error))?;
    println!("opened {mode:?}: {:?}", port.caps());
    if port.caps().shared_without_init {
        println!("note: channel is configured by another application; timing was not applied");
    }
    if transmit {
        let frame = CanFrame::new(
            CanId::standard(0x123).ok_or("id")?,
            CanFrameFlags::CLASSIC,
            4,
            &[0xde, 0xad, 0xbe, 0xef],
        )
        .map_err(|error| format!("{error:?}"))?;
        match port.transmit(&frame) {
            Err(Error::TxDisarmed) => println!("transmit refused: disarmed (pass --arm-tx)"),
            other => return Err(format!("unexpected pre-arm result {other:?}").into()),
        }
        if arm {
            port.arm_tx().map_err(|error| describe(&error))?;
            println!("armed; sending one frame: {:?}", port.transmit(&frame));
        }
    }
    let start = Instant::now();
    while start.elapsed() < duration {
        match port.poll().map_err(|error| describe(&error))? {
            Poll::Empty => thread::sleep(Duration::from_millis(1)),
            event => println!("{event:?}"),
        }
    }
    port.close().map_err(|error| describe(&error))?;
    Ok(())
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|arg| arg != flag);
    args.len() != before
}
