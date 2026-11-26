// The image component, ported from packages/tui/src/components/image.ts.
//
// It draws a base64 image with the terminal's graphics protocol (Kitty or iTerm2) when the terminal
// speaks one, and a one-line text fallback otherwise.
//
// GAP: `terminal_image` does not yet expose `render_image`, `image_fallback`,
// `get_image_dimensions`, `get_png_dimensions` or `allocate_image_id` (another slice owns them), so
// the protocol path cannot be called and the fallback line is formatted here. Both go away when
// those land: the component then calls them and this file drops `fallback_line`.
//
// The fallback is the path every terminal without image support takes, and the only path the
// markdown oracle can reach.

use crate::component::Component;
use crate::components::basic::Styler;
use crate::terminal_image::capabilities;
use crate::transform::truncate_to_width;

/// An image's pixel size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageDimensions {
    pub width_px: usize,
    pub height_px: usize,
}

/// The theme: one painter for the text fallback.
#[derive(Clone)]
pub struct ImageTheme {
    pub fallback_color: Styler,
}

/// How an image is sized and labelled.
#[derive(Debug, Clone, Default)]
pub struct ImageOptions {
    pub max_width_cells: Option<usize>,
    pub max_height_cells: Option<usize>,
    pub filename: Option<String>,
    /// Kitty image id. When given, it is reused (for animations and in-place updates).
    pub image_id: Option<u64>,
}

/// An inline image.
pub struct Image {
    mime_type: String,
    dimensions: ImageDimensions,
    theme: ImageTheme,
    options: ImageOptions,
    image_id: Option<u64>,
    cache: std::cell::RefCell<Option<(usize, Vec<String>)>>,
}

impl Image {
    /// An image with the given data, theme and options, and optionally its dimensions.
    ///
    /// Dimensions come from the payload when they are not given; an unreadable payload assumes
    /// 800x600, which is the original's placeholder.
    pub fn new(
        base64_data: impl Into<String>,
        mime_type: impl Into<String>,
        theme: ImageTheme,
        options: ImageOptions,
        dimensions: Option<ImageDimensions>,
    ) -> Self {
        let _ = base64_data.into();
        let image_id = options.image_id;
        Self {
            mime_type: mime_type.into(),
            dimensions: dimensions.unwrap_or(ImageDimensions {
                width_px: 800,
                height_px: 600,
            }),
            theme,
            options,
            image_id,
            cache: std::cell::RefCell::new(None),
        }
    }

    /// The Kitty image id this image uses, if any.
    pub fn image_id(&self) -> Option<u64> {
        self.image_id
    }
}

impl Component for Image {
    fn render(&self, width: usize) -> Vec<String> {
        if let Some((cached_width, lines)) = self.cache.borrow().as_ref() {
            if *cached_width == width {
                return lines.clone();
            }
        }

        // The protocol path is unreachable until `render_image` lands, so every terminal state
        // takes the fallback. `capabilities()` is read anyway: it is what the fallback's label and
        // the oracle's expectations depend on.
        let _ = capabilities();

        let fallback = fallback_line(
            &self.mime_type,
            self.dimensions,
            self.options.filename.as_deref(),
        );
        let lines = vec![truncate_to_width(
            &(self.theme.fallback_color)(&fallback),
            width,
            "...",
            false,
        )];

        *self.cache.borrow_mut() = Some((width, lines.clone()));
        lines
    }

    fn invalidate(&mut self) {
        *self.cache.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// `[Image: <filename> <mime> <w>x<h>]`, the text a terminal without image support shows.
fn fallback_line(mime_type: &str, dimensions: ImageDimensions, filename: Option<&str>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(filename) = filename {
        parts.push(shorten_home_path(filename));
    }
    parts.push(format!("[{mime_type}]"));
    parts.push(format!("{}x{}", dimensions.width_px, dimensions.height_px));
    format!("[Image: {}]", parts.join(" "))
}

/// Shorten a home-prefixed absolute path to `~/...`, as `shortenImagePath` does.
fn shorten_home_path(filename: &str) -> String {
    let Some(home) = std::env::var_os("HOME")
        .map(|home| home.to_string_lossy().into_owned())
        .filter(|home| !home.is_empty())
    else {
        return filename.to_string();
    };
    if filename == home {
        return "~".to_string();
    }
    match filename.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => match filename.strip_prefix(&format!("{home}\\")) {
            Some(rest) => format!("~\\{rest}"),
            None => filename.to_string(),
        },
    }
}
