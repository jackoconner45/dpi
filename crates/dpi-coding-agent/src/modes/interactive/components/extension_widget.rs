//! An extension widget whose content is a component factory, drawn through the renderer bridge.
//!
//! `ctx.ui.setWidget(key, (tui, theme) => component)` is the original's second widget form: the
//! factory runs in the extension's JavaScript and answers a `@earendil-works/pi-tui` component, which
//! the mode adds to its widget container (`interactive-mode.ts`'s `setExtensionWidget`). The port
//! cannot hold that component across the language boundary, so this is the one bridge there is: each
//! time the widget is drawn, ask the extension to build the component for the width the container is
//! about to draw it at (`__runRenderer("widget", key, …)`), and turn the tree it answers into real
//! `dpi_tui` components (`extension_render_tree`).
//!
//! ## Why the component, not the lines
//!
//! A widget factory's component usually renders from live state the extension owns - pi-subagents'
//! fleet card reads its roster on every `render(width)` - so a tree cached at `setWidget` time would
//! freeze the widget at whatever it showed then. Asking per draw is what keeps a running widget
//! current, and it is the same rule the transcript's renderer rows follow (`chat_viewport`).
//!
//! A factory that throws, or answers `undefined`, is `{ none: true }`: this draws no rows, which is
//! what the original does with a factory that returns nothing (its container gets no child).
//! `render_extension` is non-blocking, so a widget asked for during a dispatch draws nothing for that
//! frame rather than stalling the frame behind the handler.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::component::{Component, SharedComponent};

use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::extensions::js::extension_render_tree::component_from_render_tree;

/// One factory widget: the key that names it and the runtime that answers for it.
pub struct FactoryWidgetComponent {
    extensions: Arc<ExtensionRuntimeBinding>,
    key: String,
}

impl FactoryWidgetComponent {
    /// A widget for `key`, drawn by whichever extension registered that factory.
    #[must_use]
    pub fn new(extensions: Arc<ExtensionRuntimeBinding>, key: impl Into<String>) -> Self {
        Self {
            extensions,
            key: key.into(),
        }
    }
}

impl Component for FactoryWidgetComponent {
    fn render(&self, width: usize) -> Vec<String> {
        // The options the original's `render(width)` gets are the width alone: a widget component
        // reads live state itself, so there is no payload to hand it. `expanded`/`outputPad` keep the
        // renderer bridge's contract uniform.
        let mut options = JsonObject::new();
        options.insert("expanded", false);
        options.insert("outputPad", 1_u64);
        options.insert("width", u64::try_from(width).unwrap_or(u64::MAX));
        let Some(answer) = self.extensions.render_extension(
            "widget",
            &self.key,
            &JsonValue::Null,
            &JsonValue::Object(options),
        ) else {
            return Vec::new();
        };
        // `render_extension` answers the component's tree, not the `__host.uiRender` envelope: the
        // engine's thread has already unwrapped `{ tree }` / `{ none }` for the host side.
        let Some(component) = component_from_render_tree(&answer) else {
            return Vec::new();
        };
        component.borrow().render(width)
    }

    /// Nothing is cached across frames, so there is nothing to drop: the next draw asks the factory
    /// again, which is also what makes an extension's own `invalidate()` visible.
    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// A factory widget as the renderer mounts it.
#[must_use]
pub fn factory_widget_component(
    extensions: Arc<ExtensionRuntimeBinding>,
    key: &str,
) -> SharedComponent {
    Rc::new(RefCell::new(FactoryWidgetComponent::new(
        extensions,
        key.to_owned(),
    ))) as SharedComponent
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::ExtensionMode;

    /// A host with no extension at all answers no component, so the widget draws nothing rather than
    /// a placeholder row the original does not have.
    #[test]
    fn a_widget_nobody_registered_draws_no_rows() {
        let runtime = Arc::new(ExtensionRuntimeBinding::empty("/work", ExtensionMode::Tui));
        let widget = FactoryWidgetComponent::new(Arc::clone(&runtime), "fleet");
        assert!(widget.render(40).is_empty());
    }
}
