// Lazy launcher helpers for fullscreen 3D easter eggs, ported from
// `modes/interactive/components/easter-egg-3d.lazy.ts`.

use crate::modes::interactive::components::easter_egg_3d::{EasterEgg3dAnimation, EasterEgg3dKind};

/// Prepares the 3D dpi logo animation lifting off `(column, row)` in fullscreen mode.
#[must_use]
pub fn play_pi_logo_3d(
    is_fullscreen: bool,
    has_overlay: bool,
    screen: Vec<String>,
    terminal_rows: usize,
    column: usize,
    row: usize,
    on_done: Box<dyn FnMut()>,
) -> Option<EasterEgg3dAnimation> {
    if !is_fullscreen || has_overlay {
        return None;
    }
    Some(EasterEgg3dAnimation::for_kind(
        EasterEgg3dKind::DpiLogo { column, row },
        screen,
        terminal_rows,
        on_done,
    ))
}

/// Prepares the 3D Armin animation when fullscreen mode is active (`None` otherwise so callers fall back inline).
#[must_use]
pub fn play_armin_3d(
    is_fullscreen: bool,
    has_overlay: bool,
    screen: Vec<String>,
    terminal_rows: usize,
    on_done: Box<dyn FnMut()>,
) -> Option<EasterEgg3dAnimation> {
    if !is_fullscreen || has_overlay {
        return None;
    }
    Some(EasterEgg3dAnimation::for_kind(
        EasterEgg3dKind::Armin,
        screen,
        terminal_rows,
        on_done,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_fullscreen_or_overlay_declines_3d_egg() {
        assert!(play_armin_3d(false, false, Vec::new(), 24, Box::new(|| {})).is_none());
        assert!(play_armin_3d(true, true, Vec::new(), 24, Box::new(|| {})).is_none());
        assert!(play_armin_3d(true, false, Vec::new(), 24, Box::new(|| {})).is_some());
    }
}
