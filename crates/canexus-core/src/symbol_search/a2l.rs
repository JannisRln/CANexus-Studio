//! A2L (ASAM MCD-2 MC) display text and ECU identity, parsed with `a2lfile`.
//!
//! Only long identifiers and the `MOD_PAR` EPK are extracted. A2L addresses
//! are never a binding source: symbols are always resolved from the ELF.

use std::path::Path;

use a2lfile::A2lObjectName;

/// Largest accepted A2L file (including resolved `/include` files are not
/// counted separately; the parser reads them itself).
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;
const MAX_NAME: usize = 512;
const MAX_DESCRIPTION: usize = 4096;

/// EPK declared in `MOD_PAR` (`ADDR_EPK` and `EPK`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Epk {
    /// First `ADDR_EPK` address, if declared.
    pub address: Option<u32>,
    /// The `EPK` string, if declared.
    pub text: Option<String>,
}

/// Facts the Studio takes from one A2L file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A2l {
    /// Identifier and long identifier of every MEASUREMENT, CHARACTERISTIC
    /// and AXIS_PTS of every module, in module order.
    pub descriptions: Vec<(String, String)>,
    /// EPK of the first module that declares one.
    pub epk: Option<Epk>,
}

/// Loads an A2L file. The parser detects UTF-8/16/32 and ISO 8859-1 and
/// resolves `/include` relative to the file. Parsing is lenient: warnings
/// are ignored, structural errors fail the whole file.
pub fn load(path: &Path) -> Result<A2l, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_BYTES {
        return Err(format!("A2L exceeds {} MiB", MAX_BYTES >> 20));
    }
    let (file, _warnings) = a2lfile::load(path, None, false).map_err(|e| e.to_string())?;
    extract(&file)
}

/// Parses A2L text. `/include` directives are resolved against the process
/// directory, so use [`load`] for files.
pub fn parse(text: &str) -> Result<A2l, String> {
    if text.len() as u64 > MAX_BYTES {
        return Err(format!("A2L exceeds {} MiB", MAX_BYTES >> 20));
    }
    let (file, _warnings) =
        a2lfile::load_from_string(text, None, false).map_err(|e| e.to_string())?;
    extract(&file)
}

fn extract(file: &a2lfile::A2lFile) -> Result<A2l, String> {
    let mut result = A2l::default();
    for module in &file.project.module {
        let entries = module
            .measurement
            .iter()
            .map(|m| (m.get_name(), m.long_identifier.as_str()))
            .chain(
                module
                    .characteristic
                    .iter()
                    .map(|c| (c.get_name(), c.long_identifier.as_str())),
            )
            .chain(
                module
                    .axis_pts
                    .iter()
                    .map(|a| (a.get_name(), a.long_identifier.as_str())),
            );
        for (name, description) in entries {
            if result.descriptions.len() >= MAX_ENTRIES {
                return Err("A2L entry limit exceeded".into());
            }
            if name.len() > MAX_NAME || description.len() > MAX_DESCRIPTION {
                return Err(format!("A2L name or description too long: {name:.64}"));
            }
            result
                .descriptions
                .push((name.to_owned(), description.to_owned()));
        }
        if result.epk.is_none() {
            if let Some(mod_par) = &module.mod_par {
                let address = mod_par.addr_epk.first().map(|a| a.address);
                let text = mod_par.epk.as_ref().map(|e| e.identifier.clone());
                if address.is_some() || text.is_some() {
                    result.epk = Some(Epk { address, text });
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODULE: &str = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin MOD_PAR ""
      ADDR_EPK 0x80800228
      EPK "54/1/DEMO//V01///"
    /end MOD_PAR
    /* /begin MEASUREMENT fake "no" */
    /begin MEASUREMENT Engine.rpm "Drehzahl \"Soll\" // Δ" UWORD NO_COMPU_METHOD 0 0 0 8000
    /end MEASUREMENT
    /begin CHARACTERISTIC power "power max" VALUE 0x1000 RL 0 NO_COMPU_METHOD 0 100
    /end CHARACTERISTIC
  /end MODULE
/end PROJECT
"#;

    #[test]
    fn descriptions_and_epk_come_from_the_parsed_module() {
        let a2l = parse(MODULE).unwrap();
        assert_eq!(
            a2l.descriptions,
            vec![
                ("Engine.rpm".into(), "Drehzahl \"Soll\" // Δ".into()),
                ("power".into(), "power max".into()),
            ]
        );
        assert_eq!(
            a2l.epk,
            Some(Epk {
                address: Some(0x8080_0228),
                text: Some("54/1/DEMO//V01///".into()),
            })
        );
    }

    #[test]
    fn malformed_input_returns_no_partial_catalog() {
        for text in [
            "",
            "/begin PROJECT p \"\"",
            "ASAP2_VERSION 1 71\n/begin PROJECT p \"\" /begin MODULE m \"\" /end PROJECT",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn latin1_files_are_decoded() {
        let dir = std::env::temp_dir().join(format!("canexus-a2l-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("latin1.a2l");
        let text = MODULE.replace("Drehzahl \\\"Soll\\\" // Δ", "Drehzahl f\u{fc}r Motor");
        let bytes: Vec<u8> = text.chars().map(|c| c as u32 as u8).collect();
        std::fs::write(&path, bytes).unwrap();
        let a2l = load(&path).unwrap();
        assert_eq!(a2l.descriptions[0].1, "Drehzahl f\u{fc}r Motor");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
