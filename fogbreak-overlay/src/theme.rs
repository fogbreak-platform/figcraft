//! Fogbreak Tidal Strata palette and typography overlay backed by `fogbreak-craft-theme`.

use egui::{Color32, Context, CornerRadius, Stroke, Visuals};
use fogbreak_craft_theme::{
    CARMEL_STONE_HEX, CARMEL_STONE_RGB, EmbeddedChrome, FOGBREAK_TEAL_RGB, FONT_FAMILY_MONO,
    FONT_FAMILY_SANS, MIN_FONT_SIZE_PX, MONTEREY_SHALE_HEX, MONTEREY_SHALE_RGB, ThemePalette,
    clamp_font_size, palette,
};

pub const MONTEREY_SHALE: Color32 = Color32::from_rgb(
    MONTEREY_SHALE_RGB[0],
    MONTEREY_SHALE_RGB[1],
    MONTEREY_SHALE_RGB[2],
);
pub const CARMEL_STONE: Color32 = Color32::from_rgb(
    CARMEL_STONE_RGB[0],
    CARMEL_STONE_RGB[1],
    CARMEL_STONE_RGB[2],
);
pub const FOGBREAK_TEAL: Color32 = Color32::from_rgb(
    FOGBREAK_TEAL_RGB[0],
    FOGBREAK_TEAL_RGB[1],
    FOGBREAK_TEAL_RGB[2],
);
pub const THEME_HEX_DARK: &str = MONTEREY_SHALE_HEX;
pub const THEME_HEX_LIGHT: &str = CARMEL_STONE_HEX;
pub const SANS_FAMILY: &str = FONT_FAMILY_SANS;
pub const MONO_FAMILY: &str = FONT_FAMILY_MONO;
pub const MIN_FONT_PX: f32 = MIN_FONT_SIZE_PX;

fn c32(rgb: [u8; 3]) -> Color32 {
    Color32::from_rgb(rgb[0], rgb[1], rgb[2])
}

/// Resolve embedded vs standalone chrome policy for this surface.
pub fn chrome_policy(embedded: bool) -> EmbeddedChrome {
    if embedded {
        EmbeddedChrome::embedded()
    } else {
        EmbeddedChrome::standalone()
    }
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
    if let Some(doc) = web_sys::window().and_then(|w| w.document())
        && let Some(el) = doc.document_element()
    {
        let _ = el.set_attribute("data-theme", if dark { "dark" } else { "light" });
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = dark;
}

/// Apply the Fogbreak Tidal Strata palette and >= 12px typography floor to `ctx`.
pub fn apply_palette(ctx: &Context, dark: bool) {
    let tokens: ThemePalette = palette(dark);
    let bg = c32(tokens.background);
    let panel = c32(tokens.surface);
    let border = c32(tokens.border);
    let text = c32(tokens.text);
    let dim = c32(tokens.muted_text);
    let accent = c32(tokens.accent);

    let mut visuals = if dark { Visuals::dark() } else { Visuals::light() };
    visuals.panel_fill = panel;
    visuals.window_fill = bg;
    visuals.extreme_bg_color = bg;
    visuals.faint_bg_color = panel;
    visuals.window_stroke = Stroke::new(1.0, border);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.selection.bg_fill = accent;
    visuals.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.hyperlink_color = accent;
    visuals.widgets.noninteractive.bg_fill = panel;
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
    visuals.widgets.open.bg_fill = panel;
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, dim);
    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        for font_id in style.text_styles.values_mut() {
            font_id.size = clamp_font_size(font_id.size);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        MONO_FAMILY, SANS_FAMILY, THEME_HEX_DARK, THEME_HEX_LIGHT, chrome_policy,
        clamp_font_size,
    };

    #[test]
    fn theme_tokens_match_coastline_contract() {
        assert_eq!(THEME_HEX_DARK, "#18222F");
        assert_eq!(THEME_HEX_LIGHT, "#E8EEF3");
        assert_eq!(SANS_FAMILY, "Geist");
        assert_eq!(MONO_FAMILY, "Geist Mono");
        assert!(clamp_font_size(10.0) >= 12.0);
        assert!(chrome_policy(true).suppress_native_menus());
        assert!(!chrome_policy(false).suppress_native_menus());
    }
}
