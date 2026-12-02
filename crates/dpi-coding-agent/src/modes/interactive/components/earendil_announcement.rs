// Earendil announcement banner, ported from `modes/interactive/components/earendil-announcement.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::base64::base64_encode;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Styler, Text};
use dpi_tui::components::image::{Image, ImageOptions, ImageTheme};

use crate::config::get_bundled_interactive_asset_path;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;

const BLOG_URL: &str = "https://mariozechner.at/posts/2026-04-08-ive-sold-out/";
const IMAGE_FILENAME: &str = "clankolas.png";

/// Renders the one-time Earendil announcement banner.
pub struct EarendilAnnouncementComponent {
    container: Container,
}

impl EarendilAnnouncementComponent {
    /// Constructs the announcement card, optionally embedding `clankolas.png` when available.
    #[must_use]
    pub fn new(asset_bytes: Option<&[u8]>) -> Self {
        let theme = current_theme();
        let accent_style: Styler = {
            let t = std::sync::Arc::clone(&theme);
            Rc::new(move |text: &str| t.fg("accent", text))
        };
        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(DynamicBorder::with_style(Rc::clone(
            &accent_style,
        )))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.bold(&theme.fg("accent", "dpi has joined Earendil")),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("muted", "Read the blog post:"),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("mdLink", BLOG_URL),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let loaded_bytes = asset_bytes.map(<[u8]>::to_vec).or_else(|| {
            let pkg_dir = crate::config::get_crate_dir();
            let path = get_bundled_interactive_asset_path(&pkg_dir, IMAGE_FILENAME);
            std::fs::read(path).ok()
        });
        if let Some(bytes) = loaded_bytes {
            let b64 = base64_encode(&bytes);
            let muted_theme = std::sync::Arc::clone(&theme);
            container.add_child(Rc::new(RefCell::new(Image::new(
                b64,
                "image/png",
                ImageTheme {
                    fallback_color: Rc::new(move |text| muted_theme.fg("muted", text)),
                },
                ImageOptions {
                    max_width_cells: Some(56),
                    filename: Some(IMAGE_FILENAME.to_owned()),
                    ..ImageOptions::default()
                },
                None,
            ))) as SharedComponent);
            container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        }

        container.add_child(
            Rc::new(RefCell::new(DynamicBorder::with_style(accent_style))) as SharedComponent,
        );
        Self { container }
    }
}

impl Default for EarendilAnnouncementComponent {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Component for EarendilAnnouncementComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_announcement_text_and_url() {
        let comp = EarendilAnnouncementComponent::default();
        let text = comp.render(80).join("\n");
        assert!(text.contains("dpi has joined Earendil"));
        assert!(text.contains(BLOG_URL));
    }
}
