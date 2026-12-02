// The exporter a host installs on a session: `/export` and RPC `export_html` write the document the
// CLI's `--export` writes, built from the session's own file.

use std::path::Path;
use std::sync::Arc;

use crate::config::{PackageInfo, get_crate_dir, get_export_template_dir};
use crate::core::agent_session::seams::{SessionExporter, SessionStore};
use crate::core::export_html::index::{
    ExportError, ExportOptions, ExportTemplates, ExportedTool, SessionData, export_from_file,
    generate_html,
};
use crate::session_manager::{SessionClock, SystemSessionClock};

/// A `SessionExporter` that renders the session file, with the crate's HTML templates.
///
/// The original's `/export` renders the live session manager, so its document also carries the
/// session's current system prompt and tool list. That state is not on the `SessionStore` seam, so the
/// document this writes is the one `dpi --export` writes for the same file: identical entries, no
/// system-prompt or tool section. Recorded here because it is the one place the two commands differ.
pub struct FileSessionExporter {
    templates: ExportTemplates,
}

impl FileSessionExporter {
    /// Loads the crate's export templates.
    pub fn load() -> Result<Self, String> {
        let directory = get_export_template_dir(&get_crate_dir());
        ExportTemplates::from_dir(&directory)
            .map(|templates| Self { templates })
            .map_err(|error| error.to_string())
    }
}

impl FileSessionExporter {
    /// The document for a session whose file does not exist yet, from the entries the store holds.
    ///
    /// The header is the one field the `SessionStore` seam does not carry, so the document says
    /// `"header": null` where the original has the session's. Nothing else differs.
    fn html_of_entries(
        &self,
        store: &dyn SessionStore,
        theme_name: Option<&str>,
        session_file: &str,
        output_path: Option<&str>,
    ) -> Result<String, String> {
        let data = SessionData {
            header: None,
            entries: store.branch_entries(),
            leaf_id: store.leaf_id(),
            system_prompt: None,
            tools: Vec::new(),
            rendered_tools: std::collections::BTreeMap::new(),
        };
        let html = generate_html(&data, &self.templates, theme_name);
        let stem = Path::new(session_file)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| store.session_id());
        let output = match output_path {
            Some(path) => path.to_owned(),
            None => format!("{}-session-{stem}.html", PackageInfo::defaults().app_name),
        };
        std::fs::write(&output, html).map_err(|error| error.to_string())?;
        Ok(output)
    }
}

impl SessionExporter for FileSessionExporter {
    fn to_html(
        &self,
        store: &dyn SessionStore,
        theme_name: Option<&str>,
        output_path: Option<&str>,
    ) -> Result<String, String> {
        let Some(file) = store.session_file() else {
            return Err(ExportError::InMemorySession.to_string());
        };
        // A session that has no conversation yet has no file: the original writes one only once there is
        // something to write (`session-manager.ts _persist`), and exports its manager in the meantime.
        if !Path::new(&file).exists() {
            return self.html_of_entries(store, theme_name, &file, output_path);
        }
        let options = ExportOptions {
            output_path: output_path.map(str::to_owned),
            theme_name: theme_name.map(str::to_owned),
            tool_renderer: None,
        };
        export_from_file(&file, &options, &self.templates, &PackageInfo::defaults())
            .map_err(|error| error.to_string())
    }

    /// `/export` from the running session: the same document `export_from_file` writes, plus the
    /// live `systemPrompt` and `tools` the agent is working with.
    fn to_html_with_state(
        &self,
        store: &dyn SessionStore,
        theme_name: Option<&str>,
        output_path: Option<&str>,
        state: Option<&dpi_agent::AgentState>,
    ) -> Result<String, String> {
        let Some(state) = state else {
            return self.to_html(store, theme_name, output_path);
        };
        let Some(file) = store.session_file() else {
            return Err(ExportError::InMemorySession.to_string());
        };
        let tools: Vec<ExportedTool> = state
            .tools
            .iter()
            .map(|tool| ExportedTool {
                name: tool.name().to_owned(),
                description: tool.description().to_owned(),
                parameters: tool.parameters().clone(),
            })
            .collect();
        let data = if Path::new(&file).exists() {
            let session = crate::session_manager::SessionManager::open(
                &file,
                None,
                None,
                std::sync::Arc::new(crate::session_manager::SystemSessionClock),
                crate::utils::paths::PathPlatform::Posix,
            );
            SessionData {
                header: session.header(),
                entries: session.entries(),
                leaf_id: session.leaf_id(),
                system_prompt: Some(state.system_prompt.clone()),
                tools,
                rendered_tools: std::collections::BTreeMap::new(),
            }
        } else {
            SessionData {
                header: None,
                entries: store.branch_entries(),
                leaf_id: store.leaf_id(),
                system_prompt: Some(state.system_prompt.clone()),
                tools,
                rendered_tools: std::collections::BTreeMap::new(),
            }
        };
        let html = generate_html(&data, &self.templates, theme_name);
        let stem = Path::new(&file)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| store.session_id());
        let output = match output_path {
            Some(path) => crate::utils::paths::normalize_path(
                path,
                &crate::utils::paths::PathInputOptions::default(),
            ),
            None => format!("{}-session-{stem}.html", PackageInfo::defaults().app_name),
        };
        std::fs::write(&output, html).map_err(|error| error.to_string())?;
        Ok(output)
    }

    fn to_jsonl(
        &self,
        store: &dyn SessionStore,
        output_path: Option<&str>,
    ) -> Result<String, String> {
        let Some(file) = store.session_file() else {
            return Err(ExportError::InMemorySession.to_string());
        };
        let manager = crate::session_manager::SessionManager::open(
            &file,
            None,
            None,
            Arc::new(SystemSessionClock),
            crate::utils::paths::PathPlatform::Posix,
        );
        crate::core::session_export::export_session_to_jsonl(
            &manager,
            output_path,
            SystemSessionClock.now_ms(),
            &store.cwd(),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The in-memory message is the original's own wording, not a generic failure.
    #[test]
    fn an_in_memory_session_is_refused_with_the_original_message() {
        assert_eq!(
            ExportError::InMemorySession.to_string(),
            "Cannot export in-memory session to HTML"
        );
    }

    /// The templates the crate ships load, so an exporter can always be built.
    #[test]
    fn the_crate_templates_load() {
        assert!(FileSessionExporter::load().is_ok());
    }
}
