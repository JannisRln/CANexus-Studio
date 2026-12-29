//! Values, new values and transfers of the arrays shown in XCP Array widgets.
//!
//! The state belongs to the variable, not to a widget, like the drafts of
//! [`super::calibration`]. An array is read once when its ECU starts to be
//! measured while a widget shows it, and again on request; a new value is
//! only written by an explicit command, and nothing is written again by
//! itself. [`super::measure`] exchanges the transfers with the capture worker
//! once per frame. A widget takes the state out of the store while it draws
//! ([`checkout`], [`checkin`]).

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use canexus_core::xcp::{calibration::PreparedBlock, scalar::RawValue};
use canexus_project::{
    xcp_conversions::Conversion,
    xcp_limits::{Limits, Unreadable},
};

use super::{
    calibration::error_name,
    history::{Change, History, Kind},
    limits, Selection,
};
use crate::send_engine::xcp::{
    BlockAction, BlockRequest, BlockState, Changes, Probe, Status, WriteState,
};

/// The blocks of a plan in their order, or why one cannot be used.
pub(super) type Facts = Arc<[(Selection, Result<PreparedBlock, String>)]>;

/// One ECU session that is measuring now.
#[derive(Clone, Debug)]
pub(super) struct Session {
    pub(super) ecu: String,
    pub(super) probe: Probe,
    pub(super) plan: u64,
    pub(super) blocks: Facts,
}

#[derive(Clone, Debug)]
struct Job {
    probe: Probe,
    block: u32,
    token: u64,
    /// The elements being written; `None` for a read.
    write: Option<Changes>,
}

/// What a widget asked for since the last exchange.
#[derive(Clone, Debug)]
enum Request {
    Read,
    Write(Changes),
}

/// Everything known about one array.
#[derive(Clone, Debug, Default)]
pub(super) struct Block {
    /// Shape and access from the firmware; kept while the ECU reconnects.
    pub(super) facts: Option<Result<PreparedBlock, String>>,
    /// The ECU is measured now, so the array can be transferred.
    pub(super) online: bool,
    /// The ECU is measured, with or without this array.
    pub(super) measured: bool,
    pub(super) values: Option<Arc<[RawValue]>>,
    /// First values read since the project was opened.
    pub(super) start: Option<Arc<[RawValue]>>,
    pub(super) read_at: Option<Instant>,
    /// Number of complete reads.
    pub(super) reads: u64,
    pub(super) drafts: BTreeMap<u32, RawValue>,
    /// Result of the last write of each element; dropped with its next edit.
    pub(super) results: BTreeMap<u32, WriteState>,
    /// Elements transferred and their number while a transfer runs.
    pub(super) progress: Option<(usize, usize)>,
    /// Why the last read failed.
    pub(super) problem: Option<String>,
    job: Option<Job>,
    request: Option<Request>,
    history: History<u32, RawValue>,
}

impl Block {
    pub(super) fn info(&self) -> Option<&PreparedBlock> {
        self.facts.as_ref()?.as_ref().ok()
    }

    /// Whether a transfer runs or is about to.
    pub(super) fn busy(&self) -> bool {
        self.job.is_some() || self.request.is_some()
    }

    pub(super) fn writing(&self) -> bool {
        matches!(&self.job, Some(job) if job.write.is_some())
            || matches!(self.request, Some(Request::Write(_)))
    }

    /// New value of an element, or the one the ECU holds.
    pub(super) fn shown(&self, index: u32) -> Option<RawValue> {
        self.drafts
            .get(&index)
            .copied()
            .or_else(|| self.value(index))
    }

    pub(super) fn value(&self, index: u32) -> Option<RawValue> {
        self.values.as_ref()?.get(index as usize).copied()
    }

    /// Reads the array again. Only an explicit request of a widget.
    pub(super) fn read(&mut self) {
        if self.online && !self.busy() {
            self.request = Some(Request::Read);
        }
    }

    /// Writes elements. Only an explicit command of the user may call this.
    pub(super) fn write(&mut self, changes: Vec<(u32, RawValue)>) {
        if self.online && !self.busy() && !changes.is_empty() {
            self.request = Some(Request::Write(changes.into()));
        }
    }

    /// Sets or, with `None`, discards new values as one step.
    pub(super) fn edit(&mut self, values: impl IntoIterator<Item = (u32, Option<RawValue>)>) {
        let mut changes = Vec::new();
        for (key, after) in values {
            // What the ECU holds already is no new value.
            let after = after.filter(|after| self.value(key) != Some(*after));
            let before = self.put(key, after);
            changes.push(Change { key, before, after });
        }
        self.history.record(Kind::Command, changes);
    }

    fn put(&mut self, index: u32, value: Option<RawValue>) -> Option<RawValue> {
        self.results.remove(&index);
        match value {
            Some(value) => self.drafts.insert(index, value),
            None => self.drafts.remove(&index),
        }
    }

    /// One step back or forward; returns the changed elements.
    pub(super) fn step_history(&mut self, redo: bool) -> Vec<u32> {
        let values = if redo {
            self.history.redo()
        } else {
            self.history.undo()
        };
        values
            .into_iter()
            .map(|(index, value)| {
                self.put(index, value);
                index
            })
            .collect()
    }

    pub(super) fn can_step(&self, redo: bool) -> bool {
        self.history.next(redo).is_some()
    }

    /// Takes over what the firmware says about the array.
    fn update_facts(&mut self, facts: &Result<PreparedBlock, String>) {
        let layout = |facts: &Result<PreparedBlock, String>| {
            facts
                .as_ref()
                .ok()
                .map(|block| (block.kind(), Arc::clone(block.dimensions())))
        };
        let changed = self
            .facts
            .as_ref()
            .is_some_and(|known| layout(known).is_some() && layout(known) != layout(facts));
        if changed && facts.is_ok() {
            // Values of another type or shape have no meaning any more.
            *self = Self {
                problem: (!self.drafts.is_empty())
                    .then(|| "The array changed in the firmware: new values were dropped".into()),
                ..Self::default()
            };
        }
        self.facts = Some(facts.clone());
    }

    fn finish(&mut self, job: &Job, state: BlockState) {
        self.progress = None;
        self.problem = None;
        match state {
            BlockState::Queued | BlockState::Running { .. } => {}
            BlockState::Read(values) => {
                if self.info().is_some_and(|info| info.len() == values.len()) {
                    self.start.get_or_insert_with(|| Arc::clone(&values));
                    self.values = Some(values);
                    self.read_at = Some(Instant::now());
                    self.reads += 1;
                }
            }
            BlockState::ReadRejected(code) => {
                self.problem = Some(format!(
                    "The ECU refused to read this array: {}",
                    error_name(code)
                ));
            }
            BlockState::NotRead(reason) => self.problem = Some(format!("Not read: {reason}")),
            BlockState::Written(results) => {
                let sent = job.write.as_deref().unwrap_or_default();
                self.finish_write(sent, &results, job.token);
            }
        }
    }

    fn finish_write(&mut self, sent: &[(u32, RawValue)], results: &[(u32, WriteState)], id: u64) {
        let mut values = self.values.as_deref().map(<[RawValue]>::to_vec);
        let mut steps = Vec::new();
        for (&(index, value), &(_, state)) in sent.iter().zip(results) {
            self.results.insert(index, state);
            let slot = values
                .as_mut()
                .and_then(|values| values.get_mut(index as usize));
            let before = slot.as_ref().map(|slot| **slot);
            let held = match state {
                WriteState::Verified => Some(value),
                WriteState::Differs(read) => Some(read),
                _ => None,
            };
            if let Some((slot, held)) = slot.zip(held) {
                *slot = held;
            }
            // Keep a value that was entered while the write ran.
            let newer = self.drafts.get(&index).is_some_and(|draft| *draft != value);
            if state == WriteState::Verified && !newer {
                self.drafts.remove(&index);
                steps.push(Change {
                    key: index,
                    before: before.filter(|before| *before != value),
                    after: None,
                });
            }
        }
        self.values = values.map(Into::into);
        // A step back offers the previous values of the ECU.
        self.history.record(Kind::Written(id), steps);
    }
}

#[derive(Default)]
struct Store {
    blocks: HashMap<Selection, Block>,
    /// Arrays a widget has drawn since the last exchange.
    shown: HashSet<Selection>,
    /// Session in which an array was read by itself.
    seen: HashMap<Selection, (Probe, u64)>,
    token: u64,
}

impl Store {
    /// Takes over the sessions of this frame and the results from `status`,
    /// and sends what the widgets asked for. Returns whether a transfer runs.
    fn sync(
        &mut self,
        sessions: &[Session],
        status: Option<&Status>,
        mut send: impl FnMut(Probe, BlockRequest) -> Result<(), &'static str>,
    ) -> bool {
        let shown = std::mem::take(&mut self.shown);
        for block in self.blocks.values_mut() {
            block.online = false;
        }
        for (key, block) in &mut self.blocks {
            Self::poll(block, status);
            block.measured = sessions
                .iter()
                .any(|session| key.ecu.as_ref() == Some(&session.ecu));
            let Some((session, position)) = sessions.iter().find_map(|session| {
                let position = session.blocks.iter().position(|(known, _)| known == key)?;
                Some((session, position))
            }) else {
                // It ended between the click and this frame.
                block.request = None;
                continue;
            };
            let facts = &session.blocks[position].1;
            if block.facts.as_ref() != Some(facts) {
                block.update_facts(facts);
            }
            block.online = facts.is_ok();
            let current = (session.probe, session.plan);
            if facts.is_ok() && shown.contains(key) && self.seen.get(key) != Some(&current) {
                self.seen.insert(key.clone(), current);
                block.read();
            }
            let Some(request) = block.request.take().filter(|_| block.job.is_none()) else {
                continue;
            };
            self.token += 1;
            let (action, write) = match request {
                Request::Read => (BlockAction::Read, None),
                Request::Write(changes) => {
                    (BlockAction::Write(Arc::clone(&changes)), Some(changes))
                }
            };
            let job = Job {
                probe: session.probe,
                block: position as u32,
                token: self.token,
                write,
            };
            // The limits may have changed since the click.
            let refused = job.write.as_deref().is_some_and(|changes| {
                block.info().is_some_and(|info| {
                    let limits = ElementLimits::new(key, info.dimensions());
                    changes
                        .iter()
                        .any(|&(index, value)| limits.problem(index, value).is_some())
                })
            });
            let result = if refused {
                Err("A value is outside the array's limits")
            } else {
                send(
                    session.probe,
                    BlockRequest {
                        plan: session.plan,
                        block: job.block,
                        token: job.token,
                        action,
                    },
                )
            };
            match result {
                Ok(()) => {
                    block.progress = Some((0, 0));
                    block.job = Some(job);
                }
                Err(reason) => block.finish(&job, not_sent(&job, reason)),
            }
        }
        self.blocks.values().any(Block::busy)
    }

    /// Reads the progress or result of the running transfer.
    fn poll(block: &mut Block, status: Option<&Status>) {
        let Some(job) = block.job.take() else {
            return;
        };
        let session = status.filter(|status| status.probe == Some(job.probe));
        let result = session.and_then(|status| {
            let (token, state) = status.blocks.get(&job.block)?;
            (*token == job.token).then(|| state.clone())
        });
        match (result, session) {
            (Some(state), _) if state.finished() => block.finish(&job, state),
            (Some(BlockState::Running { done, total }), _) => {
                block.progress = Some((done, total));
                block.job = Some(job);
            }
            (Some(_), _) => block.job = Some(job),
            // The worker has not taken the request yet.
            (None, Some(status)) if status.busy() => block.job = Some(job),
            // It ended without taking it, so nothing was sent.
            (None, Some(_)) => {
                block.finish(&job, not_sent(&job, "The connection to the ECU ended"));
            }
            // The session is gone together with its result.
            (None, None) => {
                let state = match &job.write {
                    None => BlockState::NotRead("The connection to the ECU ended"),
                    Some(changes) => BlockState::Written(
                        changes
                            .iter()
                            .map(|&(index, _)| (index, WriteState::Unknown))
                            .collect(),
                    ),
                };
                block.finish(&job, state);
            }
        }
    }
}

fn not_sent(job: &Job, reason: &'static str) -> BlockState {
    match &job.write {
        None => BlockState::NotRead(reason),
        Some(changes) => BlockState::Written(
            changes
                .iter()
                .map(|&(index, _)| (index, WriteState::NotSent(reason)))
                .collect(),
        ),
    }
}

/// Position of an element in every dimension, outermost first.
pub(super) fn position(index: u32, dimensions: &[u32]) -> Vec<u32> {
    let mut rest = index;
    let mut position: Vec<u32> = dimensions
        .iter()
        .rev()
        .map(|&length| {
            let at = rest % length.max(1);
            rest /= length.max(1);
            at
        })
        .collect();
    position.reverse();
    position
}

/// `[row][column]` of an element.
pub(super) fn subscript(index: u32, dimensions: &[u32]) -> String {
    position(index, dimensions)
        .iter()
        .map(|at| format!("[{at}]"))
        .collect()
}

/// Limits of the elements of one array.
pub(super) struct ElementLimits {
    /// Limits of the whole array.
    pub(super) whole: Option<Result<Limits, Unreadable>>,
    /// ECU, path and dimensions, if single elements have their own limits.
    own: Option<(String, String, Arc<[u32]>)>,
}

impl ElementLimits {
    pub(super) fn new(key: &Selection, dimensions: &Arc<[u32]>) -> Self {
        let Some(ecu) = &key.ecu else {
            return Self {
                whole: None,
                own: None,
            };
        };
        let path = key.label();
        Self {
            whole: limits::of_path(ecu, &path),
            own: limits::inside(ecu, &path).then(|| (ecu.clone(), path, Arc::clone(dimensions))),
        }
    }

    /// Why the limits forbid a value of an element.
    pub(super) fn problem(&self, index: u32, value: RawValue) -> Option<String> {
        self.problem_in(index, value, None)
    }

    /// [`Self::problem`], which names the limit in the unit of `conversion`.
    pub(super) fn problem_in(
        &self,
        index: u32,
        value: RawValue,
        conversion: Option<&Conversion>,
    ) -> Option<String> {
        let limits = match &self.own {
            Some((ecu, path, dimensions)) => {
                limits::of_path(ecu, &format!("{path}{}", subscript(index, dimensions)))
            }
            None => self.whole,
        };
        limits::refusal_in(limits, value, conversion)
    }
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::default();
}

/// Forgets every value and result; another project was opened.
pub(super) fn reset() {
    STORE.take();
}

pub(super) fn sync(
    sessions: &[Session],
    status: Option<&Status>,
    send: impl FnMut(Probe, BlockRequest) -> Result<(), &'static str>,
) -> bool {
    STORE.with_borrow_mut(|store| store.sync(sessions, status, send))
}

/// Takes the state of an array out of the store to draw it.
pub(super) fn checkout(key: &Selection) -> Block {
    STORE.with_borrow_mut(|store| {
        store.shown.insert(key.clone());
        store.blocks.remove(key).unwrap_or_default()
    })
}

/// Puts the state back after drawing.
pub(super) fn checkin(key: Selection, block: Block) {
    STORE.with_borrow_mut(|store| store.blocks.insert(key, block));
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::send_engine::xcp::{Mode, Phase};
    use canexus_core::{
        can::CanId,
        event::ChannelId,
        xcp::{
            calibration::{CalibrationSession, Config, MemoryMap},
            dwarf::Limits as DwarfLimits,
            identity::DaqIdentity,
            metadata::Definitions,
            scalar::ElementMap,
            AddressGranularity, Padding,
        },
    };

    /// One address for every use: the catalog is bound to these exact bytes.
    static ELF: &[u8] = crate::virtual_xcp::DEMO_ELF;

    /// An array that has been read, for tests of the widget.
    pub(in super::super) fn block(facts: Option<PreparedBlock>, values: Vec<RawValue>) -> Block {
        Block {
            facts: facts.map(Ok),
            values: Some(values.into()),
            ..Block::default()
        }
    }

    pub(in super::super) fn key(name: &str) -> Selection {
        Selection {
            root: name.into(),
            unit: Some("demo_ecu.c".into()),
            ecu: Some("ecu".into()),
            ..Selection::default()
        }
    }

    /// An array of the demo firmware.
    pub(in super::super) fn prepared(name: &str) -> PreparedBlock {
        let base = crate::virtual_xcp::RAM_BASE;
        let maps = [MemoryMap {
            mapping: ElementMap::new(
                base.into(),
                crate::virtual_xcp::RAM_LEN as u64,
                0,
                base,
                AddressGranularity::Byte,
            )
            .unwrap(),
            readable: true,
            writable: true,
        }];
        let session = CalibrationSession::new(
            ELF,
            Definitions::default(),
            Config {
                endpoint: 1,
                maps: &maps,
                identity_contract: None,
                max_cto: 8,
                max_dto: 8,
                padding: Padding::AllowTrailing,
                dwarf_limits: DwarfLimits::default(),
                ieee754_and_canonical_bool: true,
            },
        )
        .unwrap();
        let block = session.prepare_block(&key(name).key(), ELF);
        let identity = DaqIdentity::Epk {
            address: crate::virtual_xcp::EPK_ADDRESS,
            extension: 0,
            length: crate::virtual_xcp::EPK_LENGTH as u8,
        };
        let plan = session.prepare_daq_with(&[], identity, ELF).unwrap();
        plan.with_blocks(vec![block]).blocks()[0].clone().unwrap()
    }

    fn probe(id: u64) -> Probe {
        Probe {
            mode: Mode::Poll(id),
            identity: None,
            generation: 1,
            source: crate::capture::SOURCE,
            channel: ChannelId::new(0),
            master: CanId::standard(0x7F0).unwrap(),
            slave: CanId::standard(0x7F1).unwrap(),
            exclusive_confirmed: true,
            allocation_confirmed: false,
        }
    }

    const CURVE: &str = "cal_boost_curve_hpa";

    fn session(plan: u64, facts: Result<PreparedBlock, String>) -> Session {
        Session {
            ecu: "ecu".into(),
            probe: probe(plan),
            plan,
            blocks: vec![(key(CURVE), facts)].into(),
        }
    }

    fn status(plan: u64, answer: Option<(u64, BlockState)>) -> Status {
        Status {
            probe: Some(probe(plan)),
            phase: Phase::Preparing("x"),
            blocks: Arc::new(answer.into_iter().map(|answer| (0, answer)).collect()),
            ..Status::default()
        }
    }

    fn unsigned(values: &[u64]) -> Arc<[RawValue]> {
        values.iter().map(|&v| RawValue::Unsigned(v)).collect()
    }

    const VALUES: [u64; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    /// A store that has read [`VALUES`] in session 1.
    fn read() -> Store {
        let mut store = Store::default();
        store.blocks.insert(key(CURVE), Block::default());
        store.shown.insert(key(CURVE));
        let sessions = [session(1, Ok(prepared(CURVE)))];
        let mut sent = Vec::new();
        assert!(store.sync(&sessions, None, |_, request| {
            sent.push(request);
            Ok(())
        }));
        assert!(matches!(
            &sent[..],
            [BlockRequest {
                action: BlockAction::Read,
                ..
            }]
        ));
        let answer = status(
            1,
            Some((sent[0].token, BlockState::Read(unsigned(&VALUES)))),
        );
        assert!(!store.sync(&sessions, Some(&answer), |_, _| panic!("read once only")));
        store
    }

    fn curve(store: &mut Store) -> &mut Block {
        store.blocks.get_mut(&key(CURVE)).unwrap()
    }

    #[test]
    fn an_array_is_read_once_per_session_while_it_is_shown() {
        let mut store = read();
        assert_eq!(curve(&mut store).value(7), Some(RawValue::Unsigned(8)));
        let quiet = status(1, None);
        for shown in [true, false] {
            if shown {
                store.shown.insert(key(CURVE));
            }
            store.sync(&[session(1, Ok(prepared(CURVE)))], Some(&quiet), |_, _| {
                panic!("already read in this session")
            });
        }
        // Hidden in the next session: nothing is read. Shown again: it is.
        let next = [session(2, Ok(prepared(CURVE)))];
        store.sync(&next, None, |_, _| panic!("not shown"));
        store.shown.insert(key(CURVE));
        let mut reads = 0;
        store.sync(&next, None, |_, _| {
            reads += 1;
            Ok(())
        });
        assert_eq!(reads, 1);
    }

    #[test]
    fn only_verified_elements_become_values_and_undo_offers_the_old_ones() {
        let mut store = read();
        let sessions = [session(1, Ok(prepared(CURVE)))];
        let value = RawValue::Unsigned;
        let b = curve(&mut store);
        b.edit([
            (0, Some(value(10))),
            (1, Some(value(20))),
            (2, Some(value(3))),
        ]);
        assert_eq!(b.drafts.len(), 2, "the held value is no new value");
        b.write(b.drafts.iter().map(|(&i, &v)| (i, v)).collect());
        let mut sent = Vec::new();
        store.sync(&sessions, None, |_, request| {
            sent.push(request);
            Ok(())
        });
        // Entered while the write runs.
        curve(&mut store).edit([(3, Some(value(40)))]);
        let result = BlockState::Written(
            [(0, WriteState::Verified), (1, WriteState::Rejected(0x22))].into(),
        );
        let done = status(1, Some((sent[0].token, result)));
        store.sync(&sessions, Some(&done), |_, _| panic!("never repeated"));
        let b = curve(&mut store);
        assert_eq!(b.value(0), Some(value(10)));
        assert_eq!(b.value(1), Some(value(2)));
        assert_eq!(b.drafts.keys().copied().collect::<Vec<_>>(), [1, 3]);
        assert_eq!(b.step_history(false), [0]);
        assert_eq!(b.shown(0), Some(value(1)), "the previous value is offered");
        assert_eq!(b.value(0), Some(value(10)), "but not written");
        store.sync(&sessions, Some(&done), |_, _| panic!("undo never writes"));
    }

    #[test]
    fn a_lost_connection_leaves_the_result_of_a_write_open() {
        let mut store = read();
        let sessions = [session(1, Ok(prepared(CURVE)))];
        curve(&mut store).edit([(0, Some(RawValue::Unsigned(9)))]);
        curve(&mut store).write(vec![(0, RawValue::Unsigned(9))]);
        store.sync(&sessions, None, |_, _| Ok(()));
        store.sync(&[], None, |_, _| panic!("no session"));
        let b = curve(&mut store);
        assert_eq!(b.results.get(&0), Some(&WriteState::Unknown));
        assert!(b.drafts.contains_key(&0) && !b.online && !b.busy());
        // The next session reads, but does not write again.
        store.shown.insert(key(CURVE));
        store.sync(&[session(2, Ok(prepared(CURVE)))], None, |_, request| {
            assert!(matches!(request.action, BlockAction::Read));
            Ok(())
        });
    }

    #[test]
    fn values_outside_the_limits_are_not_sent() {
        limits::set_for_test(
            "[metadata.cal_boost_curve_hpa]\nmax = 100\n\
             [metadata.\"cal_boost_curve_hpa[2]\"]\nmax = 5\n",
            "ecu",
        );
        let limits = ElementLimits::new(&key(CURVE), prepared(CURVE).dimensions());
        let value = RawValue::Unsigned;
        assert_eq!(limits.problem(1, value(100)), None);
        assert!(limits.problem(1, value(101)).is_some());
        assert!(limits.problem(2, value(6)).is_some());
        let mut store = read();
        curve(&mut store).write(vec![(1, value(7)), (2, value(6))]);
        store.sync(&[session(1, Ok(prepared(CURVE)))], None, |_, _| {
            panic!("one refused value refuses all")
        });
        let results = &curve(&mut store).results;
        assert_eq!(results.len(), 2);
        assert!(results
            .values()
            .all(|state| matches!(state, WriteState::NotSent(_))));
    }

    #[test]
    fn values_of_another_shape_are_dropped() {
        let mut store = read();
        curve(&mut store).edit([(0, Some(RawValue::Unsigned(9)))]);
        // The same firmware facts in a new session keep everything.
        store.sync(&[session(2, Ok(prepared(CURVE)))], None, |_, _| Ok(()));
        assert_eq!(curve(&mut store).drafts.len(), 1);
        store.sync(
            &[session(3, Ok(prepared("cal_ignition_map_ddeg")))],
            None,
            |_, _| Ok(()),
        );
        let b = curve(&mut store);
        assert!(b.values.is_none() && b.drafts.is_empty() && b.problem.is_some());
    }

    #[test]
    fn elements_are_named_by_their_indices() {
        assert_eq!(subscript(0, &[6, 8]), "[0][0]");
        assert_eq!(subscript(17, &[6, 8]), "[2][1]");
        assert_eq!(subscript(23, &[2, 3, 4]), "[1][2][3]");
        assert_eq!(subscript(0, &[]), "");
    }
}
