//! The interface state an extension sets through `ctx.ui`, projected out of the host bridge.
//!
//! `interactive-mode.ts` keeps these in eight fields of the mode: extension statuses (in the footer's
//! data provider), widgets above and below the editor, a custom footer, a custom header, a custom
//! editor, the working message and its animation, and a scrollback title. The port's bridge records
//! every setter as one `kind/name -> value` row ([`crate::extensions::js::api::HostBridge::ui_set`]),
//! and this module is the read side: it turns that flat table into what the renderer draws and
//! reports when something changed, which is how a frame knows to repaint after a dispatch.
//!
//! The table's shape is the prelude's, so it is worth writing down:
//!
//!   * `status/<key>` -> the line's text. Removing a status removes the row.
//!   * `widget:<key>/<lines>` -> the widget's lines are the row's *name*, because `setWidget` passes
//!     the body as the second argument and the options as the third: the value is the options JSON.
//!     A widget with no content (`setWidget(key, undefined)`) is the bare `widget:<key>` row, whose
//!     presence with no body means "removed".
//!   * `widgetFactory/<key>` -> a widget whose content is a component factory. The value is the
//!     options JSON (`setWidget` passes the placement there, as it does for a line widget), so the
//!     placement survives; the factory itself stays in the extension's JavaScript heap and the
//!     renderer asks it for a component tree each frame (see [`crate::modes::interactive::components::extension_widget`]).
//!   * `title`, `workingMessage`, `workingVisible`, `workingIndicator`, `hiddenThinkingLabel`,
//!     `editorText`, `editorPaste` -> one value each.
//!   * `renderRequest` -> the stamp `ctx.ui.requestRender()` leaves. It changes nothing the mode
//!     draws by itself, so it is compared for inequality only: a widget that repaints itself gets a
//!     frame without the renderer having to know what it draws.
//!   * `footerFactory`, `headerFactory`, `editorFactory` -> `1` while a factory is installed.

use std::collections::BTreeMap;

use pi_ai_core::JsonValue;

use crate::modes::interactive::components::status_indicator::WorkingIndicatorOptions;

/// The most widget lines the original draws (`InteractiveMode.MAX_WIDGET_LINES`).
pub const MAX_WIDGET_LINES: usize = 10;

/// One widget an extension set: its lines and which side of the editor it sits on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Widget {
    /// The extension's own key, which orders the widget and replaces one of the same name.
    pub key: String,
    /// The lines, already split.
    pub lines: Vec<String>,
    /// `placement: "belowEditor"`, the original's `ExtensionWidgetOptions`.
    pub below: bool,
}

/// One widget an extension set as a component factory, and where it sits.
///
/// The factory is a JavaScript function, so the renderer cannot hold it: the key names it in the
/// extension's own table, which `__host.uiRender("widget", key, …)` asks for a component tree. Only
/// the placement is state here, and it comes from the options the bridge kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FactoryWidget {
    /// The extension's own key.
    pub key: String,
    /// `placement: "belowEditor"`.
    pub below: bool,
}

/// Everything an extension set, as the renderer draws it.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtensionUi {
    /// `setStatus`: the footer draws them, sorted by key, on one line.
    pub statuses: Vec<(String, String)>,
    /// `setWidget` with string content, in key order.
    pub widgets: Vec<Widget>,
    /// `setWidget` with a component factory, in key order.
    pub factory_widgets: Vec<FactoryWidget>,
    /// `setTitle`: the terminal title, `None` while the mode's own title applies.
    pub title: Option<String>,
    /// `setWorkingMessage`: the loader's text, `None` for the default.
    pub working_message: Option<String>,
    /// `setWorkingVisible`: whether the loader is drawn at all.
    pub working_visible: bool,
    /// `setWorkingIndicator`: the spinner's frames and interval.
    pub working_indicator: Option<WorkingIndicatorOptions>,
    /// `setHiddenThinkingLabel`: the label a collapsed thinking block shows.
    pub hidden_thinking_label: Option<String>,
    /// The counter a widget's `tui.requestRender()` left, so a repaint request is a visible change.
    pub repaint: String,
    /// `setFooter`: a custom footer is installed.
    pub footer_is_custom: bool,
    /// `setHeader`: a custom header is installed.
    pub header_is_custom: bool,
    /// `setEditorComponent`: a custom editor is installed.
    pub editor_is_custom: bool,
}

impl Default for ExtensionUi {
    fn default() -> Self {
        Self {
            statuses: Vec::new(),
            widgets: Vec::new(),
            factory_widgets: Vec::new(),
            title: None,
            working_message: None,
            working_visible: true,
            working_indicator: None,
            hidden_thinking_label: None,
            repaint: String::new(),
            footer_is_custom: false,
            header_is_custom: false,
            editor_is_custom: false,
        }
    }
}

/// What a sync asks the host to do once, beyond redrawing.
///
/// The editor setters are commands rather than state: `setEditorText` replaces the buffer, and a
/// second identical call must replace it again (an extension that restores a draft twice is not a
/// frame difference). The bridge cannot answer a "read and clear" pair from this crate, so the text
/// is applied whenever the *stored* value changes; the host drops the row afterwards where it can.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OneShot {
    /// `setEditorText`: replace the buffer.
    pub editor_text: Option<String>,
    /// `pasteToEditor`: insert at the cursor.
    pub editor_paste: Option<String>,
}

impl ExtensionUi {
    /// The widgets on one side of the editor, in key order.
    #[must_use]
    pub fn widgets_on(&self, below: bool) -> impl Iterator<Item = &Widget> {
        self.widgets
            .iter()
            .filter(move |widget| widget.below == below)
    }

    /// The factory widgets on one side of the editor, in key order.
    #[must_use]
    pub fn factory_widgets_on(&self, below: bool) -> impl Iterator<Item = &FactoryWidget> {
        self.factory_widgets
            .iter()
            .filter(move |widget| widget.below == below)
    }

    /// Whether anything is mounted on one side of the editor, either form.
    ///
    /// The original's widget containers hold a map with both forms in it, so its `widgets.size()`
    /// is this answer: an empty container still draws its spacer above the editor, and a checked
    /// one is what decides that.
    #[must_use]
    pub fn has_widgets_on(&self, below: bool) -> bool {
        self.widgets_on(below).next().is_some() || self.factory_widgets_on(below).next().is_some()
    }

    /// Re-reads the bridge's table and reports whether anything the renderer draws changed.
    ///
    /// `false` means the frame is already correct: a mode that polls every iteration must not repaint
    /// on a poll that found the same state, or the renderer would redraw at the loop's cadence.
    ///
    /// `applied` is the host's record of the editor commands it has already carried out. They are
    /// commands rather than state - the same text set twice remains set - so they are compared here
    /// and consumed into `out` once.
    pub fn sync(
        &mut self,
        state: &BTreeMap<String, String>,
        applied: &mut OneShot,
        out: &mut OneShot,
    ) -> bool {
        if let Some(text) = state.get(SELF_EDITOR_TEXT)
            && applied.editor_text.as_ref() != Some(text)
        {
            applied.editor_text = Some(text.clone());
            out.editor_text = Some(text.clone());
        }
        if let Some(text) = state.get(SELF_EDITOR_PASTE)
            && applied.editor_paste.as_ref() != Some(text)
        {
            applied.editor_paste = Some(text.clone());
            out.editor_paste = Some(text.clone());
        }
        let next = Self::read(state);
        if next == *self {
            return out != &OneShot::default();
        }
        *self = next;
        true
    }

    /// Reads the bridge's table into the projection.
    #[must_use]
    pub fn read(state: &BTreeMap<String, String>) -> Self {
        let mut ui = Self::default();
        for (key, value) in state {
            if let Some(name) = key.strip_prefix("status/") {
                if !value.is_empty() {
                    ui.statuses.push((name.to_owned(), value.clone()));
                }
            } else if let Some(rest) = key.strip_prefix("widget:") {
                // `widget:<key>/<lines>` from `setWidget`, or the bare `widget:<key>` a removal leaves.
                if let Some((name, lines)) = rest.split_once('/') {
                    if name.is_empty() {
                        continue;
                    }
                    let below = options_placement_is_below(value);
                    let lines: Vec<String> = lines.split('\n').map(str::to_owned).collect();
                    ui.widgets.push(Widget {
                        key: name.to_owned(),
                        lines,
                        below,
                    });
                }
            } else if let Some(name) = key.strip_prefix("widgetFactory/") {
                if !name.is_empty() {
                    // The value is the options JSON a factory was set with. An older host wrote `1`,
                    // which parses as no placement and so means the default above the editor.
                    ui.factory_widgets.push(FactoryWidget {
                        key: name.to_owned(),
                        below: options_placement_is_below(value),
                    });
                }
            } else {
                match key.as_str() {
                    "title" => ui.title = Some(value.clone()),
                    "workingMessage" => ui.working_message = Some(value.clone()),
                    "workingVisible" => ui.working_visible = value != "0",
                    "workingIndicator" => {
                        ui.working_indicator = parse_working_indicator(value);
                    }
                    "hiddenThinkingLabel" => ui.hidden_thinking_label = Some(value.clone()),
                    "renderRequest" => ui.repaint = value.clone(),
                    "footerFactory" => ui.footer_is_custom = !value.is_empty(),
                    "headerFactory" => ui.header_is_custom = !value.is_empty(),
                    "editorFactory" => ui.editor_is_custom = !value.is_empty(),
                    _ => {}
                }
            }
        }
        ui.statuses.sort_by(|(left, _), (right, _)| left.cmp(right));
        ui.widgets.sort_by(|left, right| left.key.cmp(&right.key));
        ui.factory_widgets
            .sort_by(|left, right| left.key.cmp(&right.key));
        ui
    }
}

const SELF_EDITOR_TEXT: &str = "editorText";
const SELF_EDITOR_PASTE: &str = "editorPaste";

/// `{ placement: "belowEditor" }`, the original's only placement option.
fn options_placement_is_below(value: &str) -> bool {
    serde_json::from_str::<JsonValue>(value)
        .ok()
        .and_then(|options| {
            options
                .get("placement")
                .and_then(JsonValue::as_str)
                .map(|placement| placement == "belowEditor")
        })
        .unwrap_or(false)
}

/// `{ frames?: string[], intervalMs?: number }`, `setWorkingIndicator`.
fn parse_working_indicator(value: &str) -> Option<WorkingIndicatorOptions> {
    let options = serde_json::from_str::<JsonValue>(value).ok()?;
    if options.is_null() {
        return None;
    }
    let frames = options
        .get("frames")
        .and_then(JsonValue::as_array)
        .map(|frames| {
            frames
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let interval_ms = options
        .get("intervalMs")
        .and_then(JsonValue::as_number)
        .map(|millis| millis.get().max(0.0) as u64);
    if frames.is_none() && interval_ms.is_none() {
        return None;
    }
    Some(WorkingIndicatorOptions {
        frames,
        interval_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
        rows.iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn reads_statuses_and_widgets_in_key_order() {
        let ui = ExtensionUi::read(&table(&[
            ("status/goal", "goal: 2 open"),
            ("status/build", "ok"),
            ("widget:b/one\ntwo", "{}"),
            ("widget:a/below", "{\"placement\":\"belowEditor\"}"),
        ]));
        assert_eq!(
            ui.statuses,
            vec![
                ("build".to_owned(), "ok".to_owned()),
                ("goal".to_owned(), "goal: 2 open".to_owned())
            ]
        );
        assert_eq!(ui.widgets.len(), 2);
        assert_eq!(ui.widgets[0].key, "a");
        assert!(ui.widgets[0].below);
        assert_eq!(
            ui.widgets[1].lines,
            vec!["one".to_owned(), "two".to_owned()]
        );
        assert!(!ui.widgets[1].below);
    }

    #[test]
    fn a_bare_widget_row_is_a_removal_not_a_widget() {
        let ui = ExtensionUi::read(&table(&[("widget:goal", "")]));
        assert!(ui.widgets.is_empty());
    }

    /// `setWidget(key, undefined)` must take the widget off the screen.
    ///
    /// The bridge stores a widget's body in the row's *name* (`widget:<key>/<lines>`), so a clear -
    /// the prelude's `uiSet("widget:<key>", "", "")` - has to drop those rows as well as the bare
    /// key. When it only dropped the bare key (which a set never writes), the previous body's row
    /// stayed in the table and the widget could never be removed: a phantom row that survived every
    /// clear.
    #[test]
    fn clearing_a_widget_drops_the_row_its_body_made() {
        let bridge = crate::extensions::js::api::HostBridge::new("/work", "interactive");
        bridge.ui_set("widget:fleet", "one\ntwo", "{}");
        assert_eq!(ExtensionUi::read(&bridge.ui_state()).widgets.len(), 1);

        bridge.ui_set("widget:fleet", "", "");
        assert!(
            bridge.ui_state().is_empty(),
            "the clear left {:?}",
            bridge.ui_state()
        );
        assert!(ExtensionUi::read(&bridge.ui_state()).widgets.is_empty());
    }

    /// A factory widget is a component, not lines: it contributes no rows of its own, and its
    /// placement comes from the options the bridge kept.
    #[test]
    fn a_factory_widget_contributes_no_rows_and_keeps_its_placement() {
        let bridge = crate::extensions::js::api::HostBridge::new("/work", "interactive");
        bridge.ui_set("widget:fleet", "body", "{}");
        // The prelude clears the line form before installing the factory on the same key.
        bridge.ui_set("widget:fleet", "", "");
        bridge.ui_set("widgetFactory", "fleet", "1");

        let ui = ExtensionUi::read(&bridge.ui_state());
        assert_eq!(
            ui.factory_widgets,
            vec![FactoryWidget {
                key: "fleet".to_owned(),
                below: false,
            }]
        );
        assert_eq!(ui.widgets_on(false).count(), 0);
        assert_eq!(ui.widgets_on(true).count(), 0);
        // The container still counts it as a child - that is what decides the leading spacer above
        // the editor - even though the component itself draws no rows here.
        assert!(ui.has_widgets_on(false));

        // `placement: "belowEditor"` is the option the original reads, and it survives the row.
        bridge.ui_set("widgetFactory", "fleet", "{\"placement\":\"belowEditor\"}");
        let ui = ExtensionUi::read(&bridge.ui_state());
        assert!(ui.factory_widgets[0].below);
        assert!(ui.has_widgets_on(true));
    }

    #[test]
    fn sync_reports_a_change_once() {
        let mut ui = ExtensionUi::default();
        let mut applied = OneShot::default();
        let mut out = OneShot::default();
        let first = table(&[("status/goal", "goal: 1 open")]);
        assert!(ui.sync(&first, &mut applied, &mut out));
        assert!(!ui.sync(&first, &mut applied, &mut out));
        let second = table(&[("status/goal", "goal: 2 open")]);
        assert!(ui.sync(&second, &mut applied, &mut out));
    }

    #[test]
    fn editor_text_is_a_one_shot() {
        let mut ui = ExtensionUi::default();
        let mut applied = OneShot::default();
        let rows = table(&[("editorText", "draft")]);
        let mut out = OneShot::default();
        assert!(ui.sync(&rows, &mut applied, &mut out));
        assert_eq!(out.editor_text.as_deref(), Some("draft"));
        let mut again = OneShot::default();
        assert!(!ui.sync(&rows, &mut applied, &mut again));
        assert!(again.editor_text.is_none());
    }

    #[test]
    fn working_indicator_parses_frames_and_interval() {
        let ui = ExtensionUi::read(&table(&[(
            "workingIndicator",
            "{\"frames\":[\"a\",\"b\"],\"intervalMs\":80}",
        )]));
        let options = ui.working_indicator.expect("parsed");
        assert_eq!(
            options.frames.as_deref(),
            Some(&["a".to_owned(), "b".to_owned()][..])
        );
        assert_eq!(options.interval_ms, Some(80));
    }
}
