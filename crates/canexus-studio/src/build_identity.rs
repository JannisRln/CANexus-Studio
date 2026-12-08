//! Single embedded software identity for About, command-line queries and packaging.

pub const VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    ".",
    env!("CANEXUS_EMBEDDED_BUILD_NUMBER")
);
pub const BUILD_NUMBER: &str = env!("CANEXUS_EMBEDDED_BUILD_NUMBER");
pub const CHANNEL: &str = env!("CANEXUS_EMBEDDED_BUILD_CHANNEL");
pub const COMMIT: &str = env!("CANEXUS_EMBEDDED_BUILD_COMMIT");

pub fn json() -> serde_json::Value {
    serde_json::json!({
        "name": "CANexus Studio",
        "version": VERSION,
        "build": BUILD_NUMBER,
        "channel": CHANNEL,
        "commit": COMMIT,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "license": env!("CARGO_PKG_LICENSE"),
    })
}

pub fn details() -> String {
    format!(
        "CANexus Studio\nVersion: {VERSION}\nBuild channel: {CHANNEL}\nGit commit: {COMMIT}\nPlatform: {} / {}\nLicense: {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        env!("CARGO_PKG_LICENSE"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_identity_has_four_numeric_components() {
        let parts: Vec<_> = VERSION.split('.').collect();
        assert_eq!(parts.len(), 4);
        for part in &parts {
            assert_eq!(part.parse::<u64>().unwrap().to_string(), *part);
        }
        assert_eq!(parts[3], BUILD_NUMBER);
        assert_eq!(BUILD_NUMBER != "0", CHANNEL == "main-ci");
        assert_eq!(json()["version"], VERSION);
        assert!(details().contains(VERSION));
    }
}
