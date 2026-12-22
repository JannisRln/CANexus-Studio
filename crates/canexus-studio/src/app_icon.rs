//! The product mark: a "C" shaped like a dominant CAN bit around one participant.
//!
//! This is the single source of the launcher mark, the window icon and the files
//! in `assets/icon`, which the Windows executable, the installer and the Linux
//! desktop entry use. It replaces the generic `hub` symbol of the design reference.

use std::sync::{Arc, LazyLock};

use eframe::egui::{self, Color32};

use crate::design_system;

/// Desktop entry and X11/Wayland identity; matches `canexus-studio.desktop`.
pub const APP_ID: &str = "canexus-studio";

/// Side of the square grid that all lengths below refer to.
const GRID: f32 = 64.0;
const CORNER: f32 = 6.4;
/// Centre line of the "C": the outline of a dominant CAN bit, open to the right.
const PULSE: [[f32; 2]; 7] = [
    [48.0, 21.0],
    [43.0, 14.0],
    [26.0, 14.0],
    [14.0, 32.0],
    [26.0, 50.0],
    [43.0, 50.0],
    [48.0, 43.0],
];
const PULSE_WIDTH: f32 = 7.0;
/// The participant and its stub line, which leaves through the opening.
const NODE: [f32; 2] = [33.0, 32.0];
const NODE_RADIUS: f32 = 6.0;
const STUB_END: [f32; 2] = [53.0, 32.0];
const STUB_WIDTH: f32 = 6.0;
/// Colour of the participant; brand artwork, so it is not a theme token.
const ACCENT: Color32 = Color32::from_rgb(0x93, 0xc5, 0xfd);

/// Icon for the main window; the toolkit derives the title bar and taskbar sizes.
static MAIN: LazyLock<Arc<egui::IconData>> = LazyLock::new(|| Arc::new(icon_data(128)));
/// Icon for detached windows, for which the toolkit sets only the small size.
static DETACHED: LazyLock<Arc<egui::IconData>> = LazyLock::new(|| Arc::new(icon_data(32)));

/// Gives the main window the product icon and desktop identity.
pub fn main_window(builder: egui::ViewportBuilder) -> egui::ViewportBuilder {
    builder.with_app_id(APP_ID).with_icon(Arc::clone(&MAIN))
}

/// Gives a detached window the product icon and desktop identity.
pub fn detached_window(builder: egui::ViewportBuilder) -> egui::ViewportBuilder {
    builder.with_app_id(APP_ID).with_icon(Arc::clone(&DETACHED))
}

/// Paints the product mark into the square `rect`.
pub fn paint(painter: &egui::Painter, visuals: &egui::Visuals, rect: egui::Rect) {
    let tokens = design_system::theme_for(visuals);
    let scale = rect.width() / GRID;
    let at = |[x, y]: [f32; 2]| rect.min + egui::vec2(x, y) * scale;
    let line = |points: &[[f32; 2]], width: f32, color| {
        for pair in points.windows(2) {
            let stroke = egui::Stroke::new(width * scale, color);
            painter.line_segment([at(pair[0]), at(pair[1])], stroke);
        }
        for &point in points {
            painter.circle_filled(at(point), width / 2.0 * scale, color);
        }
    };
    painter.rect_filled(rect, CORNER * scale, tokens.primary_container);
    line(&PULSE, PULSE_WIDTH, tokens.on_primary_container);
    line(&[NODE, STUB_END], STUB_WIDTH, ACCENT);
    painter.circle_filled(at(NODE), NODE_RADIUS * scale, ACCENT);
}

/// Uses only exactly rounded operations, so every platform draws equal pixels.
fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

/// Signed distance from `point` to a line with round ends and joins.
fn line_distance(point: [f32; 2], points: &[[f32; 2]], width: f32) -> f32 {
    points
        .windows(2)
        .map(|pair| {
            let [start, end] = [pair[0], pair[1]];
            let line = [end[0] - start[0], end[1] - start[1]];
            let offset = [point[0] - start[0], point[1] - start[1]];
            let along = (offset[0] * line[0] + offset[1] * line[1])
                / (line[0] * line[0] + line[1] * line[1]);
            let along = along.clamp(0.0, 1.0);
            length(offset[0] - line[0] * along, offset[1] - line[1] * along)
        })
        .fold(f32::INFINITY, f32::min)
        - width / 2.0
}

/// Signed distance from `point` to the participant and its stub line.
fn node_distance(point: [f32; 2]) -> f32 {
    (length(point[0] - NODE[0], point[1] - NODE[1]) - NODE_RADIUS).min(line_distance(
        point,
        &[NODE, STUB_END],
        STUB_WIDTH,
    ))
}

/// Signed distance from `point` to the rounded container.
fn container_distance(point: [f32; 2]) -> f32 {
    let [x, y] = point.map(|value| (value - GRID / 2.0).abs() - (GRID / 2.0 - CORNER));
    length(x.max(0.0), y.max(0.0)) + x.max(y).min(0.0) - CORNER
}

/// Renders the mark as straight-alpha RGBA rows, top to bottom.
fn icon_data(side: u32) -> egui::IconData {
    let tokens = design_system::theme_tokens(egui::Theme::Light);
    let coverage = |distance: f32| (0.5 - distance * side as f32 / GRID).clamp(0.0, 1.0);
    let mut rgba = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let point = [x, y].map(|value| (value as f32 + 0.5) * GRID / side as f32);
            let pulse = coverage(line_distance(point, &PULSE, PULSE_WIDTH));
            let node = coverage(node_distance(point));
            let mix = |back: u8, pulse_color: u8, node_color: u8| {
                let blend = |from: f32, to: u8, amount: f32| from + (f32::from(to) - from) * amount;
                let color = blend(f32::from(back), pulse_color, pulse);
                blend(color, node_color, node).round() as u8
            };
            let [back, front]: [Color32; 2] =
                [tokens.primary_container, tokens.on_primary_container];
            rgba.extend([
                mix(back.r(), front.r(), ACCENT.r()),
                mix(back.g(), front.g(), ACCENT.g()),
                mix(back.b(), front.b(), ACCENT.b()),
                (coverage(container_distance(point)) * 255.0).round() as u8,
            ]);
        }
    }
    egui::IconData {
        rgba,
        width: side,
        height: side,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    /// Shell sizes at 100–200 % scaling, plus the large Explorer views.
    const ICO_SIZES: [u32; 8] = [16, 20, 24, 32, 40, 48, 64, 256];

    fn asset(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("assets/icon")
            .join(name)
    }

    /// Windows icon with one uncompressed 32-bit image per size.
    fn ico() -> Vec<u8> {
        let mut directory = vec![0, 0, 1, 0, ICO_SIZES.len() as u8, 0];
        let mut images = Vec::new();
        for side in ICO_SIZES {
            let offset = 6 + 16 * ICO_SIZES.len() + images.len();
            let start = images.len();
            // BITMAPINFOHEADER; the height counts the colour rows and the mask rows.
            images.extend(40_u32.to_le_bytes());
            images.extend(side.to_le_bytes());
            images.extend((side * 2).to_le_bytes());
            images.extend(1_u16.to_le_bytes());
            images.extend(32_u16.to_le_bytes());
            images.extend([0; 24]);
            let icon = icon_data(side);
            let rows = icon.rgba.chunks_exact(side as usize * 4).rev();
            for pixel in rows.clone().flat_map(|row| row.as_chunks::<4>().0) {
                images.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
            // One mask bit per pixel, padded to 32 bits per row; set = transparent.
            for row in rows {
                let mut mask = vec![0_u8; side.div_ceil(32) as usize * 4];
                for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
                    if pixel[3] == 0 {
                        mask[x / 8] |= 0x80 >> (x % 8);
                    }
                }
                images.extend(mask);
            }
            // A side of 256 is stored as 0.
            directory.extend([side as u8, side as u8, 0, 0, 1, 0, 32, 0]);
            directory.extend(((images.len() - start) as u32).to_le_bytes());
            directory.extend((offset as u32).to_le_bytes());
        }
        directory.extend(images);
        directory
    }

    fn svg() -> String {
        let tokens = design_system::theme_tokens(egui::Theme::Light);
        let hex = |c: Color32| format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b());
        let path = |points: &[[f32; 2]]| {
            let points: Vec<_> = points.iter().map(|[x, y]| format!("{x} {y}")).collect();
            format!("M{}", points.join("L"))
        };
        let [node_x, node_y] = NODE;
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{GRID}" height="{GRID}" viewBox="0 0 {GRID} {GRID}">
  <rect width="{GRID}" height="{GRID}" rx="{CORNER}" fill="{back}"/>
  <g fill="none" stroke-linecap="round" stroke-linejoin="round">
    <path d="{pulse}" stroke="{front}" stroke-width="{PULSE_WIDTH}"/>
    <path d="{stub}" stroke="{accent}" stroke-width="{STUB_WIDTH}"/>
  </g>
  <circle cx="{node_x}" cy="{node_y}" r="{NODE_RADIUS}" fill="{accent}"/>
</svg>
"#,
            back = hex(tokens.primary_container),
            front = hex(tokens.on_primary_container),
            accent = hex(ACCENT),
            pulse = path(&PULSE),
            stub = path(&[NODE, STUB_END]),
        )
    }

    #[test]
    fn icon_files_match_the_product_mark() {
        let hint = "run the ignored test `write_icon_files` after changing the mark";
        assert!(
            fs::read(asset("canexus-studio.ico")).unwrap() == ico(),
            "{hint}"
        );
        let committed = fs::read_to_string(asset("canexus-studio.svg")).unwrap();
        assert_eq!(committed.replace("\r\n", "\n"), svg(), "{hint}");
    }

    #[test]
    #[ignore = "writes assets/icon; run only after changing the mark"]
    fn write_icon_files() {
        fs::write(asset("canexus-studio.ico"), ico()).unwrap();
        fs::write(asset("canexus-studio.svg"), svg()).unwrap();
    }

    #[test]
    fn the_mark_has_the_same_colours_in_both_themes() {
        let [light, dark] =
            [egui::Theme::Light, egui::Theme::Dark].map(design_system::theme_tokens);
        assert_eq!(light.primary_container, dark.primary_container);
        assert_eq!(light.on_primary_container, dark.on_primary_container);
    }

    #[test]
    fn every_window_kind_has_the_icon_and_desktop_identity() {
        for (window, side) in [
            (main_window as fn(egui::ViewportBuilder) -> _, 128),
            (detached_window, 32),
        ] {
            let builder: egui::ViewportBuilder = window(egui::ViewportBuilder::default());
            assert_eq!(builder.app_id.as_deref(), Some(APP_ID));
            let icon = builder.icon.unwrap();
            assert_eq!((icon.width, icon.height), (side, side));
            assert_eq!(icon.rgba.len(), (side * side * 4) as usize);
            assert_eq!(icon.rgba[3], 0, "the corner is transparent");
            // A repeated builder must not replace the icon every frame.
            let again = window(egui::ViewportBuilder::default()).icon.unwrap();
            assert!(Arc::ptr_eq(&icon, &again));
        }
    }
}
