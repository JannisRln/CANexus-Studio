//! A2L (ASAM MCD-2 MC) display text and ECU identity, parsed with `a2lfile`.
//!
//! Only long identifiers, the `MOD_PAR` EPK and the XCP event channels
//! (`IF_DATA XCP` › `EVENT`, read through the file's A2ML) are extracted.
//! A2L addresses are never a binding source: symbols are always resolved
//! from the ELF.

use std::path::Path;

use a2lfile::{A2lObjectName, GenericIfData};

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

/// Most event channels taken from one A2L file.
pub const MAX_EVENTS: usize = 256;

/// One XCP event channel (`IF_DATA XCP` › `EVENT`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
    /// `EVENT_CHANNEL_NUMBER`.
    pub number: u16,
    /// `EVENT_CHANNEL_NAME`.
    pub name: String,
    /// `EVENT_CHANNEL_SHORT_NAME`, if declared.
    pub short_name: Option<String>,
    /// Cycle as (`EVENT_CHANNEL_TIME_CYCLE`, `EVENT_CHANNEL_TIME_UNIT`);
    /// a cycle of 0 means the event is not cyclic.
    pub cycle: Option<(u8, u8)>,
}

impl Event {
    /// Cycle period in nanoseconds, for cyclic events with a known unit
    /// (XCP time unit codes 0 = 1 ns … 9 = 1 s).
    #[must_use]
    pub fn period_ns(&self) -> Option<u64> {
        let (cycle, unit) = self.cycle?;
        (cycle != 0 && unit <= 9).then(|| u64::from(cycle) * 10_u64.pow(u32::from(unit)))
    }
}

/// Facts the Studio takes from one A2L file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct A2l {
    /// Identifier and long identifier of every MEASUREMENT, CHARACTERISTIC
    /// and AXIS_PTS of every module, in module order.
    pub descriptions: Vec<(String, String)>,
    /// EPK of the first module that declares one.
    pub epk: Option<Epk>,
    /// XCP event channels of every module, unique by number, in file order.
    pub events: Vec<Event>,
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
        for if_data in &module.if_data {
            if let Some(items) = &if_data.ifdata_items {
                collect_events(items, &mut result.events)?;
            }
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

/// A scalar leaf of a generic IF_DATA item, in declaration order.
enum Leaf<'a> {
    Text(&'a str),
    Number(i64),
    Enum,
}

fn leaves<'a>(data: &'a GenericIfData, out: &mut Vec<Leaf<'a>>) {
    match data {
        GenericIfData::Char(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Int(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Long(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::Int64(_, (v, _)) => out.push(Leaf::Number(*v)),
        GenericIfData::UChar(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::UInt(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::ULong(_, (v, _)) => out.push(Leaf::Number((*v).into())),
        GenericIfData::UInt64(_, (v, _)) => {
            out.push(Leaf::Number(i64::try_from(*v).unwrap_or(-1)));
        }
        GenericIfData::String(_, text) => out.push(Leaf::Text(text)),
        GenericIfData::EnumItem(..) => out.push(Leaf::Enum),
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Block { items, .. } => {
            for item in items {
                leaves(item, out);
            }
        }
        // Optional tagged parts (e.g. COMPLEMENTARY_BYPASS_EVENT_CHANNEL)
        // follow the fixed fields and are not read.
        _ => {}
    }
}

/// Reads one EVENT: name, short name, number, type, MAX_DAQ_LIST, cycle,
/// unit, priority. Pre-1.3 layouts without a short name are accepted.
fn event(data: &GenericIfData) -> Option<Event> {
    let mut fields = Vec::new();
    leaves(data, &mut fields);
    let mut fields = fields.into_iter();
    let Some(Leaf::Text(name)) = fields.next() else {
        return None;
    };
    let (short_name, number) = match fields.next()? {
        Leaf::Text(short) => match fields.next()? {
            Leaf::Number(number) => (Some(short), number),
            _ => return None,
        },
        Leaf::Number(number) => (None, number),
        Leaf::Enum => return None,
    };
    let number = u16::try_from(number).ok()?;
    let rest: Vec<i64> = fields
        .skip_while(|leaf| !matches!(leaf, Leaf::Enum))
        .skip(1)
        .filter_map(|leaf| match leaf {
            Leaf::Number(value) => Some(value),
            _ => None,
        })
        .collect();
    // MAX_DAQ_LIST, TIME_CYCLE, TIME_UNIT.
    let cycle = match rest.as_slice() {
        [_, cycle, unit, ..] => Some((u8::try_from(*cycle).ok()?, u8::try_from(*unit).ok()?)),
        _ => None,
    };
    let text = |value: &str| {
        (!value.is_empty() && value.len() <= MAX_NAME && !value.chars().any(char::is_control))
            .then(|| value.to_owned())
    };
    Some(Event {
        number,
        name: text(name)?,
        short_name: short_name.and_then(text),
        cycle,
    })
}

/// Finds every `EVENT` block below a generic IF_DATA item.
fn collect_events(data: &GenericIfData, events: &mut Vec<Event>) -> Result<(), String> {
    match data {
        GenericIfData::TaggedStruct(tags) | GenericIfData::TaggedUnion(tags) => {
            let mut tagged: Vec<_> = tags.iter().collect();
            // HashMap order is arbitrary; keep the file order of items.
            tagged.sort_by_key(|(_, items)| items.first().map_or(0, |item| item.line));
            for (tag, items) in tagged {
                for item in items {
                    if tag == "EVENT" {
                        if let Some(event) = event(&item.data) {
                            if events.len() >= MAX_EVENTS {
                                return Err("A2L event limit exceeded".into());
                            }
                            if events.iter().all(|other| other.number != event.number) {
                                events.push(event);
                            }
                        }
                    } else {
                        collect_events(&item.data, events)?;
                    }
                }
            }
        }
        GenericIfData::Struct(_, _, items)
        | GenericIfData::Sequence(items)
        | GenericIfData::Array(items)
        | GenericIfData::Block { items, .. } => {
            for item in items {
                collect_events(item, events)?;
            }
        }
        _ => {}
    }
    Ok(())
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

    const XCP: &str = r#"ASAP2_VERSION 1 71
/begin PROJECT p ""
  /begin MODULE m ""
    /begin A2ML
      block "IF_DATA" taggedunion if_data {
        "XCP" struct {
          taggedstruct {
            block "DAQ" struct {
              enum { "STATIC" = 0, "DYNAMIC" = 1 };
              taggedstruct {
                (block "EVENT" struct {
                  char[101];
                  char[9];
                  uint;
                  enum { "DAQ" = 1, "STIM" = 2, "DAQ_STIM" = 3 };
                  uchar;
                  uchar;
                  uchar;
                  uchar;
                })*;
              };
            };
          };
        };
      };
    /end A2ML
    /begin IF_DATA XCP
      /begin DAQ
        DYNAMIC
        /begin EVENT
          "100ms time synchronous" "100_ms" 0 DAQ 1 100 6 5
        /end EVENT
        /begin EVENT
          "10ms time synchronous" "10_ms" 1 DAQ 1 10 6 4
        /end EVENT
        /begin EVENT
          "crank angle" "crank" 7 DAQ 1 0 0 3
        /end EVENT
      /end DAQ
    /end IF_DATA
  /end MODULE
/end PROJECT
"#;

    #[test]
    fn xcp_event_channels_come_from_if_data() {
        let a2l = parse(XCP).unwrap();
        let events: Vec<_> = a2l
            .events
            .iter()
            .map(|event| (event.number, event.name.as_str(), event.period_ns()))
            .collect();
        assert_eq!(
            events,
            [
                (0, "100ms time synchronous", Some(100_000_000)),
                (1, "10ms time synchronous", Some(10_000_000)),
                (7, "crank angle", None),
            ]
        );
        assert_eq!(a2l.events[0].short_name.as_deref(), Some("100_ms"));
    }

    /// Optional local check against a proprietary A2L; never committed.
    #[test]
    #[ignore = "needs CANEXUS_REAL_A2L"]
    fn real_a2l_event_channels() {
        let Ok(path) = std::env::var("CANEXUS_REAL_A2L") else {
            return;
        };
        let a2l = load(Path::new(&path)).unwrap();
        assert!(!a2l.events.is_empty());
        for event in &a2l.events {
            println!("{} {:?} {:?}", event.number, event.name, event.period_ns());
        }
    }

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
