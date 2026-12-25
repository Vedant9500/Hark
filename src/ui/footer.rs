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
        action.set_valign(gtk::Align::Center);
        action.set_yalign(0.5);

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
    // Crisp 2-bar asymmetric menu glyph (matches Tinycast's `=` icon).
    // Expand to fill the button's exact inner bounds so centering is relative
    // to the circle border itself, not a nested box.
    let icon = gtk::DrawingArea::new();
    icon.set_hexpand(true);
    icon.set_vexpand(true);
    icon.set_valign(gtk::Align::Fill);
    icon.set_halign(gtk::Align::Fill);
    icon.add_css_class("hark-menu-circle-icon");
    icon.set_draw_func(|area, cr, w, h| {
        let color = area.color();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64,
        );
        let scale = area.scale_factor().max(1) as f64;
        let bar_h = 1.5;
        let gap = 3.0;
        let top_w = 12.0;
        let bot_w = 7.5;
        let x0 = ((w as f64 - top_w) * 0.5 * scale).round() / scale;
        let total_h = bar_h * 2.0 + gap;
        // Align top outer edge to pixel grid so top/bottom sit symmetric around h/2.
        let y_top = ((h as f64 - total_h) * 0.5 * scale).round() / scale;
        let y_bot = y_top + bar_h + gap;
        fill_pill(cr, x0, y_top, top_w, bar_h);
        fill_pill(cr, x0, y_bot, bot_w, bar_h);
    });

    let btn = Button::new();
    btn.add_css_class("hark-menu-circle");
    btn.set_has_frame(false);
    btn.set_focus_on_click(false);
    btn.set_can_focus(false);
    btn.set_child(Some(&icon));
    btn.set_tooltip_text(Some("Settings (Ctrl ,)"));
    btn.set_halign(gtk::Align::Start);
    btn.set_valign(gtk::Align::End);
    btn
}

/// Fill a crisp horizontal capsule (exact bounds `[x, x+w] × [y, y+h]`).
fn fill_pill(cr: &gtk::cairo::Context, x: f64, y: f64, w: f64, h: f64) {
    let r = h * 0.5;
    let cy = y + r;
    cr.new_sub_path();
    cr.arc(
        x + w - r,
        cy,
        r,
        -std::f64::consts::FRAC_PI_2,
        std::f64::consts::FRAC_PI_2,
    );
    cr.arc(
        x + r,
        cy,
        r,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI * 1.5,
    );
    cr.close_path();
    let _ = cr.fill();
}

/// Crisp vector return-arrow keycap (`↵`). The CSS border lives directly on
/// the DrawingArea so `w`/`h` in `set_draw_func` match the exact inner keycap
/// bounds — zero possibility of a GtkBox packing the glyph off-center.
pub(crate) fn enter_keycap() -> gtk::DrawingArea {
    let key = gtk::DrawingArea::new();
    key.set_content_width(22);
    key.set_content_height(20);
    key.set_halign(gtk::Align::Center);
    key.set_valign(gtk::Align::Center);
    key.add_css_class("hark-keycap");
    key.add_css_class("hark-keycap-icon");
    key.add_css_class("hark-keycap-glyph");
    key.set_draw_func(|area, cr, w, h| {
        let color = area.color();
        cr.set_source_rgba(
            color.red() as f64,
            color.green() as f64,
            color.blue() as f64,
            color.alpha() as f64,
        );
        let scale = area.scale_factor().max(1) as f64;
        // Snap stroke centers to half-pixel for crisp 1px lines at 1×.
        let snap = |v: f64| ((v * scale).floor() + 0.5) / scale;
        let lw = if scale >= 2.0 { 1.25 } else { 1.1 };
        cr.set_line_width(lw);
        cr.set_line_cap(gtk::cairo::LineCap::Round);
        cr.set_line_join(gtk::cairo::LineJoin::Round);

        let cx = w as f64 * 0.5;
        let cy = h as f64 * 0.5;
        // For 22×20 inner bounds: left=7.5, right=14.5 → exact 7px/7px margin;
        // top=6.5, bot=11.5, chevron=9.5..13.5 → exact 6px/6px visual margin.
        let left = snap(cx - 4.0);
        let right = snap(cx + 3.0);
        let top = snap(cy - 3.5);
        let bot = snap(cy + 1.5);

        cr.move_to(right, top);
        cr.line_to(right, bot);
        cr.line_to(left, bot);
        let _ = cr.stroke();

        cr.move_to(left + 2.0, bot - 2.0);
        cr.line_to(left, bot);
        cr.line_to(left + 2.0, bot + 2.0);
        let _ = cr.stroke();
    });
    key
}

pub(crate) fn keycap_label(text: &str) -> Label {
    let l = Label::new(Some(text));
    l.add_css_class("hark-keycap");
    l.set_halign(gtk::Align::Center);
    l.set_valign(gtk::Align::Center);
    l.set_xalign(0.5);
    l.set_yalign(0.5);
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
        if part == "↵" {
            box_.append(&enter_keycap());
        } else {
            box_.append(&keycap_label(part));
        }
    }
    box_
}

pub(crate) fn action_chip(label: &str, keys: &str) -> GtkBox {
    let box_ = GtkBox::new(Orientation::Horizontal, 6);
    box_.add_css_class("hark-action-chip");
    box_.set_valign(gtk::Align::Center);

    let name = Label::new(Some(label));
    name.add_css_class("hark-action-label");
    name.set_valign(gtk::Align::Center);
    name.set_yalign(0.5);

    box_.append(&name);
    box_.append(&keycaps(keys));
    box_
}

pub(crate) fn action_chip_button(label: &str, keys: &str) -> Button {
    let box_ = GtkBox::new(Orientation::Horizontal, 6);
    box_.set_valign(gtk::Align::Center);

    let name = Label::new(Some(label));
    name.add_css_class("hark-action-label");
    name.set_valign(gtk::Align::Center);
    name.set_yalign(0.5);
    box_.append(&name);
    box_.append(&keycaps(keys));

    let btn = Button::new();
    btn.add_css_class("hark-action-chip");
    btn.add_css_class("hark-action-btn");
    btn.set_has_frame(false);
    btn.set_focus_on_click(false);
    btn.set_can_focus(false);
    btn.set_valign(gtk::Align::Center);
    btn.set_child(Some(&box_));
    btn
}
