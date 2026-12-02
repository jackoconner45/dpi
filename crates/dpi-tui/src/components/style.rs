// Shared painter and callback aliases for component themes.
//
// The original's theme objects are plain objects of functions; the Rust components take the same
// shape, and these aliases name the shapes once so the types stay readable (and do not trip
// `clippy::type_complexity` on every field).

use std::rc::Rc;

/// Paints a run of text with styling, e.g. `\x1b[31m{text}\x1b[39m`.
pub type Painter = Rc<dyn Fn(&str) -> String>;

/// Paints text whose styling depends on whether its row is selected.
pub type SelectionPainter = Rc<dyn Fn(&str, bool) -> String>;

/// Paints a navigation button, given the button's label and whether the pointer hovers it.
///
/// Separate from [`Painter`] because the second argument is what lets a theme turn the hovered
/// button from the actionable one into the hint of where the other one goes.
pub type NavigationButtonStyle = Rc<dyn Fn(&str, bool) -> String>;

/// A callback that receives a piece of text.
pub type TextCallback = Box<dyn FnMut(&str)>;
