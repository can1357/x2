//! Abstract syntax tree of one parsed `TypeScript` or `JavaScript` source file.
//!
//! The tree holds only constructs with runtime meaning (`ECMAScript` 2022 plus the
//! runtime parts of `TypeScript`: `enum`, `namespace`, parameter properties). The
//! parser produces it; the scope analyzer and the code generator only read it.
//!
//! # What the parser erases
//!
//! Every pure type construct disappears and leaves no node behind:
//!
//! - type annotations on bindings, parameters, return types, fields and catch
//!   parameters (simple ones survive as an advisory [`TypeHint`]);
//! - `interface`, `type` aliases, `declare` declarations of every kind (`declare
//!   const`, `declare function`, `declare class`, `declare enum`, `declare namespace`,
//!   `declare module "…"`, `declare global`), function overload signatures without a
//!   body, `abstract` members, index signatures, `declare` fields;
//! - type parameters and type arguments (`f<T>(x)`, `new Map<K, V>()`, `` tag<T>`…` ``,
//!   instantiation expressions `f<T>`), `implements` clauses, `extends` type arguments;
//! - expression-level assertions: `x as T`, `x satisfies T`, `<T>x`, the non-null
//!   assertion `x!`, the definite-assignment `let x!: T` and optional `x?` markers;
//! - modifiers `public`, `private`, `protected`, `readonly`, `override`, `abstract`
//!   (an abstract class is an ordinary class), `declare`;
//! - the `this` parameter `function f(this: T, …)`;
//! - `import type …`, `export type …`, and `type` specifiers inside braces
//!   (`import { type A, b }` keeps only `b`);
//! - non-instantiated namespaces (a `namespace` whose body is empty once types are
//!   erased, recursively), exactly as `tsc` emits nothing for them.
//!
//! Parentheses leave no node either: `(a)` parses to `a`. The only place grouping
//! changes meaning, an optional chain cut short by parentheses (`(a?.b).c`), is
//! explicit through [`Expr::OptionalChain`].
//!
//! The parser rejects (with a `CompileError`) syntax the tree cannot hold: `with`,
//! decorators, legacy octal literals and escapes, `for (var x = 0 in o)`, HTML
//! comments, and `import x = require(…)` / `export =` outside modules.
//!
//! # Semantics
//!
//! All code is compiled with strict-mode semantics (module code is strict, and
//! `tsc` output is strict in practice): block-level function declarations are
//! block scoped and `this` is not coerced. An assignment to a name no scope declares
//! follows the code's own strictness: strict code (module code, a `"use strict"` function
//! or script, a class body) throws `ReferenceError`, sloppy code writes the global object
//! (`codegen::Cx::store_unbound`).
//!
//! # Node identity
//!
//! Every node carries the real [`Span`] of its source text. Among function-like nodes
//! ([`FuncDecl`], [`FuncExpr`], [`Expr::Arrow`], methods, constructors, static blocks,
//! the [`Program`]) no two share a `span.start`, and likewise among scope-creating
//! statements, so passes may key side tables by `span.start`; keying by node
//! address is equally valid because the tree is never mutated after parsing.
//!
//! # Strings
//!
//! Names (identifiers, property keys, labels, module specifiers) borrow source or arena storage.
//! String literal *values* are arena-backed [`Literal`]s, converted to the owned compiler value at code generation,
//! because `JavaScript` strings may hold lone surrogates (`"\uD800"`); escaped
//! surrogate pairs are combined into one astral code point by the lexer. A
//! string literal used as a name (`{ "a-b": 1 }`, `import { "x" as y }`, enum member
//! `"k" = 1`, module specifiers) must be valid UTF-8; the parser rejects one holding
//! a lone surrogate.

use compiler::opflags;
pub use crate::token::{Literal, Span, TemplateChunk};

// ═════════════════════════════════════════════════════════════════════════════
// Program & statements
// ═════════════════════════════════════════════════════════════════════════════

/// A whole source file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Program<'a> {
    /// The top-level statements in source order.
    pub body: &'a [Stmt<'a>],
    /// Whether the file is an ES module (`Mode::Module`): `import`/`export` and
    /// top-level `await` are allowed. Scripts reject both at parse time.
    pub is_module: bool,
    /// Whether the outermost statement list had an export, even if it was erased.
    pub has_export: bool,
    /// The first `return` outside any function: valid only in a CommonJS module, whose body
    /// Node runs as a function ([`crate::compile_module`] rejects it in an ES module).
    pub top_level_return: Option<Span>,
    /// Callable source needs JavaScript emission instead of the original TS/JSX text.
    pub lower_callable_source: bool,
}

/// An advisory type taken from a simple `TypeScript` annotation.
///
/// Types are erased for semantics: a value annotated `number` may still be anything at
/// run time (`any` casts, untyped callers, Python interop). Code generation may use a
/// hint only to pick an equally correct but faster encoding, never to skip a check.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TypeHint {
    /// No annotation, or one that is not exactly a keyword type below.
    #[default]
    Unknown,
    /// `: number`
    Number,
    /// `: string`
    String,
    /// `: boolean`
    Boolean,
    /// `: void`
    Void,
}

/// Which keyword declared a variable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VarKind {
    /// `var`: function scoped, hoisted, initialized to `undefined`.
    Var,
    /// `let`: block scoped, temporal dead zone until its declaration runs.
    Let,
    /// `const`: like `let`, and assignment after initialization throws `TypeError`.
    Const,
    /// `using`: a `const` whose non-nullish value is disposed (`[Symbol.dispose]()`) when
    /// the enclosing block, `for` head or `for…of` iteration is left, last declared first.
    /// Each declarator is a plain name with an initializer (except as a `for…of` left).
    Using,
    /// `await using`: like [`VarKind::Using`], with `[Symbol.asyncDispose]()` (falling
    /// back to `[Symbol.dispose]()`) awaited at disposal (async code only).
    AwaitUsing,
}

impl VarKind {
    /// Whether the binding is read-only after its initialization (`const`, `using`).
    pub const fn is_const(self) -> bool {
        matches!(self, Self::Const | Self::Using | Self::AwaitUsing)
    }

    /// Whether the declaration registers its values for disposal.
    pub const fn is_using(self) -> bool {
        matches!(self, Self::Using | Self::AwaitUsing)
    }
}

/// One `pattern = init` in a variable declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VarDeclarator<'a> {
    /// The binding: a name or a destructuring pattern (never [`Pattern::Member`]).
    pub pat: Pattern<'a>,
    /// The initializer. `None` leaves a `var`/`let` binding `undefined`; a `const`
    /// always has one, except as the left side of `for…in`/`for…of`
    /// (see [`ForEachLeft`]).
    pub init: Option<Expr<'a>>,
    /// The binding's simple annotation, when `pat` is a name.
    pub type_hint: TypeHint,
    /// From the start of `pat` to the end of `init`.
    pub span: Span,
}

/// A statement or declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Stmt<'a> {
    /// `{ … }`: a block with its own lexical scope.
    Block(&'a [Stmt<'a>], Span),
    /// `var`/`let`/`const` declarations (at least one declarator).
    VarDecl {
        /// The declaring keyword.
        kind: VarKind,
        /// The declarators, in source order.
        decls: &'a [VarDeclarator<'a>],
        /// The whole declaration including the `;`.
        span: Span,
    },
    /// `function f() {}`, `async function f() {}`, `function* f() {}`.
    ///
    /// Hoisted: the binding is initialized with the function on entry to the
    /// enclosing function body, module, or (strict block-level function) block.
    FuncDecl(FuncDecl<'a>),
    /// `class C {}`: a `let`-like binding initialized when the statement runs.
    ClassDecl(ClassDecl<'a>),
    /// `enum E { A, B = 5, C = "c" }` and `const enum E { … }`.
    ///
    /// A regular enum binds `E` (like `var`, merging with an earlier enum or namespace
    /// of the same name) to an object mapping member names to values; numeric members
    /// also map their value back to their name (`E[E.A] == "A"`). A member without
    /// initializer takes the previous member's numeric value plus one (`0` for the
    /// first); initializers may name earlier members unqualified (`B = A * 2`).
    /// A `const enum`'s member references `E.A` are inlined as constants; the code
    /// generator decides whether to also emit the object.
    EnumDecl {
        /// The enum's name.
        name: &'a str,
        /// Whether it was declared `const enum`.
        is_const: bool,
        /// The members in source order.
        members: &'a [EnumMember<'a>],
        /// The whole declaration.
        span: Span,
    },
    /// `namespace N { … }` (also the legacy `module N { … }`).
    ///
    /// Binds `N` like `var` (merging with an earlier namespace, enum, class or function
    /// of the same name) to an object; the body runs once in its own function scope,
    /// and each `Stmt::Export` with a declaration inside `body` becomes a property of
    /// that object. A dotted `namespace A.B { … }` parses as `A` whose body is a single
    /// `export namespace B { … }`. Namespaces never contain imports, re-exports or
    /// default exports; only [`ExportDecl::Named`] with `decl: Some(_)`.
    NamespaceDecl {
        /// The (single, undotted) name.
        name: &'a str,
        /// The body, types erased; never empty (non-instantiated namespaces are
        /// dropped by the parser).
        body: &'a [Stmt<'a>],
        /// The whole declaration.
        span: Span,
    },
    /// `import …;` (modules only).
    Import(ImportDecl<'a>),
    /// `export …;` (modules only, plus member exports inside a namespace body).
    Export(ExportDecl<'a>, Span),
    /// An expression statement. The span includes the `;` when present.
    Expr(Expr<'a>, Span),
    /// `;` on its own.
    Empty(Span),
    /// `return;` / `return expr;` (function bodies only).
    Return(Option<Expr<'a>>, Span),
    /// `throw expr;`
    Throw(Expr<'a>, Span),
    /// `break;` / `break label;`
    Break(Option<&'a str>, Span),
    /// `continue;` / `continue label;` (the label always names a loop).
    Continue(Option<&'a str>, Span),
    /// `label: body`. `break label` leaves `body`; when `body` is a loop (possibly
    /// through further labels), `continue label` continues it.
    Labeled {
        /// The label name.
        label: &'a str,
        /// The labelled statement.
        body: &'a Stmt<'a>,
        /// From the label to the end of `body`.
        span: Span,
    },
    /// `if (test) consequent else alternate`.
    If {
        /// The condition.
        test: Expr<'a>,
        /// Runs when `test` is truthy.
        consequent: &'a Stmt<'a>,
        /// Runs otherwise, if present.
        alternate: Option<&'a Stmt<'a>>,
        /// The whole statement.
        span: Span,
    },
    /// `while (test) body`.
    While {
        /// The loop condition, checked before each iteration.
        test: Expr<'a>,
        /// The loop body.
        body: &'a Stmt<'a>,
        /// The whole statement.
        span: Span,
    },
    /// `do body while (test);`
    DoWhile {
        /// The loop body.
        body: &'a Stmt<'a>,
        /// The loop condition, checked after each iteration.
        test: Expr<'a>,
        /// The whole statement.
        span: Span,
    },
    /// `for (init; test; update) body`.
    ///
    /// A `let`/`const` init gets a fresh copy of its bindings per iteration (only
    /// observable when a closure captures them).
    For {
        /// The initializer clause.
        init: Option<ForInit<'a>>,
        /// The condition; `None` loops forever.
        test: Option<&'a Expr<'a>>,
        /// The update expression, run after each iteration and `continue`.
        update: Option<&'a Expr<'a>>,
        /// The loop body.
        body: &'a Stmt<'a>,
        /// The whole statement.
        span: Span,
    },
    /// `for (left in right) body`: iterates the enumerable string keys of `right`
    /// (own and inherited), skipping the loop when `right` is `null`/`undefined`.
    ForIn {
        /// The binding or target receiving each key.
        left: ForEachLeft<'a>,
        /// The object whose keys are enumerated.
        right: &'a Expr<'a>,
        /// The loop body.
        body: &'a Stmt<'a>,
        /// The whole statement.
        span: Span,
    },
    /// `for (left of right) body` / `for await (left of right) body`.
    ForOf {
        /// Whether this is `for await` (async functions and module top level only).
        is_await: bool,
        /// The binding or target receiving each value.
        left: ForEachLeft<'a>,
        /// The iterable.
        right: &'a Expr<'a>,
        /// The loop body.
        body: &'a Stmt<'a>,
        /// The whole statement.
        span: Span,
    },
    /// `switch (discriminant) { case …: … default: … }`; cases compare with `===`, and
    /// the whole case block is one lexical scope.
    Switch {
        /// The value compared against each case.
        discriminant: Expr<'a>,
        /// The cases in source order (at most one `default`, anywhere).
        cases: &'a [SwitchCase<'a>],
        /// The whole statement.
        span: Span,
    },
    /// `try { block } catch (param) { … } finally { … }`; at least one of `handler`
    /// and `finalizer` is present.
    Try {
        /// The protected block.
        block: &'a [Stmt<'a>],
        /// The `catch` clause.
        handler: Option<CatchClause<'a>>,
        /// The `finally` block.
        finalizer: Option<&'a [Stmt<'a>]>,
        /// The whole statement.
        span: Span,
    },
    /// `debugger;` (a no-op).
    Debugger(Span),
}

/// The first clause of a `for (;;)` loop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ForInit<'a> {
    /// `for (let i = 0, j = 1; …)`.
    VarDecl {
        /// The declaring keyword.
        kind: VarKind,
        /// The declarators (at least one).
        decls: &'a [VarDeclarator<'a>],
        /// From the keyword to the last declarator.
        span: Span,
    },
    /// `for (i = 0; …)`: an expression evaluated once.
    Expr(&'a Expr<'a>),
}

/// What receives each key or value in `for…in` / `for…of`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ForEachLeft<'a> {
    /// `for (const [k, v] of …)`: a fresh binding per iteration (no initializer).
    VarDecl {
        /// The declaring keyword.
        kind: VarKind,
        /// The binding (never [`Pattern::Member`]).
        pat: Pattern<'a>,
        /// From the keyword to the end of `pat`.
        span: Span,
    },
    /// `for (x of …)`, `for (obj.prop in …)`, `for ([a, b] of …)`: an existing
    /// target assigned each iteration.
    Pattern(Pattern<'a>),
}

/// One `case test:` or `default:` clause.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwitchCase<'a> {
    /// The case value; `None` for `default`.
    pub test: Option<Expr<'a>>,
    /// The statements up to the next clause (falling through when it lacks `break`).
    pub body: &'a [Stmt<'a>],
    /// From `case`/`default` to the end of the last statement.
    pub span: Span,
}

/// The `catch (param) { body }` clause of a `try`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CatchClause<'a> {
    /// The binding of the thrown value; `None` for `catch { … }`. Bound like `let` in
    /// a scope enclosing `body`.
    pub param: Option<Pattern<'a>>,
    /// The handler body.
    pub body: &'a [Stmt<'a>],
    /// From `catch` to the closing brace.
    pub span: Span,
}

// ═════════════════════════════════════════════════════════════════════════════
// Functions & classes
// ═════════════════════════════════════════════════════════════════════════════

/// A function declaration statement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FuncDecl<'a> {
    /// The function's name (bound in the enclosing scope; also its `.name`).
    pub name: &'a str,
    /// The formal parameters.
    pub params: &'a [Param<'a>],
    /// The body statements.
    pub body: &'a [Stmt<'a>],
    /// `async function`.
    pub is_async: bool,
    /// `function*`.
    pub is_generator: bool,
    /// From `async`/`function` to the closing brace.
    pub span: Span,
}

/// A function expression, or an `export default function` declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FuncExpr<'a> {
    /// The optional name. In a function expression it is bound only inside the
    /// function itself (read-only, for recursion). In
    /// [`ExportDecl::DefaultFunc`] it is a hoisted module-scope binding.
    pub name: Option<&'a str>,
    /// The formal parameters.
    pub params: &'a [Param<'a>],
    /// The body statements.
    pub body: &'a [Stmt<'a>],
    /// `async function`.
    pub is_async: bool,
    /// `function*`.
    pub is_generator: bool,
    /// From `async`/`function` to the closing brace.
    pub span: Span,
}

/// One formal parameter of a function, method, constructor or arrow.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Param<'a> {
    /// The binding: a name or destructuring pattern (never [`Pattern::Member`]).
    pub pat: Pattern<'a>,
    /// The default value, evaluated when the argument is missing or `undefined`; it
    /// sees earlier parameters. Always `None` when `is_rest`.
    pub default: Option<Expr<'a>>,
    /// `...rest`: collects the remaining arguments into an array (last parameter only).
    pub is_rest: bool,
    /// The property a `TypeScript` parameter property assigns:
    /// `constructor(public x: number)` gives `Some("x")` (with `pat` the name `x`), and
    /// the constructor stores `this.x = x` after field initializers have run and before
    /// its body (see [`ClassMember::Constructor`]). Only ever `Some` on constructor
    /// parameters that are plain names.
    pub prop_assign: Option<&'a str>,
    /// The parameter's simple annotation, when `pat` is a name.
    pub type_hint: TypeHint,
    /// The whole parameter including modifiers and default.
    pub span: Span,
}

/// A class declaration statement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClassDecl<'a> {
    /// The class name (bound like `let` in the enclosing scope, and read-only
    /// inside the class body).
    pub name: &'a str,
    /// The `extends` expression, evaluated once before the class is created.
    pub super_class: Option<&'a Expr<'a>>,
    /// The members in source order.
    pub members: &'a [ClassMember<'a>],
    /// From `class` (or `abstract`) to the closing brace.
    pub span: Span,
}

/// A class expression, or an `export default class` declaration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClassExpr<'a> {
    /// The optional name. In a class expression it is bound only inside the class
    /// body. In [`ExportDecl::DefaultClass`] it is a module-scope binding.
    pub name: Option<&'a str>,
    /// The `extends` expression, evaluated once before the class is created.
    pub super_class: Option<&'a Expr<'a>>,
    /// The members in source order.
    pub members: &'a [ClassMember<'a>],
    /// From `class` to the closing brace.
    pub span: Span,
}

/// One member of a class body.
///
/// Instance fields are defined (not assigned) on the new object, in source order, at
/// constructor entry for a base class and right after `super(…)` returns for a
/// derived class; static fields and static blocks run in source order once the class
/// object exists, with `this` bound to the class.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClassMember<'a> {
    /// `constructor(params) { body }` (at most one per class; parsed from a
    /// non-static method whose key is the name or string `constructor`). A derived
    /// class without one behaves as `constructor(...args) { super(...args); }`.
    ///
    /// Initialization order: fields, then parameter properties
    /// ([`Param::prop_assign`]) in parameter order, then `body`.
    Constructor {
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The body statements.
        body: &'a [Stmt<'a>],
        /// From `constructor` to the closing brace.
        span: Span,
    },
    /// A method, getter or setter.
    Method {
        /// The member name (may be [`PropKey::Private`] or computed).
        key: PropKey<'a>,
        /// Plain method, `get` or `set`.
        kind: MethodKind,
        /// `static`: defined on the class rather than the prototype.
        is_static: bool,
        /// `async`.
        is_async: bool,
        /// `*`.
        is_generator: bool,
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The body statements.
        body: &'a [Stmt<'a>],
        /// From the first modifier to the closing brace.
        span: Span,
    },
    /// A field `key = value;` / `key;` (initialized to `undefined`).
    Field {
        /// The field name (may be [`PropKey::Private`] or computed; a computed key is
        /// evaluated once, when the class is created).
        key: PropKey<'a>,
        /// `static`: a property of the class itself.
        is_static: bool,
        /// The initializer, evaluated per instance (or once for static) with `this`
        /// bound to the instance (or class).
        value: Option<Expr<'a>>,
        /// From the first modifier to the `;`.
        span: Span,
    },
    /// `static { … }`: runs once when the class is created, `this` bound to the class.
    StaticBlock(&'a [Stmt<'a>], Span),
}

/// Whether an accessor-capable member is a plain method, a getter or a setter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MethodKind {
    /// An ordinary method.
    Method,
    /// `get key() {}` (no parameters).
    Get,
    /// `set key(v) {}` (exactly one parameter).
    Set,
}

/// The name of a property, class member, or destructured property.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PropKey<'a> {
    /// An `IdentifierName` (reserved words included): `{ class: 1 }`, `x() {}`.
    Ident(&'a str),
    /// A string literal key: `{ "a-b": 1 }`.
    Str(&'a str),
    /// A numeric literal key: `{ 1: a, 1.5: b }`. The property name is the number's
    /// canonical `ToString` (`1` → `"1"`, `1.5` → `"1.5"`, `1e21` → `"1e+21"`). A
    /// decimal `BigInt` key is turned into [`PropKey::Str`] by the parser.
    Num(f64),
    /// `[expr]`: evaluated, then converted with `ToPropertyKey`.
    Computed(&'a Expr<'a>),
    /// A private name `#x` (class members only); the payload omits the `#`.
    Private(&'a str),
}

/// One member of an `enum`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnumMember<'a> {
    /// The member name (an identifier or a string literal's value).
    pub name: &'a str,
    /// The initializer; `None` auto-increments (see [`Stmt::EnumDecl`]).
    pub init: Option<Expr<'a>>,
    /// The whole member.
    pub span: Span,
}

// ═════════════════════════════════════════════════════════════════════════════
// Modules
// ═════════════════════════════════════════════════════════════════════════════

/// An `import` declaration.
///
/// Like `tsc`, code generation elides a specifier whose local binding is never
/// referenced outside erased type positions (the scope analyzer sees no runtime use
/// of it), and drops the whole import when it had specifiers and all were elided.
/// `import "mod";` (no specifiers) always runs for its side effects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImportDecl<'a> {
    /// What the import binds (empty for `import "mod";`). Each local name is bound
    /// read-only in module scope, hoisted.
    pub specifiers: &'a [ImportSpecifier<'a>],
    /// The module specifier string (`"./util"`, `"math"`).
    pub source: &'a str,
    /// The `type` import attribute (`with { type: "json" }`): the loader Bun uses for the
    /// module, overriding its file extension.
    pub with_type: Option<&'a str>,
    /// The whole declaration.
    pub span: Span,
}

/// One binding created by an `import`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportSpecifier<'a> {
    /// `import local from "m"`: the module's `default` export.
    Default(&'a str),
    /// `import * as local from "m"`, and `TypeScript`'s
    /// `import local = require("m")`: the module object itself.
    Namespace(&'a str),
    /// `import { imported as local } from "m"` (`local == imported` without `as`).
    Named {
        /// The export name in the source module (may come from a string literal).
        imported: &'a str,
        /// The local binding.
        local: &'a str,
    },
}

/// An `export` declaration (the statement span is on [`Stmt::Export`]).
///
/// Exports are live: an exported name always reads the current value of its local
/// binding. Like `tsc`, code generation skips an [`ExportSpecifier`] (without
/// `source`) whose local name has no runtime binding in module scope, i.e. one that
/// named an erased type.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExportDecl<'a> {
    /// Either `export <declaration>` or `export { a, b as c } [from "m"]`.
    ///
    /// - `export const x = 1;`, `export function f() {}`, `export class C {}`,
    ///   `export enum E {}`, `export namespace N {}`: `decl` is the declaration
    ///   ([`Stmt::VarDecl`], [`Stmt::FuncDecl`], [`Stmt::ClassDecl`],
    ///   [`Stmt::EnumDecl`] or [`Stmt::NamespaceDecl`]) and every name it binds is
    ///   exported under its own name; `specifiers` is empty and `source` is `None`.
    ///   `TypeScript`'s `export import A = B.C;` arrives as `export const A = B.C;`.
    /// - `export { a, b as c };`: `decl` is `None`; each specifier exports a local
    ///   binding.
    /// - `export { a, b as c } from "m";`: re-exports names of module `m` without
    ///   binding them locally; `source` is `Some`.
    Named {
        /// The exported declaration.
        decl: Option<&'a Stmt<'a>>,
        /// The `{ … }` list.
        specifiers: &'a [ExportSpecifier<'a>],
        /// The `from "m"` module specifier.
        source: Option<&'a str>,
        /// The `type` import attribute of `from "m"`.
        with_type: Option<&'a str>,
    },
    /// `export default expr;` (also `TypeScript`'s `export = expr;`): evaluates `expr`
    /// once, in source order, and exports it as `default`.
    DefaultExpr(&'a Expr<'a>),
    /// `export default function [name]() {}`: a hoisted declaration exported as
    /// `default`, also bound locally as `name` when named. Its `.name` is `name`, or
    /// `"default"` when anonymous.
    DefaultFunc(FuncExpr<'a>),
    /// `export default class [Name] {}`: a declaration exported as `default`, also
    /// bound locally as `Name` when named. Its `.name` is `Name`, or `"default"` when
    /// anonymous.
    DefaultClass(ClassExpr<'a>),
    /// `export declare var|let|const|function|class|enum|namespace …` inside a namespace
    /// body: each name, with its identifier span, is an exported member with no runtime
    /// initialization; unqualified references read and write the namespace object's
    /// property. At module top level, and for type-only declarations, `export declare`
    /// is erased instead.
    Declare(&'a [(&'a str, Span)]),
    /// `export * from "m";` (re-exports every export of `m` except `default`) or
    /// `export * as ns from "m";` (exports `m`'s module object as `ns`).
    All {
        /// The `as ns` name.
        alias: Option<&'a str>,
        /// The module specifier.
        source: &'a str,
        /// The `type` import attribute.
        with_type: Option<&'a str>,
    },
}

/// One `local as exported` entry of an `export { … }` list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExportSpecifier<'a> {
    /// The local binding, or with a `source`, the name exported by that module.
    pub local: &'a str,
    /// The name this module exports it as (`local` without `as`; may be `default`).
    pub exported: &'a str,
    /// The specifier's source text.
    pub span: Span,
}

// ═════════════════════════════════════════════════════════════════════════════
// Patterns
// ═════════════════════════════════════════════════════════════════════════════

/// A binding or assignment target: a name, destructuring, or (assignment only) a
/// member expression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pattern<'a> {
    /// A plain name.
    Ident(&'a str, Span),
    /// `[a, , b = 1, ...rest]`: reads its source through the iterator protocol.
    Array {
        /// The elements; `None` is a hole that skips one value. A
        /// [`ArrayPatElem::Rest`] can only be last.
        elems: &'a [Option<ArrayPatElem<'a>>],
        /// From `[` to `]`.
        span: Span,
    },
    /// `{ a, b: c, [k]: d = 1, ...rest }`: throws `TypeError` on `null`/`undefined`.
    Object {
        /// The properties in source order.
        props: &'a [ObjectPatProp<'a>],
        /// `...rest`: a new object with the remaining own enumerable properties
        /// (always a name in declarations; any target in assignments).
        rest: Option<&'a Pattern<'a>>,
        /// From `{` to `}`.
        span: Span,
    },
    /// A member-expression target, only in assignment destructuring and the
    /// [`ForEachLeft::Pattern`] of a `for…in`/`for…of`: `[a.x, b[0]] = …`. The
    /// expression is always an (unoptional) [`Expr::Member`].
    Member(&'a Expr<'a>, Span),
}

/// A non-hole element of an array pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArrayPatElem<'a> {
    /// `pat` or `pat = default` (`default` applies when the value is `undefined`).
    Elem {
        /// The target.
        pat: Pattern<'a>,
        /// The default value.
        default: Option<Expr<'a>>,
    },
    /// `...pat`: an array of the remaining values.
    Rest(&'a Pattern<'a>),
}

/// One `key: value = default` entry of an object pattern.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ObjectPatProp<'a> {
    /// The property read from the source (never [`PropKey::Private`]).
    pub key: PropKey<'a>,
    /// The target. Shorthand `{ a }` / `{ a = 1 }` has `key` [`PropKey::Ident`]`("a")`
    /// and `value` [`Pattern::Ident`]`("a")`.
    pub value: Pattern<'a>,
    /// The default value, used when the property is `undefined`.
    pub default: Option<Expr<'a>>,
    /// The whole entry.
    pub span: Span,
}

// ═════════════════════════════════════════════════════════════════════════════
// Expressions
// ═════════════════════════════════════════════════════════════════════════════

/// An expression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Expr<'a> {
    /// `null`.
    Null(Span),
    /// A read of the global `undefined`. The parser lowers every identifier
    /// reference named `undefined` to this variant (shadowing `undefined` with a
    /// local binding is not honored); `void expr` stays [`UnaryOp::Void`].
    Undefined(Span),
    /// `true` / `false`.
    Bool(bool, Span),
    /// A numeric literal whose value is an integer in `0..=2^53 - 1`, however it was
    /// spelled (`7`, `0x7`, `7.0`, `7e0`). The parser never folds signs: `-1` is
    /// [`UnaryOp::Minus`] applied to `Int(1)` (so `-0` keeps its sign).
    Int(i64, Span),
    /// Any other numeric literal: fractional, `>= 2^53`, or `Infinity`-overflowing
    /// (`1e400`). Never negative and never `NaN`.
    Float(f64, Span),
    /// A `BigInt` literal, spelled as [`crate::token::TokenKind::BigInt`] keeps it
    /// (digits without separators or `n`, radix prefix kept).
    BigInt(&'a str, Span),
    /// A string literal's value.
    Str(Literal<'a>, Span),
    /// A regular expression literal: a new `RegExp` object per evaluation.
    Regex {
        /// The pattern source between the slashes.
        pattern: &'a str,
        /// The flags after the closing slash.
        flags: &'a str,
        /// The literal.
        span: Span,
    },
    /// A reference to a binding.
    Ident(&'a str, Span),
    /// `this`. Inside an arrow function it is the enclosing function's (or class
    /// field initializer's / module's) `this`.
    This(Span),
    /// `super`: only ever the `object` of an [`Expr::Member`] (`super.m`, `super[k]`)
    /// or the `callee` of an [`Expr::Call`] (`super(…)` in a derived constructor).
    Super(Span),
    /// `[a, , ...b]`.
    Array(&'a [ArrayElem<'a>], Span),
    /// `{ a: 1, b, m() {}, get g() {}, ...o }`.
    Object(&'a [ObjectProp<'a>], Span),
    /// A template literal `` `a${x}b` ``, optionally tagged (`` tag`a${x}b` ``).
    ///
    /// Untagged, it concatenates `quasis[0]`, `ToString(exprs[0])`, `quasis[1]`, ….
    /// Tagged, it calls `tag(strings, ...exprs)` where `strings` holds the cooked
    /// values (`undefined` for a `None` cooked value) and `strings.raw` the raw ones;
    /// a member `tag` (`` a.b`…` ``) is called with `this` bound to its object.
    Template {
        /// The literal pieces; always `exprs.len() + 1` of them. Untagged templates
        /// always have `cooked: Some(_)`.
        quasis: &'a [TemplateChunk<'a>],
        /// The substitutions.
        exprs: &'a [Expr<'a>],
        /// The tag function.
        tag: Option<&'a Expr<'a>>,
        /// From the tag (or the opening backtick) to the closing backtick.
        span: Span,
    },
    /// A prefix operator other than `++`/`--`.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        arg: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// `++x`, `x--`, … The operand is always an [`Expr::Ident`] or [`Expr::Member`].
    Update {
        /// Increment or decrement.
        op: UpdateOp,
        /// Prefix (`++x`, value after the update) or postfix (`x++`, the old value
        /// converted with `ToNumeric`).
        prefix: bool,
        /// The target.
        arg: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// A binary operator that always evaluates both operands.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// The left operand, evaluated first.
        left: &'a Expr<'a>,
        /// The right operand.
        right: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// `&&`, `||`, `??`: evaluates `right` only when needed and yields an operand's
    /// value (not a boolean).
    Logical {
        /// The operator.
        op: LogicalOp,
        /// The left operand.
        left: &'a Expr<'a>,
        /// The right operand.
        right: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// `test ? consequent : alternate`.
    Conditional {
        /// The condition.
        test: &'a Expr<'a>,
        /// The value when `test` is truthy.
        consequent: &'a Expr<'a>,
        /// The value otherwise.
        alternate: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// `left op right`; the expression's value is the value assigned (for logical
    /// assignment that skipped the store, the current value of `left`).
    Assign {
        /// `=`, a compound operator, or a logical assignment (which only evaluates
        /// `right` and stores when `left`'s current value calls for it).
        op: AssignOp,
        /// The target. Only [`AssignOp::Assign`] allows [`AssignTarget::Pattern`].
        left: &'a AssignTarget<'a>,
        /// The value.
        right: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
    /// `object.prop`, `object[expr]`, `object.#priv`, and their `?.` forms.
    Member {
        /// The object (may be [`Expr::Super`]).
        object: &'a Expr<'a>,
        /// The property.
        prop: MemberProp<'a>,
        /// Whether `?.` precedes this access (`a?.b`, `a?.[k]`); such a node always
        /// lies on the spine of an enclosing [`Expr::OptionalChain`].
        optional: bool,
        /// The whole expression.
        span: Span,
    },
    /// `callee(args)` / `callee?.(args)`.
    ///
    /// When `callee` is an [`Expr::Member`] (also through an inner
    /// [`Expr::OptionalChain`] spine, as in `a?.b()`), the call is a method call with
    /// `this` bound to the member's object; otherwise `this` is `undefined`. `(0, a.b)()`
    /// is a [`Expr::Sequence`] callee, hence a plain call.
    Call {
        /// The function.
        callee: &'a Expr<'a>,
        /// The arguments.
        args: &'a [CallArg<'a>],
        /// Whether this is `callee?.(args)`; such a node always lies on the spine of
        /// an enclosing [`Expr::OptionalChain`].
        optional: bool,
        /// The whole expression.
        span: Span,
    },
    /// `new callee(args)` (`new C` without parentheses has no arguments).
    New {
        /// The constructor.
        callee: &'a Expr<'a>,
        /// The arguments.
        args: &'a [CallArg<'a>],
        /// The whole expression.
        span: Span,
    },
    /// A function expression.
    FuncExpr(&'a FuncExpr<'a>),
    /// `(params) => body` / `async (params) => body`.
    ///
    /// Arrows have no own `this`, `arguments`, `super` or `new.target`: they resolve
    /// those lexically, like any captured variable.
    Arrow {
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The body.
        body: ArrowBody<'a>,
        /// `async`.
        is_async: bool,
        /// From the parameters (or `async`) to the end of the body.
        span: Span,
    },
    /// A class expression.
    ClassExpr(ClassExpr<'a>),
    /// `a, b, c` (at least two expressions): evaluates all, yields the last.
    Sequence(&'a [Expr<'a>], Span),
    /// `await expr` (async functions and module top level).
    Await(&'a Expr<'a>, Span),
    /// `yield`, `yield expr`, `yield* expr` (generators).
    Yield {
        /// The yielded value; `None` yields `undefined`.
        arg: Option<&'a Expr<'a>>,
        /// `yield*`: delegates to the iterable `arg` (always `Some`).
        delegate: bool,
        /// The whole expression.
        span: Span,
    },
    /// An optional chain: the outermost node of a member/call chain containing `?.`.
    ///
    /// The chain is the spine reached from the wrapped expression by repeatedly
    /// following [`Expr::Member::object`](Expr::Member) and
    /// [`Expr::Call::callee`](Expr::Call). Evaluating it walks the spine bottom-up; at
    /// a node with `optional: true` whose object/callee value is `null` or
    /// `undefined`, the whole `OptionalChain` evaluates to `undefined` right away,
    /// skipping the rest of the spine (including arguments and computed keys).
    /// `a?.b.c(d)` is one chain; `(a?.b).c` is a [`Expr::Member`] whose object is an
    /// `OptionalChain`. Only `delete`, a call, or a member access may take an
    /// `OptionalChain` as operand; it is never an assignment target.
    OptionalChain(&'a Expr<'a>, Span),
    /// `new.target` (non-arrow functions; arrows resolve it lexically).
    NewTarget(Span),
    /// `import.meta` (modules).
    ImportMeta(Span),
    /// `import(specifier)`: a promise of the module object.
    ImportCall(&'a Expr<'a>, Option<&'a Expr<'a>>, Span),
    /// `#name in obj`: whether `obj` has the private member `#name` of the enclosing
    /// class (a `TypeError` when `obj` is not an object).
    PrivateIn {
        /// The private name without `#`.
        name: &'a str,
        /// The object tested.
        right: &'a Expr<'a>,
        /// The whole expression.
        span: Span,
    },
}

/// One element of an array literal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArrayElem<'a> {
    /// An ordinary element.
    Expr(Expr<'a>),
    /// `...iterable`: every value the iterable produces.
    Spread(Expr<'a>),
    /// An elision `[a, , b]` (a missing index, not an `undefined` element).
    Hole,
}

/// One entry of an object literal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ObjectProp<'a> {
    /// `key: value`, and shorthand `a` (key [`PropKey::Ident`]`("a")`, value
    /// [`Expr::Ident`]`("a")`). A non-computed `__proto__: value` (not shorthand)
    /// sets the new object's prototype instead of defining a property.
    KeyValue {
        /// The property name (never [`PropKey::Private`]).
        key: PropKey<'a>,
        /// The property value.
        value: Expr<'a>,
        /// The whole entry.
        span: Span,
    },
    /// `m() {}`, `async *m() {}`, `get g() {}`, `set s(v) {}`; `super` inside refers
    /// to the object's prototype.
    Method {
        /// The property name (never [`PropKey::Private`]).
        key: PropKey<'a>,
        /// Plain method, getter or setter.
        kind: MethodKind,
        /// `async`.
        is_async: bool,
        /// `*`.
        is_generator: bool,
        /// The formal parameters.
        params: &'a [Param<'a>],
        /// The body statements.
        body: &'a [Stmt<'a>],
        /// The whole entry.
        span: Span,
    },
    /// `...obj`: copies `obj`'s own enumerable properties (nothing for
    /// `null`/`undefined`).
    Spread(Expr<'a>, Span),
}

impl ObjectProp<'_> {
    /// The colon form of the literal prototype setter, never a shorthand or method.
    pub(crate) fn proto_setter_span(&self) -> Option<Span> {
        match self {
            Self::KeyValue {
                key: PropKey::Ident(name) | PropKey::Str(name), value, span,
            } if *name == "__proto__" && value.span().start != span.start => Some(*span),
            _ => None,
        }
    }
}

/// The property of an [`Expr::Member`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MemberProp<'a> {
    /// `.name` (any `IdentifierName`, reserved words included).
    Ident(&'a str),
    /// `.#name`; the payload omits the `#`.
    Private(&'a str),
    /// `[expr]`, converted with `ToPropertyKey`.
    Computed(&'a Expr<'a>),
}

/// One argument of a call or `new`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CallArg<'a> {
    /// An ordinary argument.
    Expr(Expr<'a>),
    /// `...iterable`: every value the iterable produces.
    Spread(Expr<'a>),
}

/// The body of an arrow function.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ArrowBody<'a> {
    /// `=> expr`: returns the expression's value.
    Expr(&'a Expr<'a>),
    /// `=> { … }`.
    Block(&'a [Stmt<'a>]),
}

/// The left side of an [`Expr::Assign`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AssignTarget<'a> {
    /// `x = …` (also every compound and logical assignment to a name).
    Ident(&'a str, Span),
    /// `a.b = …`, `a[k] += …`, `this.#x ??= …`; always an (unoptional)
    /// [`Expr::Member`], possibly with a [`Expr::Super`] object.
    Member(&'a Expr<'a>),
    /// Destructuring assignment `[a, b] = …` / `({ a, b } = …)`; always a
    /// [`Pattern::Array`] or [`Pattern::Object`] at the top. Only with
    /// [`AssignOp::Assign`]. The expression's value is the right-hand side.
    Pattern(Pattern<'a>),
}

// ═════════════════════════════════════════════════════════════════════════════
// Operators
// ═════════════════════════════════════════════════════════════════════════════

/// A prefix unary operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnaryOp {
    /// `+x` (`ToNumber`).
    Plus,
    /// `-x`.
    Minus,
    /// `~x`.
    BitNot,
    /// `!x`.
    Not,
    /// `typeof x`; on an unresolvable name it yields `"undefined"` instead of throwing.
    Typeof,
    /// `void x`: evaluates `x`, yields `undefined`.
    Void,
    /// `delete x`: removes a property (on a member operand); `true` for any other
    /// operand.
    Delete,
}

/// `++` or `--`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UpdateOp {
    /// `++`.
    Inc,
    /// `--`.
    Dec,
}

/// A binary operator that evaluates both operands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BinaryOp {
    /// `+`.
    Add,
    /// `-`.
    Sub,
    /// `*`.
    Mul,
    /// `/`.
    Div,
    /// `%`.
    Mod,
    /// `**`.
    Pow,
    /// `&`.
    BitAnd,
    /// `|`.
    BitOr,
    /// `^`.
    BitXor,
    /// `<<`.
    Shl,
    /// `>>`.
    Shr,
    /// `>>>`.
    UShr,
    /// `===`.
    Seq,
    /// `!==`.
    Sne,
    /// `==`.
    Aeq,
    /// `!=`.
    Ane,
    /// `<`.
    Lt,
    /// `<=`.
    Le,
    /// `>`.
    Gt,
    /// `>=`.
    Ge,
    /// `in`.
    In,
    /// `instanceof`.
    Instanceof,
}

/// A short-circuiting operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogicalOp {
    /// `&&`: `right` only when `left` is truthy.
    And,
    /// `||`: `right` only when `left` is falsy.
    Or,
    /// `??`: `right` only when `left` is `null` or `undefined`.
    Nullish,
}

/// An assignment operator.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AssignOp {
    /// `=`.
    Assign,
    /// `+=`.
    Add,
    /// `-=`.
    Sub,
    /// `*=`.
    Mul,
    /// `/=`.
    Div,
    /// `%=`.
    Mod,
    /// `**=`.
    Pow,
    /// `<<=`.
    Shl,
    /// `>>=`.
    Shr,
    /// `>>>=`.
    UShr,
    /// `&=`.
    BitAnd,
    /// `|=`.
    BitOr,
    /// `^=`.
    BitXor,
    /// `&&=`.
    And,
    /// `||=`.
    Or,
    /// `??=`.
    Nullish,
}

impl UnaryOp {
    /// The `JS_UNARY` sub-op (`compiler::opflags::JS_UNARY_*`) computing this
    /// operator, or `None` for `void` and `delete`, which need no conversion op.
    pub const fn js_unary(self) -> Option<u32> {
        Some(match self {
            Self::Plus => opflags::JS_UNARY_POS,
            Self::Minus => opflags::JS_UNARY_NEG,
            Self::BitNot => opflags::JS_UNARY_BITNOT,
            Self::Not => opflags::JS_UNARY_NOT,
            Self::Typeof => opflags::JS_UNARY_TYPEOF,
            Self::Void | Self::Delete => return None,
        })
    }
}

impl BinaryOp {
    /// The `JS_BINOP`/`JS_BINOP_K` sub-op (`compiler::opflags::JS_OP_*`).
    pub const fn js_op(self) -> u32 {
        match self {
            Self::Add => opflags::JS_OP_ADD,
            Self::Sub => opflags::JS_OP_SUB,
            Self::Mul => opflags::JS_OP_MUL,
            Self::Div => opflags::JS_OP_DIV,
            Self::Mod => opflags::JS_OP_MOD,
            Self::Pow => opflags::JS_OP_POW,
            Self::BitAnd => opflags::JS_OP_BITAND,
            Self::BitOr => opflags::JS_OP_BITOR,
            Self::BitXor => opflags::JS_OP_BITXOR,
            Self::Shl => opflags::JS_OP_SHL,
            Self::Shr => opflags::JS_OP_SHR,
            Self::UShr => opflags::JS_OP_USHR,
            Self::Seq => opflags::JS_OP_SEQ,
            Self::Sne => opflags::JS_OP_SNE,
            Self::Aeq => opflags::JS_OP_AEQ,
            Self::Ane => opflags::JS_OP_ANE,
            Self::Lt => opflags::JS_OP_LT,
            Self::Le => opflags::JS_OP_LE,
            Self::Gt => opflags::JS_OP_GT,
            Self::Ge => opflags::JS_OP_GE,
            Self::In => opflags::JS_OP_IN,
            Self::Instanceof => opflags::JS_OP_INSTANCEOF,
        }
    }

    /// The `JS_BR_CMP` comparison id (`compiler::opflags::JS_BR_CMP_*`, before the
    /// `id << 1 | sense` encoding) for an equality or relational operator, or `None`
    /// for the others.
    pub const fn br_cmp(self) -> Option<u32> {
        Some(match self {
            Self::Seq => opflags::JS_BR_CMP_SEQ,
            Self::Sne => opflags::JS_BR_CMP_SNE,
            Self::Aeq => opflags::JS_BR_CMP_AEQ,
            Self::Ane => opflags::JS_BR_CMP_ANE,
            Self::Lt => opflags::JS_BR_CMP_LT,
            Self::Le => opflags::JS_BR_CMP_LE,
            Self::Gt => opflags::JS_BR_CMP_GT,
            Self::Ge => opflags::JS_BR_CMP_GE,
            _ => return None,
        })
    }
}

impl AssignOp {
    /// The arithmetic or bitwise operator of a compound assignment (`+=` → `+`), or
    /// `None` for `=` and the logical assignments.
    pub const fn binary(self) -> Option<BinaryOp> {
        Some(match self {
            Self::Add => BinaryOp::Add,
            Self::Sub => BinaryOp::Sub,
            Self::Mul => BinaryOp::Mul,
            Self::Div => BinaryOp::Div,
            Self::Mod => BinaryOp::Mod,
            Self::Pow => BinaryOp::Pow,
            Self::Shl => BinaryOp::Shl,
            Self::Shr => BinaryOp::Shr,
            Self::UShr => BinaryOp::UShr,
            Self::BitAnd => BinaryOp::BitAnd,
            Self::BitOr => BinaryOp::BitOr,
            Self::BitXor => BinaryOp::BitXor,
            Self::Assign | Self::And | Self::Or | Self::Nullish => return None,
        })
    }

    /// The short-circuit operator of a logical assignment (`??=` → `??`), or `None`
    /// for the others.
    pub const fn logical(self) -> Option<LogicalOp> {
        match self {
            Self::And => Some(LogicalOp::And),
            Self::Or => Some(LogicalOp::Or),
            Self::Nullish => Some(LogicalOp::Nullish),
            _ => None,
        }
    }
}

// ═════════════════════════════════════════════════════════════════════════════
// Span accessors
// ═════════════════════════════════════════════════════════════════════════════

impl Stmt<'_> {
    /// The statement's source span.
    pub const fn span(&self) -> Span {
        match self {
            Self::Block(_, span)
            | Self::Export(_, span)
            | Self::Expr(_, span)
            | Self::Empty(span)
            | Self::Return(_, span)
            | Self::Throw(_, span)
            | Self::Break(_, span)
            | Self::Continue(_, span)
            | Self::Debugger(span)
            | Self::VarDecl { span, .. }
            | Self::EnumDecl { span, .. }
            | Self::NamespaceDecl { span, .. }
            | Self::Labeled { span, .. }
            | Self::If { span, .. }
            | Self::While { span, .. }
            | Self::DoWhile { span, .. }
            | Self::For { span, .. }
            | Self::ForIn { span, .. }
            | Self::ForOf { span, .. }
            | Self::Switch { span, .. }
            | Self::Try { span, .. } => *span,
            Self::FuncDecl(decl) => decl.span,
            Self::ClassDecl(decl) => decl.span,
            Self::Import(decl) => decl.span,
        }
    }
}

impl Pattern<'_> {
    /// The pattern's source span.
    pub const fn span(&self) -> Span {
        match self {
            Self::Ident(_, span)
            | Self::Member(_, span)
            | Self::Array { span, .. }
            | Self::Object { span, .. } => *span,
        }
    }
}

impl AssignTarget<'_> {
    /// The target's source span.
    pub fn span(&self) -> Span {
        match self {
            Self::Ident(_, span) => *span,
            Self::Member(expr) => expr.span(),
            Self::Pattern(pat) => pat.span(),
        }
    }
}

impl Expr<'_> {
    /// The expression's source span.
    pub const fn span(&self) -> Span {
        match self {
            Self::Null(span)
            | Self::Undefined(span)
            | Self::Bool(_, span)
            | Self::Int(_, span)
            | Self::Float(_, span)
            | Self::BigInt(_, span)
            | Self::Str(_, span)
            | Self::Ident(_, span)
            | Self::This(span)
            | Self::Super(span)
            | Self::Array(_, span)
            | Self::Object(_, span)
            | Self::Sequence(_, span)
            | Self::Await(_, span)
            | Self::OptionalChain(_, span)
            | Self::NewTarget(span)
            | Self::ImportMeta(span)
            | Self::ImportCall(_, _, span)
            | Self::Regex { span, .. }
            | Self::Template { span, .. }
            | Self::Unary { span, .. }
            | Self::Update { span, .. }
            | Self::Binary { span, .. }
            | Self::Logical { span, .. }
            | Self::Conditional { span, .. }
            | Self::Assign { span, .. }
            | Self::Member { span, .. }
            | Self::Call { span, .. }
            | Self::New { span, .. }
            | Self::Arrow { span, .. }
            | Self::Yield { span, .. }
            | Self::PrivateIn { span, .. } => *span,
            Self::FuncExpr(func) => func.span,
            Self::ClassExpr(class) => class.span,
        }
    }
}
