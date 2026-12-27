//! Files with frames and sequences for an Interactive Generator: its own
//! exported file and the send list of the Transmit widget (REQ-TX-021).
//! Reading a file starts nothing.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::{
    generator_sequence::{OnTimeout, SequenceConfig, StepConfig},
    interactive_generator::{dlc, GeneratorConfig, MessageConfig, SendMode, FORMAT},
    new_workspace_id,
};

const SEND_LIST: &str = "canexus-send-list";
/// Largest send list the Transmit widget writes.
pub const MAX_IMPORT_BYTES: usize = 4 * 1024 * 1024;

/// Content of a file, with a line for each sequence that was left out.
#[derive(Debug, PartialEq)]
pub struct Imported {
    pub config: GeneratorConfig,
    pub skipped: Vec<String>,
}

#[derive(Deserialize)]
struct Header {
    format: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendList {
    #[serde(rename = "format")]
    _format: String,
    version: u32,
    #[serde(default)]
    row: Vec<Row>,
    /// Decoded one by one, so that one of them cannot spoil the others.
    #[serde(default)]
    sequence: Vec<toml::Value>,
}

#[derive(Deserialize)]
struct Row {
    name: String,
    enabled: bool,
    #[serde(flatten)]
    frame: Frame,
    mode: SendMode,
    period_ms: u64,
    delay_ms: u64,
    repetitions: u32,
}

#[derive(Deserialize)]
struct Frame {
    channel: u32,
    id: String,
    ext: bool,
    fd: bool,
    brs: bool,
    remote: bool,
    dlc: Option<u8>,
    data: String,
}

#[derive(Deserialize)]
struct Sequence {
    name: String,
    #[serde(default)]
    step: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Step {
    Send {
        row: Option<String>,
        name: Option<String>,
        #[serde(flatten)]
        frame: Option<Frame>,
    },
    Wait {
        ms: u64,
    },
    WaitFor(WaitFor),
    Goto {
        target: usize,
        count: u32,
    },
    Stop,
}

#[derive(Deserialize)]
struct WaitFor {
    condition: String,
    channel: Option<u32>,
    id: Option<String>,
    #[serde(default)]
    ext: bool,
    #[serde(default)]
    data: String,
    #[serde(default)]
    mask: String,
    direction: Option<String>,
    timeout_ms: u64,
    on_timeout: String,
    timeout_target: Option<usize>,
    timeout_retries: Option<u32>,
}

impl GeneratorConfig {
    /// Reads an exported generator or a send list, whichever `text` is.
    ///
    /// A send list names channels by number; `channels` holds the logical
    /// channels in that order. It stores DBC rows as plain frames. A row that
    /// cannot be read refuses the file; a sequence that needs something the
    /// generator does not have is left out and reported.
    pub fn import(text: &str, channels: &[&str]) -> Result<Imported, String> {
        if text.len() > MAX_IMPORT_BYTES {
            return Err("the file is larger than 4 MiB".into());
        }
        let header: Header = toml::from_str(text)
            .map_err(|_| "this is neither a generator file nor a send list".to_owned())?;
        match header.format.as_str() {
            FORMAT => Ok(Imported {
                config: Self::decode(text)?,
                skipped: Vec::new(),
            }),
            SEND_LIST => send_list(text, channels),
            other => Err(format!("unknown file format \"{other}\"")),
        }
    }
}

fn send_list(text: &str, channels: &[&str]) -> Result<Imported, String> {
    let list: SendList = toml::from_str(text).map_err(|error| error.to_string())?;
    if list.version != 1 {
        return Err(format!("send list version {} is not known", list.version));
    }
    let mut config = GeneratorConfig::default();
    let mut rows = BTreeMap::new();
    for row in list.row {
        let name = row.name.clone();
        let mut message =
            message(&row.name, &row.frame, channels).map_err(|e| format!("Row \"{name}\": {e}"))?;
        message.enabled = row.enabled;
        message.mode = row.mode;
        message.period_ms = row.period_ms;
        message.delay_ms = row.delay_ms;
        message.repetitions = row.repetitions;
        if rows.insert(name.clone(), message.id.clone()).is_some() {
            return Err(format!("Row name \"{name}\" is used twice"));
        }
        config.messages.push(message);
    }
    config.validate()?;
    let mut skipped = Vec::new();
    for (index, value) in list.sequence.into_iter().enumerate() {
        let name = value.get("name").and_then(toml::Value::as_str);
        let name = name.map_or_else(|| (index + 1).to_string(), |name| format!("\"{name}\""));
        match sequence(value, &rows, channels) {
            Ok((sequence, inline)) => {
                config.messages.extend(inline);
                config.sequences.push(sequence);
            }
            Err(error) => skipped.push(format!("Sequence {name}: {error}")),
        }
    }
    config.validate()?;
    Ok(Imported { config, skipped })
}

fn message(name: &str, frame: &Frame, channels: &[&str]) -> Result<MessageConfig, String> {
    let bytes = frame.data.split_whitespace().map(|byte| {
        let digits = byte.len() == 2 && byte.bytes().all(|b| b.is_ascii_hexdigit());
        digits.then(|| u8::from_str_radix(byte, 16).ok()).flatten()
    });
    let payload: Vec<u8> = bytes.collect::<Option<_>>().ok_or("invalid data bytes")?;
    if frame.remote {
        return Err("remote frames cannot be sent".into());
    }
    let dlc = dlc(payload.len(), frame.fd).ok_or("invalid number of data bytes")?;
    if frame.dlc.is_some_and(|value| value != dlc) {
        return Err("DLC and data bytes do not match".into());
    }
    let message = MessageConfig {
        id: new_workspace_id()?,
        name: name.to_owned(),
        group: None,
        enabled: false,
        channel: channel(frame.channel, channels)?,
        can_id: can_id(&frame.id)?,
        extended: frame.ext,
        fd: frame.fd,
        brs: frame.brs,
        payload,
        mode: SendMode::OneShot,
        period_ms: 100,
        delay_ms: 0,
        repetitions: 0,
        dbc: None,
        waveform: None,
        requested_pgn: None,
    };
    message.validate()?;
    Ok(message)
}

fn channel(index: u32, channels: &[&str]) -> Result<String, String> {
    usize::try_from(index)
        .ok()
        .and_then(|index| channels.get(index))
        .map(|name| (*name).to_owned())
        .ok_or_else(|| format!("the project has no channel CAN {}", u64::from(index) + 1))
}

fn can_id(text: &str) -> Result<u32, String> {
    u32::from_str_radix(text.trim(), 16).map_err(|_| format!("invalid CAN ID \"{text}\""))
}

/// The sequence, and new rows for frames it held itself.
fn sequence(
    value: toml::Value,
    rows: &BTreeMap<String, String>,
    channels: &[&str],
) -> Result<(SequenceConfig, Vec<MessageConfig>), String> {
    let source: Sequence = value.try_into().map_err(|error| error.to_string())?;
    let mut inline = Vec::new();
    let mut steps = Vec::with_capacity(source.step.len());
    for (index, step) in source.step.into_iter().enumerate() {
        let step = match step {
            Step::Send { row: Some(row), .. } => rows
                .get(&row)
                .map(|id| StepConfig::Send {
                    message: id.clone(),
                })
                .ok_or_else(|| format!("row \"{row}\" is missing")),
            Step::Send { name, frame, .. } => frame
                .ok_or_else(|| "no frame is chosen".to_owned())
                .and_then(|frame| message(name.as_deref().unwrap_or("Frame"), &frame, channels))
                .map(|message| {
                    let id = message.id.clone();
                    inline.push(message);
                    StepConfig::Send { message: id }
                }),
            Step::Wait { ms } => Ok(StepConfig::Wait { ms }),
            Step::WaitFor(wait) => wait_for(&wait, channels),
            Step::Goto { target, count } => Ok(StepConfig::Jump {
                step: target,
                times: count,
            }),
            Step::Stop => Ok(StepConfig::End),
        };
        steps.push(step.map_err(|error| format!("step {}: {error}", index + 1))?);
    }
    let sequence = SequenceConfig {
        id: new_workspace_id()?,
        name: source.name,
        steps,
    };
    sequence.validate()?;
    Ok((sequence, inline))
}

fn wait_for(wait: &WaitFor, channels: &[&str]) -> Result<StepConfig, String> {
    if wait.condition != "frame" {
        return Err("the file does not say which DBC message the signal belongs to".into());
    }
    if !wait.data.trim().is_empty() || !wait.mask.trim().is_empty() {
        return Err("waiting for data bytes is not supported".into());
    }
    if wait.direction.as_deref() != Some("rx") {
        return Err("only waiting for received frames is supported".into());
    }
    let index = wait
        .channel
        .ok_or("waiting on any channel is not supported")?;
    let on_timeout = match (wait.on_timeout.as_str(), wait.timeout_target) {
        ("fail", _) => OnTimeout::Fail,
        ("continue", _) => OnTimeout::Continue,
        ("goto", Some(step)) => OnTimeout::Jump {
            step,
            times: wait.timeout_retries.unwrap_or(1),
        },
        _ => return Err("unknown reaction to the timeout".into()),
    };
    Ok(StepConfig::WaitForFrame {
        channel: channel(index, channels)?,
        can_id: can_id(wait.id.as_deref().unwrap_or_default())?,
        extended: wait.ext,
        timeout_ms: wait.timeout_ms,
        on_timeout,
    })
}
