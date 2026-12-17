//! Native monitor discovery and conservative floating-window recovery.
//!
//! egui reports desktop positions in the reporting viewport's logical points.
//! The legacy layout recovery path requires one common scale. Native viewport
//! observations instead project a physical topology into that viewport's own
//! effective points. No rectangle in one window's points is compared with
//! a rectangle in another window's points.

use std::{
    borrow::Cow,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use craft_ui::docking::{Layout, Monitor};
use eframe::egui;

use crate::Panel;

const REFRESH: Duration = Duration::from_secs(2);
const INITIAL_GRACE: Duration = Duration::from_millis(500);
const MAX_MONITORS: usize = 64;
const SCALE_TOLERANCE: f32 = 0.001;
const MIN_WIDTH: f32 = 160.0;
const MIN_HEIGHT: f32 = 100.0;
const MAX_SIZE: f32 = 16_384.0;
const BAR_HEIGHT: f32 = 18.0;
const REACHABLE_WIDTH: f32 = 40.0;

#[derive(Clone, Debug)]
struct PhysicalMonitor {
    name: Option<String>,
    position: [i32; 2],
    size: [u32; 2],
    scale: f32,
}

#[derive(Default)]
pub(crate) struct MonitorTracker {
    pending: Option<Receiver<Vec<PhysicalMonitor>>>,
    discard_pending: bool,
    started: Option<Instant>,
    sample: Option<Arc<Vec<PhysicalMonitor>>>,
    previous: Vec<Monitor>,
}

pub(crate) struct MonitorUpdate {
    pub(crate) monitors: Vec<Monitor>,
    pub(crate) waiting: bool,
    pub(crate) recovered: usize,
    physical: Option<Arc<Vec<PhysicalMonitor>>>,
}

/// Effective conversion between physical desktop pixels and one viewport's points.
/// OS DPI and interface zoom must both be valid; neither is inferred from another window.
#[derive(Clone, Copy, Debug)]
struct DesktopScale(f32);

impl DesktopScale {
    fn new(native: f32, zoom: f32) -> Option<Self> {
        let effective = native * zoom;
        (native.is_finite()
            && native > 0.0
            && zoom.is_finite()
            && zoom > 0.0
            && effective.is_finite()
            && effective > 0.0)
            .then_some(Self(effective))
    }

    fn px_to_pt(self, pixels: f32) -> f32 {
        pixels / self.0
    }

    fn pt_to_px(self, points: f32) -> f32 {
        points * self.0
    }
}

/// A native observation carries its own coordinate basis, including egui zoom.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ViewportGeometry {
    inner: egui::Rect,
    outer: egui::Rect,
    scale: DesktopScale,
}

impl ViewportGeometry {
    fn new(inner: egui::Rect, outer: egui::Rect, scale: DesktopScale) -> Option<Self> {
        (inner.is_finite()
            && outer.is_finite()
            && (64.0..=MAX_SIZE).contains(&inner.width())
            && (64.0..=MAX_SIZE).contains(&inner.height())
            && outer.width() > 0.0
            && outer.height() > 0.0)
            .then_some(Self {
                inner,
                outer,
                scale,
            })
    }

    pub(crate) fn read(ctx: &egui::Context) -> Option<Self> {
        let zoom = ctx.zoom_factor();
        ctx.input(|input| {
            let info = input.viewport();
            Self::new(
                info.inner_rect?,
                info.outer_rect?,
                DesktopScale::new(info.native_pixels_per_point?, zoom)?,
            )
        })
    }

    pub(crate) fn logical_rect(self) -> [f32; 4] {
        [
            self.outer.left(),
            self.outer.top(),
            self.inner.width(),
            self.inner.height(),
        ]
    }

    pub(crate) fn size(self) -> [u32; 2] {
        [
            self.inner.width().round() as u32,
            self.inner.height().round() as u32,
        ]
    }

    /// Convert via physical pixels before subtracting the parent's origin.
    pub(crate) fn relative_to(self, parent: Self) -> Option<[f32; 2]> {
        let relative = [
            parent
                .scale
                .px_to_pt(self.scale.pt_to_px(self.outer.left()))
                - parent.inner.left(),
            parent
                .scale
                .px_to_pt(self.scale.pt_to_px(self.outer.top()))
                - parent.inner.top(),
        ];
        relative
            .iter()
            .all(|value| value.is_finite())
            .then_some(relative)
    }

    pub(crate) fn reachable(self, monitors: &[Monitor]) -> bool {
        bar_reachable(
            [
                self.outer.left(),
                self.outer.top(),
                self.outer.width(),
                self.outer.height(),
            ],
            monitors,
        )
    }
}

impl MonitorUpdate {
    /// Compare only in the reporting viewport's coordinate space. The common
    /// logical projection is reused without allocating when scales agree.
    pub(crate) fn viewport_monitors(&self, geometry: ViewportGeometry) -> Cow<'_, [Monitor]> {
        if self
            .monitors
            .first()
            .is_some_and(|monitor| monitor.scale == geometry.scale.0)
        {
            return Cow::Borrowed(&self.monitors);
        }
        Cow::Owned(
            self.physical
                .as_deref()
                .map_or_else(Vec::new, |sample| project_monitors(sample, geometry.scale)),
        )
    }

    /// Detached page positions currently have no persisted scale. Keep their
    /// existing common-space contract rather than saving ambiguous mixed-DPI points.
    pub(crate) fn comparable_position(&self, geometry: ViewportGeometry) -> Option<[i32; 2]> {
        let common = DesktopScale(self.monitors.first()?.scale);
        let x = common.px_to_pt(geometry.scale.pt_to_px(geometry.outer.left()));
        let y = common.px_to_pt(geometry.scale.pt_to_px(geometry.outer.top()));
        (x.is_finite() && y.is_finite() && x.abs() <= 100_000.0 && y.abs() <= 100_000.0)
            .then_some([x.round() as i32, y.round() as i32])
    }
}

impl MonitorTracker {
    /// Retire the sample when native floating windows are no longer in use.
    /// An outstanding OS call cannot be cancelled; discard its eventual
    /// result rather than treating it as the next workspace's topology.
    fn reset(&mut self) {
        self.sample = None;
        self.previous.clear();
        self.started = None;
        self.discard_pending = self.pending.is_some();
        self.collect_pending();
    }

    fn collect_pending(&mut self) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let sample = match receiver.try_recv() {
            Ok(sample) => sample,
            Err(TryRecvError::Disconnected) => Vec::new(),
            Err(TryRecvError::Empty) => return,
        };
        self.pending = None;
        if self.discard_pending {
            self.discard_pending = false;
            self.started = None;
        } else {
            self.sample = Some(Arc::new(sample));
        }
    }

    fn remember_topology(&mut self, monitors: &[Monitor], effective_scale: Option<f32>) {
        // A transient empty enumeration is not evidence that every monitor
        // disappeared. Keep the last comparable topology for the next valid
        // sample, but never reuse it for drawing. Invalid/mixed-scale data or
        // a changed root scale invalidate the previous coordinate space.
        if self.sample.as_ref().is_some_and(|sample| sample.is_empty())
            && self.previous.first().is_some_and(|old| {
                effective_scale.is_some_and(|scale| (old.scale - scale).abs() <= SCALE_TOLERANCE)
            })
        {
            return;
        }
        self.previous.clear();
        self.previous.extend_from_slice(monitors);
    }

    /// At most one OS monitor query is outstanding. No monitor enumeration or
    /// worker join runs on the GUI thread, and docked-only layouts do not poll.
    pub(crate) fn poll(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        layout: &mut Layout<Panel>,
        native_pages: bool,
    ) -> MonitorUpdate {
        if (layout.floating.is_empty() && !native_pages) || ctx.embed_viewports() {
            self.reset();
            return MonitorUpdate {
                monitors: Vec::new(),
                waiting: false,
                recovered: 0,
                physical: None,
            };
        }
        let now = Instant::now();
        self.collect_pending();
        // A retired worker still counts toward the single-query bound, but
        // a new floating session gets its own bounded initial grace period.
        if self.pending.is_some() && self.started.is_none() {
            self.started = Some(now);
        }
        if self.pending.is_none()
            && self
                .started
                .is_none_or(|started| now.duration_since(started) >= REFRESH)
        {
            self.started = Some(now);
            if let Some(window) = frame.winit_window().cloned() {
                let (send, receive) = mpsc::sync_channel(1);
                let repaint = ctx.clone();
                let worker = thread::Builder::new()
                    .name("canexus-monitor-probe".into())
                    .spawn(move || {
                        let sample = window
                            .available_monitors()
                            .take(MAX_MONITORS + 1)
                            .map(|monitor| {
                                let position = monitor.position();
                                let size = monitor.size();
                                PhysicalMonitor {
                                    name: monitor.name(),
                                    position: [position.x, position.y],
                                    size: [size.width, size.height],
                                    scale: monitor.scale_factor() as f32,
                                }
                            })
                            .collect();
                        let _ = send.send(sample);
                        repaint.request_repaint();
                    });
                if worker.is_ok() {
                    self.pending = Some(receive);
                } else {
                    self.sample = Some(Arc::new(Vec::new()));
                }
            } else {
                self.sample = Some(Arc::new(Vec::new()));
            }
        }

        // A slow or unavailable backend must never prevent access to panels.
        let waiting = self.sample.is_none()
            && self.pending.is_some()
            && self
                .started
                .is_some_and(|started| now.duration_since(started) < INITIAL_GRACE);
        ctx.request_repaint_after(if waiting { INITIAL_GRACE } else { REFRESH });

        let native_scale = ctx.input(|input| input.viewport().native_pixels_per_point);
        let monitors = match (self.sample.as_deref(), native_scale) {
            (Some(sample), Some(scale)) => logical_monitors(sample, scale, ctx.zoom_factor()),
            _ => Vec::new(),
        };
        let same_scale = self
            .previous
            .first()
            .zip(monitors.first())
            .is_some_and(|(old, new)| (old.scale - new.scale).abs() <= SCALE_TOLERANCE);
        let recovered = if same_scale && self.previous != monitors {
            ctx.input(|input| input.viewport().inner_rect)
                .map_or(0, |root| recover_unreachable(layout, &monitors, root))
        } else {
            0
        };
        self.remember_topology(
            &monitors,
            native_scale.map(|scale| scale * ctx.zoom_factor()),
        );
        MonitorUpdate {
            monitors,
            waiting,
            recovered,
            physical: self.sample.clone(),
        }
    }
}

/// Convert physical desktop coordinates using a common effective egui scale.
/// Reject incomplete, oversized, invalid or heterogeneous snapshots rather
/// than feeding contradictory positions to the native docking renderer.
fn logical_monitors(physical: &[PhysicalMonitor], native_scale: f32, zoom: f32) -> Vec<Monitor> {
    let Some(scale) = DesktopScale::new(native_scale, zoom) else {
        return Vec::new();
    };
    if physical
        .iter()
        .any(|monitor| (monitor.scale - native_scale).abs() > SCALE_TOLERANCE)
    {
        return Vec::new();
    }
    project_monitors(physical, scale)
}

/// Project the physical topology using the receiving window's effective scale,
/// not each monitor's scale. The latter would create overlapping/gapped rectangles
/// at monitor boundaries. Invalid or incomplete snapshots remain unavailable.
fn project_monitors(physical: &[PhysicalMonitor], scale: DesktopScale) -> Vec<Monitor> {
    if physical.is_empty()
        || physical.len() > MAX_MONITORS
        || physical.iter().any(|monitor| {
            !monitor.scale.is_finite() || monitor.scale <= 0.0 || monitor.size.contains(&0)
        })
    {
        return Vec::new();
    }
    let mut monitors = physical
        .iter()
        .map(|monitor| Monitor {
            name: monitor.name.clone(),
            rect: [
                scale.px_to_pt(monitor.position[0] as f32),
                scale.px_to_pt(monitor.position[1] as f32),
                scale.px_to_pt(monitor.size[0] as f32),
                scale.px_to_pt(monitor.size[1] as f32),
            ],
            scale: scale.0,
            // winit does not expose a portable per-monitor work area.
            work_area: None,
        })
        .collect::<Vec<_>>();
    if monitors.iter().any(|monitor| {
        monitor
            .rect
            .iter()
            .any(|value| !value.is_finite() || value.abs() > 100_000.0)
            || monitor.rect[2] <= 0.0
            || monitor.rect[3] <= 0.0
    }) {
        return Vec::new();
    }
    // Backends can reorder monitor handles without a physical change.
    monitors.sort_by(|a, b| {
        a.rect[0]
            .total_cmp(&b.rect[0])
            .then_with(|| a.rect[1].total_cmp(&b.rect[1]))
            .then_with(|| a.rect[2].total_cmp(&b.rect[2]))
            .then_with(|| a.rect[3].total_cmp(&b.rect[3]))
            .then_with(|| a.name.cmp(&b.name))
    });
    monitors
}

fn rect([x, y, width, height]: [f32; 4]) -> egui::Rect {
    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height))
}

fn bar_reachable(window: [f32; 4], monitors: &[Monitor]) -> bool {
    let [x, y, width, height] = window;
    if !window.iter().all(|value| value.is_finite()) || width <= 0.0 || height <= 0.0 {
        return false;
    }
    let bar = rect([x, y, width, BAR_HEIGHT.min(height)]);
    monitors.iter().any(|monitor| {
        let overlap = bar.intersect(rect(monitor.rect));
        overlap.width() >= REACHABLE_WIDTH.min(width) && overlap.height() >= BAR_HEIGHT / 2.0
    })
}

/// The OS title bar must remain reachable; only use comparable monitor data.
pub(crate) fn page_position_reachable(
    position: [i32; 2],
    size: [u32; 2],
    monitors: &[Monitor],
) -> bool {
    bar_reachable(
        [
            position[0] as f32,
            position[1] as f32,
            size[0] as f32,
            size[1] as f32,
        ],
        monitors,
    )
}

pub(crate) fn recover_page_position(size: [u32; 2], monitors: &[Monitor]) -> Option<[i32; 2]> {
    if size.contains(&0) {
        return None;
    }
    let usable = |monitor: &&Monitor| monitor.rect[2] >= MIN_WIDTH && monitor.rect[3] >= MIN_HEIGHT;
    // Prefer a display that fits the saved window. Otherwise maximize the
    // visible area without silently resizing the saved layout.
    let visible_area = |monitor: &Monitor| {
        monitor.rect[2].min(size[0] as f32) * monitor.rect[3].min(size[1] as f32)
    };
    let monitor = monitors
        .iter()
        .filter(usable)
        .find(|monitor| monitor.rect[2] >= size[0] as f32 && monitor.rect[3] >= size[1] as f32)
        .or_else(|| {
            monitors
                .iter()
                .filter(usable)
                .max_by(|a, b| visible_area(a).total_cmp(&visible_area(b)))
        })?;
    let [x, y, width, height] = monitor.rect;
    let offset_x = ((width - size[0] as f32) / 2.0).max(0.0);
    let offset_y = ((height - size[1] as f32) / 2.0).max(0.0);
    Some([(x + offset_x).round() as i32, (y + offset_y).round() as i32])
}

/// Recover only unreachable native windows after a compatible topology change.
/// Keep the window identity, tab tree, active panel and minimized state intact.
/// Invalid geometry is rejected atomically.
fn recover_unreachable(
    layout: &mut Layout<Panel>,
    monitors: &[Monitor],
    root: egui::Rect,
) -> usize {
    if !root.is_finite() {
        return 0;
    }
    let Some(target) = monitors.iter().min_by(|a, b| {
        rect(a.rect)
            .distance_sq_to_pos(root.center())
            .total_cmp(&rect(b.rect).distance_sq_to_pos(root.center()))
    }) else {
        return 0;
    };
    let [left, top, width, height] = target.rect;
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        return 0;
    }
    let mut proposed = layout.clone();
    let mut recovered = 0;
    for window in &mut proposed.floating {
        let Some(native) = window.native else {
            continue;
        };
        if bar_reachable(native, monitors) {
            continue;
        }
        let [x, y, w, h] = native;
        let w = w.clamp(MIN_WIDTH, width.min(MAX_SIZE));
        let h = h.clamp(MIN_HEIGHT, height.min(MAX_SIZE));
        let x = x.min(left + width - w).max(left);
        let y = y.min(top + height - h).max(top);
        window.native = Some([x, y, w, h]);
        window.rect = [x - root.left(), y - root.top(), w, h];
        window.monitor = Some(target.clone());
        window.monitor_size = None;
        recovered += 1;
    }
    if recovered == 0 || proposed.validate().is_err() {
        return 0;
    }
    *layout = proposed;
    recovered
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_ui::docking::{Floating, Node};

    fn physical(x: i32, width: u32, scale: f32) -> PhysicalMonitor {
        PhysicalMonitor {
            name: Some(format!("monitor-{x}")),
            position: [x, 0],
            size: [width, 1080],
            scale,
        }
    }

    #[test]
    fn page_window_recovery_never_reuses_a_missing_monitor_position() {
        let monitors = logical_monitors(&[physical(0, 1920, 1.0)], 1.0, 1.0);
        let size = [900, 600];
        assert!(!page_position_reachable([2400, 50], size, &monitors));
        let position = recover_page_position(size, &monitors).unwrap();
        assert!(page_position_reachable(position, size, &monitors));
        assert!(recover_page_position(size, &[]).is_none());
    }

    #[test]
    fn recovery_prefers_a_display_that_fits_the_saved_window() {
        let monitors = logical_monitors(
            &[physical(-800, 800, 1.0), physical(0, 1920, 1.0)],
            1.0,
            1.0,
        );
        let size = [1200, 600];
        assert_eq!(recover_page_position(size, &monitors), Some([360, 240]));
        assert_eq!(recover_page_position([2000, 1200], &monitors), Some([0, 0]));
        assert!(recover_page_position([0, 600], &monitors).is_none());
        assert!(!page_position_reachable([0, 0], [0, 600], &monitors));
    }

    #[test]
    fn retired_probe_cannot_seed_a_new_floating_session() {
        let (send, receive) = mpsc::sync_channel(1);
        let mut tracker = MonitorTracker {
            pending: Some(receive),
            started: Some(Instant::now()),
            sample: Some(Arc::new(vec![physical(0, 1920, 1.0)])),
            previous: logical_monitors(&[physical(0, 1920, 1.0)], 1.0, 1.0),
            ..MonitorTracker::default()
        };
        tracker.reset();
        assert!(tracker.sample.is_none());
        assert!(tracker.previous.is_empty());
        assert!(tracker.pending.is_some());
        // The worker finishes after the last floating window was docked.
        send.send(vec![physical(1920, 1920, 1.0)]).unwrap();
        tracker.collect_pending();
        assert!(tracker.pending.is_none());
        assert!(tracker.sample.is_none());
        assert!(tracker.started.is_none());
        assert!(!tracker.discard_pending);

        let (send, receive) = mpsc::sync_channel(1);
        tracker.pending = Some(receive);
        tracker.started = Some(Instant::now());
        send.send(vec![physical(0, 1920, 1.0)]).unwrap();
        tracker.collect_pending();
        assert_eq!(tracker.sample.as_ref().unwrap()[0].position, [0, 0]);
        assert!(tracker.started.is_some());
    }

    #[test]
    fn disconnected_probe_is_retired_without_reusing_an_old_snapshot() {
        let (send, receive) = mpsc::sync_channel(1);
        let mut tracker = MonitorTracker {
            pending: Some(receive),
            started: Some(Instant::now()),
            ..MonitorTracker::default()
        };
        tracker.reset();
        drop(send);
        tracker.collect_pending();
        assert!(tracker.pending.is_none());
        assert!(tracker.sample.is_none());
        assert!(tracker.started.is_none());
    }

    #[test]
    fn empty_probe_retains_only_a_comparable_previous_topology() {
        let old = logical_monitors(&[physical(0, 1920, 1.0)], 1.0, 1.0);
        let mut tracker = MonitorTracker {
            sample: Some(Arc::new(Vec::new())),
            previous: old.clone(),
            ..MonitorTracker::default()
        };
        tracker.remember_topology(&[], Some(1.0));
        assert_eq!(tracker.previous, old);

        tracker.remember_topology(&[], Some(1.5));
        assert!(tracker.previous.is_empty());

        tracker.previous = old;
        tracker.sample = Some(Arc::new(vec![
            physical(0, 1920, 1.0),
            physical(1920, 1920, 1.5),
        ]));
        tracker.remember_topology(&[], Some(1.0));
        assert!(tracker.previous.is_empty());
    }

    #[test]
    fn common_scale_preserves_negative_origin_and_applies_zoom() {
        let monitors = logical_monitors(
            &[physical(0, 1920, 1.5), physical(-1920, 1920, 1.5)],
            1.5,
            1.0,
        );
        assert_eq!(monitors[0].rect, [-1280.0, 0.0, 1280.0, 720.0]);
        assert_eq!(monitors[1].rect, [0.0, 0.0, 1280.0, 720.0]);
        let zoomed = logical_monitors(&[physical(0, 1920, 1.5)], 1.5, 2.0);
        assert_eq!(zoomed[0].rect, [0.0, 0.0, 640.0, 360.0]);
        assert_eq!(zoomed[0].scale, 3.0);
    }

    #[test]
    fn mixed_scale_and_invalid_monitor_data_use_existing_fallback() {
        assert!(logical_monitors(
            &[physical(0, 1920, 1.0), physical(1920, 1920, 1.5)],
            1.0,
            1.0
        )
        .is_empty());
        assert!(logical_monitors(&[physical(0, 0, 1.0)], 1.0, 1.0).is_empty());
        assert!(logical_monitors(&[physical(0, 1920, 1.0)], 1.0, f32::NAN).is_empty());
        assert!(
            logical_monitors(&vec![physical(0, 1920, 1.0); MAX_MONITORS + 1], 1.0, 1.0).is_empty()
        );
    }

    fn geometry(position: [f32; 2], native: f32, zoom: f32) -> ViewportGeometry {
        let scale = DesktopScale::new(native, zoom).unwrap();
        let outer = egui::Rect::from_min_size(
            egui::pos2(
                scale.px_to_pt(position[0]),
                scale.px_to_pt(position[1]),
            ),
            egui::vec2(480.0, 360.0),
        );
        ViewportGeometry::new(outer, outer, scale).unwrap()
    }

    fn update(physical: Vec<PhysicalMonitor>) -> MonitorUpdate {
        MonitorUpdate {
            monitors: logical_monitors(&physical, 1.0, 1.0),
            waiting: false,
            recovered: 0,
            physical: Some(Arc::new(physical)),
        }
    }

    #[test]
    fn mixed_dpi_viewports_compare_in_one_coordinate_basis() {
        let update = update(vec![
            physical(-1920, 1920, 1.25),
            physical(0, 1920, 1.0),
            physical(1920, 2560, 2.0),
        ]);
        assert!(update.monitors.is_empty());
        for native in [1.0, 1.25, 1.5, 1.75, 2.0] {
            for zoom in [0.8, 1.0, 1.25] {
                let viewport = geometry([-1700.0, 100.0], native, zoom);
                let monitors = update.viewport_monitors(viewport);
                assert_eq!(monitors.len(), 3);
                assert!(viewport.reachable(&monitors));
                let seam = monitors[0].rect[0] + monitors[0].rect[2];
                assert_eq!(seam, monitors[1].rect[0]);
                assert!(update.comparable_position(viewport).is_none());
            }
        }
    }

    #[test]
    fn mixed_dpi_removal_recovers_in_receiving_window_points() {
        let viewport = geometry([-1700.0, 100.0], 1.75, 1.25);
        let connected = update(vec![physical(0, 1920, 1.0), physical(1920, 2560, 1.5)]);
        let monitors = connected.viewport_monitors(viewport);
        assert!(!viewport.reachable(&monitors));
        let position = recover_page_position(viewport.size(), &monitors).unwrap();
        let physical_position = [
            viewport.scale.pt_to_px(position[0] as f32),
            viewport.scale.pt_to_px(position[1] as f32),
        ];
        let after = geometry(physical_position, 1.0, 1.25);
        assert!(after.reachable(&connected.viewport_monitors(after)));
    }

    #[test]
    fn relative_origin_and_common_position_use_physical_pixels() {
        let parent = geometry([100.0, 50.0], 1.0, 1.25);
        let child = geometry([300.0, 250.0], 2.0, 1.25);
        assert_eq!(child.relative_to(parent), Some([160.0, 160.0]));
        let connected = update(vec![physical(0, 1920, 1.0)]);
        assert_eq!(connected.comparable_position(child), Some([300, 250]));
        assert!(matches!(
            connected.viewport_monitors(geometry([10.0, 10.0], 1.0, 1.0)),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn invalid_scale_and_topology_do_not_produce_recovery_coordinates() {
        assert!(DesktopScale::new(-1.0, -1.0).is_none());
        assert!(DesktopScale::new(1.0, f32::NAN).is_none());
        let viewport = geometry([0.0, 0.0], 1.5, 1.0);
        let connected = update(vec![physical(0, 1920, 0.0)]);
        let monitors = connected.viewport_monitors(viewport);
        assert!(monitors.is_empty());
        assert!(recover_page_position(viewport.size(), &monitors).is_none());
    }

    #[test]
    fn monitor_removal_recovers_only_unreachable_windows_without_changing_panels() {
        let monitors = logical_monitors(&[physical(0, 1920, 1.0)], 1.0, 1.0);
        let mut gone = Floating::single(
            vec![Panel::ComparisonTrace, Panel::Inspector],
            1,
            [30.0, 40.0, 500.0, 300.0],
        )
        .with_id(21);
        gone.native = Some([2300.0, 100.0, 500.0, 300.0]);
        gone.minimized = true;
        let original_tree = gone.root.clone();
        let mut reachable = Floating::single(vec![Panel::Plot], 0, [0.0, 0.0, 300.0, 200.0]);
        reachable.native = Some([50.0, 60.0, 300.0, 200.0]);
        let mut layout = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace],
                active: 0,
            }),
            floating: vec![gone, reachable.clone()],
        };
        let root = rect([20.0, 30.0, 1100.0, 800.0]);
        assert_eq!(recover_unreachable(&mut layout, &monitors, root), 1);
        assert_eq!(layout.floating[0].id, 21);
        assert_eq!(layout.floating[0].root, original_tree);
        assert!(layout.floating[0].minimized);
        assert_eq!(
            layout.floating[0].native,
            Some([1420.0, 100.0, 500.0, 300.0])
        );
        assert_eq!(layout.floating[1], reachable);
        assert!(layout.contains(&Panel::Trace));
        assert_eq!(recover_unreachable(&mut layout, &monitors, root), 0);
        layout.validate().unwrap();
    }
}
