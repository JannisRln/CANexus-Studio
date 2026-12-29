//! Drafts and write results of the Calibration Table.
//!
//! A new value is only a draft until the user writes it: typing, adding a
//! variable or connecting an ECU never sends anything (REQ-XCP-UX-007).
//! Drafts belong to the variable, not to a widget, and are never saved. They
//! survive a lost connection, but nothing is written again by itself
//! (REQ-XCP-UX-012). [`super::measure`] publishes the measuring sessions once
//! per frame and hands the queued writes to the capture worker, which checks
//! every one of them again.

use std::{cell::RefCell, collections::HashMap, sync::Arc};

use canexus_core::{
    measurement::xcp::XcpSignalKey,
    xcp::scalar::{ParseError, RawValue, ScalarType},
};

use canexus_project::{
    xcp_conversions::Conversion,
    xcp_limits::{Limits, Unreadable},
};

use super::{
    history::{Change, History, Kind},
    limits,
};
use crate::send_engine::xcp::{Probe, Status, WriteRequest, WriteState};

/// Longest text of a new value.
pub(crate) const MAX_DRAFT_BYTES: usize = 64;

/// Whether each signal of a session can be written, and as which type.
/// The position is the signal number of the plan minus one.
pub(super) type Access = Arc<[(XcpSignalKey, Result<ScalarType, String>)]>;

/// One ECU session that is measuring now.
#[derive(Clone, Debug)]
pub(super) struct Session {
    pub(super) probe: Probe,
    pub(super) plan: u64,
    pub(super) access: Access,
}

impl Session {
    fn find(&self, key: &XcpSignalKey) -> Option<(u64, &Result<ScalarType, String>)> {
        let index = self.access.iter().position(|(signal, _)| signal == key)?;
        Some((index as u64 + 1, &self.access[index].1))
    }
}

/// A write the user asked for and what became of it.
#[derive(Clone, Copy, Debug)]
struct Sent {
    probe: Probe,
    request: WriteRequest,
    state: WriteState,
    /// Value of the ECU before the write, as last shown.
    before: Option<RawValue>,
    /// Writes of one command have the same number.
    batch: u64,
}

/// Everything the table shows about one variable besides its measured value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    /// Type of a writable variable, as far as it is known.
    pub(crate) kind: Option<ScalarType>,
    /// Why the variable cannot be written now.
    pub(crate) blocked: Option<String>,
    pub(crate) draft: String,
    /// First value the table showed since the project was opened.
    pub(crate) start: Option<RawValue>,
    /// Last write: the value that was sent and its state.
    pub(crate) write: Option<(RawValue, WriteState)>,
    /// Limits of the project for this variable.
    pub(crate) limits: Option<Result<Limits, Unreadable>>,
    /// Conversion of the project for this variable.
    pub(crate) conversion: Option<Result<Conversion, Unreadable>>,
}

impl Entry {
    /// The draft as a value of the variable's type. `None` without a draft.
    pub(crate) fn parsed(&self) -> Option<Result<RawValue, ParseError>> {
        match self.kind?.parse(&self.draft) {
            Err(ParseError::Empty) => None,
            parsed => Some(parsed),
        }
    }

    /// Why the project's limits forbid the draft.
    pub(crate) fn limit_problem(&self) -> Option<String> {
        limits::refusal(self.limits, self.parsed()?.ok()?)
    }

    pub(crate) fn writing(&self) -> bool {
        self.write.is_some_and(|(_, state)| !state.finished())
    }

    /// Whether the draft can be written right now.
    pub(crate) fn ready(&self) -> Option<RawValue> {
        self.parsed()?
            .ok()
            .filter(|_| self.blocked.is_none() && !self.writing())
            .filter(|_| self.limit_problem().is_none())
    }
}

/// Why a variable cannot be written while no session measures it.
pub(crate) const NOT_MEASURED: &str = "ECU not measured now";

#[derive(Default)]
struct Store {
    sessions: Vec<Session>,
    /// Types seen in this project, so that a new value can still be typed
    /// while the ECU reconnects.
    kinds: HashMap<XcpSignalKey, ScalarType>,
    drafts: HashMap<XcpSignalKey, String>,
    history: History<XcpSignalKey, String>,
    /// Value of the ECU as last shown.
    current: HashMap<XcpSignalKey, RawValue>,
    start: HashMap<XcpSignalKey, RawValue>,
    sent: HashMap<XcpSignalKey, Sent>,
    requests: Vec<(XcpSignalKey, RawValue)>,
    token: u64,
    batch: u64,
}

impl Store {
    fn find(&self, key: &XcpSignalKey) -> Option<(&Session, u64, &Result<ScalarType, String>)> {
        self.sessions.iter().find_map(|session| {
            let (signal, access) = session.find(key)?;
            Some((session, signal, access))
        })
    }

    fn entry(&self, key: &XcpSignalKey) -> Entry {
        let (kind, blocked) = match self.find(key) {
            Some((_, _, Ok(kind))) => (Some(*kind), None),
            Some((_, _, Err(reason))) => (None, Some(reason.clone())),
            None => (self.kinds.get(key).copied(), Some(NOT_MEASURED.to_owned())),
        };
        Entry {
            kind,
            blocked,
            draft: self.drafts.get(key).cloned().unwrap_or_default(),
            start: self.start.get(key).copied(),
            write: self.sent.get(key).map(|s| (s.request.value, s.state)),
            limits: limits::of(key),
            conversion: limits::conversion_of(key),
        }
    }

    /// Replaces drafts as one step that can be undone.
    fn edit(&mut self, kind: Kind, drafts: Vec<(XcpSignalKey, String)>) {
        let mut changes = Vec::new();
        for (key, text) in drafts {
            let before = self.drafts.get(&key).cloned();
            self.set_draft(&key, text);
            let after = self.drafts.get(&key).cloned();
            changes.push(Change { key, before, after });
        }
        self.history.record(kind, changes);
    }

    fn step_history(&mut self, redo: bool) {
        let drafts = if redo {
            self.history.redo()
        } else {
            self.history.undo()
        };
        for (key, draft) in drafts {
            self.set_draft(&key, draft.unwrap_or_default());
        }
    }

    fn set_draft(&mut self, key: &XcpSignalKey, text: String) {
        if self.sent.get(key).is_some_and(|s| s.state.finished()) {
            // The result belongs to the value before this edit.
            self.sent.remove(key);
        }
        if text.trim().is_empty() {
            self.drafts.remove(key);
        } else {
            self.drafts.insert(key.clone(), text);
        }
    }

    fn write(&mut self, key: &XcpSignalKey, value: RawValue) {
        if !self.requests.iter().any(|(queued, _)| queued == key) {
            self.requests.push((key.clone(), value));
        }
    }

    /// Takes over the sessions of this frame, reads the results of earlier
    /// writes from `status` and sends the queued ones.
    fn sync(
        &mut self,
        sessions: Vec<Session>,
        status: Option<&Status>,
        mut send: impl FnMut(Probe, WriteRequest) -> Result<(), &'static str>,
    ) {
        for (key, access) in sessions.iter().flat_map(|s| s.access.iter()) {
            match access {
                Ok(kind) if self.kinds.get(key) == Some(kind) => {}
                Ok(kind) => {
                    self.kinds.insert(key.clone(), *kind);
                }
                Err(_) => {
                    self.kinds.remove(key);
                }
            }
        }
        self.sessions = sessions;
        for (key, sent) in &mut self.sent {
            if sent.state.finished() {
                continue;
            }
            let session = status.filter(|status| status.probe == Some(sent.probe));
            let result = session.and_then(|status| {
                let (request, state) = status.writes.get(&sent.request.signal)?;
                (request.token == sent.request.token).then_some(*state)
            });
            sent.state = match (result, session) {
                (Some(state), _) => state,
                // The worker has not taken the request yet.
                (None, Some(status)) if status.busy() => continue,
                // It ended without taking it, so nothing was sent.
                (None, Some(_)) => WriteState::NotSent("The connection to the ECU ended"),
                // The session is gone together with its result.
                (None, None) => WriteState::Unknown,
            };
            // Keep a draft that was typed while the write ran.
            let newer = self.drafts.get(key).is_some_and(|draft| {
                self.kinds
                    .get(key)
                    .is_none_or(|kind| kind.parse(draft) != Ok(sent.request.value))
            });
            if sent.state == WriteState::Verified && !newer {
                self.drafts.remove(key);
                if let Some(before) = sent.before.filter(|before| *before != sent.request.value) {
                    // A step back offers the previous value of the ECU.
                    let change = Change {
                        key: key.clone(),
                        before: Some(before.to_string()),
                        after: None,
                    };
                    self.history.record(Kind::Written(sent.batch), vec![change]);
                }
            }
        }
        self.batch += u64::from(!self.requests.is_empty());
        for (key, value) in std::mem::take(&mut self.requests) {
            if self.sent.get(&key).is_some_and(|s| !s.state.finished()) {
                continue;
            }
            let Some((session, signal, Ok(_))) = self.find(&key) else {
                // The session ended between the click and this frame. The
                // draft stays; the row shows why it cannot be written.
                continue;
            };
            let probe = session.probe;
            let plan = session.plan;
            self.token += 1;
            let request = WriteRequest {
                plan,
                signal,
                value,
                token: self.token,
            };
            // The limits may have changed since the click.
            let state = if limits::refusal(limits::of(&key), value).is_some() {
                WriteState::NotSent("The value is outside the variable's limits")
            } else {
                match send(probe, request) {
                    Ok(()) => WriteState::Queued,
                    Err(reason) => WriteState::NotSent(reason),
                }
            };
            let before = self.current.get(&key).copied();
            self.sent.insert(
                key,
                Sent {
                    probe,
                    request,
                    state,
                    before,
                    batch: self.batch,
                },
            );
        }
    }

    fn waiting(&self) -> bool {
        !self.requests.is_empty() || self.sent.values().any(|s| !s.state.finished())
    }
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::default();
}

/// Forgets every draft and result; another project was opened.
pub(super) fn reset() {
    STORE.take();
}

pub(super) fn sync(
    sessions: Vec<Session>,
    status: Option<&Status>,
    send: impl FnMut(Probe, WriteRequest) -> Result<(), &'static str>,
) -> bool {
    STORE.with_borrow_mut(|store| {
        store.sync(sessions, status, send);
        store.waiting()
    })
}

/// State of one variable for its table row.
pub(crate) fn entry(key: &XcpSignalKey) -> Entry {
    STORE.with_borrow(|store| store.entry(key))
}

/// Remembers the value of the ECU and the first one seen, which the user can
/// go back to.
pub(crate) fn observe(key: &XcpSignalKey, value: RawValue) {
    STORE.with_borrow_mut(|store| {
        if store.current.get(key) != Some(&value) {
            store.current.insert(key.clone(), value);
        }
        if !store.start.contains_key(key) {
            store.start.insert(key.clone(), value);
        }
    });
}

/// Replaces the draft of a variable; empty text discards it.
pub(crate) fn set_draft(key: &XcpSignalKey, text: String) {
    set_drafts(vec![(key.clone(), text)]);
}

/// Replaces several drafts as one step.
pub(crate) fn set_drafts(drafts: Vec<(XcpSignalKey, String)>) {
    STORE.with_borrow_mut(|store| store.edit(Kind::Command, drafts));
}

/// Takes over a draft while it is typed. All key presses until
/// [`typing_ended`] are one step.
pub(crate) fn type_draft(key: &XcpSignalKey, text: String) {
    STORE.with_borrow_mut(|store| store.edit(Kind::Typing, vec![(key.clone(), text)]));
}

pub(crate) fn typing_ended() {
    STORE.with_borrow_mut(|store| store.history.seal());
}

/// One step back or forward. Only drafts change; nothing is written.
pub(crate) fn step_history(redo: bool) {
    STORE.with_borrow_mut(|store| store.step_history(redo));
}

/// What one step back or forward does, if there is one.
pub(crate) fn history_text(redo: bool) -> Option<String> {
    STORE.with_borrow(|store| {
        let changes = store.history.next(redo)?;
        let [change] = changes else {
            return Some(format!("{} new values", changes.len()));
        };
        let value = if redo { &change.after } else { &change.before };
        Some(match value {
            Some(value) => format!("{}: new value {value}", change.key.name()),
            None => format!("{}: no new value", change.key.name()),
        })
    })
}

/// Writes one value. Only an explicit command of the user may call this.
pub(crate) fn write(key: &XcpSignalKey, value: RawValue) {
    STORE.with_borrow_mut(|store| store.write(key, value));
}

/// Makes the types of variables known without a session.
#[cfg(test)]
pub(crate) fn set_kinds_for_test(keys: &[&XcpSignalKey]) {
    use canexus_core::xcp::scalar::Width;
    STORE.with_borrow_mut(|store| {
        for key in keys {
            let kind = ScalarType::Unsigned(Width::Two);
            store.kinds.insert((*key).clone(), kind);
        }
    });
}

/// Pretends that the ECU of the variables is measured.
#[cfg(test)]
pub(crate) fn set_measured_for_test(keys: &[&XcpSignalKey]) {
    use canexus_core::xcp::scalar::Width;
    let access = keys
        .iter()
        .map(|key| ((*key).clone(), Ok(ScalarType::Unsigned(Width::Two))))
        .collect();
    STORE.with_borrow_mut(|store| store.sessions = vec![tests::session_of(access)]);
}

/// One step up or down from the draft, or from `current` without a draft.
/// `None` if there is no number to start from or the type ends there.
pub(crate) fn step(
    kind: ScalarType,
    draft: &str,
    current: Option<RawValue>,
    by: i32,
) -> Option<String> {
    let start = kind.parse(draft).ok().or(current)?;
    let text = match start {
        RawValue::Unsigned(value) => (i128::from(value) + i128::from(by)).to_string(),
        RawValue::Signed(value) => (i128::from(value) + i128::from(by)).to_string(),
        RawValue::Float32Bits(bits) => (f32::from_bits(bits) + by as f32).to_string(),
        RawValue::Float64Bits(bits) => (f64::from_bits(bits) + f64::from(by)).to_string(),
        RawValue::Bool(_) => u8::from(by > 0).to_string(),
    };
    kind.parse(&text).ok().map(|value| value.to_string())
}

/// Result of a write in words, for the status column.
pub(crate) fn state_text(value: RawValue, state: WriteState) -> String {
    state_text_as(value, state, |value| value.to_string())
}

/// [`state_text`] with another way to show the values.
pub(super) fn state_text_as(
    value: RawValue,
    state: WriteState,
    show: impl Fn(RawValue) -> String,
) -> String {
    let value = show(value);
    match state {
        WriteState::Queued | WriteState::Writing => format!("Writing {value}…"),
        WriteState::Verified => "Written · verified".to_owned(),
        WriteState::Differs(read) => {
            format!("Written {value}, but the ECU holds {}", show(read))
        }
        WriteState::Unread => format!("Written {value} · could not be read back"),
        WriteState::Moved => format!(
            "Written {value}, but the pointer changed meanwhile: it may be in the previous object"
        ),
        WriteState::Rejected(code) => format!("ECU refused: {}", error_name(code)),
        WriteState::NotSent(reason) => format!("Not written: {reason}"),
        WriteState::Unknown => format!("No answer: {value} may or may not be written"),
    }
}

/// Meaning of the XCP error codes an ECU answers a write with.
pub(super) fn error_name(code: u8) -> String {
    let name = match code {
        0x10 => "busy",
        0x11 => "DAQ is running",
        0x20 => "unknown command",
        0x22 => "value out of range",
        0x23 => "memory is write protected",
        0x24 => "access denied",
        0x25 => "access locked (seed and key)",
        0x26 => "page is not available",
        0x27 => "access mode is not available",
        0x29 => "wrong sequence",
        0x31 => "programming error",
        _ => return format!("error 0x{code:02X}"),
    };
    format!("{name} (0x{code:02X})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_engine::xcp::{Mode, Phase};
    use canexus_core::{
        can::CanId,
        event::ChannelId,
        xcp::{metadata::SymbolKey, scalar::Width},
    };
    use std::collections::BTreeMap;

    const U16: ScalarType = ScalarType::Unsigned(Width::Two);

    fn key(name: &str) -> XcpSignalKey {
        XcpSignalKey::new(
            "firmware.elf".into(),
            canexus_core::xcp::sessions::EcuKey::new("ecu").ok(),
            ChannelId::new(0),
            CanId::standard(0x7f0).unwrap(),
            CanId::standard(0x7f1).unwrap(),
            SymbolKey {
                root: name.into(),
                unit: Some("main.c".into()),
                scope: Some(Vec::new()),
                steps: Vec::new(),
            },
        )
        .unwrap()
    }

    fn probe(generation: u64) -> Probe {
        Probe {
            mode: Mode::Poll(1),
            identity: None,
            generation,
            source: crate::capture::SOURCE,
            channel: ChannelId::new(0),
            master: CanId::standard(0x7f0).unwrap(),
            slave: CanId::standard(0x7f1).unwrap(),
            exclusive_confirmed: true,
            allocation_confirmed: false,
        }
    }

    fn session(generation: u64, access: Result<ScalarType, String>) -> Session {
        Session {
            probe: probe(generation),
            ..session_of(vec![(key("a"), access)])
        }
    }

    pub(super) fn session_of(access: Vec<(XcpSignalKey, Result<ScalarType, String>)>) -> Session {
        Session {
            probe: probe(1),
            plan: 9,
            access: access.into(),
        }
    }

    fn status(phase: Phase, write: Option<(WriteRequest, WriteState)>) -> Status {
        Status {
            probe: Some(probe(1)),
            phase,
            writes: Arc::new(
                write
                    .into_iter()
                    .map(|(request, state)| (request.signal, (request, state)))
                    .collect::<BTreeMap<_, _>>(),
            ),
            ..Status::default()
        }
    }

    /// A store with one running write of 17, and its request.
    fn written(access: Result<ScalarType, String>) -> (Store, Vec<WriteRequest>) {
        let mut store = Store::default();
        let mut sent = Vec::new();
        store.set_draft(&key("a"), "17".into());
        store.write(&key("a"), RawValue::Unsigned(17));
        store.sync(vec![session(1, access)], None, |_, request| {
            sent.push(request);
            Ok(())
        });
        (store, sent)
    }

    #[test]
    fn a_draft_is_sent_only_after_an_explicit_write() {
        let mut store = Store::default();
        store.set_draft(&key("a"), "17".into());
        store.sync(vec![session(1, Ok(U16))], None, |_, _| {
            panic!("a draft is never sent")
        });
        assert_eq!(store.entry(&key("a")).ready(), Some(RawValue::Unsigned(17)));
        let (store, sent) = written(Ok(U16));
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].plan, sent[0].signal), (9, 1));
        assert_eq!(sent[0].value, RawValue::Unsigned(17));
        assert!(store.entry(&key("a")).writing());
        assert_eq!(store.entry(&key("a")).ready(), None, "one write at a time");
    }

    #[test]
    fn blocked_variables_and_missing_sessions_send_nothing() {
        let (store, sent) = written(Err("Constant".into()));
        assert!(sent.is_empty());
        let entry = store.entry(&key("a"));
        assert_eq!(entry.blocked.as_deref(), Some("Constant"));
        assert_eq!(entry.kind, None);
        assert_eq!(entry.draft, "17", "the draft is kept");
        assert!(store.requests.is_empty(), "and not written later by itself");
    }

    #[test]
    fn a_verified_write_clears_its_draft_but_not_a_newer_one() {
        let running = || Phase::Preparing("x");
        let (mut store, sent) = written(Ok(U16));
        let done = status(running(), Some((sent[0], WriteState::Verified)));
        store.sync(vec![session(1, Ok(U16))], Some(&done), |_, _| Ok(()));
        let entry = store.entry(&key("a"));
        assert_eq!(entry.draft, "");
        assert_eq!(
            entry.write,
            Some((RawValue::Unsigned(17), WriteState::Verified))
        );

        let (mut store, sent) = written(Ok(U16));
        store.set_draft(&key("a"), "18".into());
        assert!(store.entry(&key("a")).writing(), "still reported");
        let done = status(running(), Some((sent[0], WriteState::Verified)));
        store.sync(vec![session(1, Ok(U16))], Some(&done), |_, _| Ok(()));
        assert_eq!(store.entry(&key("a")).draft, "18");
    }

    #[test]
    fn a_lost_session_never_claims_a_result_and_is_not_repeated() {
        // The session ended before the worker took the request.
        let (mut store, _) = written(Ok(U16));
        store.sync(Vec::new(), Some(&status(Phase::Idle, None)), |_, _| {
            panic!("no replay")
        });
        let state = store.entry(&key("a")).write.unwrap().1;
        assert!(matches!(state, WriteState::NotSent(_)));
        let entry = store.entry(&key("a"));
        assert_eq!(entry.kind, Some(U16), "the draft can still be edited");
        assert_eq!(entry.ready(), None, "but not written");
        // The result is gone together with its session.
        let (mut store, _) = written(Ok(U16));
        store.sync(vec![session(2, Ok(U16))], None, |_, _| panic!("no replay"));
        let entry = store.entry(&key("a"));
        assert_eq!(entry.write.unwrap().1, WriteState::Unknown);
        assert_eq!(entry.draft, "17");
    }

    #[test]
    fn an_older_result_of_the_same_signal_is_not_taken_over() {
        let (mut store, sent) = written(Ok(U16));
        let older = WriteRequest {
            token: sent[0].token + 1,
            ..sent[0]
        };
        let status = status(Phase::Preparing("x"), Some((older, WriteState::Verified)));
        store.sync(vec![session(1, Ok(U16))], Some(&status), |_, _| Ok(()));
        assert!(store.entry(&key("a")).writing());
    }

    #[test]
    fn undo_goes_back_through_entered_and_written_values() {
        let (a, b) = (key("a"), key("b"));
        let mut store = Store::default();
        let draft = |store: &Store, key| store.entry(key).draft;
        store.current.insert(a.clone(), RawValue::Unsigned(5));
        store.edit(Kind::Typing, vec![(a.clone(), "1".into())]);
        store.edit(Kind::Typing, vec![(a.clone(), "17".into())]);
        store.edit(
            Kind::Command,
            vec![(a.clone(), String::new()), (b.clone(), "3".into())],
        );
        store.step_history(false);
        assert_eq!(
            (draft(&store, &a), draft(&store, &b)),
            ("17".into(), String::new())
        );
        let mut sent = Vec::new();
        store.write(&a, RawValue::Unsigned(17));
        store.sync(vec![session(1, Ok(U16))], None, |_, request| {
            sent.push(request);
            Ok(())
        });
        let done = status(Phase::Preparing("x"), Some((sent[0], WriteState::Verified)));
        store.sync(vec![session(1, Ok(U16))], Some(&done), |_, _| Ok(()));
        assert_eq!(draft(&store, &a), "");
        // The previous value of the ECU is offered, but not written.
        store.step_history(false);
        assert_eq!(draft(&store, &a), "5");
        store.sync(vec![session(1, Ok(U16))], Some(&done), |_, _| {
            panic!("undo never writes")
        });
        store.step_history(false);
        assert_eq!(draft(&store, &a), "");
        store.step_history(true);
        assert_eq!(draft(&store, &a), "17");
    }

    #[test]
    fn a_value_outside_the_limits_is_never_sent() {
        limits::set_for_test("[metadata.a]\nmin = 10\nmax = 20\n", "ecu");
        let mut store = Store::default();
        for (text, problem) in [
            ("9", Some("Below the limit 10")),
            ("21", Some("Above the limit 20")),
            ("20", None),
        ] {
            store.set_draft(&key("a"), text.into());
            store.sync(vec![session(1, Ok(U16))], None, |_, _| Ok(()));
            let entry = store.entry(&key("a"));
            assert_eq!(entry.limit_problem().as_deref(), problem);
            assert_eq!(entry.ready().is_some(), problem.is_none());
        }
        // Also when the limits changed after the click.
        store.write(&key("a"), RawValue::Unsigned(21));
        store.sync(vec![session(1, Ok(U16))], None, |_, _| panic!("not sent"));
        let state = store.entry(&key("a")).write.unwrap().1;
        assert!(matches!(state, WriteState::NotSent(_)));
        assert_eq!(store.entry(&key("b")).limits, None);
    }

    #[test]
    fn steps_stay_inside_the_type() {
        let at = |text: &str, by| step(U16, text, Some(RawValue::Unsigned(5)), by);
        assert_eq!(at("", 1).as_deref(), Some("6"));
        assert_eq!(at("0x10", 10).as_deref(), Some("26"));
        assert_eq!(at("0", -1), None);
        assert_eq!(at("65535", 1), None);
        assert_eq!(step(U16, "", None, 1), None);
        let float = RawValue::Float32Bits(1.5_f32.to_bits());
        assert_eq!(
            step(ScalarType::Float32, "", Some(float), -1).as_deref(),
            Some("0.5")
        );
        assert_eq!(step(ScalarType::Bool, "0", None, 1).as_deref(), Some("1"));
    }
}
