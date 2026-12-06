//! Linux VN1600 discovery and explicit experimental boot-info diagnostic.

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{env, fs, path::PathBuf};

    use canexus_hardware::vn1600::{discover, usb::probe_boot_info};

    let args: Vec<_> = env::args().skip(1).collect();
    let devices = discover().map_err(|error| format!("{error:?}"))?;
    if args.is_empty() {
        for device in devices {
            println!("{device:#?}");
        }
        return Ok(());
    }
    if args.len() != 5 || args[0] != "--bench-boot-info" {
        return Err(
            "usage: vn1600_probe [--bench-boot-info <libusb-path> <bus> <address> <output-file>]"
                .into(),
        );
    }
    let bus = args[2].parse::<u8>()?;
    let address = args[3].parse::<u8>()?;
    let selected = devices
        .iter()
        .find(|device| device.bus == bus && device.address == address)
        .ok_or("selected USB device not found")?;
    let library = fs::canonicalize(PathBuf::from(&args[1]))?;
    // SAFETY: this explicit bench-only command requires the operator to trust
    // the library and isolate the device from production vehicle networks.
    let response =
        unsafe { probe_boot_info(&library, selected) }.map_err(|error| format!("{error:?}"))?;
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&args[4])?;
    file.write_all(&response)?;
    println!("Saved {} validated response bytes.", response.len());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("The VN1600 USB diagnostic is available on Linux.");
    std::process::exit(1);
}
