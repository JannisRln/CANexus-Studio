//! Versioned, fixed-record companion for CAN controller state and error events.
//! Data frame files remain ordinary PCAPNG or MDF4. No synthetic data frames
//! are generated for these observations.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::Duration,
};

use crate::{
    can::bus_event::{CanBusEvent, CanBusState, CanErrorKind},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::BatchBudget,
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

/// Sealed bus event companion filename.
pub const NAME: &str = "can-bus-events.cnxb";
/// Uncommitted bus event companion filename.
pub const PENDING: &str = "can-bus-events.cnxb.partial";
const MAGIC: &[u8; 8] = b"CNXBUS01";
const RECORD: usize = 64;
const BUFFER: usize = 8192;
/// Maximum queued observations, excluding the one being written.
pub const QUEUE: usize = 1024;

/// Typed event with original capture metadata.
pub type BusObservation = Observed<CanBusEvent>;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid CAN bus event companion",
    )
}

fn encode(event: BusObservation) -> [u8; RECORD] {
    let mut out = [0; RECORD];
    for (offset, value) in [
        (0, event.id.source.get()),
        (8, event.id.sequence),
        (16, event.timestamp.ticks),
        (24, event.timestamp.domain.get()),
        (32, event.timestamp.resolution.numerator_ns()),
        (40, event.timestamp.resolution.denominator()),
    ] {
        out[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }
    out[48..52].copy_from_slice(&event.channel.get().to_le_bytes());
    out[52] = match event.direction {
        EventDirection::Rx => 0,
        EventDirection::Tx => 1,
    };
    out[53] = match event.timestamp.origin {
        TimestampOrigin::Hardware => 0,
        TimestampOrigin::Host => 1,
        TimestampOrigin::Synthetic => 2,
        TimestampOrigin::Imported => 3,
    };
    out[54] = match event.timestamp.quality {
        TimestampQuality::Uncorrelated => 0,
        TimestampQuality::Estimated => 1,
        TimestampQuality::Synchronized => 2,
        TimestampQuality::Discontinuous => 3,
    };
    match event.value {
        CanBusEvent::ErrorFrame { kind } => {
            out[55] = 0;
            out[56] = match kind {
                CanErrorKind::Unspecified => 0,
                CanErrorKind::Bit => 1,
                CanErrorKind::Form => 2,
                CanErrorKind::Stuff => 3,
                CanErrorKind::Other => 4,
                CanErrorKind::Crc => 5,
                CanErrorKind::Ack => 6,
                CanErrorKind::Nack => 7,
                CanErrorKind::Overload => 8,
                CanErrorKind::Exception => 9,
                CanErrorKind::Unknown(code) => {
                    out[57] = code;
                    10
                }
            };
        }
        CanBusEvent::StateChange { state, tec, rec } => {
            out[55] = 1;
            out[56] = match state {
                CanBusState::ErrorActive => 0,
                CanBusState::ErrorWarning => 1,
                CanBusState::ErrorPassive => 2,
                CanBusState::BusOff => 3,
            };
            out[57] = tec;
            out[58] = rec;
        }
    }
    out
}

fn decode(data: [u8; RECORD]) -> io::Result<BusObservation> {
    if data[59..] != [0; 5] {
        return Err(invalid());
    }
    let u64_at =
        |offset| u64::from_le_bytes(data[offset..offset + 8].try_into().expect("fixed field"));
    let value = match data[55] {
        0 if data[58] == 0 && (data[56] == 10 || data[57] == 0) => {
            let kind = match data[56] {
                0 => CanErrorKind::Unspecified,
                1 => CanErrorKind::Bit,
                2 => CanErrorKind::Form,
                3 => CanErrorKind::Stuff,
                4 => CanErrorKind::Other,
                5 => CanErrorKind::Crc,
                6 => CanErrorKind::Ack,
                7 => CanErrorKind::Nack,
                8 => CanErrorKind::Overload,
                9 => CanErrorKind::Exception,
                10 => CanErrorKind::Unknown(data[57]),
                _ => return Err(invalid()),
            };
            CanBusEvent::ErrorFrame { kind }
        }
        1 => CanBusEvent::StateChange {
            state: match data[56] {
                0 => CanBusState::ErrorActive,
                1 => CanBusState::ErrorWarning,
                2 => CanBusState::ErrorPassive,
                3 => CanBusState::BusOff,
                _ => return Err(invalid()),
            },
            tec: data[57],
            rec: data[58],
        },
        _ => return Err(invalid()),
    };
    Ok(Observed {
        id: RawEventId {
            source: SourceId::new(u64_at(0)),
            sequence: u64_at(8),
        },
        channel: ChannelId::new(u32::from_le_bytes(
            data[48..52].try_into().expect("fixed field"),
        )),
        timestamp: EventTimestamp::new(
            u64_at(16),
            ClockDomainId::new(u64_at(24)),
            TimestampResolution::new(u64_at(32), u64_at(40)).ok_or_else(invalid)?,
            match data[53] {
                0 => TimestampOrigin::Hardware,
                1 => TimestampOrigin::Host,
                2 => TimestampOrigin::Synthetic,
                3 => TimestampOrigin::Imported,
                _ => return Err(invalid()),
            },
            match data[54] {
                0 => TimestampQuality::Uncorrelated,
                1 => TimestampQuality::Estimated,
                2 => TimestampQuality::Synchronized,
                3 => TimestampQuality::Discontinuous,
                _ => return Err(invalid()),
            },
        ),
        direction: match data[52] {
            0 => EventDirection::Rx,
            1 => EventDirection::Tx,
            _ => return Err(invalid()),
        },
        value,
    })
}

/// Streaming reader with a bounded buffer. Opening validates file type,
/// format and exact record count. Every record is validated as it is read.
pub struct BusEventReader {
    input: BufReader<File>,
    remaining: u64,
    failed: bool,
}

impl BusEventReader {
    /// Opens a sealed or explicitly selected pending companion.
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, false)
    }

    /// Opens the pending companion of an interrupted recording, which may end
    /// within a record. That one is left out.
    pub fn open_unfinished(path: &Path) -> io::Result<Self> {
        Self::open_with(path, true)
    }

    fn open_with(path: &Path, unfinished: bool) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_file() {
            return Err(invalid());
        }
        let bytes = meta
            .len()
            .checked_sub(MAGIC.len() as u64)
            .ok_or_else(invalid)?;
        if bytes % RECORD as u64 != 0 && !unfinished {
            return Err(invalid());
        }
        let mut input = BufReader::with_capacity(BUFFER, File::open(path)?);
        let mut magic = [0; 8];
        input.read_exact(&mut magic)?;
        if &magic != MAGIC {
            return Err(invalid());
        }
        Ok(Self {
            input,
            remaining: bytes / RECORD as u64,
            failed: false,
        })
    }

    /// Number of unread records.
    #[must_use]
    pub const fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Reads and validates the next observation.
    /// After an I/O or decoding failure, this reader cannot resume.
    pub fn next_event(&mut self) -> io::Result<Option<BusObservation>> {
        if self.failed {
            return Err(invalid());
        }
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut data = [0; RECORD];
        match self.input.read_exact(&mut data).and_then(|()| decode(data)) {
            Ok(event) => {
                self.remaining -= 1;
                Ok(Some(event))
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
}

/// Opens the sealed companion if present, rejecting pending artifacts.
fn open_companion(directory: &Path) -> io::Result<Option<BusEventReader>> {
    match fs::symlink_metadata(directory.join(PENDING)) {
        Ok(_) => return Err(invalid()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match BusEventReader::open(&directory.join(NAME)) {
        Ok(reader) => Ok(Some(reader)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Checks the header and record count without scanning the payload.
/// Used for fast indexed opening; individual records remain validated on read.
pub(crate) fn companion_count(directory: &Path) -> io::Result<Option<u64>> {
    Ok(open_companion(directory)?.map(|reader| reader.remaining()))
}

/// Validates every record in an inactive run with bounded memory.
/// Unlike the fast inventory check, this detects malformed same-size records.
pub(crate) fn inspect_companion_count(
    directory: &Path,
    cancel: &AtomicBool,
) -> io::Result<Option<u64>> {
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "inspection cancelled",
            ))
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let Some(mut reader) = open_companion(directory)? else {
        return Ok(None);
    };
    let count = reader.remaining();
    while reader.remaining() != 0 {
        check_cancel()?;
        let _ = reader.next_event()?;
    }
    check_cancel()?;
    Ok(Some(count))
}

/// Bounded asynchronous sink for typed events. The producer never performs
/// file I/O. A rejected event must prevent run-completion publication.
pub struct BusEventRecorder {
    sender: Option<SyncSender<BusObservation>>,
    result: Receiver<io::Result<u64>>,
}

impl BusEventRecorder {
    /// Creates a new companion in an already-created recording directory.
    /// The fixed queue and encoder buffer are charged to the recorder budget.
    pub fn start(directory: &Path, budget: &BatchBudget) -> io::Result<Self> {
        let reservation = budget
            .try_reserve_bytes(BUFFER + (QUEUE + 1) * std::mem::size_of::<BusObservation>())
            .ok_or_else(|| io::Error::other("bus event recorder budget exhausted"))?;
        let pending = directory.join(PENDING);
        let sealed = directory.join(NAME);
        let mut output = BufWriter::with_capacity(
            BUFFER,
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?,
        );
        output.write_all(MAGIC)?;
        output.flush()?;
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let (done, result) = mpsc::channel();
        thread::Builder::new()
            .name("can-bus-event-recorder".into())
            .spawn(move || {
                let _reservation = reservation;
                let outcome = (|| {
                    let mut count = 0_u64;
                    while let Ok(first) = receiver.recv() {
                        for event in std::iter::once(first).chain(receiver.try_iter()) {
                            output.write_all(&encode(event))?;
                            count = count.checked_add(1).ok_or_else(invalid)?;
                        }
                        // An interrupted recording keeps what was seen so far.
                        output.flush()?;
                    }
                    output.get_ref().sync_all()?;
                    drop(output);
                    fs::hard_link(&pending, sealed)?;
                    fs::remove_file(pending)?;
                    Ok(count)
                })();
                let _ = done.send(outcome);
            })?;
        Ok(Self {
            sender: Some(sender),
            result,
        })
    }

    /// Offers an event without waiting. False means full or disconnected.
    #[must_use]
    pub fn try_submit(&self, event: BusObservation) -> bool {
        self.sender
            .as_ref()
            .is_some_and(|sender| sender.try_send(event).is_ok())
    }

    /// Fences the queue and waits for durable sealing with a bounded timeout.
    pub fn finish(mut self, timeout: Duration) -> io::Result<u64> {
        drop(self.sender.take());
        self.result
            .recv_timeout(timeout)
            .map_err(|error| io::Error::other(format!("bus event worker: {error}")))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_events_roundtrip_without_losing_metadata() {
        let directory =
            std::env::temp_dir().join(format!("canexus-bus-events-{}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        let budget = BatchBudget::new(1_048_576);
        let recorder = BusEventRecorder::start(&directory, &budget).unwrap();
        let values = [
            CanBusEvent::ErrorFrame {
                kind: CanErrorKind::Unknown(255),
            },
            CanBusEvent::StateChange {
                state: CanBusState::BusOff,
                tec: 255,
                rec: 128,
            },
        ];
        let events = values.map(|value| Observed {
            id: RawEventId {
                source: SourceId::new(u64::MAX),
                sequence: 42,
            },
            channel: ChannelId::new(70_000),
            timestamp: EventTimestamp::new(
                123,
                ClockDomainId::new(u64::MAX - 1),
                TimestampResolution::new(125, 3).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Discontinuous,
            ),
            direction: EventDirection::Rx,
            value,
        });
        for event in events {
            assert!(recorder.try_submit(event));
        }
        assert!(companion_count(&directory).is_err());
        // An interruption may leave a part of the next record.
        let start = std::time::Instant::now();
        let written = loop {
            let bytes = fs::read(directory.join(PENDING)).unwrap();
            if bytes.len() == MAGIC.len() + 2 * RECORD {
                break bytes;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "not written");
            thread::sleep(Duration::from_millis(5));
        };
        let cut = directory.join("cut");
        fs::write(&cut, &written[..written.len() - 1]).unwrap();
        assert!(BusEventReader::open(&cut).is_err());
        let mut reader = BusEventReader::open_unfinished(&cut).unwrap();
        assert_eq!(reader.next_event().unwrap(), Some(events[0]));
        assert_eq!(reader.next_event().unwrap(), None);
        drop(reader);
        fs::remove_file(cut).unwrap();
        assert_eq!(recorder.finish(Duration::from_secs(5)).unwrap(), 2);
        assert_eq!(companion_count(&directory).unwrap(), Some(2));
        let mut reader = BusEventReader::open(&directory.join(NAME)).unwrap();
        for event in events {
            assert_eq!(reader.next_event().unwrap(), Some(event));
        }
        assert_eq!(reader.next_event().unwrap(), None);
        drop(reader);

        let cancel = AtomicBool::new(false);
        assert_eq!(
            inspect_companion_count(&directory, &cancel).unwrap(),
            Some(2)
        );
        // Both explicit recovery inventories must reject same-size corruption.
        // An event-only run has no native data segments.
        let pcapng_marker = directory.join("recording.complete");
        let mdf4_marker = directory.join("mdf4-recording.complete");
        let counts = "segments=0\nrecorded=0\nfiltered=0\nbytes=0\nbus_events=2\n";
        fs::write(&pcapng_marker, format!("canexus-recording-v2\n{counts}")).unwrap();
        assert_eq!(
            super::super::recovery::inspect_run(&directory, &cancel)
                .unwrap()
                .state,
            super::super::recovery::RunState::Committed
        );

        let path = directory.join(NAME);
        let mut bytes = fs::read(&path).unwrap();
        // Keep the header and record count intact, but corrupt a reserved byte.
        bytes[MAGIC.len() + 59] = 1;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(companion_count(&directory).unwrap(), Some(2));
        assert_eq!(
            super::super::recovery::inspect_run(&directory, &cancel)
                .unwrap()
                .state,
            super::super::recovery::RunState::Inconsistent
        );
        fs::remove_file(pcapng_marker).unwrap();
        fs::write(&mdf4_marker, format!("canexus-mdf4-recording-v4\n{counts}")).unwrap();
        assert_eq!(
            super::super::mdf4::inventory::inspect_run(&directory, &cancel)
                .unwrap()
                .state,
            super::super::mdf4::inventory::RunState::Inconsistent
        );
        bytes[MAGIC.len() + 59] = 0;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            super::super::mdf4::inventory::inspect_run(&directory, &cancel)
                .unwrap()
                .state,
            super::super::mdf4::inventory::RunState::Committed
        );
        fs::remove_file(mdf4_marker).unwrap();
        bytes[MAGIC.len() + 59] = 1;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            inspect_companion_count(&directory, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        let mut reader = BusEventReader::open(&path).unwrap();
        assert_eq!(
            reader.next_event().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // A retry must not consume the valid second record after the corrupt one.
        assert_eq!(
            reader.next_event().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(reader.remaining(), 2);
        drop(reader);

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            inspect_companion_count(&directory, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );

        OpenOptions::new()
            .append(true)
            .open(directory.join(NAME))
            .unwrap()
            .write_all(&[0])
            .unwrap();
        assert!(companion_count(&directory).is_err());
        fs::remove_dir_all(&directory).unwrap();
    }
}
