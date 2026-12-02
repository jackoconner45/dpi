// Resources discovered for an interactive session and refreshed on reload.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use crate::cli::args::Args;
use crate::core::agent_session::seams::{ContextFile, PromptTemplate, ResourceProvider, Skill};
use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::core::resource_loader::{
    DefaultResourceLoader, ResourceLoaderOptions, ResourceLoaderReloadOptions,
};
use crate::diagnostics::ResourceDiagnostic;
use crate::modes::interactive::theme::theme::Theme;
use crate::settings_manager::{DirectorySettingsLock, FileSettingsStorage, SettingsManager};

#[derive(Clone)]
struct ResourceConfig {
    cwd: String,
    agent_dir: String,
    trusted: bool,
    extensions: Vec<String>,
    skills: Vec<String>,
    prompts: Vec<String>,
    themes: Vec<String>,
    use_theme: Option<String>,
    no_skills: bool,
    no_extensions: bool,
    no_prompts: bool,
    no_themes: bool,
    no_context: bool,
    offline: bool,
    system_prompt: Option<String>,
    append_system_prompt: Option<Vec<String>>,
}

#[derive(Default)]
struct ResourceData {
    system_prompt: Option<String>,
    append_system_prompt: Vec<String>,
    skills: Vec<Skill>,
    hidden_skills: BTreeSet<String>,
    context_files: Vec<ContextFile>,
    prompt_templates: Vec<PromptTemplate>,
    extension_paths: Vec<String>,
    /// Each loaded extension's provenance and whether it is hidden, from the loader's own record.
    extension_records: Vec<(String, crate::core::source_info::SourceInfo, bool)>,
    themes: Vec<Theme>,
    /// Theme loader diagnostics, rendered as `[Theme conflicts]` in the startup listing.
    theme_diagnostics: Vec<ResourceDiagnostic>,
}

pub(super) struct AppResources {
    config: ResourceConfig,
    data: RwLock<ResourceData>,
    reload_error: Mutex<Option<String>>,
    extension_runtime: OnceLock<Arc<ExtensionRuntimeBinding>>,
}

impl AppResources {
    pub(super) async fn load(
        cwd: &str,
        agent_dir: &str,
        trusted: bool,
        args: &Args,
    ) -> Result<Arc<Self>, String> {
        let config = ResourceConfig {
            cwd: cwd.to_owned(),
            agent_dir: agent_dir.to_owned(),
            trusted,
            extensions: args.extensions.clone().unwrap_or_default(),
            skills: args.skills.clone().unwrap_or_default(),
            prompts: args.prompt_templates.clone().unwrap_or_default(),
            themes: args.themes.clone().unwrap_or_default(),
            use_theme: args.use_theme.clone(),
            no_skills: args.no_skills.unwrap_or(false),
            no_extensions: args.no_extensions.unwrap_or(false),
            no_prompts: args.no_prompt_templates.unwrap_or(false),
            no_themes: args.no_themes.unwrap_or(false),
            no_context: args.no_context_files.unwrap_or(false),
            offline: args.offline.unwrap_or(false),
            system_prompt: args.system_prompt.clone(),
            append_system_prompt: args.append_system_prompt.clone(),
        };
        let data = Self::discover(&config).await?;
        Ok(Arc::new(Self {
            config,
            data: RwLock::new(data),
            reload_error: Mutex::new(None),
            extension_runtime: OnceLock::new(),
        }))
    }

    async fn discover(config: &ResourceConfig) -> Result<ResourceData, String> {
        let mut options = ResourceLoaderOptions::new(&config.cwd, &config.agent_dir);
        let settings = SettingsManager::new(
            Box::new(FileSettingsStorage::new(
                Path::new(&config.cwd),
                Path::new(&config.agent_dir),
                crate::config::DEFAULT_CONFIG_DIR_NAME,
                Box::new(DirectorySettingsLock),
            )),
            config.trusted,
        );
        options.settings_manager = Some(settings);
        options.additional_extension_paths = config.extensions.clone();
        options.additional_skill_paths = config.skills.clone();
        options.additional_prompt_template_paths = config.prompts.clone();
        options.additional_theme_paths = config.themes.clone();
        options.no_skills = config.no_skills;
        options.no_prompt_templates = config.no_prompts;
        options.no_themes = config.no_themes;
        options.no_context_files = config.no_context;
        options.system_prompt = config.system_prompt.clone();
        options.append_system_prompt = config.append_system_prompt.clone();
        options.extension_mode = crate::extensions::ExtensionMode::Tui;
        options.no_extensions = config.no_extensions;
        let mut loader = DefaultResourceLoader::new(options);
        loader.defer_extension_loading();
        if config.offline {
            loader.set_offline();
        }
        loader
            .reload(&ResourceLoaderReloadOptions::default())
            .await?;
        for error in &loader.extensions().errors {
            eprintln!("{}: {}", error.path, error.error);
        }
        for warning in &loader.extensions().warnings {
            eprintln!("{}: {}", warning.path, warning.warning);
        }
        for diagnostic in loader
            .skill_diagnostics()
            .iter()
            .chain(loader.prompt_diagnostics())
        {
            eprintln!(
                "{}: {}",
                diagnostic.path.as_deref().unwrap_or("resource"),
                diagnostic.message
            );
        }
        let skills = loader
            .skills()
            .iter()
            .map(|skill| Skill {
                name: skill.name.clone(),
                description: skill.description.clone(),
                file_path: skill.file_path.clone(),
                base_dir: skill.base_dir.clone(),
                source_info: Some(skill.source_info.clone()),
            })
            .collect();
        Ok(ResourceData {
            system_prompt: loader.system_prompt().map(str::to_owned),
            append_system_prompt: loader.append_system_prompt().to_vec(),
            hidden_skills: loader
                .skills()
                .iter()
                .filter(|skill| skill.disable_model_invocation)
                .map(|skill| skill.file_path.clone())
                .collect(),
            skills,
            context_files: loader
                .agents_files()
                .iter()
                .map(|file| ContextFile {
                    path: file.path.clone(),
                    content: file.content.clone(),
                })
                .collect(),
            prompt_templates: loader
                .prompts()
                .iter()
                .map(|prompt| PromptTemplate {
                    name: prompt.name.clone(),
                    description: prompt.description.clone(),
                    content: prompt.content.clone(),
                    source_info: Some(prompt.source_info.clone()),
                })
                .collect(),
            extension_paths: loader.extension_paths().to_vec(),
            extension_records: loader
                .extensions()
                .extensions
                .iter()
                .map(|extension| {
                    (
                        extension.path.clone(),
                        extension.source_info.clone(),
                        extension.hidden,
                    )
                })
                .collect(),
            themes: loader.themes().to_vec(),
            theme_diagnostics: loader.theme_diagnostics().to_vec(),
        })
    }

    pub(super) fn hidden_skills(&self) -> BTreeSet<String> {
        self.data
            .read()
            .expect("resource lock")
            .hidden_skills
            .clone()
    }

    /// The provenance the resource loader recorded for each loaded extension.
    ///
    /// `/bug`'s extension section and any listing that names a source read this rather than
    /// recomputing a default from the path, which loses a package's own record.
    pub(super) fn extension_records(
        &self,
    ) -> Vec<(String, crate::core::source_info::SourceInfo, bool)> {
        self.data
            .read()
            .expect("resource lock")
            .extension_records
            .clone()
    }

    pub(super) fn extension_paths(&self) -> Vec<String> {
        self.data
            .read()
            .expect("resource lock")
            .extension_paths
            .clone()
    }

    pub(super) fn themes(&self) -> Vec<Theme> {
        self.data.read().expect("resource lock").themes.clone()
    }

    /// Theme loader diagnostics: the files that were refused, in discovery order.
    ///
    /// `showLoadedResources` renders them as `[Theme conflicts]`, which is where a theme that fails
    /// the schema becomes visible at startup; the loader itself only records them.
    pub(super) fn theme_diagnostics(&self) -> Vec<ResourceDiagnostic> {
        self.data
            .read()
            .expect("resource lock")
            .theme_diagnostics
            .clone()
    }

    pub(super) fn theme_override(&self) -> Option<&str> {
        self.config.use_theme.as_deref()
    }

    pub(super) fn bind_extensions(&self, runtime: Arc<ExtensionRuntimeBinding>) {
        // The loader's provenance, not a reading of the layout: a repository installed at a pinned
        // ref is named by the configured spec, and only the package manager's registry knows it.
        // Handing the records over before anything asks for a command or tool's source is what makes
        // a git-installed extension's tag name the package instead of its checkout directory.
        runtime.attach_source_infos(
            self.extension_records()
                .into_iter()
                .map(|(path, info, _)| (path, info)),
        );
        assert!(self.extension_runtime.set(runtime).is_ok());
    }

    pub(super) fn take_reload_error(&self) -> Option<String> {
        self.reload_error
            .lock()
            .expect("resource error lock")
            .take()
    }
}

impl ResourceProvider for AppResources {
    fn system_prompt(&self) -> Option<String> {
        self.data
            .read()
            .expect("resource lock")
            .system_prompt
            .clone()
    }

    fn append_system_prompt(&self) -> Vec<String> {
        self.data
            .read()
            .expect("resource lock")
            .append_system_prompt
            .clone()
    }

    fn skills(&self) -> Vec<Skill> {
        self.data.read().expect("resource lock").skills.clone()
    }

    fn context_files(&self) -> Vec<ContextFile> {
        self.data
            .read()
            .expect("resource lock")
            .context_files
            .clone()
    }

    fn prompt_templates(&self) -> Vec<PromptTemplate> {
        self.data
            .read()
            .expect("resource lock")
            .prompt_templates
            .clone()
    }

    fn reload(&self) {
        let _ = self.take_reload_error();
        let result = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| error.to_string())?;
                    let (data, errors) = runtime.block_on(async {
                        let data = Self::discover(&self.config).await?;
                        let errors = match self.extension_runtime.get() {
                            Some(extensions) => {
                                extensions.reload_paths(&data.extension_paths).await
                            }
                            None => Vec::new(),
                        };
                        Ok::<_, String>((data, errors))
                    })?;
                    Ok::<_, String>((data, errors))
                })
                .join()
        });
        match result {
            Ok(Ok((data, errors))) => {
                *self.data.write().expect("resource lock") = data;
                if !errors.is_empty() {
                    let message = errors
                        .into_iter()
                        .map(|error| format!("{}: {}", error.path, error.error))
                        .collect::<Vec<_>>()
                        .join("\n");
                    *self.reload_error.lock().expect("resource error lock") = Some(message);
                }
            }
            Ok(Err(error)) => *self.reload_error.lock().expect("resource error lock") = Some(error),
            Err(_) => {
                *self.reload_error.lock().expect("resource error lock") =
                    Some("resource worker panicked".to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::extensions::ExtensionRuntime;

    #[tokio::test]
    async fn explicit_theme_is_discovered_and_refreshed() {
        let root = std::env::temp_dir().join(format!("dpi-theme-resources-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        let path = root.join("custom.json");
        let theme = include_str!("../../../assets/theme/dark.json")
            .replace("\"name\": \"dark\"", "\"name\": \"custom\"");
        std::fs::write(&path, &theme).unwrap();
        let args = Args {
            no_themes: Some(true),
            themes: Some(vec![path.to_string_lossy().into_owned()]),
            no_extensions: Some(true),
            no_skills: Some(true),
            no_prompt_templates: Some(true),
            no_context_files: Some(true),
            offline: Some(true),
            ..Args::default()
        };
        let resources = AppResources::load(
            project.to_str().unwrap(),
            agent.to_str().unwrap(),
            true,
            &args,
        )
        .await
        .unwrap();
        assert_eq!(resources.themes()[0].name(), Some("custom"));
        std::fs::write(
            &path,
            theme.replace("\"name\": \"custom\"", "\"name\": \"updated\""),
        )
        .unwrap();
        resources.reload();
        assert_eq!(resources.themes()[0].name(), Some("updated"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn discovers_and_reloads_project_resources() {
        let root = std::env::temp_dir().join(format!("dpi-resources-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        let skill = project.join(".dpi/skills/hidden");
        let prompts = project.join(".dpi/prompts");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(project.join("AGENTS.md"), "project instructions").unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: hidden\ndescription: A hidden skill\ndisable-model-invocation: true\n---\nSkill body\n").unwrap();
        std::fs::write(prompts.join("review.md"), "Review $1").unwrap();
        let args = Args {
            system_prompt: Some("custom system".into()),
            no_skills: Some(true),
            skills: Some(vec![skill.to_string_lossy().into_owned()]),
            no_prompt_templates: Some(true),
            prompt_templates: Some(vec![prompts.to_string_lossy().into_owned()]),
            ..Args::default()
        };
        let resources = AppResources::load(
            project.to_str().unwrap(),
            agent.to_str().unwrap(),
            true,
            &args,
        )
        .await
        .unwrap();
        assert_eq!(resources.system_prompt().as_deref(), Some("custom system"));
        assert!(
            resources
                .context_files()
                .iter()
                .any(|file| file.content == "project instructions")
        );
        let skills = resources.skills();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "hidden");
        assert!(resources.hidden_skills().contains(&skills[0].file_path));
        assert_eq!(resources.prompt_templates()[0].content, "Review $1");
        std::fs::write(prompts.join("review.md"), "Updated $1").unwrap();
        resources.reload();
        assert_eq!(resources.prompt_templates()[0].content, "Updated $1");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn offline_loads_local_packages_without_installing_missing_git_packages() {
        let root =
            std::env::temp_dir().join(format!("dpi-offline-resources-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        let skill = agent.join("local-pkg/skills/packaged");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: packaged\ndescription: A packaged skill\n---\nBody\n",
        )
        .unwrap();
        let settings = r#"{"packages":["./local-pkg","git:https://example.invalid/missing/repo"]}"#;
        std::fs::write(agent.join("settings.json"), settings).unwrap();
        let args = Args {
            offline: Some(true),
            no_prompt_templates: Some(true),
            no_themes: Some(true),
            no_context_files: Some(true),
            ..Args::default()
        };
        let resources = AppResources::load(
            project.to_str().unwrap(),
            agent.to_str().unwrap(),
            true,
            &args,
        )
        .await
        .unwrap();
        assert!(
            resources
                .skills()
                .iter()
                .any(|skill| skill.name == "packaged")
        );
        assert!(!agent.join("git").exists());
        assert_eq!(
            std::fs::read_to_string(agent.join("settings.json")).unwrap(),
            settings
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn extension_paths_honor_flags_and_project_trust() {
        let root =
            std::env::temp_dir().join(format!("dpi-extension-resources-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        let project_extensions = project.join(".dpi/extensions");
        let global_extensions = agent.join("extensions");
        let package_extensions = agent.join("local-pkg/extensions");
        std::fs::create_dir_all(&project_extensions).unwrap();
        std::fs::create_dir_all(&global_extensions).unwrap();
        std::fs::create_dir_all(&package_extensions).unwrap();
        let source = r#"module.exports = function(api) { api.on("input", function() { return { action: "handled" }; }); };"#;
        let local = project_extensions.join("local.js");
        let global = global_extensions.join("global.js");
        let package = package_extensions.join("package.js");
        let explicit = root.join("explicit.js");
        for path in [&local, &global, &package, &explicit] {
            std::fs::write(path, source).unwrap();
        }
        std::fs::write(
            agent.join("settings.json"),
            r#"{"packages":["./local-pkg"]}"#,
        )
        .unwrap();
        let args = Args {
            no_extensions: Some(true),
            extensions: Some(vec![explicit.to_string_lossy().into_owned()]),
            no_skills: Some(true),
            no_prompt_templates: Some(true),
            no_themes: Some(true),
            no_context_files: Some(true),
            offline: Some(true),
            ..Args::default()
        };
        let cwd = project.to_str().unwrap();
        let agent_dir = agent.to_str().unwrap();
        let resources = AppResources::load(cwd, agent_dir, false, &args)
            .await
            .unwrap();
        assert_eq!(
            resources.extension_paths(),
            vec![explicit.to_string_lossy().into_owned()]
        );
        let runtime = Arc::new(ExtensionRuntimeBinding::from_paths(
            &project,
            crate::extensions::ExtensionMode::Tui,
            &resources.extension_paths(),
        ));
        assert!(runtime.load_errors().is_empty());
        assert!(runtime.has_handlers("input"));
        resources.bind_extensions(Arc::clone(&runtime));
        std::fs::write(
            &explicit,
            r#"module.exports = function(api) { api.on("tool_call", function() {}); };"#,
        )
        .unwrap();
        resources.reload();
        assert!(resources.take_reload_error().is_none());
        assert!(!runtime.has_handlers("input"));
        assert!(runtime.has_handlers("tool_call"));
        std::fs::write(&explicit, "module.exports = 42;").unwrap();
        resources.reload();
        assert!(resources.take_reload_error().is_some());
        assert!(!runtime.has_handlers("tool_call"));

        let resources = AppResources::load(
            cwd,
            agent_dir,
            false,
            &Args {
                no_extensions: Some(false),
                ..args
            },
        )
        .await
        .unwrap();
        let paths = resources.extension_paths();
        assert!(paths.contains(&explicit.to_string_lossy().into_owned()));
        assert!(paths.contains(&global.to_string_lossy().into_owned()));
        assert!(paths.contains(&package.to_string_lossy().into_owned()));
        assert!(!paths.contains(&local.to_string_lossy().into_owned()));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn deferred_extension_discovery_does_not_change_normal_loading() {
        let root = std::env::temp_dir().join(format!("dpi-extension-defer-{}", std::process::id()));
        let project = root.join("project");
        let agent = root.join("agent");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&agent).unwrap();
        let extension = root.join("extension.js");
        std::fs::write(
            &extension,
            r#"module.exports = function(api) { api.on("input", function() {}); };"#,
        )
        .unwrap();
        let options = || {
            let mut options =
                ResourceLoaderOptions::new(project.to_str().unwrap(), agent.to_str().unwrap());
            options.no_extensions = true;
            options.no_skills = true;
            options.no_prompt_templates = true;
            options.no_themes = true;
            options.no_context_files = true;
            options
                .additional_extension_paths
                .push(extension.to_string_lossy().into_owned());
            options
        };
        let mut normal = DefaultResourceLoader::new(options());
        normal.set_offline();
        normal
            .reload(&ResourceLoaderReloadOptions::default())
            .await
            .unwrap();
        assert_eq!(normal.extensions().extensions.len(), 1);
        let mut deferred = DefaultResourceLoader::new(options());
        deferred.set_offline();
        deferred.defer_extension_loading();
        deferred
            .reload(&ResourceLoaderReloadOptions::default())
            .await
            .unwrap();
        assert!(deferred.extensions().extensions.is_empty());
        assert_eq!(deferred.extension_paths(), normal.extension_paths());
        std::fs::remove_dir_all(root).unwrap();
    }
}
