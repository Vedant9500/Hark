mod action_panel;
mod dnd;
mod footer;
mod open_with;
mod preview;
pub(crate) mod rows;
mod scroll_anim;
mod settings;
mod size_anim;
mod thumbnails;

use crate::engine::{Engine, ExecuteOutcome};
use crate::providers::{
    formula_text, unformatted_value, Action, ActionSpec, ResultKind, SearchResult,
};
use crate::theme::ThemeManager;
use action_panel::ActionPanel;
use dnd::DragSession;
use footer::{
    action_chip_button, enter_keycap, settings_circle_button, update_footer, FooterPrimary,
};
use gio::prelude::*;
use gio::Cancellable;
use gtk::gdk::Key;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Application, ApplicationWindow, Box as GtkBox, Entry, EventControllerKey, Label, ListBox,
    ListBoxRow, Orientation, PolicyType, ScrolledWindow, Stack, Viewport,
};
use preview::PreviewPanel;
use rows::{HeroAnim, ResultRowPool};
use settings::SettingsPanel;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(feature = "layer-shell")]
use std::time::{Duration, Instant};

/// Compact fixed outer width. When preview opens, the window uses a balanced
/// Raycast/Tinycast split (`900×480`, ~1.87:1) instead of an elongated strip:
/// ~500px left list + 400px right preview.
pub(crate) const WINDOW_WIDTH: i32 = 720;
pub(crate) const PREVIEW_WINDOW_WIDTH: i32 = 900;
pub(crate) const EXPANDED_WINDOW_HEIGHT: i32 = 480; // Vicinae 770×480 (1.60) / Raycast 750×474 (1.58) — 720×480=1.50 fits preview 380+90
pub(crate) const COMPACT_WINDOW_HEIGHT: i32 = 110;
/// Extra transparent margin around the rounded shell (for soft drop-shadow).
/// Keep at 0 — a non-zero square inset reads as "padding" on Sway/Hyprland
/// because the layer surface is rectangular while the card is rounded.
/// Transparent shadow apron around the rounded card so GSK draws a real
/// outer drop shadow without clipping to square buffer corners. The shadow's
/// max alpha (≤0.36) stays strictly below `ignore_alpha` (≥0.38 even at the
/// 0.40 opacity floor), so Hyprland blurs only the card interior.
pub(crate) const SHELL_INSET: i32 = 36;
/// Debounce keystrokes before search + async deep (cuts typing CPU spikes).
/// 40ms felt jumpy — every intermediate prefix like `1` → `10` flashed
/// `No results for "1"`. 75ms coalesces fast typing while staying snappy.
const SEARCH_DEBOUNCE_MS: u64 = 75;
/// Auto-detect translate queries: longer settle so paste/IME does not spawn workers per glyph.
const TRANSLATE_DEBOUNCE_MS: u64 = 180;
/// Define queries: longer settle so intermediate `define b/bl/…` prefixes
/// don't each spawn a network fetch that head-of-line blocks the final term.
const DEFINE_DEBOUNCE_MS: u64 = 110;
/// Delay before showing `No results` when stale results exist — keeps the
/// old list visible during rapid typing instead of flashing empty.
const EMPTY_STALE_DELAY_MS: u64 = 140;
/// Fade-out duration before the layer surface unmaps (app-side close pop).
const HIDE_FADE_MS: u64 = 110;
/// W3 ghost warm-up: how long the invisible warm window stays mapped. Covers
/// renderer init + the first frame (~170 ms measured) with headroom while
/// staying short enough that a press usually lands on a finished warm.
const WARM_SETTLE_MS: u64 = 350;
/// Focus-loss guard after a real show/promote (pre-W3 behavior, shared by the
/// promote path so a grabbed focus cannot bounce the window hidden).
const SHOW_FOCUS_GUARD_MS: u64 = 150;

/// Launcher visibility phase (W3 ghost warm-up).
///
/// `Hidden` — no mapped surface. `Warming` — mapped at opacity 0 with keyboard
/// mode `None`, pre-paying the cold show path (present + renderer init + first
/// frame). `Shown` — the real interactive launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Vis {
    Hidden,
    Warming,
    Shown,
}

/// Inputs that drive [`Vis`]. Transitions are pure ([`next`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisEvent {
    /// Hotkey press / IPC toggle.
    Press,
    /// Daemon idle timer requests a ghost warm-up.
    WarmDue,
    /// The [`WARM_SETTLE_MS`] window elapsed.
    WarmElapsed,
    /// A direct show request (daemon first activate / cold start).
    Show,
    /// A direct hide request.
    Hide,
}

/// Side effect the driver must run after a transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisAction {
    None,
    /// Full interactive show.
    Show,
    /// Warm window is still mapped: make it interactive in place.
    Promote,
    /// Normal fade + unmap.
    Hide,
    /// Map the invisible warm window.
    StartWarm,
    /// Unmap the ghost + restore opacity.
    FinishWarm,
}

/// Pure visibility transitions — unit-tested without GTK.
///
/// Edge cases from the W3 plan that this encodes:
/// - a press while `Warming` always promotes, never hides;
/// - a `WarmDue` after the user already showed is a no-op (timer race);
/// - `WarmElapsed` after a promote is a no-op (the settle timer must not
///   unmap a window the user is typing in);
/// - a hide during `Warming` cleans the ghost up via `FinishWarm`.
fn next(state: Vis, event: VisEvent) -> (Vis, VisAction) {
    use Vis::*;
    use VisAction as A;
    use VisEvent as E;
    match (state, event) {
        (Hidden, E::Press) => (Shown, A::Show),
        (Warming, E::Press) => (Shown, A::Promote),
        (Shown, E::Press) => (Hidden, A::Hide),

        (Hidden, E::WarmDue) => (Warming, A::StartWarm),
        (Warming, E::WarmDue) | (Shown, E::WarmDue) => (state, A::None),

        (Warming, E::WarmElapsed) => (Hidden, A::FinishWarm),
        (Hidden, E::WarmElapsed) | (Shown, E::WarmElapsed) => (state, A::None),

        (Hidden, E::Show) => (Shown, A::Show),
        (Warming, E::Show) => (Shown, A::Promote),
        (Shown, E::Show) => (Shown, A::None),

        (Shown, E::Hide) => (Hidden, A::Hide),
        (Warming, E::Hide) => (Hidden, A::FinishWarm),
        (Hidden, E::Hide) => (Hidden, A::None),
    }
}

/// W3 kill switch precedence: `ui.ghost_warmup` (default true) can be
/// overridden by `HARK_NO_GHOST`. Any non-empty value except `0`/`false`
/// disables warm-up; keep it pure so the precedence is testable.
fn ghost_warmup_allowed(config_enabled: bool, no_ghost_env: Option<&str>) -> bool {
    let env_disabled = no_ghost_env.is_some_and(|v| {
        let v = v.trim();
        !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
    });
    config_enabled && !env_disabled
}

/// True only where the ghost makes sense: layer-shell compositors. X11 and
/// non-layer-shell sessions keep the pre-W3 path.
fn layer_shell_supported() -> bool {
    #[cfg(feature = "layer-shell")]
    {
        gtk4_layer_shell::is_supported()
    }
    #[cfg(not(feature = "layer-shell"))]
    {
        false
    }
}

/// Config + env + platform gate for [`Launcher::warm_up`].
fn ghost_warmup_enabled(engine: &Engine) -> bool {
    if !layer_shell_supported() {
        return false;
    }
    let cfg = engine.config().with(|c| c.ui.ghost_warmup);
    ghost_warmup_allowed(cfg, std::env::var("HARK_NO_GHOST").ok().as_deref())
}

/// How a show maps the surface: the invisible ghost pre-pay or a real show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowKind {
    Real,
    Warm,
}

pub struct Launcher {
    window: ApplicationWindow,
    search: Entry,
    list: ListBox,
    row_pool: Rc<RefCell<ResultRowPool>>,
    empty: Label,
    results: Rc<RefCell<Vec<SearchResult>>>,
    selected: Rc<Cell<usize>>,
    engine: Arc<Engine>,
    ignore_focus_loss: Rc<Cell<bool>>,
    /// Visibility phase (W3). `Window::is_visible()` cannot distinguish the
    /// invisible warm ghost from a real show, so toggle reads this instead.
    vis: Rc<Cell<Vis>>,
    stack: Stack,
    settings: Rc<RefCell<Option<SettingsPanel>>>,
    in_settings: Rc<Cell<bool>>,
    footer_action: FooterPrimary,
    preview: Rc<PreviewPanel>,
    deep_gen: Rc<Cell<u64>>,
    /// Pending search debounce timer (cancelled on each keystroke / hide).
    search_debounce: Rc<RefCell<Option<glib::SourceId>>>,
    /// Async deep/translate jobs still in flight (drives the spinner icon).
    async_pending: Rc<Cell<u32>>,
    /// Queries typed this open session (v2 typo reformulation learning).
    session_queries: Rc<RefCell<VecDeque<String>>>,
    drag_session: DragSession,
    /// Skip footer/preview side-effects while we programmatically select a row.
    suppress_select: Rc<Cell<bool>>,
    /// Cached appearance knobs (avoid full config clone on every search).
    ui_icon_size: Rc<Cell<i32>>,
    ui_symbolic: Rc<Cell<bool>>,
    /// Raycast compact: hide results body until query is non-empty.
    ui_compact: Rc<Cell<bool>>,
    /// Results middle section + separators (animated for compact idle).
    body: GtkBox,
    body_revealer: gtk::Revealer,
    footer_sep: gtk::Separator,
    shell: GtkBox,
    /// Previous non-empty query for stale-retain gate (prevents `1` → `10` flash).
    prev_query: Rc<RefCell<String>>,
    /// Delayed empty display when stale results are kept.
    empty_delay: Rc<RefCell<Option<glib::SourceId>>>,
    /// Pending fade-out timer for the app-side close pop.
    hide_delay: Rc<RefCell<Option<glib::SourceId>>>,
    /// Pending entrance-class cleanup timer (cancelled on rapid reopen).
    anim_in_timer: Rc<RefCell<Option<glib::SourceId>>>,
    /// Pending ghost warm-up settle timer (cancelled when a press promotes).
    warm_delay: Rc<RefCell<Option<glib::SourceId>>>,
    /// Pending deferred `preview.clear()` armed by `hide()` (cancelled by `show()`).
    preview_clear: Rc<RefCell<Option<glib::SourceId>>>,
    /// Compact↔expanded resize tween (app-side; compositor anims are off).
    size_anim: size_anim::SizeTweener,
    #[allow(dead_code)]
    theme: Rc<ThemeManager>,
}

impl Launcher {
    pub fn new(app: &Application, engine: Arc<Engine>) -> Self {
        let window = ApplicationWindow::builder()
            .application(app)
            .css_classes(["hark-window"])
            .build();

        window.set_hide_on_close(true);
        setup_window_chrome(&window);

        let theme = ThemeManager::new(engine.config());

        // Frame hugs the shell. Expanding it leaves a transparent rectangle that
        // Hyprland layer-blur still samples around the rounded card (square halo).
        let frame = GtkBox::new(Orientation::Vertical, 0);
        frame.add_css_class("hark-frame");
        frame.set_hexpand(false);
        frame.set_vexpand(false);
        frame.set_halign(gtk::Align::Center);
        frame.set_valign(gtk::Align::Start);

        let shell = GtkBox::new(Orientation::Vertical, 0);
        shell.add_css_class("hark-shell");
        shell.set_hexpand(true);
        shell.set_vexpand(true);
        shell.set_halign(gtk::Align::Fill);
        shell.set_valign(gtk::Align::Fill);
        shell.set_size_request(WINDOW_WIDTH, -1);
        shell.set_margin_top(SHELL_INSET);
        shell.set_margin_bottom(SHELL_INSET);
        shell.set_margin_start(SHELL_INSET);
        shell.set_margin_end(SHELL_INSET);
        // Clip children to the rounded shell allocation (border-radius aware).
        shell.set_overflow(gtk::Overflow::Hidden);

        let stack = Stack::new();
        stack.set_hexpand(true);
        // Critical for compact mode: default homogeneous=true sizes to the tallest
        // page (settings ~400px), leaving a huge empty shell under search+footer.
        stack.set_hhomogeneous(true);
        stack.set_vhomogeneous(false);
        stack.set_transition_type(gtk::StackTransitionType::Crossfade);
        stack.set_transition_duration(120);

        // ========== SEARCH VIEW (Tinycast full-bleed split overlay) ==========
        // `list_overlay` wraps the scrolling list, edge dissolves, AND the
        // floating search bar — so in split mode the search bar (and its `×`
        // clear button) are physically locked to the left pane and can NEVER
        // bleed over the preview pane. Only the bottom pills float across the
        // whole `search_view` overlay.
        let search_view = gtk::Overlay::new();
        search_view.add_css_class("hark-search-view");
        search_view.set_hexpand(true);
        search_view.set_vexpand(true);
        search_view.set_valign(gtk::Align::Fill);

        let header = GtkBox::new(Orientation::Vertical, 0);
        header.add_css_class("hark-header");
        header.set_hexpand(true);
        header.set_halign(gtk::Align::Fill);
        header.set_valign(gtk::Align::Start);

        let search = Entry::builder()
            .placeholder_text("Search apps, files, calc, currency, or define…")
            .css_classes(["hark-search"])
            .hexpand(true)
            .build();
        search.set_primary_icon_name(Some("system-search-symbolic"));
        header.append(&search);

        let header_sep = gtk::Separator::new(Orientation::Horizontal);
        header_sep.add_css_class("hark-sep");

        let body = GtkBox::new(Orientation::Horizontal, 0);
        body.add_css_class("hark-body");
        body.set_hexpand(true);
        body.set_vexpand(true);

        // Fluid height expansion: `size_anim.glide(...)` already owns the
        // downward resize curve, so the revealer crossfades rows in place
        // instead of SlideDown (which competed with the glide and tumbled
        // rows down from behind the floating header).
        let body_revealer = gtk::Revealer::new();
        body_revealer.add_css_class("hark-body-revealer");
        body_revealer.set_transition_type(gtk::RevealerTransitionType::Crossfade);
        body_revealer.set_transition_duration(160);
        body_revealer.set_hexpand(true);
        body_revealer.set_vexpand(true);
        body_revealer.set_reveal_child(true);

        let list_col = GtkBox::new(Orientation::Vertical, 0);
        list_col.add_css_class("hark-list-col");
        list_col.set_hexpand(true);
        list_col.set_vexpand(true);

        let scroll = ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vscrollbar_policy(PolicyType::External)
            .min_content_height(260)
            .max_content_height(480)
            .propagate_natural_height(false)
            .hexpand(true)
            .vexpand(true)
            .build();
        scroll.add_css_class("hark-scroll");
        scroll.set_overlay_scrolling(false);

        let list = ListBox::new();
        list.add_css_class("hark-results");
        list.set_selection_mode(gtk::SelectionMode::Single);
        list.set_activate_on_single_click(true);
        list.set_vexpand(false);
        scroll.set_child(Some(&list));

        let results_fade_top = GtkBox::new(Orientation::Horizontal, 0);
        results_fade_top.add_css_class("hark-fade-top");
        results_fade_top.set_halign(gtk::Align::Fill);
        results_fade_top.set_valign(gtk::Align::Start);
        results_fade_top.set_vexpand(false);
        results_fade_top.set_can_target(false);
        results_fade_top.set_opacity(0.0);

        let results_fade_bottom = GtkBox::new(Orientation::Horizontal, 0);
        results_fade_bottom.add_css_class("hark-fade-bottom");
        results_fade_bottom.set_halign(gtk::Align::Fill);
        results_fade_bottom.set_valign(gtk::Align::End);
        results_fade_bottom.set_vexpand(false);
        results_fade_bottom.set_can_target(false);
        results_fade_bottom.set_opacity(0.0);

        {
            let fade_top = results_fade_top.clone();
            let fade_bottom = results_fade_bottom.clone();
            let update_fades = Rc::new(move |adj: &gtk::Adjustment| {
                const FADE_PX: f64 = 32.0;
                let value = adj.value();
                let max = (adj.upper() - adj.page_size()).max(0.0);
                let (top, bottom) = if max <= 1.0 {
                    (0.0, 0.0)
                } else {
                    (
                        (value / FADE_PX).clamp(0.0, 1.0),
                        ((max - value) / FADE_PX).clamp(0.0, 1.0),
                    )
                };
                fade_top.set_opacity(top);
                fade_bottom.set_opacity(bottom);
            });
            let adj = scroll.vadjustment();
            let u1 = update_fades.clone();
            adj.connect_value_changed(move |a| u1(a));
            let u2 = update_fades;
            adj.connect_changed(move |a| u2(a));
        }

        let empty = Label::new(Some("Type to search apps, files, math, or conversions"));
        empty.add_css_class("hark-empty");
        empty.set_halign(gtk::Align::Center);
        empty.set_valign(gtk::Align::Center);
        empty.set_justify(gtk::Justification::Center);
        empty.set_wrap(true);
        empty.set_hexpand(true);
        // Only expand when it's the sole content (no results); otherwise it
        // steals vertical space under the list.
        empty.set_vexpand(false);

        list_col.append(&scroll);
        list_col.append(&empty);

        // Left-pane overlay: collapsible list + top dissolve + floating search bar.
        // Anchors `header` strictly inside the left column in split mode while
        // keeping it visible and focusable when `body_revealer` collapses in compact mode.
        {
            let body_wrap = GtkBox::new(Orientation::Vertical, 0);
            body_wrap.set_hexpand(true);
            body_wrap.set_vexpand(true);
            body_wrap.append(&header_sep);
            body_wrap.append(&list_col);
            body_revealer.set_child(Some(&body_wrap));
        }
        let list_overlay = gtk::Overlay::new();
        list_overlay.set_hexpand(true);
        list_overlay.set_vexpand(true);
        list_overlay.set_child(Some(&body_revealer));
        list_overlay.add_overlay(&results_fade_top);
        list_overlay.add_overlay(&header);
        list_overlay.set_measure_overlay(&header, true);

        // Shared with rows + preview so focus-loss hide is suppressed mid-drag.
        let ignore_focus_loss = Rc::new(Cell::new(false));
        // W3 visibility phase; the is-active and `visible` notify handlers
        // below keep it truthful against unmaps that bypass `hide()`.
        let vis: Rc<Cell<Vis>> = Rc::new(Cell::new(Vis::Hidden));
        let drag_session = DragSession::new(ignore_focus_loss.clone());
        // Needed so DnD can release exclusive keyboard grab under layer-shell.
        drag_session.bind_window(&window);

        // Fixed 25-row pool: update in place on search (Phase 2).
        let row_pool = Rc::new(RefCell::new(ResultRowPool::new(&drag_session)));

        let preview = Rc::new(PreviewPanel::new(drag_session.clone(), theme.is_light()));
        // Preview pane only appears for media (images / video / audio).
        // Width geometry is driven by preview visibility (see the visibility
        // callback registered below, after size_anim exists).

        body.append(&list_overlay);
        body.append(preview.separator());
        body.append(preview.widget());

        let footer_sep = gtk::Separator::new(Orientation::Horizontal);
        footer_sep.add_css_class("hark-sep");

        // Tinycast floating overlay controls: no full-width footer box/strip!
        // Results scroll all the way to the bottom edge behind the floating
        // pills, dissolving smoothly beneath them.
        let settings_chip = settings_circle_button();
        settings_chip.set_margin_start(14);
        settings_chip.set_margin_bottom(12);

        let footer_pill = GtkBox::new(Orientation::Horizontal, 8);
        footer_pill.add_css_class("hark-footer-pill");
        footer_pill.set_halign(gtk::Align::End);
        footer_pill.set_valign(gtk::Align::End);
        footer_pill.set_margin_end(14);
        footer_pill.set_margin_bottom(12);

        let primary = GtkBox::new(Orientation::Horizontal, 6);
        primary.add_css_class("hark-footer-primary");
        primary.set_halign(gtk::Align::End);
        primary.set_valign(gtk::Align::Center);

        let footer_action = FooterPrimary::new();

        let enter_key = enter_keycap();
        primary.append(&footer_action.action);
        primary.append(&enter_key);
        primary.append(&footer_action.value_chip);
        primary.append(&footer_action.formula_chip);

        let actions_chip = action_chip_button("Actions", "Ctrl K");
        actions_chip.set_halign(gtk::Align::End);
        actions_chip.set_valign(gtk::Align::Center);
        actions_chip.add_css_class("hark-footer-actions");

        let action_panel = ActionPanel::new(&actions_chip);

        footer_pill.append(&primary);
        footer_pill.append(&actions_chip);

        // Full-bleed stacking order:
        //   child:  body ([list_overlay (revealer + header) | sep | preview])
        //   over 1: results_fade_bottom (under footer pills, full width)
        //   over 2: settings_chip (bottom-left glass circle)
        //   over 3: footer_pill (bottom-right glass capsule)
        search_view.set_child(Some(&body));
        search_view.add_overlay(&results_fade_bottom);
        search_view.add_overlay(&settings_chip);
        search_view.add_overlay(&footer_pill);
        // Keep header_sep / footer_sep hidden (no dividing bars).
        header_sep.set_visible(false);
        footer_sep.set_visible(false);

        // App-side resize tween for compact↔expanded (see size_anim module).
        // Declared before the initial layout call below.
        let size_anim = size_anim::SizeTweener::new();

        // Compact idle: search + footer only (Raycast compact). Expanded when typing.
        {
            let compact0 = matches!(
                engine.config().snapshot().ui.layout_mode,
                crate::config::LayoutMode::Compact
            );
            apply_body_chrome(
                compact0,
                true,
                false,
                &body,
                &body_revealer,
                &footer_sep,
                Some(&scroll),
                Some(&window),
                Some(&shell),
                Some(&size_anim),
            );
        }

        // ========== SETTINGS VIEW (lazy-built on first open) ==========
        // Defers building all 8 pages + `discover_mounts()` off cold launch.
        let settings: Rc<RefCell<Option<SettingsPanel>>> = Rc::new(RefCell::new(None));

        stack.add_named(&search_view, Some("search"));
        stack.set_visible_child_name("search");

        shell.append(&stack);
        frame.append(&shell);
        window.set_child(Some(&frame));

        let results: Rc<RefCell<Vec<SearchResult>>> = Rc::new(RefCell::new(Vec::new()));
        // Tinycast-style section headers attached via ListBox::set_header_func
        // so row.index() stays 1:1 with `results` indices.
        {
            let results = results.clone();
            let search_hdr = search.clone();
            list.set_header_func(move |row, before| {
                let Ok(rs) = results.try_borrow() else {
                    row.set_header(Option::<&gtk::Widget>::None);
                    return;
                };
                let idx = row.index();
                if idx < 0 || idx as usize >= rs.len() {
                    row.set_header(Option::<&gtk::Widget>::None);
                    return;
                }
                let q_empty = search_hdr.text().trim().is_empty();
                let Some(title) = section_header_at(&rs, idx as usize, q_empty) else {
                    row.set_header(Option::<&gtk::Widget>::None);
                    return;
                };
                let is_first = before.is_none();
                // Reuse existing header Label instead of allocating a new widget
                // on every `invalidate_headers()` pass.
                if let Some(existing) = row.header().and_then(|w| w.downcast::<Label>().ok()) {
                    if existing.text().as_str() != title {
                        existing.set_text(title);
                    }
                    if is_first {
                        existing.add_css_class("hark-section-first");
                    } else {
                        existing.remove_css_class("hark-section-first");
                    }
                    return;
                }
                let header = Label::new(Some(title));
                header.add_css_class("hark-section-header");
                if is_first {
                    header.add_css_class("hark-section-first");
                }
                header.set_halign(gtk::Align::Start);
                header.set_xalign(0.0);
                row.set_header(Some(&header));
            });
        }
        let selected: Rc<Cell<usize>> = Rc::new(Cell::new(0));
        let suppress_select: Rc<Cell<bool>> = Rc::new(Cell::new(false));
        // Last arrow-key direction (+1 down / -1 up) for scroll lookahead.
        let nav_dir: Rc<Cell<i32>> = Rc::new(Cell::new(0));
        // Animated follow-scroll for keyboard selection; rebuilds snap.
        let scroll_anim = scroll_anim::ScrollTweener::new();
        let ui_cfg0 = engine.config().snapshot().ui.clone();
        let ui_icon_size: Rc<Cell<i32>> = Rc::new(Cell::new(ui_cfg0.icon_size as i32));
        let ui_symbolic: Rc<Cell<bool>> = Rc::new(Cell::new(ui_cfg0.symbolic_icons));
        let ui_compact: Rc<Cell<bool>> = Rc::new(Cell::new(matches!(
            ui_cfg0.layout_mode,
            crate::config::LayoutMode::Compact
        )));
        // Preview open/close glides the window between the two locked widths
        // (720 ↔ 1001) so the list column never squeezes. Height is derived
        // from live compact/query state — not the mid-tween request — so a
        // width hop mid-expand can't freeze the height halfway. App-side
        // (compositor anims are no_anim): window+shell step together.
        // Preview open/close smoothly glides between the two locked widths
        // (720 ↔ 1101 at fixed 480h). Now that preview children cannot
        // propagate oversized natural dimensions, the glide stays crisp.
        {
            let window_c = window.clone();
            let shell_c = shell.clone();
            let size_anim_c = size_anim.clone();
            let search_c = search.clone();
            let ui_compact_c = ui_compact.clone();
            preview.set_visibility_cb(move |open| {
                let w = if open {
                    PREVIEW_WINDOW_WIDTH
                } else {
                    WINDOW_WIDTH
                };
                let h = if ui_compact_c.get() && search_c.text().trim().is_empty() {
                    COMPACT_WINDOW_HEIGHT
                } else {
                    EXPANDED_WINDOW_HEIGHT
                };
                size_anim_c.glide(&window_c, &shell_c, w, h);
            });
        }
        let in_settings = Rc::new(Cell::new(false));
        // Bumped on every query change; stale async deep walks are ignored.
        let deep_gen: Rc<Cell<u64>> = Rc::new(Cell::new(0));
        let search_debounce: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let async_pending: Rc<Cell<u32>> = Rc::new(Cell::new(0));
        let session_queries: Rc<RefCell<VecDeque<String>>> =
            Rc::new(RefCell::new(VecDeque::with_capacity(12)));
        let prev_query: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
        let empty_delay: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        // Pending fade-out timer for the app-side close pop (compositor
        // layer animation is off — no_anim — because it ghosts on resize).
        let hide_delay: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let anim_in_timer: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        // Pending ghost warm-up settle timer (W3).
        let warm_delay: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));
        let preview_clear: Rc<RefCell<Option<glib::SourceId>>> = Rc::new(RefCell::new(None));

        {
            let engine = engine.clone();
            let list = list.clone();
            let empty = empty.clone();
            let results = results.clone();
            let selected = selected.clone();
            let footer_action = footer_action.clone();
            let preview = preview.clone();
            let deep_gen = deep_gen.clone();
            let search_for_deep = search.clone();
            let drag_session = drag_session.clone();
            let search_debounce = search_debounce.clone();
            let suppress_select = suppress_select.clone();
            let ui_icon_size = ui_icon_size.clone();
            let ui_symbolic = ui_symbolic.clone();
            let ui_compact = ui_compact.clone();
            let row_pool = row_pool.clone();
            let body_c = body.clone();
            let body_revealer_c = body_revealer.clone();
            let footer_sep_c = footer_sep.clone();
            let scroll_c = scroll.clone();
            let session_queries = session_queries.clone();
            let async_pending = async_pending.clone();
            let empty_delay_search = empty_delay.clone();
            let prev_query_search = prev_query.clone();
            let window_c = window.clone();
            let shell_c = shell.clone();
            let size_anim_c = size_anim.clone();
            search.connect_changed(move |entry| {
                if let Some(id) = search_debounce.borrow_mut().take() {
                    id.remove();
                }
                if let Some(id) = empty_delay_search.borrow_mut().take() {
                    id.remove();
                }
                let q = entry.text().to_string();
                note_session_query(&session_queries, &q);
                // Icon feedback is instant — don't wait for the debounce timer.
                // A keystroke invalidates any async state tied to the old query.
                async_pending.set(0);
                entry.set_primary_icon_name(Some(search_mode_icon(
                    &q,
                    engine.define_should_handle(&q),
                )));
                update_search_icons(entry, &async_pending);
                // Expand/collapse body immediately (don't wait for search debounce).
                // This stays instant for compact idle → typing, but no longer
                // forces a window resize on every keystroke (see apply_body_chrome).
                // Width follows current preview state; the visibility callback
                // corrects it once the new results select.
                let was_revealed = body_revealer_c.reveals_child();
                let query_empty = q.trim().is_empty();
                apply_body_chrome(
                    ui_compact.get(),
                    query_empty,
                    preview.is_showing(),
                    &body_c,
                    &body_revealer_c,
                    &footer_sep_c,
                    Some(&scroll_c),
                    Some(&window_c),
                    Some(&shell_c),
                    Some(&size_anim_c),
                );
                let expanding_now = !was_revealed
                    && !query_empty
                    && !engine.define_should_handle(&q)
                    && !engine.translate_is_auto_query(&q);
                let engine = engine.clone();
                let list = list.clone();
                let empty = empty.clone();
                let results = results.clone();
                let selected = selected.clone();
                let footer_action = footer_action.clone();
                let preview = preview.clone();
                let deep_gen = deep_gen.clone();
                let search_for_deep = search_for_deep.clone();
                let drag_session = drag_session.clone();
                let debounce_slot = search_debounce.clone();
                let suppress_select = suppress_select.clone();
                let ui_icon_size = ui_icon_size.clone();
                let ui_symbolic = ui_symbolic.clone();
                let ui_compact = ui_compact.clone();
                let row_pool = row_pool.clone();
                let body_c = body_c.clone();
                let body_revealer_c = body_revealer_c.clone();
                let footer_sep_c = footer_sep_c.clone();
                let scroll_c = scroll_c.clone();
                let async_pending = async_pending.clone();
                let prev_query_c = prev_query_search.clone();
                let empty_delay_c = empty_delay_search.clone();
                let window_tc = window_c.clone();
                let shell_tc = shell_c.clone();
                let size_anim_tc = size_anim_c.clone();
                // On compact → expanded, populate results on frame 0 so the
                // crossfade reveals real rows immediately instead of sliding
                // open blank space for 75 ms before popping rows in.
                if expanding_now {
                    refresh_results(
                        &engine,
                        &q,
                        &list,
                        &row_pool,
                        &empty,
                        &results,
                        &selected,
                        &footer_action,
                        &preview,
                        &deep_gen,
                        &async_pending,
                        &search_for_deep,
                        &drag_session,
                        &suppress_select,
                        &ui_icon_size,
                        &ui_symbolic,
                        &ui_compact,
                        &body_c,
                        &body_revealer_c,
                        &footer_sep_c,
                        Some(&scroll_c),
                        &prev_query_c,
                        &empty_delay_c,
                        Some(&window_tc),
                        Some(&shell_tc),
                        Some(&size_anim_tc),
                    );
                    return;
                }
                // Longer settle for auto script paste/IME (not forced `tr …`)
                // and for define prefixes (each `define b/bl/…` used to spawn
                // a fetch that queued behind the final term).
                let wait_ms = if engine.define_should_handle(&q) {
                    DEFINE_DEBOUNCE_MS
                } else if engine.translate_is_auto_query(&q) {
                    TRANSLATE_DEBOUNCE_MS
                } else {
                    SEARCH_DEBOUNCE_MS
                };
                let id =
                    glib::timeout_add_local(std::time::Duration::from_millis(wait_ms), move || {
                        *debounce_slot.borrow_mut() = None;
                        refresh_results(
                            &engine,
                            &q,
                            &list,
                            &row_pool,
                            &empty,
                            &results,
                            &selected,
                            &footer_action,
                            &preview,
                            &deep_gen,
                            &async_pending,
                            &search_for_deep,
                            &drag_session,
                            &suppress_select,
                            &ui_icon_size,
                            &ui_symbolic,
                            &ui_compact,
                            &body_c,
                            &body_revealer_c,
                            &footer_sep_c,
                            Some(&scroll_c),
                            &prev_query_c,
                            &empty_delay_c,
                            Some(&window_tc),
                            Some(&shell_tc),
                            Some(&size_anim_tc),
                        );
                        glib::ControlFlow::Break
                    });
                *search_debounce.borrow_mut() = Some(id);
            });
        }

        // Pointer users: click the trailing `×` to clear the query (Raycast).
        search.connect_icon_press(move |entry, pos| {
            if pos == gtk::EntryIconPosition::Secondary {
                entry.set_text("");
            }
        });

        type CloseSettingsSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
        let close_settings_slot: CloseSettingsSlot = Rc::new(RefCell::new(None));
        let open_settings = {
            let stack = stack.clone();
            let in_settings = in_settings.clone();
            let settings = settings.clone();
            let engine = engine.clone();
            let theme = theme.clone();
            let close_settings_slot = close_settings_slot.clone();
            let action_panel_s = action_panel.clone();
            let shell_frz = shell.clone();
            let window_s = window.clone();
            let shell_s = shell.clone();
            let size_anim_s = size_anim.clone();
            Rc::new(move || {
                action_panel_s.close();
                let (settings_nav, settings_root) = {
                    let mut slot = settings.borrow_mut();
                    let panel = slot.get_or_insert_with(|| {
                        let p = SettingsPanel::new(engine.clone(), theme.clone());
                        if let Some(close_cb) = close_settings_slot.borrow().clone() {
                            p.set_on_done(move || close_cb());
                        }
                        p.refresh_status();
                        stack.add_named(p.widget(), Some("settings"));
                        p
                    });
                    (panel.nav.clone(), panel.widget().clone())
                };
                in_settings.set(true);
                // Freeze the footprint: the stack is vhomogeneous=false, so
                // the window follows the visible child's natural height —
                // and search content (~510 with margins) vs settings (~491)
                // differ, dancing 512↔493 on every open/close. Pin the
                // settings root to the live shell height so opening never
                // resizes; close restores via the normal refresh glide.
                // Safe fallback by construction: a 0 height constrains
                // nothing and behaves exactly as before.
                let frozen = shell_frz.height();
                settings_root.set_size_request(WINDOW_WIDTH, frozen);
                // Settings is a 720-wide page: narrow the window back while
                // it is open (a 1001 preview-width shell would strand it
                // off-center). Close restores via the refresh glide, which
                // re-reads preview visibility.
                size_anim_s.glide(&window_s, &shell_s, WINDOW_WIDTH, shell_s.height_request());
                stack.set_visible_child_name("settings");
                if let Some(row) = settings_nav
                    .selected_row()
                    .or_else(|| settings_nav.row_at_index(0))
                {
                    settings_nav.select_row(Some(&row));
                    row.grab_focus();
                }
            })
        };

        let close_settings = {
            let stack = stack.clone();
            let in_settings = in_settings.clone();
            let search = search.clone();
            let engine = engine.clone();
            let list = list.clone();
            let empty = empty.clone();
            let results = results.clone();
            let selected = selected.clone();
            let footer_action = footer_action.clone();
            let preview = preview.clone();
            let deep_gen = deep_gen.clone();
            let drag_session = drag_session.clone();
            let suppress_select = suppress_select.clone();
            let ui_icon_size = ui_icon_size.clone();
            let ui_symbolic = ui_symbolic.clone();
            let ui_compact = ui_compact.clone();
            let row_pool = row_pool.clone();
            let body_cs = body.clone();
            let body_revealer_cs = body_revealer.clone();
            let footer_sep_cs = footer_sep.clone();
            let scroll_cs = scroll.clone();
            let async_pending_cs = async_pending.clone();
            let prev_query_cs = prev_query.clone();
            let empty_delay_cs = empty_delay.clone();
            let window_cs = window.clone();
            let shell_cs = shell.clone();
            let size_anim_cs = size_anim.clone();
            Rc::new(move || {
                in_settings.set(false);
                stack.set_visible_child_name("search");
                search.grab_focus();
                // Settings may have changed icon prefs / layout.
                let ui = engine.config().snapshot().ui.clone();
                ui_icon_size.set(ui.icon_size as i32);
                ui_symbolic.set(ui.symbolic_icons);
                ui_compact.set(matches!(ui.layout_mode, crate::config::LayoutMode::Compact));
                // Closing settings must not strand selection on row 0 (audit
                // P3): remember the selected id and re-assert it when the
                // refreshed list still contains it.
                let keep_id = results.borrow().get(selected.get()).map(|r| r.id.clone());
                refresh_results(
                    &engine,
                    &search.text(),
                    &list,
                    &row_pool,
                    &empty,
                    &results,
                    &selected,
                    &footer_action,
                    &preview,
                    &deep_gen,
                    &async_pending_cs,
                    &search,
                    &drag_session,
                    &suppress_select,
                    &ui_icon_size,
                    &ui_symbolic,
                    &ui_compact,
                    &body_cs,
                    &body_revealer_cs,
                    &footer_sep_cs,
                    Some(&scroll_cs),
                    &prev_query_cs,
                    &empty_delay_cs,
                    Some(&window_cs),
                    Some(&shell_cs),
                    Some(&size_anim_cs),
                );
                // Owned lookups first: `Ref` guards in an `if let` scrutinee
                // live into the body, and `update_footer` re-borrows results
                // (same for the row pool under an unsuppressed select).
                if let Some(id) = keep_id {
                    let pos = results.borrow().iter().position(|r| r.id == id);
                    if let Some(pos) = pos {
                        selected.set(pos);
                        let row = row_pool.borrow().row_at(pos).cloned();
                        if let Some(row) = row {
                            suppress_select.set(true);
                            list.select_row(Some(&row));
                            suppress_select.set(false);
                            update_footer(&results, pos, &footer_action);
                            refresh_preview_at(&results, pos, &preview);
                        }
                    }
                }
            })
        };

        *close_settings_slot.borrow_mut() = Some(close_settings.clone());

        {
            let open_settings = open_settings.clone();
            settings_chip.connect_clicked(move |_| open_settings());
        }

        // Secondary action panel: populate + run chosen action.
        let open_action_panel = {
            let engine = engine.clone();
            let results = results.clone();
            let selected = selected.clone();
            let action_panel = action_panel.clone();
            let window = window.clone();
            let search = search.clone();
            let session_queries = session_queries.clone();
            let open_settings = open_settings.clone();
            let list = list.clone();
            let row_pool = row_pool.clone();
            let empty = empty.clone();
            let footer_action = footer_action.clone();
            let preview = preview.clone();
            let drag_session = drag_session.clone();
            let suppress_select = suppress_select.clone();
            let ui_icon_size = ui_icon_size.clone();
            let ui_symbolic = ui_symbolic.clone();
            let ignore_focus_loss = ignore_focus_loss.clone();
            let actions_chip = actions_chip.clone();
            Rc::new(move || {
                let idx = selected.get();
                let item = match results.borrow().get(idx).cloned() {
                    Some(i) => i,
                    None => {
                        action_panel.close();
                        return;
                    }
                };
                let specs = engine.secondary_actions(&item);
                // Wire the callback *before* opening so a fast click never
                // races an empty on_activate.
                let engine = engine.clone();
                let window = window.clone();
                let search = search.clone();
                let session_queries = session_queries.clone();
                let open_settings = open_settings.clone();
                let results = results.clone();
                let selected = selected.clone();
                let list = list.clone();
                let row_pool = row_pool.clone();
                let empty = empty.clone();
                let footer_action = footer_action.clone();
                let preview = preview.clone();
                let drag_session = drag_session.clone();
                let suppress_select = suppress_select.clone();
                let ui_icon_size = ui_icon_size.clone();
                let ui_symbolic = ui_symbolic.clone();
                let ignore_focus_loss = ignore_focus_loss.clone();
                let actions_chip = actions_chip.clone();
                let item = item.clone();
                // Popover click can briefly mark the layer window inactive;
                // keep hide suppressed while the panel is open / action runs.
                ignore_focus_loss.set(true);
                {
                    let ignore_focus_loss = ignore_focus_loss.clone();
                    action_panel.set_on_activate(Rc::new(move |spec| {
                        ignore_focus_loss.set(true);
                        run_secondary_action(
                            &engine,
                            spec,
                            &item,
                            &window,
                            &search,
                            &session_queries,
                            &open_settings,
                            &results,
                            &selected,
                            &list,
                            &row_pool,
                            &empty,
                            &footer_action,
                            &preview,
                            &drag_session,
                            &suppress_select,
                            &ui_icon_size,
                            &ui_symbolic,
                            &ignore_focus_loss,
                            &actions_chip,
                        );
                    }));
                }
                if !action_panel.open_for(specs) {
                    ignore_focus_loss.set(false);
                }
            })
        };

        {
            let ignore_focus_loss = ignore_focus_loss.clone();
            let in_settings = in_settings.clone();
            let search = search.clone();
            action_panel.set_on_dismissed(Rc::new(move || {
                ignore_focus_loss.set(false);
                if !in_settings.get() {
                    search.grab_focus_without_selecting();
                }
            }));
        }

        {
            let open_action_panel = open_action_panel.clone();
            actions_chip.connect_clicked(move |_| open_action_panel());
        }

        // Right-click a result: select it and open the Action Panel (Raycast's
        // context-menu analog). Attached to the ListBox so pooled rows share it.
        {
            let selected = selected.clone();
            let open_action_panel = open_action_panel.clone();
            let list_rc = list.clone();
            let right = gtk::GestureClick::new();
            right.set_button(3);
            right.connect_pressed(move |_, _, _, y| {
                if let Some(row) = list_rc.row_at_y(y as i32) {
                    let idx = row.index() as usize;
                    selected.set(idx);
                    list_rc.select_row(Some(&row));
                    open_action_panel();
                }
            });
            list.add_controller(right);
        }

        {
            let engine = engine.clone();
            let window = window.clone();
            let results = results.clone();
            let selected = selected.clone();
            let search = search.clone();
            let session_queries = session_queries.clone();
            let open_settings = open_settings.clone();
            let ignore_focus_loss = ignore_focus_loss.clone();
            list.connect_row_activated(move |_, row| {
                let idx = row.index() as usize;
                selected.set(idx);
                activate_result(
                    &engine,
                    &results,
                    idx,
                    &window,
                    &search,
                    &session_queries,
                    &open_settings,
                    &ignore_focus_loss,
                );
            });
        }

        {
            let selected = selected.clone();
            let results = results.clone();
            let footer_action = footer_action.clone();
            let preview = preview.clone();
            let suppress_select = suppress_select.clone();
            let nav_dir = nav_dir.clone();
            let scroll_anim = scroll_anim.clone();
            let list_sel = list.clone();
            let row_pool = row_pool.clone();
            let ui_icon_size = ui_icon_size.clone();
            let ui_symbolic = ui_symbolic.clone();
            list.connect_row_selected(move |_, row| {
                let Some(row) = row else { return };
                // Keep keyboard/mouse selection in view even while focus stays on search.
                // Consume the arrow direction for one-row scroll lookahead AND for
                // direction-aware hero animation (↓=slide-up, ↑=slide-down, click=crossfade).
                let dir = nav_dir.replace(0);
                ensure_row_visible(row, dir, &scroll_anim);
                let idx = row.index() as usize;

                // Conversion prediction set (picker wheel): the hero card is
                // pinned to row 0. Selecting any plain row wheels that value
                // into the card (directional slide) and returns selection to the card.
                if is_conv_set(&results.borrow()) {
                    if idx != 0 && !suppress_select.get() {
                        conv_swap_to_front(&mut results.borrow_mut(), idx);
                        {
                            let rs = results.borrow();
                            let mut pool = row_pool.borrow_mut();
                            let anim = Some(HeroAnim::from_dir(dir));
                            pool.apply(&list_sel, &rs, ui_icon_size.get(), ui_symbolic.get(), anim);
                        }
                        if let Some(card) = row_pool.borrow().row_at(0).cloned() {
                            suppress_select.set(true);
                            list_sel.select_row(Some(&card));
                            suppress_select.set(false);
                        }
                    }
                    selected.set(0);
                    if suppress_select.get() {
                        return;
                    }
                    update_footer(&results, 0, &footer_action);
                    refresh_preview_at(&results, 0, &preview);
                    return;
                }

                selected.set(idx);
                if suppress_select.get() {
                    return;
                }
                update_footer(&results, idx, &footer_action);
                refresh_preview_at(&results, idx, &preview);
            });
        }

        {
            let engine = engine.clone();
            let window = window.clone();
            let results = results.clone();
            let selected = selected.clone();
            let search_for_activate = search.clone();
            let session_queries = session_queries.clone();
            let open_settings = open_settings.clone();
            let ignore_focus_loss = ignore_focus_loss.clone();
            search.connect_activate(move |_| {
                activate_result(
                    &engine,
                    &results,
                    selected.get(),
                    &window,
                    &search_for_activate,
                    &session_queries,
                    &open_settings,
                    &ignore_focus_loss,
                );
            });
        }

        let key = EventControllerKey::new();
        key.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let engine = engine.clone();
            let window = window.clone();
            let list = list.clone();
            let search = search.clone();
            let results = results.clone();
            let selected = selected.clone();
            let session_queries = session_queries.clone();
            let in_settings = in_settings.clone();
            let close_settings = close_settings.clone();
            let open_settings = open_settings.clone();
            let open_action_panel = open_action_panel.clone();
            let action_panel = action_panel.clone();
            let row_pool = row_pool.clone();
            let empty = empty.clone();
            let footer_action = footer_action.clone();
            let preview = preview.clone();
            let drag_session = drag_session.clone();
            let suppress_select = suppress_select.clone();
            let nav_dir = nav_dir.clone();
            let ui_icon_size = ui_icon_size.clone();
            let ui_symbolic = ui_symbolic.clone();
            let ignore_focus_loss = ignore_focus_loss.clone();
            let actions_chip = actions_chip.clone();
            let shell_esc = shell.clone();
            let hide_delay_esc = hide_delay.clone();
            let dismiss_settings_overlay = {
                let settings = settings.clone();
                move || {
                    settings
                        .borrow()
                        .as_ref()
                        .map(|s| s.dismiss_overlay_handle()())
                        .unwrap_or(false)
                }
            };

            key.connect_key_pressed(move |_, keyval, _keycode, state| {
                if in_settings.get() {
                    if keyval == Key::Escape {
                        // Nested overlays (default-app picker) first, then leave Settings.
                        if dismiss_settings_overlay() {
                            return glib::Propagation::Stop;
                        }
                        close_settings();
                        return glib::Propagation::Stop;
                    }
                    if window
                        .root()
                        .and_then(|r| r.focus())
                        .and_downcast::<gtk::Editable>()
                        .is_some()
                    {
                        return glib::Propagation::Proceed;
                    }
                    // ↑/↓ / j/k category cycling is owned by the settings panel
                    // itself (audit A2): it skips filtered-out rows and wraps,
                    // while this window-level copy counted hidden rows and
                    // shadowed it (window capture runs first). Defer to it.
                    return glib::Propagation::Proceed;
                }

                // Action panel captures navigation while open.
                if action_panel.is_open() {
                    match keyval {
                        Key::Escape => {
                            action_panel.close();
                            search.grab_focus_without_selecting();
                            return glib::Propagation::Stop;
                        }
                        Key::Down | Key::j | Key::J => {
                            action_panel.move_selection(1);
                            return glib::Propagation::Stop;
                        }
                        Key::Up | Key::k | Key::K => {
                            action_panel.move_selection(-1);
                            return glib::Propagation::Stop;
                        }
                        Key::Return | Key::KP_Enter => {
                            if let Some(spec) = action_panel.activate_selected() {
                                let idx = selected.get();
                                if let Some(item) = results.borrow().get(idx).cloned() {
                                    run_secondary_action(
                                        &engine,
                                        spec,
                                        &item,
                                        &window,
                                        &search,
                                        &session_queries,
                                        &open_settings,
                                        &results,
                                        &selected,
                                        &list,
                                        &row_pool,
                                        &empty,
                                        &footer_action,
                                        &preview,
                                        &drag_session,
                                        &suppress_select,
                                        &ui_icon_size,
                                        &ui_symbolic,
                                        &ignore_focus_loss,
                                        &actions_chip,
                                    );
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                }

                match keyval {
                    Key::Escape => {
                        // Raycast 2-stage lifecycle: first Escape clears a typed
                        // query; a second Escape (empty field) dismisses the app.
                        if !search.text().is_empty() {
                            search.set_text("");
                            search.set_position(0);
                        } else {
                            dismiss(&window, &shell_esc, &hide_delay_esc);
                        }
                        glib::Propagation::Stop
                    }
                    Key::Return | Key::KP_Enter => {
                        let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
                        let alt = state.contains(gtk::gdk::ModifierType::ALT_MASK)
                            || state.contains(gtk::gdk::ModifierType::META_MASK);
                        if ctrl && alt {
                            // Ctrl+Alt+Enter → open terminal at selected folder/file parent
                            let idx = selected.get();
                            if let Some(item) = results.borrow().get(idx).cloned() {
                                if engine.open_terminal_for(&item) {
                                    window.set_visible(false);
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                        if ctrl
                            && matches!(
                                results.borrow().get(selected.get()).map(|i| i.kind),
                                Some(ResultKind::Calc) | Some(ResultKind::Conversion)
                            )
                        {
                            // Raycast calculator bindings on calc/conversion rows:
                            // ⌘↵ (Ctrl+Enter) copies the unformatted value,
                            // ⌘⇧↵ (Ctrl+Shift+Enter) copies question + answer.
                            // Instant close on copy — no toast, no linger.
                            let shift = state.contains(gtk::gdk::ModifierType::SHIFT_MASK);
                            // Scoped borrow: derive the owned copy-text without
                            // cloning the whole row (same class as audit P3).
                            let text = results.borrow().get(selected.get()).and_then(|it| {
                                if shift {
                                    formula_text(it)
                                } else {
                                    unformatted_value(it)
                                }
                            });
                            if let Some(text) = text {
                                // Instant close on copy — no toast, no linger.
                                // But a failed copy must not close: without
                                // wl-copy/xclip the clipboard is untouched and
                                // the user would believe it copied (audit P3).
                                match engine.execute(&Action::Copy(text)) {
                                    ExecuteOutcome::Failed(msg) => {
                                        show_action_error(&window, &ignore_focus_loss, &msg);
                                        search.grab_focus_without_selecting();
                                    }
                                    _ => window.set_visible(false),
                                }
                                return glib::Propagation::Stop;
                            }
                        }
                        activate_result(
                            &engine,
                            &results,
                            selected.get(),
                            &window,
                            &search,
                            &session_queries,
                            &open_settings,
                            &ignore_focus_loss,
                        );
                        glib::Propagation::Stop
                    }
                    Key::comma if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) => {
                        open_settings();
                        glib::Propagation::Stop
                    }
                    Key::k | Key::K
                        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && !state.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                            && !state.contains(gtk::gdk::ModifierType::ALT_MASK) =>
                    {
                        open_action_panel();
                        glib::Propagation::Stop
                    }
                    Key::Tab => {
                        // Tab → autocomplete selected suggestion into the search box
                        // (↓/↑ still navigate). Soft SetQuery scopes fill their query.
                        tab_complete_selected(&results, &selected, &list, &search);
                        glib::Propagation::Stop
                    }
                    Key::Down => {
                        let conv_next = {
                            let rs = results.borrow();
                            is_conv_set(&rs)
                                .then(|| conv_nav_row(rs.len(), conv_current_rank(&rs), true))
                        };
                        if let Some(next) = conv_next {
                            nav_dir.set(1);
                            // Picker wheel: ↓ wheels the next ranked target
                            // into the fixed card; the row-selected handler
                            // performs the swap and keeps selection on it.
                            if let Some(row) = list.row_at_index(next as i32) {
                                list.select_row(Some(&row));
                                search.grab_focus_without_selecting();
                            }
                        } else {
                            let len = results.borrow().len();
                            if len > 0 {
                                nav_dir.set(1);
                                let next = (selected.get() + 1) % len;
                                selected.set(next);
                                if let Some(row) = list.row_at_index(next as i32) {
                                    list.select_row(Some(&row));
                                    search.grab_focus_without_selecting();
                                }
                            }
                        }
                        glib::Propagation::Stop
                    }
                    Key::Right => {
                        // At end of query, → opens the Action Panel (Raycast
                        // parity). Mid-text, → keeps moving the caret.
                        // `position()` counts chars, `text().len()` counts
                        // bytes — compare against the char count or non-ASCII
                        // queries never detect at-end.
                        let at_end = search.position() >= search.text().chars().count() as i32
                            && !action_panel.is_open();
                        if at_end && !results.borrow().is_empty() {
                            open_action_panel();
                            glib::Propagation::Stop
                        } else {
                            glib::Propagation::Proceed
                        }
                    }
                    Key::Up | Key::ISO_Left_Tab => {
                        let conv_next = {
                            let rs = results.borrow();
                            is_conv_set(&rs)
                                .then(|| conv_nav_row(rs.len(), conv_current_rank(&rs), false))
                        };
                        if let Some(next) = conv_next {
                            nav_dir.set(-1);
                            if let Some(row) = list.row_at_index(next as i32) {
                                list.select_row(Some(&row));
                                search.grab_focus_without_selecting();
                            }
                        } else {
                            let len = results.borrow().len();
                            if len > 0 {
                                nav_dir.set(-1);
                                let cur = selected.get();
                                let next = if cur == 0 { len - 1 } else { cur - 1 };
                                selected.set(next);
                                if let Some(row) = list.row_at_index(next as i32) {
                                    list.select_row(Some(&row));
                                    search.grab_focus_without_selecting();
                                }
                            }
                        }
                        glib::Propagation::Stop
                    }
                    Key::c | Key::C
                        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && state.contains(gtk::gdk::ModifierType::SHIFT_MASK) =>
                    {
                        // Ctrl+Shift+C → copy path / desktop path
                        let idx = selected.get();
                        if let Some(item) = results.borrow().get(idx).cloned() {
                            for spec in engine.secondary_actions(&item) {
                                if spec.id == "copy_path" {
                                    run_secondary_action(
                                        &engine,
                                        spec,
                                        &item,
                                        &window,
                                        &search,
                                        &session_queries,
                                        &open_settings,
                                        &results,
                                        &selected,
                                        &list,
                                        &row_pool,
                                        &empty,
                                        &footer_action,
                                        &preview,
                                        &drag_session,
                                        &suppress_select,
                                        &ui_icon_size,
                                        &ui_symbolic,
                                        &ignore_focus_loss,
                                        &actions_chip,
                                    );
                                    return glib::Propagation::Stop;
                                }
                            }
                        }
                        glib::Propagation::Proceed
                    }
                    Key::c if state.contains(gtk::gdk::ModifierType::CONTROL_MASK) => {
                        let idx = selected.get();
                        if let Some(item) = results.borrow().get(idx) {
                            if let Action::Copy(text) = &item.action {
                                engine.execute(&Action::Copy(text.clone()));
                                window.set_visible(false);
                                return glib::Propagation::Stop;
                            }
                            if matches!(item.kind, ResultKind::Calc | ResultKind::Conversion) {
                                engine.execute(&Action::Copy(item.title.clone()));
                                window.set_visible(false);
                                return glib::Propagation::Stop;
                            }
                        }
                        glib::Propagation::Proceed
                    }
                    Key::r | Key::R
                        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && state.contains(gtk::gdk::ModifierType::SHIFT_MASK) =>
                    {
                        // Ctrl+Shift+R → reveal in file manager
                        let idx = selected.get();
                        if let Some(item) = results.borrow().get(idx).cloned() {
                            for spec in engine.secondary_actions(&item) {
                                if spec.id == "reveal" {
                                    run_secondary_action(
                                        &engine,
                                        spec,
                                        &item,
                                        &window,
                                        &search,
                                        &session_queries,
                                        &open_settings,
                                        &results,
                                        &selected,
                                        &list,
                                        &row_pool,
                                        &empty,
                                        &footer_action,
                                        &preview,
                                        &drag_session,
                                        &suppress_select,
                                        &ui_icon_size,
                                        &ui_symbolic,
                                        &ignore_focus_loss,
                                        &actions_chip,
                                    );
                                    return glib::Propagation::Stop;
                                }
                            }
                        }
                        glib::Propagation::Proceed
                    }
                    Key::o | Key::O
                        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && state.contains(gtk::gdk::ModifierType::SHIFT_MASK) =>
                    {
                        // Ctrl+Shift+O → Open With…
                        let idx = selected.get();
                        if let Some(item) = results.borrow().get(idx).cloned() {
                            for spec in engine.secondary_actions(&item) {
                                if spec.id == "open_with" {
                                    run_secondary_action(
                                        &engine,
                                        spec,
                                        &item,
                                        &window,
                                        &search,
                                        &session_queries,
                                        &open_settings,
                                        &results,
                                        &selected,
                                        &list,
                                        &row_pool,
                                        &empty,
                                        &footer_action,
                                        &preview,
                                        &drag_session,
                                        &suppress_select,
                                        &ui_icon_size,
                                        &ui_symbolic,
                                        &ignore_focus_loss,
                                        &actions_chip,
                                    );
                                    return glib::Propagation::Stop;
                                }
                            }
                        }
                        glib::Propagation::Proceed
                    }
                    Key::p | Key::P
                        if state.contains(gtk::gdk::ModifierType::CONTROL_MASK)
                            && !state.contains(gtk::gdk::ModifierType::SHIFT_MASK)
                            && !state.contains(gtk::gdk::ModifierType::ALT_MASK) =>
                    {
                        // Ctrl+P → toggle media preview panel
                        preview.toggle_user_hidden();
                        let sel = selected.get();
                        refresh_preview_at(&results, sel, &preview);
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        window.add_controller(key);

        {
            let window_c = window.clone();
            let ignore_focus_loss = ignore_focus_loss.clone();
            let vis = vis.clone();
            window.connect_notify_local(Some("is-active"), move |w, _| {
                if ignore_focus_loss.get() {
                    return;
                }
                // W3: the ghost is mapped but intentionally never active — it
                // must not auto-unmap before the settle timer finishes.
                if vis.get() != Vis::Shown {
                    return;
                }
                if w.is_visible() && !w.is_active() {
                    let w = window_c.clone();
                    glib::timeout_add_local_once(std::time::Duration::from_millis(80), move || {
                        if w.is_visible() && !w.is_active() {
                            w.set_visible(false);
                        }
                    });
                }
            });
        }

        {
            // Keep `vis` truthful for unmaps that bypass `hide()`: focus-loss
            // auto-hide, DnD drop settle, enter/launch paths. Without this the
            // next press would toggle a stale `Shown` state instead of
            // showing. `Warming` is excluded: its own settle timer owns the
            // transition (and restores opacity).
            let vis = vis.clone();
            window.connect_notify_local(Some("visible"), move |w, _| {
                if !w.is_visible() && vis.get() != Vis::Warming {
                    vis.set(Vis::Hidden);
                }
            });
        }

        window.set_visible(false);

        Self {
            window,
            search,
            list,
            row_pool,
            empty,
            results,
            selected,
            engine,
            ignore_focus_loss,
            vis,
            stack,
            settings,
            in_settings,
            footer_action,
            preview,
            deep_gen,
            search_debounce,
            async_pending,
            session_queries: session_queries.clone(),
            drag_session,
            suppress_select,
            ui_icon_size,
            ui_symbolic,
            ui_compact,
            body,
            body_revealer,
            footer_sep,
            shell,
            prev_query,
            empty_delay,
            hide_delay,
            anim_in_timer,
            warm_delay,
            preview_clear,
            size_anim,
            theme: theme.clone(),
        }
    }

    pub fn toggle(&self) {
        // W3: `Window::is_visible()` is true for the invisible warm ghost, so
        // decisions come from the phase machine, not the widget state. A press
        // during warm promotes in place and can never hide.
        let (state, action) = next(self.vis.get(), VisEvent::Press);
        self.apply(state, action);
    }

    /// Real (interactive) show — daemon first activate / cold start. A warming
    /// ghost is promoted in place instead of re-presented.
    pub fn show(&self) {
        let (state, action) = next(self.vis.get(), VisEvent::Show);
        self.apply(state, action);
    }

    /// Normal user-driven hide (fade + unmap). Also cleans up a warm ghost.
    pub fn hide(&self) {
        let (state, action) = next(self.vis.get(), VisEvent::Hide);
        self.apply(state, action);
    }

    /// W3: pre-pay the cold show path while the daemon sits idle — map the
    /// window at opacity 0 with keyboard mode `None` so it is never visible
    /// and can never take focus. A real press promotes it in place.
    ///
    /// No-op unless hidden, enabled (`ui.ghost_warmup`, `HARK_NO_GHOST`) and
    /// running under layer-shell.
    pub fn warm_up(&self) {
        if !ghost_warmup_enabled(&self.engine) {
            return;
        }
        let (state, action) = next(self.vis.get(), VisEvent::WarmDue);
        self.vis.set(state);
        if action != VisAction::StartWarm {
            return;
        }
        self.window.set_opacity(0.0);
        set_keyboard_mode_none(&self.window);
        self.show_impl(ShowKind::Warm);
        let window = self.window.clone();
        let vis = self.vis.clone();
        let warm_delay = self.warm_delay.clone();
        *self.warm_delay.borrow_mut() = Some(glib::timeout_add_local_once(
            std::time::Duration::from_millis(WARM_SETTLE_MS),
            move || {
                // This source is dispatching: drop the id instead of removing
                // it (same pattern as the other one-shot timers here).
                *warm_delay.borrow_mut() = None;
                let (state, action) = next(vis.get(), VisEvent::WarmElapsed);
                vis.set(state);
                if action == VisAction::FinishWarm {
                    window.set_visible(false);
                    window.set_opacity(1.0);
                }
            },
        ));
    }

    /// Commit a machine transition and run its side effect. The phase is set
    /// before the effect so handlers observing visibility changes (is-active,
    /// `visible`) already see the new state.
    fn apply(&self, state: Vis, action: VisAction) {
        self.vis.set(state);
        match action {
            VisAction::Show => self.show_impl(ShowKind::Real),
            VisAction::Promote => self.promote(),
            VisAction::Hide => self.hide_impl(),
            VisAction::FinishWarm => self.finish_warm(),
            // WarmDue/StartWarm are driven by `warm_up`; `None` is a no-op.
            VisAction::StartWarm | VisAction::None => {}
        }
    }

    /// Turn the mapped ghost into the real launcher without re-presenting:
    /// renderer init and the first frame were pre-paid by `warm_up`.
    fn promote(&self) {
        if let Some(id) = self.warm_delay.borrow_mut().take() {
            id.remove();
        }
        self.theme.refresh_if_needed();
        self.window.set_opacity(1.0);
        set_keyboard_mode_exclusive(&self.window);
        // Re-center: the pointer may have moved to another monitor since warm.
        center_on_active_monitor(&self.window);
        self.search.grab_focus();
        // Same focus-loss guard a real show arms (the settle timer never ran).
        self.ignore_focus_loss.set(true);
        let ignore = self.ignore_focus_loss.clone();
        glib::timeout_add_local_once(
            std::time::Duration::from_millis(SHOW_FOCUS_GUARD_MS),
            move || ignore.set(false),
        );
    }

    /// Unmap a ghost immediately (no CSS fade), restoring opacity so the next
    /// real show starts clean.
    fn finish_warm(&self) {
        if let Some(id) = self.warm_delay.borrow_mut().take() {
            id.remove();
        }
        self.window.set_visible(false);
        self.window.set_opacity(1.0);
    }

    fn show_impl(&self, kind: ShowKind) {
        // Cancel a fade-out in progress (rapid hotkey double-tap reopens).
        if let Some(id) = self.hide_delay.borrow_mut().take() {
            id.remove();
        }
        // Cancel a pending deferred preview.clear() so it cannot blank a
        // freshly populated preview after re-show (audit P2).
        if let Some(id) = self.preview_clear.borrow_mut().take() {
            id.remove();
        }
        // Re-read the system theme if the file monitor missed a change.
        self.theme.refresh_if_needed();
        self.shell.remove_css_class("hark-anim-out");
        if kind == ShowKind::Real {
            self.ignore_focus_loss.set(true);
        }
        self.in_settings.set(false);
        self.stack.set_visible_child_name("search");
        self.session_queries.borrow_mut().clear();
        self.search.set_text("");
        // `set_text("")` fires `connect_changed` when the query was non-empty,
        // arming a debounced refresh. Cancel it so we don't rebuild twice.
        if let Some(id) = self.search_debounce.borrow_mut().take() {
            id.remove();
        }
        // Pick up apps installed while the daemon was already running — off the
        // GTK main thread and throttled so rapid toggles never block on 100+
        // `.desktop` file parses before `present()`.
        spawn_reload_apps_throttled(&self.engine);
        // Refresh cached appearance from config (settings may have changed while hidden).
        let ui = self.engine.config().snapshot().ui.clone();
        self.ui_icon_size.set(ui.icon_size as i32);
        self.ui_symbolic.set(ui.symbolic_icons);
        self.ui_compact
            .set(matches!(ui.layout_mode, crate::config::LayoutMode::Compact));
        refresh_results(
            &self.engine,
            "",
            &self.list,
            &self.row_pool,
            &self.empty,
            &self.results,
            &self.selected,
            &self.footer_action,
            &self.preview,
            &self.deep_gen,
            &self.async_pending,
            &self.search,
            &self.drag_session,
            &self.suppress_select,
            &self.ui_icon_size,
            &self.ui_symbolic,
            &self.ui_compact,
            &self.body,
            &self.body_revealer,
            &self.footer_sep,
            None,
            &self.prev_query,
            &self.empty_delay,
            Some(&self.window),
            Some(&self.shell),
            Some(&self.size_anim),
        );
        if let Some(settings) = self.settings.borrow().as_ref() {
            settings.refresh_status();
        }
        // W3: real shows take the keyboard; the ghost maps with `None` so an
        // invisible surface can never steal focus from the user.
        match kind {
            ShowKind::Real => set_keyboard_mode_exclusive(&self.window),
            ShowKind::Warm => set_keyboard_mode_none(&self.window),
        }
        // Arm entrance pop *before* mapping so frame 0 starts at opacity 0 /
        // scale 0.96 instead of flashing full-opacity before animating in.
        if let Some(id) = self.anim_in_timer.borrow_mut().take() {
            id.remove();
        }
        self.shell.remove_css_class("hark-anim-in");
        self.shell.add_css_class("hark-anim-in");
        self.window.set_visible(true);
        self.window.present();
        let shell_in = self.shell.clone();
        let anim_slot = self.anim_in_timer.clone();
        *self.anim_in_timer.borrow_mut() = Some(glib::timeout_add_local_once(
            std::time::Duration::from_millis(240),
            move || {
                *anim_slot.borrow_mut() = None;
                shell_in.remove_css_class("hark-anim-in");
            },
        ));
        if kind == ShowKind::Real {
            self.search.grab_focus();
        }
        center_on_active_monitor(&self.window);

        if kind == ShowKind::Real {
            let ignore = self.ignore_focus_loss.clone();
            glib::timeout_add_local_once(
                std::time::Duration::from_millis(SHOW_FOCUS_GUARD_MS),
                move || ignore.set(false),
            );
        }
    }

    fn hide_impl(&self) {
        // App-side close pop: fade the card inside the surface, unmap after.
        // Compositor layer animation is off (`no_anim` layerrule) because box
        // interpolation ghosts on resize (docs/hyprland-layer-corners.md).
        dismiss(&self.window, &self.shell, &self.hide_delay);
        // Drop pending search / deep-walk work while dismissing. Invisible
        // state clears now; `preview.clear()` waits — hiding the preview
        // panel can resize the window mid-fade.
        if let Some(id) = self.search_debounce.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.empty_delay.borrow_mut().take() {
            id.remove();
        }
        self.deep_gen.set(self.deep_gen.get().wrapping_add(1));
        self.async_pending.set(0);
        self.search.remove_css_class("hark-search-busy");
        self.search.set_secondary_icon_name(None);
        self.session_queries.borrow_mut().clear();
        self.prev_query.borrow_mut().clear();
        // Track the deferred clear so show() can cancel it — otherwise an
        // orphaned timer blanks a freshly populated preview after re-show.
        if let Some(id) = self.preview_clear.borrow_mut().take() {
            id.remove();
        }
        let preview = self.preview.clone();
        let slot = self.preview_clear.clone();
        let window = self.window.clone();
        *self.preview_clear.borrow_mut() = Some(glib::timeout_add_local_once(
            std::time::Duration::from_millis(HIDE_FADE_MS),
            move || {
                *slot.borrow_mut() = None;
                // Second guard behind the show() cancellation above: if
                // the window was re-shown, new content may already be
                // populated — never blank it.
                if !window.is_visible() {
                    preview.clear();
                    preview.trim_caches(4);
                }
            },
        ));
    }
}

/// Fade the card out inside the surface, then unmap. Compositor layer
/// animation is disabled (`no_anim` layerrule) because box interpolation
/// ghosts on surface resize — open/close animate the content instead
/// (docs/hyprland-layer-corners.md). No-op while a fade is already running
/// (rapid double-dismiss); `show()` cancels a pending fade.
fn dismiss(
    window: &ApplicationWindow,
    shell: &GtkBox,
    hide_delay: &Rc<RefCell<Option<glib::SourceId>>>,
) {
    if hide_delay.borrow().is_some() {
        return;
    }
    shell.add_css_class("hark-anim-out");
    let window = window.clone();
    let shell = shell.clone();
    let hide_delay_c = hide_delay.clone();
    *hide_delay.borrow_mut() = Some(glib::timeout_add_local_once(
        std::time::Duration::from_millis(HIDE_FADE_MS),
        move || {
            window.set_visible(false);
            shell.remove_css_class("hark-anim-out");
            *hide_delay_c.borrow_mut() = None;
        },
    ));
}

/// Fill the search entry from the selected suggestion (Tab autocomplete).
///
/// - `Action::SetQuery` soft scopes replace the whole query (e.g. `name in folder`).
/// - **Folders** always complete to a real path with a trailing `/` so further
///   typing stays scoped under that directory (path browser), not free-text.
/// - Path-shaped queries (`~/…`, `/…`, `./…`) complete files to path strings too.
/// - Apps / plain files otherwise complete to the result title (e.g. `evo` → `evo_gsmc`).
/// - If the box already matches the selected completion, advance selection and complete that
///   instead (shell-style cycle through suggestions).
fn tab_complete_selected(
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    list: &ListBox,
    search: &Entry,
) {
    let current = search.text().to_string();

    // Resolve completion while holding the results borrow, then drop it
    // before touching the list (row-selected handlers re-borrow results).
    let (idx, text) = {
        let items = results.borrow();
        let len = items.len();
        if len == 0 {
            return;
        }

        let mut idx = selected.get().min(len - 1);
        let mut completion = completion_text_for(&current, &items[idx]);
        // Already completed this hit → cycle to the next suggestion.
        if completion
            .as_ref()
            .is_some_and(|c| c == &current || c.eq_ignore_ascii_case(&current))
        {
            idx = (idx + 1) % len;
            completion = completion_text_for(&current, &items[idx]);
        }
        (idx, completion)
    };

    selected.set(idx);
    if let Some(row) = list.row_at_index(idx as i32) {
        list.select_row(Some(&row));
    }

    if let Some(text) = text {
        // Avoid no-op set_text (would re-trigger search debounce unnecessarily).
        if text != current {
            search.set_text(&text);
            search.set_position(-1);
        }
    }
    search.grab_focus_without_selecting();
}

/// Best string to put in the search box for `item`, given the current query.
fn completion_text_for(current: &str, item: &SearchResult) -> Option<String> {
    match &item.action {
        Action::SetQuery(q) => Some(q.clone()),
        Action::OpenPath(path) => {
            let cur = current.trim_start();
            // Folders: always enter path-browser mode under this directory.
            // Free-text title completion alone (`test` → `test_fyps`) loses the
            // parent context, so later queries like `data` match every data dir.
            if matches!(item.kind, ResultKind::Folder) || path.is_dir() {
                return Some(complete_path_query(cur, path));
            }
            // Already typing a path → complete the file to a path string.
            if is_path_shaped_query(cur) {
                return Some(complete_path_query(cur, path));
            }
            Some(item.title.clone())
        }
        Action::LaunchApp { .. } | Action::OpenTerminal(_) => Some(item.title.clone()),
        // Conversion rows complete to nothing (audit P2): every conversion
        // action is `Copy`, and filling the answer title (`220.462 lb`)
        // destroys the query — which itself re-parses as a new conversion.
        // Conversion + define rows complete to nothing: conversion answers
        // would re-parse as new conversions, and define titles echo the
        // query (`Search Google for "…"`) or name an answer — filling either
        // destroys the query.
        Action::Copy(_) if matches!(item.kind, ResultKind::Conversion | ResultKind::Define) => None,
        Action::OpenUrl(_) => None,
        Action::Copy(_)
        | Action::OpenSettings
        | Action::RevealPath(_)
        | Action::TrashPath(_)
        | Action::OpenWith(_)
        | Action::TogglePreview => {
            // Calc / conversion / settings: title is still a useful fill-in.
            if item.title.is_empty() {
                None
            } else {
                Some(item.title.clone())
            }
        }
    }
}

fn is_path_shaped_query(q: &str) -> bool {
    q.starts_with('/')
        || q.starts_with('~')
        || q.starts_with("./")
        || q.starts_with("../")
        // Relative multi-segment paths (`test_fyps/evo`) also stay path-scoped.
        || q.contains('/')
}

/// Format `path` for the search box, preserving path style when possible.
///
/// Folders always get a trailing `/` so the engine stays in path-completion
/// mode and the next keystrokes list children of that directory.
fn complete_path_query(query: &str, path: &std::path::Path) -> String {
    let full = path.to_string_lossy();
    let dir_slash = path.is_dir();
    let with_slash = |mut s: String| -> String {
        if dir_slash && !s.ends_with('/') {
            s.push('/');
        }
        s
    };

    // Prefer `~/…` when the target lives under home, unless the user is already
    // typing an absolute `/…` path (keep their style).
    let prefer_tilde = !query.starts_with('/');
    if prefer_tilde {
        if let Some(home) = dirs::home_dir() {
            let home_s = home.to_string_lossy();
            if let Some(rest) = full.strip_prefix(home_s.as_ref()) {
                // Only strip when we matched a real path prefix boundary.
                let ok = rest.is_empty() || rest.starts_with('/');
                if ok {
                    let rest = rest.trim_start_matches('/');
                    return with_slash(if rest.is_empty() {
                        "~/".into()
                    } else {
                        format!("~/{rest}")
                    });
                }
            }
        }
    }

    // Absolute (or outside home): real path. Folders get a trailing `/`.
    with_slash(full.into_owned())
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod conv_picker_tests {
    use super::{conv_current_rank, conv_nav_row, conv_swap_to_front, is_conv_set};
    use crate::providers::{Action, ConversionView, ResultKind, SearchResult};

    fn conv(id: &str, score: i64) -> SearchResult {
        SearchResult {
            id: id.into(),
            title: format!("{id} title"),
            subtitle: String::new(),
            kind: ResultKind::Conversion,
            score,
            icon: None,
            action: Action::Copy(id.into()),
            conversion: Some(ConversionView {
                left_title: "10 kg".into(),
                left_badge: "mass".into(),
                right_title: format!("{id} value"),
                right_badge: id.into(),
            }),
            matched: None,
        }
    }

    fn plain(id: &str) -> SearchResult {
        SearchResult {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            kind: ResultKind::App,
            score: 0,
            icon: None,
            action: Action::LaunchApp {
                exec: id.into(),
                terminal: false,
                desktop_path: None,
            },
            conversion: None,
            matched: None,
        }
    }

    fn ids(rs: &[SearchResult]) -> Vec<&str> {
        rs.iter().map(|r| r.id.as_str()).collect()
    }

    #[test]
    fn only_pure_multi_conversion_sets_are_picker_surface() {
        assert!(is_conv_set(&[conv("a", 3), conv("b", 2)]));
        // Single exact conversion: card row, but no wheel.
        assert!(!is_conv_set(&[conv("a", 3)]));
        // Mixed lists never wheel.
        assert!(!is_conv_set(&[conv("a", 3), plain("app")]));
        assert!(!is_conv_set(&[]));
    }

    #[test]
    fn wheel_math_down_up_wrap_and_rank_recovery() {
        // Ranks A > B > C > D (scores 40/30/20/10). Wheel is now cyclic
        // — the list under the hero always previews the next stops.
        let mut rs = vec![conv("A", 40), conv("B", 30), conv("C", 20), conv("D", 10)];
        assert_eq!(conv_current_rank(&rs), 0);
        assert_eq!(ids(&rs), ["A", "B", "C", "D"]);

        // ↓: next circular target B at row 1.
        let r = conv_nav_row(4, conv_current_rank(&rs), true);
        assert_eq!(r, 1);
        conv_swap_to_front(&mut rs, r);
        assert_eq!(ids(&rs), ["B", "C", "D", "A"]);
        assert_eq!(conv_current_rank(&rs), 1, "A still outranks B");

        // ↓ again: C is now at row 1 (directly under hero).
        let r = conv_nav_row(4, conv_current_rank(&rs), true);
        assert_eq!(r, 1);
        conv_swap_to_front(&mut rs, r);
        assert_eq!(ids(&rs), ["C", "D", "A", "B"]);
        assert_eq!(conv_current_rank(&rs), 2);

        // ↑ from C: previous circular target B is at last row.
        let r = conv_nav_row(4, conv_current_rank(&rs), false);
        assert_eq!(r, 3);
        conv_swap_to_front(&mut rs, r);
        assert_eq!(ids(&rs), ["B", "C", "D", "A"]);
        assert_eq!(conv_current_rank(&rs), 1);

        // ↓ through D then wrap to A.
        conv_swap_to_front(&mut rs, conv_nav_row(4, 1, true)); // → C
        conv_swap_to_front(&mut rs, conv_nav_row(4, 2, true)); // → D
        assert_eq!(ids(&rs), ["D", "A", "B", "C"]);
        assert_eq!(conv_current_rank(&rs), 3);
        assert_eq!(conv_nav_row(4, conv_current_rank(&rs), true), 1);

        // ↓ wraps to A, ↑ at A wraps to D.
        conv_swap_to_front(&mut rs, 1); // D → A
        assert_eq!(ids(&rs), ["A", "B", "C", "D"]);
        assert_eq!(conv_current_rank(&rs), 0);
        assert_eq!(conv_nav_row(4, 0, false), 3);
    }

    #[test]
    fn swap_rejects_card_row_and_out_of_range() {
        let mut rs = vec![conv("A", 40), conv("B", 30)];
        conv_swap_to_front(&mut rs, 0); // card row: no-op
        conv_swap_to_front(&mut rs, 9); // out of range: no-op
        assert_eq!(ids(&rs), ["A", "B"]);
        conv_swap_to_front(&mut rs, 1);
        assert_eq!(ids(&rs), ["B", "A"]);
    }

    #[test]
    fn right_click_lands_panel_on_clicked_value() {
        // Audit P2 (verified no-change): the right-click handler rotates the
        // wheel THEN the panel reads index 0 — so the clicked value must be
        // at the front after the rotation, or the panel opens for another item.
        let mut rs = vec![conv("A", 40), conv("B", 30), conv("C", 20)];
        conv_swap_to_front(&mut rs, 2); // right-click "C"
        assert_eq!(
            rs[0].id, "C",
            "panel target (index 0) must be the clicked row"
        );
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tab_complete_tests {
    use super::{
        chain_is_conversion, complete_path_query, completion_text_for, is_path_shaped_query,
        looks_like_calc_query, search_mode_icon,
    };
    use crate::providers::{Action, ResultKind, SearchResult};
    use std::path::PathBuf;

    fn item(title: &str, kind: ResultKind, action: Action) -> SearchResult {
        SearchResult {
            id: "t".into(),
            title: title.into(),
            subtitle: String::new(),
            kind,
            score: 0,
            icon: None,
            action,
            conversion: None,
            matched: None,
        }
    }

    #[test]
    fn path_shaped_detection() {
        assert!(is_path_shaped_query("~/Doc"));
        assert!(is_path_shaped_query("~"));
        assert!(is_path_shaped_query("/usr/bi"));
        assert!(is_path_shaped_query("./src"));
        assert!(is_path_shaped_query("test_fyps/evo"));
        assert!(!is_path_shaped_query("evo"));
        assert!(!is_path_shaped_query("f evo"));
    }

    #[test]
    fn title_completion_for_apps_and_files() {
        let app = item(
            "evo_gsmc",
            ResultKind::App,
            Action::LaunchApp {
                exec: "evo".into(),
                terminal: false,
                desktop_path: None,
            },
        );
        assert_eq!(
            completion_text_for("evo", &app).as_deref(),
            Some("evo_gsmc")
        );

        // Plain free-text file: title is enough (Enter opens it).
        let file = item(
            "evo_gsmc",
            ResultKind::File,
            Action::OpenPath(PathBuf::from("/tmp/projects/evo_gsmc")),
        );
        assert_eq!(
            completion_text_for("evo", &file).as_deref(),
            Some("evo_gsmc")
        );
    }

    #[test]
    fn folder_completion_scopes_under_path() {
        // Regression: Tab on a free-text folder hit must NOT leave a bare name
        // (`test_fyps`) that turns the next query into global free-text search.
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let folder = home.join("test_fyps");
        let hit = item(
            "test_fyps",
            ResultKind::Folder,
            Action::OpenPath(folder.clone()),
        );
        let completed = completion_text_for("test", &hit).expect("folder completion");
        assert!(
            completed.ends_with("test_fyps/") || completed.ends_with("test_fyps"),
            "got {completed}"
        );
        assert!(
            completed.starts_with("~/") || completed.starts_with('/'),
            "folder Tab should produce a path-shaped query, got {completed}"
        );
        // Prefer path-browser form with trailing slash when path is a dir.
        // (is_dir may be false if the path does not exist on this machine —
        // still require path shape above.)
        if folder.is_dir() {
            assert!(
                completed.ends_with('/'),
                "existing folder should end with /, got {completed}"
            );
        }
    }

    #[test]
    fn set_query_soft_scope() {
        let hint = item(
            "glassbox",
            ResultKind::Folder,
            Action::SetQuery("notes in glassbox".into()),
        );
        assert_eq!(
            completion_text_for("notes in gla", &hint).as_deref(),
            Some("notes in glassbox")
        );
    }

    #[test]
    fn tab_on_conversion_keeps_query() {
        // Audit P2: conversion rows are `Copy`, and filling the answer title
        // (`220.462 lb`) destroys the query — which re-parses as a new
        // conversion. Tab must complete to nothing on conversions.
        let answer = item(
            "220.462 lb",
            ResultKind::Conversion,
            Action::Copy("220.462 lb".into()),
        );
        assert_eq!(completion_text_for("100 kg in lb", &answer), None);
        // Define rows are `Copy` too, and filling the article title would
        // destroy the question — Tab keeps the query.
        let def = item(
            "SIMD · Wikipedia",
            ResultKind::Define,
            Action::Copy("Single instruction…".into()),
        );
        assert_eq!(completion_text_for("what does SIMD mean", &def), None);
        // Non-conversion Copy rows (calc answers) still fill the title.
        let calc = item("4", ResultKind::Calc, Action::Copy("4".into()));
        assert_eq!(completion_text_for("2 + 2", &calc).as_deref(), Some("4"));
    }

    #[test]
    fn home_path_completion_preserves_tilde() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let target = home.join("Documents");
        let completed = complete_path_query("~/Doc", &target);
        assert!(completed.starts_with("~/Documents"), "got {completed}");
    }

    #[test]
    fn free_text_folder_prefers_tilde_under_home() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let target = home.join("projects").join("test_fyps");
        let completed = complete_path_query("test", &target);
        assert!(
            completed.starts_with("~/projects/test_fyps"),
            "got {completed}"
        );
        // Trailing slash only when the path is a real directory on disk.
        if target.is_dir() {
            assert!(completed.ends_with('/'), "got {completed}");
        }
    }

    #[test]
    fn search_icon_morphs_with_mode() {
        assert_eq!(search_mode_icon("", false), "system-search-symbolic");
        assert_eq!(search_mode_icon("  ", false), "system-search-symbolic");
        assert_eq!(search_mode_icon("firefox", false), "system-search-symbolic");
        assert_eq!(
            search_mode_icon("tr hola", false),
            "preferences-desktop-locale-symbolic"
        );
        assert_eq!(
            search_mode_icon("translate bonjour", false),
            "preferences-desktop-locale-symbolic"
        );

        // Theme-dependent modes are classified here; the concrete icon name is
        // resolved against the active theme at runtime (headless tests have
        // no display, so only the classifier is asserted).
        assert!(looks_like_calc_query("25 * 4"));
        assert!(looks_like_calc_query("100 lbs in kg"));
        assert!(!looks_like_calc_query("firefox"));
        assert!(chain_is_conversion("100 lbs in kg"));
        assert!(!chain_is_conversion("25 * 4"));
        assert!(crate::providers::calc::currency::looks_like_currency_query(
            "50 eur to usd",
        ));
        assert!(!crate::providers::calc::currency::looks_like_currency_query("100 lbs in kg"));
    }
}

/// Apply an action from the secondary panel (or a keyboard shortcut).
#[allow(clippy::too_many_arguments)]
fn run_secondary_action<F: Fn() + 'static>(
    engine: &Arc<Engine>,
    spec: ActionSpec,
    item: &SearchResult,
    window: &ApplicationWindow,
    search: &Entry,
    session_queries: &Rc<RefCell<VecDeque<String>>>,
    open_settings: &Rc<F>,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    ui_icon_size: &Rc<Cell<i32>>,
    ui_symbolic: &Rc<Cell<bool>>,
    ignore_focus_loss: &Rc<Cell<bool>>,
    open_with_anchor: &gtk::Button,
) {
    let finish = {
        let engine = engine.clone();
        let window = window.clone();
        let search = search.clone();
        let session_queries = session_queries.clone();
        let open_settings = open_settings.clone();
        let results = results.clone();
        let selected = selected.clone();
        let list = list.clone();
        let row_pool = row_pool.clone();
        let empty = empty.clone();
        let footer_action = footer_action.clone();
        let preview = preview.clone();
        let drag_session = drag_session.clone();
        let suppress_select = suppress_select.clone();
        let ui_icon_size = ui_icon_size.clone();
        let ui_symbolic = ui_symbolic.clone();
        let item_id = item.id.clone();
        let item_kind = item.kind;
        let item_title = item.title.clone();
        let ignore_focus_loss = ignore_focus_loss.clone();
        let open_with_anchor = open_with_anchor.clone();
        move |spec: ActionSpec| {
            let outcome = engine.execute(&spec.action);
            match outcome {
                ExecuteOutcome::OpenSettings => {
                    ignore_focus_loss.set(false);
                    open_settings();
                }
                ExecuteOutcome::SetQuery(q) => {
                    ignore_focus_loss.set(false);
                    search.set_text(&q);
                    search.set_position(-1);
                    search.grab_focus_without_selecting();
                }
                ExecuteOutcome::Launched => {
                    ignore_focus_loss.set(false);
                    if should_learn(item_kind, Some(spec.id)) {
                        let final_q = search.text().to_string();
                        let recent: Vec<String> =
                            session_queries.borrow().iter().cloned().collect();
                        engine.learn_typos(&final_q, &recent, &item_id, &item_title);
                        engine.record_usage(&item_id);
                    }
                    window.set_visible(false);
                }
                ExecuteOutcome::Refresh => {
                    ignore_focus_loss.set(false);
                    // Drop the trashed row immediately so the UI feels responsive
                    // even if the on-disk index still lists the path briefly.
                    {
                        let mut rs = results.borrow_mut();
                        // Keep selection on the same item (audit P3): rows are
                        // removed by id but `selected` is positional, so when
                        // the trashed row sat at/before the selection the index
                        // would otherwise name the shifted-in neighbor.
                        let path_id = match &spec.action {
                            Action::TrashPath(p) => Some(format!("path:{}", p.display())),
                            _ => None,
                        };
                        let removed_at = rs
                            .iter()
                            .position(|r| {
                                r.id == item_id || path_id.as_deref() == Some(r.id.as_str())
                            })
                            .unwrap_or(usize::MAX);
                        rs.retain(|r| r.id != item_id && path_id.as_deref() != Some(r.id.as_str()));
                        if removed_at < selected.get() {
                            selected.set(selected.get() - 1);
                        }
                    }
                    rebind_results_from_cache(
                        &list,
                        &row_pool,
                        &empty,
                        &results,
                        &selected,
                        &footer_action,
                        &preview,
                        &drag_session,
                        &suppress_select,
                        ui_icon_size.get(),
                        ui_symbolic.get(),
                    );
                    search.grab_focus_without_selecting();
                }
                ExecuteOutcome::Failed(msg) => {
                    show_action_error(&window, &ignore_focus_loss, &msg);
                    search.grab_focus_without_selecting();
                }
                ExecuteOutcome::OpenWith(path) => {
                    open_with::show_open_with_picker(
                        &open_with_anchor,
                        &window,
                        path,
                        ignore_focus_loss.clone(),
                    );
                }
                ExecuteOutcome::TogglePreview => {
                    ignore_focus_loss.set(false);
                    preview.toggle_user_hidden();
                    // Re-apply current selection so the panel shows again when un-hidden.
                    let sel = selected.get();
                    refresh_preview_at(&results, sel, &preview);
                    search.grab_focus_without_selecting();
                }
            }
        }
    };

    if spec.destructive {
        let title = item.title.clone();
        let message = format!("Move \"{title}\" to Trash?");
        let detail = match &spec.action {
            Action::TrashPath(p) => p.display().to_string(),
            _ => title.clone(),
        };
        let dialog = gtk::AlertDialog::builder()
            .modal(true)
            .message(&message)
            .detail(&detail)
            .buttons(["Cancel", "Move to Trash"])
            .cancel_button(0)
            .default_button(1)
            .build();
        ignore_focus_loss.set(true);
        let ignore_focus_loss = ignore_focus_loss.clone();
        let window = window.clone();
        dialog.choose(Some(&window), None::<&Cancellable>, move |result| {
            ignore_focus_loss.set(false);
            if matches!(result, Ok(1)) {
                finish(spec);
            }
        });
    } else {
        finish(spec);
    }
}

/// Show an action failure without hiding the launcher (audit P2): destructive
/// actions used to fail silently (trash) or hide with no effect (reveal).
/// The focus-loss guard stays up until the dialog closes so the 80 ms
/// auto-hide timer cannot pull the launcher out from under the alert.
fn show_action_error(window: &ApplicationWindow, guard: &Rc<Cell<bool>>, message: &str) {
    guard.set(true);
    let guard = guard.clone();
    gtk::AlertDialog::builder()
        .modal(true)
        .message("Action failed")
        .detail(message)
        .build()
        .choose(Some(window), None::<&Cancellable>, move |_| {
            guard.set(false)
        });
}

/// Re-render the list from the in-memory `results` vec (no re-search).
#[allow(clippy::too_many_arguments)]
fn rebind_results_from_cache(
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    icon_size: i32,
    symbolic_icons: bool,
) {
    if drag_session.is_active() {
        return;
    }
    // Render directly from the borrowed vec (audit P3): the old
    // `results.borrow().clone()` copied all 25 rows per rebind.
    {
        let found = results.borrow();
        let no_hits = found.is_empty();
        let idx = selected.get().min(found.len().saturating_sub(1));
        empty.set_visible(no_hits);
        empty.set_vexpand(no_hits);
        list.set_visible(!no_hits);

        {
            let mut pool = row_pool.borrow_mut();
            if found.is_empty() {
                pool.clear(list);
            } else {
                pool.apply(list, &found, icon_size, symbolic_icons, None);
            }
        }

        selected.set(if found.is_empty() { 0 } else { idx });
    }

    if let Some(row) = row_pool.borrow().row_at(selected.get()).cloned() {
        suppress_select.set(true);
        list.select_row(Some(&row));
        suppress_select.set(false);
        update_footer(results, selected.get(), footer_action);
        let sel = selected.get();
        refresh_preview_at(results, sel, preview);
    } else {
        list.select_row(Option::<&ListBoxRow>::None);
        update_footer(results, 0, footer_action);
        preview.clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn activate_result<F: Fn()>(
    engine: &Engine,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    idx: usize,
    window: &ApplicationWindow,
    search: &Entry,
    session_queries: &Rc<RefCell<VecDeque<String>>>,
    open_settings: &Rc<F>,
    ignore_focus_loss: &Rc<Cell<bool>>,
) {
    let item = results.borrow().get(idx).cloned();
    if let Some(item) = item {
        match engine.execute(&item.action) {
            ExecuteOutcome::OpenSettings => {
                open_settings();
            }
            ExecuteOutcome::SetQuery(q) => {
                // Soft completion: keep launcher open, fill the scoped query.
                search.set_text(&q);
                search.set_position(-1);
                search.grab_focus_without_selecting();
            }
            ExecuteOutcome::Launched => {
                if should_learn(item.kind, None) {
                    let final_q = search.text().to_string();
                    let recent: Vec<String> = session_queries.borrow().iter().cloned().collect();
                    engine.learn_typos(&final_q, &recent, &item.id, &item.title);
                    engine.record_usage(&item.id);
                }
                window.set_visible(false);
            }
            // Primary Enter never produces these; secondary actions handle them.
            ExecuteOutcome::Refresh
            | ExecuteOutcome::OpenWith(_)
            | ExecuteOutcome::TogglePreview => {}
            ExecuteOutcome::Failed(msg) => {
                show_action_error(window, ignore_focus_loss, &msg);
                search.grab_focus_without_selecting();
            }
        }
    }
}

/// Whether acting on a result teaches typo aliases + usage (audit P3): one
/// predicate for primary Enter and the action panel. The panel used to gate
/// on `spec.id` alone, and its `reveal`/`terminal` actions are also offered
/// on Command rows — recording usage for `cmd:` ids that primary Enter never
/// records. Now both paths share the kind gate; the panel additionally
/// requires an opening/launching affordance.
fn should_learn_activation(kind: ResultKind) -> bool {
    !matches!(
        kind,
        ResultKind::Calc
            | ResultKind::Conversion
            | ResultKind::Command
            | ResultKind::Web
            | ResultKind::Define
    )
}

fn should_learn(kind: ResultKind, spec_id: Option<&str>) -> bool {
    if !should_learn_activation(kind) {
        return false;
    }
    match spec_id {
        // Primary Enter runs the row's primary action — always learnable.
        None => true,
        // Panel: opening affordances learn; pure copy actions keep their
        // existing no-learn behavior.
        Some(id) => matches!(id, "open" | "terminal" | "reveal" | "reveal_install"),
    }
}

/// Remember a query fragment for typo reformulation learning (v2).
fn note_session_query(session: &Rc<RefCell<VecDeque<String>>>, q: &str) {
    let q = q.trim().to_lowercase();
    if q.chars().count() < 2 {
        return;
    }
    // Skip pure path/math noise — learning only wants free-text tokens.
    if q.contains('/') || q.contains('~') || q.contains('%') || q.contains('=') {
        return;
    }
    let mut g = session.borrow_mut();
    if g.back().map(|s| s.as_str()) == Some(q.as_str()) {
        return;
    }
    g.push_back(q);
    while g.len() > 12 {
        g.pop_front();
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_body_chrome(
    compact: bool,
    query_empty: bool,
    preview_open: bool,
    body: &GtkBox,
    body_revealer: &gtk::Revealer,
    footer_sep: &gtk::Separator,
    scroll: Option<&ScrolledWindow>,
    window: Option<&ApplicationWindow>,
    shell: Option<&GtkBox>,
    size_anim: Option<&size_anim::SizeTweener>,
) {
    // Compact + idle query → search bar + footer only (no middle body).
    let show_body = !(compact && query_empty);
    let was_shown = body_revealer.reveals_child();
    if std::env::var_os("HARK_LAYOUT_DEBUG").is_some() {
        eprintln!(
            "hark-layout: apply_body_chrome compact={compact} query_empty={query_empty} \
             preview_open={preview_open} was_shown={was_shown} show_body={show_body} \
             shell_req={:?} rev_child_revealed={}",
            shell.map(|s| (s.width_request(), s.height_request())),
            body_revealer.is_child_revealed(),
        );
    }
    footer_sep.set_visible(false);
    if was_shown != show_body {
        // Animated expand/collapse (SlideDown, 150ms) — no 0ms layout snap.
        body_revealer.set_reveal_child(show_body);
        if show_body {
            body.remove_css_class("hark-body-collapsed");
            body.set_vexpand(true);
            body_revealer.set_vexpand(true);
            if let Some(s) = scroll {
                s.set_min_content_height(260);
                s.set_vexpand(true);
            }
        } else {
            body.add_css_class("hark-body-collapsed");
            body.set_vexpand(true);
            body_revealer.set_vexpand(false);
            if let Some(s) = scroll {
                s.set_min_content_height(0);
                s.set_vexpand(false);
            }
        }
    } else {
        // Staying expanded/collapsed: keep stable min but allow natural
        // height to follow content (e.g. 7 rows `res` → 1 row `gemi`).
        // Don't force window resize; just ensure body reflects current mode.
        if show_body {
            body.remove_css_class("hark-body-collapsed");
            if let Some(s) = scroll {
                s.set_min_content_height(260);
            }
        }
    }
    // Locked two-width geometry: the list keeps its full 720 in both states
    // and the panel takes its own 280 + separator when open. Both are set
    // together to same size so no transparent gap (ghost) appears between
    // window and shell, and per-content widths can never "dance".
    let target_w = if preview_open {
        PREVIEW_WINDOW_WIDTH
    } else {
        WINDOW_WIDTH
    };
    let target_h = if show_body {
        EXPANDED_WINDOW_HEIGHT
    } else {
        COMPACT_WINDOW_HEIGHT
    };
    let size_changed = match shell {
        Some(sh) => sh.width_request() != target_w || sh.height_request() != target_h,
        None => false,
    };
    match (window, shell, size_anim) {
        (Some(win), Some(sh), Some(anim)) => anim.glide(win, sh, target_w, target_h),
        (Some(win), Some(sh), None) if size_changed => {
            let pad = SHELL_INSET * 2;
            win.set_size_request(target_w + pad, target_h + pad);
            sh.set_size_request(target_w, target_h);
        }
        _ => {}
    }
    if was_shown != show_body || size_changed {
        body.queue_resize();
        if let Some(sh) = shell {
            sh.queue_resize();
        }
    }
}

/// Sync the search field's trailing icon:
/// - spinner (`process-working-symbolic`, CSS-spun) while async deep/translate jobs run;
/// - otherwise a `×` clear button when text is present;
/// - nothing on an empty idle field.
fn update_search_icons(search: &Entry, async_pending: &Rc<Cell<u32>>) {
    if async_pending.get() > 0 {
        search.set_secondary_icon_name(Some("process-working-symbolic"));
        search.add_css_class("hark-search-busy");
    } else {
        search.remove_css_class("hark-search-busy");
        if search.text().trim().is_empty() {
            search.set_secondary_icon_name(None);
        } else {
            search.set_secondary_icon_name(Some("edit-clear-symbolic"));
        }
    }
}

/// Context-aware leading icon: morph the magnifier into the detected query mode
/// (calculator, conversion, clock, locale/translation, web) — Raycast-style glyph.
///
/// `define_on`: the engine's define gate (enabled + parses) — a disabled
/// define provider must not show the dictionary glyph.
fn search_mode_icon(query: &str, define_on: bool) -> &'static str {
    use crate::providers::translate::{looks_like_translatable_script, strip_translate_prefix};

    let q = query.trim();
    if q.is_empty() {
        return "system-search-symbolic";
    }
    // Explicit definition questions beat every other detector — including
    // forced web, since `wiki X` is answered inline when define is on.
    if define_on {
        return mode_define_icon();
    }
    if crate::providers::web::is_force_web_query(q) {
        return mode_web_icon();
    }
    let lower = q.to_ascii_lowercase();
    let (forced, text) = strip_translate_prefix(q);
    if forced || looks_like_translatable_script(text) {
        return "preferences-desktop-locale-symbolic";
    }
    if matches!(
        lower.as_str(),
        "now" | "time" | "date" | "today" | "tomorrow" | "yesterday" | "utc" | "unix" | "epoch"
    ) {
        return mode_clock_icon();
    }
    if looks_like_calc_query(q) {
        if crate::providers::calc::currency::looks_like_currency_query(q) {
            return mode_currency_icon();
        }
        if chain_is_conversion(q) {
            return mode_convert_icon();
        }
        return mode_calc_icon();
    }
    "system-search-symbolic"
}

fn chain_is_conversion(q: &str) -> bool {
    q.contains(" to ") || q.contains(" in ") || q.contains(" as ") || q.contains("->")
}

// ── Conversion picker wheel ─────────────────────────────────────────────────
// A prediction set binds as a circular queue in rank order. Row 0 is the
// fixed hero card; ↓/↑ and clicks wheel values through it picker-wheel
// style (rotate + directional slide). The queue order is the initial
// engine rank (score descending); rotations preserve that circular order
// so the row directly under the hero is always the next ↓ target —
// fixing the "list doesn't match next card" confusion.

/// A pure multi-target conversion prediction set (the picker surface).
fn section_header_at(rs: &[SearchResult], idx: usize, query_empty: bool) -> Option<&'static str> {
    if rs.is_empty() || idx >= rs.len() {
        return None;
    }
    if query_empty {
        return (idx == 0).then_some("Suggestions");
    }
    let conv = is_conv_set(rs);
    if conv {
        return match idx {
            0 => Some("Calculator"),
            1 => Some("Other Conversions"),
            _ => None,
        };
    }
    // Check if the list has interleaved sections (e.g. App, Folder, App):
    // if so, avoid spamming alternating headers — show one clean "Results"
    // header above row 0. Otherwise show each section's own header cleanly.
    let interleaved = {
        let mut seen = Vec::<&'static str>::new();
        let mut prev: Option<&'static str> = None;
        let mut bounce = false;
        for (i, item) in rs.iter().enumerate() {
            let s = section_title_for(item, i, false);
            if Some(s) != prev {
                if seen.contains(&s) {
                    bounce = true;
                    break;
                }
                seen.push(s);
                prev = Some(s);
            }
        }
        bounce
    };
    if interleaved {
        return (idx == 0).then_some("Results");
    }
    if idx == 0 && crate::providers::define::is_ok_result(&rs[0]) {
        // The bold headword + source subtitle already introduce the article;
        // omit the misleading "Dictionary" eyebrow above Wikipedia summaries.
        return None;
    }
    let cur = section_title_for(&rs[idx], idx, false);
    if idx == 0 {
        Some(cur)
    } else {
        let prev = section_title_for(&rs[idx - 1], idx - 1, false);
        (cur != prev).then_some(cur)
    }
}

fn section_title_for(item: &SearchResult, idx: usize, is_conv: bool) -> &'static str {
    if is_conv {
        return if idx == 0 {
            "Calculator"
        } else {
            "Other Conversions"
        };
    }
    match item.kind {
        ResultKind::Calc | ResultKind::Conversion => "Calculator",
        ResultKind::App => "Applications",
        ResultKind::File | ResultKind::Folder => "Files",
        ResultKind::Command => "Commands",
        ResultKind::Define => "Lookup",
        ResultKind::Web => "Web",
    }
}

fn is_conv_set(rs: &[SearchResult]) -> bool {
    rs.len() > 1 && rs.iter().all(|r| r.conversion.is_some())
}

/// Rank of the target currently inside the card: how many remaining targets
/// outrank it. Kept for diagnostics; wheel navigation no longer uses rank
/// (it is circular), but the value still recovers position in the original
/// sorted order.
fn conv_current_rank(rs: &[SearchResult]) -> usize {
    match rs.first() {
        Some(cur) => rs[1..].iter().filter(|r| r.score > cur.score).count(),
        None => 0,
    }
}

/// Row holding the next (down) / previous (up) target in the circular
/// queue. `rank` is ignored — the wheel is now strictly cyclic so ↓ is
/// always row 1 and ↑ is always the last row; this keeps the visual list
/// in sync with what the next key press will show.
fn conv_nav_row(len: usize, _rank: usize, down: bool) -> usize {
    if len <= 1 {
        0
    } else if down {
        1
    } else {
        len - 1
    }
}

/// Wheel one value into the card: rotate the circular queue so the chosen
/// row becomes the hero. This preserves the original rank order circularly,
/// so the list under the hero always previews the next wheel stops in
/// sequence (cyclic), not a re-sorted best-first list.
fn conv_swap_to_front(rs: &mut [SearchResult], row: usize) {
    if row > 0 && row < rs.len() {
        rs.rotate_left(row);
    }
}

/// Push row `idx` into the preview without cloning the `SearchResult`.
///
/// The old pattern (`results.borrow().first().cloned()` → `update(opt.as_ref())`)
/// cloned title/subtitle/id/action/`PathBuf` per keystroke just to pass `&`.
/// `PreviewPanel::update` clones internally what it retains, so a scoped
/// borrow alive only for the call is sufficient (audit P3 Pass 21).
fn refresh_preview_at(
    results: &Rc<RefCell<Vec<SearchResult>>>,
    idx: usize,
    preview: &Rc<PreviewPanel>,
) {
    let borrowed = results.borrow();
    preview.update(borrowed.get(idx));
}

// Mode icons resolve candidate chains against the active theme at runtime:
// no single name ships everywhere (`convert-symbolic` is breeze-only;
// Adwaita/Papirus have neither it nor a currency glyph).
fn mode_calc_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "accessories-calculator-symbolic",
        "view-refresh-symbolic",
    ])
}

fn mode_convert_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "convert-symbolic",
        "emblem-synchronizing-symbolic",
        "view-refresh-symbolic",
    ])
}

fn mode_currency_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "format-currency-symbolic",
        "convert-symbolic",
        "emblem-synchronizing-symbolic",
        "view-refresh-symbolic",
    ])
}

fn mode_clock_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "clock-symbolic",
        "preferences-system-time-symbolic",
        "view-refresh-symbolic",
    ])
}

fn mode_web_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "web-browser-symbolic",
        "applications-internet-symbolic",
        "applications-internet",
    ])
}

fn mode_define_icon() -> &'static str {
    crate::ui::rows::resolve_icon_name(&[
        "accessories-dictionary-symbolic",
        "accessories-dictionary",
    ])
}

fn looks_like_calc_query(q: &str) -> bool {
    q.bytes().any(|b| b.is_ascii_digit())
        || q.contains('+')
        || q.contains('*')
        || q.contains('/')
        || q.contains('%')
        || q.contains('^')
        || q.contains('=')
        || q.contains(" to ")
        || q.contains(" in ")
        || q.contains(" as ")
        || q.contains("->")
        || q.chars()
            .any(|c| matches!(c, '$' | '€' | '£' | '¥' | '₹' | '₩' | '₽'))
}

#[allow(clippy::too_many_arguments)]
fn refresh_results(
    engine: &Arc<Engine>,
    query: &str,
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    deep_gen: &Rc<Cell<u64>>,
    async_pending: &Rc<Cell<u32>>,
    search_entry: &Entry,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    ui_icon_size: &Rc<Cell<i32>>,
    ui_symbolic: &Rc<Cell<bool>>,
    ui_compact: &Rc<Cell<bool>>,
    body: &GtkBox,
    body_revealer: &gtk::Revealer,
    footer_sep: &gtk::Separator,
    scroll: Option<&ScrolledWindow>,
    prev_query: &Rc<RefCell<String>>,
    empty_delay: &Rc<RefCell<Option<glib::SourceId>>>,
    window: Option<&ApplicationWindow>,
    shell: Option<&GtkBox>,
    size_anim: Option<&size_anim::SizeTweener>,
) {
    // Never rebind rows mid-drag — that would cancel the DnD session.
    if drag_session.is_active() {
        return;
    }
    // Cancel any pending delayed empty from a previous intermediate prefix.
    if let Some(id) = empty_delay.borrow_mut().take() {
        id.remove();
    }
    let icon_size = ui_icon_size.get();
    let symbolic_icons = ui_symbolic.get();
    let compact = ui_compact.get();
    let query_empty = query.trim().is_empty();

    apply_body_chrome(
        compact,
        query_empty,
        preview.is_showing(),
        body,
        body_revealer,
        footer_sep,
        scroll,
        window,
        shell,
        size_anim,
    );

    // Invalidate any in-flight async deep/translate for a previous query.
    let gen = deep_gen.get().wrapping_add(1);
    deep_gen.set(gen);
    // This refresh re-owns the spinner: drop pending tallies from stale jobs
    // (their futures bail on the gen check without decrementing).
    async_pending.set(0);
    update_search_icons(search_entry, async_pending);

    // Compact idle: skip ranking recents — body is hidden anyway.
    let found = if compact && query_empty {
        Vec::new()
    } else {
        engine.search(query)
    };
    let no_hits = found.is_empty();
    let prev_had = !results.borrow().is_empty();

    // Stale-retain: intermediate prefixes like `1` in `win 10` often yield
    // 0 hits for 40-80ms then `10` yields hits. Flashing `No results for "1"`
    // feels jumpy. Keep the previous list visible for EMPTY_STALE_DELAY_MS
    // instead of instantly clearing; only show empty if still empty after delay.
    if no_hits && prev_had && !query_empty && !(compact && query_empty) {
        *prev_query.borrow_mut() = query.to_string();
        empty.set_visible(false);
        empty.set_vexpand(false);
        list.set_visible(true);
        // Keep the old pool/results on screen (stale) while we wait.
        let q2 = query.to_string();
        let engine2 = engine.clone();
        let list2 = list.clone();
        let row_pool2 = row_pool.clone();
        let empty2 = empty.clone();
        let results2 = results.clone();
        let selected2 = selected.clone();
        let footer2 = footer_action.clone();
        let preview2 = preview.clone();
        let search_entry2 = search_entry.clone();
        let empty_delay2 = empty_delay.clone();
        let scroll2 = scroll.cloned();
        let drag2 = drag_session.clone();
        let suppress2 = suppress_select.clone();
        let icon_size2 = icon_size;
        let symb2 = symbolic_icons;
        let id = glib::timeout_add_local(
            std::time::Duration::from_millis(EMPTY_STALE_DELAY_MS),
            move || {
                *empty_delay2.borrow_mut() = None;
                if search_entry2.text().as_str() != q2.as_str() {
                    return glib::ControlFlow::Break;
                }
                if drag2.is_active() {
                    return glib::ControlFlow::Break;
                }
                // Re-search to confirm still empty (user may have typed more).
                let still = if q2.trim().is_empty() {
                    Vec::new()
                } else {
                    engine2.search(&q2)
                };
                if still.is_empty() {
                    empty2.set_markup(&empty_state_markup(&q2));
                    empty2.set_visible(true);
                    empty2.set_vexpand(true);
                    list2.set_visible(false);
                    if let Some(s) = &scroll2 {
                        s.set_visible(false);
                    }
                    row_pool2.borrow_mut().clear(&list2);
                    *results2.borrow_mut() = Vec::new();
                    selected2.set(0);
                    suppress2.set(true);
                    list2.select_row(Option::<&ListBoxRow>::None);
                    suppress2.set(false);
                    update_footer(&results2, 0, &footer2);
                    preview2.clear();
                } else {
                    // Hits appeared (e.g. `10` after `1`); render them.
                    empty2.set_visible(false);
                    empty2.set_vexpand(false);
                    list2.set_visible(true);
                    if let Some(s) = &scroll2 {
                        s.set_visible(true);
                    }
                    row_pool2
                        .borrow_mut()
                        .apply(&list2, &still, icon_size2, symb2, None);
                    *results2.borrow_mut() = still;
                    selected2.set(0);
                    if let Some(row) = row_pool2.borrow().row_at(0).cloned() {
                        suppress2.set(true);
                        list2.select_row(Some(&row));
                        suppress2.set(false);
                        update_footer(&results2, 0, &footer2);
                        refresh_preview_at(&results2, 0, &preview2);
                    }
                }
                glib::ControlFlow::Break
            },
        );
        *empty_delay.borrow_mut() = Some(id);
        // Keep stale list on screen; still allow async translate/deep below
        // to potentially fill in hits before the delay fires.
    } else {
        // In compact idle the empty placeholder is not shown (body hidden).
        let show_empty = no_hits && !(compact && query_empty);
        if show_empty {
            if query_empty {
                empty.set_text("Type to search apps, files, math, or conversions");
            } else {
                empty.set_markup(&empty_state_markup(query));
            }
        }
        empty.set_visible(show_empty);
        empty.set_vexpand(show_empty);
        list.set_visible(!no_hits);
        // A hidden list must not leave the 260px min-content scroll ghost
        // behind the empty state — it made the page taller than any results
        // view and pushed the label off-center.
        if let Some(s) = scroll {
            s.set_visible(!no_hits);
        }

        selected.set(0);
        *prev_query.borrow_mut() = query.to_string();
        {
            let is_empty = found.is_empty();
            // Store before `pool.apply` so its `invalidate_headers()` sees the
            // new results instead of needing a second invalidation pass.
            *results.borrow_mut() = found;
            let rs = results.borrow();
            let mut pool = row_pool.borrow_mut();
            if is_empty {
                pool.clear(list);
            } else {
                pool.apply(list, &rs, icon_size, symbolic_icons, None);
            }
        }

        if let Some(row) = row_pool.borrow().row_at(0).cloned() {
            suppress_select.set(true);
            list.select_row(Some(&row));
            suppress_select.set(false);
            update_footer(results, 0, footer_action);
            refresh_preview_at(results, 0, preview);
        } else {
            list.select_row(Option::<&ListBoxRow>::None);
            update_footer(results, 0, footer_action);
            preview.clear();
        }
    }

    let q = query.to_string();
    if q.trim().is_empty() {
        return;
    }

    // Async translate (network). UI path only did cache/pending — never curl on main.
    // Skipped when define owns the query (explicit question beats auto-detect).
    if engine.should_translate_network(&q) && !engine.define_should_handle(&q) {
        let engine_t = engine.clone();
        let list_t = list.clone();
        let row_pool_t = row_pool.clone();
        let empty_t = empty.clone();
        let results_t = results.clone();
        let selected_t = selected.clone();
        let footer_action_t = footer_action.clone();
        let preview_t = preview.clone();
        let deep_gen_t = deep_gen.clone();
        let search_entry_t = search_entry.clone();
        let drag_session_t = drag_session.clone();
        let suppress_t = suppress_select.clone();
        let icon_size_t = ui_icon_size.clone();
        let symbolic_t = ui_symbolic.clone();
        let async_pending_t = async_pending.clone();
        let q_t = q.clone();
        let gen_t = gen;
        async_pending.set(async_pending.get() + 1);
        update_search_icons(search_entry, async_pending);
        let (tx_t, rx_t) = async_channel::bounded::<Vec<SearchResult>>(1);
        schedule_translate_job(engine_t.clone(), q_t.clone(), gen_t, tx_t);
        glib::spawn_future_local(async move {
            let Ok(hits) = rx_t.recv().await else {
                return;
            };
            if deep_gen_t.get() != gen_t {
                return;
            }
            if search_entry_t.text().as_str() != q_t.as_str() {
                return;
            }
            let pending = async_pending_t.get().saturating_sub(1);
            async_pending_t.set(pending);
            update_search_icons(&search_entry_t, &async_pending_t);
            if hits.is_empty() {
                return;
            }
            apply_translate_hits(
                &hits,
                &list_t,
                &row_pool_t,
                &empty_t,
                &results_t,
                &selected_t,
                &footer_action_t,
                &preview_t,
                &drag_session_t,
                &suppress_t,
                icon_size_t.get(),
                symbolic_t.get(),
            );
        });
    }

    // Async define (network). Same shape as translate: sync path showed a
    // cached hit or a "Defining…" placeholder; the worker fills the answer.
    if engine.should_define_network(&q) {
        let engine_d = engine.clone();
        let list_d = list.clone();
        let row_pool_d = row_pool.clone();
        let empty_d = empty.clone();
        let results_d = results.clone();
        let selected_d = selected.clone();
        let footer_action_d = footer_action.clone();
        let preview_d = preview.clone();
        let deep_gen_d = deep_gen.clone();
        let search_entry_d = search_entry.clone();
        let drag_session_d = drag_session.clone();
        let suppress_d = suppress_select.clone();
        let icon_size_d = ui_icon_size.clone();
        let symbolic_d = ui_symbolic.clone();
        let async_pending_d = async_pending.clone();
        let q_d = q.clone();
        let gen_d = gen;
        async_pending.set(async_pending.get() + 1);
        update_search_icons(search_entry, async_pending);
        let (tx_d, rx_d) = async_channel::bounded::<Vec<SearchResult>>(1);
        schedule_define_job(engine_d.clone(), q_d.clone(), gen_d, tx_d);
        glib::spawn_future_local(async move {
            let Ok(hits) = rx_d.recv().await else {
                return;
            };
            if deep_gen_d.get() != gen_d {
                return;
            }
            if search_entry_d.text().as_str() != q_d.as_str() {
                return;
            }
            let pending = async_pending_d.get().saturating_sub(1);
            async_pending_d.set(pending);
            update_search_icons(&search_entry_d, &async_pending_d);
            if hits.is_empty() {
                return;
            }
            apply_define_hits(
                &hits,
                &list_d,
                &row_pool_d,
                &empty_d,
                &results_d,
                &selected_d,
                &footer_action_d,
                &preview_d,
                &drag_session_d,
                &suppress_d,
                icon_size_d.get(),
                symbolic_d.get(),
            );
        });
    }

    // Borrow only — no full SearchResult vec clone for the deep gate.
    if !engine.should_deep_search(&q, results.borrow().as_slice()) {
        return;
    }

    let engine = engine.clone();
    let list = list.clone();
    let row_pool = row_pool.clone();
    let empty = empty.clone();
    let results = results.clone();
    let selected = selected.clone();
    let footer_action = footer_action.clone();
    let preview = preview.clone();
    let deep_gen = deep_gen.clone();
    let search_entry = search_entry.clone();
    let drag_session = drag_session.clone();
    let suppress_select = suppress_select.clone();
    let ui_icon_size = ui_icon_size.clone();
    let ui_symbolic = ui_symbolic.clone();
    let async_pending = async_pending.clone();

    async_pending.set(async_pending.get() + 1);
    update_search_icons(&search_entry, &async_pending);
    let (tx, rx) = async_channel::bounded::<Vec<SearchResult>>(1);
    schedule_deep_job(engine.clone(), q.clone(), gen, tx);

    glib::spawn_future_local(async move {
        let Ok(deep_hits) = rx.recv().await else {
            return;
        };
        if deep_gen.get() != gen {
            return;
        }
        if search_entry.text().as_str() != q.as_str() {
            return;
        }
        let pending = async_pending.get().saturating_sub(1);
        async_pending.set(pending);
        update_search_icons(&search_entry, &async_pending);
        if deep_hits.is_empty() {
            return;
        }
        apply_deep_hits(
            &deep_hits,
            &list,
            &row_pool,
            &empty,
            &results,
            &selected,
            &footer_action,
            &preview,
            &drag_session,
            &suppress_select,
            ui_icon_size.get(),
            ui_symbolic.get(),
        );
    });
}

/// Single-flight deep walk: coalesce concurrent requests; worker always runs latest.
fn schedule_deep_job(
    engine: Arc<Engine>,
    query: String,
    gen: u64,
    reply: async_channel::Sender<Vec<SearchResult>>,
) {
    #[derive(Clone)]
    struct Job {
        engine: Arc<Engine>,
        query: String,
        #[allow(dead_code)]
        gen: u64,
        reply: async_channel::Sender<Vec<SearchResult>>,
    }
    static LATEST: OnceLock<Mutex<Option<Job>>> = OnceLock::new();
    static BUSY: AtomicBool = AtomicBool::new(false);

    let slot = LATEST.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap() = Some(Job {
        engine,
        query,
        gen,
        reply,
    });

    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    std::thread::spawn(move || loop {
        let job = {
            let mut g = LATEST.get().unwrap().lock().unwrap();
            g.take()
        };
        let Some(job) = job else {
            BUSY.store(false, Ordering::Release);
            if LATEST.get().unwrap().lock().unwrap().is_some()
                && BUSY
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                continue;
            }
            break;
        };
        let hits = job.engine.search_files_deep(&job.query);
        let _ = job.reply.send_blocking(hits);
    });
}

/// Single-flight translate network fetch (latest query wins).
fn schedule_translate_job(
    engine: Arc<Engine>,
    query: String,
    gen: u64,
    reply: async_channel::Sender<Vec<SearchResult>>,
) {
    #[derive(Clone)]
    struct Job {
        engine: Arc<Engine>,
        query: String,
        #[allow(dead_code)]
        gen: u64,
        reply: async_channel::Sender<Vec<SearchResult>>,
    }
    static LATEST: OnceLock<Mutex<Option<Job>>> = OnceLock::new();
    static BUSY: AtomicBool = AtomicBool::new(false);

    let slot = LATEST.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap() = Some(Job {
        engine,
        query,
        gen,
        reply,
    });

    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    std::thread::spawn(move || loop {
        let job = {
            let mut g = LATEST.get().unwrap().lock().unwrap();
            g.take()
        };
        let Some(job) = job else {
            BUSY.store(false, Ordering::Release);
            if LATEST.get().unwrap().lock().unwrap().is_some()
                && BUSY
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
            {
                continue;
            }
            break;
        };
        let hits = job.engine.search_translate_network(&job.query);
        let _ = job.reply.send_blocking(hits);
    });
}

/// Define network fetch: one thread per query, no queue.
///
/// The old single-flight gate serialized fetches, so intermediate prefixes
/// (`define b`, `define bl`, …) head-of-line blocked the final term behind
/// a 0.5s+ fetch each — the 4–5s perceived lag. Stale results are harmless:
/// the async callback drops them via the gen + entry-text checks, so
/// concurrency stays bounded by typing speed (debounced) and each worker
/// exits after one fetch.
fn schedule_define_job(
    engine: Arc<Engine>,
    query: String,
    gen: u64,
    reply: async_channel::Sender<Vec<SearchResult>>,
) {
    let _ = gen;
    std::thread::spawn(move || {
        let hits = engine.search_define_network(&query);
        let _ = reply.send_blocking(hits);
    });
}

/// Truncate `merged` to the result cap without evicting the selected row
/// (audit P3): async merges used to `truncate(25)` blindly, and when deep
/// hits pushed the selection past the cap the fallback `unwrap_or(0)` landed
/// on the hero card — silently changing the displayed conversion value.
/// The selected row is pinned at the tail instead; selection never moves.
fn truncate_keep_selected(merged: &mut Vec<SearchResult>, sel_id: Option<&str>) {
    const CAP: usize = 25;
    if merged.len() <= CAP {
        return;
    }
    if let Some(id) = sel_id {
        if let Some(pos) = merged.iter().position(|r| r.id == id) {
            if pos >= CAP {
                let row = merged.remove(pos);
                merged.truncate(CAP - 1);
                merged.push(row);
                return;
            }
        }
    }
    merged.truncate(CAP);
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod learn_gate_tests {
    use super::{should_learn, should_learn_activation};
    use crate::providers::ResultKind;

    #[test]
    fn primary_and_panel_agree_on_kinds() {
        // Audit P3: the panel must never learn for kinds primary Enter skips
        // (Command rows via reveal/terminal recorded `cmd:` usage).
        for kind in [
            ResultKind::App,
            ResultKind::File,
            ResultKind::Folder,
            ResultKind::Calc,
            ResultKind::Conversion,
            ResultKind::Command,
            ResultKind::Web,
            ResultKind::Define,
        ] {
            assert_eq!(
                should_learn(kind, None),
                should_learn_activation(kind),
                "primary must equal the kind gate"
            );
            // Panel affordances can only narrow, never widen.
            for spec in ["open", "terminal", "reveal", "reveal_install", "copy"] {
                assert!(
                    !should_learn(kind, Some(spec)) || should_learn_activation(kind),
                    "panel learned for a non-learnable kind: {kind:?}/{spec}"
                );
            }
        }
        // The reported hole: Command + reveal/terminal stays silent now.
        assert!(!should_learn(ResultKind::Command, Some("reveal")));
        assert!(!should_learn(ResultKind::Command, Some("terminal")));
        // Learnable kinds still learn through opening affordances.
        assert!(should_learn(ResultKind::File, Some("open")));
        assert!(should_learn(ResultKind::File, Some("reveal")));
        assert!(should_learn(ResultKind::App, Some("terminal")));
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod merge_pin_tests {
    use super::truncate_keep_selected;
    use crate::providers::{Action, ResultKind, SearchResult};

    fn row(id: &str) -> SearchResult {
        SearchResult {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            kind: ResultKind::File,
            score: 0,
            icon: None,
            action: Action::OpenSettings,
            conversion: None,
            matched: None,
        }
    }

    fn capped(n: usize) -> Vec<SearchResult> {
        (0..n).map(|i| row(&format!("r{i}"))).collect()
    }

    #[test]
    fn selected_row_survives_cap_eviction() {
        let mut merged = capped(30);
        truncate_keep_selected(&mut merged, Some("r29"));
        assert_eq!(merged.len(), 25);
        assert!(
            merged.iter().any(|r| r.id == "r29"),
            "selected row must be pinned, got last: {}",
            merged.last().map(|r| r.id.as_str()).unwrap_or("<empty>")
        );
        assert_eq!(merged[24].id, "r29");
    }

    #[test]
    fn selected_row_inside_cap_keeps_order() {
        let mut merged = capped(30);
        truncate_keep_selected(&mut merged, Some("r10"));
        assert_eq!(merged.len(), 25);
        assert_eq!(merged[10].id, "r10");
    }

    #[test]
    fn under_cap_and_missing_selection_truncate_normally() {
        let mut merged = capped(20);
        truncate_keep_selected(&mut merged, Some("r5"));
        assert_eq!(merged.len(), 20);
        let mut merged = capped(30);
        truncate_keep_selected(&mut merged, None);
        assert_eq!(merged.len(), 25);
        assert_eq!(merged[24].id, "r24");
    }
}

#[allow(clippy::too_many_arguments)]
/// Replace pending translate row with network result (success or soft-fail).
fn apply_translate_hits(
    hits: &[SearchResult],
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    icon_size: i32,
    symbolic_icons: bool,
) {
    if drag_session.is_active() || hits.is_empty() {
        return;
    }

    // Take ownership instead of `borrow().clone()` (audit P3): existing rows
    // move into `out`, only id `String`s clone for the dedup set.
    let sel_id = results.borrow().get(selected.get()).map(|r| r.id.clone());
    let mut existing = std::mem::take(&mut *results.borrow_mut());
    existing.retain(|r| !crate::providers::translate::is_pending_result(r));
    let mut out = hits.to_vec();
    let mut seen: std::collections::HashSet<String> = out.iter().map(|r| r.id.clone()).collect();
    for r in existing {
        if seen.insert(r.id.clone()) {
            out.push(r);
        }
    }
    truncate_keep_selected(&mut out, sel_id.as_deref());

    let no_hits = out.is_empty();
    empty.set_visible(no_hits);
    empty.set_vexpand(no_hits);
    list.set_visible(!no_hits);
    {
        let mut pool = row_pool.borrow_mut();
        if out.is_empty() {
            pool.clear(list);
        } else {
            pool.apply(list, &out, icon_size, symbolic_icons, None);
        }
    }
    // Preserve selection by id (was: unconditional reset to 0, same hero
    // landmine as the deep-merge path — audit P3).
    let new_sel = sel_id
        .as_deref()
        .and_then(|id| out.iter().position(|r| r.id == id))
        .unwrap_or(0);
    selected.set(new_sel);
    *results.borrow_mut() = out;
    list.invalidate_headers();

    if let Some(row) = row_pool.borrow().row_at(new_sel).cloned() {
        suppress_select.set(true);
        list.select_row(Some(&row));
        suppress_select.set(false);
        update_footer(results, new_sel, footer_action);
        refresh_preview_at(results, new_sel, preview);
    } else {
        list.select_row(Option::<&ListBoxRow>::None);
        update_footer(results, 0, footer_action);
        preview.clear();
    }
}

/// Replace pending define row with network result (answer or web-search miss).
#[allow(clippy::too_many_arguments)]
fn apply_define_hits(
    hits: &[SearchResult],
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    icon_size: i32,
    symbolic_icons: bool,
) {
    if drag_session.is_active() || hits.is_empty() {
        return;
    }

    // Same ownership move as the translate path: existing rows move into
    // `out`, only id `String`s clone for the dedup set.
    let sel_id = results.borrow().get(selected.get()).map(|r| r.id.clone());
    let mut existing = std::mem::take(&mut *results.borrow_mut());
    existing.retain(|r| !crate::providers::define::is_pending_result(r));
    let mut out = hits.to_vec();
    let mut seen: std::collections::HashSet<String> = out.iter().map(|r| r.id.clone()).collect();
    for r in existing {
        if seen.insert(r.id.clone()) {
            out.push(r);
        }
    }
    truncate_keep_selected(&mut out, sel_id.as_deref());

    let no_hits = out.is_empty();
    empty.set_visible(no_hits);
    empty.set_vexpand(no_hits);
    list.set_visible(!no_hits);
    {
        let mut pool = row_pool.borrow_mut();
        if out.is_empty() {
            pool.clear(list);
        } else {
            pool.apply(list, &out, icon_size, symbolic_icons, None);
        }
    }
    // Preserve selection by id (same hero landmine as the translate path).
    let new_sel = sel_id
        .as_deref()
        .and_then(|id| out.iter().position(|r| r.id == id))
        .unwrap_or(0);
    selected.set(new_sel);
    *results.borrow_mut() = out;
    list.invalidate_headers();

    if let Some(row) = row_pool.borrow().row_at(new_sel).cloned() {
        suppress_select.set(true);
        list.select_row(Some(&row));
        suppress_select.set(false);
        update_footer(results, new_sel, footer_action);
        refresh_preview_at(results, new_sel, preview);
    } else {
        list.select_row(Option::<&ListBoxRow>::None);
        update_footer(results, 0, footer_action);
        preview.clear();
    }
}

/// Merge async deep file hits into the current result list without clobbering
/// selection when the user has already moved.
#[allow(clippy::too_many_arguments)]
fn apply_deep_hits(
    deep_hits: &[SearchResult],
    list: &ListBox,
    row_pool: &Rc<RefCell<ResultRowPool>>,
    empty: &Label,
    results: &Rc<RefCell<Vec<SearchResult>>>,
    selected: &Rc<Cell<usize>>,
    footer_action: &FooterPrimary,
    preview: &Rc<PreviewPanel>,
    drag_session: &DragSession,
    suppress_select: &Rc<Cell<bool>>,
    icon_size: i32,
    symbolic_icons: bool,
) {
    if drag_session.is_active() {
        return;
    }

    let prev_id = results.borrow().get(selected.get()).map(|r| r.id.clone());

    // Take ownership instead of `borrow().clone()` (audit P3): existing rows
    // move, only id `String`s clone for the dedup set. Restored untouched
    // when nothing new arrives.
    let mut merged = std::mem::take(&mut *results.borrow_mut());
    let mut seen: std::collections::HashSet<String> = merged.iter().map(|r| r.id.clone()).collect();
    let mut added = 0usize;
    for r in deep_hits {
        if seen.insert(r.id.clone()) {
            merged.push(r.clone());
            added += 1;
        }
    }
    if added == 0 {
        *results.borrow_mut() = merged;
        return;
    }

    merged.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| kind_rank_ui(a.kind).cmp(&kind_rank_ui(b.kind)))
            .then_with(|| a.title.cmp(&b.title))
    });
    truncate_keep_selected(&mut merged, prev_id.as_deref());

    let no_hits = merged.is_empty();
    let new_sel = prev_id
        .and_then(|id| merged.iter().position(|r| r.id == id))
        .unwrap_or(0);
    empty.set_visible(no_hits);
    empty.set_vexpand(no_hits);
    list.set_visible(!no_hits);
    {
        let mut pool = row_pool.borrow_mut();
        if merged.is_empty() {
            pool.clear(list);
        } else {
            pool.apply(list, &merged, icon_size, symbolic_icons, None);
        }
    }

    selected.set(new_sel);
    *results.borrow_mut() = merged;

    if let Some(row) = row_pool.borrow().row_at(new_sel).cloned() {
        suppress_select.set(true);
        list.select_row(Some(&row));
        suppress_select.set(false);
        update_footer(results, new_sel, footer_action);
        refresh_preview_at(results, new_sel, preview);
    } else {
        list.select_row(Option::<&ListBoxRow>::None);
        update_footer(results, 0, footer_action);
        preview.clear();
    }
}

/// Polished zero-hit state: centered, icon + title + hint.
/// Keep hint tied to real syntax (`in <folder>`, `*.ext` globs).
fn empty_state_markup(query: &str) -> String {
    format!(
        "<span font_size=\"28000\" alpha=\"38%\">⌕</span>\n<span font_weight=\"600\" size=\"11000\">No results for “{}”</span>\n<span alpha=\"68%\" size=\"9000\">Try <tt>name in folder</tt> to scope • <tt>*.ext</tt> for globs • check spelling</span>",
        glib::markup_escape_text(query.trim())
    )
}

/// Scroll the highlighted result into the list viewport.
///
/// Arrow-key navigation keeps focus on the search entry (so typing continues
/// uninterrupted). GTK only auto-scrolls ListBox selection when the row has
/// focus, so we drive the surrounding Viewport's adjustment ourselves.
///
/// `dir` is the last arrow direction (+1 down / -1 up / 0 other). In the
/// direction of travel we keep a one-row lookahead so the next item peeks
/// into view before the selection reaches the edge — without nudging on
/// the opposite edge (which made upward navigation feel drifty).
/// `dir != 0` glides to the target (see `scroll_anim`); `dir == 0` snaps
/// (query rebuilds / reorders — content changed, nothing to animate from).
// `allocation()` deprecated since GTK 4.12 with no direct replacement for
// reading child coordinates outside snapshot/rendering — still the right tool.
#[allow(deprecated)]
fn ensure_row_visible(row: &ListBoxRow, dir: i32, anim: &scroll_anim::ScrollTweener) {
    let Some(viewport) = row
        .ancestor(Viewport::static_type())
        .and_then(|w| w.downcast::<Viewport>().ok())
    else {
        return;
    };
    let alloc = row.allocation();
    if alloc.height() <= 0 {
        // Not laid out yet — fall back to GTK's own scroll. Any in-flight
        // glide targets the *previous* list's offsets, so stop it first.
        anim.cancel();
        viewport.scroll_to(row, None);
        return;
    }

    let adj = match viewport.vadjustment() {
        Some(adj) => adj,
        None => {
            anim.cancel();
            viewport.scroll_to(row, None);
            return;
        }
    };
    let top = alloc.y() as f64 - adj.value(); // row top in viewport space
    let bottom = top + alloc.height() as f64;
    let page = adj.page_size();
    let peek = (alloc.height() as f64).min(120.0);

    let mut value = adj.value();
    if bottom > page {
        // Row below the fold; travelling down also reveals the next row.
        value += bottom - page + if dir > 0 { peek } else { 0.0 };
    } else if top < 0.0 {
        // Row above the fold; travelling up also reveals the previous row.
        value += top - if dir < 0 { peek } else { 0.0 };
    }
    let value = value.clamp(adj.lower(), (adj.upper() - page).max(adj.lower()));
    if dir == 0 {
        // Rebuild/reorder: content changed — snap and cancel any in-flight glide.
        anim.snap(&adj, value);
    } else {
        // Keyboard travel: glide, retargeting from the current offset if a
        // glide is already running (chained hops read as one motion).
        anim.glide(&viewport, &adj, value);
    }
}

fn kind_rank_ui(k: ResultKind) -> u8 {
    match k {
        ResultKind::Calc | ResultKind::Conversion => 0,
        ResultKind::Define => 1,
        ResultKind::Command => 2,
        ResultKind::App => 3,
        ResultKind::Folder => 4,
        ResultKind::File => 5,
        ResultKind::Web => 6,
    }
}

fn setup_window_chrome(window: &ApplicationWindow) {
    // Fallback toplevel geometry (non-layer-shell / X11). These also apply as
    // sane defaults before layer-shell takes over the surface.
    let outer_w = WINDOW_WIDTH + SHELL_INSET * 2;
    window.set_title(Some("Hark"));
    window.set_resizable(false);
    window.set_decorated(false);
    window.set_default_size(outer_w, -1);
    window.set_size_request(outer_w, -1);

    #[cfg(feature = "layer-shell")]
    {
        use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
        if gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            // W3: real shows set Exclusive at show time (`show_impl` /
            // `promote`); the ghost warm-up maps this surface with `None` so
            // it can never steal keyboard focus while invisible.
            window.set_keyboard_mode(KeyboardMode::None);
            window.set_anchor(Edge::Top, false);
            window.set_anchor(Edge::Bottom, false);
            window.set_anchor(Edge::Left, false);
            window.set_anchor(Edge::Right, false);
            window.set_margin(Edge::Top, 0);
            window.set_margin(Edge::Bottom, 0);
            window.set_margin(Edge::Left, 0);
            window.set_margin(Edge::Right, 0);
            window.set_namespace(Some("hark"));
            return;
        }
    }

    window.set_modal(true);
}

/// Layer-shell keyboard grab for a real show (no-op elsewhere/X11). The ghost
/// warm-up and any non-layer window stay `None`/untouched.
fn set_keyboard_mode_exclusive(window: &ApplicationWindow) {
    #[cfg(feature = "layer-shell")]
    {
        use gtk4_layer_shell::{KeyboardMode, LayerShell};
        if gtk4_layer_shell::is_supported() && window.is_layer_window() {
            window.set_keyboard_mode(KeyboardMode::Exclusive);
        }
    }
    #[cfg(not(feature = "layer-shell"))]
    {
        let _ = window;
    }
}

/// Keyboard mode for the invisible ghost: the surface must never take focus
/// (`dnd.rs` still flips modes itself during drags, unchanged).
fn set_keyboard_mode_none(window: &ApplicationWindow) {
    #[cfg(feature = "layer-shell")]
    {
        use gtk4_layer_shell::{KeyboardMode, LayerShell};
        if gtk4_layer_shell::is_supported() && window.is_layer_window() {
            window.set_keyboard_mode(KeyboardMode::None);
        }
    }
    #[cfg(not(feature = "layer-shell"))]
    {
        let _ = window;
    }
}

fn center_on_active_monitor(window: &ApplicationWindow) {
    #[cfg(feature = "layer-shell")]
    {
        use gtk4_layer_shell::{Edge, LayerShell};
        if gtk4_layer_shell::is_supported() {
            // Prefer the monitor under the *pointer*, not the focused window's
            // monitor. Keyboard-only focus can lag the cursor on multi-monitor
            // setups (window on laptop, pointer on external).
            let (gdk_mon, geom_height) = match hypr_pointer_monitor() {
                Some(info) => (gdk_monitor_for_hypr(&info), Some(info.geom.height)),
                // Non-Hyprland layer-shell compositors (Sway, River, Wayfire)
                // have no hyprctl — fall back to GDK monitor geometry.
                None => (gdk_pointer_monitor(), None),
            };
            let top = geom_height.map(|h| h / 5).unwrap_or(80).max(80);
            if let Some(gdk_mon) = gdk_mon {
                window.set_monitor(Some(&gdk_mon));
            }
            window.set_anchor(Edge::Top, true);
            window.set_anchor(Edge::Left, false);
            window.set_anchor(Edge::Right, false);
            window.set_anchor(Edge::Bottom, false);
            window.set_margin(Edge::Top, top);
            return;
        }
    }

    // Non-layer-shell toplevel (X11 / GNOME Wayland): GTK4 has no client-side
    // positioning API — `present()` (called by the caller) delegates placement
    // to the WM, which centers new toplevels by default.
    let _ = window;
}

/// GDK monitor under the pointer — used for non-Hyprland compositors where the
/// Hyprland layerrule subprocess path is unavailable (Sway, River, Wayfire).
#[cfg(feature = "layer-shell")]
fn gdk_pointer_monitor() -> Option<gtk::gdk::Monitor> {
    use gtk::gdk::prelude::*;
    let display = gtk::gdk::Display::default()?;
    let device = display.default_seat()?.pointer()?;
    // The surface under the pointer sits on the monitor the pointer is on.
    let (surface, _, _) = device.surface_at_position();
    if let Some(surface) = surface {
        display.monitor_at_surface(&surface)
    } else {
        let m = display.monitors();
        m.item(0)
            .and_then(|i| i.downcast::<gtk::gdk::Monitor>().ok())
    }
}

#[cfg(feature = "layer-shell")]
#[derive(Clone, Copy, Debug)]
struct HyprMonitorGeom {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[cfg(feature = "layer-shell")]
#[derive(Clone, Debug)]
struct HyprMonitorInfo {
    name: String,
    geom: HyprMonitorGeom,
    focused: bool,
}

/// Monitor that contains the pointer (fallback: Hyprland focused / first).
#[cfg(feature = "layer-shell")]
fn hypr_pointer_monitor() -> Option<HyprMonitorInfo> {
    let mons = fetch_hypr_monitors()?;
    // Single-monitor fast-path: 0 subprocess spawns on the toggle path.
    if let Some(single) = mons.first() {
        if mons.len() == 1 {
            return Some(single.clone());
        }
    }
    // Multi-monitor: one fast `cursorpos -j` against the cached topology.
    if let Some((cx, cy)) = hypr_cursor_pos() {
        if let Some(mon) = mons.iter().find(|m| {
            let g = &m.geom;
            cx >= g.x && cy >= g.y && cx < g.x + g.width && cy < g.y + g.height
        }) {
            return Some(mon.clone());
        }
    }
    focused_or_first(&mons)
}

/// Refresh `.desktop` entries off the GTK main thread, throttled so rapid
/// hotkey toggles never pile up redundant directory scans.
fn spawn_reload_apps_throttled(engine: &Arc<Engine>) {
    const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    static LAST_RUN: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();

    let last = LAST_RUN.get_or_init(|| Mutex::new(None));
    if let Some(at) = *last.lock().unwrap_or_else(|p| p.into_inner()) {
        if at.elapsed() < MIN_INTERVAL {
            return;
        }
    }
    if IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    *last.lock().unwrap_or_else(|p| p.into_inner()) = Some(std::time::Instant::now());
    let engine = engine.clone();
    std::thread::spawn(move || {
        engine.reload_apps();
        IN_FLIGHT.store(false, Ordering::Release);
    });
}

/// Cached Hyprland monitor topology (30s TTL; stale cache refreshes off-thread
/// so the hotkey presentation path never blocks on `hyprctl monitors -j`).
#[cfg(feature = "layer-shell")]
fn fetch_hypr_monitors() -> Option<Vec<HyprMonitorInfo>> {
    const TTL: Duration = Duration::from_secs(30);
    type TopologyCache = OnceLock<Mutex<Option<(Instant, Vec<HyprMonitorInfo>)>>>;
    static CACHE: TopologyCache = OnceLock::new();
    static REFRESHING: AtomicBool = AtomicBool::new(false);
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let cached = {
        let g = cache.lock().unwrap_or_else(|p| p.into_inner());
        g.clone()
    };
    if let Some((at, mons)) = cached {
        if at.elapsed() >= TTL
            && REFRESHING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            std::thread::spawn(move || {
                if let Some(fresh) = query_hypr_monitors() {
                    if let Some(c) = CACHE.get() {
                        *c.lock().unwrap_or_else(|p| p.into_inner()) =
                            Some((Instant::now(), fresh));
                    }
                }
                REFRESHING.store(false, Ordering::Release);
            });
        }
        if !mons.is_empty() {
            return Some(mons);
        }
    }

    let mons = query_hypr_monitors()?;
    *cache.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), mons.clone()));
    Some(mons)
}

#[cfg(feature = "layer-shell")]
fn query_hypr_monitors() -> Option<Vec<HyprMonitorInfo>> {
    #[cfg(unix)]
    let raw = crate::hypr_ipc("j/monitors");
    #[cfg(not(unix))]
    let raw: Option<String> = None;

    let v: serde_json::Value = match raw {
        Some(s) => serde_json::from_str(&s).ok()?,
        None => {
            let mon_out = std::process::Command::new("hyprctl")
                .args(["monitors", "-j"])
                .output()
                .ok()?;
            if !mon_out.status.success() {
                return None;
            }
            serde_json::from_slice(&mon_out.stdout).ok()?
        }
    };
    let arr = v.as_array()?;

    let mons: Vec<HyprMonitorInfo> = arr
        .iter()
        .filter_map(|m| {
            Some(HyprMonitorInfo {
                name: m.get("name")?.as_str()?.to_string(),
                geom: HyprMonitorGeom {
                    x: m.get("x")?.as_i64()? as i32,
                    y: m.get("y")?.as_i64()? as i32,
                    width: m.get("width")?.as_i64()? as i32,
                    height: m.get("height")?.as_i64()? as i32,
                },
                focused: m.get("focused").and_then(|f| f.as_bool()) == Some(true),
            })
        })
        .collect();
    (!mons.is_empty()).then_some(mons)
}

#[cfg(feature = "layer-shell")]
fn focused_or_first(mons: &[HyprMonitorInfo]) -> Option<HyprMonitorInfo> {
    mons.iter()
        .find(|m| m.focused)
        .or_else(|| mons.first())
        .cloned()
}

#[cfg(feature = "layer-shell")]
fn hypr_cursor_pos() -> Option<(i32, i32)> {
    let parse_json = |s: &str| -> Option<(i32, i32)> {
        let v: serde_json::Value = serde_json::from_str(s).ok()?;
        Some((
            v.get("x").and_then(|n| n.as_i64())? as i32,
            v.get("y").and_then(|n| n.as_i64())? as i32,
        ))
    };
    #[cfg(unix)]
    if let Some(resp) = crate::hypr_ipc("j/cursorpos") {
        if let Some(pos) = parse_json(&resp) {
            return Some(pos);
        }
    }
    let out = std::process::Command::new("hyprctl")
        .args(["cursorpos", "-j"])
        .output()
        .ok()?;
    if out.status.success() {
        if let Some(pos) = parse_json(&String::from_utf8_lossy(&out.stdout)) {
            return Some(pos);
        }
    }
    // Plain "x, y" fallback
    let out = std::process::Command::new("hyprctl")
        .args(["cursorpos"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut parts = s.split([',', ' ']).filter(|p| !p.is_empty());
    let x: i32 = parts.next()?.trim().parse().ok()?;
    let y: i32 = parts.next()?.trim().parse().ok()?;
    Some((x, y))
}

/// Map a Hyprland output to a GDK monitor so layer-shell can pin the surface.
#[cfg(feature = "layer-shell")]
fn gdk_monitor_for_hypr(info: &HyprMonitorInfo) -> Option<gtk::gdk::Monitor> {
    let display = gtk::gdk::Display::default()?;
    let monitors = display.monitors();
    let n = monitors.n_items();
    let g = &info.geom;

    let mon_at = |i: u32| -> Option<gtk::gdk::Monitor> {
        monitors.item(i)?.downcast::<gtk::gdk::Monitor>().ok()
    };

    // 1) Connector name match (e.g. "HDMI-A-1", "eDP-2")
    for i in 0..n {
        if let Some(mon) = mon_at(i) {
            if mon.connector().is_some_and(|c| c.as_str() == info.name) {
                return Some(mon);
            }
        }
    }

    // 2) Geometry match (layout coordinates)
    for i in 0..n {
        if let Some(mon) = mon_at(i) {
            let rect = mon.geometry();
            if rect.x() == g.x
                && rect.y() == g.y
                && rect.width() == g.width
                && rect.height() == g.height
            {
                return Some(mon);
            }
        }
    }

    // 3) Point containment of monitor origin (scale-factor edge cases)
    for i in 0..n {
        if let Some(mon) = mon_at(i) {
            let rect = mon.geometry();
            if g.x >= rect.x()
                && g.y >= rect.y()
                && g.x < rect.x() + rect.width()
                && g.y < rect.y() + rect.height()
            {
                return Some(mon);
            }
        }
    }

    None
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod ghost_warmup_tests {
    use super::{ghost_warmup_allowed, next, Vis, VisAction, VisEvent};

    /// Fold a sequence of events through the machine (only the action stream
    /// matters for behavior assertions).
    fn seq(events: &[VisEvent]) -> (Vis, Vec<VisAction>) {
        let mut state = Vis::Hidden;
        let mut actions = Vec::new();
        for &e in events {
            let (s, a) = next(state, e);
            state = s;
            actions.push(a);
        }
        (state, actions)
    }

    #[test]
    fn press_toggles_between_hidden_and_shown() {
        let (state, actions) = seq(&[VisEvent::Press]);
        assert_eq!(
            (state, actions.as_slice()),
            (Vis::Shown, &[VisAction::Show][..])
        );
        let (state, actions) = seq(&[VisEvent::Press, VisEvent::Press]);
        assert_eq!(
            (state, actions.as_slice()),
            (Vis::Hidden, &[VisAction::Show, VisAction::Hide][..])
        );
    }

    #[test]
    fn press_during_warm_promotes_and_never_hides() {
        let (state, actions) = seq(&[VisEvent::WarmDue, VisEvent::Press]);
        assert_eq!(state, Vis::Shown);
        assert_eq!(actions, vec![VisAction::StartWarm, VisAction::Promote]);
        // The settle timer arriving late must not unmap a promoted window.
        assert_eq!(
            next(state, VisEvent::WarmElapsed),
            (Vis::Shown, VisAction::None)
        );
    }

    #[test]
    fn press_before_warm_skips_the_stale_idle_timer() {
        let (state, actions) = seq(&[VisEvent::Press, VisEvent::WarmDue]);
        assert_eq!(state, Vis::Shown);
        assert_eq!(actions, vec![VisAction::Show, VisAction::None]);
    }

    #[test]
    fn rapid_press_hide_during_promote_keeps_toggle_semantics() {
        let (state, actions) = seq(&[
            VisEvent::WarmDue,
            VisEvent::Press,       // promote, not hide
            VisEvent::Press,       // real hide
            VisEvent::WarmElapsed, // stale settle timer
        ]);
        assert_eq!(state, Vis::Hidden);
        assert_eq!(
            actions,
            vec![
                VisAction::StartWarm,
                VisAction::Promote,
                VisAction::Hide,
                // Stale settle timer after a real hide: no second unmap.
                VisAction::None,
            ]
        );
    }

    #[test]
    fn warm_elapsed_finishes_only_while_warming() {
        assert_eq!(
            next(Vis::Warming, VisEvent::WarmElapsed),
            (Vis::Hidden, VisAction::FinishWarm)
        );
        assert_eq!(
            next(Vis::Hidden, VisEvent::WarmElapsed),
            (Vis::Hidden, VisAction::None)
        );
        assert_eq!(
            next(Vis::Shown, VisEvent::WarmElapsed),
            (Vis::Shown, VisAction::None)
        );
    }

    #[test]
    fn warm_due_is_idempotent_while_warming_or_shown() {
        assert_eq!(
            next(Vis::Warming, VisEvent::WarmDue),
            (Vis::Warming, VisAction::None)
        );
        assert_eq!(
            next(Vis::Shown, VisEvent::WarmDue),
            (Vis::Shown, VisAction::None)
        );
    }

    #[test]
    fn direct_show_promotes_a_warming_ghost() {
        assert_eq!(
            next(Vis::Hidden, VisEvent::Show),
            (Vis::Shown, VisAction::Show)
        );
        assert_eq!(
            next(Vis::Warming, VisEvent::Show),
            (Vis::Shown, VisAction::Promote)
        );
        // Idempotent when already shown.
        assert_eq!(
            next(Vis::Shown, VisEvent::Show),
            (Vis::Shown, VisAction::None)
        );
    }

    #[test]
    fn hide_during_warm_cleans_the_ghost_up() {
        assert_eq!(
            next(Vis::Warming, VisEvent::Hide),
            (Vis::Hidden, VisAction::FinishWarm)
        );
        assert_eq!(
            next(Vis::Shown, VisEvent::Hide),
            (Vis::Hidden, VisAction::Hide)
        );
        assert_eq!(
            next(Vis::Hidden, VisEvent::Hide),
            (Vis::Hidden, VisAction::None)
        );
    }

    #[test]
    fn env_kill_switch_overrides_config() {
        assert!(ghost_warmup_allowed(true, None));
        assert!(ghost_warmup_allowed(true, Some("")));
        assert!(ghost_warmup_allowed(true, Some("0")));
        assert!(ghost_warmup_allowed(true, Some("false")));
        assert!(ghost_warmup_allowed(true, Some("FALSE")));
        assert!(!ghost_warmup_allowed(true, Some("1")));
        assert!(!ghost_warmup_allowed(true, Some("yes")));
        assert!(!ghost_warmup_allowed(false, None));
        // Config off wins even without the env override.
        assert!(!ghost_warmup_allowed(false, Some("0")));
    }
}
