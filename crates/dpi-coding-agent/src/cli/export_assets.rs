// Resolution of the HTML export's template assets, which this crate carries as data files.
//
// `exportFromFile` and `exportSessionToHtml` read six files from `getExportTemplateDir()`: the
// template, its CSS and script, and the three vendored bundles. The original resolves that directory
// from its own package (`import.meta.dirname`, or `DPI_PACKAGE_DIR`). The Rust crate has no
// `package.json` tree, so `config::get_package_dir` finds the repository root and
// `«package_dir»/src/core/export-html` does not exist - the export then failed with
// `No such file or directory` before this module.
//
// So the six files are copied into `crates/dpi-coding-agent/assets/export-html/` verbatim and resolved
// from this crate's own directory. They are the original's bytes, which is what the export's output
// is compared against; `config::get_export_template_dir` still prefers a package that actually holds
// the templates, so `DPI_PACKAGE_DIR` pointing at a TypeScript checkout keeps overriding.

/// The export assets' directory inside this crate, relative to [`crate::config::get_crate_dir`].
const ASSET_DIR: &str = "assets/export-html";

/// The directory this crate's export templates were copied into, as an absolute path.
///
/// The port is built and run from a source checkout, which is the layout the crate documents; a
/// binary installed elsewhere needs `DPI_PACKAGE_DIR` pointing at a package that carries the templates.
#[must_use]
pub fn export_template_dir() -> String {
    format!("{}/{ASSET_DIR}", crate::config::get_crate_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_export_assets_are_present() {
        // Every file `ExportTemplates::from_dir` reads. A missing one is the failure this module
        // exists to prevent, so the check names them rather than only the directory.
        for relative in [
            "template.html",
            "template.css",
            "template.js",
            "vendor/marked.min.js",
            "vendor/marked-cjk-friendly.min.js",
            "vendor/highlight.min.js",
        ] {
            let path = format!("{}/{relative}", export_template_dir());
            assert!(
                std::path::Path::new(&path).is_file(),
                "missing export asset {path}"
            );
        }
    }
}
