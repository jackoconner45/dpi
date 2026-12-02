// The extension sources the loader's recorded tree is built from.
//
// They live here rather than in `coding_agent_extension_loader.rs` so the type-erasure suite can run the
// same `.ts` files through the stripper. The loader fixture is JavaScript in a `.ts` file on purpose: the
// original's jiti transpiles it and the port's shim provides `module`, so both loaders read the same text.
// The erasure suite checks the half that follows from that - every one of these files, with no TypeScript
// syntax, strips to JavaScript that parses.
#![allow(dead_code)]

/// An extension whose factory registers one handler and one command.
pub fn command_extension(command: &str) -> String {
    format!(
        "module.exports = function (api) {{\n\tapi.on(\"session_start\", () => {{}});\n\tapi.registerCommand({command:?}, {{ description: {description:?}, handler: async () => {{}} }});\n}};\n",
        description = format!("{command} command")
    )
}

/// An extension declaring one string flag, with a default.
pub fn flag_extension(flag: &str, value: &str) -> String {
    format!(
        "module.exports = function (api) {{\n\tapi.registerFlag({flag:?}, {{ description: {description:?}, type: \"string\", default: {value:?} }});\n}};\n",
        description = format!("{flag} flag")
    )
}

/// Every `.ts` file of the recorded tree, as the path `build_tree` writes it and its content.
pub fn fixture_sources() -> Vec<(&'static str, String)> {
    vec![
        (
            "work/.dpi/extensions/project.ts",
            command_extension("project"),
        ),
        (
            "work/.dpi/extensions/shared.ts",
            flag_extension("shared", "project"),
        ),
        (
            "work/.dpi/extensions/nested/index.ts",
            command_extension("nested"),
        ),
        (
            "agent/extensions/shared.ts",
            flag_extension("shared", "global"),
        ),
        (
            "agent/extensions/broken.ts",
            "module.exports = function () { throw new Error(\"factory exploded\"); };\n".to_owned(),
        ),
        (
            "agent/extensions/nofactory.ts",
            "module.exports = { value: 1 };\n".to_owned(),
        ),
        (
            "agent/extensions/throws-on-import.ts",
            "throw new Error(\"module exploded\");\n".to_owned(),
        ),
        ("agent/extensions/pkg/one.ts", command_extension("one")),
        (
            "agent/extensions/pkg2/index.ts",
            command_extension("pkg2-index"),
        ),
        (
            "configured/with-manifest/entry.ts",
            command_extension("configured-entry"),
        ),
        (
            "configured/with-manifest/index.ts",
            command_extension("configured-index"),
        ),
        ("configured/loose/a.ts", command_extension("loose-a")),
        ("configured/loose/b.ts", command_extension("loose-b")),
        ("configured/plain.ts", command_extension("plain")),
    ]
}
