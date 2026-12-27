//! Way and last result of the pointers shown in XCP Pointer widgets.
//!
//! The state belongs to the variable, not to a widget, like the arrays of
//! [`super::blocks`]. Nothing is read by itself: every request is a command
//! of the user, and an address that was read is only shown, never used again
//! (REQ-XCP-ELF-009). [`super::measure`] exchanges the requests with the
//! capture worker once per frame. A widget takes the state out of the store
//! while it draws ([`checkout`], [`checkin`]).

use std::{cell::RefCell, collections::HashMap, sync::Arc, time::Instant};

use canexus_core::xcp::calibration::{Pointee, PointerResult, PreparedPointer, MAX_HOPS};

use super::{calibration::error_name, Selection};
use crate::send_engine::xcp::{PointerRequest, PointerState, Probe, Status};

/// The pointers of a plan in their order, or why one cannot be read.
pub(super) type Facts = Arc<[(Selection, Result<Arc<PreparedPointer>, String>)]>;

/// One ECU session that is measuring now.
#[derive(Clone, Debug)]
pub(super) struct Session {
    pub(super) ecu: String,
    pub(super) probe: Probe,
    pub(super) plan: u64,
    pub(super) pointers: Facts,
}

#[derive(Clone, Debug)]
struct Job {
    probe: Probe,
    pointer: u32,
    token: u64,
}

/// Everything known about one pointer variable.
#[derive(Clone, Debug, Default)]
pub(super) struct Pointer {
    /// Types from the firmware; kept while the ECU reconnects.
    pub(super) facts: Option<Result<Arc<PreparedPointer>, String>>,
    /// The ECU is measured now, so the pointer can be read.
    pub(super) online: bool,
    /// The ECU is measured, with or without this pointer.
    pub(super) measured: bool,
    /// Fields that are followed from the variable on.
    path: Vec<u32>,
    /// Last result for `path` and when it arrived.
    pub(super) result: Option<(Arc<PointerResult>, Instant)>,
    /// Reads done and expected while a request runs.
    pub(super) progress: Option<(usize, usize)>,
    /// Why the last request failed.
    pub(super) problem: Option<String>,
    job: Option<Job>,
    /// Requested since the last exchange; `true` reads the object as well.
    request: Option<bool>,
}

impl Pointer {
    pub(super) fn info(&self) -> Option<&Arc<PreparedPointer>> {
        self.facts.as_ref()?.as_ref().ok()
    }

    pub(super) fn path(&self) -> &[u32] {
        &self.path
    }

    /// Declared target at the end of the way.
    pub(super) fn target(&self) -> Option<Pointee> {
        self.info()?.follow(&self.path)
    }

    /// Whether a request runs or is about to.
    pub(super) fn busy(&self) -> bool {
        self.job.is_some() || self.request.is_some()
    }

    /// Reads the pointer, or with `object` what it points to. Only a command
    /// of the user may call this.
    pub(super) fn read(&mut self, object: bool) {
        if self.online && !self.busy() {
            self.request = Some(object);
        }
    }

    /// Goes one pointer further. Its object is read if the ECU is measured.
    pub(super) fn follow(&mut self, field: u32) {
        if self.busy() || self.path.len() >= MAX_HOPS {
            return;
        }
        let mut path = self.path.clone();
        path.push(field);
        if self.info().is_some_and(|info| info.follow(&path).is_some()) {
            self.go(path);
        }
    }

    /// Goes back to the pointer after `level` steps.
    pub(super) fn back(&mut self, level: usize) {
        if !self.busy() && level < self.path.len() {
            self.go(self.path[..level].to_vec());
        }
    }

    fn go(&mut self, path: Vec<u32>) {
        self.path = path;
        self.result = None;
        self.problem = None;
        self.read(true);
    }

    /// Takes over what the firmware says about the pointer.
    fn update_facts(&mut self, facts: &Result<Arc<PreparedPointer>, String>) {
        let changed = match (&self.facts, facts) {
            (Some(Ok(known)), Ok(new)) => {
                known.type_name() != new.type_name()
                    || known.target() != new.target()
                    || known.objects() != new.objects()
            }
            _ => false,
        };
        if changed {
            // The way and the values belong to other types.
            self.path.clear();
            self.result = None;
            self.problem = None;
        }
        self.facts = Some(facts.clone());
    }

    fn finish(&mut self, state: PointerState) {
        self.progress = None;
        self.problem = None;
        match state {
            PointerState::Queued | PointerState::Running { .. } => {}
            PointerState::Read(result) => self.result = Some((result, Instant::now())),
            PointerState::Rejected(code, values) => {
                // The values read before would look like a complete result.
                self.result = None;
                let place = match (values.last(), self.info()) {
                    (Some(&value), Some(info)) => {
                        format!(" behind {}", hex(value, info.width()))
                    }
                    _ => String::new(),
                };
                self.problem = Some(format!(
                    "The ECU refused the read{place}: {}",
                    error_name(code)
                ));
            }
            PointerState::NotRead(reason) => self.problem = Some(format!("Not read: {reason}")),
        }
    }

    /// Reads the progress or result of the running request.
    fn poll(&mut self, status: Option<&Status>) {
        const ENDED: PointerState = PointerState::NotRead("The connection to the ECU ended");
        let Some(job) = self.job.take() else {
            return;
        };
        let session = status.filter(|status| status.probe == Some(job.probe));
        let state = session.and_then(|status| {
            let (token, state) = status.pointers.get(&job.pointer)?;
            (*token == job.token).then_some(state)
        });
        match (state, session) {
            (Some(state), _) if state.finished() => self.finish(state.clone()),
            (Some(state), _) => {
                if let PointerState::Running { done, total } = *state {
                    self.progress = Some((done, total));
                }
                self.job = Some(job);
            }
            // The worker has not taken the request yet.
            (None, Some(status)) if status.busy() => self.job = Some(job),
            (None, _) => self.finish(ENDED),
        }
    }
}

/// An address with all digits of the target.
pub(super) fn hex(address: u64, bytes: usize) -> String {
    format!("0x{address:0digits$X}", digits = bytes * 2)
}

#[derive(Default)]
struct Store {
    pointers: HashMap<Selection, Pointer>,
    token: u64,
}

impl Store {
    /// Takes over the sessions of this frame and the results from `status`,
    /// and sends what the widgets asked for. Returns whether a request runs.
    fn sync(
        &mut self,
        sessions: &[Session],
        status: Option<&Status>,
        mut send: impl FnMut(Probe, PointerRequest) -> Result<(), &'static str>,
    ) -> bool {
        for (key, pointer) in &mut self.pointers {
            pointer.poll(status);
            pointer.online = false;
            pointer.measured = sessions
                .iter()
                .any(|session| key.ecu.as_ref() == Some(&session.ecu));
            let Some((session, position)) = sessions.iter().find_map(|session| {
                let position = session
                    .pointers
                    .iter()
                    .position(|(known, _)| known == key)?;
                Some((session, position))
            }) else {
                // It ended between the click and this frame.
                pointer.request = None;
                continue;
            };
            let facts = &session.pointers[position].1;
            let known = match (&pointer.facts, facts) {
                (Some(Ok(known)), Ok(new)) => Arc::ptr_eq(known, new),
                (Some(Err(known)), Err(new)) => known == new,
                _ => false,
            };
            if !known {
                pointer.update_facts(facts);
            }
            pointer.online = facts.is_ok();
            let Some(object) = pointer.request.take().filter(|_| pointer.job.is_none()) else {
                continue;
            };
            self.token += 1;
            let request = PointerRequest {
                plan: session.plan,
                pointer: position as u32,
                token: self.token,
                path: pointer.path.clone(),
                object,
            };
            match send(session.probe, request) {
                Ok(()) => {
                    pointer.progress = Some((0, 0));
                    pointer.job = Some(Job {
                        probe: session.probe,
                        pointer: position as u32,
                        token: self.token,
                    });
                }
                Err(reason) => pointer.finish(PointerState::NotRead(reason)),
            }
        }
        self.pointers.values().any(Pointer::busy)
    }
}

thread_local! {
    static STORE: RefCell<Store> = RefCell::default();
}

/// Forgets every result; another project was opened.
pub(super) fn reset() {
    STORE.take();
}

pub(super) fn sync(
    sessions: &[Session],
    status: Option<&Status>,
    send: impl FnMut(Probe, PointerRequest) -> Result<(), &'static str>,
) -> bool {
    STORE.with_borrow_mut(|store| store.sync(sessions, status, send))
}

/// Takes the state of a pointer out of the store to draw it.
pub(super) fn checkout(key: &Selection) -> Pointer {
    STORE.with_borrow_mut(|store| store.pointers.remove(key).unwrap_or_default())
}

/// Puts the state back after drawing.
pub(super) fn checkin(key: Selection, pointer: Pointer) {
    STORE.with_borrow_mut(|store| store.pointers.insert(key, pointer));
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::send_engine::xcp::{Mode, Phase};
    use canexus_core::{
        can::CanId,
        event::ChannelId,
        xcp::{
            calibration::{CalibrationSession, Config, MemoryMap, PointerFault},
            dwarf::Limits,
            metadata::Definitions,
            scalar::{ElementMap, RawValue},
            AddressGranularity, Padding,
        },
    };

    /// One address for every use: the catalog is bound to these exact bytes.
    static ELF: &[u8] = crate::virtual_xcp::DEMO_ELF;
    const LIST: &str = "fault_list";
    const FIRST: u64 = 0x7000_00a0;
    /// Position of the field `next`.
    const NEXT: u32 = 5;

    fn key(name: &str) -> Selection {
        Selection {
            root: name.into(),
            unit: "demo_ecu.c".into(),
            ecu: Some("ecu".into()),
            ..Selection::default()
        }
    }

    pub(in super::super) fn prepared(name: &str) -> Arc<PreparedPointer> {
        let base = crate::virtual_xcp::RAM_BASE;
        let mapping = ElementMap::new(
            base.into(),
            crate::virtual_xcp::RAM_LEN as u64,
            0,
            base,
            AddressGranularity::Byte,
        )
        .unwrap();
        let maps = [MemoryMap {
            mapping,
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
                dwarf_limits: Limits::default(),
                ieee754_and_canonical_bool: true,
            },
        )
        .unwrap();
        session
            .prepare_pointers(&[key(name).key()], ELF)
            .remove(0)
            .unwrap()
    }

    /// A pointer with a result, for tests of the widget.
    pub(in super::super) fn pointer(name: &str, path: &[u32], result: PointerResult) -> Pointer {
        Pointer {
            facts: Some(Ok(prepared(name))),
            path: path.to_vec(),
            result: Some((Arc::new(result), Instant::now())),
            ..Pointer::default()
        }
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

    fn session(plan: u64, name: &str) -> Session {
        Session {
            ecu: "ecu".into(),
            probe: probe(plan),
            plan,
            pointers: vec![(key(LIST), Ok(prepared(name)))].into(),
        }
    }

    fn status(plan: u64, answer: Option<(u64, PointerState)>) -> Status {
        Status {
            probe: Some(probe(plan)),
            phase: Phase::Preparing("x"),
            pointers: Arc::new(answer.into_iter().map(|answer| (0, answer)).collect()),
            ..Status::default()
        }
    }

    fn object(values: Vec<u64>) -> PointerState {
        PointerState::Read(Arc::new(PointerResult {
            values,
            fault: None,
            object: Some(vec![Some(RawValue::Unsigned(1)); 6]),
        }))
    }

    fn online() -> (Store, [Session; 1]) {
        let mut store = Store::default();
        store.pointers.insert(key(LIST), Pointer::default());
        let sessions = [session(1, LIST)];
        assert!(!store.sync(&sessions, None, |_, _| panic!("nothing is read by itself")));
        (store, sessions)
    }

    fn list(store: &mut Store) -> &mut Pointer {
        store.pointers.get_mut(&key(LIST)).unwrap()
    }

    #[test]
    fn every_read_and_step_is_one_request() {
        let (mut store, sessions) = online();
        let mut sent: Vec<PointerRequest> = Vec::new();
        let mut run = |store: &mut Store, answer: PointerState| {
            assert!(store.sync(&sessions, None, |_, request| {
                sent.push(request);
                Ok(())
            }));
            let request = sent.last().unwrap().clone();
            let done = status(1, Some((request.token, answer)));
            assert!(!store.sync(&sessions, Some(&done), |_, _| panic!("never repeated")));
            (request.path, request.object)
        };
        list(&mut store).read(false);
        let value = PointerState::Read(Arc::new(PointerResult {
            values: vec![FIRST],
            fault: None,
            object: None,
        }));
        assert_eq!(run(&mut store, value), (vec![], false));
        assert_eq!(list(&mut store).result.as_ref().unwrap().0.object, None);
        list(&mut store).read(true);
        assert_eq!(run(&mut store, object(vec![FIRST])), (vec![], true));
        // Only pointers can be followed.
        list(&mut store).follow(0);
        assert!(!list(&mut store).busy());
        list(&mut store).follow(NEXT);
        assert!(
            list(&mut store).result.is_none(),
            "values of another object"
        );
        assert_eq!(
            run(&mut store, object(vec![FIRST, FIRST + 12])),
            (vec![NEXT], true)
        );
        list(&mut store).back(0);
        assert_eq!(run(&mut store, object(vec![FIRST])), (vec![], true));
    }

    #[test]
    fn a_step_without_the_ecu_shows_only_the_types() {
        let (mut store, _) = online();
        store.sync(&[], None, |_, _| panic!("no session"));
        let pointer = list(&mut store);
        assert!(!pointer.online);
        pointer.read(true);
        pointer.follow(NEXT);
        assert_eq!(pointer.path(), [NEXT]);
        assert!(!pointer.busy() && pointer.target().is_some());
        for _ in 0..2 * MAX_HOPS {
            pointer.follow(NEXT);
        }
        assert_eq!(pointer.path().len(), MAX_HOPS);
    }

    #[test]
    fn a_lost_connection_ends_the_request() {
        let (mut store, sessions) = online();
        list(&mut store).read(true);
        store.sync(&sessions, None, |_, _| Ok(()));
        // The worker has not taken it yet, then it runs.
        assert!(store.sync(&sessions, Some(&status(1, None)), |_, _| panic!()));
        let token = store.token;
        let running = PointerState::Running { done: 1, total: 5 };
        let running = status(1, Some((token, running)));
        assert!(store.sync(&sessions, Some(&running), |_, _| panic!()));
        assert_eq!(list(&mut store).progress, Some((1, 5)));
        assert!(!store.sync(&[], None, |_, _| panic!()));
        assert!(list(&mut store).problem.is_some());
    }

    #[test]
    fn a_refused_read_names_the_address_and_drops_old_values() {
        let (mut store, sessions) = online();
        list(&mut store).result = Some((
            Arc::new(PointerResult {
                values: vec![1],
                fault: Some(PointerFault::OutsideRanges),
                object: None,
            }),
            Instant::now(),
        ));
        list(&mut store).read(true);
        store.sync(&sessions, None, |_, _| Ok(()));
        let refused = PointerState::Rejected(0x24, vec![FIRST]);
        let refused = status(1, Some((store.token, refused)));
        store.sync(&sessions, Some(&refused), |_, _| panic!());
        let pointer = list(&mut store);
        assert!(pointer.result.is_none());
        assert_eq!(
            pointer.problem.as_deref(),
            Some("The ECU refused the read behind 0x700000A0: access denied (0x24)")
        );
    }

    #[test]
    fn new_firmware_drops_the_way_only_if_the_types_differ() {
        let (mut store, _) = online();
        store.sync(&[], None, |_, _| panic!());
        list(&mut store).follow(NEXT);
        store.sync(&[session(2, LIST)], None, |_, _| panic!());
        assert_eq!(list(&mut store).path(), [NEXT]);
        store.sync(&[session(3, "active_gear")], None, |_, _| panic!());
        assert_eq!(list(&mut store).path(), [] as [u32; 0]);
    }
}
