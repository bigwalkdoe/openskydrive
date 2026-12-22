//! The confirm chip on Linux: a small GTK panel at the top of the screen that asks the
//! person to approve a risky step with a click. Unlike the overlay it takes clicks.
//!
//! All GTK calls happen on the GTK main thread; [`ConfirmChip`] is only used from there.

use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

/// The chip window and what its buttons answer.
pub struct ConfirmChip {
    window: gtk::Window,
    label: gtk::Label,
    /// Where the buttons send their answer; `None` while nothing is asked.
    answer: Rc<RefCell<Option<mpsc::Sender<bool>>>>,
}

impl ConfirmChip {
    /// Creates the chip, hidden.
    pub fn new() -> Self {
        let window = gtk::Window::new();
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_anchor(Edge::Top, true);
        window.set_anchor(Edge::Left, true);
        window.set_anchor(Edge::Right, true);
        // The buttons take the keyboard, so Return and Escape work too.
        window.set_keyboard_mode(KeyboardMode::OnDemand);
        window.set_exclusive_zone(-1);
        window.set_decorated(false);
        window.set_margin(Edge::Top, 12);

        let label = gtk::Label::new(None);
        label.set_wrap(true);
        label.set_max_width_chars(60);
        label.set_halign(gtk::Align::Center);
        let allow = gtk::Button::with_label("Allow");
        let deny = gtk::Button::with_label("Don't");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_margin_top(8);
        row.set_margin_bottom(8);
        row.set_margin_start(12);
        row.set_margin_end(12);
        row.set_halign(gtk::Align::Center);
        row.append(&label);
        row.append(&allow);
        row.append(&deny);
        window.set_child(Some(&row));

        let answer: Rc<RefCell<Option<mpsc::Sender<bool>>>> = Rc::new(RefCell::new(None));
        for (button, value) in [(&allow, true), (&deny, false)] {
            let answer = Rc::clone(&answer);
            let window = window.clone();
            button.connect_clicked(move |_| {
                if let Some(sender) = answer.borrow_mut().take() {
                    let _ = sender.send(value);
                }
                window.set_visible(false);
            });
        }
        Self { window, label, answer }
    }

    /// Shows `text`; the buttons answer on `answer`.
    pub fn show(&self, text: &str, answer: mpsc::Sender<bool>) {
        self.label.set_text(text);
        *self.answer.borrow_mut() = Some(answer);
        self.window.present();
    }

    /// Updates the text, for the seconds counting down.
    pub fn set_text(&self, text: &str) {
        self.label.set_text(text);
    }

    /// Hides the chip; an answer that has not come never will.
    pub fn hide(&self) {
        self.window.set_visible(false);
    }
}
