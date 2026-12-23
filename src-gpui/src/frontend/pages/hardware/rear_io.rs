//! Solid vector models for the desktop board's rear-panel connectors.
//!
//! Every connector is a real extruded prism along the board's x axis: its
//! opening faces outward (-x) on the panel side, and all rings, recesses and
//! contact details are drawn on the x = const plane in 3D, so they stay flush
//! with the panel while the camera rotates. Recessed floors sit deeper in x
//! than the opening rim, giving true parallax depth instead of a flat icon.
use super::scene::{detail_color, fill_polygon, shade, stroke_polygon};
use super::*;
use argus_view_logic::hardware_scene::board::REAR_IO_PANEL_X;
use argus_view_logic::hardware_scene::{
    Box3, Camera, DetailColor, PartDeco, PartStatus, PartVisual, Vec3,
};
use gpui_kit::gpui::{Hsla, Point, rgb};
use std::f32::consts::{PI, TAU};

/// Which rear connector model a part's decoration selects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RearIo {
    Rj45,
    DisplayPort,
    Hdmi,
    TypeC,
    UsbA { inner_color: u32 },
    Audio { ring_color: u32 },
    Antenna,
    Flashback,
}

impl RearIo {
    /// Maps board rear-port decorations onto their dedicated model painter.
    /// `PartDeco::Socket` is also used by portable layouts, so callers only
    /// use this for the desktop board form.
    pub(super) fn from_deco(deco: PartDeco) -> Option<RearIo> {
        match deco {
            PartDeco::Socket => Some(RearIo::Rj45),
            PartDeco::IoDp => Some(RearIo::DisplayPort),
            PartDeco::IoHdmi => Some(RearIo::Hdmi),
            PartDeco::IoTypeC => Some(RearIo::TypeC),
            PartDeco::IoUsbA { inner_color } => Some(RearIo::UsbA { inner_color }),
            PartDeco::IoAudio { ring_color } => Some(RearIo::Audio { ring_color }),
            PartDeco::IoAntenna => Some(RearIo::Antenna),
            PartDeco::IoBiosFlashback => Some(RearIo::Flashback),
            _ => None,
        }
    }
}

/// The shared painting state of one connector model.
struct Paint<'a> {
    window: &'a mut Window,
    origin: Point<Pixels>,
    camera: &'a Camera,
    width: f32,
    height: f32,
    visual: &'a PartVisual,
    palette: &'a Palette,
    eye: Vec3,
    /// Outermost face of the connector (x min): the opening faces this way.
    x_front: f32,
    /// Outer face of the I/O shield that the connector emerges from.
    x_panel: f32,
    base: Hsla,
    z0: f32,
    z1: f32,
    y0: f32,
    y1: f32,
}

impl Paint<'_> {
    fn width_z(&self) -> f32 {
        self.z1 - self.z0
    }

    fn height_y(&self) -> f32 {
        self.y1 - self.y0
    }

    fn center_z(&self) -> f32 {
        (self.z0 + self.z1) * 0.5
    }

    fn center_y(&self) -> f32 {
        (self.y0 + self.y1) * 0.5
    }

    fn fill(&mut self, points: &[Vec3], color: Hsla) {
        let projected = self
            .camera
            .project_polygon(points, self.width, self.height);
        fill_polygon(self.window, self.origin, &projected, color);
    }

    fn stroke(&mut self, points: &[Vec3], width: f32, color: Hsla, close: bool) {
        let projected = self
            .camera
            .project_polygon(points, self.width, self.height);
        stroke_polygon(self.window, self.origin, &projected, width, color, close);
    }

    /// Maps a (z, y) outline onto the plane `x`.
    fn plane(&self, x: f32, outline: &[(f32, f32)]) -> Vec<Vec3> {
        outline
            .iter()
            .map(|&(z, y)| Vec3::new(x, y, z))
            .collect()
    }

    fn fill_zy(&mut self, x: f32, outline: &[(f32, f32)], color: Hsla) {
        let points = self.plane(x, outline);
        self.fill(&points, color);
    }

    fn stroke_zy(&mut self, x: f32, outline: &[(f32, f32)], width: f32, color: Hsla) {
        let points = self.plane(x, outline);
        self.stroke(&points, width, color, true);
    }

    /// A filled disc on the plane `x`, with independent z / y radii.
    #[allow(clippy::too_many_arguments)]
    fn disc(&mut self, x: f32, zc: f32, yc: f32, rz: f32, ry: f32, sides: usize, color: Hsla) {
        let points: Vec<Vec3> = (0..sides)
            .map(|index| {
                let angle = TAU * index as f32 / sides as f32;
                Vec3::new(x, yc + ry * angle.sin(), zc + rz * angle.cos())
            })
            .collect();
        self.fill(&points, color);
    }

    /// An open circular arc in the z-y plane, for material highlights.
    #[allow(clippy::too_many_arguments)]
    fn arc(
        &mut self,
        x: f32,
        zc: f32,
        yc: f32,
        rz: f32,
        ry: f32,
        start: f32,
        end: f32,
        width: f32,
        color: Hsla,
    ) {
        let steps = 10;
        let points: Vec<Vec3> = (0..=steps)
            .map(|index| {
                let angle = start + (end - start) * index as f32 / steps as f32;
                Vec3::new(x, yc + ry * angle.sin(), zc + rz * angle.cos())
            })
            .collect();
        self.stroke(&points, width, color, false);
    }

    /// Extrudes a convex (z, y) outline from `x_front` to `x_panel`.
    /// Lateral faces are back-face culled and shaded; the outward cap is
    /// painted last so it reads as the nearest plane.
    #[allow(clippy::too_many_arguments)]
    fn prism(
        &mut self,
        outline: &[(f32, f32)],
        x_front: f32,
        x_back: f32,
        side: Hsla,
        cap: Hsla,
        cap_stroke: Hsla,
        cap_stroke_width: f32,
    ) {
        let count = outline.len();
        for index in 0..count {
            let (z0, y0) = outline[index];
            let (z1, y1) = outline[(index + 1) % count];
            let dz = z1 - z0;
            let dy = y1 - y0;
            let length = (dz * dz + dy * dy).sqrt();
            if length < 1e-5 {
                continue;
            }
            // Counter-clockwise outline in (z, y): outward normal (nz, ny).
            let nz = dy / length;
            let ny = -dz / length;
            let center = Vec3::new(
                (x_front + x_back) * 0.5,
                (y0 + y1) * 0.5,
                (z0 + z1) * 0.5,
            );
            let to_eye = self.eye - center;
            if nz * to_eye.z + ny * to_eye.y <= 0.0 {
                continue;
            }
            // Key light from above and slightly toward the front of the board.
            let lambert = (nz * 0.55 + ny * 0.78).clamp(0.0, 1.0);
            let factor = 0.56 + 0.40 * lambert;
            let quad = [
                Vec3::new(x_front, y0, z0),
                Vec3::new(x_front, y1, z1),
                Vec3::new(x_back, y1, z1),
                Vec3::new(x_back, y0, z0),
            ];
            self.fill(&quad, shade(side, factor));
        }
        if self.eye.x < x_front {
            let cap_points = self.plane(x_front, outline);
            self.fill(&cap_points, cap);
            self.stroke(&cap_points, cap_stroke_width, cap_stroke, true);
        } else if self.eye.x > x_back {
            let cap_points = self.plane(x_back, outline);
            self.fill(&cap_points, shade(side, 0.5));
        }
    }

    /// Paints a recessed opening at `x_front` and its deeper floor at
    /// `x_front + depth`, leaving a visible wall band between them.
    fn recess(
        &mut self,
        opening: &[(f32, f32)],
        depth: f32,
        wall: Hsla,
        floor: Hsla,
        inner_scale: (f32, f32),
    ) -> Vec<(f32, f32)> {
        let (cz, cy) = outline_center(opening);
        let inner = scale_outline(opening, cz, cy, inner_scale.0, inner_scale.1);
        self.fill_zy(self.x_front, opening, wall);
        self.fill_zy(self.x_front + depth, &inner, floor);
        self.stroke_zy(self.x_front + depth, &inner, 0.5, wall);
        self.stroke_zy(self.x_front, opening, 0.65, shade(wall, 1.5));
        inner
    }
}

/// Bounding-box center of a (z, y) outline.
fn outline_center(outline: &[(f32, f32)]) -> (f32, f32) {
    let mut min_z = f32::INFINITY;
    let mut max_z = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for &(z, y) in outline {
        min_z = min_z.min(z);
        max_z = max_z.max(z);
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    ((min_z + max_z) * 0.5, (min_y + max_y) * 0.5)
}

/// Scales an outline about a center, used for recessed cavity floors.
fn scale_outline(
    outline: &[(f32, f32)],
    cz: f32,
    cy: f32,
    scale_z: f32,
    scale_y: f32,
) -> Vec<(f32, f32)> {
    outline
        .iter()
        .map(|&(z, y)| (cz + (z - cz) * scale_z, cy + (y - cy) * scale_y))
        .collect()
}

/// Axis-aligned rectangle in (z, y), counter-clockwise.
fn rect_zy(z0: f32, z1: f32, y0: f32, y1: f32) -> Vec<(f32, f32)> {
    vec![(z0, y0), (z1, y0), (z1, y1), (z0, y1)]
}

/// A rounded rectangle in (z, y), counter-clockwise.
fn rounded_rect_zy(
    z0: f32,
    z1: f32,
    y0: f32,
    y1: f32,
    radius: f32,
    corner_steps: usize,
) -> Vec<(f32, f32)> {
    let radius = radius.min((z1 - z0) * 0.5).min((y1 - y0) * 0.5).max(0.);
    if radius <= 1e-4 {
        return rect_zy(z0, z1, y0, y1);
    }
    let mut points = Vec::new();
    let arcs = [
        ((z0 + radius, y0 + radius), PI, 1.5 * PI),
        ((z1 - radius, y0 + radius), 1.5 * PI, TAU),
        ((z1 - radius, y1 - radius), 0.0, 0.5 * PI),
        ((z0 + radius, y1 - radius), 0.5 * PI, PI),
    ];
    for ((cz, cy), start, end) in arcs {
        for step in 0..=corner_steps {
            let t = step as f32 / corner_steps as f32;
            let angle = start + (end - start) * t;
            points.push((cz + radius * angle.cos(), cy + radius * angle.sin()));
        }
    }
    points
}

/// A regular polygon in (z, y), counter-clockwise from `rotation`.
fn polygon_zy(
    zc: f32,
    yc: f32,
    rz: f32,
    ry: f32,
    sides: usize,
    rotation: f32,
) -> Vec<(f32, f32)> {
    (0..sides)
        .map(|index| {
            let angle = rotation + TAU * index as f32 / sides as f32;
            (zc + rz * angle.cos(), yc + ry * angle.sin())
        })
        .collect()
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// Half the visible sleeve depth: the part of the connector sticking out of
/// the shield. Used to place recess floors and contact details.
fn exposed_depth(paint: &Paint<'_>) -> f32 {
    (paint.x_panel - paint.x_front).max(0.06)
}

/// Paints one rear-panel connector model.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_rear_io(
    window: &mut Window,
    origin: Point<Pixels>,
    camera: &Camera,
    width: f32,
    height: f32,
    volume: &Box3,
    kind: RearIo,
    visual: &PartVisual,
    base: Hsla,
    palette: &Palette,
) {
    let min = volume.min();
    let max = volume.max();
    let x_front = min.x;
    let x_panel = REAR_IO_PANEL_X.min(max.x);
    let mut paint = Paint {
        window,
        origin,
        camera,
        width,
        height,
        visual,
        palette,
        eye: camera.eye(),
        x_front,
        x_panel,
        base,
        z0: min.z,
        z1: max.z,
        y0: min.y,
        y1: max.y,
    };
    match kind {
        RearIo::Rj45 => paint_rj45(&mut paint),
        RearIo::DisplayPort => paint_display_port(&mut paint),
        RearIo::Hdmi => paint_hdmi(&mut paint),
        RearIo::TypeC => paint_type_c(&mut paint),
        RearIo::UsbA { inner_color } => paint_usb_a(&mut paint, inner_color),
        RearIo::Audio { ring_color } => paint_audio(&mut paint, ring_color),
        RearIo::Antenna => paint_antenna(&mut paint),
        RearIo::Flashback => paint_flashback(&mut paint),
    }
}

/// RJ45 Ethernet jack: brushed metal shield, keyed latch opening, recessed
/// pin cavity and two activity/LED windows.
fn paint_rj45(paint: &mut Paint<'_>) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let body = shade(paint.base, 1.40);
    let cap = shade(paint.base, 1.55);
    let outline = rounded_rect_zy(z0, z1, y0, y1, 0.055, 4);
    let x_front = paint.x_front;
    let x_panel = paint.x_panel;
    paint.prism(
        &outline,
        x_front,
        x_panel,
        body,
        cap,
        shade(body, 0.35),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    // Stamped top / bottom seam lines on the metal face plate.
    let seam = shade(cap, 0.55).opacity(0.75);
    let inset_top = rect_zy(z0 + w * 0.035, z1 - w * 0.035, y0 + h * 0.07, y1 - h * 0.07);
    paint.stroke_zy(x_front, &inset_top, 0.6, seam);
    // Keyed opening: wide body plus the central latch notch at the top.
    let opening = vec![
        (z0 + w * 0.075, y0 + h * 0.14),
        (z1 - w * 0.075, y0 + h * 0.14),
        (z1 - w * 0.075, y0 + h * 0.63),
        (z0 + w * 0.585, y0 + h * 0.63),
        (z0 + w * 0.585, y0 + h * 0.90),
        (z0 + w * 0.415, y0 + h * 0.90),
        (z0 + w * 0.415, y0 + h * 0.63),
        (z0 + w * 0.075, y0 + h * 0.63),
    ];
    let floor = paint.recess(
        &opening,
        (exposed * 0.68).max(0.10),
        hex(0x15171b),
        hex(0x060709),
        (0.93, 0.90),
    );
    // Eight gold contacts along the bottom of the recessed floor.
    let pin_x = x_front + (exposed * 0.68).max(0.10) - 0.002;
    let pin_w = (w * 0.042).max(0.02);
    for index in 0..8 {
        let u = 0.155 + 0.69 * index as f32 / 7.0;
        let pin_z = z0 + w * u;
        let pin = rect_zy(
            pin_z - pin_w * 0.5,
            pin_z + pin_w * 0.5,
            y0 + h * 0.26,
            y0 + h * 0.46,
        );
        paint.fill_zy(pin_x, &pin, detail_color(DetailColor::Gold).opacity(0.88));
    }
    // Subtle inner shadow along the top of the floor.
    let _ = floor;
    let latch = rect_zy(
        z0 + w * 0.435,
        z0 + w * 0.565,
        y0 + h * 0.90,
        y0 + h * 0.985,
    );
    paint.fill_zy(x_front, &latch, hex(0x0a0c0f));
    // Two status LEDs at the upper corners of the shield face.
    let active = paint.visual.active || matches!(paint.visual.status, PartStatus::Busy);
    let link = matches!(paint.visual.status, PartStatus::Healthy | PartStatus::Busy);
    let activity_color: Hsla = if active {
        hex(0xf2b33d)
    } else {
        hex(0x4f4427)
    };
    let link_color: Hsla = if link {
        hex(0x49c06a)
    } else {
        hex(0x243b2a)
    };
    for (led, color) in [
        (
            rect_zy(
                z0 + w * 0.045,
                z0 + w * 0.145,
                y1 - h * 0.205,
                y1 - h * 0.095,
            ),
            activity_color,
        ),
        (
            rect_zy(
                z0 + w * 0.855,
                z0 + w * 0.955,
                y1 - h * 0.205,
                y1 - h * 0.095,
            ),
            link_color,
        ),
    ] {
        paint.fill_zy(x_front, &led, color);
        paint.stroke_zy(x_front, &led, 0.5, hex(0x101216));
    }
    // Small ground spring marks at the bottom corners.
    for corner in [
        rect_zy(z0 + w * 0.04, z0 + w * 0.10, y0 + h * 0.035, y0 + h * 0.08),
        rect_zy(z1 - w * 0.10, z1 - w * 0.04, y0 + h * 0.035, y0 + h * 0.08),
    ] {
        paint.fill_zy(x_front, &corner, shade(body, 0.62));
    }
}

/// DisplayPort: trapezoidal metal shell with a recessed cavity and two rows
/// of gold contacts.
fn paint_display_port(paint: &mut Paint<'_>) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let top_inset = w * 0.20;
    let outline = vec![
        (z0 + w * 0.03, y0),
        (z1 - w * 0.03, y0),
        (z1 - top_inset, y1),
        (z0 + top_inset, y1),
    ];
    let body = shade(paint.base, 1.42);
    let cap = shade(paint.base, 1.58);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        body,
        cap,
        shade(body, 0.35),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let cz = (z0 + z1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let cavity_outer = scale_outline(&outline, cz, cy, 0.80, 0.72);
    let floor = paint.recess(
        &cavity_outer,
        (exposed * 0.66).max(0.10),
        hex(0x14161a),
        hex(0x07080a),
        (0.92, 0.86),
    );
    let (floor_cz, floor_cy) = outline_center(&floor);
    let floor_x = x_front + (exposed * 0.66).max(0.10) - 0.002;
    // Two staggered rows of gold contacts inside the cavity.
    for row in 0..2 {
        for index in 0..10 {
            let u = 0.20 + 0.60 * index as f32 / 9.0;
            let pin_center_z = floor_cz - (z1 - z0) * 0.26 + u * (z1 - z0) * 0.52;
            let pin_y = floor_cy + if row == 0 { -h * 0.13 } else { h * 0.05 };
            let pin = rect_zy(
                pin_center_z - w * 0.018,
                pin_center_z + w * 0.018,
                pin_y - h * 0.045,
                pin_y + h * 0.045,
            );
            paint.fill_zy(floor_x, &pin, detail_color(DetailColor::Gold).opacity(0.9));
        }
    }
    // A small embossed DP marker on the metal flange.
    let marker = rect_zy(
        z0 + w * 0.82,
        z0 + w * 0.94,
        y0 + h * 0.10,
        y0 + h * 0.22,
    );
    paint.fill_zy(x_front, &marker, hex(0x2a2f37));
    paint.stroke_zy(x_front, &marker, 0.5, detail_color(DetailColor::Gold).opacity(0.8));
    // Bevel highlight along the top edge.
    let highlight = vec![(z0 + top_inset + w * 0.06, y1 - h * 0.06), (z1 - top_inset - w * 0.06, y1 - h * 0.06)];
    paint.stroke_zy(x_front, &highlight, 0.8, cap.opacity(0.55));
}

/// HDMI: D-shaped trapezoid shell, recessed cavity and contact rows.
fn paint_hdmi(paint: &mut Paint<'_>) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let bottom_inset = w * 0.125;
    let outline = vec![
        (z0 + bottom_inset, y0),
        (z1 - bottom_inset, y0),
        (z1, y1),
        (z0, y1),
    ];
    let body = shade(paint.base, 1.42);
    let cap = shade(paint.base, 1.58);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        body,
        cap,
        shade(body, 0.35),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let cz = (z0 + z1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let cavity_outer = scale_outline(&outline, cz, cy, 0.80, 0.68);
    let floor = paint.recess(
        &cavity_outer,
        (exposed * 0.64).max(0.10),
        hex(0x14161a),
        hex(0x07080a),
        (0.92, 0.86),
    );
    let (floor_cz, floor_cy) = outline_center(&floor);
    let floor_x = x_front + (exposed * 0.64).max(0.10) - 0.002;
    // HDMI's 19 contacts: one row of 10 near the bottom and 9 near the top.
    for (count, row_offset) in [(10usize, -h * 0.11), (9usize, h * 0.08)] {
        let span = w * 0.46;
        for index in 0..count {
            let t = index as f32 / (count - 1).max(1) as f32;
            let pin_center_z = floor_cz - span * 0.5 + span * t;
            let pin = rect_zy(
                pin_center_z - w * 0.017,
                pin_center_z + w * 0.017,
                floor_cy + row_offset - h * 0.04,
                floor_cy + row_offset + h * 0.04,
            );
            paint.fill_zy(floor_x, &pin, detail_color(DetailColor::Gold).opacity(0.9));
        }
    }
    let highlight = vec![
        (z0 + bottom_inset + w * 0.05, y0 + h * 0.08),
        (z0 + w * 0.07, y1 - h * 0.07),
    ];
    paint.stroke_zy(x_front, &highlight, 0.8, cap.opacity(0.45));
}

/// USB Type-C: stadium shell with a recessed cavity, centre paddle and
/// two rows of tiny contacts.
fn paint_type_c(paint: &mut Paint<'_>) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let outline = rounded_rect_zy(z0, z1, y0, y1, h * 0.48, 6);
    let body = shade(paint.base, 1.48);
    let cap = shade(paint.base, 1.62);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        body,
        cap,
        shade(body, 0.35),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let cavity = rounded_rect_zy(
        z0 + w * 0.10,
        z1 - w * 0.10,
        y0 + h * 0.18,
        y1 - h * 0.18,
        h * 0.30,
        5,
    );
    let depth = (exposed * 0.66).max(0.10);
    paint.recess(&cavity, depth, hex(0x131519), hex(0x060709), (0.93, 0.86));
    let cz = paint.center_z();
    let cy = paint.center_y();
    // Dark centre paddle (tongue) sitting inside the cavity.
    let tongue = rounded_rect_zy(
        z0 + w * 0.26,
        z1 - w * 0.26,
        cy - h * 0.085,
        cy + h * 0.085,
        h * 0.06,
        3,
    );
    let tongue_x = x_front + depth * 0.52;
    paint.fill_zy(tongue_x, &tongue, hex(0x1b1e23));
    paint.stroke_zy(tongue_x, &tongue, 0.5, hex(0x3a3f47));
    // Two rows of gold contacts on the tongue.
    let contact_x = tongue_x - 0.002;
    for row_center in [cy - h * 0.065, cy + h * 0.065] {
        for index in 0..7 {
            let t = index as f32 / 6.0;
            let contact_z = cz + (t - 0.5) * w * 0.38;
            let contact = rect_zy(
                contact_z - w * 0.016,
                contact_z + w * 0.016,
                row_center - h * 0.018,
                row_center + h * 0.018,
            );
            paint.fill_zy(contact_x, &contact, detail_color(DetailColor::Gold).opacity(0.9));
        }
    }
    // A bright metallic rim line around the stadium opening.
    paint.stroke_zy(x_front, &outline, 0.7, cap.opacity(0.5));
}

/// USB Type-A: rectangular metal shell, recessed cavity, coloured tongue and
/// four gold contacts.
fn paint_usb_a(paint: &mut Paint<'_>, inner_color: u32) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let outline = rounded_rect_zy(z0, z1, y0, y1, 0.045, 4);
    let body = shade(paint.base, 1.48);
    let cap = shade(paint.base, 1.62);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        body,
        cap,
        shade(body, 0.35),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let cavity = rounded_rect_zy(
        z0 + w * 0.075,
        z1 - w * 0.075,
        y0 + h * 0.14,
        y1 - h * 0.14,
        0.035,
        4,
    );
    let depth = (exposed * 0.62).max(0.08);
    paint.recess(&cavity, depth, hex(0x121418), hex(0x060709), (0.94, 0.88));
    // Coloured insulator tongue and its four gold contacts.
    let tongue = rect_zy(
        z0 + w * 0.15,
        z1 - w * 0.15,
        y0 + h * 0.22,
        y0 + h * 0.48,
    );
    let tongue_x = x_front + depth * 0.45;
    paint.fill_zy(tongue_x, &tongue, hex(inner_color));
    paint.stroke_zy(tongue_x, &tongue, 0.5, hex(0x0c0e12));
    // Highlight on the top edge of the blue plastic.
    paint.stroke_zy(
        tongue_x,
        &[
            (z0 + w * 0.16, y0 + h * 0.45),
            (z1 - w * 0.16, y0 + h * 0.45),
        ],
        0.7,
        hex(0x5da8ff).opacity(0.45),
    );
    for index in 0..4 {
        let u = 0.22 + 0.187 * index as f32;
        let pin_z = z0 + w * u;
        let pin = rect_zy(
            pin_z - w * 0.033,
            pin_z + w * 0.033,
            y0 + h * 0.255,
            y0 + h * 0.40,
        );
        paint.fill_zy(tongue_x - 0.002, &pin, detail_color(DetailColor::Gold).opacity(0.9));
    }
    // Two retention dimples on the shell face edges.
    for (z_edge, z_inner) in [(z0 + w * 0.03, z0 + w * 0.055), (z1 - w * 0.055, z1 - w * 0.03)] {
        let tab = rect_zy(z_edge, z_inner, y0 + h * 0.34, y0 + h * 0.66);
        paint.fill_zy(x_front, &tab, shade(body, 0.55));
    }
    paint.stroke_zy(x_front, &outline, 0.7, cap.opacity(0.5));
}

/// 3.5 mm audio jack: a round barrel with a metallic ferrule, coloured
/// plastic ring, recessed bore and subtle specular highlights.
fn paint_audio(paint: &mut Paint<'_>, ring_color: u32) {
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let cz = paint.center_z();
    let cy = paint.center_y();
    let rz = w * 0.49;
    let ry = h * 0.49;
    let outline = polygon_zy(cz, cy, rz, ry, 24, 0.0);
    let sleeve = paint.base;
    let cap = shade(paint.base, 0.82);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        sleeve,
        cap,
        shade(sleeve, 0.28),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let r = rz.min(ry);
    let metal_collar = shade(paint.base, 1.72);
    let metal_dark = shade(paint.base, 0.52);
    // Outer metallic ferrule.
    paint.disc(
        x_front,
        cz,
        cy,
        r * 0.94,
        r * 0.94,
        24,
        metal_collar,
    );
    // Coloured plastic identification ring.
    let ring: Hsla = hex(ring_color);
    paint.disc(x_front, cz, cy, r * 0.80, r * 0.80, 22, ring);
    paint.arc(
        x_front,
        cz,
        cy,
        r * 0.69,
        r * 0.69,
        PI * 0.62,
        PI * 1.05,
        1.1,
        rgb(0xffffff).opacity(0.34).into(),
    );
    paint.arc(
        x_front,
        cz,
        cy,
        r * 0.69,
        r * 0.69,
        PI * 1.30,
        PI * 1.72,
        1.0,
        rgb(0x000000).opacity(0.30).into(),
    );
    // Inner steel sleeve and the dark bore.
    paint.disc(x_front, cz, cy, r * 0.54, r * 0.54, 20, metal_dark);
    paint.disc(x_front, cz, cy, r * 0.46, r * 0.46, 20, hex(0x050608));
    paint.stroke_zy(
        x_front,
        &polygon_zy(cz, cy, r * 0.46, r * 0.46, 20, 0.0),
        0.6,
        shade(metal_collar, 0.35),
    );
    // Deeper bore floor: projects slightly shifted inside the opening and
    // gives real socket parallax while the board is dragged.
    let depth = (exposed * 0.62).max(0.08);
    paint.disc(
        x_front + depth * 0.55,
        cz,
        cy,
        r * 0.41,
        r * 0.41,
        18,
        hex(0x0d0f12),
    );
    paint.disc(
        x_front + depth,
        cz,
        cy,
        r * 0.36,
        r * 0.36,
        18,
        hex(0x020304),
    );
    // Tiny bounce light on the lower-right of the collar.
    paint.arc(
        x_front,
        cz,
        cy,
        r * 0.90,
        r * 0.90,
        -PI * 0.42,
        -PI * 0.10,
        0.8,
        rgb(0xffffff).opacity(0.22).into(),
    );
}

/// WiFi antenna connector: gold hex nut, threaded barrel, PTFE insulator and
/// centre pin.
fn paint_antenna(paint: &mut Paint<'_>) {
    let w = paint.width_z();
    let h = paint.height_y();
    let exposed = exposed_depth(paint);
    let cz = paint.center_z();
    let cy = paint.center_y();
    let r = w.min(h) * 0.48;
    let outline = polygon_zy(cz, cy, r, r, 6, PI / 6.0);
    let gold = detail_color(DetailColor::Gold);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        gold,
        shade(gold, 1.08),
        shade(gold, 0.32),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    let _ = exposed;
    // Hex nut face, threaded barrel, dark recess, PTFE and centre pin.
    paint.disc(x_front, cz, cy, r * 0.74, r * 0.74, 18, shade(gold, 0.55));
    paint.disc(x_front, cz, cy, r * 0.64, r * 0.64, 18, shade(gold, 1.15));
    paint.disc(x_front, cz, cy, r * 0.50, r * 0.50, 18, hex(0x111214));
    paint.disc(x_front, cz, cy, r * 0.40, r * 0.40, 16, hex(0xd8d4c6));
    paint.disc(x_front, cz, cy, r * 0.18, r * 0.18, 12, shade(gold, 1.12));
    paint.stroke_zy(
        x_front,
        &polygon_zy(cz, cy, r * 0.50, r * 0.50, 18, 0.0),
        0.6,
        shade(gold, 0.38),
    );
    paint.arc(
        x_front,
        cz,
        cy,
        r * 0.92,
        r * 0.92,
        PI * 0.58,
        PI * 1.05,
        0.9,
        rgb(0xffffff).opacity(0.28).into(),
    );
}

/// BIOS flashback button: rounded dark housing with an accent-ringed button.
fn paint_flashback(paint: &mut Paint<'_>) {
    let (z0, z1, y0, y1) = (paint.z0, paint.z1, paint.y0, paint.y1);
    let w = paint.width_z();
    let h = paint.height_y();
    let cz = paint.center_z();
    let cy = paint.center_y();
    let r = w.min(h);
    let outline = rounded_rect_zy(z0, z1, y0, y1, 0.07, 4);
    let body: Hsla = hex(0x232a35);
    let x_front = paint.x_front;
    paint.prism(
        &outline,
        x_front,
        paint.x_panel,
        body,
        hex(0x2c3442),
        hex(0x0c0e12),
        0.8,
    );
    if paint.eye.x >= x_front {
        return;
    }
    // Round button pad with the theme accent ring.
    paint.disc(x_front, cz, cy, r * 0.31, r * 0.31, 18, hex(0x1b2029));
    paint.disc(x_front, cz, cy, r * 0.27, r * 0.27, 18, hex(0x394458));
    paint.stroke_zy(
        x_front,
        &polygon_zy(cz, cy, r * 0.31, r * 0.31, 18, 0.0),
        1.0,
        paint.palette.accent.opacity(0.85),
    );
    paint.disc(x_front, cz, cy, r * 0.085, r * 0.085, 10, hex(0x7c88a0));
    // Small label slot below the button.
    let slot = rect_zy(cz - r * 0.18, cz + r * 0.18, y0 + h * 0.10, y0 + h * 0.17);
    paint.fill_zy(x_front, &slot, hex(0x141820));
}

#[cfg(test)]
mod tests {
    use super::{outline_center, polygon_zy, rect_zy, rounded_rect_zy, scale_outline};

    #[test]
    fn outlines_stay_counter_clockwise_and_inside_their_bounds() {
        let rect = rect_zy(-1., 1., -0.5, 0.5);
        assert_eq!(rect, vec![(-1., -0.5), (1., -0.5), (1., 0.5), (-1., 0.5)]);
        let rounded = rounded_rect_zy(-1., 1., -0.5, 0.5, 0.1, 3);
        assert!(rounded.len() >= 12);
        // Every consecutive edge of a convex counter-clockwise outline turns
        // left in the (z, y) plane.
        let mut previous = 0.0_f32;
        let count = rounded.len();
        for index in 0..count {
            let a = rounded[index];
            let b = rounded[(index + 1) % count];
            let c = rounded[(index + 2) % count];
            let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
            assert!(cross >= -1e-4, "edge {index} turns right: {cross}");
            previous += cross;
        }
        assert!(previous.is_finite());
        let circle = polygon_zy(0., 0., 0.4, 0.2, 24, 0.);
        assert_eq!(circle.len(), 24);
        assert!(circle.iter().all(|&(z, y)| z.abs() <= 0.4001 && y.abs() <= 0.2001));
    }

    #[test]
    fn scaling_an_outline_keeps_its_center_and_reduces_its_extent() {
        let rect = rect_zy(-2., 2., -1., 1.);
        let (cz, cy) = outline_center(&rect);
        assert_eq!((cz, cy), (0., 0.));
        let inner = scale_outline(&rect, cz, cy, 0.5, 0.5);
        let (inner_cz, inner_cy) = outline_center(&inner);
        assert!((inner_cz).abs() < 1e-5 && (inner_cy).abs() < 1e-5);
        assert!(inner.iter().all(|&(z, y)| z.abs() <= 1.0001 && y.abs() <= 0.5001));
    }
}
