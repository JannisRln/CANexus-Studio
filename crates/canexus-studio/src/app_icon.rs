//! The product mark: one bus hub connected to five participants.
//!
//! The geometry follows the `hub` mark of the welcome and title bar design
//! reference. It is the single source of the launcher mark, the window icon and
//! the files in `assets/icon`, which the Windows executable, the installer and
//! the Linux desktop entry use.

use std::sync::{Arc, LazyLock};

use eframe::egui::{self, Color32};

use crate::design_system;

/// Desktop entry and X11/Wayland identity; matches `canexus-studio.desktop`.
pub const APP_ID: &str = "canexus-studio";

// All lengths are fractions of the icon side.
const CORNER: f32 = 0.1;
const HUB: [f32; 2] = [0.5, 0.53];
/// Outer radius of the hub ring.
const HUB_RADIUS: f32 = 0.125;
const NODE_RADIUS: f32 = 0.08;
const STROKE: f32 = 0.055;
/// Participants on a regular pentagon around the hub, the first one on top.
const NODES: [[f32; 2]; 5] = [
    [0.5, 0.22],
    [0.795, 0.434],
    [0.6825, 0.781],
    [0.3175, 0.781],
    [0.205, 0.434],
];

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
    let side = rect.width();
    let at = |[x, y]: [f32; 2]| rect.min + egui::vec2(x, y) * side;
    let ink = tokens.on_primary_container;
    let stroke = egui::Stroke::new(STROKE * side, ink);
    painter.rect_filled(rect, CORNER * side, tokens.primary_container);
    for node in NODES {
        painter.line_segment([at(spoke_start(node)), at(node)], stroke);
        painter.circle_filled(at(node), NODE_RADIUS * side, ink);
    }
    painter.circle_stroke(at(HUB), (HUB_RADIUS - STROKE / 2.0) * side, stroke);
}

/// Start of a spoke on the centre line of the hub ring.
fn spoke_start(node: [f32; 2]) -> [f32; 2] {
    let [dx, dy] = [node[0] - HUB[0], node[1] - HUB[1]];
    let scale = (HUB_RADIUS - STROKE / 2.0) / length(dx, dy);
    [HUB[0] + dx * scale, HUB[1] + dy * scale]
}

/// Uses only exactly rounded operations, so every platform draws equal pixels.
fn length(x: f32, y: f32) -> f32 {
    (x * x + y * y).sqrt()
}

/// Signed distance from `point` to the white part of the mark.
fn ink_distance(point: [f32; 2]) -> f32 {
    let from = |[x, y]: [f32; 2]| length(point[0] - x, point[1] - y);
    let mut distance = (from(HUB) - (HUB_RADIUS - STROKE / 2.0)).abs() - STROKE / 2.0;
    for node in NODES {
        let start = spoke_start(node);
        let spoke = [node[0] - start[0], node[1] - start[1]];
        let along = ((point[0] - start[0]) * spoke[0] + (point[1] - start[1]) * spoke[1])
            / (spoke[0] * spoke[0] + spoke[1] * spoke[1]);
        let along = along.clamp(0.0, 1.0);
        let nearest = [start[0] + spoke[0] * along, start[1] + spoke[1] * along];
        distance = distance
            .min(from(nearest) - STROKE / 2.0)
            .min(from(node) - NODE_RADIUS);
    }
    distance
}

/// Signed distance from `point` to the rounded container.
fn container_distance(point: [f32; 2]) -> f32 {
    let [x, y] = point.map(|value| (value - 0.5).abs() - (0.5 - CORNER));
    length(x.max(0.0), y.max(0.0)) + x.max(y).min(0.0) - CORNER
}

/// Renders the mark as straight-alpha RGBA rows, top to bottom.
fn icon_data(side: u32) -> egui::IconData {
    let tokens = design_system::theme_tokens(egui::Theme::Light);
    let coverage = |distance: f32| (0.5 - distance * side as f32).clamp(0.0, 1.0);
    let mut rgba = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let point = [x, y].map(|value| (value as f32 + 0.5) / side as f32);
            let ink = coverage(ink_distance(point));
            let mix = |back: u8, front: u8| {
                (f32::from(back) + (f32::from(front) - f32::from(back)) * ink).round() as u8
            };
            let [back, front]: [Color32; 2] =
                [tokens.primary_container, tokens.on_primary_container];
            rgba.extend([
                mix(back.r(), front.r()),
                mix(back.g(), front.g()),
                mix(back.b(), front.b()),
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
    use std::{fmt::Write as _, fs, path::PathBuf};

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
        let u = |value: f32| format!("{:.2}", value * 64.0);
        let ink = hex(tokens.on_primary_container);
        let mut out = String::from(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"64\" viewBox=\"0 0 64 64\">\n",
        );
        writeln!(
            out,
            "  <rect width=\"64\" height=\"64\" rx=\"{}\" fill=\"{}\"/>",
            u(CORNER),
            hex(tokens.primary_container)
        )
        .unwrap();
        writeln!(
            out,
            "  <g fill=\"none\" stroke=\"{ink}\" stroke-width=\"{}\">",
            u(STROKE)
        )
        .unwrap();
        for node in NODES {
            let start = spoke_start(node);
            writeln!(
                out,
                "    <path d=\"M{} {}L{} {}\"/>",
                u(start[0]),
                u(start[1]),
                u(node[0]),
                u(node[1])
            )
            .unwrap();
        }
        writeln!(
            out,
            "    <circle cx=\"{}\" cy=\"{}\" r=\"{}\"/>\n  </g>\n  <g fill=\"{ink}\">",
            u(HUB[0]),
            u(HUB[1]),
            u(HUB_RADIUS - STROKE / 2.0)
        )
        .unwrap();
        for [x, y] in NODES {
            writeln!(
                out,
                "    <circle cx=\"{}\" cy=\"{}\" r=\"{}\"/>",
                u(x),
                u(y),
                u(NODE_RADIUS)
            )
            .unwrap();
        }
        out.push_str("  </g>\n</svg>\n");
        out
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
