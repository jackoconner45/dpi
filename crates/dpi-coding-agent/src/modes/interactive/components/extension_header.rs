//! The header slot when an extension installs its own component, `ctx.ui.setHeader()`.
//!
//! `interactive-mode.ts` keeps a `headerContainer` holding the built-in startup header; a custom
//! header replaces that child in place. Here the built-in header components stay mounted and this
//! wrapper draws the extension's component in their place, falling back to them when no custom header
//! is installed.
//!
//! The component is built once by its factory (the prelude memoises it, so a factory's own state
//! survives across frames) and asked for `render(width)` at the width the header is drawn at. A
//! factory that throws or answers nothing draws no header rows, which is what the original does with
//! a container child that renders nothing.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::component::{Component, SharedComponent};

use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::extensions::js::extension_render_tree::component_from_render_tree;

/// The header slot: an extension's component when one is installed, the built-in header otherwise.
pub struct ExtensionHeader {
    built_in: Vec<SharedComponent>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
}

impl ExtensionHeader {
    /// A slot drawing `built_in`, which `extensions` may replace.
    #[must_use]
    pub fn new(
        built_in: Vec<SharedComponent>,
        extensions: Option<Arc<ExtensionRuntimeBinding>>,
    ) -> Self {
        Self {
            built_in,
            extensions,
        }
    }

    /// The extension's header lines at `width`, or `None` when no custom header is installed.
    fn extension_lines(&self, width: usize) -> Option<Vec<String>> {
        let extensions = self.extensions.as_ref()?;
        // `headerFactory` is the key `setHeader(factory)` writes and `setHeader(undefined)` removes.
        if !extensions.ui_state().contains_key("headerFactory") {
            return None;
        }
        let mut options = JsonObject::new();
        options.insert("expanded", false);
        options.insert("outputPad", 1_u64);
        options.insert("width", u64::try_from(width).unwrap_or(u64::MAX));
        let answer = extensions.render_extension(
            "header",
            "header",
            &JsonValue::Null,
            &JsonValue::Object(options),
        )?;
        let component = component_from_render_tree(&answer)?;
        Some(component.borrow().render(width))
    }
}

impl Component for ExtensionHeader {
    fn render(&self, width: usize) -> Vec<String> {
        if let Some(lines) = self.extension_lines(width) {
            // The original swaps the header *component* inside `headerContainer`, not the container:
            // the blank rows above and below it stay. `header_children` is `[spacer, header, spacer]`,
            // so the edges are kept and only the middle is replaced. A visibility setting that
            // collapses the header to a single blank row has no edges to keep.
            if self.built_in.len() >= 3 {
                let mut out = Vec::new();
                out.extend(self.built_in[0].borrow().render(width));
                out.extend(lines);
                out.extend(
                    self.built_in[self.built_in.len() - 1]
                        .borrow()
                        .render(width),
                );
                return out;
            }
            return lines;
        }
        let mut lines = Vec::new();
        for child in &self.built_in {
            lines.extend(child.borrow().render(width));
        }
        lines
    }

    fn invalidate(&mut self) {
        for child in &self.built_in {
            child.borrow_mut().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The header slot as the renderer mounts it.
#[must_use]
pub fn extension_header_component(
    built_in: Vec<SharedComponent>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
) -> SharedComponent {
    Rc::new(RefCell::new(ExtensionHeader::new(built_in, extensions))) as SharedComponent
}
