//! The agent cursor drawn with Cairo: the wing mark and the signs of each mood.
//!
//! Animations are driven by [`crate::linux::window::OverlayWindow`] ticking the cursor on a
//! GTK timeout; this layer only holds the animation phase and draws the current frame.

use crate::cursor::{self, Mood, WING_ASPECT};
use cairo::Context;
use std::f64::consts::{PI, TAU};

/// Width of the wing, in surface pixels per unit of `points_per_pixel`.
const WING_WIDTH_UNITS: f64 = 34.0;
/// Radii of the signs around the wing, in surface pixels per unit of scale.
const HALO_RADIUS_UNITS: f64 = 27.0;
const ORBIT_RADIUS_UNITS: f64 = 25.0;
const WAVE_RADII_UNITS: [f64; 3] = [21.0, 28.0, 35.0];
const RIPPLE_RADIUS_UNITS: f64 = 18.0;
/// Click ripple duration, in seconds.
const RIPPLE_SECONDS: f64 = 0.42;

/// The cursor's animation state and drawing. Lives on the GTK main thread.
pub struct CursorLayer {
    /// Surface pixels covered by one picture pixel.
    scale: f64,
    /// Size of the wing's bounding box, in surface pixels.
    wing_size: (f64, f64),
    /// Position of the tip (hot spot), in surface pixels.
    position: (f64, f64),
    /// Whether the cursor has been placed.
    placed: bool,
    /// Whether the cursor is shown.
    is_enabled: bool,
    /// Current mood.
    mood: Mood,
    /// Animation phase, cycles 0.0 to 1.0.
    phase: f64,
    /// Click ripple: seconds remaining, or `None` when idle.
    ripple: Option<f64>,
}

#[allow(unused_must_use)]
impl CursorLayer {
    /// Builds the cursor, hidden until it is given a place.
    pub fn new(scale: f64) -> Self {
        let width = WING_WIDTH_UNITS * scale;
        Self {
            scale,
            wing_size: (width, width * WING_ASPECT),
            position: (0.0, 0.0),
            placed: false,
            is_enabled: true,
            mood: Mood::Idle,
            phase: 0.0,
            ripple: None,
        }
    }

    /// Updates the scale (surface pixels per picture pixel).
    pub fn set_scale(&mut self, scale: f64) {
        self.scale = scale;
        let width = WING_WIDTH_UNITS * scale;
        self.wing_size = (width, width * WING_ASPECT);
    }

    /// Glides the tip to `target`, in surface pixels.
    pub fn move_to(&mut self, x: f64, y: f64) {
        if !self.placed {
            self.position = (x, y);
            self.placed = true;
            return;
        }
        let (dx, dy) = (x - self.position.0, y - self.position.1);
        let distance = dx.hypot(dy);
        if distance < cursor::FLIGHT_DISTANCE * self.scale {
            self.position = (x, y);
            return;
        }
        self.position = (x, y);
    }

    /// Shows a click at the tip: a ring spreads out.
    pub fn click(&mut self) {
        if self.placed {
            self.ripple = Some(RIPPLE_SECONDS);
        }
    }

    /// Shows what the assistant is doing.
    pub fn set_mood(&mut self, mood: Mood) {
        self.mood = mood;
    }

    /// Shows or hides the cursor. While hidden it still follows the moves.
    pub fn set_enabled(&mut self, is_enabled: bool) {
        self.is_enabled = is_enabled;
    }

    /// Takes the cursor off the screen until it is next given a place.
    pub fn hide(&mut self) {
        self.placed = false;
    }

    /// Advances the animation phase by `dt` seconds.
    pub fn tick(&mut self, dt: f64) {
        self.phase = (self.phase + dt * 2.0) % 1.0;
        if let Some(remaining) = self.ripple.as_mut() {
            *remaining -= dt;
            if *remaining <= 0.0 {
                self.ripple = None;
            }
        }
    }

    /// Draws the cursor onto `cr`, at the current animation frame.
    pub fn draw(&self, cr: &Context, _is_in_motion: bool) {
        if !self.is_enabled || !self.placed {
            return;
        }

        let (tip_x, tip_y) = self.position;
        let wing_w = self.wing_size.0;

        // Convert unit coordinates to surface coordinates:
        // unit (1, WING_ASPECT) → tip; unit x extends left; unit y extends up (flipped).
        let to_surface =
            |ux: f64, uy: f64| (tip_x + (ux - 1.0) * wing_w, tip_y + (WING_ASPECT - uy) * wing_w);

        self.draw_signs(cr, to_surface);
        self.draw_wing(cr, to_surface);

        // Click ripple, drawn in surface coordinates.
        if let Some(remaining) = self.ripple {
            let t = 1.0 - remaining / RIPPLE_SECONDS;
            let radius = RIPPLE_RADIUS_UNITS * self.scale * (0.2 + 1.5 * t);
            let alpha = (1.0 - t) * 0.95;
            cr.set_source_rgba(1.0, 1.0, 1.0, alpha);
            cr.set_line_width(2.5 * self.scale);
            cr.arc(tip_x, tip_y, radius, 0.0, TAU);
            cr.stroke();
        }
    }

    /// Draws the mood signs around the wing centre.
    fn draw_signs<F>(&self, cr: &Context, to_surface: F)
    where
        F: Fn(f64, f64) -> (f64, f64),
    {
        let (cx, cy) = cursor::wing_centre();
        let scale = self.scale;

        match self.mood {
            Mood::Listening => {
                // Halo ring breathes in and out.
                let breath = 0.92 + 0.58 * (self.phase * TAU).sin().max(0.0);
                let radius = HALO_RADIUS_UNITS * scale * breath;
                let (x, y) = to_surface(cx, cy);
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
                cr.set_line_width(2.0 * scale);
                cr.arc(x, y, radius, 0.0, TAU);
                cr.stroke();
            }
            Mood::Thinking => {
                // Orbit dot rotates around the wing.
                let angle = self.phase * TAU;
                let radius = ORBIT_RADIUS_UNITS * scale;
                let (cx, cy) = to_surface(cx, cy);
                let x = cx + radius * angle.cos();
                let y = cy + radius * angle.sin();
                cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                cr.arc(x, y, 3.0 * scale, 0.0, TAU);
                cr.fill();
                // Orbit path.
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.3);
                cr.set_line_width(1.0 * scale);
                cr.arc(cx, cy, radius, 0.0, TAU);
                cr.stroke();
            }
            Mood::Looking => {
                // Radar arc sweeps around.
                let start = self.phase * TAU;
                let end = start + PI / 2.0;
                let radius = ORBIT_RADIUS_UNITS * scale;
                let (x, y) = to_surface(cx, cy);
                cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
                cr.set_line_width(2.5 * scale);
                cr.arc(x, y, radius, start, end);
                cr.stroke();
            }
            Mood::Speaking => {
                // Three voice waves pulse outward.
                for (i, &base_radius) in WAVE_RADII_UNITS.iter().enumerate() {
                    let offset = i as f64 / 3.0;
                    let t = (self.phase + offset) % 1.0;
                    let radius = base_radius * scale * (0.5 + 0.5 * t);
                    let alpha = (1.0 - t) * 0.12;
                    let (x, y) = to_surface(cx, cy);
                    cr.set_source_rgba(1.0, 1.0, 1.0, alpha);
                    cr.set_line_width(2.5 * scale);
                    cr.arc(x, y, radius, 0.0, TAU);
                    cr.stroke();
                }
            }
            Mood::Idle | Mood::Acting => {
                // No sign.
            }
        }
    }

    /// Draws the two wing facets.
    fn draw_wing<F>(&self, cr: &Context, to_surface: F)
    where
        F: Fn(f64, f64) -> (f64, f64),
    {
        let (long, short) = cursor::wing_facets();
        let scale = self.scale;

        let long_color = (0.18, 0.48, 1.0); // (47, 123, 255) / 255
        let short_color = (0.72, 0.85, 1.0); // (185, 217, 255) / 255

        self.draw_facet(cr, &long, long_color, scale, &to_surface);
        self.draw_facet(cr, &short, short_color, scale, &to_surface);
    }

    /// Draws one wing facet from unit-box corners.
    fn draw_facet<F>(
        &self,
        cr: &Context,
        corners: &[(f64, f64); 3],
        color: (f64, f64, f64),
        scale: f64,
        to_surface: &F,
    ) where
        F: Fn(f64, f64) -> (f64, f64),
    {
        cr.set_source_rgb(color.0, color.1, color.2);
        cr.set_line_width(0.75 * scale);

        let mut first = true;
        for &(x, y) in corners {
            let (sx, sy) = to_surface(x, y);
            if first {
                cr.move_to(sx, sy);
                first = false;
            } else {
                cr.line_to(sx, sy);
            }
        }
        cr.close_path();
        cr.fill();
        cr.set_source_rgba(1.0, 1.0, 1.0, 0.9);
        cr.stroke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_cursor_is_hidden() {
        let cursor = CursorLayer::new(1.0);
        assert!(!cursor.placed);
        assert_eq!(cursor.mood, Mood::Idle);
    }

    #[test]
    fn move_to_places_the_cursor() {
        let mut cursor = CursorLayer::new(1.0);
        cursor.move_to(100.0, 200.0);
        assert!(cursor.placed);
        assert_eq!(cursor.position, (100.0, 200.0));
    }

    #[test]
    fn hide_unplaces_the_cursor() {
        let mut cursor = CursorLayer::new(1.0);
        cursor.move_to(100.0, 200.0);
        cursor.hide();
        assert!(!cursor.placed);
    }

    #[test]
    fn tick_advances_the_phase() {
        let mut cursor = CursorLayer::new(1.0);
        let first = cursor.phase;
        cursor.tick(0.1);
        assert!(cursor.phase != first);
    }

    #[test]
    fn click_starts_a_ripple() {
        let mut cursor = CursorLayer::new(1.0);
        cursor.move_to(100.0, 200.0);
        cursor.click();
        assert!(cursor.ripple.is_some());
    }
}
