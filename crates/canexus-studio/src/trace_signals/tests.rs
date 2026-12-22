use super::*;
use crate::dbc_library::{import_text, ChannelScope};
use canexus_core::{
    can::{CanFrame, CanFrameFlags},
    dbc::DbcSourceId,
    event::{EventDirection, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
};
use std::sync::Arc;

const FIXTURE: &str = "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
BO_ 256 Scaled: 8 ECU\n \
SG_ Temp : 0|16@1- (0.5,-10) [-100|100] \"degC\" ECU\n \
SG_ Mode : 16|8@1+ (1,0) [0|3] \"\" ECU\n \
SG_ Be : 31|16@0+ (1,0) [0|65535] \"rpm\" ECU\n\n\
BO_ 512 Muxed: 4 ECU\n \
SG_ Sel M : 0|8@1+ (1,0) [0|255] \"\" ECU\n \
SG_ A m0 : 8|8@1+ (1,0) [0|255] \"A_u\" ECU\n \
SG_ B m1 : 8|8@1+ (2,0) [0|255] \"B_u\" ECU\n\n\
VAL_ 256 Mode 0 \"Off\" 1 \"On\" ;\n";

fn slots(scope: ChannelScope, enabled: bool) -> Vec<DbcSlot> {
    let entry = import_text(
        DbcSourceId::new(1),
        "fixture.dbc".into(),
        None,
        FIXTURE,
        false,
    )
    .expect("fixture imports");
    vec![DbcSlot {
        entry: Arc::new(entry),
        scope,
        enabled,
    }]
}

fn event(id: u16, channel: u32, data: &[u8]) -> Observed<CanFrame> {
    let frame = CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        data.len() as u8,
        data,
    )
    .unwrap();
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: 1,
        },
        channel: ChannelId::new(channel),
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(0),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame,
    }
}

fn entries(signals: FrameSignals) -> (String, String, Vec<SignalEntry>) {
    match signals {
        FrameSignals::Matched {
            message,
            origin,
            entries,
            ..
        } => (message, origin, entries),
        FrameSignals::NoMatch => panic!("expected a match"),
    }
}

#[test]
fn scaled_signed_value_table_and_motorola() {
    // Temp raw 0xFFF6 = -10 -> -10*0.5-10 = -15; Mode 1 = On; Be big-endian 0x1234.
    let data = [0xF6, 0xFF, 0x01, 0x12, 0x34, 0, 0, 0];
    let (message, origin, list) = entries(decode_frame(
        &slots(ChannelScope::All, true),
        &event(256, 0, &data),
        64,
    ));
    assert_eq!(message, "Scaled");
    assert!(
        origin.contains("fixture.dbc") && origin.contains("slot 1"),
        "{origin}"
    );
    assert_eq!(list[0].line(), "Temp = -15 degC");
    assert_eq!(list[0].outcome.as_ref().unwrap().raw, "-10");
    assert_eq!(list[1].line(), "Mode = 1 (On)");
    assert_eq!(list[2].outcome.as_ref().unwrap().raw, "4660");
    assert_eq!(list[2].line(), "Be = 4660 rpm");
}

#[test]
fn only_active_multiplexed_signals_are_listed() {
    let slots = slots(ChannelScope::All, true);
    let (_, _, list) = entries(decode_frame(&slots, &event(512, 0, &[1, 7, 0, 0]), 64));
    let names: Vec<_> = list.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Sel", "B"]);
    assert_eq!(list[1].line(), "B = 14 B_u");
    let (_, _, list) = entries(decode_frame(&slots, &event(512, 0, &[2, 7, 0, 0]), 64));
    assert_eq!(list.len(), 1, "no selected multiplexed signal is active");
}

#[test]
fn short_payload_fails_per_signal_without_panic() {
    let (_, _, list) = entries(decode_frame(
        &slots(ChannelScope::All, true),
        &event(256, 0, &[0xF6, 0xFF]),
        64,
    ));
    assert!(list[0].outcome.is_ok());
    let error = list[1].outcome.as_ref().unwrap_err();
    assert!(error.contains("too short"), "{error}");
    assert!(list[1].line().contains("unavailable"));
}

#[test]
fn no_match_follows_enabled_scope_and_id() {
    assert_eq!(
        decode_frame(&slots(ChannelScope::All, true), &event(999, 0, &[0]), 8),
        FrameSignals::NoMatch
    );
    assert_eq!(
        decode_frame(&slots(ChannelScope::All, false), &event(256, 0, &[0; 8]), 8),
        FrameSignals::NoMatch
    );
    assert_eq!(
        decode_frame(
            &slots(ChannelScope::Channel(1), true),
            &event(256, 0, &[0; 8]),
            8
        ),
        FrameSignals::NoMatch
    );
    assert_eq!(child_lines(&FrameSignals::NoMatch).len(), 1);
}

#[test]
fn name_column_and_inspector_share_one_lookup() {
    let slots = slots(ChannelScope::All, true);
    let id = CanId::standard(256).unwrap();
    assert_eq!(
        crate::trace_format::dbc_message_name(&slots, ChannelId::new(0), id),
        Some("Scaled")
    );
}

#[test]
fn child_lines_are_capped_and_bounded() {
    let (_, _, list) = entries(decode_frame(
        &slots(ChannelScope::All, true),
        &event(256, 0, &[0; 8]),
        2,
    ));
    assert_eq!(list.len(), 2);
}

#[test]
fn separate_comparison_cells_show_numeric_symbolic_and_unknown_values() {
    let dbc = slots(ChannelScope::All, true);
    let (_, _, old) = entries(decode_frame(&dbc, &event(256, 0, &[0; 8]), 64));
    let (_, _, new) = entries(decode_frame(
        &dbc,
        &event(256, 0, &[2, 0, 1, 0, 0, 0, 0, 0]),
        64,
    ));
    assert_eq!(
        comparison_cells(&new[0], Ok(&old)),
        ["-10 degC", "-9 degC", "+1 degC"]
    );
    assert_eq!(
        comparison_cells(&new[1], Ok(&old)),
        ["0 (Off)", "1 (On)", "Off → On"]
    );
    assert_eq!(
        comparison_cells(&new[0], Err("history gap")),
        ["Unavailable: history gap", "-9 degC", "Unknown"]
    );
    let (_, _, old_mux) = entries(decode_frame(&dbc, &event(512, 0, &[0, 7, 0, 0]), 64));
    let (_, _, new_mux) = entries(decode_frame(&dbc, &event(512, 0, &[1, 7, 0, 0]), 64));
    assert_eq!(
        comparison_cells(&new_mux[1], Ok(&old_mux)),
        [
            "Unavailable: signal inactive or missing",
            "14 B_u",
            "Unknown"
        ]
    );
}

#[test]
fn comparison_header_counts_as_one_virtual_line_without_changing_cached_count() {
    let dbc = slots(ChannelScope::All, true);
    let event = event(256, 0, &[0; 8]);
    let rows = [TraceRow::new(&event)];
    let merged = Merged::new(&rows, &[], false);
    let key = (event.id.source, event.id.sequence);
    let mut expansion = Expansion::default();
    expansion.toggle(key);
    expansion.record_count(&key, 3);

    let compared = build_layout(&expansion, &rows, &merged, &dbc);
    assert_eq!(compared.total(1), 5);
    assert_eq!(
        compared.visible_lines(1, 1..3),
        [
            Line::Child { item: 0, index: 0 },
            Line::Child { item: 0, index: 1 },
        ]
    );
    assert_eq!(expansion.child_count(&key, 1), 3);
}

#[test]
fn expansion_is_bounded_and_cleared() {
    let mut state = Expansion::default();
    for sequence in 0..(MAX_EXPANDED as u64 + 10) {
        state.toggle((SourceId::new(1), sequence));
    }
    assert_eq!(state.len(), MAX_EXPANDED);
    assert!(!state.is_expanded(&(SourceId::new(1), 0)), "oldest dropped");
    assert!(state.is_expanded(&(SourceId::new(1), MAX_EXPANDED as u64 + 9)));
    state.toggle((SourceId::new(1), MAX_EXPANDED as u64 + 9));
    assert!(!state.is_expanded(&(SourceId::new(1), MAX_EXPANDED as u64 + 9)));
    state.clear();
    assert_eq!(state.len(), 0);
    assert!(!state.active());
    state.toggle((SourceId::new(1), 5));
    assert!(state.active(), "expansion remains available after clear");
}

#[test]
fn new_views_are_collapsed_and_expand_independently() {
    let mut first = Expansion::default();
    let mut second = Expansion::default();
    let key = (SourceId::new(1), 3);
    assert!(!first.active());
    assert!(!first.is_expanded(&key));
    first.toggle(key);
    assert!(first.active());
    assert!(first.is_expanded(&key));
    assert!(!second.active());
    second.toggle(key);
    first.toggle(key);
    assert!(!first.is_expanded(&key));
    assert!(second.is_expanded(&key));
}

#[test]
fn measured_child_count_replaces_the_estimate() {
    let mut state = Expansion::default();
    let key = (SourceId::new(1), 3);
    state.toggle(key);
    assert_eq!(state.child_count(&key, 5), 5);
    assert!(state.record_count(&key, 2));
    assert!(!state.record_count(&key, 2));
    assert_eq!(state.child_count(&key, 5), 2);
}

#[test]
fn line_layout_maps_display_lines_to_items() {
    // Items 0..6; item 1 has 2 children, item 3 has 1.
    let layout = LineLayout::new(vec![
        Block {
            merged_index: 3,
            children: 1,
        },
        Block {
            merged_index: 1,
            children: 2,
        },
    ]);
    assert_eq!(layout.total(6), 9);
    let owners: Vec<_> = (0..9).map(|line| layout.item_at(line)).collect();
    assert_eq!(owners, [0, 1, 1, 1, 2, 3, 3, 4, 5]);
    assert_eq!(layout.line_of(0), 0);
    assert_eq!(layout.line_of(2), 4);
    assert_eq!(layout.line_of(4), 7);
    assert_eq!(layout.children_of(1), 2);
    assert_eq!(layout.children_of(2), 0);
    assert_eq!(LineLayout::default().item_at(7), 7);
}

#[test]
fn estimate_uses_signal_count_or_one() {
    let slots = slots(ChannelScope::All, true);
    assert_eq!(
        estimated_child_lines(&slots, ChannelId::new(0), CanId::standard(256).unwrap()),
        3
    );
    assert_eq!(
        estimated_child_lines(&slots, ChannelId::new(0), CanId::standard(7).unwrap()),
        1
    );
}

#[test]
fn only_visible_lines_are_produced() {
    let layout = LineLayout::new(vec![
        Block {
            merged_index: 10,
            children: 5,
        },
        Block {
            merged_index: 50,
            children: 5,
        },
    ]);
    let lines = layout.visible_lines(100, 0..20);
    assert_eq!(lines.len(), 20);
    assert!(lines.contains(&Line::Child { item: 10, index: 4 }));
    assert!(
        !lines
            .iter()
            .any(|line| matches!(line, Line::Child { item: 50, .. })),
        "off-screen expansion is not decoded"
    );
    // Window starting inside a child block resumes at the right child.
    let lines = layout.visible_lines(100, 13..16);
    assert_eq!(
        lines,
        [
            Line::Child { item: 10, index: 2 },
            Line::Child { item: 10, index: 3 },
            Line::Child { item: 10, index: 4 },
        ]
    );
    assert_eq!(layout.visible_lines(100, 110..120), Vec::new());
    let tail = layout.visible_lines(100, 100..110);
    assert_eq!(tail.len(), 10);
    assert_eq!(tail[0], Line::Item(90));
}

#[test]
fn inline_signal_focus_is_exact_and_clears_on_session_reset() {
    let dbc = slots(ChannelScope::All, true);
    let first = event(256, 0, &[0; 8]);
    let focus = SignalFocus::new(&first, &dbc, "Temp").unwrap();
    let (_, definition) = focus.resolve(&first, &dbc).unwrap();
    assert_eq!(definition.name, "Temp");
    assert_eq!(definition.unit, "degC");
    assert_eq!(definition.layout.bit_length(), 16);
    assert_eq!((definition.minimum, definition.maximum), (-100.0, 100.0));
    assert!(focus.target.is_signal());
    let mut later = first;
    later.id.sequence += 1;
    assert!(focus.resolve(&later, &dbc).is_none());
    assert!(focus.resolve(&first, &[]).is_none());
    assert!(SignalFocus::new(&first, &dbc, "Missing").is_none());

    let mut expansion = Expansion {
        focused_signal: Some(focus),
        ..Expansion::default()
    };
    expansion.clear();
    assert!(expansion.focused_signal.is_none());
}

#[test]
fn signal_selection_rejects_scope_reload_and_provider_changes() {
    let mut dbc = slots(ChannelScope::All, true);
    let frame = event(256, 0, &[0; 8]);
    let focus = SignalFocus::new(&frame, &dbc, "Temp").unwrap();
    let revision = source_revision(&frame, &dbc);

    // Scope changes do not replace the imported entry or its generation.
    dbc[0].scope = ChannelScope::Channel(0);
    assert!(focus.resolve(&frame, &dbc).is_none());
    assert_ne!(source_revision(&frame, &dbc), revision);

    dbc[0].scope = ChannelScope::All;
    assert!(focus.resolve(&frame, &dbc).is_some());
    dbc[0].enabled = false;
    assert!(focus.resolve(&frame, &dbc).is_none());
    dbc[0].enabled = true;

    // Re-importing the same resource creates a different interpretation.
    let replacement = slots(ChannelScope::All, true);
    assert!(focus.resolve(&frame, &replacement).is_none());
    assert_ne!(source_revision(&frame, &replacement), revision);

    // A higher-priority provider cannot silently replace the selected one.
    dbc.insert(0, replacement[0].clone());
    assert!(focus.resolve(&frame, &dbc).is_none());
}

#[test]
fn visible_item_blocks_partition_a_large_virtual_trace_without_losing_children() {
    let layout = LineLayout::new(vec![
        Block {
            merged_index: 500_000,
            children: 4,
        },
        Block {
            merged_index: 500_002,
            children: 2,
        },
    ]);
    let visible = layout.visible_lines(1_000_000, 500_002..500_010);
    assert_eq!(visible.len(), 8);
    let mut remaining = visible.as_slice();
    assert_eq!(
        take_item_lines(&mut remaining, 500_000),
        &[
            Line::Child {
                item: 500_000,
                index: 1,
            },
            Line::Child {
                item: 500_000,
                index: 2,
            },
            Line::Child {
                item: 500_000,
                index: 3,
            },
        ]
    );
    assert_eq!(
        take_item_lines(&mut remaining, 500_001),
        &[Line::Item(500_001)]
    );
    assert_eq!(
        take_item_lines(&mut remaining, 500_002),
        &[
            Line::Item(500_002),
            Line::Child {
                item: 500_002,
                index: 0,
            },
            Line::Child {
                item: 500_002,
                index: 1,
            },
        ]
    );
    assert_eq!(
        take_item_lines(&mut remaining, 500_003),
        &[Line::Item(500_003)]
    );
    assert!(remaining.is_empty());
}

#[test]
fn live_end_offset_counts_child_lines() {
    let layout = LineLayout::new(vec![Block {
        merged_index: 2,
        children: 4,
    }]);
    assert_eq!(live_end_offset(layout.total(10), 26.0), 14.0 * 26.0);
}

#[test]
fn virtual_trace_rows_keep_constant_pitch_at_different_scroll_positions() {
    use canexus_studio::design_system::{configure_density, configure_theme, Density};

    const TOTAL: usize = 2048;
    for density in [Density::Compact, Density::Comfortable] {
        for (height, offset_row) in [(360.0, 0), (760.0, 1500)] {
            let context = egui::Context::default();
            configure_theme(&context);
            configure_density(&context, density);
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000.0, height),
                    )),
                    ..Default::default()
                };
                let mut frame_output = context.run_ui(input, |ui| {
                    egui::ScrollArea::horizontal().show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 3.0);
                        let row_height = line_height(ui);
                        let pitch = row_height + ui.spacing().item_spacing.y;
                        assert_eq!(pitch, density.metrics().table_row);
                        ui.spacing_mut().interact_size.y = row_height;
                        let output = egui::ScrollArea::vertical()
                            .content_margin(egui::Margin::ZERO)
                            .vertical_scroll_offset(offset_row as f32 * pitch)
                            .show_rows(ui, row_height, TOTAL, |ui, visible| {
                                assert!(visible.len() > 3 && visible.len() < 100);
                                assert_eq!(visible.start, offset_row);
                                let mut previous: Option<f32> = None;
                                for index in visible {
                                    let expected_top = ui.cursor().top();
                                    let builder = row_builder(ui, ui.make_persistent_id(index));
                                    let row = ui.scope_builder(builder, |ui| {
                                        ui.add_sized(
                                            [110.0, row_height],
                                            egui::Button::new(index.to_string()).truncate(),
                                        );
                                        ui.add_sized(
                                            [120.0, row_height],
                                            egui::Label::new("CAN 1").truncate(),
                                        );
                                    });
                                    let rect = row.response.rect;
                                    assert!((rect.top() - expected_top).abs() < 1.0);
                                    assert!((rect.height() - row_height).abs() < 1.0);
                                    if let Some(top) = previous {
                                        assert!((rect.top() - top - pitch).abs() < 1.0);
                                    }
                                    previous = Some(rect.top());
                                }
                            });
                        let expected_height = TOTAL as f32 * pitch - ui.spacing().item_spacing.y;
                        assert!((output.content_size.y - expected_height).abs() < 1.0);
                    });
                });
                frame_output.textures_delta.clear();
            }
        }
    }
}

#[test]
fn inspector_lists_dbc_cycle_time_and_description() {
    let entry = import_text(
        canexus_core::dbc::DbcSourceId::new(7),
        "demo".into(),
        None,
        crate::dbc_library::DEMO_DBC,
        false,
    )
    .unwrap();
    let engine = entry.message(CanId::standard(0x123).unwrap()).unwrap();
    assert_eq!(
        message_doc_lines(engine),
        [
            "DBC cycle time 300 ms",
            "Description: Engine status of the demo ECU (fabricated).",
        ]
    );
    let brake = entry.message(CanId::standard(0x456).unwrap()).unwrap();
    assert!(message_doc_lines(brake).is_empty());
}

#[test]
fn alternative_interpretations_follow_priority_enable_and_scope() {
    // Three DBCs define 0x100 with different scalings; the first enabled one
    // covering the channel is the default, the rest are alternatives.
    let other = |id: u64, name: &str, factor: &str, scope| {
        let text = format!(
            "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
             BO_ 256 {name}: 8 ECU\n SG_ Raw : 0|8@1+ ({factor},0) [0|1000] \"\" ECU\n"
        );
        DbcSlot {
            entry: Arc::new(
                import_text(
                    DbcSourceId::new(id),
                    format!("{name}.dbc"),
                    None,
                    &text,
                    false,
                )
                .unwrap(),
            ),
            scope,
            enabled: true,
        }
    };
    let mut set = slots(ChannelScope::All, true);
    set.push(other(2, "Doubled", "2", ChannelScope::All));
    set.push(other(3, "OnlyCh1", "3", ChannelScope::Channel(1)));
    set.push(other(4, "Disabled", "4", ChannelScope::All));
    set[3].enabled = false;
    let frame = event(0x100, 0, &[5, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(entries(decode_frame(&set, &frame, 8)).0, "Scaled");
    assert_eq!(alternative_count(&set, &frame), 1);
    let alternatives = alternative_frames(&set, &frame, 8);
    assert_eq!(alternatives.len(), 1);
    let (message, origin, signals) = entries(alternatives.into_iter().next().unwrap());
    assert_eq!(message, "Doubled");
    assert_eq!(origin, "Doubled.dbc (slot 2, all channels)");
    assert_eq!(signals[0].line(), "Raw = 10");
    // Channel 1 also sees the channel-scoped DBC, in priority order.
    let frame = event(0x100, 1, &[5, 0, 0, 0, 0, 0, 0, 0]);
    let names: Vec<_> = alternative_frames(&set, &frame, 8)
        .into_iter()
        .map(|alternative| entries(alternative).0)
        .collect();
    assert_eq!(names, ["Doubled", "OnlyCh1"]);
    // Disabling the default promotes the next one and leaves no duplicate.
    set[0].enabled = false;
    let frame = event(0x100, 0, &[5, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(entries(decode_frame(&set, &frame, 8)).0, "Doubled");
    assert_eq!(alternative_count(&set, &frame), 0);
    assert!(alternative_frames(&set, &frame, 8).is_empty());
    // An identifier only one DBC defines has no alternatives.
    assert_eq!(alternative_count(&set, &event(0x200, 0, &[0; 4])), 0);
}

#[test]
fn inspector_renders_collapsed_and_open_alternatives() {
    let text = "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
                BO_ 256 Other: 8 ECU\n SG_ Raw : 0|8@1+ (1,0) [0|255] \"\" ECU\n";
    let mut set = slots(ChannelScope::All, true);
    set.push(DbcSlot {
        entry: Arc::new(
            import_text(DbcSourceId::new(2), "other.dbc".into(), None, text, false).unwrap(),
        ),
        scope: ChannelScope::All,
        enabled: true,
    });
    let frame = event(0x100, 0, &[5, 0, 0, 0, 0, 0, 0, 0]);
    let context = egui::Context::default();
    for open in [false, true] {
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            if open {
                let id = ui.make_persistent_id("inspector-dbc-alternatives");
                egui::collapsing_header::CollapsingState::load_with_default_open(
                    ui.ctx(),
                    id,
                    true,
                )
                .store(ui.ctx());
            }
            inspector_section(ui, &frame, &set);
        });
        output.textures_delta.clear();
    }
}

#[test]
fn raw_cells_show_exact_signal_bits_and_position() {
    use canexus_core::dbc::signal::{DbcSignedness, DbcValueType};

    let layout = |start, length, order, sign| DbcSignalLayout::new(start, length, order, sign);
    let cells = |layout: DbcSignalLayout, data: &[u8]| {
        let raw = layout.decode_signal_payload(data).unwrap();
        raw_cells(&SignalEntry {
            name: "Signal".into(),
            unit: String::new(),
            layout,
            outcome: Ok(SignalValue {
                physical: String::new(),
                numeric: 0.0,
                raw: format_raw(raw),
                raw_hex: format_raw_hex(raw, layout),
                label: None,
            }),
        })
        .map(|(text, _)| text)
    };
    let intel = layout(0, 16, DbcByteOrder::Intel, DbcSignedness::Unsigned).unwrap();
    assert_eq!(cells(intel, &[0x51, 0x06]), ["0x0651", "0|16"]);
    let motorola = layout(7, 12, DbcByteOrder::Motorola, DbcSignedness::Unsigned).unwrap();
    assert_eq!(cells(motorola, &[0x12, 0x34]), ["0x123", "7|12"]);
    // Only the signal's own bits, not the sign extension.
    let signed = layout(4, 5, DbcByteOrder::Intel, DbcSignedness::Signed).unwrap();
    assert_eq!(cells(signed, &[0xF0, 0x01]), ["0x1F", "4|5"]);
    let wide = layout(0, 64, DbcByteOrder::Intel, DbcSignedness::Signed).unwrap();
    assert_eq!(cells(wide, &[0xFF; 8])[0], "0xFFFFFFFFFFFFFFFF");
    let float = layout(0, 32, DbcByteOrder::Intel, DbcSignedness::Signed)
        .unwrap()
        .with_value_type(DbcValueType::Float32)
        .unwrap();
    assert_eq!(cells(float, &1.5f32.to_le_bytes())[0], "0x3FC00000");

    let failed = SignalEntry {
        name: "Signal".into(),
        unit: String::new(),
        layout: intel,
        outcome: Err("payload too short".into()),
    };
    let [raw, bits] = raw_cells(&failed);
    assert_eq!(raw.0, "—");
    assert!(raw.1.contains("payload too short"));
    assert_eq!(bits.0, "0|16");
}

#[test]
fn j1939_frames_of_any_sender_are_decoded_filtered_and_bound_by_group() {
    use crate::trace_filter_groups::{FilterGroups, FilterKind, Target};

    let text = "BO_ 2364540158 EEC1: 8 ECU\n \
         SG_ EngSpeed : 24|16@1+ (0.125,0) [0|8031] \"rpm\" ECU\n\
         BA_DEF_ \"ProtocolType\" STRING ;\nBA_ \"ProtocolType\" \"J1939\";\n";
    let slots = vec![DbcSlot {
        entry: Arc::new(
            import_text(DbcSourceId::new(1), "j1939.dbc".into(), None, text, false).unwrap(),
        ),
        scope: ChannelScope::All,
        enabled: true,
    }];
    let frame = |id: u32| {
        let mut event = event(1, 0, &[]);
        event.value = CanFrame::new(
            CanId::extended(id).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &[0, 0, 0, 0, 32, 0, 0, 0],
        )
        .unwrap();
        event
    };
    let (engine, other, foreign) = (frame(0x0CF0_0400), frame(0x18F0_0401), frame(0x0CF0_0500));
    let (message, _, list) = entries(decode_frame(&slots, &engine, 8));
    assert_eq!(message, "EEC1");
    assert_eq!(list[0].line(), "EngSpeed = 1024 rpm");
    assert_eq!(decode_frame(&slots, &foreign, 8), FrameSignals::NoMatch);
    let found = find_message(&slots, other.channel, other.value.id())
        .unwrap()
        .1;
    assert_eq!(
        parameter_group_line(found, other.value.id()).as_deref(),
        Some("J1939 PGN 61444 (F004) · from 01 · priority 6")
    );

    // A signal taken from a frame names the definition, so it also binds in
    // displays and selects the group of every sender.
    let target = signal_target(&engine, &slots, "EngSpeed").unwrap();
    assert_eq!(target.id, 0x0CF0_04FE);
    let mut groups = FilterGroups::default();
    groups.add_to_kind(FilterKind::Pass, &[target]).unwrap();
    let signal = groups.compile(&slots).unwrap();
    assert!(signal.matches(&slots, &engine) && signal.matches(&slots, &other));
    assert!(!signal.matches(&slots, &foreign));

    // A frame rule keeps its exact identifier and separates the senders.
    let mut groups = FilterGroups::default();
    groups
        .add_to_kind(FilterKind::Stop, &[Target::frame(&engine)])
        .unwrap();
    let exact = groups.compile(&slots).unwrap();
    assert!(!exact.matches(&slots, &engine) && exact.matches(&slots, &other));

    let focus = SignalFocus::new(&engine, &slots, "EngSpeed").unwrap();
    assert!(focus.resolve(&engine, &slots).is_some());
}
