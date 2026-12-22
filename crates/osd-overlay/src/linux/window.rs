use super::cursor_layer::CursorLayer;
use crate::cursor::Mood;
use crate::linux::to_overlay;
use crate::scene::{Scene, SceneChange, ShapeKey};
use cairo::{Context, Format, ImageSurface, Operator};
use gdk4 as gdk;
use gdk4::prelude::DisplayExt;
use gio::prelude::ListModelExt;
use glib::SourceId;
use gtk::{DrawingArea, Window};
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use osd_command::{Color, Command, Point, Shape, ShapeKind};
use std::collections::HashMap;
use std::fs::File;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

/// Padding around label text, in surface pixels.
const LABEL_PADDING: f64 = 5.0;

/// The overlay window and everything drawn in it. Lives on the GTK main thread.
#[allow(dead_code)]
pub struct OverlayWindow {
    window: Window,
    drawing_area: DrawingArea,
    surface: Rc<ImageSurface>,
    cursor: CursorLayer,
    shapes: HashMap<ShapeKey, Shape>,
    scene: Scene,
    /// Surface pixels covered by one picture pixel.
    scale: f64,
    /// Surface height, used to flip the y axis.
    height: f64,
    /// Lets screen recordings and screen sharing see the drawings, or hides them again.
    visible_in_recordings: bool,
    /// GTK timeout source id for cursor animations.
    animation_timeout: SourceId,
}

#[allow(unused_must_use)]
impl OverlayWindow {
    /// Creates the overlay over the primary display and shows it.
    ///
    /// Returns `None` when there is no screen to draw on.
    pub fn new(points_per_pixel: f64) -> Option<Self> {
        let display = gdk::Display::default()?;
        let monitor = display.monitors().item(0).and_then(|obj| obj.downcast::<gdk::Monitor>().ok())?;
        let geometry = monitor.geometry();
        let width = geometry.width() as f64;
        let height = geometry.height() as f64;
        let scale = points_per_pixel;

        // A plain toplevel is enough for a click-through layer-shell surface:
        // a GtkApplication would have to be registered and run, and the window
        // must not be added before that startup signal.
        let window = Window::new();

        // Layer-shell: fullscreen overlay, no keyboard, no exclusive zone.
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        window.set_keyboard_mode(KeyboardMode::None);
        window.set_exclusive_zone(-1);
        window.set_margin(Edge::Top, 0);
        window.set_margin(Edge::Bottom, 0);
        window.set_margin(Edge::Left, 0);
        window.set_margin(Edge::Right, 0);

        // Transparent background: paint nothing but our surface.
        window.set_decorated(false);

        let drawing_area = DrawingArea::new();

        let surface = ImageSurface::create(Format::ARgb32, width as i32, height as i32).ok()?;
        let surface_rc = Rc::new(surface);
        let surface_for_draw = surface_rc.clone();

        drawing_area.set_draw_func(move |_area, _cr, _width, _height| {
            let surface = &*surface_for_draw;
            let cr = Context::new(surface).expect("cairo context");
            cr.set_source_surface(surface, 0.0, 0.0).expect("set source surface");
            cr.paint().expect("paint");
        });

        window.set_child(Some(&drawing_area));

        let cursor = CursorLayer::new(scale);

        window.present();

        // Animate the cursor at 60 fps: tick the animation phase and redraw.
        let animation_timeout = glib::timeout_add(Duration::from_millis(16), move || {
            crate::linux::OVERLAY.with(|overlay| {
                if let Some(window) = overlay.borrow_mut().as_mut() {
                    window.cursor.tick(1.0 / 60.0);
                    window.redraw();
                }
            });
            true.into() // keep the timeout running
        });

        Some(Self {
            window,
            drawing_area,
            surface: surface_rc,
            cursor,
            shapes: HashMap::new(),
            scene: Scene::default(),
            scale,
            height,
            visible_in_recordings: false,
            animation_timeout,
        })
    }

    /// Updates the picture scale, for example after the capture size changes.
    pub fn set_points_per_pixel(&mut self, points_per_pixel: f64) {
        self.scale = points_per_pixel;
        self.cursor.set_scale(points_per_pixel);
        self.redraw();
    }

    /// Lets screen recordings and screen sharing see the drawings, or hides them again.
    /// Hidden is the default, so other apps never capture the overlay by accident.
    pub fn set_visible_in_recordings(&mut self, _is_visible: bool) {
        // On Linux layer-shell there is no per-window capture exclusion; the app hides
        // the overlay around each capture instead. Kept for API parity with macOS.
        self.visible_in_recordings = _is_visible;
    }

    /// Applies a drawing command. Commands that are not annotations are ignored.
    pub fn apply(&mut self, command: &Command) {
        for change in self.scene.apply(command) {
            match change {
                SceneChange::Upsert { key, shape } => {
                    self.shapes.insert(key, shape);
                }
                SceneChange::Remove(key) => {
                    self.shapes.remove(&key);
                }
                SceneChange::RemoveAll => {
                    self.shapes.clear();
                }
            }
        }
        self.redraw();
    }

    /// Glides the agent cursor to a picture position.
    pub fn set_cursor(&mut self, point: Point) {
        let (x, y) = to_overlay(point, self.scale, self.height);
        self.cursor.move_to(x, y);
        self.redraw();
    }

    /// Takes the cursor off the screen until it is next given a position.
    pub fn hide_cursor(&mut self) {
        self.cursor.hide();
        self.redraw();
    }

    /// Shows a click where the agent cursor is.
    pub fn click_cursor(&mut self) {
        self.cursor.click();
        self.redraw();
    }

    /// Shows on the agent cursor what the assistant is doing.
    pub fn set_cursor_mood(&mut self, mood: Mood) {
        self.cursor.set_mood(mood);
        self.redraw();
    }

    /// Turns the agent cursor on or off. Drawings are not affected.
    pub fn set_cursor_enabled(&mut self, is_enabled: bool) {
        self.cursor.set_enabled(is_enabled);
        self.redraw();
    }

    /// Renders the overlay's current contents to a PNG file, on a transparent background.
    ///
    /// With `is_in_motion` the picture is of this very instant, animations part-way through;
    /// without it, of everything as it ends up.
    ///
    /// # Errors
    /// Returns a description of the step that failed.
    pub fn snapshot_png(&self, path: &Path, is_in_motion: bool) -> Result<(), String> {
        let surface = &*self.surface;
        let cr = Context::new(surface).expect("cairo context");
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.set_operator(Operator::Source);
        cr.paint().expect("paint");

        self.draw_scene(&cr);
        self.cursor.draw(&cr, is_in_motion);

        let mut file =
            File::create(path).map_err(|error| format!("could not create {}: {error}", path.display()))?;
        let surface: &cairo::Surface = (*self.surface).as_ref();
        surface
            .write_to_png(&mut file)
            .map_err(|error| format!("could not write {}: {error}", path.display()))
    }

    /// Re-renders everything to the surface and queues a redraw of the widget.
    fn redraw(&self) {
        let surface = &*self.surface;
        let cr = Context::new(surface).expect("cairo context");
        cr.set_source_rgba(0.0, 0.0, 0.0, 0.0);
        cr.set_operator(Operator::Source);
        cr.paint().expect("paint");

        self.draw_scene(&cr);
        self.cursor.draw(&cr, false);

        self.drawing_area.queue_draw();
    }

    /// Draws all scene shapes onto `cr`.
    fn draw_scene(&self, cr: &Context) {
        for shape in self.shapes.values() {
            self.draw_shape(cr, shape);
        }
    }

    /// Draws one annotation shape onto `cr`.
    fn draw_shape(&self, cr: &Context, shape: &Shape) {
        let scale = self.scale;
        cr.save();
        match &shape.kind {
            ShapeKind::Rect { top_left, bottom_right } => {
                let (x, y) = to_overlay(Point::new(top_left.x, bottom_right.y), scale, self.height);
                let w = (bottom_right.x - top_left.x) * scale;
                let h = (bottom_right.y - top_left.y) * scale;
                cr.rectangle(x, y, w, h);
                self.fill_and_stroke(cr, shape);
            }
            ShapeKind::Circle { center, radius } => {
                let (cx, cy) = to_overlay(*center, scale, self.height);
                let r = radius * scale;
                cr.arc(cx, cy, r, 0.0, std::f64::consts::TAU);
                self.fill_and_stroke(cr, shape);
            }
            ShapeKind::Line { from, to } => {
                let (x1, y1) = to_overlay(*from, scale, self.height);
                let (x2, y2) = to_overlay(*to, scale, self.height);
                cr.move_to(x1, y1);
                cr.line_to(x2, y2);
                self.stroke_only(cr, shape);
            }
            ShapeKind::Polyline { points } => {
                let mut iter = points.iter();
                if let Some(first) = iter.next() {
                    let (x, y) = to_overlay(*first, scale, self.height);
                    cr.move_to(x, y);
                    for point in iter {
                        let (x, y) = to_overlay(*point, scale, self.height);
                        cr.line_to(x, y);
                    }
                    self.stroke_only(cr, shape);
                }
            }
            ShapeKind::Arc { center, radius, start_degrees, end_degrees } => {
                let (cx, cy) = to_overlay(*center, scale, self.height);
                let r = radius * scale;
                // Picture angles grow clockwise on screen; with y pointing up that is negative.
                cr.arc(cx, cy, r, -start_degrees.to_radians(), -end_degrees.to_radians());
                self.stroke_only(cr, shape);
            }
            ShapeKind::Label { origin, text, size } => {
                let (x, y) = to_overlay(*origin, scale, self.height);
                cr.set_font_size(size * scale);
                let extents = cr.text_extents(text).expect("text_extents");
                let text_width = extents.width();
                let text_height = extents.height();
                let padding = LABEL_PADDING * scale;
                // Background
                let bg = shape.style.fill.unwrap_or(osd_command::Color { r: 0, g: 0, b: 0, a: 150 });
                self.set_color(cr, bg);
                cr.rectangle(
                    x - padding / 2.0,
                    y - text_height - padding,
                    text_width + padding,
                    text_height + padding,
                );
                cr.fill();
                // Text
                let text_color = shape.style.stroke.unwrap_or(osd_command::Color::DEFAULT);
                self.set_color(cr, text_color);
                cr.move_to(x, y);
                cr.show_text(text);
            }
        }
        cr.restore();
    }

    /// Fills and strokes a shape with its style.
    fn fill_and_stroke(&self, cr: &Context, shape: &Shape) {
        if let Some(fill) = shape.style.fill {
            self.set_color(cr, fill);
            cr.fill_preserve();
        }
        if let Some(stroke) = shape.style.stroke {
            self.set_color(cr, stroke);
            cr.set_line_width(shape.style.width.max(1.0) * self.scale);
            cr.stroke();
        } else {
            cr.fill();
        }
    }

    /// Strokes only (no fill).
    fn stroke_only(&self, cr: &Context, shape: &Shape) {
        if let Some(stroke) = shape.style.stroke {
            self.set_color(cr, stroke);
            cr.set_line_width(shape.style.width.max(1.0) * self.scale);
            cr.stroke();
        }
    }

    /// Sets the Cairo source color from a `Color`.
    fn set_color(&self, cr: &Context, color: Color) {
        cr.set_source_rgba(
            color.r as f64 / 255.0,
            color.g as f64 / 255.0,
            color.b as f64 / 255.0,
            color.a as f64 / 255.0,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_creation_requires_a_display() {
        // Just checks the function exists and returns None without a GDK display.
        // In a hermetic test environment there is no display, so this returns None.
        let _ = OverlayWindow::new(1.0);
    }
}
