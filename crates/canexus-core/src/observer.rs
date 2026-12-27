//! What a CAN frame means to a protocol (REQ-TRACE-074).
//!
//! Every protocol describes frames to the Trace through [`Observer`], whether
//! it is built in or not. The answer is neutral: a name, what the frame does in
//! the protocol, how it went and, if wanted, a symbol. The host draws it and
//! alone chooses the colors, and a user can switch each observer off.
//!
//! An observer only reads. It receives no hardware, capture or transmit
//! handle, and the frame, its order and the recording stay unchanged.

use std::{
    cmp::Ordering,
    fmt::{self, Write as _},
};

use serde::Deserialize;

use crate::{can::CanFrame, event::Observed};

/// Longest [`Name::format`] result in bytes.
pub const MAX_FORMATTED_NAME: usize = 96;

/// What a frame does in its protocol.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A message on its own.
    Message,
    Request,
    Response,
    /// Carries a part of a longer message or controls its transfer.
    Transport,
    /// Command, answer or notice of a running protocol session.
    Control,
    /// Measurement or process data of the protocol.
    Data,
}

impl Role {
    pub const ALL: [Self; 6] = [
        Self::Message,
        Self::Request,
        Self::Response,
        Self::Transport,
        Self::Control,
        Self::Data,
    ];
}

/// How it went, as far as this frame tells.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The frame reports no result.
    Neutral,
    Good,
    /// Not finished, or needs attention.
    Caution,
    Bad,
}

impl Status {
    pub const ALL: [Self; 4] = [Self::Neutral, Self::Good, Self::Caution, Self::Bad];
}

/// Symbol of a frame, drawn by the host in the color of the status.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Symbol {
    Envelope,
    ArrowRight,
    ArrowLeft,
    /// Part of something longer.
    Branch,
    Diamond,
    Check,
    Cross,
    Dots,
    Exclamation,
    /// Access or security.
    Key,
    /// Sign of life.
    Pulse,
    /// Reset, start or stop.
    Power,
    Clock,
    Flag,
    /// Memory, flash or stored data.
    Memory,
}

impl Symbol {
    pub const ALL: [Self; 15] = [
        Self::Envelope,
        Self::ArrowRight,
        Self::ArrowLeft,
        Self::Branch,
        Self::Diamond,
        Self::Check,
        Self::Cross,
        Self::Dots,
        Self::Exclamation,
        Self::Key,
        Self::Pulse,
        Self::Power,
        Self::Clock,
        Self::Flag,
        Self::Memory,
    ];
}

/// Name of a frame. It is ordered by its text and copied without allocating,
/// so that a query can sort a whole recording by it.
#[derive(Clone, Copy, Debug)]
pub struct Name<'a>(Parts<'a>);

#[derive(Clone, Copy, Debug)]
enum Parts<'a> {
    Text(&'a str),
    Pair(&'a str, &'a str),
    Formatted {
        bytes: [u8; MAX_FORMATTED_NAME],
        len: u8,
    },
}

impl<'a> Name<'a> {
    #[must_use]
    pub const fn new(text: &'a str) -> Self {
        Self(Parts::Text(text))
    }

    /// `subject detail`, for example an ECU and its command.
    #[must_use]
    pub const fn pair(subject: &'a str, detail: &'a str) -> Self {
        Self(Parts::Pair(subject, detail))
    }

    /// Text that exists nowhere yet, cut to [`MAX_FORMATTED_NAME`] bytes.
    #[must_use]
    pub fn format(text: fmt::Arguments<'_>) -> Self {
        struct Buffer {
            bytes: [u8; MAX_FORMATTED_NAME],
            len: usize,
        }
        impl fmt::Write for Buffer {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                let room = MAX_FORMATTED_NAME - self.len;
                let fits = text.floor_char_boundary(room);
                self.bytes[self.len..self.len + fits].copy_from_slice(&text.as_bytes()[..fits]);
                self.len += fits;
                // An error ends the formatting at the first cut.
                if fits < text.len() {
                    Err(fmt::Error)
                } else {
                    Ok(())
                }
            }
        }
        let mut buffer = Buffer {
            bytes: [0; MAX_FORMATTED_NAME],
            len: 0,
        };
        let _ = buffer.write_fmt(text);
        Self(Parts::Formatted {
            bytes: buffer.bytes,
            len: u8::try_from(buffer.len).unwrap_or(u8::MAX),
        })
    }

    /// The texts whose concatenation is the name.
    fn parts(&self) -> [&str; 3] {
        match &self.0 {
            Parts::Text(text) => [text, "", ""],
            Parts::Pair(subject, "") => [subject, "", ""],
            Parts::Pair(subject, detail) => [subject, " ", detail],
            Parts::Formatted { bytes, len } => [
                std::str::from_utf8(&bytes[..usize::from(*len)]).unwrap_or_default(),
                "",
                "",
            ],
        }
    }
}

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.parts()
            .into_iter()
            .try_for_each(|part| f.write_str(part))
    }
}

impl Ord for Name<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let (own, others) = (self.parts(), other.parts());
        if own[1].is_empty() && others[1].is_empty() {
            return own[0].cmp(others[0]);
        }
        own.iter()
            .flat_map(|part| part.bytes())
            .cmp(others.iter().flat_map(|part| part.bytes()))
    }
}

impl PartialOrd for Name<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Name<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Name<'_> {}

/// What an observer says about one frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Meaning<'a> {
    pub name: Name<'a>,
    pub role: Role,
    pub status: Status,
    /// `None` lets the host choose by role and status.
    pub symbol: Option<Symbol>,
}

impl Meaning<'_> {
    /// Whether this says only what the frame is called, as a DBC does. The
    /// host then lets the first protocol below say what the frame does and how
    /// it went.
    #[must_use]
    pub fn only_names(&self) -> bool {
        self.role == Role::Message && self.status == Status::Neutral && self.symbol.is_none()
    }
}

/// Identity of an observer for the user and for saved settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Info<'a> {
    /// ID of the plugin that provides the observer.
    pub id: &'a str,
    pub title: &'a str,
    /// One sentence on which frames it recognizes.
    pub description: &'a str,
}

/// Recognizes the frames of one protocol.
///
/// The host asks for visible rows and, while a name filter or a sort by name
/// needs it, for every frame of a recording. An implementation answers from
/// what it already knows, without blocking or I/O.
pub trait Observer<'a> {
    fn info(&self) -> Info<'a>;

    /// The meaning of `event`, or `None` if the observer does not know it.
    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>>;

    /// One line on the content of an `event` that [`Self::observe`] knows.
    /// Without one the host asks the next observer.
    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        let _ = event;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_shown_and_ordered_by_their_text() {
        let formatted = Name::format(format_args!("ECU {}", 7));
        assert_eq!(formatted.to_string(), "ECU 7");
        assert_eq!(formatted, Name::pair("ECU", "7"));
        assert_eq!(formatted, Name::new("ECU 7"));
        assert_eq!(Name::pair("ECU", "").to_string(), "ECU");
        let mut names = [
            Name::pair("b", "a"),
            Name::new("b"),
            Name::format(format_args!("ab")),
            Name::pair("a", "z"),
        ];
        names.sort();
        assert_eq!(
            names.map(|name| name.to_string()),
            ["a z", "ab", "b", "b a"]
        );
    }

    #[test]
    fn a_long_formatted_name_is_cut_at_a_character() {
        let text = format!("{}ü and more", "x".repeat(MAX_FORMATTED_NAME - 1));
        let name = Name::format(format_args!("{text}{}", "tail"));
        assert_eq!(name.to_string(), "x".repeat(MAX_FORMATTED_NAME - 1));
    }
}
