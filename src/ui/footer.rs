use crate::providers::{ResultKind, SearchResult};
use gtk::prelude::*;
use gtk::{Box as GtkBox, Button, Label, Orientation};
use std::cell::RefCell;
use std::rc::Rc;

/// Footer primary cluster: action label plus the copy-trio hint chips shown
/// only while a calc/conversion row is selected.
#[derive(Clone)]
pub(crate) struct FooterPrimary {
    pub action: Label,
    pub value_chip: GtkBox,
    pub formula_chip: GtkBox,
}

impl FooterPrimary {
    pub fn new() -> Self {
        let action = Label::new(Some("Open"));
        action.add_css_class("hark-footer-action");
        action.set_halign(gtk::Align::Start);

        let value_chip = action_chip("Value", "Ctrl ↵");
        let formula_chip = action_chip("Formula", "Ctrl ⇧ ↵");
        value_chip.set_visible(false);
        formula_chip.set_visible(false);

        Self {
            action,
            value_chip,
            formula_chip,
        }
    }
}

pub(crate) fn update_footer(
    results: &Rc<RefCell<Vec<SearchResult>>>,
    idx: usize,
    footer: &FooterPrimary,
) {
    let item = results.borrow().get(idx).cloned();
    let is_calc = matches!(
        item.as_ref().map(|i| i.kind),
        Some(ResultKind::Calc | ResultKind::Conversion)
    );
    use crate::providers::Action;
    let label = match item.as_ref() {
        Some(i) if i.kind == ResultKind::Define => match i.action {
            Action::SetQuery(_) => "Look Up",
            Action::OpenUrl(_) => "Open Article",
            _ => "Copy Definition",
        },
        Some(i) if matches!(i.action, Action::SetQuery(_)) => "Use Scope",
        Some(i) => match i.kind {
            ResultKind::Calc | ResultKind::Conversion => "Copy Answer",
            ResultKind::Define => "Copy Definition",
            ResultKind::Command => "Run Command",
            ResultKind::Web => "Search Web",
            ResultKind::App => "Open Application",
            ResultKind::Folder => "Open Folder",
            ResultKind::File => "Open File",
        },
        None => "Open Application",
    };
    footer.action.set_text(label);
    footer.value_chip.set_visible(is_calc);
    footer.formula_chip.set_visible(is_calc);
}

pub(crate) fn settings_circle_button() -> Button {
    // Crisp 2-bar asymmetric menu glyph (matches Tinycast's `=` icon)
    // drawn with vector Cairo so it is razor-sharp at any DPI and
    // independent of the user's icon theme or unicode font.
    let icon = gtk::DrawingArea::new();
    icon.set_content_width(16);
    icon.set_content_height(12);
    icon.set_valign(gtk::Align::Center);
    icon.set_halign(gtk::Align::Center);
    icon.add_css_class("hark-menu-circle-icon");
    icon.set_draw_func(|area, cr, w, h| {
        let color = area.color();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64,
        );
        cr.set_line_width(1.65);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        let x0 = (w as f64 - 12.0) * 0.5;
        let cy = h as f64 * 0.5;
        // Top bar (longer)
        cr.move_to(x0, cy - 2.6);
        cr.line_to(x0 + 12.0, cy - 2.6);
        let _ = cr.stroke();
        // Bottom bar (shorter, left-aligned)
        cr.move_to(x0, cy + 2.6);
        cr.line_to(x0 + 7.5, cy + 2.6);
        let _ = cr.stroke();
    });

    let btn = Button::new();
    btn.add_css_class("hark-menu-circle");
    btn.set_has_frame(false);
    btn.set_child(Some(&icon));
    btn.set_tooltip_text(Some("Settings (Ctrl ,)"));
    btn.set_halign(gtk::Align::Start);
    btn.set_valign(gtk::Align::End);
    btn
}

pub(crate) fn keycap_label(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.add_css_class("hark-keycap");
    l
}

/// Render a shortcut as one or more keycaps (e.g. "Ctrl B" → [Ctrl] [B]).
pub(crate) fn keycaps(keys: &str) -> GtkBox {
    let box_ = GtkBox::new(Orientation::Horizontal, 4);
    box_.set_valign(gtk::Align::Center);
    for part in keys.split_whitespace() {
        if part.is_empty() {
            continue;
        }
        box_.append(&keycap_label(part));
    }
    box_
}

pub(crate) fn action_chip(label: &str, keys: &str) -> GtkBox {
    let box_ = GtkBox::new(Orientation::Horizontal, 6);
    box_.add_css_class("hark-action-chip");
    box_.set_valign(gtk::Align::Center);

    let name = Label::new(Some(label));
    name.add_css_class("hark-action-label");

    box_.append(&name);
    box_.append(&keycaps(keys));
    box_
}

pub(crate) fn action_chip_button(label: &str, keys: &str) -> Button {
    let box_ = GtkBox::new(Orientation::Horizontal, 6);
    box_.set_valign(gtk::Align::Center);

    let name = Label::new(Some(label));
    name.add_css_class("hark-action-label");
    box_.append(&name);
    box_.append(&keycaps(keys));

    let btn = Button::new();
    btn.add_css_class("hark-action-chip");
    btn.add_css_class("hark-action-btn");
    btn.set_has_frame(false);
    btn.set_child(Some(&box_));
    btn
}
