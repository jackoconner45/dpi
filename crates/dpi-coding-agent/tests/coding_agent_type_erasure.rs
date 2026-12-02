// The type eraser against the constructs a `.ts` extension may use, the loader's fixture tree, and the
// original's example extensions.
//
// The eraser's oracle is Node's `stripTypeScriptTypes` in strip-only mode. The spike that chose oxc compared
// the two by re-parsing both outputs as JavaScript modules and requiring the ASTs to match: 129 of 129 files
// both tools accept agreed, and the two files Node refuses are `<T>x` angle-bracket assertions, which this
// eraser accepts on purpose (in `.ts`, `<` after an expression cannot be JSX). Those recorded results are not
// re-run here; this suite asserts the properties that follow from them and that a change to the pinned oxc
// version would break:
//
//   * every per-construct case strips to source that parses as a JavaScript module, and stripping it again
//     is byte-identical;
//   * the type-only syntax is gone and the runtime half is still there;
//   * a construct whose erasure would change behaviour is refused by name;
//   * the loader fixture's `.ts` files and the original's examples strip and parse.
//
// The example tree is outside this repository. When it is absent the test says so and passes, which is how
// the crate's oracle tests treat a missing fixture.

use std::path::{Path, PathBuf};

use dpi_coding_agent::core::extensions::loader::{
    ExtensionModule, ExtensionModuleLoader, FileModuleLoader,
};
use dpi_coding_agent::extensions::js::type_erasure::strip;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

mod extension_fixture_sources;

/// `source` parses as a JavaScript module, which is what QuickJS receives.
#[track_caller]
fn assert_javascript(name: &str, source: &str) {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    assert!(
        parsed.errors.is_empty(),
        "{name}: the stripped source is not JavaScript: {:?}\n{source}",
        parsed.errors
    );
}

/// Strip `source`, assert it is JavaScript and that stripping it again changes nothing.
#[track_caller]
fn erase(name: &str, source: &str) -> String {
    let stripped = strip(source).unwrap_or_else(|error| panic!("{name}: {error}"));
    assert_javascript(name, &stripped);
    let again = strip(&stripped).unwrap_or_else(|error| panic!("{name}: a second strip: {error}"));
    assert_eq!(again, stripped, "{name}: stripping is not idempotent");
    stripped
}

/// One per-construct case: a name, its source, what must survive, and what must not.
struct Case {
    name: &'static str,
    source: &'static str,
    kept: &'static [&'static str],
    gone: &'static [&'static str],
}

const CASES: &[Case] = &[
    Case {
        name: "parameter annotations, defaults, rest and a destructured parameter",
        source: r#"
function f(a: number, b = 1, ...rest: string[]): void {}
const g = ({ x, y }: { x: number; y: string } = { x: 1, y: "s" }) => x;
"#,
        kept: &[
            "function f(a, b = 1, ...rest)",
            "const g = ({ x, y } = {",
            "}) => x;",
        ],
        gone: &[": number", ": string[]", ": string", "void"],
    },
    Case {
        name: "variable annotations, destructuring and a definite assignment",
        source: r#"
const x: number = 1;
let { a, b }: { a: number; b: string } = { a: 1, b: "s" };
let y!: number;
"#,
        kept: &["const x = 1;", "let { a, b } = {", "let y;"],
        gone: &[": number", ": string", "!: "],
    },
    Case {
        name: "class and object property annotations, declare field, definite and optional fields",
        source: r#"
class C {
	x: number = 1;
	y?: string;
	z!: boolean;
	declare d: number;
}
const o = { a: 1 } satisfies Record<string, number>;
"#,
        kept: &["class C {", "x = 1;", "y;", "z;", "const o = { a: 1 };"],
        gone: &["declare", "d:", "?:", "satisfies"],
    },
    Case {
        name: "return types, get/set and type predicates",
        source: r#"
class C {
	get v(): number { return 1; }
	set v(x: number) {}
	m(): asserts this is C {}
}
function isC(v: unknown): v is C { return true; }
"#,
        kept: &["get v()", "set v(x)", "m()", "function isC(v)"],
        gone: &[": number", "asserts this is C", ": unknown", "v is C"],
    },
    Case {
        name: "optional members",
        source: r#"
interface I { a?: string; m?(): void }
class C { p?: number; m?(): void {} }
"#,
        kept: &["class C {", "p;", "m()"],
        gone: &["interface", "?", "?: "],
    },
    Case {
        name: "generics on declarations",
        source: r#"
function id<T>(v: T): T { return v; }
class Box<T> { value!: T; }
const arrow = <T,>(v: T): T => v;
"#,
        kept: &[
            "function id(v)",
            "class Box {",
            "value;",
            "const arrow = (v) => v;",
        ],
        gone: &["<T>", "<T,>", ": T"],
    },
    Case {
        name: "generics at call sites",
        source: r#"
const m = new Map<string, number>();
id<number>(1);
tag<string>`x`;
"#,
        kept: &["new Map()", "id(1)", "tag`x`"],
        gone: &["<string", "<number>"],
    },
    Case {
        name: "as, as const, satisfies, non-null and an angle-bracket assertion",
        source: r#"
const a = value as number;
const b = value as const;
const c = value satisfies Foo;
const d = value!;
const e = <number>value;
const f = obj?.x! ?? 0;
const g = obj?.y!! ?? 1;
"#,
        kept: &[
            "const a = value;",
            "const b = value;",
            "const c = value;",
            "const d = value;",
            "const e = value;",
            "const f = obj?.x ?? 0;",
            "const g = obj?.y ?? 1;",
        ],
        gone: &[" as ", " satisfies ", "!", "<number>"],
    },
    Case {
        name: "interface and type alias, including a default-exported interface",
        source: r#"
interface A { x: number }
type B = A | null;
export default interface C { y: string }
"#,
        kept: &[],
        gone: &["interface", "type B", "export default"],
    },
    Case {
        name: "declare declarations, ambient modules and a declared enum",
        source: r#"
declare const a: number;
declare function f(): void;
declare class C {}
declare module "m" { export const x: string; }
declare global { interface Window { y: number } }
declare enum E { A }
"#,
        kept: &[],
        gone: &["declare", "enum", "module"],
    },
    Case {
        name: "type-only imports",
        source: r#"
import type { A } from "./a";
import { type B, C } from "./c";
import type * as NS from "./ns";
import D, { type E, F } from "./d";
"#,
        kept: &[
            "import { C } from \"./c\";",
            "import D, { F } from \"./d\";",
        ],
        gone: &["import type", "type B", "type E", "./a", "./ns"],
    },
    Case {
        name: "type-only exports",
        source: r#"
export type { A } from "./a";
export type * from "./b";
export type * as NS from "./c";
export { type G, H };
"#,
        kept: &["export { H };"],
        gone: &["export type", "./a", "./b", "./c", "type G"],
    },
    Case {
        name: "function overload signatures",
        source: r#"
function f(a: string): void;
function f(a: number): void;
function f(a: string | number): void {}
"#,
        kept: &["function f(a) {}"],
        gone: &[": string", ": number", ": void"],
    },
    Case {
        name: "abstract classes and members",
        source: r#"
abstract class Base {
	abstract m(): void;
	abstract x: number;
	concrete(): void {}
}
"#,
        kept: &["class Base {", "concrete()"],
        gone: &["abstract", "m();", "x;"],
    },
    Case {
        name: "implements and a generic base class",
        source: r#"
class C extends Base<number> implements I, J {}
"#,
        kept: &["class C extends Base {}"],
        gone: &["<number>", "implements"],
    },
    Case {
        name: "index signatures",
        source: r#"
interface I { [k: string]: number }
type T = { [k: string]: number };
class C { [k: string]: number }
"#,
        kept: &["class C {}"],
        gone: &["interface", "type T", "[k: string]"],
    },
    Case {
        name: "a this parameter",
        source: r#"
function f(this: Window, a: number): void {}
"#,
        kept: &["function f(a)"],
        gone: &["this:", ": Window"],
    },
    Case {
        name: "accessibility, readonly and static modifiers",
        source: r#"
class C {
	private x: number = 1;
	protected readonly y: string = "s";
	public static z = 2;
	private m(): void {}
}
"#,
        kept: &["class C {", "x = 1;", "y = \"s\";", "static z = 2;", "m()"],
        gone: &["private", "protected", "readonly", "public"],
    },
    Case {
        name: "an anonymous default export keeps its shape for the CommonJS rewriter",
        source: "export default function (dpi: ExtensionAPI): void {}\n",
        kept: &["export default function(dpi)"],
        gone: &["ExtensionAPI", ": void"],
    },
];

#[test]
fn every_construct_strips_to_idempotent_javascript() {
    for case in CASES {
        let stripped = erase(case.name, case.source);
        for kept in case.kept {
            assert!(
                stripped.contains(kept),
                "{}: {kept:?} is missing from\n{stripped}",
                case.name
            );
        }
        for gone in case.gone {
            assert!(
                !stripped.contains(gone),
                "{}: {gone:?} survived in\n{stripped}",
                case.name
            );
        }
    }
}

/// Each construct that genuinely cannot be erased is refused here by name, not emitted as broken
/// JavaScript.
///
/// A constructor parameter property is deliberately *not* in this list: Node's strip-only mode
/// refuses one, but the original runs extensions through a full transpile, so the port erases it the
/// way `tsc` emits it (`this.x = x` at the top of the constructor). That is what
/// `a_parameter_property_becomes_an_assignment` below pins, because a provider extension depends on
/// it.
#[test]
fn non_erasable_constructs_are_refused_by_name() {
    let cases = [
        ("enum", "enum Color { Red, Green }\n"),
        ("namespace", "namespace N { export const x = 1; }\n"),
        ("decorator", "@sealed\nclass C {}\n"),
    ];
    for (construct, source) in cases {
        let error = strip(source).expect_err("the construct is refused");
        assert!(
            error.contains(construct),
            "the refusal does not name {construct:?}: {error}"
        );
    }
}

/// A constructor parameter property is erased the way `tsc` emits it, not refused.
#[test]
fn a_parameter_property_becomes_an_assignment() {
    let stripped = strip("class C { constructor(private x: number) {} }\n")
        .expect("a parameter property is erasable");
    assert!(
        stripped.contains("this.x = x;"),
        "the parameter property became an assignment: {stripped}"
    );
    assert!(
        !stripped.contains("private"),
        "the modifier is gone: {stripped}"
    );
}

/// A refusal reports every distinct construct once, in a stable order.
#[test]
fn a_refusal_lists_each_construct_once() {
    let error = strip("enum A { X }\nenum B { Y }\nnamespace N { export const z = 1; }\n")
        .expect_err("the constructs are refused");
    assert_eq!(error.matches("enum").count(), 1, "{error}");
    assert!(error.contains("enum, namespace"), "{error}");
}

/// Ambient forms are type-only, so they are erased rather than refused.
#[test]
fn ambient_forms_are_erased_not_refused() {
    let stripped = erase(
        "declare enum E { A }\ndeclare namespace N { const x: number; }\n",
        "declare enum E { A }\ndeclare namespace N { const x: number; }\n",
    );
    assert!(stripped.trim().is_empty(), "{stripped}");
}

/// A syntax error names the line, so an extension author has somewhere to look.
#[test]
fn a_parse_error_names_its_line() {
    let error = strip("const x = 1;\nconst y: = 2;\n").expect_err("the source does not parse");
    assert!(error.contains("could not be parsed"), "{error}");
    assert!(error.contains("line 2"), "{error}");
}

/// The loader path, not just the transformer: a `.ts` file the default loader reads reaches the engine as
/// JavaScript, and a refusal carries the path and the construct.
#[test]
fn the_file_loader_erases_a_typescript_extension() {
    let directory = std::env::temp_dir().join(format!("dpi-ts-erasure-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("typed.ts");
    std::fs::write(
        &path,
        "type Name = string;\ninterface P { name: Name }\nexport default function (dpi: any): void {}\n",
    )
    .unwrap();

    let module = FileModuleLoader
        .load(&path)
        .expect("the TypeScript extension loads");
    match module {
        ExtensionModule::Scripted(source) => {
            assert!(
                !source.contains("interface") && !source.contains("type Name"),
                "type-only syntax survived: {source}"
            );
            assert!(
                source.contains("export default function(dpi)"),
                "the erased default export is not in the printer's shape: {source}"
            );
        }
        ExtensionModule::Factory(_) => panic!("a file on disk is scripted, not a Rust factory"),
    }

    std::fs::write(&path, "enum E { A }\n").unwrap();
    let error = FileModuleLoader
        .load(&path)
        .expect_err("the enum is refused");
    assert!(error.contains("enum"), "{error}");
    assert!(
        error.contains("typed.ts"),
        "the refusal names the file: {error}"
    );
    std::fs::remove_dir_all(directory).unwrap();
}

/// The loader fixture's `.ts` files are JavaScript in a TypeScript file, so erasure must leave them usable.
#[test]
fn the_loader_fixture_sources_strip_and_parse() {
    for (path, source) in extension_fixture_sources::fixture_sources() {
        let stripped = erase(path, &source);
        assert!(
            !stripped.trim().is_empty(),
            "{path}: the whole body was lost:\n{stripped}"
        );
        if source.contains("module.exports") {
            assert!(
                stripped.contains("module.exports"),
                "{path}: the CommonJS body was lost:\n{stripped}"
            );
        }
    }
}

/// Every `.ts` under `dir`, at any depth.
fn typescript_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            typescript_files(&path, files);
        } else if path.extension().and_then(std::ffi::OsStr::to_str) == Some("ts") {
            files.push(path);
        }
    }
}

/// The original's examples are the corpus the spike measured: all of them strip and parse.
#[test]
fn the_original_example_extensions_strip_and_parse() {
    let examples = Path::new("/home/malachi/pi/packages/coding-agent/examples/extensions");
    if !examples.is_dir() {
        eprintln!(
            "skipped: the original's examples are absent at {}",
            examples.display()
        );
        return;
    }
    let mut files = Vec::new();
    typescript_files(examples, &mut files);
    assert!(!files.is_empty(), "the example tree holds no .ts files");
    for path in &files {
        let source = std::fs::read_to_string(path).expect("the example is readable");
        erase(&path.display().to_string(), &source);
    }
    eprintln!("stripped and parsed {} example extensions", files.len());
}
