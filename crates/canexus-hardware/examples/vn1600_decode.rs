//! Decode a recorded VN1640A event-endpoint byte stream without opening hardware.

use std::{
    env,
    fs::File,
    io::{BufReader, Read},
};

use canexus_hardware::vn1600::protocol::{Decoder, Event};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = env::args_os()
        .nth(1)
        .ok_or("usage: vn1600_decode <event-stream.bin>")?;
    let mut input = BufReader::new(File::open(path)?);
    let mut decoder = Decoder::default();
    let mut buffer = [0; 16 * 1024];
    let mut frames = 0u64;
    let mut other = 0u64;
    loop {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        decoder
            .feed(&buffer[..count], |event, raw| match event {
                Event::Receive(frame) => {
                    frames = frames.saturating_add(1);
                    println!(
                        "RX ch={} id={:#x} extended={} format={:?} dlc={} brs={} rtr={} control={:#010x} data={:02x?}",
                        frame.channel,
                        frame.id().raw(),
                        frame.id().is_extended(),
                        frame.format(),
                        frame.dlc(),
                        frame.brs(),
                        frame.remote(),
                        frame.raw_control,
                        frame.data()
                    );
                }
                Event::Other { tag, channel } => {
                    other = other.saturating_add(1);
                    println!("EVENT tag={tag:#06x} ch={channel:?} bytes={}", raw.len());
                }
            })
            .map_err(|error| format!("{error:?}"))?;
    }
    decoder.finish().map_err(|error| format!("{error:?}"))?;
    eprintln!("Decoded {frames} RX records and {other} non-RX records.");
    Ok(())
}
