//! Right-to-left text: alignment, hit testing and editing.

mod common;

use common::Driver;
use cpui::{App, Key, Rect, Style, Ui};

struct Page {
    value: String,
    input: Rect,
}

impl App for Page {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.container(Style::column().p(20).gap(10).w(360)).children(|ui| {
            ui.text("שלום עולם").w_fill().selectable();
            self.input = ui.text_input(&mut self.value).response().rect();
        });
    }
}

fn page(value: &str) -> Driver<Page> {
    let app = Page {
        value: value.into(),
        input: Rect::new(0.0, 0.0, 0.0, 0.0),
    };
    Driver::with_size(app, 400.0, 200.0)
}

impl Driver<Page> {
    /// Copies the selection and returns the clipboard text.
    fn copied(&mut self) -> Option<String> {
        self.ctx.input.keys.push(Key::Copy);
        self.frame().clipboard
    }
}

#[test]
fn a_right_to_left_label_starts_at_the_right() {
    let mut d = page("");
    // Dragging left from the right edge over the first word selects the logical start.
    d.ctx.input.pointer = Some((338.0, 28.0));
    (d.ctx.input.pressed, d.ctx.input.down) = (true, true);
    d.frame();
    d.ctx.input.pointer = Some((280.0, 28.0));
    d.frame();
    (d.ctx.input.released, d.ctx.input.down) = (true, false);
    d.frame();
    let copied = d.copied().unwrap_or_default();
    assert!(
        !copied.is_empty() && "שלום עולם".starts_with(&copied),
        "{copied:?}"
    );
}

#[test]
fn clicking_left_of_hebrew_in_an_input_puts_the_caret_at_its_end() {
    let mut d = page("שלום");
    let input = d.app.input;
    // In a right-to-left paragraph the end is on the left.
    d.click_at((input.x + 13.0, input.y + input.h / 2.0));
    d.type_text("א");
    assert_eq!(d.app.value, "שלוםא");
}

#[test]
fn typing_after_arabic_keeps_the_text_in_order() {
    let mut d = page("");
    let input = d.app.input;
    d.click_at((input.x + input.w / 2.0, input.y + input.h / 2.0));
    d.type_text("مرحبا");
    d.type_text(" 123");
    assert_eq!(d.app.value, "مرحبا 123");
    d.key(Key::Home);
    d.type_text("x");
    assert_eq!(d.app.value, "xمرحبا 123");
}
