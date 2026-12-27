//! Special analysis images drawn in map-picture pixel space.
//!
//! The live overlay is painted with egui shapes every frame, but full-match
//! views (trajectory / scatter / heatmap) have tens of thousands of samples.
//! They are rasterized once into an RGBA overlay in the map picture's pixel
//! coordinates, uploaded as a texture and composited over the map. The same
//! renderer also produces the PNG pixels for "导出图片".

use std::sync::OnceLock;

use eframe::egui::Color32;
use rayon::prelude::*;

use crate::battle_log::BattleLog;
use crate::gui::projection::{FitMode, Projection, Rotation};

/// Hunter marker color.
pub const HUNTER_COLOR: Color32 = Color32::from_rgb(233, 118, 118);
/// Distinct marker colors for survivors in encounter order.
pub const SURVIVOR_COLORS: [Color32; 8] = [
    Color32::from_rgb(120, 190, 240), // blue
    Color32::from_rgb(126, 211, 143), // green
    Color32::from_rgb(244, 186, 90),  // amber
    Color32::from_rgb(190, 140, 250), // purple
    Color32::from_rgb(90, 214, 214),  // teal
    Color32::from_rgb(250, 140, 200), // pink
    Color32::from_rgb(196, 226, 112), // lime
    Color32::from_rgb(255, 160, 96),  // orange
];

/// Color of one player: the hunter keeps the red marker; survivors use the
/// palette in encounter order (wrapping only for unusually large lobbies).
pub fn player_color(unit_type: i64, survivor_index: usize) -> Color32 {
    if unit_type == 1 {
        HUNTER_COLOR
    } else {
        SURVIVOR_COLORS[survivor_index % SURVIVOR_COLORS.len()]
    }
}

/// Special analysis picture shown over the map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnalysisImageKind {
    Live,
    Trajectory,
    Scatter,
    Heatmap,
}

impl AnalysisImageKind {
    pub const ALL: [AnalysisImageKind; 4] = [
        AnalysisImageKind::Live,
        AnalysisImageKind::Trajectory,
        AnalysisImageKind::Scatter,
        AnalysisImageKind::Heatmap,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AnalysisImageKind::Live => "实时位置",
            AnalysisImageKind::Trajectory => "走线图",
            AnalysisImageKind::Scatter => "散点图",
            AnalysisImageKind::Heatmap => "热力图",
        }
    }
}

/// Region of the map picture to rasterize and the output texture size.
///
/// Rendering only the visible crop at the current screen resolution keeps the
/// vector-like analysis pictures crisp at every zoom level instead of
/// magnifying one fixed map-resolution texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OverlayCrop {
    /// Top-left corner and size of the region in map-picture pixels.
    pub source: [f32; 4],
    /// Output texture size in pixels (normally the visible size in device
    /// pixels).
    pub output: [usize; 2],
}

/// Projects world positions through the map-picture frame and then onto the
/// cropped output texture.
#[derive(Clone, Copy)]
struct Canvas<'a> {
    projection: &'a Projection,
    origin: (f32, f32),
    scale: (f32, f32),
}

impl Canvas<'_> {
    fn project(&self, x: f64, z: f64) -> (f32, f32) {
        let (u, v) = self.projection.project(x, z);
        (
            (u - self.origin.0) * self.scale.0,
            (v - self.origin.1) * self.scale.1,
        )
    }

    fn heading_to_screen(&self, heading: f32) -> f32 {
        self.projection.heading_to_screen(heading)
    }

    /// Output-texture pixels per map-picture pixel.
    fn pixel_scale(&self) -> f32 {
        self.scale.0
    }
}

/// Renders one analysis picture in map-picture pixel space.
///
/// `current_time` is only used by [`AnalysisImageKind::Live`] (for exporting
/// the current frame); the other kinds cover the whole match.
pub fn render_overlay(
    log: &BattleLog,
    bounds: (f64, f64, f64, f64),
    rotation: Rotation,
    mirror_x: bool,
    fit: FitMode,
    width: usize,
    height: usize,
    kind: AnalysisImageKind,
    current_time: f64,
) -> Vec<Color32> {
    render_overlay_view(
        log,
        bounds,
        rotation,
        mirror_x,
        fit,
        [width, height],
        OverlayCrop {
            source: [0.0, 0.0, width as f32, height as f32],
            output: [width, height],
        },
        kind,
        current_time,
    )
}

/// Renders one analysis picture cropped to `crop.source` of the full
/// `map_size` picture at `crop.output` resolution.
///
/// The drawing scale follows the output density, so lines and markers keep
/// their on-screen size relative to the map while every edge is rasterized at
/// native screen resolution.
#[allow(clippy::too_many_arguments)]
pub fn render_overlay_view(
    log: &BattleLog,
    bounds: (f64, f64, f64, f64),
    rotation: Rotation,
    mirror_x: bool,
    fit: FitMode,
    map_size: [usize; 2],
    crop: OverlayCrop,
    kind: AnalysisImageKind,
    current_time: f64,
) -> Vec<Color32> {
    let [out_w, out_h] = crop.output;
    let mut pixels = vec![Color32::TRANSPARENT; out_w * out_h];
    let [x0, y0, source_w, source_h] = crop.source;
    if out_w == 0 || out_h == 0 || source_w <= 0.0 || source_h <= 0.0 {
        return pixels;
    }
    let (map_w, map_h) = (map_size[0].max(1) as f32, map_size[1].max(1) as f32);
    let projection = Projection::new(bounds, rotation, mirror_x, fit, map_w, map_h);
    let scale = (out_w as f32 / source_w, out_h as f32 / source_h);
    let canvas = Canvas {
        projection: &projection,
        origin: (x0, y0),
        scale,
    };
    let base_scale = (map_w.max(map_h) / 1600.0).max(0.5);
    let line_scale = base_scale * scale.0;
    match kind {
        AnalysisImageKind::Live => {
            render_live(
                log,
                &canvas,
                out_w,
                out_h,
                line_scale,
                current_time,
                &mut pixels,
            );
        }
        AnalysisImageKind::Trajectory => {
            render_trajectories(log, &canvas, out_w, out_h, line_scale, &mut pixels);
        }
        AnalysisImageKind::Scatter => {
            render_scatter(log, &canvas, out_w, out_h, line_scale, &mut pixels);
        }
        AnalysisImageKind::Heatmap => {
            render_heatmap(log, &canvas, out_w, out_h, &mut pixels);
        }
    }
    pixels
}

/// Display color for the next player in roster order, advancing the survivor
/// palette slot counter for non-hunter entries.
pub fn next_player_color(unit_type: i64, survivor_index: &mut usize) -> Color32 {
    let color = player_color(unit_type, *survivor_index);
    if unit_type != 1 {
        *survivor_index += 1;
    }
    color
}

/// Iterates players paired with their display color, assigning survivor
/// palette slots in roster order.
pub fn players_with_colors(
    log: &BattleLog,
) -> impl Iterator<Item = (&crate::battle_log::TrackedPlayer, Color32)> {
    let mut survivor_index = 0usize;
    log.players.iter().map(move |player| {
        let color = next_player_color(player.unit_type, &mut survivor_index);
        (player, color)
    })
}

/// Current-time view: short trails, current markers and heading arrows.
fn render_live(
    log: &BattleLog,
    canvas: &Canvas<'_>,
    width: usize,
    height: usize,
    scale: f32,
    current_time: f64,
    pixels: &mut [Color32],
) {
    let window = 8.0;
    let dot_radius = 7.0 * scale;
    let heading_length = 17.0 * scale;
    // Reuse one path buffer across players instead of allocating per trail.
    let mut path: Vec<(f32, f32)> = Vec::new();
    for (player, color) in players_with_colors(log) {
        if player.samples.is_empty() {
            continue;
        }
        let end = player
            .samples
            .partition_point(|sample| sample.t <= current_time);
        let start = player
            .samples
            .partition_point(|sample| sample.t < current_time - window);
        if end > start + 1 {
            path.clear();
            path.extend(
                player.samples[start..end]
                    .iter()
                    .map(|sample| canvas.project(sample.x, sample.z)),
            );
            draw_polyline(
                pixels,
                width,
                height,
                &path,
                1.2 * scale,
                color.gamma_multiply(0.45),
                1.0,
            );
        }
        let sample = player.samples[if end == 0 { 0 } else { end - 1 }];
        let (px, py) = canvas.project(sample.x, sample.z);
        if let Some(heading) = sample.heading {
            let radians = canvas.heading_to_screen(heading).to_radians();
            let (dx, dy) = (radians.cos(), radians.sin());
            draw_segment(
                pixels,
                width,
                height,
                (px, py),
                (px + dx * heading_length, py + dy * heading_length),
                1.8 * scale,
                color,
                1.0,
            );
        }
        // Dark outline keeps the marker readable on light map panels.
        stamp_disc(
            pixels,
            width,
            height,
            px,
            py,
            dot_radius + 1.2 * scale,
            Color32::BLACK,
            1.0,
        );
        stamp_disc(pixels, width, height, px, py, dot_radius, color, 1.0);
    }
}

/// Precomputed coverage masks for one disc style (radius, opacity, color).
///
/// The continuous center is quantized to 4×4 sub-pixel phases; each phase
/// stores the final source alpha for every pixel of the bounding box, so
/// stamping a disc costs only integer blends instead of per-pixel square
/// roots and float coverage math.
struct DiscStampSet {
    color: Color32,
    min_dx: i32,
    max_dx: i32,
    min_dy: i32,
    max_dy: i32,
    width: usize,
    height: usize,
    reach: f32,
    /// `alphas[phase_y * 4 + phase_x]` holds `width * height` alpha values.
    alphas: Vec<u8>,
    /// Premultiplied color contribution of this stamp for each source alpha
    /// (`(channel * alpha + 127) / 255`): constant per set, so the inner
    /// blend reads a table instead of multiplying and dividing per pixel.
    src_r: [u8; 256],
    src_g: [u8; 256],
    src_b: [u8; 256],
}

impl DiscStampSet {
    fn new(radius: f32, color: Color32, opacity: f32) -> Option<DiscStampSet> {
        if opacity <= 0.0 || color.a() == 0 {
            return None;
        }
        let r = radius.max(0.5);
        let reach = r + 0.5;
        let min_d = (-reach - 0.5).ceil() as i32;
        let max_d = (reach + 0.25).floor() as i32;
        let width = (max_d - min_d + 1).max(1) as usize;
        let height = width;
        let phase_len = width * height;
        let inner = (r - 0.5).max(0.0);
        let inner_sq = inner * inner;
        let color_alpha = color.a() as f32;
        let mut alphas = vec![0u8; phase_len * 16];
        for phase_y in 0..4 {
            for phase_x in 0..4 {
                let offset = (phase_y * 4 + phase_x) * phase_len;
                let fy_base = phase_y as f32 * 0.25;
                let fx_base = phase_x as f32 * 0.25;
                for row in 0..height {
                    let dy = (min_d + row as i32) as f32 + 0.5 - fy_base;
                    let dy_sq = dy * dy;
                    for col in 0..width {
                        let dx = (min_d + col as i32) as f32 + 0.5 - fx_base;
                        let dist_sq = dx * dx + dy_sq;
                        let coverage = if dist_sq <= inner_sq {
                            opacity
                        } else {
                            (reach - dist_sq.sqrt()).clamp(0.0, 1.0) * opacity
                        };
                        let alpha = (color_alpha * coverage).round().clamp(0.0, 255.0) as u8;
                        alphas[offset + row * width + col] = alpha;
                    }
                }
            }
        }
        let mut src_r = [0u8; 256];
        let mut src_g = [0u8; 256];
        let mut src_b = [0u8; 256];
        for alpha in 0..256usize {
            src_r[alpha] = ((color.r() as u32 * alpha as u32 + 127) / 255) as u8;
            src_g[alpha] = ((color.g() as u32 * alpha as u32 + 127) / 255) as u8;
            src_b[alpha] = ((color.b() as u32 * alpha as u32 + 127) / 255) as u8;
        }
        Some(DiscStampSet {
            color,
            min_dx: min_d,
            max_dx: max_d,
            min_dy: min_d,
            max_dy: max_d,
            width,
            height,
            reach,
            alphas,
            src_r,
            src_g,
            src_b,
        })
    }

    /// Stamps the disc at `(cx, cy)` into one horizontal band of the overlay.
    #[inline(always)]
    fn stamp(
        &self,
        pixels: &mut [Color32],
        width: usize,
        band_y0: i32,
        band_rows: usize,
        cx: f32,
        cy: f32,
    ) {
        if !cx.is_finite() || !cy.is_finite() {
            return;
        }
        let mut base_x = cx.floor() as i32;
        let mut base_y = cy.floor() as i32;
        let mut phase_x = ((cx - base_x as f32) * 4.0).round() as i32;
        let mut phase_y = ((cy - base_y as f32) * 4.0).round() as i32;
        if phase_x >= 4 {
            phase_x = 0;
            base_x = base_x.saturating_add(1);
        }
        if phase_y >= 4 {
            phase_y = 0;
            base_y = base_y.saturating_add(1);
        }
        let y_start = base_y.saturating_add(self.min_dy).max(band_y0);
        let y_end = base_y
            .saturating_add(self.max_dy)
            .min(band_y0 + band_rows as i32 - 1);
        if y_start > y_end {
            return;
        }
        let x_start = base_x.saturating_add(self.min_dx).max(0);
        let x_end = base_x.saturating_add(self.max_dx).min(width as i32 - 1);
        if x_start > x_end {
            return;
        }
        let phase_len = self.width * self.height;
        let mask = &self.alphas[(phase_y * 4 + phase_x) as usize * phase_len..][..phase_len];
        let color = self.color;
        let min_dx = self.min_dx;
        let min_dy = self.min_dy;
        let stamp_width = self.width;
        let x_offset = (x_start - base_x - min_dx) as usize;
        let x_count = (x_end - x_start + 1) as usize;
        for y in y_start..=y_end {
            let mask_row = (y - base_y - min_dy) as usize * stamp_width + x_offset;
            let row = (y - band_y0) as usize * width + x_start as usize;
            // Slice the row spans once: the inner loop then zips pixel and
            // alpha slices without any per-pixel index or bounds checks.
            let dst = &mut pixels[row..row + x_count];
            let alphas = &mask[mask_row..mask_row + x_count];
            let (src_r, src_g, src_b) = (&self.src_r, &self.src_g, &self.src_b);
            for (pixel, &alpha) in dst.iter_mut().zip(alphas.iter()) {
                if alpha == 0 {
                    continue;
                }
                if alpha == 255 {
                    *pixel = color;
                    continue;
                }
                let a = alpha as u32;
                let inv = 255 - a;
                let index = alpha as usize;
                let dst = *pixel;
                let r_out =
                    (src_r[index] as u32 + (dst.r() as u32 * inv + 127) / 255).min(255) as u8;
                let g_out =
                    (src_g[index] as u32 + (dst.g() as u32 * inv + 127) / 255).min(255) as u8;
                let b_out =
                    (src_b[index] as u32 + (dst.b() as u32 * inv + 127) / 255).min(255) as u8;
                let a_out = (a + (dst.a() as u32 * inv + 127) / 255).min(255) as u8;
                *pixel = Color32::from_rgba_premultiplied(r_out, g_out, b_out, a_out);
            }
        }
    }
}

/// Rows per parallel band: one band per rayon worker keeps every pixel's
/// blend order identical to a serial pass.
fn band_rows(height: usize) -> usize {
    let threads = rayon::current_num_threads().max(1);
    height.div_ceil(threads).max(1)
}

/// Runs `draw` once per horizontal band of `pixels` in parallel. Bands are
/// blended independently so the result matches a serial top-to-bottom pass.
fn for_each_band(
    pixels: &mut [Color32],
    width: usize,
    height: usize,
    draw: impl Fn(&mut [Color32], i32, usize, i32) + Sync,
) {
    let rows = band_rows(height);
    pixels
        .par_chunks_mut(rows * width)
        .enumerate()
        .for_each(|(band_index, band)| {
            let band_y0 = (band_index * rows) as i32;
            let band_rows = band.len() / width;
            if band_rows == 0 {
                return;
            }
            let band_y1 = band_y0 + band_rows as i32;
            draw(band, band_y0, band_rows, band_y1);
        });
}

/// Whole-match paths per player.
fn render_trajectories(
    log: &BattleLog,
    canvas: &Canvas<'_>,
    width: usize,
    height: usize,
    scale: f32,
    pixels: &mut [Color32],
) {
    let line_radius = 1.3 * scale;
    let opacity = 0.9;
    let mut tracks: Vec<(
        Vec<(f32, f32)>,
        Color32,
        Option<DiscStampSet>,
        Option<DiscStampSet>,
        Option<DiscStampSet>,
    )> = Vec::new();
    for (player, color) in players_with_colors(log) {
        if player.samples.is_empty() {
            continue;
        }
        // Keep points at least ~1.2 px apart; dense 10 Hz streams collapse to
        // a smooth line without changing its visible shape.
        let min_step = 1.2f32 * canvas.pixel_scale();
        let min_step_sq = min_step * min_step;
        let mut path: Vec<(f32, f32)> = Vec::with_capacity(player.samples.len());
        let mut last: Option<(f32, f32)> = None;
        for (index, sample) in player.samples.iter().enumerate() {
            let point = canvas.project(sample.x, sample.z);
            let keep = match last {
                None => true,
                Some((lx, ly)) => {
                    let dx = point.0 - lx;
                    let dy = point.1 - ly;
                    dx * dx + dy * dy >= min_step_sq || index + 1 == player.samples.len()
                }
            };
            if keep {
                path.push(point);
                last = Some(point);
            }
        }
        tracks.push((
            path,
            color,
            DiscStampSet::new(line_radius, color, opacity),
            DiscStampSet::new(3.6 * scale, color, 1.0),
            DiscStampSet::new(3.0 * scale, color, 1.0),
        ));
    }
    let start_white = DiscStampSet::new(5.0 * scale, Color32::WHITE, 1.0);
    let end_black = DiscStampSet::new(4.2 * scale, Color32::BLACK, 1.0);
    for_each_band(
        pixels,
        width,
        height,
        |band, band_y0, band_rows, band_y1| {
            for (path, _, line_stamp, start_tint, end_tint) in &tracks {
                let Some(stamp) = line_stamp else {
                    continue;
                };
                for pair in path.windows(2) {
                    let start = pair[0];
                    let end = pair[1];
                    let min_y = start.1.min(end.1) - stamp.reach;
                    let max_y = start.1.max(end.1) + stamp.reach;
                    if max_y < band_y0 as f32 || min_y > band_y1 as f32 {
                        continue;
                    }
                    draw_segment_masked(band, width, band_y0, band_rows, start, end, stamp);
                }
                if let Some(&start) = path.first() {
                    if let Some(white) = &start_white {
                        white.stamp(band, width, band_y0, band_rows, start.0, start.1);
                    }
                    if let Some(tint) = start_tint {
                        tint.stamp(band, width, band_y0, band_rows, start.0, start.1);
                    }
                }
                if let Some(&end) = path.last() {
                    if let Some(black) = &end_black {
                        black.stamp(band, width, band_y0, band_rows, end.0, end.1);
                    }
                    if let Some(tint) = end_tint {
                        tint.stamp(band, width, band_y0, band_rows, end.0, end.1);
                    }
                }
            }
        },
    );
}

/// Walks a segment at roughly one pixel steps, calling `plot` at each point.
fn walk_segment(start: (f32, f32), end: (f32, f32), mut plot: impl FnMut(f32, f32)) {
    let (x0, y0) = start;
    let (x1, y1) = end;
    let dx = x1 - x0;
    let dy = y1 - y0;
    let steps = dx.abs().max(dy.abs()).ceil().max(1.0);
    let step = 1.0 / steps;
    let mut t = 0.0f32;
    while t <= 1.0 {
        plot(x0 + dx * t, y0 + dy * t);
        t += step;
    }
}

fn draw_segment_masked(
    pixels: &mut [Color32],
    width: usize,
    band_y0: i32,
    band_rows: usize,
    start: (f32, f32),
    end: (f32, f32),
    stamp: &DiscStampSet,
) {
    walk_segment(start, end, |x, y| {
        stamp.stamp(pixels, width, band_y0, band_rows, x, y);
    });
}

/// Position samples as small semi-transparent dots; denser areas build up.
fn render_scatter(
    log: &BattleLog,
    canvas: &Canvas<'_>,
    width: usize,
    height: usize,
    scale: f32,
    pixels: &mut [Color32],
) {
    let radius = 1.45 * scale;
    let opacity = 0.5;
    let mut tracks: Vec<(Vec<(f32, f32)>, DiscStampSet)> = Vec::new();
    for (player, color) in players_with_colors(log) {
        let Some(stamp) = DiscStampSet::new(radius, color, opacity) else {
            continue;
        };
        let stride = (player.samples.len() / 25_000).max(1);
        let points: Vec<(f32, f32)> = player
            .samples
            .iter()
            .step_by(stride)
            .map(|sample| canvas.project(sample.x, sample.z))
            .collect();
        if !points.is_empty() {
            tracks.push((points, stamp));
        }
    }
    for_each_band(
        pixels,
        width,
        height,
        |band, band_y0, band_rows, band_y1| {
            for (points, stamp) in &tracks {
                for &(px, py) in points {
                    if py + stamp.reach < band_y0 as f32 || py - stamp.reach > band_y1 as f32 {
                        continue;
                    }
                    stamp.stamp(band, width, band_y0, band_rows, px, py);
                }
            }
        },
    );
}

/// Number of buckets in the heatmap color lookup table.
const HEAT_LUT_SIZE: usize = 1024;

/// Color and alpha for each density bucket (`t = ratio.powf(0.42)`), so the
/// per-cell work is one table lookup instead of a `powf` plus gradient
/// interpolation.
fn heat_color_lut() -> &'static [Color32; HEAT_LUT_SIZE] {
    static LUT: OnceLock<[Color32; HEAT_LUT_SIZE]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [Color32::TRANSPARENT; HEAT_LUT_SIZE];
        for (index, slot) in table.iter_mut().enumerate() {
            let ratio = (index as f32 + 0.5) / HEAT_LUT_SIZE as f32;
            let t = ratio.powf(0.42);
            let alpha = (t * 230.0).round().clamp(0.0, 255.0) as u8;
            if alpha == 0 {
                continue;
            }
            let (r, g, b) = heat_color(t);
            *slot = Color32::from_rgba_unmultiplied(r, g, b, alpha);
        }
        table
    })
}

/// Position density heatmap over all players.
fn render_heatmap(
    log: &BattleLog,
    canvas: &Canvas<'_>,
    width: usize,
    height: usize,
    pixels: &mut [Color32],
) {
    // Two map-picture pixels per density cell, scaled to the render density.
    let cell = (2.0 * canvas.pixel_scale()).round().max(1.0) as usize;
    let grid_w = width.div_ceil(cell);
    let grid_h = height.div_ceil(cell);
    if grid_w == 0 || grid_h == 0 {
        return;
    }
    let mut counts = vec![0.0f32; grid_w * grid_h];
    let mut any = false;
    for player in &log.players {
        for sample in &player.samples {
            let (x, y) = canvas.project(sample.x, sample.z);
            let gx = ((x.max(0.0) as usize) / cell).min(grid_w - 1);
            let gy = ((y.max(0.0) as usize) / cell).min(grid_h - 1);
            counts[gy * grid_w + gx] += 1.0;
            any = true;
        }
    }
    if !any {
        return;
    }
    // Separable box blur softens isolated stops into heat blobs.
    let blur = blur_grid(&counts, grid_w, grid_h, 2);
    let max = blur.iter().fold(0.0f32, |a, &b| a.max(b));
    if max <= 0.0 {
        return;
    }
    let inv_max = 1.0 / max;
    let lut = heat_color_lut();
    // One task per grid row writes its (one or two) pixel rows; building a
    // full color row first lets each output row be copied with `fill` /
    // memcpy instead of scattered 2x2 writes.
    let row_bytes = cell * width;
    pixels
        .par_chunks_mut(row_bytes)
        .enumerate()
        .for_each(|(gy, band)| {
            if gy >= grid_h {
                return;
            }
            let grid_row = gy * grid_w;
            // First output row doubles as the staging buffer.
            let (first, rest) = band.split_at_mut(width);
            for gx in 0..grid_w {
                let density = blur[grid_row + gx];
                let color = if density <= 0.0001 {
                    continue;
                } else {
                    let index = ((density * inv_max) * HEAT_LUT_SIZE as f32) as usize;
                    let color = lut[index.min(HEAT_LUT_SIZE - 1)];
                    if color.a() == 0 {
                        continue;
                    }
                    color
                };
                let x0 = gx * cell;
                let x_end = (x0 + cell).min(width);
                first[x0..x_end].fill(color);
            }
            for row in rest.chunks_mut(width) {
                row.copy_from_slice(first);
            }
        });
}

/// Width of one column block in the parallel vertical blur pass.
const BLUR_COLUMN_BLOCK: usize = 32;

/// Runs one column block of the vertical box-blur pass. `out_base` points at
/// the output buffer; each block owns columns `x0..x0+block`, which are
/// disjoint across blocks so parallel callers may write concurrently.
#[allow(clippy::too_many_arguments)]
fn blur_vertical_block(
    tmp: &[f32],
    width: usize,
    height: usize,
    radius: usize,
    inv_window: f32,
    x0: usize,
    block: usize,
    out_base: *mut f32,
) {
    let mut sums = [0.0f32; BLUR_COLUMN_BLOCK];
    let sums = &mut sums[..block];
    for y in 0..height.min(radius + 1) {
        let row = &tmp[y * width + x0..y * width + x0 + block];
        for i in 0..block {
            sums[i] += row[i];
        }
    }
    for y in 0..height {
        let row_start = y * width + x0;
        for i in 0..block {
            // SAFETY: `row_start + i` is inside the output allocation, and
            // column block indices are disjoint across callers.
            unsafe { *out_base.add(row_start + i) = sums[i] * inv_window };
        }
        if y + radius + 1 < height {
            let row_start = (y + radius + 1) * width + x0;
            for i in 0..block {
                sums[i] += tmp[row_start + i];
            }
        }
        if y >= radius {
            let row_start = (y - radius) * width + x0;
            for i in 0..block {
                sums[i] -= tmp[row_start + i];
            }
        }
    }
}

fn blur_grid(src: &[f32], width: usize, height: usize, radius: usize) -> Vec<f32> {
    let mut tmp = vec![0.0f32; src.len()];
    let window = (radius * 2 + 1) as f32;
    let inv_window = 1.0 / window;
    // Horizontal pass: one sliding window per row, rows run in parallel.
    tmp.par_chunks_mut(width)
        .enumerate()
        .for_each(|(y, row_out)| {
            let row = &src[y * width..(y + 1) * width];
            let mut sum = 0.0f32;
            for value in row.iter().take(width.min(radius + 1)) {
                sum += *value;
            }
            for x in 0..width {
                row_out[x] = sum * inv_window;
                if x + radius + 1 < width {
                    sum += row[x + radius + 1];
                }
                if x >= radius {
                    sum -= row[x - radius];
                }
            }
        });
    // Vertical pass: each column block is independent, so blocks run in
    // parallel and each task walks a narrow column strip with a sliding sum.
    let mut out = vec![0.0f32; src.len()];
    let blocks = width.div_ceil(BLUR_COLUMN_BLOCK);
    if blocks <= 1 || height < 64 {
        let out_base = out.as_mut_ptr();
        for block_index in 0..blocks {
            let x0 = block_index * BLUR_COLUMN_BLOCK;
            let block = (width - x0).min(BLUR_COLUMN_BLOCK);
            blur_vertical_block(&tmp, width, height, radius, inv_window, x0, block, out_base);
        }
        return out;
    }
    // SAFETY: every block owns a disjoint set of column indices and writes
    // exactly those elements; `tmp` is only read.
    struct OutPtr(*mut f32);
    unsafe impl Send for OutPtr {}
    unsafe impl Sync for OutPtr {}
    let out_ptr = OutPtr(out.as_mut_ptr());
    let out_ref = &out_ptr;
    let tmp_ref = &tmp;
    (0..blocks).into_par_iter().for_each(move |block_index| {
        let x0 = block_index * BLUR_COLUMN_BLOCK;
        let block = (width - x0).min(BLUR_COLUMN_BLOCK);
        blur_vertical_block(
            tmp_ref, width, height, radius, inv_window, x0, block, out_ref.0,
        );
    });
    out
}

fn heat_color(t: f32) -> (u8, u8, u8) {
    const STOPS: [(f32, (f32, f32, f32)); 4] = [
        (0.0, (40.0, 90.0, 255.0)),
        (0.35, (40.0, 215.0, 220.0)),
        (0.65, (255.0, 220.0, 70.0)),
        (1.0, (255.0, 55.0, 40.0)),
    ];
    let t = t.clamp(0.0, 1.0);
    for pair in STOPS.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t <= t1 {
            let f = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
            return (
                (c0.0 + (c1.0 - c0.0) * f).round() as u8,
                (c0.1 + (c1.1 - c0.1) * f).round() as u8,
                (c0.2 + (c1.2 - c0.2) * f).round() as u8,
            );
        }
    }
    let last = STOPS[STOPS.len() - 1].1;
    (last.0 as u8, last.1 as u8, last.2 as u8)
}

fn draw_polyline(
    pixels: &mut [Color32],
    width: usize,
    height: usize,
    points: &[(f32, f32)],
    radius: f32,
    color: Color32,
    opacity: f32,
) {
    if points.len() < 2 {
        return;
    }
    for pair in points.windows(2) {
        draw_segment(
            pixels, width, height, pair[0], pair[1], radius, color, opacity,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_segment(
    pixels: &mut [Color32],
    width: usize,
    height: usize,
    start: (f32, f32),
    end: (f32, f32),
    radius: f32,
    color: Color32,
    opacity: f32,
) {
    walk_segment(start, end, |x, y| {
        stamp_disc(pixels, width, height, x, y, radius, color, opacity);
    });
}

/// Source-over blend of one premultiplied color at `coverage` onto `dst`.
/// Keeps the exact rounding of the original per-pixel code while avoiding the
/// work for fully covered or fully transparent pixels.
#[inline(always)]
fn blend_over(dst: Color32, color: Color32, coverage: f32) -> Color32 {
    let alpha = (color.a() as f32 * coverage).round() as u32;
    if alpha == 0 {
        return dst;
    }
    if alpha >= 255 {
        return color;
    }
    let inv = 255 - alpha;
    let r_out = (color.r() as u32 * alpha + 127) / 255 + (dst.r() as u32 * inv + 127) / 255;
    let g_out = (color.g() as u32 * alpha + 127) / 255 + (dst.g() as u32 * inv + 127) / 255;
    let b_out = (color.b() as u32 * alpha + 127) / 255 + (dst.b() as u32 * inv + 127) / 255;
    let a_out = alpha + (dst.a() as u32 * inv + 127) / 255;
    Color32::from_rgba_premultiplied(
        r_out.min(255) as u8,
        g_out.min(255) as u8,
        b_out.min(255) as u8,
        a_out.min(255) as u8,
    )
}

#[allow(clippy::too_many_arguments)]
fn stamp_disc(
    pixels: &mut [Color32],
    width: usize,
    height: usize,
    cx: f32,
    cy: f32,
    radius: f32,
    color: Color32,
    opacity: f32,
) {
    if opacity <= 0.0 || color.a() == 0 {
        return;
    }
    let r = radius.max(0.5);
    let reach = r + 0.5;
    let min_x = ((cx - reach).floor() as i32).max(0);
    let max_x = ((cx + reach).ceil() as i32).min(width as i32 - 1);
    let min_y = ((cy - reach).floor() as i32).max(0);
    let max_y = ((cy + reach).ceil() as i32).min(height as i32 - 1);
    if min_x > max_x || min_y > max_y {
        return;
    }
    // Pixels within `inner` of the center are fully covered: no sqrt needed.
    let inner = (r - 0.5).max(0.0);
    let inner_sq = inner * inner;
    let opaque_inside = opacity >= 1.0 && color.a() == 255;
    for y in min_y..=max_y {
        let dy = y as f32 + 0.5 - cy;
        let dy_sq = dy * dy;
        let row = y as usize * width;
        let mut dx = min_x as f32 + 0.5 - cx;
        for x in min_x..=max_x {
            let dist_sq = dx * dx + dy_sq;
            if dist_sq <= inner_sq {
                let index = row + x as usize;
                if opaque_inside {
                    pixels[index] = color;
                } else {
                    pixels[index] = blend_over(pixels[index], color, opacity);
                }
            } else {
                let coverage = (reach - dist_sq.sqrt()).clamp(0.0, 1.0) * opacity;
                if coverage > 0.0 {
                    let index = row + x as usize;
                    pixels[index] = blend_over(pixels[index], color, coverage);
                }
            }
            dx += 1.0;
        }
    }
}

/// Composites the premultiplied overlay over a straight-alpha map picture and
/// returns straight RGBA bytes ready for PNG encoding.
pub fn composite_on_map(base_rgba: &[u8], overlay: &[Color32]) -> Vec<u8> {
    let mut out = vec![0u8; base_rgba.len()];
    let pixels = overlay.len().min(base_rgba.len() / 4);
    const CHUNK: usize = 8192;
    out[..pixels * 4]
        .par_chunks_mut(CHUNK * 4)
        .zip(overlay[..pixels].par_chunks(CHUNK))
        .zip(base_rgba[..pixels * 4].par_chunks(CHUNK * 4))
        .for_each(|((out_chunk, overlay_chunk), base_chunk)| {
            for (index, &ov) in overlay_chunk.iter().enumerate() {
                let base_offset = index * 4;
                if ov.a() == 0 {
                    // Transparent overlay pixel: the map pixel is unchanged.
                    out_chunk[base_offset..base_offset + 4]
                        .copy_from_slice(&base_chunk[base_offset..base_offset + 4]);
                    continue;
                }
                let p = &base_chunk[base_offset..base_offset + 4];
                let base = Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]);
                let ov_a = ov.a() as u32;
                let inv = 255 - ov_a;
                let pr = ov.r() as u32 + (base.r() as u32 * inv + 127) / 255;
                let pg = ov.g() as u32 + (base.g() as u32 * inv + 127) / 255;
                let pb = ov.b() as u32 + (base.b() as u32 * inv + 127) / 255;
                let pa = ov_a + (base.a() as u32 * inv + 127) / 255;
                if pa == 0 {
                    continue;
                }
                out_chunk[base_offset] = (pr * 255 / pa).min(255) as u8;
                out_chunk[base_offset + 1] = (pg * 255 / pa).min(255) as u8;
                out_chunk[base_offset + 2] = (pb * 255 / pa).min(255) as u8;
                out_chunk[base_offset + 3] = pa.min(255) as u8;
            }
        });
    out
}

/// Encodes tightly packed RGBA8 pixels as PNG bytes.
pub fn encode_png_rgba(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width as u32, height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        // Fast (fdeflate) is ~4x quicker than the default level for export
        // pictures while keeping a comparable file size.
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| format!("PNG 写入失败：{error}"))?;
        writer
            .write_image_data(rgba)
            .map_err(|error| format!("PNG 编码失败：{error}"))?;
        writer
            .finish()
            .map_err(|error| format!("PNG 收尾失败：{error}"))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::battle_log::{PositionSample, TrackedPlayer};

    fn sample(t: f64, x: f64, z: f64, heading: Option<f32>) -> PositionSample {
        PositionSample { t, x, z, heading }
    }

    fn log() -> BattleLog {
        BattleLog {
            players: vec![
                TrackedPlayer {
                    uid: 1,
                    unique_id: "hunter".to_string(),
                    name: "hunter".to_string(),
                    unit_type: 1,
                    samples: (0..120)
                        .map(|i| sample(i as f64 * 0.1, -40.0 + i as f64 * 0.5, 10.0, Some(45.0)))
                        .collect(),
                },
                TrackedPlayer {
                    uid: 2,
                    unique_id: "s1".to_string(),
                    name: "s1".to_string(),
                    unit_type: 2,
                    samples: (0..120)
                        .map(|i| {
                            sample(
                                i as f64 * 0.1,
                                -10.0 + i as f64 * 0.3,
                                -20.0 + i as f64 * 0.4,
                                None,
                            )
                        })
                        .collect(),
                },
                TrackedPlayer {
                    uid: 3,
                    unique_id: "s2".to_string(),
                    name: "s2".to_string(),
                    unit_type: 2,
                    samples: (0..120)
                        .map(|i| {
                            sample(
                                i as f64 * 0.1,
                                20.0 - i as f64 * 0.2,
                                30.0 - i as f64 * 0.3,
                                None,
                            )
                        })
                        .collect(),
                },
            ],
            duration: 12.0,
            bounds: Some((-60.0, 60.0, -50.0, 50.0)),
            ..Default::default()
        }
    }

    #[test]
    fn every_analysis_kind_paints_something() {
        let log = log();
        let bounds = log.bounds.unwrap();
        let (w, h) = (320usize, 240usize);
        for kind in AnalysisImageKind::ALL {
            let pixels = render_overlay(
                &log,
                bounds,
                Rotation::None,
                false,
                FitMode::Stretch,
                w,
                h,
                kind,
                5.0,
            );
            assert_eq!(pixels.len(), w * h);
            let opaque = pixels.iter().filter(|pixel| pixel.a() > 0).count();
            assert!(opaque > 0, "{kind:?} produced an empty picture");
            assert!(
                pixels.iter().all(|pixel| {
                    pixel.r() <= pixel.a() && pixel.g() <= pixel.a() && pixel.b() <= pixel.a()
                }),
                "{kind:?} produced non-premultiplied pixels"
            );
            assert!(
                opaque < w * h,
                "{kind:?} painted over the whole picture instead of an overlay"
            );
        }
    }

    #[test]
    fn trajectory_marks_each_survivor_with_its_own_colour() {
        let log = log();
        let pixels = render_overlay(
            &log,
            log.bounds.unwrap(),
            Rotation::None,
            false,
            FitMode::Stretch,
            320,
            240,
            AnalysisImageKind::Trajectory,
            0.0,
        );
        let hunter = player_color(1, 0).gamma_multiply(0.9);
        let s1 = player_color(2, 0).gamma_multiply(0.9);
        let s2 = player_color(2, 1).gamma_multiply(0.9);
        assert_ne!(hunter, s1);
        assert_ne!(s1, s2);
        let all = [hunter, s1, s2];
        for color in all {
            let found = pixels.iter().any(|pixel| {
                pixel.a() > 0
                    && (pixel.r() as i32 - color.r() as i32).abs() <= 3
                    && (pixel.g() as i32 - color.g() as i32).abs() <= 3
                    && (pixel.b() as i32 - color.b() as i32).abs() <= 3
            });
            assert!(found, "missing trajectory colour {color:?}");
        }
    }

    #[test]
    fn cropped_render_places_samples_at_output_resolution() {
        // A single stationary dot at world origin: the cropped texture must
        // place it at the crop-relative center regardless of the output
        // density, which is what keeps zoomed overlays crisp.
        let mut log = log();
        log.players = vec![TrackedPlayer {
            uid: 1,
            unique_id: "p".to_string(),
            name: "p".to_string(),
            unit_type: 2,
            samples: vec![sample(0.0, 0.0, 0.0, None)],
        }];
        let bounds = (-100.0, 100.0, -100.0, 100.0);
        let crop = OverlayCrop {
            source: [75.0, 75.0, 50.0, 50.0],
            output: [200, 200],
        };
        let pixels = render_overlay_view(
            &log,
            bounds,
            Rotation::None,
            false,
            FitMode::Stretch,
            [200, 200],
            crop,
            AnalysisImageKind::Scatter,
            0.0,
        );
        assert_eq!(pixels.len(), 200 * 200);
        // World (0, 0) is map pixel (100, 100), i.e. output pixel (100, 100)
        // after removing the crop origin and scaling 4x.
        assert!(
            pixels[100 * 200 + 100].a() > 0,
            "dot must be drawn at the crop-relative centre"
        );
        assert_eq!(pixels[0], Color32::TRANSPARENT, "corners stay empty");
    }

    #[test]
    fn export_composites_and_encodes_png() {
        let log = log();
        let (w, h) = (64usize, 48usize);
        let base = vec![30u8; w * h * 4];
        let overlay = render_overlay(
            &log,
            log.bounds.unwrap(),
            Rotation::None,
            false,
            FitMode::Stretch,
            w,
            h,
            AnalysisImageKind::Scatter,
            0.0,
        );
        let rgba = composite_on_map(&base, &overlay);
        assert_eq!(rgba.len(), w * h * 4);
        assert!(rgba.iter().any(|byte| *byte != 30));
        let png = encode_png_rgba(w, h, &rgba).expect("png encodes");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let decoder = png::Decoder::new(std::io::Cursor::new(&png));
        let reader = decoder.read_info().expect("png decodes");
        assert_eq!(reader.info().size(), (w as u32, h as u32));
    }
}
