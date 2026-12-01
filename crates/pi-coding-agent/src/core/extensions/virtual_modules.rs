// `core/extensions/virtual-modules.ts`: the module specifiers an extension may import, and what answers each.
//
// The original is a table of modules `jiti` serves from memory when pi runs as a compiled binary (or as the
// bundled Node distribution). In a source checkout `loader.ts` uses `alias` instead and resolves the same
// specifiers to `dist/` paths; the two paths exist because a bundled binary has no `node_modules` to resolve
// against.
//
// ## What the table is, given a module loader
//
// The mechanism is `extensions/js/`: `modules::BUILTINS` is the specifier table the linker reads, and the
// module objects behind it are built by `modules.js` (the Node core surface) and by one file per package
// under `extensions/js/virtual/`. A `.ts` or `.js` extension is compiled by QuickJS's own linker, so an
// `import` statement resolves against that table, and a CommonJS extension reaches the same objects through
// `__require`.
//
// This table is therefore the *contract* rather than the mechanism: what the original serves, and which
// file in this build answers it. Every specifier the original lists has an answer; a reviewer reads this
// to find which file to change, and a diagnostic enumerates the specifiers.
//
// ## Beyond the original's table
//
// An extension may also import a package by name from `node_modules` (the `jiti` it resolves the way Node
// does), and three npm packages are *served* as shims rather than resolved from disk: `yaml`, `jiti` and
// `typescript`. Those are named in [`NPM_SHIMS`] instead of in the table, because the original serves them
// from a real `node_modules` and this build answers them from `virtual/node_extra.js` — a deviation a
// reader has to be able to see.
//
// A specifier whose surface is only partly ported says so at the point it matters: `@earendil-works/pi-ai`'s
// compat entry point is the strict superset of the pi-ai root, and both answer the same object here.

/// What answers for one specifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VirtualModuleTarget {
    /// A Rust module of this workspace that carries the same surface.
    Module(&'static str),
    /// Nothing in this build, and why.
    Unavailable(&'static str),
}

/// One specifier an extension may import and what answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualModule {
    /// The specifier as an extension writes it.
    pub specifier: &'static str,
    /// What answers it.
    pub target: VirtualModuleTarget,
}

/// Every specifier the original serves, with the module that answers it here.
///
/// In the original table's order: the two TypeBox spellings, the agent core and the TUI, pi-ai's six entry
/// points, this package, then the legacy `@mariozechner` aliases of the same five packages. The aliases are
/// kept because an extension written before the rename imports them, and dropping them would be a silent
/// regression rather than a decision.
pub const VIRTUAL_MODULES: &[VirtualModule] = &[
    VirtualModule {
        specifier: "typebox",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "typebox/compile",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "typebox/value",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "@sinclair/typebox",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "@sinclair/typebox/compile",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "@sinclair/typebox/value",
        target: VirtualModuleTarget::Module("extensions/js/virtual/typebox.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-agent-core",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_agent_core.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-tui",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_tui.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-ai",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-ai/compat",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-ai/models",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-ai/oauth",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-ai/providers/all",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@earendil-works/pi-coding-agent",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_coding_agent.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-agent-core",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_agent_core.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-tui",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_tui.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-ai",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-ai/compat",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-ai/models",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-ai/oauth",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-ai/providers/all",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_ai.js"),
    },
    VirtualModule {
        specifier: "@mariozechner/pi-coding-agent",
        target: VirtualModuleTarget::Module("extensions/js/virtual/pi_coding_agent.js"),
    },
];

/// The npm packages this build *serves* instead of resolving them from `node_modules`.
///
/// The original resolves each of these from a real `node_modules`; a compiled pi has none, so an extension
/// that imports one would fail to link. This build answers them from `virtual/node_extra.js`, which is a
/// superset of the original's behaviour for a bundled binary and a deviation for a source checkout. Named
/// here so the deviation is a decision a reader can find rather than an undocumented shim.
pub const NPM_SHIMS: &[(&str, &str)] = &[
    (
        "yaml",
        "`stringify` is this build's own writer over the block subset an extension saves; `parse` is the \
         workspace's YAML frontmatter parser, which reads the same grammar a document uses.",
    ),
    (
        "jiti",
        "`createJiti` answers a function that requires through this engine's own module loader, which is \
         what an extension importing jiti is asking for.",
    ),
    (
        "typescript",
        "`transpileModule` answers its source unchanged: TypeScript's compiler is not in this build, and a \
         file that is already JavaScript - which every compiled extension is - needs no transpile.",
    ),
];

/// The entry for a specifier, or `None` when the original serves nothing under it.
#[must_use]
pub fn resolve_virtual_module(specifier: &str) -> Option<&'static VirtualModule> {
    VIRTUAL_MODULES
        .iter()
        .find(|module| module.specifier == specifier)
}

/// Every specifier the original serves, sorted, which is what a diagnostic enumerates.
#[must_use]
pub fn virtual_module_specifiers() -> Vec<&'static str> {
    let mut specifiers: Vec<&'static str> = VIRTUAL_MODULES
        .iter()
        .map(|module| module.specifier)
        .collect();
    specifiers.sort_unstable();
    specifiers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_legacy_alias_resolves_like_its_rename() {
        // An extension written before the rename imports the old spelling, so the two must not diverge.
        for (legacy, current) in [
            (
                "@mariozechner/pi-agent-core",
                "@earendil-works/pi-agent-core",
            ),
            ("@mariozechner/pi-tui", "@earendil-works/pi-tui"),
            ("@mariozechner/pi-ai", "@earendil-works/pi-ai"),
            ("@mariozechner/pi-ai/compat", "@earendil-works/pi-ai/compat"),
            ("@mariozechner/pi-ai/models", "@earendil-works/pi-ai/models"),
            ("@mariozechner/pi-ai/oauth", "@earendil-works/pi-ai/oauth"),
            (
                "@mariozechner/pi-ai/providers/all",
                "@earendil-works/pi-ai/providers/all",
            ),
            (
                "@mariozechner/pi-coding-agent",
                "@earendil-works/pi-coding-agent",
            ),
            ("@sinclair/typebox", "typebox"),
            ("@sinclair/typebox/compile", "typebox/compile"),
            ("@sinclair/typebox/value", "typebox/value"),
        ] {
            let legacy_module =
                resolve_virtual_module(legacy).expect("the legacy spelling is listed");
            let current_module =
                resolve_virtual_module(current).expect("the new spelling is listed");
            assert_eq!(
                legacy_module.target, current_module.target,
                "{legacy} and {current} must answer the same"
            );
        }
    }

    #[test]
    fn every_specifier_is_listed_once_and_an_unavailable_one_says_why() {
        let specifiers = virtual_module_specifiers();
        let mut unique = specifiers.clone();
        unique.dedup();
        assert_eq!(
            unique.len(),
            specifiers.len(),
            "a specifier is listed twice"
        );
        assert_eq!(specifiers.len(), VIRTUAL_MODULES.len());
        for module in VIRTUAL_MODULES {
            if let VirtualModuleTarget::Unavailable(reason) = module.target {
                assert!(
                    reason.len() > 10,
                    "{} is unavailable without a reason a reader can act on",
                    module.specifier
                );
            }
        }
        // `jiti` itself is the loader that has no counterpart, so it is not a module an extension imports.
        assert!(resolve_virtual_module("jiti").is_none());
    }
}
