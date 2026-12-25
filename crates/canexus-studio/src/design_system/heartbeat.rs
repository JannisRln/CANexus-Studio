//! A very small ECG line that shows whether values still arrive, for displays
//! whose content may stay the same for a long time.
//!
//! It beats when something new arrived, at most every 1.2 seconds: at a
//! high rate it shows that data flows, not how fast. Without new values the
//! last beat leaves the line, which then stays flat. Beats are green; the
//! line is red when something is wrong and gray when there is nothing to say.

use super::components::StatusKind;
use eframe::egui::{self, emath::GuiRounding as _};

/// Size of the line in logical points.
pub const SIZE: egui::Vec2 = egui::vec2(26.0, 12.0);

/// Shortest time between two beats.
const PERIOD: f64 = 1.2;
/// Time from the right to the left end of the line.
const WINDOW: f64 = 2.4;
/// Redraws while a beat moves; the line moves about one point each time.
const STEP: f64 = 0.08;
/// The beat as offsets in points, time to the right.
const SHAPE: [(f32, f32); 5] = [(0.0, 0.0), (1.5, 1.0), (3.0, -5.0), (4.5, 3.0), (6.0, 0.0)];

/// What the line says about its values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pulse {
    /// Values are fine while they arrive.
    Good,
    /// Values are missing or cannot be used.
    Bad,
    /// Nothing is expected, for example because the measurement is stopped.
    Idle,
}

impl Pulse {
    /// Color of the line; a flat line is never green.
    fn color(self, beating: bool, visuals: &egui::Visuals) -> egui::Color32 {
        match self {
            Self::Good if beating => StatusKind::Success.foreground(visuals),
            Self::Bad => StatusKind::Error.foreground(visuals),
            Self::Good | Self::Idle => visuals.weak_text_color(),
        }
    }
}

/// Beats of one line.
#[derive(Clone, Copy, Debug, Default)]
struct Beats {
    /// What arrived last.
    marker: Option<u64>,
    /// Times of the last beats, newest first.
    times: [Option<f64>; 3],
}

impl Beats {
    /// Takes over what is shown now; a new marker beats unless the last beat
    /// is too recent.
    fn update(&mut self, marker: Option<u64>, now: f64) {
        if marker == self.marker {
            return;
        }
        if self.times[0].is_some_and(|last| now - last < PERIOD) {
            // Kept for later: the marker still differs then.
            return;
        }
        self.marker = marker;
        if marker.is_some() {
            self.times.rotate_right(1);
            self.times[0] = Some(now);
        }
    }

    /// Ages of the beats that are still on the line.
    fn ages(self, now: f64) -> impl Iterator<Item = f64> {
        self.times
            .into_iter()
            .flatten()
            .map(move |time| now - time)
            .filter(|age| (0.0..WINDOW).contains(age))
    }
}

/// Draws the line. `marker` identifies the newest value, for example by its
/// time; every change of it is new data. `label` names the state in words.
pub fn heartbeat(
    ui: &mut egui::Ui,
    id: egui::Id,
    marker: Option<u64>,
    pulse: Pulse,
    label: &str,
) -> egui::Response {
    let now = ui.input(|input| input.time);
    let beats = ui.data_mut(|data| {
        let beats = data.get_temp_mut_or_default::<Beats>(id);
        beats.update(marker, now);
        *beats
    });
    let (rect, response) = ui.allocate_exact_size(SIZE, egui::Sense::hover());
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, label));
    if ui.is_rect_visible(rect) {
        let mut moving = false;
        // On a pixel row, or a flat line would be blurred and pale.
        let base = rect.center().y.round_to_pixel_center(ui.pixels_per_point());
        // From left to right: old beats first.
        let mut points = vec![egui::pos2(rect.left(), base)];
        let mut ages: Vec<f64> = beats.ages(now).collect();
        ages.reverse();
        for age in ages {
            moving = true;
            let start = rect.right() - (age / WINDOW) as f32 * rect.width();
            points.extend(SHAPE.iter().map(|&(x, y)| egui::pos2(start + x, base + y)));
        }
        points.push(egui::pos2(
            points
                .last()
                .map_or(rect.right(), |p| p.x.max(rect.right())),
            base,
        ));
        let color = pulse.color(moving, ui.visuals());
        ui.painter_at(rect)
            .add(egui::Shape::line(points, egui::Stroke::new(1.0, color)));
        if moving || marker != beats.marker {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(STEP));
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_data_beats_steadily_and_silence_is_flat() {
        let mut beats = Beats::default();
        let mut times = Vec::new();
        for step in 0..100_u32 {
            let now = f64::from(step) * 0.05;
            beats.update(Some(u64::from(step)), now);
            if beats.times[0] != times.last().copied() {
                times.extend(beats.times[0]);
            }
        }
        // Five seconds with a value every 50 ms.
        assert!((4..=5).contains(&times.len()), "{times:?}");
        assert!(times.windows(2).all(|pair| pair[1] - pair[0] >= PERIOD));
        for step in 0..100 {
            beats.update(beats.marker, 5.0 + f64::from(step) * 0.05);
        }
        assert_eq!(beats.ages(10.0).count(), 0);
    }

    #[test]
    fn a_value_right_after_a_beat_is_not_forgotten() {
        let mut beats = Beats::default();
        beats.update(Some(1), 0.0);
        beats.update(Some(2), 0.1);
        assert_eq!(beats.times[0], Some(0.0));
        beats.update(Some(2), 1.5);
        assert_eq!(beats.times[0], Some(1.5));
        beats.update(Some(2), 9.0);
        assert_eq!(beats.times[0], Some(1.5));
    }

    #[test]
    fn nothing_to_show_never_beats() {
        let mut beats = Beats::default();
        beats.update(None, 1.0);
        assert_eq!(beats.ages(1.0).count(), 0);
        beats.update(Some(1), 2.0);
        beats.update(None, 4.0);
        assert_eq!(beats.times[0], Some(2.0));
    }

    #[test]
    fn only_arriving_good_values_are_green() {
        for visuals in [egui::Visuals::light(), egui::Visuals::dark()] {
            let green = StatusKind::Success.foreground(&visuals);
            let red = StatusKind::Error.foreground(&visuals);
            assert_eq!(Pulse::Good.color(true, &visuals), green);
            for beating in [false, true] {
                assert_eq!(Pulse::Bad.color(beating, &visuals), red);
                assert!(![green, red].contains(&Pulse::Idle.color(beating, &visuals)));
            }
            assert!(![green, red].contains(&Pulse::Good.color(false, &visuals)));
        }
    }
}
