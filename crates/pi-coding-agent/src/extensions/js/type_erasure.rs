// Type erasure for `.ts` extensions: the TypeScript a file contains, as the JavaScript QuickJS evaluates.
//
// The original imports a `.ts` extension through `jiti`, which compiles it. This port evaluates an
// extension's text in QuickJS, which parses JavaScript only, so a file written in TypeScript has to be
// reduced to JavaScript first. [`strip`] does that with a parse, a visitor, and a print: no type checking,
// no emit of helpers, and no Node at runtime.
//
// ## What it erases
//
// The erasable half of TypeScript: annotations on bindings, parameters and properties; `interface`, `type`,
// `declare` and type-only `import`/`export`; generics on declarations and at call sites; `as`, `satisfies`,
// `!`, and angle-bracket assertions; optional markers; `abstract`; overload signatures; `implements`,
// `extends Base<T>`; and the accessibility/`readonly`/`override` modifiers. A statement that exists only for
// the type checker is dropped; a construct that also has a runtime half keeps the runtime half.
//
// ## What it refuses, and why
//
// `enum`, a `namespace` with a runtime body, a constructor parameter property, and a decorator each change
// what the program does at runtime, so erasing their types would produce a program that does something
// else. Node's strip-only mode refuses the first three for the same reason; no eraser can handle decorators
// because the decorator's own code has to run. A refusal names the construct, and the loader reports it, so
// the extension author sees why a file did not load instead of a QuickJS parse error.
//
// Angle-bracket assertions (`<T>value`) are erased even though Node's strip-only mode refuses them. In a
// `.ts` file `<` after an expression can only be an assertion, so accepting them loses nothing; they are a
// superset of Node's behaviour, not a divergence on a file both tools accept.
//
// `.tsx` is deliberately not accepted by discovery: JSX is not TypeScript syntax, erasing types leaves it
// in place, and QuickJS cannot parse it.

use std::path::Path;

use oxc_allocator::{Allocator, TakeIn, Vec as ArenaVec};
use oxc_ast::ast::{
    AccessorProperty, ArrowFunctionExpression, BindingPattern, BindingPatternKind, CallExpression,
    ChainElement, Class, ClassElement, Declaration, Decorator, ExportDefaultDeclarationKind,
    Expression, FormalParameter, Function, ImportDeclarationSpecifier, MethodDefinition,
    MethodDefinitionKind, MethodDefinitionType, NewExpression, Program, PropertyDefinition,
    PropertyDefinitionType, SimpleAssignmentTarget, Statement, TSEnumDeclaration,
    TSModuleDeclaration, TaggedTemplateExpression, VariableDeclarator,
};
use oxc_ast_visit::{VisitMut, walk_mut};
use oxc_codegen::Codegen;
use oxc_diagnostics::OxcDiagnostic;
use oxc_parser::Parser;
use oxc_span::SourceType;
use oxc_syntax::scope::ScopeFlags;

/// JavaScript for the TypeScript source `source`.
///
/// # Errors
///
/// `source` is not parseable TypeScript, or it uses a construct that cannot be erased without changing
/// runtime behaviour: `enum`, a `namespace` with a runtime body, a constructor parameter property, or a
/// decorator. The message names the construct.
pub fn strip(source: &str) -> Result<String, String> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
    if !parsed.errors.is_empty() {
        let messages: Vec<String> = parsed
            .errors
            .iter()
            .map(|error| parse_error(error, source))
            .collect();
        return Err(format!(
            "TypeScript could not be parsed: {}",
            messages.join("; ")
        ));
    }

    let mut program = parsed.program;
    let mut eraser = Eraser {
        allocator: &allocator,
        refused: Vec::new(),
    };
    eraser.visit_program(&mut program);
    if !eraser.refused.is_empty() {
        let mut refused = eraser.refused;
        refused.sort_unstable();
        refused.dedup();
        return Err(format!(
            "TypeScript syntax that cannot be erased without changing runtime behaviour: {}",
            refused.join(", ")
        ));
    }
    Ok(Codegen::new().build(&program).code)
}

/// The JavaScript an extension file's text evaluates to: `source` unchanged for a `.js` file, and [`strip`]ped
/// for a `.ts` one.
///
/// # Errors
///
/// A `.ts` file that [`strip`] refuses.
pub fn erase_extension_source(path: &Path, source: &str) -> Result<String, String> {
    if path.extension().and_then(std::ffi::OsStr::to_str) == Some("ts") {
        return strip(source);
    }
    Ok(source.to_owned())
}

/// Whether `source` is an ES module rather than a CommonJS one.
///
/// The engine decides with this which of its two load paths a file takes: a module is declared and
/// linked by QuickJS (so `import`, `import.meta`, `import()` and top-level `await` are the engine's
/// own), and anything else is evaluated with the CommonJS wrapper `modules.js` installs. The test is a
/// top-level `import`/`export` statement in a source that parses as a module, which is exactly what
/// distinguishes the two — a CommonJS file writing `module.exports` has neither, and a module with
/// only side-effect imports has the first.
#[must_use]
pub fn is_es_module(source: &str) -> bool {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::mjs()).parse();
    if !parsed.errors.is_empty() {
        // Not parseable as a module: the CommonJS path reports the syntax error with its own line.
        return false;
    }
    parsed.program.body.iter().any(|statement| {
        matches!(
            statement,
            Statement::ImportDeclaration(_)
                | Statement::ExportNamedDeclaration(_)
                | Statement::ExportDefaultDeclaration(_)
                | Statement::ExportAllDeclaration(_)
        )
    })
}

/// A parse error with the line its first label points at, when the parser recorded one.
///
/// The parser's message alone (`Unexpected token`) gives the extension author nothing to search for.
fn parse_error(error: &OxcDiagnostic, source: &str) -> String {
    let line = error
        .labels
        .as_ref()
        .and_then(|labels| labels.first())
        .map(|label| {
            let offset = label.offset().min(source.len());
            source[..offset].matches('\n').count() + 1
        });
    match line {
        Some(line) => format!("line {line}: {}", error.message),
        None => error.message.to_string(),
    }
}

/// The visitor that removes type-only syntax in place.
struct Eraser<'a> {
    allocator: &'a Allocator,
    /// The constructs that cannot be erased, in the order the walk found them.
    refused: Vec<&'static str>,
}

/// Whether a statement exists only for the type checker.
///
/// An import or export is a statement in this AST, but its own rules are in [`Eraser::keep_statement`];
/// this answers for declarations and for the `declare` forms.
fn is_type_only_statement(statement: &Statement<'_>) -> bool {
    match statement {
        Statement::TSInterfaceDeclaration(_) | Statement::TSTypeAliasDeclaration(_) => true,
        // `declare namespace X`, `declare enum E`, `declare module "m"`, `declare global`.
        Statement::TSModuleDeclaration(module) => module.declare,
        Statement::TSEnumDeclaration(r#enum) => r#enum.declare,
        Statement::VariableDeclaration(declaration) => declaration.declare,
        // A body-less function declaration is an overload signature, not an implementation.
        Statement::FunctionDeclaration(function) => function.declare || function.body.is_none(),
        Statement::ClassDeclaration(class) => class.declare,
        _ => false,
    }
}

/// The expression inside an assertion-like wrapper.
fn asserted_expression<'a>(
    expression: &mut Expression<'a>,
    allocator: &'a Allocator,
) -> Option<Expression<'a>> {
    match expression {
        Expression::TSAsExpression(expression) => Some(expression.expression.take_in(allocator)),
        Expression::TSSatisfiesExpression(expression) => {
            Some(expression.expression.take_in(allocator))
        }
        Expression::TSTypeAssertion(expression) => Some(expression.expression.take_in(allocator)),
        Expression::TSNonNullExpression(expression) => {
            Some(expression.expression.take_in(allocator))
        }
        Expression::TSInstantiationExpression(expression) => {
            Some(expression.expression.take_in(allocator))
        }
        _ => None,
    }
}

/// The chain element an unwrapped non-null expression's inner expression is, when the chain can hold it.
///
/// An optional chain stores its operands as [`ChainElement`]s rather than expressions, so `obj?.x!` keeps
/// its `!` in a place [`Eraser::visit_expression`] never sees. The parser puts a member or call there, which
/// is the whole enum minus the non-null wrapper itself.
fn chain_element_from_expression<'a>(expression: Expression<'a>) -> Option<ChainElement<'a>> {
    match expression {
        Expression::CallExpression(call) => Some(ChainElement::CallExpression(call)),
        Expression::ComputedMemberExpression(member) => {
            Some(ChainElement::ComputedMemberExpression(member))
        }
        Expression::StaticMemberExpression(member) => {
            Some(ChainElement::StaticMemberExpression(member))
        }
        Expression::PrivateFieldExpression(member) => {
            Some(ChainElement::PrivateFieldExpression(member))
        }
        _ => None,
    }
}

/// The assignment target an unwrapped assertion's inner expression is, when it can be one.
///
/// The same shape as [`chain_element_from_expression`], for the other tree position an assertion can sit
/// in: an identifier or a member expression, which is everything a `++`/`--`/`=` operand may be.
fn assignment_target_from_expression<'a>(
    expression: Expression<'a>,
    allocator: &'a Allocator,
) -> Option<SimpleAssignmentTarget<'a>> {
    match expression {
        Expression::Identifier(identifier) => Some(
            SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier),
        ),
        Expression::StaticMemberExpression(member) => {
            Some(SimpleAssignmentTarget::StaticMemberExpression(member))
        }
        Expression::ComputedMemberExpression(member) => {
            Some(SimpleAssignmentTarget::ComputedMemberExpression(member))
        }
        Expression::PrivateFieldExpression(member) => {
            Some(SimpleAssignmentTarget::PrivateFieldExpression(member))
        }
        // `(x!)!`: unwrap the next layer rather than refusing.
        Expression::TSNonNullExpression(mut expression) => {
            assignment_target_from_expression(expression.expression.take_in(allocator), allocator)
        }
        _ => None,
    }
}

impl<'a> Eraser<'a> {
    /// Keep, erase, or refuse one statement.
    ///
    /// Imports and exports are statements here, so their type-only forms are handled next to the
    /// declarations rather than in a second pass.
    fn keep_statement(&mut self, statement: &mut Statement<'a>) -> bool {
        if is_type_only_statement(statement) {
            return false;
        }
        match statement {
            Statement::ImportDeclaration(import) => {
                if import.import_kind.is_type() {
                    return false;
                }
                // `import { type A, B }`: drop the type specifiers and keep the import, so the module is
                // still evaluated. The empty `import {} from "x"` that remains is the form Node's
                // stripper also prints.
                if let Some(specifiers) = &mut import.specifiers {
                    specifiers.retain(|specifier| match specifier {
                        ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                            !specifier.import_kind.is_type()
                        }
                        _ => true,
                    });
                }
                true
            }
            Statement::ExportNamedDeclaration(export) => {
                if export.export_kind.is_type() {
                    return false;
                }
                if let Some(declaration) = &export.declaration {
                    return !matches!(
                        declaration,
                        Declaration::TSInterfaceDeclaration(_)
                            | Declaration::TSTypeAliasDeclaration(_)
                    );
                }
                export
                    .specifiers
                    .retain(|specifier| !specifier.export_kind.is_type());
                true
            }
            Statement::ExportAllDeclaration(export) => !export.export_kind.is_type(),
            Statement::ExportDefaultDeclaration(export) => !matches!(
                export.declaration,
                ExportDefaultDeclarationKind::TSInterfaceDeclaration(_)
            ),
            // These three import/export forms have no JavaScript equivalent, and rewriting them would be a
            // guess about the extension's module system rather than an erasure.
            Statement::TSExportAssignment(_) => {
                self.refused.push("`export =`");
                false
            }
            Statement::TSImportEqualsDeclaration(_) => {
                self.refused.push("`import =`");
                false
            }
            Statement::TSNamespaceExportDeclaration(_) => {
                self.refused.push("`export as namespace`");
                false
            }
            _ => true,
        }
    }
}

impl<'a> VisitMut<'a> for Eraser<'a> {
    fn visit_program(&mut self, program: &mut Program<'a>) {
        program
            .body
            .retain_mut(|statement| self.keep_statement(statement));
        walk_mut::walk_program(self, program);
    }

    fn visit_statements(&mut self, statements: &mut ArenaVec<'a, Statement<'a>>) {
        statements.retain_mut(|statement| self.keep_statement(statement));
        walk_mut::walk_statements(self, statements);
    }

    fn visit_expression(&mut self, expression: &mut Expression<'a>) {
        // Unwrap nested assertions (`x as T as U`) before the walk so the inner expression is visited once.
        while let Some(inner) = asserted_expression(expression, self.allocator) {
            *expression = inner;
        }
        walk_mut::walk_expression(self, expression);
    }

    /// Unwraps a TypeScript assertion used as an assignment target.
    ///
    /// `x!--`, `x as any = 1` and `(<T>x)++` put the assertion in [`SimpleAssignmentTarget`] rather than
    /// in an [`Expression`], which is a different tree position: a visitor that only overrides
    /// [`Self::visit_expression`] leaves the `!` in the printed output, and QuickJS then reads `x!--` as
    /// `x!` followed by a decrement and refuses the file. Unwrapping here is what makes an update
    /// expression over a non-null assertion print as plain JavaScript.
    fn visit_simple_assignment_target(&mut self, target: &mut SimpleAssignmentTarget<'a>) {
        let replacement = match target {
            SimpleAssignmentTarget::TSNonNullExpression(expression) => {
                Some(expression.expression.take_in(self.allocator))
            }
            SimpleAssignmentTarget::TSAsExpression(expression) => {
                Some(expression.expression.take_in(self.allocator))
            }
            SimpleAssignmentTarget::TSSatisfiesExpression(expression) => {
                Some(expression.expression.take_in(self.allocator))
            }
            SimpleAssignmentTarget::TSTypeAssertion(expression) => {
                Some(expression.expression.take_in(self.allocator))
            }
            _ => None,
        };
        if let Some(expression) = replacement
            && let Some(unwrapped) = assignment_target_from_expression(expression, self.allocator)
        {
            *target = unwrapped;
        }
        walk_mut::walk_simple_assignment_target(self, target);
    }

    fn visit_chain_element(&mut self, element: &mut ChainElement<'a>) {
        let replacement = match element {
            ChainElement::TSNonNullExpression(non_null) => {
                // `a?.b!!` nests the wrappers; unwrap them all before the chain element is restored.
                let mut expression = non_null.expression.take_in(self.allocator);
                while let Expression::TSNonNullExpression(mut inner) = expression {
                    expression = inner.expression.take_in(self.allocator);
                }
                chain_element_from_expression(expression)
            }
            _ => None,
        };
        if let Some(replacement) = replacement {
            *element = replacement;
        }
        walk_mut::walk_chain_element(self, element);
    }

    fn visit_binding_pattern(&mut self, pattern: &mut BindingPattern<'a>) {
        pattern.type_annotation = None;
        pattern.optional = false;
        walk_mut::walk_binding_pattern(self, pattern);
    }

    fn visit_function(&mut self, function: &mut Function<'a>, flags: ScopeFlags) {
        function.type_parameters = None;
        function.return_type = None;
        function.this_param = None;
        function.declare = false;
        walk_mut::walk_function(self, function, flags);
    }

    fn visit_arrow_function_expression(&mut self, function: &mut ArrowFunctionExpression<'a>) {
        function.type_parameters = None;
        function.return_type = None;
        walk_mut::walk_arrow_function_expression(self, function);
    }

    fn visit_class(&mut self, class: &mut Class<'a>) {
        class.declare = false;
        class.r#abstract = false;
        class.type_parameters = None;
        class.super_type_arguments = None;
        class.implements.clear();
        // A member that exists only for the type checker is not a member JavaScript can have.
        class.body.body.retain(|element| match element {
            ClassElement::TSIndexSignature(_) => false,
            ClassElement::PropertyDefinition(property) => {
                !property.declare
                    && property.r#type != PropertyDefinitionType::TSAbstractPropertyDefinition
            }
            ClassElement::MethodDefinition(method) => {
                method.value.body.is_some()
                    && method.r#type != MethodDefinitionType::TSAbstractMethodDefinition
            }
            _ => true,
        });
        walk_mut::walk_class(self, class);
    }

    fn visit_property_definition(&mut self, property: &mut PropertyDefinition<'a>) {
        property.type_annotation = None;
        property.optional = false;
        property.definite = false;
        property.readonly = false;
        property.accessibility = None;
        walk_mut::walk_property_definition(self, property);
    }

    fn visit_accessor_property(&mut self, property: &mut AccessorProperty<'a>) {
        property.type_annotation = None;
        property.definite = false;
        walk_mut::walk_accessor_property(self, property);
    }

    fn visit_formal_parameter(&mut self, parameter: &mut FormalParameter<'a>) {
        // A parameter property reaching here is one `visit_method_definition` did not transform - a
        // plain function's parameter, where the modifier does nothing - so the modifier is dropped
        // and nothing is synthesised. The constructor case is handled where the assignment is emitted.
        parameter.accessibility = None;
        parameter.readonly = false;
        parameter.r#override = false;
        walk_mut::walk_formal_parameter(self, parameter);
    }

    fn visit_method_definition(&mut self, method: &mut MethodDefinition<'a>) {
        method.optional = false;
        method.accessibility = None;
        // A constructor parameter property is a *transform*, not an erasure: `constructor(private x)`
        // assigns `this.x` at run time. Strip-only mode refuses it, which leaves a real extension
        // unloadable, so the assignment is synthesised here and the modifier removed - the same shape
        // `tsc` emits, and the reason `visit_formal_parameter` no longer has to refuse.
        let mut assigned = Vec::new();
        if method.kind == MethodDefinitionKind::Constructor {
            {
                let parameters = &mut method.value.params.items;
                for parameter in parameters.iter_mut() {
                    if !(parameter.accessibility.is_some()
                        || parameter.readonly
                        || parameter.r#override)
                    {
                        continue;
                    }
                    parameter.accessibility = None;
                    parameter.readonly = false;
                    parameter.r#override = false;
                    if let BindingPatternKind::BindingIdentifier(identifier) =
                        &parameter.pattern.kind
                    {
                        assigned.push(identifier.name.to_string());
                    }
                }
            }
        }
        walk_mut::walk_method_definition(self, method);
        if assigned.is_empty() {
            return;
        }
        let Some(body) = &mut method.value.body else {
            return;
        };
        let mut statements: Vec<Statement<'a>> = Vec::with_capacity(assigned.len());
        for name in assigned {
            // The parser borrows its source for the arena's lifetime, so the snippet is arena-allocated
            // rather than a local `String`.
            let snippet = self.allocator.alloc_str(&format!("this.{name} = {name};"));
            let parsed = Parser::new(self.allocator, snippet, SourceType::unambiguous()).parse();
            if let Some(statement) = parsed.program.body.into_iter().next() {
                statements.push(statement);
            }
        }
        // A derived class's `this` is only usable after `super(...)`, so the assignments go after it.
        let after_super = matches!(
            body.statements.first(),
            Some(Statement::ExpressionStatement(statement))
                if matches!(&statement.expression, Expression::CallExpression(call) if matches!(&call.callee, Expression::Super(_)))
        );
        let at = usize::from(after_super);
        for (offset, statement) in statements.into_iter().enumerate() {
            body.statements.insert(at + offset, statement);
        }
    }

    fn visit_variable_declarator(&mut self, declarator: &mut VariableDeclarator<'a>) {
        declarator.definite = false;
        walk_mut::walk_variable_declarator(self, declarator);
    }

    fn visit_call_expression(&mut self, call: &mut CallExpression<'a>) {
        call.type_arguments = None;
        walk_mut::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, new: &mut NewExpression<'a>) {
        new.type_arguments = None;
        walk_mut::walk_new_expression(self, new);
    }

    fn visit_tagged_template_expression(&mut self, template: &mut TaggedTemplateExpression<'a>) {
        template.type_arguments = None;
        walk_mut::walk_tagged_template_expression(self, template);
    }

    fn visit_ts_enum_declaration(&mut self, _: &mut TSEnumDeclaration<'a>) {
        self.refused.push("enum");
    }

    fn visit_ts_module_declaration(&mut self, module: &mut TSModuleDeclaration<'a>) {
        // `declare namespace` is type-only and was already dropped; a namespace with a body emits code.
        if !module.declare {
            self.refused.push("namespace");
        }
    }

    fn visit_decorator(&mut self, _: &mut Decorator<'a>) {
        // A decorator's expression has to run, and JavaScript has no decorator syntax, so there is nothing
        // to erase here.
        self.refused.push("decorator");
    }
}
