//! Embed the build identity in the binary, independently of its installation path.

use std::env;

fn main() {
    for name in [
        "CANEXUS_BUILD_NUMBER",
        "CANEXUS_BUILD_CHANNEL",
        "CANEXUS_BUILD_COMMIT",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let number = env::var("CANEXUS_BUILD_NUMBER").unwrap_or_else(|_| "0".into());
    let channel = env::var("CANEXUS_BUILD_CHANNEL").unwrap_or_else(|_| "local".into());
    let commit = env::var("CANEXUS_BUILD_COMMIT").unwrap_or_else(|_| "unknown".into());
    let parsed = number.parse::<u64>().expect("Invalid CANEXUS_BUILD_NUMBER");
    assert_eq!(
        parsed.to_string(),
        number,
        "Build number must be canonical decimal"
    );
    assert!(
        matches!(channel.as_str(), "main-ci" | "validation" | "local"),
        "Invalid CANEXUS_BUILD_CHANNEL"
    );
    assert_eq!(
        parsed > 0,
        channel == "main-ci",
        "Only main CI builds have a positive build number"
    );
    assert!(
        (channel == "local" && commit == "unknown")
            || (commit.len() == 40
                && commit
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
        "Invalid CANEXUS_BUILD_COMMIT"
    );
    #[cfg(windows)]
    embed_windows_resources(&number);
    println!("cargo:rustc-env=CANEXUS_EMBEDDED_BUILD_NUMBER={number}");
    println!("cargo:rustc-env=CANEXUS_EMBEDDED_BUILD_CHANNEL={channel}");
    println!("cargo:rustc-env=CANEXUS_EMBEDDED_BUILD_COMMIT={commit}");
}

/// Explorer, the taskbar and shortcuts read the icon and name from the executable.
#[cfg(windows)]
fn embed_windows_resources(number: &str) {
    const ICON: &str = "assets/icon/canexus-studio.ico";
    println!("cargo:rerun-if-changed={ICON}");
    let version = format!("{}.{number}", env!("CARGO_PKG_VERSION"));
    winresource::WindowsResource::new()
        .set_icon(ICON)
        .set("ProductName", "CANexus Studio")
        .set("FileDescription", "CANexus Studio")
        .set("FileVersion", &version)
        .set("ProductVersion", &version)
        .compile()
        .expect("Cannot embed the Windows application icon");
}
