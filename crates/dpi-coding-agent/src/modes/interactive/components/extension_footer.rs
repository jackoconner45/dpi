//! The footer slot when an extension installs its own component, `ctx.ui.setFooter()`.
//!
//! `interactive-mode.ts` keeps a `footerContainer`: the built-in `SessionFooter` is one child and a
//! custom footer replaces it. Here the container is this wrapper - the built-in footer stays mounted
//! underneath, and each frame either draws the extension's component or falls through to it.
//!
//! The extension's component is built once by its factory (the prelude memoises it, so a footer's
//! animation and subscriptions survive across frames), and asked for `render(width)` at the width the
//! footer is drawn at, which is what a `dpi-tui` component receives. Its lines are rebuilt from the
//! tree the renderer bridge answers, the same way a factory widget's are.
//!
//! A factory that throws or answers nothing draws no footer rows at all, which is what the original
//! does when its container holds a child that renders nothing - the caller's frame then has no footer
//! block, not a stale built-in one.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::component::{Component, SharedComponent};

use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::extensions::js::extension_render_tree::component_from_render_tree;
use crate::modes::interactive::components::footer::SessionFooter;

/// The footer slot: an extension's component when one is installed, the built-in footer otherwise.
pub struct ExtensionFooter {
    built_in: Rc<RefCell<SessionFooter>>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
}

impl ExtensionFooter {
    /// A slot drawing `built_in`, which `extensions` may replace.
    #[must_use]
    pub fn new(
        built_in: Rc<RefCell<SessionFooter>>,
        extensions: Option<Arc<ExtensionRuntimeBinding>>,
    ) -> Self {
        Self {
            built_in,
            extensions,
        }
    }

    /// The extension's footer lines at `width`, or `None` when no custom footer is installed.
    fn extension_lines(&self, width: usize) -> Option<Vec<String>> {
        let extensions = self.extensions.as_ref()?;
        // `footerFactory` is the key `setFooter(factory)` writes and `setFooter(undefined)` removes.
        if !extensions.ui_state().contains_key("footerFactory") {
            return None;
        }
        let mut options = JsonObject::new();
        options.insert("expanded", false);
        options.insert("outputPad", 1_u64);
        options.insert("width", u64::try_from(width).unwrap_or(u64::MAX));
        let answer = extensions.render_extension(
            "footer",
            "footer",
            &JsonValue::Null,
            &JsonValue::Object(options),
        )?;
        let component = component_from_render_tree(&answer)?;
        Some(component.borrow().render(width))
    }
}

impl Component for ExtensionFooter {
    fn render(&self, width: usize) -> Vec<String> {
        match self.extension_lines(width) {
            Some(lines) => lines,
            // No custom footer, or one that answered no component: the built-in footer draws.
            None => self.built_in.borrow().render(width),
        }
    }

    fn invalidate(&mut self) {
        self.built_in.borrow_mut().invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The footer slot as the renderer mounts it.
#[must_use]
pub fn extension_footer_component(
    built_in: Rc<RefCell<SessionFooter>>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
) -> SharedComponent {
    Rc::new(RefCell::new(ExtensionFooter::new(built_in, extensions))) as SharedComponent
}
