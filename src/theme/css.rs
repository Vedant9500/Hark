use super::{sanitize_hex, Theme};

/// Expand a sanitized hex colour to its 6-digit RGB form.
///
/// `sanitize_hex` accepts `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa`; the alpha
/// nibble/byte (when present) is dropped because callers take alpha as a
/// separate parameter. Anything unexpected falls back to the dark-shell
/// default components.
fn rgb_bytes(hex: &str) -> (u8, u8, u8) {
    let h = sanitize_hex(hex);
    let h = h.trim_start_matches('#');
    // Sanitized output is ASCII hex, so byte indexing is always at a char
    // boundary. Previous version collected `Vec<char>` + `format!` per call
    // (~15 allocs per `render`); this parses in place with zero allocation.
    let b = h.as_bytes();
    match b.len() {
        3 | 4 => {
            // Shorthand: duplicate each nibble (`#fff` → `ffffff`).
            // `d * 17` == `0xdd` for a hex nibble d (0xF → 255).
            (
                hex_nibble(b[0]) * 17,
                hex_nibble(b[1]) * 17,
                hex_nibble(b[2]) * 17,
            )
        }
        6 | 8 => {
            let r = u8::from_str_radix(&h[0..2], 16).unwrap_or(26);
            let g = u8::from_str_radix(&h[2..4], 16).unwrap_or(27);
            let bl = u8::from_str_radix(&h[4..6], 16).unwrap_or(38);
            (r, g, bl)
        }
        _ => (26, 27, 38),
    }
}

#[inline]
fn hex_nibble(b: u8) -> u8 {
    (b as char).to_digit(16).unwrap_or(0) as u8
}

pub fn is_light_theme(hex: &str) -> bool {
    // scheme.json values are external input — sanitize before byte slicing.
    let (r, g, b) = rgb_bytes(hex);
    let lum = 0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32;
    lum > 128.0
}

fn rgba(hex: &str, alpha: f32) -> String {
    // scheme.json values are external input — sanitize before byte slicing.
    let (r, g, b) = rgb_bytes(hex);
    format!("rgba({r}, {g}, {b}, {alpha})")
}

/// Shell fill with Hark's local frost applied.
///
/// Hyprland's layer rules only expose blur on/off; the blur radius
/// (`decoration:blur:size`/`passes`) is compositor-global. Frost is therefore
/// Hark's own readability control: blend the shell toward the elevated
/// `surface_container_high` tone and raise its alpha at the same time, veiling
/// the blurred backdrop without touching desktop-wide blur settings.
fn frosted_shell(theme: &Theme, base: f32, frost: f32) -> String {
    if !frost.is_finite() {
        return rgba(&theme.surface_container, base);
    }
    let frost = frost.clamp(0.0, 1.0);
    // Opaque shells have no backdrop left to veil; keep the exact system
    // fallback colour rather than tinting it toward the elevated tone.
    if frost <= 0.0 || base >= 0.995 {
        return rgba(&theme.surface_container, base);
    }

    let (r1, g1, b1) = rgb_bytes(&theme.surface_container);
    let (r2, g2, b2) = rgb_bytes(&theme.surface_container_high);
    let mix = |a: u8, b: u8| -> u8 {
        (a as f32 + (b as f32 - a as f32) * frost)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    // `base` and `frost` are independent alpha layers over the backdrop.
    let alpha = 1.0 - (1.0 - base) * (1.0 - frost);
    format!(
        "rgba({}, {}, {}, {alpha})",
        mix(r1, r2),
        mix(g1, g2),
        mix(b1, b2)
    )
}

pub fn render(theme: &Theme, ui: &crate::config::UiThemeConfig) -> String {
    render_with_opacity(theme, ui, ui.opacity)
}

/// Render with an explicit shell alpha.
///
/// `ThemeManager` passes the *effective* opacity here: a desktop with
/// transparency or blur switched off forces the card opaque even though the
/// user's saved slider value is lower.
pub fn render_with_opacity(
    theme: &Theme,
    ui: &crate::config::UiThemeConfig,
    opacity: f32,
) -> String {
    // `clamp` passes NaN through (all comparisons false), which would emit
    // `NaNpx` / `rgba(..., NaN)` — invalid CSS that GTK drops. JSON cannot
    // express NaN, but guard anyway so a corrupt in-memory value degrades to
    // defaults instead of an unstyled panel.
    let base = if opacity.is_finite() {
        opacity.clamp(0.40, 1.0)
    } else {
        0.85
    };
    // `ui.accent` is external input (config file / settings): sanitize on the
    // render path too, not just in `UiThemeConfig::sanitize`. The raw value
    // is interpolated directly into `caret-color` / badge rules, so an
    // unsanitized override would be a CSS-injection sink if any caller ever
    // skips the store sanitize step. Store path already restricts to
    // `#rrggbb|None`; this keeps the `pub` API safe by construction.
    let primary_raw = ui
        .accent
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(theme.primary.as_str());
    let primary = sanitize_hex(primary_raw);
    let scale = if ui.font_scale.is_finite() {
        ui.font_scale.clamp(0.85, 1.30)
    } else {
        1.0
    };
    let radius = ui.radius.clamp(8, 28);
    // Tinycast-style rounded list rows (10px at default 22px shell radius).
    let row_radius = 10u32.min(radius.saturating_sub(4).max(6));
    let icon_size = ui.icon_size.clamp(18, 36);
    // Snap to standard desktop icon sizes so Papirus/Adwaita/Breeze render
    // crisp native bitmaps at 1× instead of rescaling (e.g. 26→24).
    let icon_px = match icon_size {
        0..=20 => 18,
        21..=23 => 22,
        24..=27 => 24,
        _ => 32,
    };

    let is_light = is_light_theme(&theme.surface_container);
    // 3D floating glass panel: single 1px directional lit rim + soft blurred
    // inner bevel (no sharp `inset 0 1px 0 0` second line beneath the border)
    // + rounded outer drop shadow inside the `SHELL_INSET` transparent apron.
    // Shadow alpha stays ≤0.36 so Hyprland's `ignore_alpha` (≥0.38 even at
    // 0.40 opacity) never blurs the shadow into a square halo.
    let (border, border_soft, shell_border_colors, shell_sheen, shell_shadow) = if is_light {
        (
            rgba(&theme.outline_variant, 0.22),
            "rgba(0, 0, 0, 0.08)".to_string(),
            "rgba(255, 255, 255, 0.85) rgba(0, 0, 0, 0.10) rgba(0, 0, 0, 0.18) rgba(0, 0, 0, 0.10)".to_string(),
            "linear-gradient(to bottom, rgba(255, 255, 255, 0.22) 0%, rgba(255, 255, 255, 0.06) 16%, rgba(255, 255, 255, 0.0) 48%, rgba(0, 0, 0, 0.05) 100%)",
            "box-shadow: 0 10px 22px -2px rgba(0, 0, 0, 0.22), inset 0 2px 6px 0 rgba(255, 255, 255, 0.65), inset 0 -2px 8px 0 rgba(0, 0, 0, 0.08);",
        )
    } else {
        (
            "rgba(255, 255, 255, 0.08)".to_string(),
            "rgba(255, 255, 255, 0.06)".to_string(),
            "rgba(255, 255, 255, 0.18) rgba(255, 255, 255, 0.08) rgba(255, 255, 255, 0.04) rgba(255, 255, 255, 0.08)".to_string(),
            "linear-gradient(to bottom, rgba(255, 255, 255, 0.06) 0%, rgba(255, 255, 255, 0.018) 18%, rgba(0, 0, 0, 0.0) 50%, rgba(0, 0, 0, 0.08) 100%)",
            "box-shadow: 0 10px 22px -2px rgba(0, 0, 0, 0.36), inset 0 2px 6px 0 rgba(255, 255, 255, 0.09), inset 0 -2px 8px 0 rgba(0, 0, 0, 0.30);",
        )
    };
    // Selected-row bevel: subtle top glint only, zero blur.
    let row_bevel = if is_light {
        "box-shadow: inset 0 1px 0 0 rgba(255, 255, 255, 0.45);"
    } else {
        "box-shadow: inset 0 1px 0 0 rgba(255, 255, 255, 0.04);"
    };
    // Elevated floating-glass pill/circle tokens: calm surface lift + single
    // specular rim + soft drop shadow, without nested wireframe outlines.
    let (
        pill_bg,
        pill_gradient,
        pill_border,
        pill_hover_gradient,
        pill_hover_border,
        pill_shadow,
        pill_keycap_bg,
        _pill_keycap_border,
    ) = if is_light {
        (
                "rgba(255, 255, 255, 0.92)".to_string(),
                "linear-gradient(to bottom, rgba(255, 255, 255, 0.95), rgba(242, 242, 246, 0.90))",
                "rgba(0, 0, 0, 0.09)",
                "linear-gradient(to bottom, rgba(255, 255, 255, 1.0), rgba(235, 235, 242, 0.96))",
                "rgba(0, 0, 0, 0.16)",
                "box-shadow: inset 0 1px 0 0 rgba(255, 255, 255, 0.95), 0 4px 12px rgba(0, 0, 0, 0.12);",
                "rgba(0, 0, 0, 0.07)",
                "transparent",
            )
    } else {
        let (r, g, b) = rgb_bytes(&theme.surface_container_high);
        let lift = |c: u8| -> u8 { c.saturating_add(22) };
        (
                format!("rgba({}, {}, {}, 0.92)", lift(r), lift(g), lift(b)),
                "linear-gradient(to bottom, rgba(255, 255, 255, 0.10), rgba(255, 255, 255, 0.02))",
                "rgba(255, 255, 255, 0.10)",
                "linear-gradient(to bottom, rgba(255, 255, 255, 0.18), rgba(255, 255, 255, 0.06))",
                "rgba(255, 255, 255, 0.22)",
                "box-shadow: inset 0 1px 0 0 rgba(255, 255, 255, 0.18), 0 5px 14px rgba(0, 0, 0, 0.38);",
                "rgba(255, 255, 255, 0.10)",
                "transparent",
            )
    };
    let keycap_bg = if is_light {
        "rgba(0, 0, 0, 0.07)"
    } else {
        "rgba(255, 255, 255, 0.10)"
    };
    let _keycap_border = "transparent";
    let card_fill = if is_light {
        "rgba(0, 0, 0, 0.04)"
    } else {
        "rgba(255, 255, 255, 0.05)"
    };
    let card_stroke = if is_light {
        "rgba(0, 0, 0, 0.05)"
    } else {
        "rgba(255, 255, 255, 0.05)"
    };
    let secondary_ink = if is_light {
        "rgba(0, 0, 0, 0.58)"
    } else {
        "rgba(255, 255, 255, 0.58)"
    };
    let tertiary_ink = if is_light {
        "rgba(0, 0, 0, 0.42)"
    } else {
        "rgba(255, 255, 255, 0.42)"
    };

    let shell_bg = frosted_shell(theme, base, ui.frost);
    // Transparent twin of shell_bg for the scroll-edge fades.
    let shell_bg_clear = rgba(&theme.surface_container, 0.0);
    // Smooth velvety dissolve behind the floating glass pills: rows stay
    // faintly visible in the middle and settle cleanly into the shell tone
    // beneath the rounded corners.
    let shell_bg_half = rgba(&theme.surface_container, base * 0.96);
    let shell_bg_mid = rgba(&theme.surface_container, base * 0.42);
    // Popovers float over results/previews without Hyprland blur — keep them
    // fully opaque. Even 0.94 let result badges ("App"/"Folder") ghost through
    // the menu (no blur to diffuse them, so bleed reads as dirt, not glass).
    // Elevation comes from the lighter `surface_container_high` fill, not alpha.
    let popover_bg = rgba(&theme.surface_container_high, 1.0);
    let popover_bg_solid = rgba(&theme.surface_container_high, 1.0);
    let hover_bg = if is_light {
        "rgba(0, 0, 0, 0.045)".to_string()
    } else {
        "rgba(255, 255, 255, 0.05)".to_string()
    };
    let selected_bg = rgba(&primary, 0.16);
    // Selected row: Tinycast alpha-ramp pill (`white @ 0.10` dark, `black @ 0.09` light).
    let row_selected_bg = if is_light {
        "rgba(0, 0, 0, 0.09)".to_string()
    } else {
        "rgba(255, 255, 255, 0.10)".to_string()
    };
    let row_selected_border = "transparent".to_string();
    let hint = &theme.on_surface_variant;
    let empty = &theme.on_surface_variant;
    let on_surface = &theme.on_surface;
    // Placeholder / leading icon are blended text, not `on_surface_variant`
    // (that hint color renders 1.89:1 on the dark shell — fails WCAG).
    // on_surface @0.55 renders 3.8:1, @0.62 (icon) 4.4:1. Measure contrast on
    // gamma-space blends: CSS composites alpha in sRGB gamma, not linear
    // light (a linear-light blend would falsely read ≈5.4:1).
    let placeholder = rgba(&theme.on_surface, 0.55);
    let icon_color = rgba(&theme.on_surface, 0.62);

    // Scaled type sizes snapped to whole pixels (prevents soft stems at 1×).
    let fs = |px: f32| -> String { format!("{:.1}px", (px * scale).round()) };
    let search_fs = fs(19.0);
    let title_fs = fs(14.0);
    let subtitle_fs = fs(12.0);
    let badge_fs = fs(12.0);
    let preview_title_fs = fs(13.0);
    let preview_meta_fs = fs(11.0);
    let preview_code_fs = fs(11.0);
    let doc_title_fs = fs(15.0);
    // Whole px only: fractional 13.5px shaved 1-2px off cap crowns (B/D/E)
    // in the define extract on this font stack, while 14px renders full
    // ink — reproduced pixel-for-pixel in a label A/B (13.5 vs 14 vs
    // default). Drives both define-body and preview-doc-body.
    let doc_body_fs = fs(14.0);
    let empty_fs = fs(12.0);

    format!(
        r#"
window.hark-window {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  outline: none;
  padding: 0;
  margin: 0;
}}

/* Frame is flush with the window — no square transparent "padding". */
window.hark-window .hark-frame {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
}}

/* Kill default Adwaita fills that paint square under the rounded card. */
window.hark-window > *,
window.hark-window .hark-frame,
window.hark-window .hark-frame > *,
window.hark-window .hark-shell > *,
window.hark-window .hark-shell stack,
window.hark-window .hark-shell stack > * {{
  background-image: none;
}}

/* Panel shell — single 1px directional lit rim + soft vertical glass sheen. */
window.hark-window .hark-shell {{
  background-color: {shell_bg};
  /* GTK 4.24 advertises ext-background-effect-v1 and only registers a blur
     region when a backdrop filter's radius crosses gsk's 20px threshold
     (radius = 2 * blur sigma). Without this the compositor sees an empty
     region and CLayerSurface::shouldBlur() ignores the layer rule entirely. */
  backdrop-filter: blur(20px);
  background-image: {shell_sheen};
  border: 1px solid {border};
  border-color: {shell_border_colors};
  border-radius: {radius}px;
  {shell_shadow}
  padding: 0;
  margin: 0;
  /* Compact list width; Rust grows the window only when preview opens. */
  min-width: 720px;
}}

/* Stack / pages must stay transparent so only the shell paints the card. */
window.hark-window .hark-shell > stack,
window.hark-window .hark-shell > stack > * {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
  min-height: 0;
}}

window.hark-window .hark-search-view {{
  background-color: transparent;
  min-height: 110px;
}}

/* --- Header / search (Tinycast: floating transparent overlay, exact icon column) --- */
window.hark-window .hark-header {{
  padding: 15px 22px 10px 22px;
  background-color: transparent;
}}

window.hark-window .hark-search {{
  background-color: transparent;
  background-image: none;
  border: none;
  border-radius: 0;
  padding: 2px 2px;
  font-size: {search_fs};
  font-weight: 400;
  color: {on_surface};
  caret-color: {primary};
  outline: none;
  box-shadow: none;
  min-height: 32px;
}}

window.hark-window .hark-search:focus {{
  border: none;
  outline: none;
  box-shadow: none;
  background-color: transparent;
}}

window.hark-window .hark-search placeholder {{
  color: {placeholder};
  opacity: 1;
}}

/* Leading search icon: legible tint + scales with the search font size so
   accessibility font scales don't leave a tiny 16px glyph next to 23px text. */
window.hark-window .hark-search image {{
  color: {icon_color};
  min-width: {search_fs};
  min-height: {search_fs};
}}

/* Async deep/translate spinner lives in the secondary-icon slot (image.right).
   `.hark-search-busy` is toggled from Rust; the class gate keeps the static
   clear button from spinning when idle. */
@keyframes hark-icon-spin {{
  to {{ transform: rotate(1turn); }}
}}

window.hark-window .hark-search.hark-search-busy image.right,
window.hark-window .hark-search.hark-search-busy image:last-child {{
  animation: hark-icon-spin 1.1s linear infinite;
}}

/* Hero card picker wheel: direction-aware slide (GTK Stack) + subtle pop so the
   value change reads as intentional, not a flicker. Stack handles slide/crossfade;
   the card container gets a quick opacity pop via class toggled from Rust. */
@keyframes hark-card-pop {{
  0% {{ opacity: 0.86; }}
  100% {{ opacity: 1; }}
}}
@keyframes hark-arrow-nudge {{
  0% {{ opacity: 0.7; }}
  50% {{ opacity: 1; }}
  100% {{ opacity: 0.7; }}
}}

/* App-side open/close pop. Compositor layer animation is off (`no_anim`
   layerrule): box interpolation ghosts on surface resize, so entrance/exit
   animate the card INSIDE the surface — the box never changes, nothing can
   ghost (docs/hyprland-layer-corners.md). Classes toggled from Rust. */
@keyframes hark-shell-in {{
  from {{ opacity: 0; transform: scale(0.96); }}
  to {{ opacity: 1; transform: scale(1); }}
}}
@keyframes hark-shell-out {{
  from {{ opacity: 1; }}
  to {{ opacity: 0; }}
}}
window.hark-window .hark-shell.hark-anim-in {{
  animation: hark-shell-in 180ms cubic-bezier(0.22, 1, 0.36, 1);
}}
window.hark-window .hark-shell.hark-anim-out {{
  animation: hark-shell-out 110ms ease-in forwards;
}}

/* Floating bars, not hard dividers: separation comes from edge dissolve. */
window.hark-window .hark-sep {{
  background-color: transparent;
  min-height: 0;
  margin: 0;
  opacity: 0;
}}

/* --- Results body (full-bleed height behind floating header + pills) --- */
window.hark-window .hark-body {{
  padding: 0;
  background-color: transparent;
  min-height: 480px;
}}

/* Compact idle: body is hidden; kill min-height so shell hugs search+footer */
window.hark-window .hark-body.hark-body-collapsed {{
  min-height: 0;
  padding: 0;
}}

/* Fluid height expansion wrapper — must stay transparent so only the shell
   paints the card while the body slides down. */
window.hark-window .hark-body-revealer {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
}}

window.hark-window .hark-list-col {{
  min-width: 0;
  padding: 0;
}}

/* --- Right-side media / detail preview --- */
window.hark-window .hark-preview-sep {{
  background-color: {border_soft};
  min-width: 1px;
  margin: 12px 0;
  opacity: 0.75;
}}

window.hark-window .hark-preview {{
  min-width: 340px;
  padding: 14px 18px 60px 18px;
  background-color: transparent;
}}

window.hark-window .hark-preview-stack {{
  background-color: transparent;
}}

window.hark-window .hark-preview-body {{
  padding: 4px 2px;
}}

window.hark-window .hark-preview-empty {{
  color: {empty};
  font-size: {empty_fs};
  opacity: 0.7;
  line-height: 1.4;
}}

window.hark-window .hark-preview-icon {{
  margin-bottom: 4px;
  opacity: 0.95;
}}

window.hark-window .hark-preview-badge {{
  font-size: 10px;
  font-weight: 600;
  letter-spacing: 0.04em;
  text-transform: uppercase;
  color: {primary};
  background-color: {selected_bg};
  border-radius: 999px;
  padding: 2px 8px;
  margin-bottom: 2px;
}}

window.hark-window .hark-preview-title {{
  font-size: {preview_title_fs};
  font-weight: 600;
  color: {on_surface};
}}

window.hark-window .hark-preview-sub {{
  font-size: {preview_meta_fs};
  color: {secondary_ink};
}}

window.hark-window .hark-preview-meta {{
  font-size: {preview_meta_fs};
  color: {hint};
  opacity: 0.85;
  line-height: 1.35;
}}

window.hark-window .hark-preview-meta-block {{
  padding: 2px 0 0 0;
}}

/* Tinycast-style Information key/value inspector table */
window.hark-window .hark-info-header {{
  color: {secondary_ink};
  font-size: 12px;
  font-weight: 500;
  padding: 4px 0 4px 0;
}}

window.hark-window .hark-info-table {{
  background-color: transparent;
}}

window.hark-window .hark-info-table > separator {{
  background-color: {card_stroke};
  min-height: 1px;
  margin: 0;
}}

window.hark-window .hark-info-row {{
  padding: 5px 0;
}}

window.hark-window .hark-info-key {{
  color: {secondary_ink};
  font-size: 12px;
  font-weight: 400;
}}

window.hark-window .hark-info-val {{
  color: {on_surface};
  font-size: 12px;
  font-weight: 500;
  font-feature-settings: "tnum" 1;
}}

window.hark-window .hark-preview-code-scroll {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
}}

/* Override GtkSourceView Adwaita-dark opaque background + gutter so code &
   plain text sit directly on the translucent shell like Tinycast. */
window.hark-window .hark-preview-code,
window.hark-window .hark-preview-code text,
window.hark-window .hark-preview-code border,
window.hark-window .hark-preview-code gutter {{
  font-family: monospace;
  font-size: {preview_code_fs};
  background-color: transparent;
  background-image: none;
}}

window.hark-window .hark-preview-code text {{
  color: {on_surface};
}}

/* Define article (list row): plain reading view, never a card. The text
   sits directly on the shell — no inner background, no border — so the
   selected-row wash must not paint here either. */
window.hark-window .hark-results > row.hark-define-row,
window.hark-window .hark-results > row.hark-define-row:hover,
window.hark-window .hark-results > row.hark-define-row:selected,
window.hark-window .hark-results > row.hark-define-row:selected:hover {{
  background-color: transparent;
  background-image: none;
  border: 1px solid transparent;
  box-shadow: none;
  outline: none;
  min-height: 0;
}}

window.hark-window .hark-define {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  border-radius: 0;
  padding: 8px 22px 24px 22px;
}}

window.hark-window .hark-define-title {{
  font-size: 22px;
  font-weight: 700;
  letter-spacing: -0.3px;
  color: {on_surface};
  /* Wrapped heading: NO CSS line-height here — spacing is a Pango
     line-height attr set in rows.rs (define_line_attrs). CSS line-height
     needs GTK ≥ 4.6 and would stack on top of the attr where both apply. */
  padding-top: 4px;
  padding-bottom: 2px;
}}

window.hark-window .hark-define-meta {{
  font-size: 12px;
  font-weight: 500;
  color: {secondary_ink};
  padding-bottom: 6px;
}}

window.hark-window .hark-define-body {{
  font-size: {doc_body_fs};
  color: {on_surface};
  opacity: 0.90;
  /* Wrapped extract: NO CSS line-height here either (see above) — the 1.6
     Pango attr in rows.rs opens the inter-line gap + half-leading so cap
     crowns/descenders clear on every GTK version. */
  padding-top: 2px;
  padding-bottom: 2px;
}}

window.hark-window .hark-define-body selection {{
  background-color: {selected_bg};
  color: {on_surface};
}}

/* Long-form reading view (define provider): article title + selectable
   body. Body uses full-strength text (not dimmed meta) for contrast. */
window.hark-window .hark-preview-doc-title {{
  font-size: {doc_title_fs};
  font-weight: 600;
  color: {on_surface};
}}

window.hark-window .hark-preview-doc-scroll {{
  background-color: transparent;
}}

window.hark-window .hark-preview-doc-body {{
  font-size: {doc_body_fs};
  line-height: 1.6;
  color: {on_surface};
}}

window.hark-window .hark-preview-doc-body selection {{
  background-color: {selected_bg};
  color: {on_surface};
}}

/* Frameless stage: never draw an outer box around letterboxed images or PDFs. */
window.hark-window .hark-preview-stage {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
}}

/* Clean frameless media corners — avoid GTK4 Cairo box-shadow artifacts on
   GtkPicture (clipped blurred slabs below rounded corners). */
window.hark-window .hark-preview-picture {{
  border-radius: 10px;
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
}}

/* App icons render frameless (no clunky double-bordered box around rounded
   desktop icons), matching Raycast & Tinycast. */
window.hark-window .hark-row-icon {{
  background-color: transparent;
  border: none;
  border-radius: 6px;
  padding: 0;
  margin-right: 2px;
  opacity: 1;
  min-width: {icon_px}px;
  min-height: {icon_px}px;
}}

window.hark-window .hark-scroll {{
  background-color: transparent;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
}}

window.hark-window .hark-results {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  outline: none;
  margin: 0;
  /* Top & bottom clearance so row 0 sits beneath the floating search bar
     and the last scrolled row clears the floating glass pills. */
  padding: 58px 0 60px 0;
}}

/* Section headers (Tinycast SectionHeader): quiet grouping labels */
window.hark-window .hark-section-header {{
  color: {secondary_ink};
  font-size: 12px;
  font-weight: 500;
  padding: 10px 22px 4px 22px;
  background-color: transparent;
}}

window.hark-window .hark-section-header.hark-section-first {{
  padding-top: 4px;
}}

window.hark-window .hark-results > row {{
  background-color: transparent;
  background-image: none;
  /* Transparent 1px border reserves the selected edge so focus never
     shifts layout by a pixel when the border tints in. */
  border: 1px solid transparent;
  outline: none;
  box-shadow: none;
  border-radius: {row_radius}px;
  padding: 0;
  /* Horizontal inset matches header/footer rhythm cleanly. */
  margin: 1px 10px;
  min-height: 38px;
}}

window.hark-window .hark-row-inner {{
  border-radius: {row_radius}px;
  padding: 6px 10px;
  background-color: transparent;
}}

window.hark-window .hark-results > row:hover {{
  background-color: {hover_bg};
}}

window.hark-window .hark-results > row:selected,
window.hark-window .hark-results > row:selected:hover {{
  background-color: {row_selected_bg};
  border: 1px solid {row_selected_border};
  {row_bevel}
  outline: none;
}}

/* Subtitle & trailing kind label lift subtly on selection. */
window.hark-window .hark-results > row:selected .hark-subtitle {{
  color: {secondary_ink};
}}

window.hark-window .hark-results > row:selected .hark-badge {{
  color: {secondary_ink};
}}

window.hark-window .hark-title {{
  color: {on_surface};
  font-size: {title_fs};
  font-weight: 500;
  min-height: 18px;
  padding: 0;
}}

window.hark-window .hark-subtitle {{
  color: {tertiary_ink};
  font-size: {subtitle_fs};
  font-weight: 400;
  min-height: 16px;
  padding: 0;
}}

/* Calm Title Case trailing label (Tinycast `rowTrailing`), never uppercase caps. */
window.hark-window .hark-badge {{
  background-color: transparent;
  color: {secondary_ink};
  border-radius: 5px;
  padding: 0 2px;
  font-size: {badge_fs};
  font-weight: 400;
  letter-spacing: 0;
  opacity: 0.9;
}}

window.hark-window .hark-badge.calc,
window.hark-window .hark-badge.file,
window.hark-window .hark-badge.folder {{
  background-color: transparent;
  color: {secondary_ink};
}}

/* --- Tinycast symmetric lead conversion card --- */
window.hark-window .hark-results > row.hark-conv-row {{
  margin: 2px 10px 6px 10px;
  border-radius: 12px;
  min-height: 0;
  padding: 0;
}}

window.hark-window .hark-results > row.hark-conv-row:selected,
window.hark-window .hark-results > row.hark-conv-row:selected:hover {{
  background-color: transparent;
  border: 1px solid transparent;
  box-shadow: none;
}}

window.hark-window .hark-conv-card {{
  background-color: {card_fill};
  border: 1px solid transparent;
  {row_bevel}
  border-radius: 12px;
  padding: 20px 16px 18px 16px;
  margin: 0;
  transition: background-color 140ms ease, border-color 140ms ease;
}}

window.hark-window .hark-conv-card.hark-conv-swap {{
  animation: hark-card-pop 200ms ease;
}}
window.hark-window .hark-conv-card.hark-conv-swap .hark-conv-arrow {{
  animation: hark-arrow-nudge 200ms ease;
}}

window.hark-window .hark-results > row.hark-conv-row:selected .hark-conv-card,
window.hark-window .hark-results > row.hark-conv-row:hover .hark-conv-card {{
  background-color: {row_selected_bg};
  border-color: {row_selected_border};
}}

window.hark-window .hark-conv-panels {{
  min-height: 68px;
  padding: 2px 0;
}}

window.hark-window .hark-conv-panel {{
  padding: 4px 12px;
  min-width: 120px;
}}

window.hark-window .hark-conv-arrow {{
  color: {tertiary_ink};
  font-size: 18px;
  font-weight: 600;
  padding: 0 8px;
  min-width: 28px;
  transition: color 140ms ease, opacity 140ms ease;
}}

window.hark-window .hark-results > row.hark-conv-row:selected .hark-conv-arrow,
window.hark-window .hark-results > row.hark-conv-row:hover .hark-conv-arrow {{
  color: {secondary_ink};
}}

/* Balanced symmetric columns (Tinycast LeadCardColumn): tabular figures prevent jitter. */
window.hark-window .hark-conv-title {{
  color: {on_surface};
  letter-spacing: -0.3px;
  font-feature-settings: "tnum" 1;
}}

window.hark-window .hark-conv-left .hark-conv-title {{
  color: {on_surface};
  font-size: 21px;
  font-weight: 500;
}}

window.hark-window .hark-conv-right .hark-conv-title {{
  color: {on_surface};
  font-size: 22px;
  font-weight: 600;
}}

window.hark-window .hark-conv-badge {{
  background-color: {keycap_bg};
  color: {secondary_ink};
  border-radius: 6px;
  padding: 2px 8px;
  font-size: 11px;
  font-weight: 500;
  font-feature-settings: "tnum" 1;
}}

window.hark-window .hark-conv-freshness {{
  color: {tertiary_ink};
  font-size: 11px;
  font-weight: 400;
  padding-top: 6px;
}}

/* --- Footer (Tinycast floating circle + floating action pill) --- */
window.hark-window .hark-footer {{
  padding: 8px 12px 10px 12px;
  background-color: transparent;
  min-height: 44px;
}}

window.hark-window .hark-menu-circle {{
  background-color: {pill_bg};
  background-image: {pill_gradient};
  border: 1px solid {pill_border};
  {pill_shadow}
  border-radius: 999px;
  min-width: 36px;
  min-height: 36px;
  padding: 0;
  outline: none;
  color: {on_surface};
  transition: background-color 120ms ease, border-color 120ms ease;
}}

window.hark-window .hark-menu-circle:focus,
window.hark-window .hark-menu-circle:focus-visible {{
  outline: none;
}}

window.hark-window .hark-menu-circle:hover {{
  background-image: {pill_hover_gradient};
  border-color: {pill_hover_border};
}}

window.hark-window .hark-menu-circle-icon {{
  color: {secondary_ink};
}}

window.hark-window .hark-menu-circle:hover .hark-menu-circle-icon {{
  color: {on_surface};
}}

window.hark-window .hark-footer-pill {{
  background-color: {pill_bg};
  background-image: {pill_gradient};
  border: 1px solid {pill_border};
  {pill_shadow}
  border-radius: 999px;
  min-height: 36px;
  padding: 0 7px 0 15px;
}}

window.hark-window .hark-footer-primary {{
  padding: 0;
}}

window.hark-window .hark-footer-action {{
  color: {on_surface};
  font-size: 13px;
  font-weight: 600;
  opacity: 0.98;
  min-height: 20px;
  padding: 0;
}}

window.hark-window .hark-footer-actions {{
  padding: 2px 6px 2px 8px;
  border-radius: 999px;
}}

window.hark-window .hark-footer-pill .hark-keycap {{
  background-color: {pill_keycap_bg};
  color: {secondary_ink};
  border: none;
  border-radius: 6px;
  padding: 0 6px;
  font-size: 11px;
  font-weight: 500;
  min-width: 20px;
  min-height: 20px;
}}

window.hark-window .hark-footer-pill .hark-keycap-icon {{
  padding: 0;
  min-width: 22px;
  min-height: 20px;
}}

window.hark-window .hark-keycap-glyph {{
  color: {secondary_ink};
}}

window.hark-window .hark-keycap {{
  background-color: {keycap_bg};
  color: {secondary_ink};
  border: none;
  border-radius: 6px;
  padding: 1px 5px;
  font-size: 11px;
  font-weight: 500;
  min-width: 18px;
  min-height: 18px;
}}

window.hark-window .hark-action-chip {{
  background-color: transparent;
  border-radius: 999px;
  padding: 2px 6px;
}}

window.hark-window .hark-action-btn {{
  background-color: transparent;
  border: none;
  box-shadow: none;
  outline: none;
  padding: 3px 8px;
  border-radius: 999px;
}}

window.hark-window .hark-action-btn:focus,
window.hark-window .hark-action-btn:focus-visible {{
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-action-btn:hover {{
  background-color: {hover_bg};
}}

window.hark-window .hark-action-label {{
  color: {secondary_ink};
  font-size: 13px;
  font-weight: 500;
  min-height: 20px;
  padding: 0;
}}

/* --- Action panel (Ctrl+K) / Open With --- */
/* Only paint `contents` — painting the popover + contents creates a double card. */
popover.hark-action-panel {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
  opacity: 1;
}}

popover.hark-action-panel > arrow {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  min-width: 0;
  min-height: 0;
  margin: 0;
  padding: 0;
  opacity: 0;
}}

popover.hark-action-panel > contents,
.hark-action-panel contents {{
  background-color: {popover_bg};
  background-image: none;
  border: 1px solid {border};
  border-radius: 16px;
  box-shadow: none;
  padding: 6px;
  margin: 0;
  opacity: 1;
}}

.hark-action-panel-sep {{
  background-color: {border_soft};
  min-height: 1px;
  margin: 4px 6px;
  opacity: 0.8;
}}

.hark-action-panel-keycap {{
  background-color: {keycap_bg};
  color: {secondary_ink};
  border: none;
  border-radius: 6px;
  padding: 0 5px;
  font-size: 11px;
  font-weight: 500;
  min-width: 18px;
  min-height: 18px;
}}

/* Open With sits over previews — denser single fill */
popover.hark-open-with > contents {{
  background-color: {popover_bg_solid};
  border: 1px solid {border};
}}

.hark-action-panel-inner {{
  min-width: 280px;
  background-color: transparent;
  background-image: none;
}}

popover.hark-action-panel scrolledwindow,
popover.hark-action-panel list,
popover.hark-action-panel viewport,
popover.hark-action-panel overshoot,
popover.hark-action-panel undershoot {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
}}

/* Stronger text contrast in floating menus */
popover.hark-action-panel .hark-action-panel-label {{
  color: {on_surface};
  opacity: 1;
  font-weight: 600;
}}

popover.hark-action-panel .hark-action-panel-shortcut {{
  color: {hint};
  opacity: 0.85;
}}

popover.hark-action-panel .hark-action-panel-header {{
  color: {on_surface};
  opacity: 0.9;
}}

.hark-action-panel-header {{
  color: {hint};
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.04em;
  opacity: 0.75;
  padding: 2px 4px 4px 4px;
}}

.hark-action-panel-list {{
  background-color: transparent;
  border: none;
}}

/* ListBox rows (legacy) + Button rows (current panel).
   Transparent 1px border reserves the selected edge so focus never shifts
   layout by a pixel when the border tints in (same as main result rows). */
.hark-action-panel-list > row,
button.hark-action-panel-row {{
  background-color: transparent;
  background-image: none;
  border-radius: 10px;
  margin: 1px 0;
  padding: 2px 4px;
  border: 1px solid transparent;
  outline: none;
  box-shadow: none;
  min-height: 0;
}}

.hark-action-panel-list > row:hover,
button.hark-action-panel-row:hover {{
  background-color: {hover_bg};
}}

.hark-action-panel-list > row:selected,
.hark-action-panel-list > row:selected:hover,
button.hark-action-panel-row.selected,
button.hark-action-panel-row.selected:hover,
button.hark-action-panel-row:focus,
button.hark-action-panel-row:focus-visible {{
  background-color: {row_selected_bg};
  border: 1px solid transparent;
  {row_bevel}
  outline: none;
  box-shadow: none;
}}

.hark-action-panel-label {{
  color: {on_surface};
  font-size: 13px;
  font-weight: 500;
}}

.hark-action-panel-label.destructive {{
  color: #f7768e;
}}

.hark-action-panel-row.destructive:selected .hark-action-panel-label,
button.hark-action-panel-row.destructive.selected .hark-action-panel-label,
button.hark-action-panel-row.destructive:focus .hark-action-panel-label {{
  color: #f7768e;
}}

.hark-action-panel-shortcut {{
  color: {hint};
  font-size: 11px;
  font-weight: 500;
  opacity: 0.65;
}}

window.hark-window .hark-hint {{
  color: {hint};
  font-size: 11px;
  font-weight: 500;
  opacity: 0.8;
  padding: 0;
  margin: 0;
}}

window.hark-window .hark-empty {{
  color: {empty};
  font-size: 13px;
  padding: 72px 24px 72px 24px;
  opacity: 0.9;
  min-height: 160px;
  transition: opacity 140ms ease;
  line-height: 1.5;
}}

window.hark-window .hark-results {{
  transition: opacity 140ms ease;
}}

window.hark-window scrolledwindow {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 0;
  margin: 0;
}}

window.hark-window scrolledwindow viewport,
window.hark-window scrolledwindow overshoot,
window.hark-window scrolledwindow undershoot,
window.hark-window scrolledwindow junction {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
}}

window.hark-window scrollbar,
window.hark-window scrollbar * {{
  opacity: 0;
  min-width: 0;
  min-height: 0;
  margin: 0;
  padding: 0;
  border: none;
  background: none;
  box-shadow: none;
}}

/* --- Settings panel (Vicinae / Raycast dual pane) --- */
window.hark-window .hark-settings {{
  background-color: transparent;
  min-width: 720px;
  /* Match EXPANDED_WINDOW_HEIGHT — a smaller minimum shrinks the window
     when switching pages (stack is vhomogeneous=false). */
  min-height: 480px;
}}

window.hark-window .hark-settings-split {{
  background-color: transparent;
  min-height: 460px;
}}

window.hark-window .hark-settings-nav-col {{
  background-color: transparent;
  min-width: 200px;
}}

window.hark-window .hark-settings-search {{
  background-color: {hover_bg};
  color: {on_surface};
  border: none;
  border-radius: 10px;
  padding: 5px 10px;
  min-height: 28px;
  font-size: 13px;
  caret-color: {primary};
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-search:focus,
window.hark-window .hark-settings-search:focus-visible {{
  background-color: {row_selected_bg};
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-search placeholder {{
  color: {hint};
  opacity: 0.7;
}}

window.hark-window .hark-settings-nav-scroll {{
  background-color: transparent;
  min-width: 196px;
}}

window.hark-window .hark-settings-nav {{
  background-color: transparent;
  background-image: none;
  border: none;
  box-shadow: none;
  padding: 2px 8px 8px 8px;
}}

window.hark-window .hark-settings-nav-row {{
  background-color: transparent;
  background-image: none;
  border: none;
  border-radius: 9px;
  margin: 1px 0;
  padding: 0;
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-nav-row:hover {{
  background-color: {hover_bg};
}}

window.hark-window .hark-settings-nav-row:selected,
window.hark-window .hark-settings-nav-row:selected:hover {{
  background-color: {row_selected_bg};
}}

window.hark-window .hark-settings-nav-item {{
  background: transparent;
}}

window.hark-window .hark-settings-nav-icon {{
  color: {secondary_ink};
}}

window.hark-window .hark-settings-nav-row:selected .hark-settings-nav-icon {{
  color: {on_surface};
}}

window.hark-window .hark-settings-nav-title {{
  color: {on_surface};
  font-size: 13px;
  font-weight: 500;
}}

window.hark-window .hark-settings-nav-row:selected .hark-settings-nav-title {{
  font-weight: 600;
}}

window.hark-window .hark-settings-nav-footer {{
  background: transparent;
}}

window.hark-window .hark-settings-nav-footer-label {{
  color: {hint};
  font-size: 11px;
  opacity: 0.8;
}}

window.hark-window .hark-settings-done {{
  font-size: 12px;
  font-weight: 600;
  padding: 3px 10px;
  min-height: 0;
}}

window.hark-window .hark-settings-content-stack {{
  background-color: transparent;
  min-width: 480px;
}}

window.hark-window .hark-settings-page {{
  background-color: transparent;
}}

window.hark-window .hark-settings-page-header {{
  background: transparent;
}}

/* Scroll-edge fades: whisper scrims so rows never read as touching the
   viewport rim. Shared by settings + results list. Opacity driven per-view
   from scroll position; 16px / 0.28 head so it cues scroll without reading
   as a shadow bar between search / list / footer. */
window.hark-window .hark-fade-top {{
  background-image: linear-gradient(to bottom, {shell_bg_half} 0%, {shell_bg_half} 42%, {shell_bg_mid} 72%, {shell_bg_clear} 100%);
  min-height: 82px;
}}

window.hark-window .hark-fade-bottom {{
  background-image: linear-gradient(to top, {shell_bg_half} 0%, {shell_bg_mid} 55%, {shell_bg_clear} 100%);
  min-height: 86px;
}}

window.hark-window .hark-settings-body {{
  background-color: transparent;
}}

window.hark-window .hark-settings-page-title {{
  color: {on_surface};
  font-size: 18px;
  font-weight: 600;
  letter-spacing: -0.2px;
}}

window.hark-window .hark-settings-page-sub {{
  color: {secondary_ink};
  font-size: 12px;
}}

window.hark-window .hark-settings-section {{
  color: {secondary_ink};
  font-size: 12px;
  font-weight: 500;
  letter-spacing: 0;
  margin-top: 4px;
  margin-bottom: 2px;
}}

window.hark-window .hark-settings-card {{
  background-color: {card_fill};
  border: none;
  border-radius: 12px;
  padding: 0;
}}

window.hark-window .hark-settings-card > separator {{
  background-color: {card_stroke};
  min-height: 1px;
  margin: 0;
}}

window.hark-window .hark-settings-list {{
  min-height: 0;
}}

window.hark-window .hark-settings-list-row {{
  padding: 10px 14px;
  min-height: 0;
}}

window.hark-window .hark-settings-list-label {{
  color: {on_surface};
  font-size: 13px;
  font-weight: 500;
}}

window.hark-window .hark-settings-list-sub {{
  color: {tertiary_ink};
  font-size: 12px;
}}

window.hark-window .hark-settings-card-footer {{
  padding: 8px 14px 10px 14px;
}}

window.hark-window .hark-settings-stepper-val {{
  color: {on_surface};
  font-size: 13px;
  font-weight: 600;
  min-width: 20px;
}}

window.hark-window .hark-settings-entry {{
  background-color: {hover_bg};
  color: {on_surface};
  border: none;
  border-radius: 8px;
  padding: 6px 10px;
  min-height: 28px;
  outline: none;
  box-shadow: none;
  caret-color: {primary};
}}

window.hark-window .hark-settings-entry:focus,
window.hark-window .hark-settings-entry:focus-visible {{
  background-color: {row_selected_bg};
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-btn {{
  background-color: {hover_bg};
  color: {on_surface};
  border-radius: 8px;
  padding: 4px 10px;
  min-height: 28px;
  border: none;
  outline: none;
  box-shadow: none;
  font-size: 12px;
}}

window.hark-window .hark-settings-btn:focus,
window.hark-window .hark-settings-btn:focus-visible {{
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-btn:hover {{
  background-color: {row_selected_bg};
}}

window.hark-window .hark-settings-icon-btn {{
  min-width: 28px;
  min-height: 24px;
  padding: 2px 8px;
  font-size: 14px;
}}

window.hark-window .hark-settings-primary {{
  background-color: {row_selected_bg};
  color: {on_surface};
  font-weight: 500;
  padding: 5px 12px;
  border: none;
  {row_bevel}
}}

window.hark-window .hark-settings-primary:hover {{
  background-color: {selected_bg};
}}

window.hark-window .hark-settings-done {{
  min-height: 0;
}}

window.hark-window .hark-settings-link {{
  color: {hint};
  font-size: 11px;
  background: none;
  border: none;
  outline: none;
  box-shadow: none;
  padding: 0 6px;
}}

window.hark-window .hark-settings-link:focus,
window.hark-window .hark-settings-link:focus-visible {{
  outline: none;
  box-shadow: none;
}}

window.hark-window .hark-settings-link:hover {{
  color: {primary};
}}

window.hark-window .hark-settings-check,
window.hark-window .hark-settings-radio {{
  color: {on_surface};
  margin: 0;
  outline: none;
}}

window.hark-window checkbutton {{
  color: {on_surface};
  margin: 0;
  outline: none;
}}

window.hark-window checkbutton:focus,
window.hark-window checkbutton:focus-visible {{
  outline: none;
  box-shadow: none;
}}

window.hark-window checkbutton label {{
  color: {on_surface};
  font-size: 13px;
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UiThemeConfig;

    #[test]
    fn test_is_light_theme() {
        assert!(!is_light_theme("#24283b"));
        assert!(!is_light_theme("#1a1b26"));
        assert!(is_light_theme("#ffffff"));
        assert!(is_light_theme("#f0f0f0"));
    }

    #[test]
    fn test_shorthand_and_rgba_hex_expand() {
        // `#fff` is white, not the dark fallback (audit P3).
        assert!(is_light_theme("#fff"));
        assert_eq!(rgba("#fff", 0.5), "rgba(255, 255, 255, 0.5)");
        assert_eq!(rgba("#ffff", 0.5), "rgba(255, 255, 255, 0.5)");
        assert_eq!(rgba("#000", 1.0), "rgba(0, 0, 0, 1)");
        // 8-digit RGBA drops the alpha byte (alpha is a separate param).
        assert_eq!(rgba("#24283bff", 0.5), "rgba(36, 40, 59, 0.5)");
        assert!(!is_light_theme("#24283bff"));
    }

    #[test]
    fn test_render_css_contains_rim_highlight() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        assert!(css.contains("inset 0 1px 0 0"));
        assert!(css.contains("window.hark-window .hark-shell"));
    }

    #[test]
    fn test_selected_row_stronger_than_hover() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        let alpha_of = |rule: &str| -> f32 {
            let bg = rule.split("background-color:").nth(1).unwrap();
            // Only the background declaration — the selected rule now also
            // carries a bordered edge + inset glint with their own rgba().
            let decl = bg.split(';').next().unwrap();
            let start = decl.rfind(',').unwrap() + 1;
            let end = decl.find(')').unwrap();
            decl[start..end].trim().parse().unwrap()
        };
        let hover_rule = css
            .split("window.hark-window .hark-results > row:hover {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        let sel_rule = css
            .split("window.hark-window .hark-results > row:selected,")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        // Same on_surface wash language as hover, but a clear step stronger so
        // the active row is distinguishable without reading as a bright block.
        assert!(sel_rule.contains("background-color: rgba("), "{sel_rule}");
        assert!(alpha_of(sel_rule) > alpha_of(hover_rule), "{sel_rule}");
    }

    #[test]
    fn test_selected_row_bevel_without_blur() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        let sel_rule = css
            .split("window.hark-window .hark-results > row:selected,")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        // Edge from 1px border + single-scanline inset glint — zero blur
        // radius, so no offscreen repaint per row on scroll.
        assert!(sel_rule.contains("border: 1px solid"), "{sel_rule}");
        assert!(sel_rule.contains("inset 0 1px 0 0"), "{sel_rule}");
        let hover_rule = css
            .split("window.hark-window .hark-results > row:hover {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        // Hover stays a flat wash: no border, no shadow.
        assert!(!hover_rule.contains("box-shadow"), "{hover_rule}");
        // No blurred outer shadows anywhere on rows (flatten + jank).
        assert!(!css.contains(".hark-results > row {\n  background-color: transparent;\n  background-image: none;\n  border: none;"));
    }

    #[test]
    fn test_row_icon_tile_is_flat() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        let icon_rule = css
            .split("window.hark-window .hark-row-icon {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(
            icon_rule.contains("background-color: transparent"),
            "{icon_rule}"
        );
        assert!(icon_rule.contains("border: none"), "{icon_rule}");
        assert!(!icon_rule.contains("box-shadow"), "{icon_rule}");
    }

    #[test]
    fn test_concentric_row_radius() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            radius: 16,
            ..Default::default()
        };
        let css = render(&theme, &ui);
        assert!(css.contains("border-radius: 10px;"));
    }

    #[test]
    fn test_search_placeholder_and_icon_contrast() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        // Placeholder now blends on_surface (≈5:1) instead of the dim hint (1.78:1).
        let placeholder_rule = css
            .split("window.hark-window .hark-search placeholder")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(!placeholder_rule.contains("{hint}"), "{placeholder_rule}");
        // Icons get an explicit color + font-scale-linked size.
        assert!(css.contains("window.hark-window .hark-search image"));
        assert!(css.contains("min-height: 19.0px"));
    }

    #[test]
    fn test_search_busy_spinner_animation() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig::default();
        let css = render(&theme, &ui);
        assert!(css.contains("@keyframes hark-icon-spin"));
        assert!(css.contains(".hark-search-busy image.right"));
    }

    #[test]
    fn test_external_non_ascii_scheme_values_do_not_panic() {
        // scheme.json is external input; the byte slicing in is_light_theme /
        // rgba must never see a non-char-boundary index.
        let mut theme = Theme::fallback();
        theme.surface_container = "éé".into(); // 4 bytes, not ASCII hex
        theme.outline_variant = "日本".into();
        let ui = UiThemeConfig::default();
        // Sanitized fallback (#ffffff) reads as light.
        assert!(is_light_theme(&theme.surface_container));
        assert_eq!(
            rgba(&theme.surface_container, 0.5),
            "rgba(255, 255, 255, 0.5)"
        );
        assert_eq!(
            rgba(&theme.outline_variant, 0.5),
            "rgba(255, 255, 255, 0.5)"
        );
        let _ = render(&theme, &ui); // must not panic
    }

    #[test]
    fn test_malicious_accent_override_is_sanitized() {
        // `ui.accent` interpolates directly into caret-color / badge rules —
        // a raw override would be a CSS-injection sink if any caller skips
        // `UiThemeConfig::sanitize`. Render must sanitize by construction.
        let theme = Theme::fallback();
        let evil = "red; } .pwned { color: black";
        let ui = UiThemeConfig {
            accent: Some(evil.into()),
            ..Default::default()
        };
        let css = render(&theme, &ui);
        assert!(!css.contains(evil), "raw accent leaked into CSS");
        // Malformed accent falls back to sanitized white, never empty.
        assert!(css.contains("caret-color: #ffffff;"), "{css}");
    }

    #[test]
    fn test_non_finite_opacity_and_scale_fall_back() {
        // `f32::clamp` passes NaN through; render must not emit `NaNpx` or
        // `rgba(..., NaN)` (GTK drops the whole declaration → unstyled panel).
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            opacity: f32::NAN,
            font_scale: f32::INFINITY,
            ..Default::default()
        };
        let css = render(&theme, &ui);
        assert!(!css.contains("NaN"), "{css}");
        // `infinite` (spinner keyframes) legitimately contains "inf" — only
        // reject non-finite *values* leaking into numeric declarations.
        assert!(!css.contains(", inf)"), "{css}");
        assert!(!css.contains("infpx"), "{css}");
        // Finite fallbacks still produce a usable shell rule.
        assert!(css.contains("window.hark-window .hark-shell"));
    }

    #[test]
    fn test_shorthand_nibble_expansion_matches_longhand() {
        // `#abc` == `#aabbcc` == (170, 187, 204); guards the `* 17` rewrite.
        assert_eq!(rgba("#abc", 1.0), rgba("#aabbcc", 1.0));
        assert_eq!(rgba("#abc", 1.0), "rgba(170, 187, 204, 1)");
    }

    #[test]
    fn test_define_spacing_is_attr_driven() {
        // Wrapped-extract spacing is a Pango line-height attr (rows.rs
        // define_line_attrs) — CSS line-height needs GTK ≥ 4.6 and would
        // stack on top where both apply. CSS keeps only the gap padding.
        let theme = Theme::fallback();
        let css = render(&theme, &UiThemeConfig::default());
        let body_rule = css
            .split("window.hark-window .hark-define-body {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(!body_rule.contains("line-height:"), "{body_rule}");
        let title_rule = css
            .split("window.hark-window .hark-define-title {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(!title_rule.contains("line-height:"), "{title_rule}");
        assert!(title_rule.contains("padding-top: 4px;"), "{title_rule}");
        assert!(title_rule.contains("padding-bottom: 2px;"), "{title_rule}");
    }

    #[test]
    fn test_doc_body_uses_whole_px_font_size() {
        // Regression: fractional 13.5px shaved cap crowns in the define
        // extract (whole 14px renders full ink). Doc text sizes stay whole.
        let theme = Theme::fallback();
        let css = render(&theme, &UiThemeConfig::default());
        let body_rule = css
            .split("window.hark-window .hark-define-body {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(body_rule.contains("font-size: 14.0px;"), "{body_rule}");
    }

    #[test]
    fn test_frost_veils_shell_and_tints_toward_elevated_tone() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            opacity: 0.80,
            frost: 0.50,
            ..Default::default()
        };
        let css = render(&theme, &ui);
        let shell_rule = css
            .split("window.hark-window .hark-shell {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        let bg = shell_rule
            .split("background-color: ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        // Halfway from #24283b toward #2a3048.
        assert!(bg.starts_with("rgba(39, 44, 66, "), "{bg}");
        // Alpha layers compose: 1 - (1 - 0.80)(1 - 0.50) = 0.90.
        let alpha: f32 = bg
            .trim_end_matches(')')
            .rsplit(',')
            .next()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!((alpha - 0.90).abs() < 0.001, "{alpha}");
    }

    #[test]
    fn test_zero_frost_keeps_the_clear_glass_fill() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            opacity: 0.80,
            frost: 0.0,
            ..Default::default()
        };
        let css = render(&theme, &ui);
        let shell_rule = css
            .split("window.hark-window .hark-shell {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(
            shell_rule.contains("background-color: rgba(36, 40, 59, 0.8);"),
            "{shell_rule}"
        );
    }

    #[test]
    fn test_non_finite_frost_does_not_leak_into_css() {
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            opacity: 0.80,
            frost: f32::NAN,
            ..Default::default()
        };
        let css = render(&theme, &ui);
        assert!(!css.contains("NaN"), "{css}");
        assert!(css.contains("window.hark-window .hark-shell"));
    }

    #[test]
    fn test_render_with_forced_opaque_shell() {
        // System transparency/blur off → ThemeManager passes 1.0 even when the
        // saved slider is lower. The shell fill must be fully opaque and must
        // not pick up the frost tint (there is no backdrop left to veil).
        let theme = Theme::fallback();
        let ui = UiThemeConfig {
            frost: 1.0,
            ..Default::default()
        };
        let css = render_with_opacity(&theme, &ui, 1.0);
        let shell_rule = css
            .split("window.hark-window .hark-shell {")
            .nth(1)
            .unwrap()
            .split("}\n")
            .next()
            .unwrap();
        assert!(
            shell_rule.contains("background-color: rgba(36, 40, 59, 1);"),
            "{shell_rule}"
        );
    }
}
