// The layout tree that the fullscreen renderer walks, ported from layout-node.ts.
//
// Layout nodes exist so the alt-screen renderer can allocate space across the whole tree (stacks
// with grow/shrink weights, a scroll viewport) before rendering, instead of letting each container
// size itself from its own children. Components expose their node through
// `Component::layout_node`, the Rust equivalent of the `LAYOUT_NODE` symbol.

use crate::component::SharedComponent;

/// Viewport a stack entry is asked to fit into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutViewport {
    pub width: usize,
    pub height: usize,
}

/// How a stack distributes its space along its main axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StackAlign {
    /// Children fill the cross axis.
    #[default]
    Stretch,
    Start,
    Center,
    End,
}

/// One child of a stack, with its flex parameters.
#[derive(Clone)]
pub struct StackEntry {
    pub component: SharedComponent,
    /// Fixed main-axis size, or `None` for the child's intrinsic size.
    pub basis: Option<usize>,
    /// Weight for distributing surplus space; 0 means the child does not grow.
    pub grow: u32,
    /// Weight for distributing a deficit; 0 means the child never shrinks.
    pub shrink: u32,
    pub min_size: usize,
    pub max_size: usize,
    /// Predicate deciding whether the child takes part in this frame.
    pub visible: Option<std::rc::Rc<dyn Fn(LayoutViewport) -> bool>>,
}

impl StackEntry {
    /// An entry that takes its intrinsic size, never grows, shrinks like the default, and is
    /// always visible.
    pub fn new(component: SharedComponent) -> Self {
        Self {
            component,
            basis: None,
            grow: 0,
            // The original defaults `shrink` to 1, so every child gives space back proportionally.
            shrink: 1,
            min_size: 0,
            max_size: usize::MAX,
            visible: None,
        }
    }

    /// Whether this entry renders in the given viewport.
    pub fn is_visible(&self, viewport: LayoutViewport) -> bool {
        self.visible
            .as_ref()
            .is_none_or(|visible| visible(viewport))
    }
}

/// A stack of children laid out along one axis.
#[derive(Clone)]
pub struct StackNode {
    pub entries: Vec<StackEntry>,
    pub gap: usize,
    pub align: StackAlign,
}

/// Scroll state a scroll view reports to the layout walker.
pub trait ScrollLayoutState {
    /// Content width for the given viewport width, excluding a scrollbar if one is shown.
    fn content_width(&self, width: usize) -> usize;
    /// Height of the content inside the viewport.
    fn content_height(&self) -> usize;
}

/// A scroll viewport in the layout tree.
#[derive(Clone)]
pub struct ScrollNode {
    pub component: SharedComponent,
}

/// A node in the layout tree.
#[derive(Clone)]
pub enum LayoutNode {
    Vertical(StackNode),
    Horizontal(StackNode),
    Scroll(ScrollNode),
}

impl LayoutNode {
    /// The stack entries of a stack node, or an empty slice for other nodes.
    pub fn entries(&self) -> &[StackEntry] {
        match self {
            LayoutNode::Vertical(stack) | LayoutNode::Horizontal(stack) => &stack.entries,
            LayoutNode::Scroll(_) => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;
    use std::cell::RefCell;

    struct Fixed(usize);

    impl Component for Fixed {
        fn render(&self, _width: usize) -> Vec<String> {
            vec![String::new(); self.0]
        }
        fn invalidate(&mut self) {}
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    fn entry(lines: usize) -> StackEntry {
        StackEntry::new(std::rc::Rc::new(RefCell::new(Fixed(lines))))
    }

    #[test]
    fn default_entry_shrinks_and_never_grows() {
        let entry = entry(3);
        assert_eq!(entry.grow, 0);
        assert_eq!(entry.shrink, 1);
        assert_eq!(entry.basis, None);
        assert!(entry.is_visible(LayoutViewport {
            width: 10,
            height: 10
        }));
    }
}
