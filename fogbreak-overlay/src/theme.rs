//! Fogbreak Tidal Strata palette overlay for egui backed by `fogbreak-craft-theme`.

use egui::{Color32, Context, CornerRadius, FontFamily, Stroke, Visuals};
use fogbreak_craft_theme::{
    CARMEL_STONE_HEX, FONT_FAMILY_MONO, FONT_FAMILY_SANS, MONTEREY_SHALE_HEX, ThemePalette,
    clamp_font_size, palette,
};

fn rgb([r, g, b]: [u8; 3]) -> Color32 {
    Color32::from_rgb(r, g, b)
}

#[cfg(target_arch = "wasm32")]
fn hex_color([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

/// Resolve initial dark mode from `?theme=dark|light` or browser media query.
pub fn initial_dark_mode() -> bool {
    #[cfg(target_arch = "wasm32")]
    if let Some(win) = web_sys::window() {
        if let Ok(search) = win.location().search()
            && let Ok(params) = web_sys::UrlSearchParams::new_with_str(&search)
            && let Some(t) = params.get("theme")
        {
            if t.eq_ignore_ascii_case("light") {
                return false;
            }
            if t.eq_ignore_ascii_case("dark") {
                return true;
            }
        }
        if let Ok(Some(mql)) = win.match_media("(prefers-color-scheme: dark)") {
            return mql.matches();
        }
    }
    false
}

/// Sync the HTML document's `data-theme` attribute so CSS matches egui.
pub fn sync_document_theme(dark: bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        if let Some(el) = doc.document_element() {
            let _ = el.set_attribute("data-theme", if dark { "dark" } else { "light" });
        }
        if let Some(body) = doc.body() {
            let p = palette(dark);
            let bg = if dark { MONTEREY_SHALE_HEX } else { CARMEL_STONE_HEX };
            let fg = hex_color(p.text);
            let style = body.style();
            let _ = style.set_property("background", bg);
            let _ = style.set_property("color", &fg);
            let _ = style.set_property("font-family", &format!("\"{FONT_FAMILY_SANS}\", system-ui, sans-serif"));
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = dark;
}

pub fn apply_typography(ctx: &Context) {
    ctx.all_styles_mut(|style| {
        for font_id in style.text_styles.values_mut() {
            font_id.size = clamp_font_size(font_id.size);
            if matches!(font_id.family, FontFamily::Monospace) {
                let _ = FONT_FAMILY_MONO;
            } else {
                let _ = FONT_FAMILY_SANS;
            }
        }
    });
}

fn apply_palette_tokens(visuals: &mut Visuals, p: ThemePalette) {
    let bg = rgb(p.background);
    let surface = rgb(p.surface);
    let border = rgb(p.border);
    let text = rgb(p.text);
    let muted = rgb(p.muted_text);
    let accent = rgb(p.accent);

    visuals.panel_fill = surface;
    visuals.window_fill = bg;
    visuals.extreme_bg_color = bg;
    visuals.faint_bg_color = surface;
    visuals.window_stroke = Stroke::new(1.0, border);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.hyperlink_color = accent;
    visuals.warn_fg_color = rgb(p.warn);
    visuals.error_fg_color = rgb(p.bad);
    visuals.widgets.noninteractive.bg_fill = surface;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.inactive.bg_fill = bg;
    visuals.widgets.inactive.weak_bg_fill = bg;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);
    visuals.widgets.hovered.bg_fill = accent.gamma_multiply(0.18);
    visuals.widgets.hovered.weak_bg_fill = accent.gamma_multiply(0.14);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, text);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);
    visuals.widgets.active.bg_fill = accent;
    visuals.widgets.active.weak_bg_fill = accent;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.open.bg_fill = surface;
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, muted);
}

/// Apply the Fogbreak Tidal Strata palette cleanly to `ctx`.
pub fn apply_palette(ctx: &Context, dark: bool) {
    let p = palette(dark);
    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    apply_palette_tokens(&mut visuals, p);
    ctx.set_visuals(visuals);
    apply_typography(ctx);
}
