//! Passive, user-defined byte view. Never infer a negotiated DAQ layout.
use super::{components, egui, Snapshot, StatusKind, XcpView};
use canexus_core::{
    can::{CanFormat, CanId},
    event::ChannelId,
    xcp::{
        can_transport::{CanEndpoint, Config, TxPadding},
        scalar::{Codec, ScalarType, Width},
        ByteOrder, State,
    },
    SourceId,
};

const LIMIT: usize = 256;
const TYPES: [(ScalarType, &str); 8] = [
    (ScalarType::Unsigned(Width::One), "U8"),
    (ScalarType::Signed(Width::One), "I8"),
    (ScalarType::Unsigned(Width::Two), "U16"),
    (ScalarType::Signed(Width::Two), "I16"),
    (ScalarType::Unsigned(Width::Four), "U32"),
    (ScalarType::Signed(Width::Four), "I32"),
    (ScalarType::Float32, "F32"),
    (ScalarType::Float64, "F64"),
];

#[derive(Debug)]
pub(super) struct Preview {
    pid: String,
    offset: usize,
    kind: usize,
    big_endian: bool,
    fd: bool,
}

impl Default for Preview {
    fn default() -> Self {
        Self {
            pid: String::new(),
            offset: 1,
            kind: 0,
            big_endian: false,
            fd: false,
        }
    }
}

struct Sample {
    sequence: u64,
    value: Option<f64>,
}

impl Preview {
    pub(super) fn select_classic_pid(&mut self, pid: u8) {
        self.pid = format!("{pid:02X}");
        self.fd = false;
    }

    fn codec(&self) -> Codec {
        Codec::new(
            TYPES[self.kind].0,
            if self.big_endian {
                ByteOrder::BigEndian
            } else {
                ByteOrder::LittleEndian
            },
        )
    }

    fn field_controls(&mut self, ui: &mut egui::Ui, min: usize, max: usize) {
        components::numeric_field(
            ui,
            "Byte offset",
            egui::DragValue::new(&mut self.offset).range(min..=max),
        );
        egui::ComboBox::from_id_salt("preview-type")
            .selected_text(TYPES[self.kind].1)
            .show_ui(ui, |ui| {
                for (i, (_, name)) in TYPES.iter().enumerate() {
                    ui.selectable_value(&mut self.kind, i, *name);
                }
            });
        components::checkbox(ui, &mut self.big_endian, "Big-endian");
    }

    fn decode(&self, sequence: u64, bytes: &[u8], codec: Codec) -> Sample {
        let value = bytes
            .get(self.offset..self.offset + codec.kind().bytes())
            .and_then(|field| codec.decode(field).ok())
            .and_then(|raw| codec.exact_number(raw).ok())
            .filter(|value| value.is_finite());
        Sample { sequence, value }
    }

    pub(super) fn show_live(
        &mut self,
        ui: &mut egui::Ui,
        first: usize,
        samples: &[(u64, canexus_core::can::CanFrame)],
    ) {
        if !(1..8).contains(&first) {
            ui.label("No usable Classic CAN data offset.");
            return;
        }
        self.offset = self.offset.clamp(first, 7);
        ui.small(format!("Raw field · data starts at byte {first}. Choose the type and byte order from the ECU layout."));
        ui.horizontal_wrapped(|ui| self.field_controls(ui, first, 7));
        let codec = self.codec();
        if self.offset + codec.kind().bytes() > 8 {
            components::status(
                ui,
                StatusKind::Warning,
                "The selected field exceeds the Classic CAN payload.",
            );
            return;
        }
        if samples.is_empty() {
            ui.label("Waiting for first PID data…");
            return;
        }
        let points: Vec<_> = samples
            .iter()
            .map(|(seq, frame)| self.decode(*seq, frame.data(), codec))
            .collect();
        plot(ui, &points);
    }

    fn samples(&self, view: &XcpView, snapshot: &Snapshot) -> Result<Vec<Sample>, &'static str> {
        let (master, slave, source) = view.route()?;
        let source = source
            .ok_or("Choose one capture source from Observed routes to isolate the signal.")?;
        if self.pid.len() > 2 || !self.pid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Use one or two hexadecimal digits for the PID.");
        }
        let pid = u8::from_str_radix(&self.pid, 16)
            .ok()
            .filter(|pid| *pid <= 0xfb)
            .ok_or("Enter an absolute data PID in hex (00–FB). FC–FF are reserved.")?;
        let id = |raw| {
            if view.extended {
                CanId::extended(raw)
            } else {
                CanId::standard(u16::try_from(raw).ok()?)
            }
        };
        let endpoint = CanEndpoint::new(Config {
            source: SourceId::new(source),
            channel: ChannelId::new(view.channel),
            request_id: id(master).ok_or("Invalid master ID")?,
            response_id: id(slave).ok_or("Invalid slave ID")?,
            format: if self.fd {
                CanFormat::Fd
            } else {
                CanFormat::Classic
            },
            max_dlc: if self.fd { 15 } else { 8 },
            bit_rate_switch: false,
            padding: TxPadding::Minimal { byte: 0 },
        })
        .map_err(|_| "Check the CAN endpoint settings.")?;
        let codec = self.codec();
        let end = self.offset + codec.kind().bytes();
        if end > usize::from(endpoint.limits().max_dto) {
            return Err("The field exceeds the selected frame capacity. Check the offset, type and CAN FD setting.");
        }
        let mut points: Vec<_> = snapshot
            .rows
            .iter()
            .rev()
            .filter_map(|row| {
                let bytes = endpoint.receive(row, State::Disconnected).ok()??;
                if bytes.first() != Some(&pid) {
                    return None;
                }
                Some(self.decode(row.id.sequence, bytes, codec))
            })
            .take(LIMIT)
            .collect();
        points.reverse();
        Ok(points)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, view: &XcpView, snapshot: &Snapshot) {
        ui.strong("Passive signal preview");
        ui.small("Slave RX only · current page · raw values. Use a known absolute PID layout. Offset 0 is the PID. Account for timestamps and padding yourself.");
        ui.horizontal_wrapped(|ui| {
            components::text_field(
                ui,
                "PID (hex)",
                egui::TextEdit::singleline(&mut self.pid)
                    .char_limit(8)
                    .desired_width(42.0)
                    .hint_text("00–FB"),
                false,
            );
            self.field_controls(ui, 1, 63);
            components::checkbox(ui, &mut self.fd, "CAN FD");
        });
        if snapshot.receiver_loss != 0 {
            components::status(
                ui,
                StatusKind::Warning,
                "Capture loss detected. Samples may be missing.",
            );
        }
        let points = match self.samples(view, snapshot) {
            Ok(points) => points,
            Err(hint) => {
                components::empty_state(ui, hint);
                return;
            }
        };
        if points.is_empty() {
            components::empty_state(ui, "No matching RX data on this page. Check the slave ID, PID and frame format in Packet monitor.");
            return;
        }
        plot(ui, &points);
    }
}

fn plot(ui: &mut egui::Ui, points: &[Sample]) {
    let values = points.iter().filter_map(|sample| sample.value);
    let count = values.clone().count();
    if count < points.len() {
        ui.label(format!(
            "{} missing values (short frame or non-finite number).",
            points.len() - count
        ));
    }
    if count == 0 {
        return;
    }
    let low = values.clone().fold(f64::INFINITY, f64::min);
    let high = values.fold(f64::NEG_INFINITY, f64::max);
    let latest = points
        .last()
        .and_then(|p| p.value)
        .map_or_else(|| "—".into(), |v| v.to_string());
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("Latest  {latest}"));
        ui.label(format!("Min  {low}"));
        ui.label(format!("Max  {high}"));
        ui.label(format!("{count} valid"));
    });
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().max(1.0), 155.0),
        egui::Sense::hover(),
    );
    if rect.width() < 12.0 {
        return;
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, ui.visuals().extreme_bg_color);
    let area = rect.shrink(5.0);
    let scale = low.abs().max(high.abs());
    let last = points.len() - 1;
    let hovered = response.hover_pos().map(|pos| {
        (((pos.x - area.left()) / area.width()).clamp(0.0, 1.0) * last as f32).round() as usize
    });
    for (index, point) in points.iter().enumerate() {
        let x = area.left() + area.width() * index as f32 / last.max(1) as f32;
        let selected = hovered == Some(index);
        if selected {
            painter.vline(
                x,
                area.y_range(),
                ui.visuals().widgets.noninteractive.bg_stroke,
            );
        }
        if let Some(value) = point.value {
            // Scale first so opposite finite f64 extremes cannot overflow.
            let fraction = if low == high {
                0.5
            } else {
                (value / scale - low / scale) / (high / scale - low / scale)
            };
            let y = area.bottom() - area.height() * fraction as f32;
            painter.circle_filled(
                egui::pos2(x, y),
                if selected { 4.0 } else { 2.0 },
                ui.visuals().hyperlink_color,
            );
        }
    }
    if let Some(index) = hovered {
        let sample = &points[index];
        response.on_hover_text(format!(
            "Sequence {} · {}",
            sample.sequence,
            sample
                .value
                .map_or_else(|| "Missing".into(), |v| v.to_string())
        ));
    }
    ui.small(
        "Oldest to newest by packet order · up to 256 matches · spacing does not represent time.",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrame, CanFrameFlags},
        event::{EventDirection, Observed, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    fn row(data: &[u8], format: CanFormat) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 1,
            },
            channel: ChannelId::new(2),
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x601).unwrap(),
                CanFrameFlags {
                    format,
                    bit_rate_switch: false,
                    error_state_indicator: false,
                    remote: false,
                },
                if data.len() == 12 {
                    9
                } else {
                    data.len() as u8
                },
                data,
            )
            .unwrap(),
        }
    }

    fn view() -> XcpView {
        XcpView {
            channel: 2,
            request_id: "600".into(),
            response_id: "601".into(),
            source: "1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn exact_rx_route_and_pid_only_with_gaps_and_byte_order() {
        let good = row(&[7, 1, 2], CanFormat::Classic);
        let mut foreign = good;
        foreign.id.source = SourceId::new(3);
        let mut tx = good;
        tx.direction = EventDirection::Tx;
        let mut other = good;
        other.channel = ChannelId::new(1);
        let snapshot = Snapshot {
            rows: vec![
                foreign,
                tx,
                other,
                row(&[7, 1, 2], CanFormat::Fd),
                row(&[8, 1, 2], CanFormat::Classic),
                good,
                row(&[7], CanFormat::Classic),
            ]
            .into(),
            ..Default::default()
        };
        let mut preview = Preview {
            pid: "07".into(),
            kind: 2,
            ..Default::default()
        };
        let points = preview.samples(&view(), &snapshot).unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].value, Some(513.0));
        assert_eq!(points[1].value, None);
        preview.big_endian = true;
        assert_eq!(
            preview.samples(&view(), &snapshot).unwrap()[0].value,
            Some(258.0)
        );
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            preview.show(ui, &view(), &snapshot)
        });
        output.textures_delta.clear();
    }

    #[test]
    fn fd_float_and_reserved_pid_boundaries() {
        let mut data = [0; 12];
        data[8..].copy_from_slice(&12.5_f32.to_le_bytes());
        let valid = row(&data, CanFormat::Fd);
        data[8..].copy_from_slice(&f32::NAN.to_le_bytes());
        let snapshot = Snapshot {
            rows: vec![valid, row(&data, CanFormat::Fd)].into(),
            ..Default::default()
        };
        let mut preview = Preview {
            pid: "00".into(),
            offset: 8,
            kind: 6,
            ..Default::default()
        };
        assert!(preview.samples(&view(), &snapshot).is_err());
        preview.fd = true;
        let samples = preview.samples(&view(), &snapshot).unwrap();
        assert_eq!(samples[0].value, Some(12.5));
        assert_eq!(samples[1].value, None);
        let mut any = view();
        any.source.clear();
        assert!(preview.samples(&any, &snapshot).is_err());
        for pid in ["FC", "ff", "100", "+1", ""] {
            preview.pid = pid.into();
            assert!(preview.samples(&view(), &snapshot).is_err());
        }
    }

    #[test]
    fn newest_matches_are_bounded_and_in_capture_order() {
        let mut rows = vec![row(&[0, 1], CanFormat::Classic); LIMIT + 10];
        for (index, event) in rows.iter_mut().enumerate() {
            event.id.sequence = index as u64;
        }
        let snapshot = Snapshot {
            rows: rows.into(),
            ..Default::default()
        };
        let preview = Preview {
            pid: "0".into(),
            ..Default::default()
        };
        let points = preview.samples(&view(), &snapshot).unwrap();
        assert_eq!(points.len(), LIMIT);
        assert_eq!(points[0].sequence, 10);
        assert_eq!(points[LIMIT - 1].sequence, LIMIT as u64 + 9);
    }
    #[test]
    fn live_plot_skips_timestamp_and_uses_selected_byte_order() {
        let sample = row(&[3, 0x42, 1, 2], CanFormat::Classic);
        let mut live = Preview {
            kind: 2,
            big_endian: true,
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            live.show_live(ui, 2, &[(9, sample.value)]);
        });
        output.textures_delta.clear();
        assert_eq!(live.offset, 2);
        let result = live.decode(9, sample.value.data(), live.codec());
        assert_eq!(result.sequence, 9);
        assert_eq!(result.value, Some(258.0));
    }
}
