//! Pointers that lead to measured signals.
//!
//! WRITE_DAQ stores fixed addresses in the ECU, so the pointers are read
//! before the DAQ lists are configured. Pointers usually keep the value the
//! ECU gave them at start. While measuring they are read again with every
//! polling round, because a changed one means that the ECU sends the value of
//! another object: that signal then no longer uses DAQ but is polled at its
//! new address. The other signals and the running lists are not touched.
//! Values sent between the change and the next check still belong to the old
//! object; that is at most about one [`super::POLL_PERIOD`].

use std::sync::Arc;

use canexus_core::{
    can::CanFrame,
    event::Observed,
    measurement::xcp::poll_observation,
    xcp::{
        calibration::{PointerFault, Pointers, PreparedDaq},
        dynamic_daq::ListRequest,
        scalar::MappedScalar,
        Response,
    },
};

use super::{block::MAX_BUSY, evidence, Dynamic, Next, Pending, Status, ERR_CMD_BUSY};

/// What a measurement tells about a signal behind a pointer that is not
/// measured as requested.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PointerNote {
    /// It has no value.
    Fault(PointerFault),
    /// It is polled, because its pointer changed or became valid only after
    /// the start.
    Polled,
}

/// Signals with a [`PointerNote`] and their names.
pub(crate) type PointerNotes = Arc<[(String, PointerNote)]>;

/// Pointers of the plan in one session.
pub(super) struct Following {
    pub(super) pointers: Pointers,
    /// Next pointer to read, before the lists are configured.
    next: usize,
    /// Pointer of the outstanding read.
    pub(super) active: Option<usize>,
    busy: u8,
    /// Signals that DAQ would measure, but not at their current address.
    /// They stay polled until the next start.
    pub(super) displaced: Vec<u64>,
}

impl Following {
    pub(super) fn new(prepared: &PreparedDaq) -> Self {
        Self {
            pointers: prepared.pointers(),
            next: 0,
            active: None,
            busy: 0,
            displaced: Vec::new(),
        }
    }

    /// Whether a signal has an address now. Signals that are not behind a
    /// pointer always have one.
    pub(super) fn reachable(&self, signal: u64) -> bool {
        self.pointers
            .address(signal)
            .is_none_or(|address| address.is_ok())
    }

    /// Lists for the pointers as they are now. Signals left out are polled as
    /// soon as they have an address.
    fn configure(&mut self, prepared: &PreparedDaq, lists: &[ListRequest]) -> Vec<ListRequest> {
        let reachable = prepared.reachable(lists, &self.pointers);
        let listed = |lists: &[ListRequest], id| lists.iter().any(|l| l.signals.contains(&id));
        self.displaced = prepared
            .indirect()
            .filter(|&id| listed(lists, id) && !listed(&reachable, id))
            .collect();
        reachable
    }
}

impl Dynamic {
    fn addresses(&self) -> Vec<(u64, Option<Result<MappedScalar, PointerFault>>)> {
        self.plan
            .prepared
            .indirect()
            .map(|id| (id, self.following.pointers.address(id)))
            .collect()
    }

    pub(super) fn pointer_notes(&self) -> PointerNotes {
        self.plan
            .prepared
            .indirect()
            .filter_map(|id| {
                let note = match self.following.pointers.address(id)? {
                    // Another pointer of this round is about to be read.
                    Err(PointerFault::Unread) => return None,
                    Err(fault) => PointerNote::Fault(fault),
                    Ok(_) if self.following.displaced.contains(&id) => PointerNote::Polled,
                    Ok(_) => return None,
                };
                let name = self.plan.descriptors.get(index(id)?)?.key.name();
                Some((name.to_owned(), note))
            })
            .collect()
    }
}

fn index(signal: u64) -> Option<usize> {
    usize::try_from(signal.checked_sub(1)?).ok()
}

impl Pending {
    /// Command that reads a pointer, or `None` if the pointers before it lead
    /// nowhere.
    pub(super) fn pointer_command(
        &mut self,
        pointer: usize,
    ) -> Result<Option<canexus_core::xcp::Command>, &'static str> {
        let (dynamic, expected) = self
            .dynamic
            .as_ref()
            .zip(self.probe.identity)
            .ok_or("Missing ELF plan")?;
        dynamic
            .plan
            .prepared
            .read_pointer(
                &mut self.session,
                &dynamic.following.pointers,
                pointer,
                evidence(expected, &self.identity),
            )
            .map_err(|_| "ELF plan incompatible with ECU limits")
    }

    /// The next read before DAQ is configured. Once every pointer was read,
    /// the lists are set to the signals that have an address.
    pub(super) fn resolve_pointers(
        &mut self,
        status: &mut Status,
    ) -> Result<Option<Next>, &'static str> {
        loop {
            let following = &self.dynamic.as_ref().ok_or("Missing ELF plan")?.following;
            let pointer = following.next;
            if pointer == following.pointers.len() {
                break;
            }
            let command = self.pointer_command(pointer)?;
            let following = &mut self.dynamic.as_mut().ok_or("Missing ELF plan")?.following;
            match command {
                Some(command) => {
                    following.active = Some(pointer);
                    return Ok(Some(Next::Pointer(command)));
                }
                None => following.next += 1,
            }
        }
        let dynamic = self.dynamic.as_mut().ok_or("Missing ELF plan")?;
        dynamic.requests = dynamic
            .following
            .configure(&dynamic.plan.prepared, &dynamic.plan.lists);
        status.pointers = dynamic.pointer_notes();
        self.select_lists();
        Ok(None)
    }

    /// Takes the answer to a pointer read. `false` if the ECU was busy and
    /// must be asked again.
    pub(super) fn accept_pointer(
        &mut self,
        pointer: usize,
        frame: &Observed<CanFrame>,
        status: &mut Status,
    ) -> Result<bool, &'static str> {
        let dynamic = self.dynamic.as_mut().ok_or("Missing ELF plan")?;
        let before = dynamic.addresses();
        let following = &mut dynamic.following;
        following.active = None;
        let answer = match self
            .session
            .receive(frame.value.data())
            .map_err(|_| "Malformed XCP reply")?
        {
            Response::Read(bytes) => Ok(bytes),
            Response::Rejected {
                code: ERR_CMD_BUSY, ..
            } if following.busy < MAX_BUSY => {
                following.busy += 1;
                return Ok(false);
            }
            Response::Rejected { code, .. } => Err(code),
            _ => return Err("Unexpected protocol response"),
        };
        following.busy = 0;
        following.next = pointer + 1;
        if !following
            .pointers
            .accept(pointer, answer)
            .map_err(|_| "Malformed XCP reply")?
        {
            return Ok(true);
        }
        for (id, before) in before {
            let now = dynamic.following.pointers.address(id);
            if now == before {
                continue;
            }
            // Another object: a refusal of the old one says nothing about it.
            self.polling.refused.retain(|refused| *refused != id);
            status.refused = self.polling.refused.len();
            let listed = dynamic
                .lists
                .iter()
                .flat_map(|list| list.entries.iter().flatten())
                .any(|entry| entry.signal == id);
            if listed && !dynamic.following.displaced.contains(&id) {
                dynamic.following.displaced.push(id);
                self.context.displaced(frame.id.sequence);
            }
            // The old value must not stand as the current one. `Unread` only
            // lasts until the next pointer of this round was read.
            let lost = matches!(now, Some(Err(fault)) if fault != PointerFault::Unread);
            if lost && self.stream.is_some() {
                let at = index(id)
                    .filter(|at| *at < dynamic.output.values.len())
                    .ok_or("Unknown polled signal")?;
                let observation =
                    poll_observation(frame, id, None).ok_or("Invalid poll provenance")?;
                dynamic.output.push(at, observation);
            }
        }
        let notes = dynamic.pointer_notes();
        if status.pointers != notes {
            status.pointers = notes;
        }
        Ok(true)
    }
}

/// Decode contexts a recording needs of one acquisition.
#[derive(Default)]
pub(super) struct Contexts {
    taken: bool,
    /// Frame that showed the latest displaced signal.
    from: Option<u64>,
}

impl Contexts {
    fn displaced(&mut self, sequence: u64) {
        // Without the first context, one from the start covers both. It
        // leaves out the signal from the start, never shows a wrong value.
        if self.taken {
            self.from = Some(sequence);
            self.taken = false;
        }
    }

    /// First frame of a context that was not handed out yet.
    pub(super) fn due(&self, start: u64) -> Option<u64> {
        (!self.taken).then(|| self.from.unwrap_or(start))
    }

    pub(super) fn take(&mut self) {
        self.taken = true;
    }
}
