//! Page-local linking of XCP tool widgets (REQ-XCP-UX-001/002).
//!
//! The XCP tools (DAQ Configuration, Symbol Explorer, Session Manager, Packet
//! Monitor, ...) are independent widgets. Widgets on the same page with the
//! same ECU context share one working set: CAN route, firmware resource,
//! logical channel and the measurement draft. Each widget still persists the
//! complete set in its own portable configuration, so a single widget moved to
//! another page keeps working on its own.
//!
//! Linking never overwrites a differing stored configuration silently: a
//! widget whose stored set differs from the page's live set stays independent
//! until the user explicitly adopts the page set. A freshly added widget (with
//! the default set) joins without asking. Nothing here grants TX permission or
//! establishes an ECU identity.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::{Rc, Weak},
};

/// Identity of one shared working set: page file stem and ECU context key.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct LinkKey {
    pub(super) page: String,
    pub(super) context: String,
}

/// Link state kept in a widget runtime; never persisted.
#[derive(Debug, Default)]
pub(super) struct Membership {
    /// Slot this widget belongs to, or the slot it declined to join.
    pub(super) key: Option<LinkKey>,
    /// `true` while synchronised with the slot.
    pub(super) linked: bool,
    /// Slot generation last adopted or published.
    pub(super) seen: u64,
    /// Preview request generation last consumed.
    pub(super) preview_seen: u64,
}

/// Outcome of [`Registry::join`] for a widget that is not linked yet.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Join<S> {
    /// First live member: the widget's set becomes the page set.
    Founded,
    /// Adopt this page set (the widget had the default set).
    Adopt(S),
    /// The stored set differs; stay independent until explicitly adopted.
    Differs,
}

struct Slot<S, R> {
    generation: u64,
    set: S,
    members: Vec<Weak<RefCell<R>>>,
    /// Classic PID requested by a Session Manager for Signal Preview widgets.
    preview: Option<(u64, u8)>,
}

impl<S, R> Slot<S, R> {
    fn alive(&mut self) -> bool {
        self.members.retain(|member| member.strong_count() > 0);
        !self.members.is_empty()
    }
}

/// Per-thread registry of live working sets. Entries without a live member
/// are discarded on access, so a reopened project never sees stale sets.
pub(super) struct Registry<S, R> {
    slots: HashMap<LinkKey, Slot<S, R>>,
}

impl<S, R> Default for Registry<S, R> {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
        }
    }
}

impl<S: Clone + PartialEq + Default, R> Registry<S, R> {
    /// Try to join `key` with the widget's current `set`.
    pub(super) fn join(&mut self, key: &LinkKey, set: &S, member: &Rc<RefCell<R>>) -> Join<S> {
        let live = self.slots.get_mut(key).is_some_and(Slot::alive);
        if !live {
            self.slots.insert(
                key.clone(),
                Slot {
                    generation: 1,
                    set: set.clone(),
                    members: vec![Rc::downgrade(member)],
                    preview: None,
                },
            );
            return Join::Founded;
        }
        let slot = self.slots.get_mut(key).expect("live slot checked");
        if slot.set == *set {
            slot.members.push(Rc::downgrade(member));
            return Join::Founded;
        }
        if *set == S::default() {
            slot.members.push(Rc::downgrade(member));
            return Join::Adopt(slot.set.clone());
        }
        Join::Differs
    }

    /// Explicitly adopt the page set after [`Join::Differs`].
    pub(super) fn adopt(&mut self, key: &LinkKey, member: &Rc<RefCell<R>>) -> Option<(u64, S)> {
        let slot = self.slots.get_mut(key)?;
        if !slot.alive() {
            return None;
        }
        slot.members.push(Rc::downgrade(member));
        Some((slot.generation, slot.set.clone()))
    }

    /// Current generation; `None` when the slot is gone.
    pub(super) fn generation(&self, key: &LinkKey) -> Option<u64> {
        self.slots.get(key).map(|slot| slot.generation)
    }

    /// The page set when it is newer than `seen`.
    pub(super) fn newer(&self, key: &LinkKey, seen: u64) -> Option<(u64, S)> {
        let slot = self.slots.get(key)?;
        (slot.generation > seen).then(|| (slot.generation, slot.set.clone()))
    }

    /// Publish an edit made by a member; returns the new generation.
    pub(super) fn publish(&mut self, key: &LinkKey, set: S) -> Option<u64> {
        let slot = self.slots.get_mut(key)?;
        if slot.set != set {
            slot.set = set;
            slot.generation += 1;
        }
        Some(slot.generation)
    }

    /// Leave a slot, e.g. after an explicit ECU context change.
    pub(super) fn leave(&mut self, key: &LinkKey, member: &Rc<RefCell<R>>) {
        if let Some(slot) = self.slots.get_mut(key) {
            let me = Rc::downgrade(member);
            slot.members.retain(|other| !other.ptr_eq(&me));
        }
    }

    /// Ask Signal Preview widgets of the slot to show `pid`.
    pub(super) fn request_preview(&mut self, key: &LinkKey, pid: u8) {
        if let Some(slot) = self.slots.get_mut(key) {
            let next = slot.preview.map_or(1, |(generation, _)| generation + 1);
            slot.preview = Some((next, pid));
        }
    }

    /// A preview request newer than `seen`.
    pub(super) fn preview(&self, key: &LinkKey, seen: u64) -> Option<(u64, u8)> {
        self.slots
            .get(key)?
            .preview
            .filter(|(generation, _)| *generation > seen)
    }

    /// Number of live members, for the "linked with" hint.
    pub(super) fn members(&mut self, key: &LinkKey) -> usize {
        self.slots.get_mut(key).map_or(0, |slot| {
            slot.alive();
            slot.members.len()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(page: &str) -> LinkKey {
        LinkKey {
            page: page.into(),
            context: "inherited".into(),
        }
    }

    #[test]
    fn fresh_member_adopts_and_edits_propagate_by_generation() {
        let mut registry = Registry::<String, ()>::default();
        let first = Rc::new(RefCell::new(()));
        let second = Rc::new(RefCell::new(()));
        assert_eq!(
            registry.join(&key("xcp"), &"route".into(), &first),
            Join::Founded
        );
        assert_eq!(
            registry.join(&key("xcp"), &String::new(), &second),
            Join::Adopt("route".into())
        );
        assert_eq!(registry.members(&key("xcp")), 2);
        let generation = registry.publish(&key("xcp"), "edited".into()).unwrap();
        assert_eq!(
            registry.newer(&key("xcp"), 1),
            Some((generation, "edited".into()))
        );
        assert_eq!(registry.newer(&key("xcp"), generation), None);
        // An unchanged publish does not bump the generation.
        assert_eq!(
            registry.publish(&key("xcp"), "edited".into()),
            Some(generation)
        );
    }

    #[test]
    fn differing_stored_set_stays_independent_until_explicit_adoption() {
        let mut registry = Registry::<String, ()>::default();
        let first = Rc::new(RefCell::new(()));
        let second = Rc::new(RefCell::new(()));
        registry.join(&key("xcp"), &"a".into(), &first);
        assert_eq!(
            registry.join(&key("xcp"), &"b".into(), &second),
            Join::Differs
        );
        assert_eq!(registry.members(&key("xcp")), 1);
        assert_eq!(registry.adopt(&key("xcp"), &second), Some((1, "a".into())));
        assert_eq!(registry.members(&key("xcp")), 2);
    }

    #[test]
    fn dropped_members_reset_the_slot_and_pages_are_isolated() {
        let mut registry = Registry::<String, ()>::default();
        let first = Rc::new(RefCell::new(()));
        registry.join(&key("xcp"), &"old".into(), &first);
        drop(first);
        let reopened = Rc::new(RefCell::new(()));
        assert_eq!(
            registry.join(&key("xcp"), &"new".into(), &reopened),
            Join::Founded
        );
        assert_eq!(registry.newer(&key("xcp"), 0), Some((1, "new".into())));
        let other = Rc::new(RefCell::new(()));
        assert_eq!(
            registry.join(&key("other"), &"x".into(), &other),
            Join::Founded
        );
        registry.leave(&key("xcp"), &reopened);
        assert_eq!(registry.members(&key("xcp")), 0);
    }

    #[test]
    fn preview_requests_are_consumed_once_per_generation() {
        let mut registry = Registry::<String, ()>::default();
        let member = Rc::new(RefCell::new(()));
        registry.join(&key("xcp"), &String::new(), &member);
        assert_eq!(registry.preview(&key("xcp"), 0), None);
        registry.request_preview(&key("xcp"), 0x3C);
        assert_eq!(registry.preview(&key("xcp"), 0), Some((1, 0x3C)));
        assert_eq!(registry.preview(&key("xcp"), 1), None);
    }
}
