//! World coordinates -> map picture pixels.
//!
//! The replay records unit positions as `(x, z)` world metres, while the
//! bundled pictures are the game's radar minimap textures. The radar map table
//! (`pydata.scene_map_info`) gives each picture's exact world frame: a
//! `map_center` world point drawn at the picture center, a `map_scale` in
//! pixels per metre, and a `map_size` in pixels. Those frames are tabulated in
//! [`crate::gui::maps`] and used here. The radar draws `+x` to the right and
//! `+z` upwards, so the default orientation puts the largest `z` on the top
//! edge; the game textures are not rotated or mirrored.
//!
//! Two knobs stay configurable as manual overrides:
//!
//! * `rotation` / `mirror_x`: extra quarter turns or a horizontal flip applied
//!   on top of the default orientation (identity on every bundled map).
//! * `FitMode`: whether the world box is stretched onto the picture (corners
//!   line up exactly) or fitted while keeping the aspect ratio (letterboxed).

/// How the world box is mapped onto the picture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FitMode {
    /// Stretch both axes independently; world corners land on picture corners.
    Stretch,
    /// Keep the aspect ratio and center the result inside the picture.
    Uniform,
}

impl FitMode {
    pub const ALL: [FitMode; 2] = [FitMode::Stretch, FitMode::Uniform];

    pub fn label(self) -> &'static str {
        match self {
            FitMode::Stretch => "铺满（拉伸）",
            FitMode::Uniform => "等比（留边）",
        }
    }
}

/// A world-space rectangle: `(min_x, max_x, min_z, max_z)`.
pub type WorldBounds = (f64, f64, f64, f64);

/// Quarter-turn rotation applied before the picture mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rotation {
    None,
    Deg90,
    Deg180,
    Deg270,
}

impl Rotation {
    pub const ALL: [Rotation; 4] = [
        Rotation::None,
        Rotation::Deg90,
        Rotation::Deg180,
        Rotation::Deg270,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Rotation::None => "旋转 0°",
            Rotation::Deg90 => "旋转 90°",
            Rotation::Deg180 => "旋转 180°",
            Rotation::Deg270 => "旋转 270°",
        }
    }

    /// Whether the axes are swapped by this rotation.
    pub fn swaps_axes(self) -> bool {
        matches!(self, Rotation::Deg90 | Rotation::Deg270)
    }
}

/// Maps world positions onto a picture of a given pixel size.
#[derive(Clone, Copy, Debug)]
pub struct Projection {
    bounds: WorldBounds,
    rotation: Rotation,
    mirror_x: bool,
    fit: FitMode,
    /// Picture size in pixels.
    size: (f32, f32),
    /// Precomputed axes for the default orientation (no mirror/rotation,
    /// stretched): `None` keeps the general path. The overlay projects every
    /// trail sample and heading each frame, so this turns its hottest calls
    /// into two subtractions, two multiplies and two clamps.
    fast: Option<(f64, f64, f64, f64)>,
}

impl Projection {
    /// Builds a projection that maps `bounds` onto a `width x height` picture.
    pub fn new(
        bounds: WorldBounds,
        rotation: Rotation,
        mirror_x: bool,
        fit: FitMode,
        width: f32,
        height: f32,
    ) -> Projection {
        let bounds = normalise(bounds);
        let size = (width.max(1.0), height.max(1.0));
        let (min_x, max_x, min_z, max_z) = bounds;
        let fast = (rotation == Rotation::None
            && !mirror_x
            && fit == FitMode::Stretch
            && max_x > min_x
            && max_z > min_z)
            .then(|| {
                let scale_x = size.0 as f64 / (max_x - min_x);
                let scale_z = size.1 as f64 / (max_z - min_z);
                (min_x, max_z, scale_x, scale_z)
            });
        Projection {
            bounds,
            rotation,
            mirror_x,
            fit,
            size,
            fast,
        }
    }

    pub fn bounds(&self) -> WorldBounds {
        self.bounds
    }

    pub fn size(&self) -> (f32, f32) {
        self.size
    }

    /// Normalised picture coordinates for one world position, `(0..1, 0..1)`.
    ///
    /// `u` grows with `+x` (to the right); `v` grows with `-z` because the
    /// radar pictures draw `+z` upwards, so `max_z` is on the top edge.
    fn unit(&self, x: f64, z: f64) -> (f64, f64) {
        let (min_x, max_x, min_z, max_z) = self.bounds;
        let mut u = if max_x > min_x {
            (x - min_x) / (max_x - min_x)
        } else {
            0.5
        };
        let v = if max_z > min_z {
            (max_z - z) / (max_z - min_z)
        } else {
            0.5
        };
        if self.mirror_x {
            u = 1.0 - u;
        }
        match self.rotation {
            // Clockwise quarter turns of the world box.
            Rotation::None => (u, v),
            Rotation::Deg90 => (1.0 - v, u),
            Rotation::Deg180 => (1.0 - u, 1.0 - v),
            Rotation::Deg270 => (v, 1.0 - u),
        }
    }

    /// Projects one world position to picture pixels.
    ///
    /// The result is clamped to the picture so a stray sample can never be
    /// drawn outside the map.
    pub fn project(&self, x: f64, z: f64) -> (f32, f32) {
        if let Some((min_x, max_z, scale_x, scale_z)) = self.fast {
            let px = ((x - min_x) * scale_x).clamp(0.0, self.size.0 as f64);
            let py = ((max_z - z) * scale_z).clamp(0.0, self.size.1 as f64);
            return (px as f32, py as f32);
        }
        let (fx, fy) = self.project_fraction(x, z);
        (
            (fx.clamp(0.0, 1.0) * self.size.0 as f64) as f32,
            (fy.clamp(0.0, 1.0) * self.size.1 as f64) as f32,
        )
    }

    /// Projects a world position into picture fractions, possibly outside
    /// `0..1`; the caller decides whether to clamp.
    pub fn project_fraction(&self, x: f64, z: f64) -> (f64, f64) {
        let (u, v) = self.unit(x, z);
        let (width, height) = self.size;
        match self.fit {
            FitMode::Stretch => (u, v),
            FitMode::Uniform => {
                let (span_x, span_z) = self.rotated_spans();
                let scale = (width as f64 / span_x).min(height as f64 / span_z);
                let used_w = span_x * scale;
                let used_h = span_z * scale;
                let ox = (width as f64 - used_w) / 2.0;
                let oy = (height as f64 - used_h) / 2.0;
                (
                    (ox + u * used_w) / width as f64,
                    (oy + v * used_h) / height as f64,
                )
            }
        }
    }

    /// World spans in picture order after rotation.
    fn rotated_spans(&self) -> (f64, f64) {
        let (min_x, max_x, min_z, max_z) = self.bounds;
        let span_x = (max_x - min_x).max(1.0);
        let span_z = (max_z - min_z).max(1.0);
        if self.rotation.swaps_axes() {
            (span_z, span_x)
        } else {
            (span_x, span_z)
        }
    }

    /// World position under a picture-space fraction, `(0..1, 0..1)`.
    pub fn unproject(&self, u: f32, v: f32) -> (f64, f64) {
        let (min_x, max_x, min_z, max_z) = self.bounds;
        let (mut u, mut v) = (u as f64, v as f64);
        if self.fit == FitMode::Uniform {
            let (span_x, span_z) = self.rotated_spans();
            let (width, height) = (self.size.0 as f64, self.size.1 as f64);
            let scale = (width / span_x).min(height / span_z);
            let used_w = span_x * scale / width;
            let used_h = span_z * scale / height;
            let ox = (1.0 - used_w) / 2.0;
            let oy = (1.0 - used_h) / 2.0;
            u = ((u - ox) / used_w).clamp(0.0, 1.0);
            v = ((v - oy) / used_h).clamp(0.0, 1.0);
        }
        // Undo the rotation.
        let (mut nu, nv) = match self.rotation {
            Rotation::None => (u, v),
            Rotation::Deg90 => (v, 1.0 - u),
            Rotation::Deg180 => (1.0 - u, 1.0 - v),
            Rotation::Deg270 => (1.0 - v, u),
        };
        if self.mirror_x {
            nu = 1.0 - nu;
        }
        (min_x + (max_x - min_x) * nu, max_z - (max_z - min_z) * nv)
    }

    /// Projects a world heading (degrees) to screen degrees clockwise from +x.
    pub fn heading_to_screen(&self, heading: f32) -> f32 {
        // Rotate the unit direction with the same transform as the position.
        let radians = (heading as f64).to_radians();
        let dx = radians.cos();
        // World +z points up the picture, i.e. towards decreasing picture y.
        let dz = -radians.sin();
        // Mirroring flips the x component of every direction.
        let dx = if self.mirror_x { -dx } else { dx };
        let (du, dv) = match self.rotation {
            Rotation::None => (dx, dz),
            Rotation::Deg90 => (-dz, dx),
            Rotation::Deg180 => (-dx, -dz),
            Rotation::Deg270 => (dz, -dx),
        };
        (dv.atan2(du).to_degrees() as f32).rem_euclid(360.0)
    }
}

/// Keeps a box non-degenerate and correctly ordered.
fn normalise(bounds: WorldBounds) -> WorldBounds {
    let (mut min_x, mut max_x, mut min_z, mut max_z) = bounds;
    if min_x > max_x {
        std::mem::swap(&mut min_x, &mut max_x);
    }
    if min_z > max_z {
        std::mem::swap(&mut min_z, &mut max_z);
    }
    (min_x, max_x, min_z, max_z)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: WorldBounds = (-100.0, 100.0, -50.0, 50.0);

    fn proj(rotation: Rotation, mirror: bool, fit: FitMode) -> Projection {
        Projection::new(BOUNDS, rotation, mirror, fit, 200.0, 200.0)
    }

    #[test]
    fn stretch_puts_world_corners_on_picture_corners() {
        let p = proj(Rotation::None, false, FitMode::Stretch);
        // World (-x, +z) is the top-left corner; (+x, -z) is bottom-right.
        assert_eq!(p.project(-100.0, 50.0), (0.0, 0.0));
        assert_eq!(p.project(100.0, -50.0), (200.0, 200.0));
    }

    #[test]
    fn default_orientation_is_plus_x_right_and_plus_z_up() {
        let p = proj(Rotation::None, false, FitMode::Stretch);
        let (left, _) = p.project(-100.0, 0.0);
        let (right, _) = p.project(100.0, 0.0);
        assert!(left < right, "+x runs to the right");
        let (_, bottom) = p.project(0.0, -50.0);
        let (_, top) = p.project(0.0, 50.0);
        assert!(top < bottom, "+z runs upwards ({top} vs {bottom})");
        // The map center lands on the picture center.
        let (cx, cy) = p.project(0.0, 0.0);
        assert!((cx - 100.0).abs() < 0.001 && (cy - 100.0).abs() < 0.001);
    }

    #[test]
    fn no_point_ever_leaves_the_picture() {
        for rotation in Rotation::ALL {
            for mirror in [false, true] {
                for fit in FitMode::ALL {
                    let p = proj(rotation, mirror, fit);
                    for x in [-500.0, -100.0, 0.0, 100.0, 900.0] {
                        for z in [-400.0, -50.0, 0.0, 50.0, 700.0] {
                            let (u, v) = p.project(x, z);
                            assert!(
                                (0.0..=200.0).contains(&u) && (0.0..=200.0).contains(&v),
                                "{rotation:?} {mirror} {fit:?} -> ({u}, {v})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn uniform_fit_centres_and_keeps_circles_round() {
        // A wide world box in a square picture keeps equal pixel-per-metre.
        let p = Projection::new(
            (-100.0, 100.0, -25.0, 25.0),
            Rotation::None,
            false,
            FitMode::Uniform,
            200.0,
            200.0,
        );
        // Top-left world corner is (-100, +25), bottom-right is (100, -25).
        let (u0, v0) = p.project(-100.0, 25.0);
        let (u1, v1) = p.project(100.0, -25.0);
        // The 200 m width fills the 200 px picture: 1 px per metre.
        assert!((u1 - u0 - 200.0).abs() < 0.01, "fills the width");
        assert!((v1 - v0 - 50.0).abs() < 0.01, "50 m stays 50 px");
        assert!((v0 - 75.0).abs() < 0.01, "centred vertically");
    }

    #[test]
    fn rotation_90_turns_the_picture_clockwise() {
        let p = proj(Rotation::Deg90, false, FitMode::Stretch);
        // The world top-left corner lands on the picture top-right corner.
        assert_eq!(p.project(-100.0, 50.0), (200.0, 0.0));
        // The world bottom-right corner lands on the picture bottom-left.
        assert_eq!(p.project(100.0, -50.0), (0.0, 200.0));
        // +x runs down the picture.
        let (ux, vx) = p.project(0.0, 0.0);
        let (ux2, vx2) = p.project(100.0, 0.0);
        assert!(vx2 > vx, "x grows downwards ({ux},{vx}) -> ({ux2},{vx2})");
    }

    #[test]
    fn rotation_180_reverses_both_axes() {
        let p = proj(Rotation::Deg180, false, FitMode::Stretch);
        assert_eq!(p.project(-100.0, 50.0), (200.0, 200.0));
        assert_eq!(p.project(100.0, -50.0), (0.0, 0.0));
    }

    #[test]
    fn mirror_flips_only_x() {
        let plain = proj(Rotation::None, false, FitMode::Stretch);
        let mirrored = proj(Rotation::None, true, FitMode::Stretch);
        let (u0, v0) = plain.project(25.0, 10.0);
        let (u1, v1) = mirrored.project(25.0, 10.0);
        assert!((u0 + u1 - 200.0).abs() < 0.01);
        assert!((v0 - v1).abs() < 0.01);
    }

    #[test]
    fn unproject_round_trips_through_project() {
        for rotation in Rotation::ALL {
            for fit in FitMode::ALL {
                let p = Projection::new(BOUNDS, rotation, false, fit, 320.0, 180.0);
                for (x, z) in [(-100.0, -50.0), (0.0, 0.0), (100.0, 50.0), (37.0, -12.0)] {
                    let (u, v) = p.project(x, z);
                    let (back_x, back_z) = p.unproject(u / 320.0, v / 180.0);
                    assert!(
                        (back_x - x).abs() < 0.5,
                        "{rotation:?} {fit:?} x {back_x} vs {x}"
                    );
                    assert!(
                        (back_z - z).abs() < 0.5,
                        "{rotation:?} {fit:?} z {back_z} vs {z}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_degenerate_box_does_not_divide_by_zero() {
        let p = Projection::new(
            (5.0, 5.0, 5.0, 5.0),
            Rotation::None,
            false,
            FitMode::Stretch,
            100.0,
            100.0,
        );
        let (u, v) = p.project(5.0, 5.0);
        assert!(u.is_finite() && v.is_finite());
    }

    #[test]
    fn reversed_bounds_are_normalised() {
        let p = Projection::new(
            (100.0, -100.0, 50.0, -50.0),
            Rotation::None,
            false,
            FitMode::Stretch,
            200.0,
            200.0,
        );
        assert_eq!(p.project(-100.0, 50.0), (0.0, 0.0));
    }

    #[test]
    fn heading_follows_the_transform() {
        let plain = proj(Rotation::None, false, FitMode::Stretch);
        // Heading 0 is +x (right); heading 90 is +z, which points up the
        // picture, i.e. 270 degrees clockwise from the right-hand side.
        assert!((plain.heading_to_screen(0.0) - 0.0).abs() < 0.01);
        assert!((plain.heading_to_screen(90.0) - 270.0).abs() < 0.01);
        let turned = proj(Rotation::Deg180, false, FitMode::Stretch);
        assert!((turned.heading_to_screen(0.0) - 180.0).abs() < 0.01);
        assert!((turned.heading_to_screen(90.0) - 90.0).abs() < 0.01);
    }
}
