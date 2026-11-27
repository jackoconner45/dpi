// The image component, ported from packages/tui/src/components/image.ts.
//
// It draws a base64 image with the terminal's graphics protocol (Kitty or iTerm2) when the terminal
// speaks one, and a one-line text fallback otherwise. `terminal_image` owns the protocol encoding,
// capability detection and the fallback label; this module is the component around them.
//
// `set_image_transcoder` is the original's `setImageTranscoder`: a host that has an image decoder
// registers one converter for non-PNG payloads, and every image converts through it. The original
// keeps one module-level registration plus a least-recently-used cache of 32 results keyed by the
// source bytes, and clears the cache when a new transcoder is set; both are reproduced here. A
// payload that failed to convert is cached as a failure, so a burst of the same bad image does not
// retry it 32 times.

use crate::component::Component;
use crate::components::basic::Styler;
use crate::terminal_image::{
    ImageProtocol, ImageRenderOptions, allocate_image_id, capabilities, cell_size,
    get_image_dimensions, image_fallback, render_image,
};
use crate::transform::truncate_to_width;
use std::cell::RefCell;

// Re-exported because the component's public surface takes and returns it: a caller building an
// `Image` needs the dimensions type to describe the image it is placing. It is re-exported here
// rather than imported above because both would bind the same name.
pub use crate::terminal_image::ImageDimensions;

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
    /// An image ID to reuse, for animations and in-place updates.
    pub image_id: Option<u64>,
}

/// `ImageTranscoder`: converts a non-PNG payload to PNG for Kitty terminals.
pub type ImageTranscoder = Box<dyn Fn(&str, &str) -> Option<String>>;

thread_local! {
    /// The registered transcoder, mirroring the original's module-level binding.
    static IMAGE_TRANSCODER: RefCell<Option<ImageTranscoder>> = const { RefCell::new(None) };
    /// Results keyed by the source bytes, least recently used first, capped at 32.
    static PNG_CACHE: RefCell<Vec<(String, Option<String>)>> = const { RefCell::new(Vec::new()) };
}

/// Register the converter used for non-PNG images on Kitty terminals, which only accept PNG.
///
/// Without one, such an image renders its text fallback. Setting `None`, or setting a different
/// transcoder, clears the cache: a cached conversion belongs to the transcoder that produced it.
pub fn set_image_transcoder(transcoder: Option<ImageTranscoder>) {
    IMAGE_TRANSCODER.with(|slot| *slot.borrow_mut() = transcoder);
    PNG_CACHE.with(|cache| cache.borrow_mut().clear());
}

/// The PNG for `base64_data`, through the registered transcoder and its cache.
///
/// `None` when no transcoder is registered or the conversion failed. A failure is cached, so a bad
/// payload is converted once rather than on every frame.
fn to_png(base64_data: &str, mime_type: &str) -> Option<String> {
    PNG_CACHE.with(|cache| {
        let cached = {
            let mut entries = cache.borrow_mut();
            match entries.iter().position(|(key, _)| key == base64_data) {
                Some(position) => {
                    // Refresh the entry so it moves to the most-recently-used end.
                    let entry = entries.remove(position);
                    let value = entry.1.clone();
                    entries.push(entry);
                    Some(value)
                }
                None => None,
            }
        };
        if let Some(value) = cached {
            return value;
        }
        let converted = IMAGE_TRANSCODER.with(|slot| {
            slot.borrow()
                .as_ref()
                .and_then(|transcoder| transcoder(base64_data, mime_type))
        });
        let mut entries = cache.borrow_mut();
        entries.push((base64_data.to_string(), converted.clone()));
        if entries.len() > 32 {
            entries.remove(0);
        }
        converted
    })
}

/// An inline image.
pub struct Image {
    base64_data: String,
    mime_type: String,
    dimensions: ImageDimensions,
    theme: ImageTheme,
    options: ImageOptions,
    /// The Kitty image ID, allocated on the first successful render when the caller gave none.
    ///
    /// `render` takes `&self` in this port, so the ID lives behind a `RefCell`; the original
    /// assigns the field in place.
    image_id: std::cell::RefCell<Option<u64>>,
    /// Converted PNG data for Kitty. A failure is not stored, so a later transcoder could retry.
    png_data: Option<String>,
    cache: std::cell::RefCell<Option<(usize, Vec<String>)>>,
}

impl Image {
    /// An image with the given payload, theme and options, and optionally its pixel size.
    ///
    /// The size is read from the payload when it is not given; a payload whose header cannot be read
    /// assumes 800x600, which is the original's placeholder.
    pub fn new(
        base64_data: impl Into<String>,
        mime_type: impl Into<String>,
        theme: ImageTheme,
        options: ImageOptions,
        dimensions: Option<ImageDimensions>,
    ) -> Self {
        let base64_data = base64_data.into();
        let mime_type = mime_type.into();
        let dimensions = dimensions
            .or_else(|| get_image_dimensions(&base64_data, &mime_type))
            .unwrap_or(ImageDimensions {
                width_px: 800,
                height_px: 600,
            });
        let image_id = std::cell::RefCell::new(options.image_id);
        Self {
            base64_data,
            mime_type,
            dimensions,
            theme,
            options,
            image_id,
            png_data: None,
            cache: std::cell::RefCell::new(None),
        }
    }

    /// An image whose payload the host has already transcoded to PNG, for Kitty terminals.
    ///
    /// The original reaches the same state through `setImageTranscoder`; a host that decodes images
    /// passes the PNG here instead of installing a callback.
    pub fn set_png_data(&mut self, png_data: impl Into<String>) {
        self.png_data = Some(png_data.into());
        *self.cache.borrow_mut() = None;
    }

    /// The image ID this image draws with, if one has been assigned.
    pub fn image_id(&self) -> Option<u64> {
        *self.image_id.borrow()
    }
}

impl Component for Image {
    fn render(&self, width: usize) -> Vec<String> {
        if let Some((cached_width, lines)) = self.cache.borrow().as_ref() {
            if *cached_width == width {
                return lines.clone();
            }
        }

        let max_width = (width.saturating_sub(2))
            .min(self.options.max_width_cells.unwrap_or(60))
            .max(1) as f64;
        let cell = cell_size();
        // The default height is how tall the widest cell column is in pixels.
        let default_max_height = ((max_width * cell.width_px as f64) / cell.height_px as f64)
            .ceil()
            .max(1.0);
        let max_height = self
            .options
            .max_height_cells
            .map(|height| height as f64)
            .unwrap_or(default_max_height);

        let caps = capabilities();
        let mut data = self.base64_data.clone();
        let mut dimensions = self.dimensions;
        if caps.images == Some(ImageProtocol::Kitty) && self.mime_type != "image/png" {
            // The original sets `data` to `null` when there is no transcoded PNG; an empty string
            // means the same "nothing to draw" here, and both fall through to the fallback. A
            // caller-supplied `set_png_data` wins over the registered transcoder, which is the
            // original's order too: it assigns `pngData` and only converts when it is still null.
            data = match &self.png_data {
                Some(png) => png.clone(),
                None => to_png(&self.base64_data, &self.mime_type).unwrap_or_default(),
            };
            // Conversion may apply EXIF rotation, so prefer the PNG's own dimensions.
            if !data.is_empty() {
                if let Some(png_dimensions) = crate::terminal_image::get_png_dimensions(&data) {
                    dimensions = png_dimensions;
                }
            }
        }

        // A Kitty placement needs an ID; the original allocates one lazily and keeps it.
        let mut image_id = self.image_id();
        if caps.images == Some(ImageProtocol::Kitty) && image_id.is_none() {
            image_id = Some(allocate_image_id());
            *self.image_id.borrow_mut() = image_id;
        }
        let result = if caps.images.is_some() && !data.is_empty() {
            render_image(
                &data,
                dimensions,
                &ImageRenderOptions {
                    max_width_cells: Some(max_width),
                    max_height_cells: Some(max_height),
                    image_id,
                    move_cursor: Some(false),
                    preserve_aspect_ratio: None,
                },
            )
        } else {
            None
        };

        let lines = match result {
            Some(result) => {
                // Store the ID the image was actually drawn with, for later cleanup.
                if result.image_id.is_some() {
                    *self.image_id.borrow_mut() = result.image_id;
                }
                if caps.images == Some(ImageProtocol::Kitty) {
                    // For Kitty, C=1 prevents cursor movement, so the sequence is the first row and
                    // the blank rows after it are what the TUI counts.
                    let mut lines = vec![result.sequence];
                    for _ in 0..result.rows.saturating_sub(1) {
                        lines.push(String::new());
                    }
                    lines
                } else {
                    // The first (rows-1) lines are empty and cleared before the image is drawn. The
                    // last line moves the cursor back up, draws the image, then moves back down so
                    // the TUI's cursor accounting stays inside the scroll area.
                    let mut lines: Vec<String> = vec![String::new(); result.rows.saturating_sub(1)];
                    let row_offset = result.rows.saturating_sub(1);
                    let move_up = if row_offset > 0 {
                        format!("\x1b[{row_offset}A")
                    } else {
                        String::new()
                    };
                    lines.push(format!("{move_up}{}", result.sequence));
                    lines
                }
            }
            None => {
                let fallback = image_fallback(
                    &self.mime_type,
                    Some(self.dimensions),
                    self.options.filename.as_deref(),
                );
                vec![truncate_to_width(
                    &(self.theme.fallback_color)(&fallback),
                    width,
                    "...",
                    false,
                )]
            }
        };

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_image::{
        CellSize, ImageProtocol, TerminalCapabilities, set_capabilities, set_cell_dimensions,
    };
    use std::rc::Rc;

    /// A valid 4x3 PNG, so the component reads the real header instead of the placeholder.
    const PNG_4X3: &str = "iVBORw0KGgoAAAANSUhEUgAAAAQAAAADCAIAAAA7ljmRAAAADElEQVR4nGNgIAoAAAAnAAHKRxGqAAAAAElFTkSuQmCC";

    fn theme() -> ImageTheme {
        ImageTheme {
            fallback_color: Rc::new(|text| text.to_string()),
        }
    }

    fn reset() {
        set_capabilities(TerminalCapabilities::default());
        set_cell_dimensions(CellSize {
            width_px: 9,
            height_px: 18,
        });
    }

    #[test]
    fn the_payload_header_sizes_the_image() {
        let image = Image::new(PNG_4X3, "image/png", theme(), ImageOptions::default(), None);
        assert_eq!(
            image.dimensions,
            ImageDimensions {
                width_px: 4,
                height_px: 3
            }
        );
        // An unreadable payload falls back to the original's 800x600 placeholder.
        let image = Image::new("AAAA", "image/png", theme(), ImageOptions::default(), None);
        assert_eq!(
            image.dimensions,
            ImageDimensions {
                width_px: 800,
                height_px: 600
            }
        );
    }

    #[test]
    fn a_kitty_image_allocates_and_keeps_an_id() {
        reset();
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: false,
            hyperlinks: false,
        });
        let image = Image::new(PNG_4X3, "image/png", theme(), ImageOptions::default(), None);
        assert_eq!(image.image_id(), None);
        let lines = image.render(20);
        assert!(lines[0].contains("\x1b_G"));
        let allocated = image
            .image_id()
            .expect("an id is allocated on the first draw");
        assert!(allocated > 0 && allocated <= 0xffff_fffe);

        // A later render reuses the id, so the terminal replaces the placement instead of stacking.
        let again = image.render(20);
        assert!(again[0].contains(&format!("i={allocated}")));
        assert_eq!(image.image_id(), Some(allocated));
        reset();
    }

    #[test]
    fn an_iterm2_image_puts_the_sequence_on_the_last_row() {
        reset();
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Iterm2),
            true_color: false,
            hyperlinks: false,
        });
        // A tall payload at two cells wide and six tall reserves several rows.
        let image = Image::new(
            PNG_4X3,
            "image/png",
            theme(),
            ImageOptions {
                max_width_cells: Some(2),
                max_height_cells: Some(6),
                ..ImageOptions::default()
            },
            Some(ImageDimensions {
                width_px: 100,
                height_px: 400,
            }),
        );
        let lines = image.render(40);
        assert!(
            lines.len() > 1,
            "the reservation must span more than one row"
        );
        // The rows above the image are blank, and the last one moves the cursor back up over them
        // before drawing.
        for line in &lines[..lines.len() - 1] {
            assert_eq!(line, "");
        }
        assert!(
            lines[lines.len() - 1]
                .starts_with(&format!("\x1b[{}A\x1b]1337;File=", lines.len() - 1))
        );
        // iTerm2 places nothing, so no id is allocated.
        assert_eq!(image.image_id(), None);
        reset();
    }

    #[test]
    fn without_a_protocol_the_fallback_labelling_is_used() {
        reset();
        let image = Image::new(
            PNG_4X3,
            "image/png",
            theme(),
            ImageOptions {
                filename: Some("/tmp/a.png".to_string()),
                ..ImageOptions::default()
            },
            None,
        );
        assert_eq!(
            image.render(80),
            vec!["[Image: /tmp/a.png [image/png] 4x3]"]
        );
        // The fallback is truncated to the width, like every other component line.
        let narrow = image.render(10);
        assert_eq!(crate::width::visible_width(&narrow[0]), 10);
    }

    #[test]
    fn invalidate_redraws_after_a_capability_change() {
        reset();
        let mut image = Image::new(PNG_4X3, "image/png", theme(), ImageOptions::default(), None);
        assert!(image.render(20)[0].starts_with("[Image:"));
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            true_color: false,
            hyperlinks: false,
        });
        // The cached frame is still the fallback until the component is invalidated.
        assert!(image.render(20)[0].starts_with("[Image:"));
        image.invalidate();
        assert!(image.render(20)[0].contains("\x1b_G"));
        reset();
    }

    #[test]
    fn a_registered_transcoder_converts_a_non_png_for_kitty() {
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            ..TerminalCapabilities::default()
        });
        set_image_transcoder(Some(Box::new(|_data, mime| {
            (mime == "image/jpeg").then(|| PNG_4X3.to_string())
        })));
        let image = Image::new(
            "jpeg-bytes",
            "image/jpeg",
            theme(),
            ImageOptions::default(),
            None,
        );
        let rendered = image.render(20).join("\n");
        // The converted PNG is what travels on the wire, not the JPEG payload.
        assert!(
            rendered.contains("\x1b_G"),
            "kitty payload expected: {rendered:?}"
        );
        set_image_transcoder(None);
        reset();
    }

    #[test]
    fn the_transcoder_runs_once_per_payload_and_its_cache_clears_on_change() {
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            ..TerminalCapabilities::default()
        });
        let conversions = Rc::new(std::cell::Cell::new(0));
        let counted = Rc::clone(&conversions);
        set_image_transcoder(Some(Box::new(move |_data, _mime| {
            counted.set(counted.get() + 1);
            Some(PNG_4X3.to_string())
        })));

        for _ in 0..3 {
            let image = Image::new(
                "same-bytes",
                "image/jpeg",
                theme(),
                ImageOptions::default(),
                None,
            );
            image.render(20);
        }
        // Three images, one payload: the cache answered the second and third.
        assert_eq!(conversions.get(), 1);

        // A new registration clears it, so the next render converts again.
        set_image_transcoder(Some(Box::new(|_data, _mime| Some(PNG_4X3.to_string()))));
        let image = Image::new(
            "same-bytes",
            "image/jpeg",
            theme(),
            ImageOptions::default(),
            None,
        );
        image.render(20);

        set_image_transcoder(None);
        reset();
    }

    #[test]
    fn without_a_transcoder_a_non_png_renders_the_fallback() {
        set_capabilities(TerminalCapabilities {
            images: Some(ImageProtocol::Kitty),
            ..TerminalCapabilities::default()
        });
        set_image_transcoder(None);
        let image = Image::new(
            "jpeg-bytes",
            "image/jpeg",
            theme(),
            ImageOptions::default(),
            None,
        );
        let rendered = image.render(20).join("\n");
        assert!(
            !rendered.contains("\x1b_G"),
            "no kitty payload without a transcoder"
        );
        reset();
    }
}
