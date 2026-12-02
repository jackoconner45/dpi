// Animated brand colours for partner providers' names in selectors.
//
// `provider-brand.ts` is 73 lines and two animations:
//
//   * **Radius shimmers.** Its four logo colours stream left to right across the name, each band blending
//     into the next through a smoothstep so the bands stay recognizable rather than washing together.
//   * **OpenRouter glows.** Its brand colour breathes between a base and a brighter peak on a 2.4 second
//     cosine, and the colour depends on the theme's appearance: lime on dark, violet on light, where lime
//     would be unreadable.
//
// Both are pure functions of `elapsed_ms`, which is what makes them testable: the animation is the
// caller's clock, not this module's. `startBrandAnimation` drives a timer in the original; here the host
// supplies the tick, for the same reason the countdown does.

use dpi_tui::colors::ColorMixSpace;
use dpi_tui::colors::{
    Color, color_to_oklch, foreground_ansi, mix_colors, oklch_color, parse_color,
};

use crate::modes::interactive::theme::theme::{Theme, ThemeAppearance};
use crate::radius::RADIUS_PROVIDER_ID;

/// Colours `text` for the animation time `elapsed_ms`.
pub type ProviderBrandStyle = fn(&str, f64, &Theme) -> String;

/// The animated style of a provider's name, or `None` when it has none.
#[must_use]
pub fn provider_brand_style(provider_id: &str) -> Option<ProviderBrandStyle> {
    if provider_id == RADIUS_PROVIDER_ID {
        return Some(radius_shimmer);
    }
    if provider_id == "openrouter" {
        return Some(open_router_glow);
    }
    None
}

/// The four colours of the Radius logo, in the order they stream across the text.
fn radius_colors() -> [Color; 4] {
    // Parsed per call rather than held in a `static`: `parse_color` returns a `Result` and is cheap, and a
    // lazily-initialized static would need a lock for four hex constants.
    [
        parse_color("#4d9abf").expect("a literal hex colour parses"),
        parse_color("#83ccd2").expect("a literal hex colour parses"),
        parse_color("#f1be57").expect("a literal hex colour parses"),
        parse_color("#f09082").expect("a literal hex colour parses"),
    ]
}

/// Width of each colour band, in characters.
const CHARS_PER_COLOR: f64 = 4.0;
/// How fast the bands move, in characters per second.
const CHARS_PER_SECOND: f64 = 10.0;

/// Colours `text` with the Radius logo colours flowing left to right.
///
/// The position is taken modulo the cycle, and the double modulo keeps it positive for a negative offset -
/// a caller that starts its clock before zero must not get a negative band.
#[must_use]
pub fn radius_shimmer(text: &str, elapsed_ms: f64, theme: &Theme) -> String {
    let mode = theme.color_mode();
    let colors = radius_colors();
    let cycle = colors.len() as f64 * CHARS_PER_COLOR;
    let offset = (elapsed_ms / 1000.0) * CHARS_PER_SECOND;
    let mut result = String::new();
    for (index, character) in text.chars().enumerate() {
        let position = (index as f64 - offset).rem_euclid(cycle);
        let band = (position / CHARS_PER_COLOR).floor() as usize;
        let t = position / CHARS_PER_COLOR - band as f64;
        // Smoothstep keeps each band recognizable while still blending into the next one.
        let amount = t * t * (3.0 - 2.0 * t);
        let from = colors[band % colors.len()];
        let to = colors[(band + 1) % colors.len()];
        if let Ok(mixed) = mix_colors(from, to, amount, ColorMixSpace::Srgb) {
            result.push_str(&foreground_ansi(mixed, mode));
        }
        result.push(character);
    }
    format!("{result}\x1b[39m")
}

/// OpenRouter's brand colours per theme appearance.
///
/// Lime reads on a dark background and violet on a light one, where lime would be unreadable. The glow
/// breathes between `base` and the brighter `peak`.
fn open_router_glow_colors(appearance: Option<ThemeAppearance>) -> (Color, Color) {
    let (base, peak) = match appearance {
        Some(ThemeAppearance::Light) => ("#5d32e1", "#8f6bff"),
        // Dark is the fallback: a theme that cannot say is assumed dark, which is what the original's
        // `theme.appearance` resolves to after detection.
        Some(ThemeAppearance::Dark) | None => ("#c6f243", "#efffb0"),
    };
    (
        parse_color(base).expect("a literal hex colour parses"),
        parse_color(peak).expect("a literal hex colour parses"),
    )
}

/// One glow period, in milliseconds.
const GLOW_PERIOD_MS: f64 = 2400.0;

/// Colours `text` in OpenRouter's brand colour, slowly brightening and dimming.
///
/// The amount is a raised cosine, which starts at its dimmest and returns there every period, so an
/// animation started at zero is at `base` rather than mid-breath.
#[must_use]
pub fn open_router_glow(text: &str, elapsed_ms: f64, theme: &Theme) -> String {
    let (base, peak) = open_router_glow_colors(theme.appearance());
    let amount = (1.0 - (2.0 * std::f64::consts::PI * elapsed_ms / GLOW_PERIOD_MS).cos()) / 2.0;
    // OKLCH, not sRGB: interpolating two saturated colours in sRGB passes through a muddy middle, which
    // is what the original avoids by mixing in OKLCH.
    let color = mix_colors(base, peak, amount, ColorMixSpace::Oklch).unwrap_or(base);
    format!(
        "{}{text}\x1b[39m",
        foreground_ansi(color, theme.color_mode())
    )
}

/// The animation frame interval, in milliseconds.
pub const ANIMATION_FRAME_MS: u64 = 50;

/// The lightness of a colour, exposed for tests and for a caller that wants to check a mix.
#[must_use]
pub fn lightness(color: Color) -> f64 {
    color_to_oklch(color).l
}

/// An OKLCH colour, exposed so a test can build one without naming `dpi-tui` directly.
#[must_use]
pub fn oklch(l: f64, c: f64, h: f64) -> Option<Color> {
    oklch_color(l, c, h).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn strip_ansi(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    #[test]
    fn a_provider_without_a_brand_has_no_style() {
        assert!(provider_brand_style("anthropic").is_none());
        assert!(provider_brand_style(RADIUS_PROVIDER_ID).is_some());
        assert!(provider_brand_style("openrouter").is_some());
    }

    #[test]
    fn the_shimmer_keeps_every_character() {
        let theme = default_theme();
        let styled = radius_shimmer("radius", 0.0, theme);
        assert_eq!(strip_ansi(&styled), "radius");
        assert!(
            styled.ends_with("\x1b[39m"),
            "the colour is reset at the end"
        );
    }

    #[test]
    fn the_shimmer_moves_over_time() {
        let theme = default_theme();
        let first = radius_shimmer("radius", 0.0, theme);
        // A quarter of a cycle later the colours have shifted.
        let later = radius_shimmer("radius", 400.0, theme);
        assert_ne!(first, later, "the bands must move");
        assert_eq!(strip_ansi(&later), "radius", "the text is unchanged");
    }

    #[test]
    fn a_negative_offset_still_colours_the_text() {
        // `Math.floor` of a negative position would index out of range without the modulo; the text must
        // still be complete and coloured.
        let theme = default_theme();
        let styled = radius_shimmer("radius", -1000.0, theme);
        assert_eq!(strip_ansi(&styled), "radius");
        assert!(styled.contains('\x1b'));
    }

    #[test]
    fn an_empty_name_produces_only_a_reset() {
        let theme = default_theme();
        assert_eq!(radius_shimmer("", 0.0, theme), "\x1b[39m");
    }

    #[test]
    fn the_glow_starts_dark_and_peaks_half_a_period_later() {
        let theme = default_theme();
        // At zero the raised cosine is 0, so the colour is `base`; at half a period it is 1, which is
        // `peak`. Comparing the escape sequences is enough: they differ only when the colour does.
        let at_zero = open_router_glow("x", 0.0, theme);
        let at_peak = open_router_glow("x", GLOW_PERIOD_MS / 2.0, theme);
        assert_ne!(at_zero, at_peak);
        assert_eq!(strip_ansi(&at_zero), "x");
    }

    #[test]
    fn the_glow_returns_to_its_start_after_one_period() {
        let theme = default_theme();
        let at_zero = open_router_glow("x", 0.0, theme);
        let after_period = open_router_glow("x", GLOW_PERIOD_MS, theme);
        assert_eq!(at_zero, after_period);
    }

    #[test]
    fn a_light_theme_uses_the_violet_form() {
        // Lime on a light background is unreadable, which is the whole reason for two palettes.
        let (dark_base, _) = open_router_glow_colors(Some(ThemeAppearance::Dark));
        let (light_base, _) = open_router_glow_colors(Some(ThemeAppearance::Light));
        assert_ne!(dark_base, light_base);
        // The violet is the darker of the two, and neither is near-white.
        assert!(
            lightness(light_base) < lightness(dark_base),
            "the violet base is darker than the lime base"
        );
        assert!(lightness(dark_base) > 0.6, "the lime is bright");
    }

    #[test]
    fn an_undeclared_appearance_falls_back_to_the_dark_palette() {
        let (implicit, _) = open_router_glow_colors(None);
        let (dark, _) = open_router_glow_colors(Some(ThemeAppearance::Dark));
        assert_eq!(implicit, dark);
    }
}
