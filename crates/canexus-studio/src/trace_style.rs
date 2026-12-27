//! Color and symbols of Trace rows (DEV-025, REQ-TRACE-016/019, REQ-UX-024).
//!
//! Color separates what needs attention from ordinary traffic. The kind of a
//! row follows from the same typed name that the Name column shows, so the
//! symbol, the color and the text always agree. Color never stands alone:
//! every kind has its own symbol and explanation. Everything here is
//! presentation; frames, filters, order and recording stay unchanged.

use std::collections::HashMap;

use canexus_core::{can::CanFrame, event::Observed};
use canexus_studio::design_system::{self, ThemeTokens};
use eframe::egui::{self, Color32};
use serde::{Deserialize, Serialize};

use crate::trace_projection::{MessageIdentity, TraceRow};

/// Width in points of the symbol cell next to the disclosure control.
const SYMBOL_WIDTH: f32 = 18.0;
/// Width in points of everything before the first column of a row.
pub(crate) const LEAD_WIDTH: f32 = crate::trace_signals::DISCLOSURE_WIDTH + SYMBOL_WIDTH;
/// Width in points of the bar that marks a selected or colored row.
const BAR_WIDTH: f32 = 3.0;

/// What one Trace row is, derived from its typed interpretation.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum RowKind {
    /// A message defined in an enabled DBC or by J1939.
    Message,
    /// A frame without any interpretation.
    Raw,
    DiagnosticRequest,
    DiagnosticResponse,
    /// Negative response 0x78: the ECU needs more time.
    DiagnosticPending,
    DiagnosticNegative,
    /// ISO-TP consecutive and flow control frames, J1939 transport frames.
    Transport,
    /// XCP command, answer, event or service request.
    Xcp,
    /// XCP measurement and stimulation data.
    XcpData,
    XcpError,
    BusError,
    /// Controller state with limited or no participation on the bus.
    BusWarning,
    BusActive,
}

/// Emphasis of a row; resolved to a color by the theme.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Tone {
    Normal,
    /// Supporting traffic that must not compete with messages.
    Quiet,
    Accent,
    Good,
    Caution,
    Bad,
}

impl RowKind {
    #[cfg(test)]
    const ALL: [Self; 13] = [
        Self::Message,
        Self::Raw,
        Self::DiagnosticRequest,
        Self::DiagnosticResponse,
        Self::DiagnosticPending,
        Self::DiagnosticNegative,
        Self::Transport,
        Self::Xcp,
        Self::XcpData,
        Self::XcpError,
        Self::BusError,
        Self::BusWarning,
        Self::BusActive,
    ];

    /// Explanation of the symbol.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Message => "Message of a DBC or of J1939",
            Self::Raw => "Frame without a definition",
            Self::DiagnosticRequest => "Diagnostic or J1939 request",
            Self::DiagnosticResponse => "Positive response",
            Self::DiagnosticPending => "Response pending",
            Self::DiagnosticNegative => "Negative response",
            Self::Transport => "Transport frame of a longer message",
            Self::Xcp => "XCP command or answer",
            Self::XcpData => "XCP measurement data",
            Self::XcpError => "XCP error",
            Self::BusError => "Bus error",
            Self::BusWarning => "Controller state: bus problem",
            Self::BusActive => "Controller state: error active",
        }
    }

    const fn tone(self) -> Tone {
        match self {
            // Without a DBC every frame is Raw; its data must stay readable.
            Self::Message | Self::Raw | Self::Xcp => Tone::Normal,
            Self::Transport | Self::XcpData => Tone::Quiet,
            Self::DiagnosticRequest => Tone::Accent,
            Self::DiagnosticResponse | Self::BusActive => Tone::Good,
            Self::DiagnosticPending | Self::BusWarning => Tone::Caution,
            Self::DiagnosticNegative | Self::XcpError | Self::BusError => Tone::Bad,
        }
    }

    /// Text color of the cells that say what the row means.
    pub(crate) fn text_color(self, theme: &ThemeTokens) -> Color32 {
        match self.tone() {
            Tone::Normal => theme.on_surface,
            Tone::Quiet => theme.on_surface_variant,
            Tone::Accent => theme.primary,
            Tone::Good => theme.success,
            Tone::Caution => theme.warning,
            Tone::Bad => theme.error,
        }
    }

    /// Background of rows that report a failure, so that they are found while
    /// scrolling.
    pub(crate) fn tint(self, theme: &ThemeTokens) -> Option<Color32> {
        (self.tone() == Tone::Bad).then(|| {
            theme
                .surface_container_lowest
                .lerp_to_gamma(theme.error_container, 0.45)
        })
    }

    /// Draws the symbol cell; the explanation is shown on hover.
    pub(crate) fn symbol(self, ui: &mut egui::Ui, height: f32) {
        let (rect, response) =
            ui.allocate_exact_size(egui::vec2(SYMBOL_WIDTH, height), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            let theme = design_system::theme_for(ui.visuals());
            let color = match self.tone() {
                Tone::Normal => theme.on_surface_variant,
                _ => self.text_color(&theme),
            };
            self.paint(ui.painter(), rect.center(), egui::Stroke::new(1.2, color));
        }
        response.on_hover_text(self.label());
    }

    /// One distinct outline per meaning, about 11 points wide.
    fn paint(self, painter: &egui::Painter, center: egui::Pos2, stroke: egui::Stroke) {
        let line = |points: &[(f32, f32)]| {
            painter.add(egui::Shape::line(
                points
                    .iter()
                    .map(|&(x, y)| center + egui::vec2(x, y))
                    .collect(),
                stroke,
            ));
        };
        let envelope = [
            (-5.5, -3.5),
            (5.5, -3.5),
            (5.5, 3.5),
            (-5.5, 3.5),
            (-5.5, -3.5),
        ];
        match self {
            Self::Message => {
                line(&envelope);
                line(&[(-5.5, -3.5), (0.0, 1.0), (5.5, -3.5)]);
            }
            Self::Raw => line(&envelope),
            Self::DiagnosticRequest => {
                line(&[(-5.0, 0.0), (5.0, 0.0)]);
                line(&[(1.5, -3.5), (5.0, 0.0), (1.5, 3.5)]);
            }
            Self::DiagnosticResponse => line(&[(-4.5, 0.0), (-1.5, 3.5), (4.5, -3.5)]),
            Self::DiagnosticPending => {
                for x in [-4.0, 0.0, 4.0] {
                    painter.circle_filled(center + egui::vec2(x, 0.0), 1.4, stroke.color);
                }
            }
            Self::DiagnosticNegative | Self::XcpError => {
                line(&[(-3.5, -3.5), (3.5, 3.5)]);
                line(&[(3.5, -3.5), (-3.5, 3.5)]);
            }
            Self::Transport => {
                line(&[(-2.0, -4.0), (-2.0, 1.0), (4.0, 1.0)]);
            }
            Self::Xcp | Self::XcpData => {
                line(&[
                    (0.0, -4.5),
                    (4.5, 0.0),
                    (0.0, 4.5),
                    (-4.5, 0.0),
                    (0.0, -4.5),
                ]);
            }
            Self::BusError => {
                line(&[(0.0, -4.5), (5.0, 4.0), (-5.0, 4.0), (0.0, -4.5)]);
                line(&[(0.0, -1.5), (0.0, 1.0)]);
                painter.circle_filled(center + egui::vec2(0.0, 2.5), 0.8, stroke.color);
            }
            Self::BusWarning | Self::BusActive => {
                painter.circle_stroke(center, 4.0, stroke);
                if self == Self::BusActive {
                    painter.circle_filled(center, 1.6, stroke.color);
                } else {
                    line(&[(-2.8, 2.8), (2.8, -2.8)]);
                }
            }
        }
    }
}

/// Background of the selected row.
pub(crate) fn selected_fill(theme: &ThemeTokens) -> Color32 {
    // The dark canvas needs the deeper container to keep light text readable.
    let dark = theme.on_surface.r() > theme.surface.r();
    let accent = if dark {
        theme.primary_container
    } else {
        theme.primary
    };
    theme
        .surface_container_lowest
        .lerp_to_gamma(accent, if dark { 0.42 } else { 0.16 })
}

/// Paints the bar at the left edge of a selected or colored row.
pub(crate) fn paint_bar(ui: &egui::Ui, row: egui::Rect, color: Color32) {
    ui.painter()
        .rect_filled(row.with_max_x(row.left() + BAR_WIDTH), 0.0, color);
}

/// Color the user gives to a message: the shared signal hues, so that it
/// cannot be mistaken for a status.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MessageColor {
    Blue,
    Green,
    Amber,
    Magenta,
    Violet,
    Cyan,
}

impl MessageColor {
    /// Every color, in the order of the signal palette.
    pub(crate) const ALL: [Self; 6] = [
        Self::Blue,
        Self::Green,
        Self::Amber,
        Self::Magenta,
        Self::Violet,
        Self::Cyan,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Blue => "Blue",
            Self::Green => "Green",
            Self::Amber => "Amber",
            Self::Magenta => "Magenta",
            Self::Violet => "Violet",
            Self::Cyan => "Cyan",
        }
    }

    pub(crate) fn color(self, visuals: &egui::Visuals) -> Color32 {
        design_system::signal_style_for(self as usize, visuals).color
    }

    /// Row background in this color.
    pub(crate) fn tint(self, visuals: &egui::Visuals) -> Color32 {
        design_system::theme_for(visuals)
            .surface_container_lowest
            .lerp_to_gamma(
                self.color(visuals),
                if visuals.dark_mode { 0.20 } else { 0.13 },
            )
    }
}

/// Most colored messages per view; bounds the saved settings.
pub(crate) const MAX_COLORED: usize = 64;

/// The color of one message (channel, identifier and frame format) in one
/// Trace view.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ColoredMessage {
    channel: u32,
    id: u32,
    extended: bool,
    color: MessageColor,
}

impl ColoredMessage {
    fn matches(&self, event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        event.channel.get() == self.channel
            && id.raw() == self.id
            && id.is_extended() == self.extended
    }
}

/// The color the user gave to the message of `event`.
pub(crate) fn message_color(
    colored: &[ColoredMessage],
    event: &Observed<CanFrame>,
) -> Option<MessageColor> {
    colored
        .iter()
        .find(|message| message.matches(event))
        .map(|message| message.color)
}

/// Colors the message of `event`, or removes its color. Returns false if the
/// view already has [`MAX_COLORED`] colored messages.
pub(crate) fn set_message_color(
    colored: &mut Vec<ColoredMessage>,
    event: &Observed<CanFrame>,
    color: Option<MessageColor>,
) -> bool {
    let position = colored.iter().position(|message| message.matches(event));
    match (position, color) {
        (Some(index), Some(color)) => colored[index].color = color,
        (Some(index), None) => {
            colored.remove(index);
        }
        (None, Some(color)) => {
            if colored.len() >= MAX_COLORED {
                return false;
            }
            let id = event.value.id();
            colored.push(ColoredMessage {
                channel: event.channel.get(),
                id: id.raw(),
                extended: id.is_extended(),
                color,
            });
        }
        (None, None) => {}
    }
    true
}

/// Keeps one color per message, at most [`MAX_COLORED`].
pub(crate) fn sanitize_colors(colored: Vec<ColoredMessage>) -> Vec<ColoredMessage> {
    let mut kept: Vec<ColoredMessage> = Vec::new();
    for message in colored {
        let known = kept.iter().any(|other| {
            (other.channel, other.id, other.extended)
                == (message.channel, message.id, message.extended)
        });
        if !known && kept.len() < MAX_COLORED {
            kept.push(message);
        }
    }
    kept
}

/// Which payload bytes of a row changed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ByteChanges {
    /// One bit per payload byte; CAN FD has at most 64.
    changed: u64,
    /// Without an earlier frame no byte is known to be unchanged.
    compared: bool,
}

/// Seconds for which a changed byte stays emphasized in a live view. A byte
/// that changes only now and then would otherwise flicker unnoticed.
const BYTE_HOLD: f64 = 1.0;
/// Messages tracked at once; more restart the emphasis, not the data.
const MAX_TRACKED: usize = 2048;

#[derive(Clone, Copy, Debug)]
struct ShownBytes {
    sequence: u64,
    length: usize,
    bytes: [u8; 64],
    changed_at: [f64; 64],
}

/// Payloads that a Fixed view showed last, per message.
#[derive(Debug, Default)]
pub(crate) struct ShownPayloads(HashMap<MessageIdentity, ShownBytes>);

impl ShownPayloads {
    /// Changed bytes of a drawn Fixed `row` at presentation time `now`: those
    /// that differ from the previous frame of the message and those that
    /// changed on screen within [`BYTE_HOLD`]. Also returns the seconds until
    /// the first held byte is due.
    pub(crate) fn changes(&mut self, row: &TraceRow<'_>, now: f64) -> (ByteChanges, Option<f64>) {
        let mut result = previous_changes(row);
        let data = row.event.value.data();
        let sequence = row.event.id.sequence;
        if self.0.len() > MAX_TRACKED {
            self.0.clear();
        }
        let shown = self
            .0
            .entry(MessageIdentity::from(row.event))
            .or_insert_with(|| first_shown(sequence, data));
        if sequence < shown.sequence {
            // Paged back or a new measurement: nothing on screen changed.
            *shown = first_shown(sequence, data);
        } else if sequence > shown.sequence {
            for (index, &byte) in data.iter().enumerate().take(64) {
                if index >= shown.length || shown.bytes[index] != byte {
                    shown.changed_at[index] = now;
                }
                shown.bytes[index] = byte;
            }
            shown.length = data.len().min(64);
            shown.sequence = sequence;
        }
        let mut due: Option<f64> = None;
        for (index, changed_at) in shown.changed_at.iter().take(shown.length).enumerate() {
            let remaining = changed_at + BYTE_HOLD - now;
            if remaining > 0.0 {
                result.changed |= 1 << index;
                due = Some(due.map_or(remaining, |due| due.min(remaining)));
            }
        }
        (result, due)
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }
}

fn first_shown(sequence: u64, data: &[u8]) -> ShownBytes {
    let length = data.len().min(64);
    let mut bytes = [0; 64];
    bytes[..length].copy_from_slice(&data[..length]);
    ShownBytes {
        sequence,
        length,
        bytes,
        changed_at: [f64::NEG_INFINITY; 64],
    }
}

/// Bytes that differ from the previous comparable frame of the message.
pub(crate) fn previous_changes(row: &TraceRow<'_>) -> ByteChanges {
    let Ok(previous) = crate::trace_change::comparable_previous(row) else {
        return ByteChanges::default();
    };
    let previous = previous.value.data();
    let changed = row
        .event
        .value
        .data()
        .iter()
        .enumerate()
        .take(64)
        .filter(|&(index, byte)| previous.get(index) != Some(byte))
        .fold(0, |changed, (index, _)| changed | (1 << index));
    ByteChanges {
        changed,
        compared: true,
    }
}

/// The Data cell with changed bytes in the accent color and unchanged ones
/// muted, or all in `plain` if nothing was compared. The bytes in `signal`
/// belong to the selected signal and are filled. `None` if there is nothing to
/// tell apart. `text` is one word per byte.
pub(crate) fn data_text(
    text: &str,
    changes: ByteChanges,
    signal: u64,
    plain: Color32,
    theme: &ThemeTokens,
) -> Option<egui::text::LayoutJob> {
    if !changes.compared && signal == 0 {
        return None;
    }
    let in_signal = |index: usize| index < 64 && signal & (1 << index) != 0;
    let font = design_system::TypographyRole::MonoMd.font();
    let mut job = egui::text::LayoutJob::default();
    for (index, word) in text.split_inclusive(' ').enumerate() {
        let changed = index < 64 && changes.changed & (1 << index) != 0;
        let color = if !changes.compared {
            plain
        } else if changed {
            theme.primary
        } else {
            theme.on_surface_variant
        };
        let format = egui::TextFormat::simple(font.clone(), color);
        if !in_signal(index) {
            job.append(word, 0.0, format);
            continue;
        }
        let filled = egui::TextFormat {
            color: theme.on_primary,
            background: theme.primary,
            ..format.clone()
        };
        // The fill joins the bytes of the signal and ends with the last one.
        let byte = word.trim_end();
        job.append(byte, 0.0, filled.clone());
        let gap = if in_signal(index + 1) { filled } else { format };
        job.append(&word[byte.len()..], 0.0, gap);
    }
    Some(job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::test_event;
    use canexus_core::can::{CanFrameFlags, CanId};

    fn frame(sequence: u64, data: &[u8]) -> Observed<CanFrame> {
        let mut event = test_event(sequence);
        event.value = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            u8::try_from(data.len()).unwrap(),
            data,
        )
        .unwrap();
        event
    }

    fn row<'a>(
        event: &'a Observed<CanFrame>,
        previous: Option<&'a Observed<CanFrame>>,
    ) -> TraceRow<'a> {
        TraceRow {
            previous,
            ..TraceRow::new(event)
        }
    }

    fn luminance(color: Color32) -> f32 {
        let [r, g, b, _] = egui::Rgba::from(color).to_array();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }

    fn contrast(a: Color32, b: Color32) -> f32 {
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn every_row_text_is_readable_on_every_row_background() {
        for visuals in [egui::Visuals::light(), egui::Visuals::dark()] {
            let theme = design_system::theme_for(&visuals);
            let mut fills = vec![
                theme.surface_container_lowest,
                theme.surface_container_low,
                theme.surface_container_high,
                selected_fill(&theme),
            ];
            fills.extend(MessageColor::ALL.map(|color| color.tint(&visuals)));
            for kind in RowKind::ALL {
                let own = fills.iter().copied().chain(kind.tint(&theme));
                for fill in own {
                    for text in [
                        kind.text_color(&theme),
                        theme.on_surface,
                        theme.on_surface_variant,
                        theme.tertiary,
                    ] {
                        let ratio = contrast(text, fill);
                        assert!(
                            ratio >= 4.5,
                            "{kind:?} dark={} {text:?} on {fill:?}: {ratio:.2}",
                            visuals.dark_mode
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn selection_failure_and_user_colors_stand_out_from_ordinary_rows() {
        for visuals in [egui::Visuals::light(), egui::Visuals::dark()] {
            let theme = design_system::theme_for(&visuals);
            let distance = |a: Color32, b: Color32| -> u32 {
                a.to_array()
                    .iter()
                    .zip(b.to_array())
                    .map(|(&a, b)| u32::from(a.abs_diff(b)))
                    .sum()
            };
            let mut special = vec![
                selected_fill(&theme),
                RowKind::BusError.tint(&theme).unwrap(),
            ];
            special.extend(MessageColor::ALL.map(|color| color.tint(&visuals)));
            for (index, &fill) in special.iter().enumerate() {
                for ordinary in [theme.surface_container_lowest, theme.surface_container_low] {
                    assert!(distance(fill, ordinary) >= 20, "{fill:?} {ordinary:?}");
                }
                assert!(!special[..index].contains(&fill));
            }
        }
    }

    #[test]
    fn a_message_has_one_color_and_the_number_is_bounded() {
        let mut colored = Vec::new();
        let first = frame(1, &[1]);
        assert_eq!(message_color(&colored, &first), None);
        assert!(set_message_color(
            &mut colored,
            &first,
            Some(MessageColor::Amber)
        ));
        assert!(set_message_color(
            &mut colored,
            &first,
            Some(MessageColor::Cyan)
        ));
        assert_eq!(colored.len(), 1);
        assert_eq!(
            message_color(&colored, &frame(9, &[2])),
            Some(MessageColor::Cyan)
        );
        let mut other_channel = first;
        other_channel.channel = canexus_core::event::ChannelId::new(7);
        assert_eq!(message_color(&colored, &other_channel), None);
        assert!(set_message_color(&mut colored, &first, None));
        assert!(colored.is_empty());

        for channel in 0..MAX_COLORED {
            let mut event = first;
            event.channel =
                canexus_core::event::ChannelId::new(u32::try_from(channel).unwrap() + 10);
            assert!(set_message_color(
                &mut colored,
                &event,
                Some(MessageColor::Blue)
            ));
        }
        assert!(!set_message_color(
            &mut colored,
            &first,
            Some(MessageColor::Blue)
        ));
        let mut twice = colored.clone();
        twice.extend(colored.iter().copied());
        assert_eq!(sanitize_colors(twice), colored);
    }

    #[test]
    fn bytes_are_compared_with_the_previous_frame() {
        let (old, new) = (frame(1, &[1, 2, 3]), frame(2, &[1, 9, 3, 4]));
        assert_eq!(previous_changes(&row(&new, None)), ByteChanges::default());
        assert_eq!(
            previous_changes(&row(&new, Some(&old))),
            ByteChanges {
                changed: 0b1010,
                compared: true,
            },
            "a byte the previous frame did not have is a change"
        );
        let gap = TraceRow {
            gap_since_previous: true,
            ..row(&new, Some(&old))
        };
        assert_eq!(previous_changes(&gap), ByteChanges::default());
    }

    #[test]
    fn a_changed_byte_stays_emphasized_for_a_moment() {
        let (a, b, c) = (frame(1, &[1, 2]), frame(2, &[1, 7]), frame(3, &[1, 7]));
        let mut shown = ShownPayloads::default();
        let (first, due) = shown.changes(&row(&a, None), 0.0);
        assert_eq!((first, due), (ByteChanges::default(), None));
        let (changed, due) = shown.changes(&row(&b, Some(&a)), 1.0);
        assert_eq!(changed.changed, 0b10);
        assert_eq!(due, Some(BYTE_HOLD));
        let (held, _) = shown.changes(&row(&c, Some(&b)), 1.5);
        assert_eq!(held.changed, 0b10, "the next equal frame does not hide it");
        let (settled, due) = shown.changes(&row(&c, Some(&b)), 2.5);
        assert_eq!((settled.changed, due), (0, None));
        let (back, _) = shown.changes(&row(&a, None), 2.6);
        assert_eq!(back.changed, 0, "paging back is not a change");
    }

    #[test]
    fn data_words_keep_the_exact_cell_text() {
        let theme = design_system::theme_for(&egui::Visuals::light());
        let changes = ByteChanges {
            changed: 0b10,
            compared: true,
        };
        let plain = theme.on_surface;
        let job = data_text("01 FF 03", changes, 0, plain, &theme).unwrap();
        assert_eq!(job.text, "01 FF 03");
        let colors: Vec<_> = job
            .sections
            .iter()
            .map(|section| section.format.color)
            .collect();
        assert_eq!(
            colors,
            [
                theme.on_surface_variant,
                theme.primary,
                theme.on_surface_variant
            ]
        );
        let none = ByteChanges::default();
        assert_eq!(data_text("01", none, 0, plain, &theme), None);
    }

    #[test]
    fn the_bytes_of_the_selected_signal_are_filled_without_a_gap() {
        for visuals in [egui::Visuals::light(), egui::Visuals::dark()] {
            let theme = design_system::theme_for(&visuals);
            let plain = theme.on_surface;
            let filled = |job: &egui::text::LayoutJob| -> String {
                job.sections
                    .iter()
                    .filter(|section| section.format.background == theme.primary)
                    .map(|section| &job.text[section.byte_range.start.0..section.byte_range.end.0])
                    .collect()
            };
            // Also without a previous frame to compare with, and in decimal.
            let none = ByteChanges::default();
            let job = data_text("1 255 3 40", none, 0b0110, plain, &theme).unwrap();
            assert_eq!(job.text, "1 255 3 40");
            assert_eq!(filled(&job), "255 3");
            assert_eq!(job.sections[0].format.color, plain);

            let changes = ByteChanges {
                changed: 0b1001,
                compared: true,
            };
            let job = data_text("01 FF 03 04", changes, 0b1000, plain, &theme).unwrap();
            assert_eq!(job.text, "01 FF 03 04");
            assert_eq!(filled(&job), "04");
            assert_eq!(job.sections[0].format.color, theme.primary);
            assert!(contrast(theme.on_primary, theme.primary) >= 4.5);
            assert!(contrast(theme.primary, selected_fill(&theme)) >= 3.0);
        }
    }
}
