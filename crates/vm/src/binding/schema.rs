//! Compile-time binding schema, field layout metadata, `.d.ts`/`.pyi` declaration
//! generation and public-API reconciliation.
//!
//! Every `#[native]` function and class emits a static schema describing its guest-visible
//! names, parameters, defaults, return type and documentation. [`emit_dts`] and [`emit_pyi`]
//! render declarations directly from those runtime schemas; [`PublicSpec`] describes a
//! module's public API by hand (including overloads, type aliases, refined union types and
//! language-specific shapes) and [`reconcile`] checks the two sets against each other.

use core::fmt::Write as _;
use std::collections::{BTreeMap, BTreeSet};

/// Storage representation of a declared native payload field (`#[native(get, set)]` /
/// `#[native(flags(...))]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// A `bool` or `Cell<bool>` field.
    Bool,
    /// A `u8` or `Cell<u8>` field.
    U8,
    /// A `u16` or `Cell<u16>` field.
    U16,
    /// A `u32` or `Cell<u32>` field.
    U32,
    /// An `i32` or `Cell<i32>` field.
    I32,
    /// An `f64` or `Cell<f64>` field.
    F64,
    /// A `Value`, `Slot`, or `Gc<T>` field.
    Value,
    /// A single bit flag inside a `Cell<u32>` bitset field.
    Flag {
        /// Bitmask tested and updated inside the `u32` word.
        mask: u32,
    },
}

/// Write semantics of a declared native payload field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldWrite {
    /// Read-only field (immutable after construction, or getter-only).
    None,
    /// Mutable non-GC scalar or flag word (`Cell<T>`): no write barrier required.
    Scalar,
    /// Mutable GC slot (`Slot`): stores must run the owning object's write barrier.
    Barrier,
}

/// Static layout descriptor of one declared payload field, relative to the start of the
/// owning `Native` object (`size_of::<Native>() + offset_of!(T, field)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldDescriptor {
    /// Python property name.
    pub py_name: &'static str,
    /// JavaScript property name.
    pub js_name: &'static str,
    /// Byte offset from the owning `Native` header.
    pub offset: u16,
    /// Representation of the field.
    pub kind: FieldKind,
    /// Write semantics (read-only, scalar store, or barriered `Slot` store).
    pub write: FieldWrite,
    /// Optional documentation comment.
    pub doc: Option<&'static str>,
}

/// Guest-visible type in a native binding schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeRef {
    /// Arbitrary guest value (`Any` in Python, `unknown` in TypeScript).
    Any,
    /// Unit return (`None` in Python, `void` in TypeScript).
    Void,
    /// Boolean (`bool` / `boolean`).
    Bool,
    /// Integer (`int` / `number`).
    Int,
    /// Floating-point number (`float` / `number`).
    Float,
    /// String (`str` / `string`).
    Str,
    /// Byte sequence (`bytes` / `Uint8Array`).
    Bytes,
    /// VM code object (`CodeType` / `object`).
    Code,
    /// Callable function (`Callable[..., Any]` / `(...args: unknown[]) => unknown`).
    Function,
    /// Mapping / plain record (`dict[str, Any]` / `Record<string, unknown>`).
    Dict,
    /// Sequence (`list[Any]` / `unknown[]`).
    List,
    /// Fixed-length tuple (`tuple[A, B]` / `[A, B]`).
    Tuple(&'static [Self]),
    /// Homogeneous array (`list[T]` / `T[]`).
    Array(&'static Self),
    /// Optional value (`T | None` in Python, `T | null` in TypeScript returns or `?: T` in params).
    Optional(&'static Self),
    /// Explicitly nullable value (`T | None` in Python, `T | null | undefined` in TypeScript).
    Nullable(&'static Self),
    /// Named type or class (e.g. `Trace`, `Self`, or a report record name).
    Named(&'static str),
}

impl TypeRef {
    /// Renders this type in TypeScript `.d.ts` syntax.
    #[must_use]
    pub fn render_ts(self) -> String {
        match self {
            Self::Any => "unknown".to_owned(),
            Self::Void => "void".to_owned(),
            Self::Bool => "boolean".to_owned(),
            Self::Int | Self::Float => "number".to_owned(),
            Self::Str => "string".to_owned(),
            Self::Bytes => "Uint8Array".to_owned(),
            Self::Code => "object".to_owned(),
            Self::Function => "(...args: unknown[]) => unknown".to_owned(),
            Self::Dict => "Record<string, unknown>".to_owned(),
            Self::List => "unknown[]".to_owned(),
            Self::Tuple(items) => {
                let parts: Vec<String> = items.iter().map(|item| item.render_ts()).collect();
                format!("[{}]", parts.join(", "))
            }
            Self::Array(inner) => {
                let rendered = inner.render_ts();
                if rendered.contains('|') || rendered.contains("=>") {
                    format!("({rendered})[]")
                } else {
                    format!("{rendered}[]")
                }
            }
            Self::Optional(inner) => format!("{} | null", inner.render_ts()),
            Self::Nullable(inner) => format!("{} | null | undefined", inner.render_ts()),
            Self::Named(name) => name.to_owned(),
        }
    }

    /// Renders this type in Python `.pyi` syntax.
    #[must_use]
    pub fn render_py(self) -> String {
        match self {
            Self::Any => "Any".to_owned(),
            Self::Void => "None".to_owned(),
            Self::Bool => "bool".to_owned(),
            Self::Int => "int".to_owned(),
            Self::Float => "float".to_owned(),
            Self::Str => "str".to_owned(),
            Self::Bytes => "bytes".to_owned(),
            Self::Code => "CodeType".to_owned(),
            Self::Function => "Callable[..., Any]".to_owned(),
            Self::Dict => "dict[str, Any]".to_owned(),
            Self::List => "list[Any]".to_owned(),
            Self::Tuple(items) => {
                let parts: Vec<String> = items.iter().map(|item| item.render_py()).collect();
                format!("tuple[{}]", parts.join(", "))
            }
            Self::Array(inner) => format!("list[{}]", inner.render_py()),
            Self::Optional(inner) | Self::Nullable(inner) => format!("{} | None", inner.render_py()),
            Self::Named(name) => name.to_owned(),
        }
    }
}

/// One parameter of a native function or method.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamSchema {
    /// Parameter name (snake_case as declared in Rust).
    pub name: &'static str,
    /// Parameter type (unwrapped when `optional` or `nullable` is true).
    pub ty: TypeRef,
    /// True when omitted arguments are accepted (`Option<T>` or `Nullable<T>`).
    pub optional: bool,
    /// True when JavaScript also accepts `null` as absent (`Nullable<T>`).
    pub nullable: bool,
    /// True for a trailing `&[Value]` variadic parameter.
    pub variadic: bool,
}

/// Schema of a native free function, method, static method or constructor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FnSchema {
    /// Exported Python name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// Exported JavaScript name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Optional documentation comment.
    pub doc: Option<&'static str>,
    /// Declared parameters (excluding receiver and `&mut Rt`/`&mut VmThread`).
    pub params: &'static [ParamSchema],
    /// Declared return type.
    pub ret: TypeRef,
    /// True for an instance method (`&self` or `this: This`).
    pub method: bool,
    /// True for a static method on a class.
    pub static_method: bool,
}

impl FnSchema {
    /// Minimum number of required positional arguments.
    #[must_use]
    pub fn required_args(&self) -> usize {
        self.params
            .iter()
            .take_while(|param| !param.optional && !param.variadic)
            .count()
    }

    /// Maximum number of positional arguments (`None` when variadic).
    #[must_use]
    pub fn max_args(&self) -> Option<usize> {
        if self.params.iter().any(|param| param.variadic) {
            None
        } else {
            Some(self.params.len())
        }
    }
}

/// Schema of a native class property (getter/setter or declared field).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PropSchema {
    /// Exported Python property name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// Exported JavaScript property name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Optional documentation comment.
    pub doc: Option<&'static str>,
    /// Property type.
    pub ty: TypeRef,
    /// True when a setter is present.
    pub writable: bool,
}

/// Schema of a native class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassSchema {
    /// Module name recorded on the class.
    pub module: &'static str,
    /// Exported Python class name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// Exported JavaScript class name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Optional class doc comment.
    pub doc: Option<&'static str>,
    /// True when guests may subclass this class.
    pub subclass: bool,
    /// Optional constructor schema.
    pub constructor: Option<FnSchema>,
    /// Properties declared via `#[getter]`/`#[setter]`.
    pub properties: &'static [PropSchema],
    /// Declared field descriptors (`#[native(get, set)]` / `#[native(flags(...))]`).
    pub fields: &'static [FieldDescriptor],
    /// Methods and static methods.
    pub methods: &'static [FnSchema],
}

/// Collected runtime schema of a native module.
#[derive(Clone, Debug, Default)]
pub struct ModuleSchema {
    /// Python module name, if exported to Python.
    pub py_name: Option<&'static str>,
    /// JavaScript module specifier, if exported to JavaScript.
    pub js_name: Option<&'static str>,
    /// Module doc comment.
    pub doc: Option<&'static str>,
    /// Exported free functions in declaration order.
    pub functions: Vec<&'static FnSchema>,
    /// Exported classes in declaration order.
    pub classes: Vec<&'static ClassSchema>,
}

/// Target language for declaration emission and reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetLang {
    /// Python (`.pyi`).
    Python,
    /// JavaScript / TypeScript (`.d.ts`).
    JavaScript,
}

fn write_jsdoc(out: &mut String, indent: &str, doc: Option<&str>) {
    let Some(doc) = doc.map(str::trim).filter(|text| !text.is_empty()) else {
        return;
    };
    if !doc.contains('\n') {
        let _ = writeln!(out, "{indent}/** {doc} */");
    } else {
        let _ = writeln!(out, "{indent}/**");
        for line in doc.lines() {
            if line.is_empty() {
                let _ = writeln!(out, "{indent} *");
            } else {
                let _ = writeln!(out, "{indent} * {line}");
            }
        }
        let _ = writeln!(out, "{indent} */");
    }
}

fn ts_param_ident(name: &str) -> String {
    let camel = super::returns::camel_str(name);
    match camel.as_str() {
        "function" => "func".to_owned(),
        "default" => "defaultValue".to_owned(),
        "class" => "cls".to_owned(),
        "in" => "input".to_owned(),
        "delete" => "del".to_owned(),
        "return" => "ret".to_owned(),
        "var" => "value".to_owned(),
        _ => camel,
    }
}

fn format_ts_params(params: &[ParamSchema]) -> String {
    let mut parts = Vec::with_capacity(params.len());
    for param in params {
        let name = ts_param_ident(param.name);
        if param.variadic {
            parts.push(format!("...{name}: unknown[]"));
        } else if param.optional {
            let ty = if param.nullable {
                format!("{} | null", param.ty.render_ts())
            } else {
                param.ty.render_ts()
            };
            parts.push(format!("{name}?: {ty}"));
        } else {
            parts.push(format!("{name}: {}", param.ty.render_ts()));
        }
    }
    parts.join(", ")
}

fn format_py_params(params: &[ParamSchema], receiver: Option<&str>) -> String {
    let mut parts = Vec::new();
    let mut positional_count = 0;
    if let Some(receiver) = receiver {
        parts.push(receiver.to_owned());
        positional_count += 1;
    }
    for param in params {
        if param.variadic {
            if positional_count > 0 {
                parts.push("/".to_owned());
                positional_count = 0;
            }
            parts.push(format!("*{}: Any", param.name));
        } else if param.optional {
            parts.push(format!("{}: {} | None = None", param.name, param.ty.render_py()));
            positional_count += 1;
        } else {
            parts.push(format!("{}: {}", param.name, param.ty.render_py()));
            positional_count += 1;
        }
    }
    if positional_count > 0 {
        parts.push("/".to_owned());
    }
    parts.join(", ")
}

/// Maps a [`FieldKind`] to its schema [`TypeRef`].
#[must_use]
pub const fn field_type(kind: FieldKind) -> TypeRef {
    match kind {
        FieldKind::Bool | FieldKind::Flag { .. } => TypeRef::Bool,
        FieldKind::U8 | FieldKind::U16 | FieldKind::U32 | FieldKind::I32 => TypeRef::Int,
        FieldKind::F64 => TypeRef::Float,
        FieldKind::Value => TypeRef::Any,
    }
}

/// Generates TypeScript `.d.ts` declarations directly from a runtime [`ModuleSchema`].
#[must_use]
pub fn emit_dts(module: &ModuleSchema) -> String {
    let mut out = String::new();
    if let Some(name) = module.js_name {
        let _ = writeln!(out, "// Generated from native bindings for `{name}`.");
    }
    if let Some(doc) = module.doc {
        let _ = writeln!(out, "// {doc}");
    }
    for class in &module.classes {
        let Some(name) = class.js_name else { continue };
        if !out.is_empty() {
            out.push('\n');
        }
        write_jsdoc(&mut out, "", class.doc);
        let _ = writeln!(out, "export class {name} {{");
        if let Some(ctor) = &class.constructor {
            write_jsdoc(&mut out, "  ", ctor.doc);
            let _ = writeln!(out, "  constructor({});", format_ts_params(ctor.params));
        }
        for field in class.fields {
            write_jsdoc(&mut out, "  ", field.doc);
            let modifier = if field.write == FieldWrite::None { "readonly " } else { "" };
            let _ = writeln!(out, "  {modifier}{}: {};", field.js_name, field_type(field.kind).render_ts());
        }
        for prop in class.properties {
            let Some(prop_name) = prop.js_name else { continue };
            write_jsdoc(&mut out, "  ", prop.doc);
            let modifier = if prop.writable { "" } else { "readonly " };
            let _ = writeln!(out, "  {modifier}{prop_name}: {};", prop.ty.render_ts());
        }
        for method in class.methods {
            let Some(method_name) = method.js_name else { continue };
            write_jsdoc(&mut out, "  ", method.doc);
            let prefix = if method.static_method { "static " } else { "" };
            let _ = writeln!(
                out,
                "  {prefix}{method_name}({}): {};",
                format_ts_params(method.params),
                method.ret.render_ts()
            );
        }
        out.push_str("}\n");
    }
    for func in &module.functions {
        let Some(name) = func.js_name else { continue };
        if !out.is_empty() {
            out.push('\n');
        }
        write_jsdoc(&mut out, "", func.doc);
        let _ = writeln!(
            out,
            "export function {name}({}): {};",
            format_ts_params(func.params),
            func.ret.render_ts()
        );
    }
    out
}

/// Generates Python `.pyi` stub declarations directly from a runtime [`ModuleSchema`].
#[must_use]
pub fn emit_pyi(module: &ModuleSchema) -> String {
    let mut out = String::new();
    if let Some(doc) = module.doc {
        let _ = writeln!(out, "\"\"\"{doc}\"\"\"\n");
    }
    out.push_str("from __future__ import annotations\n\n");
    out.push_str("from collections.abc import Callable\n");
    out.push_str("from types import CodeType\n");
    out.push_str("from typing import Any\n");
    for class in &module.classes {
        let Some(name) = class.py_name else { continue };
        let _ = writeln!(out, "\nclass {name}:");
        let mut empty = true;
        if let Some(doc) = class.doc {
            let _ = writeln!(out, "    \"\"\"{doc}\"\"\"");
            empty = false;
        }
        if let Some(ctor) = &class.constructor {
            let _ = writeln!(
                out,
                "    def __init__({}) -> None: ...",
                format_py_params(ctor.params, Some("self"))
            );
            empty = false;
        }
        for field in class.fields {
            let ty = field_type(field.kind).render_py();
            let _ = writeln!(out, "    @property\n    def {}(self) -> {ty}: ...", field.py_name);
            if field.write != FieldWrite::None {
                let _ = writeln!(
                    out,
                    "    @{name}.setter\n    def {name}(self, value: {ty}) -> None: ...",
                    name = field.py_name
                );
            }
            empty = false;
        }
        for prop in class.properties {
            let Some(prop_name) = prop.py_name else { continue };
            let ty = prop.ty.render_py();
            let _ = writeln!(out, "    @property\n    def {prop_name}(self) -> {ty}: ...");
            if prop.writable {
                let _ = writeln!(
                    out,
                    "    @{prop_name}.setter\n    def {prop_name}(self, value: {ty}) -> None: ..."
                );
            }
            empty = false;
        }
        for method in class.methods {
            let Some(method_name) = method.py_name else { continue };
            if method.static_method {
                let _ = writeln!(
                    out,
                    "    @staticmethod\n    def {method_name}({}) -> {}: ...",
                    format_py_params(method.params, None),
                    method.ret.render_py()
                );
            } else {
                let _ = writeln!(
                    out,
                    "    def {method_name}({}) -> {}: ...",
                    format_py_params(method.params, Some("self")),
                    method.ret.render_py()
                );
            }
            empty = false;
        }
        if empty {
            out.push_str("    ...\n");
        }
    }
    for func in &module.functions {
        let Some(name) = func.py_name else { continue };
        let _ = writeln!(
            out,
            "\ndef {name}({}) -> {}: ...",
            format_py_params(func.params, None),
            func.ret.render_py()
        );
    }
    out
}

// ── Hand-described public APIs and reconciliation ────────────────────────────────────────

/// One parameter in a hand-authored public API description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicParam {
    /// Parameter name in the public API.
    pub name: &'static str,
    /// TypeScript type expression.
    pub ts_type: &'static str,
    /// Python type expression.
    pub py_type: &'static str,
    /// True if optional / has a default.
    pub optional: bool,
    /// Optional Python default spelling (e.g. `"None"`, `"False"`, `"0"`).
    pub py_default: Option<&'static str>,
    /// True for rest / `*args`.
    pub variadic: bool,
}

/// One function or overload in a hand-authored public API description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicFn {
    /// Public Python name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// Public JavaScript name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Alias names bound to the same runtime function (e.g. `on` for `addListener`).
    pub aliases: &'static [&'static str],
    /// Docstring / JSDoc.
    pub doc: Option<&'static str>,
    /// Parameters for this overload.
    pub params: &'static [PublicParam],
    /// TypeScript return type expression.
    pub ts_ret: &'static str,
    /// Python return type expression.
    pub py_ret: &'static str,
    /// True when static on a class.
    pub static_method: bool,
    /// True when intentionally not backed by a runtime native (e.g. TS wrapper only).
    pub wrapper_only: bool,
}

impl PublicFn {
    /// Minimum required positional arguments for this overload.
    #[must_use]
    pub fn required_args(&self) -> usize {
        self.params
            .iter()
            .take_while(|param| !param.optional && !param.variadic)
            .count()
    }
}

/// One property in a hand-authored public class description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicProp {
    /// Python property name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// JavaScript property name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Docstring / JSDoc.
    pub doc: Option<&'static str>,
    /// TypeScript type expression.
    pub ts_type: &'static str,
    /// Python type expression.
    pub py_type: &'static str,
    /// True when mutable.
    pub writable: bool,
}

/// One class in a hand-authored public API description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicClass {
    /// Python class name (`None` if JS-only).
    pub py_name: Option<&'static str>,
    /// JavaScript class name (`None` if Python-only).
    pub js_name: Option<&'static str>,
    /// Docstring / JSDoc.
    pub doc: Option<&'static str>,
    /// Constructor overloads, if constructible.
    pub constructors: &'static [PublicFn],
    /// Public properties.
    pub properties: &'static [PublicProp],
    /// Public methods (multiple entries with the same name represent overloads).
    pub methods: &'static [PublicFn],
}

/// A named type alias in a hand-authored public API description.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicTypeAlias {
    /// Alias name.
    pub name: &'static str,
    /// TypeScript definition (RHS of `export type Name = ...;`).
    pub ts_def: &'static str,
    /// Python definition (RHS of `type Name = ...` or `Name: TypeAlias = ...`).
    pub py_def: &'static str,
    /// Docstring / JSDoc.
    pub doc: Option<&'static str>,
}

/// Hand-authored public API description of a module, used to generate public `.d.ts`/`.pyi`
/// declarations and reconcile them against the runtime [`ModuleSchema`].
#[derive(Clone, Copy, Debug)]
pub struct PublicSpec {
    /// Python module name, if any.
    pub py_name: Option<&'static str>,
    /// JavaScript module specifier, if any.
    pub js_name: Option<&'static str>,
    /// Module summary comment.
    pub doc: Option<&'static str>,
    /// Type aliases exported alongside functions and classes.
    pub aliases: &'static [PublicTypeAlias],
    /// Public classes.
    pub classes: &'static [PublicClass],
    /// Public functions (multiple entries with the same name represent overloads).
    pub functions: &'static [PublicFn],
}

fn format_public_ts_params(params: &[PublicParam]) -> String {
    let mut parts = Vec::with_capacity(params.len());
    for param in params {
        if param.variadic {
            parts.push(format!("...{}: {}", param.name, param.ts_type));
        } else if param.optional {
            parts.push(format!("{}?: {}", param.name, param.ts_type));
        } else {
            parts.push(format!("{}: {}", param.name, param.ts_type));
        }
    }
    parts.join(", ")
}

fn format_public_py_params(params: &[PublicParam], receiver: Option<&str>) -> String {
    let mut parts = Vec::new();
    let mut positional = 0;
    if let Some(receiver) = receiver {
        parts.push(receiver.to_owned());
        positional += 1;
    }
    for param in params {
        if param.variadic {
            if positional > 0 {
                parts.push("/".to_owned());
                positional = 0;
            }
            parts.push(format!("*{}: {}", param.name, param.py_type));
        } else if param.optional {
            let default = param.py_default.unwrap_or("None");
            parts.push(format!("{}: {} = {default}", param.name, param.py_type));
            positional += 1;
        } else {
            parts.push(format!("{}: {}", param.name, param.py_type));
            positional += 1;
        }
    }
    if positional > 0 {
        parts.push("/".to_owned());
    }
    parts.join(", ")
}

/// Generates public TypeScript `.d.ts` declarations from a hand-authored [`PublicSpec`].
#[must_use]
pub fn emit_public_dts(spec: &PublicSpec) -> String {
    let mut out = String::new();
    if let Some(name) = spec.js_name {
        let _ = writeln!(out, "// Public TypeScript declarations for `{name}`.");
    }
    if let Some(doc) = spec.doc {
        let _ = writeln!(out, "// {doc}");
    }
    for alias in spec.aliases {
        if !out.is_empty() {
            out.push('\n');
        }
        write_jsdoc(&mut out, "", alias.doc);
        let _ = writeln!(out, "export type {} = {};", alias.name, alias.ts_def);
    }
    for class in spec.classes {
        let Some(name) = class.js_name else { continue };
        if !out.is_empty() {
            out.push('\n');
        }
        write_jsdoc(&mut out, "", class.doc);
        let _ = writeln!(out, "export class {name} {{");
        for ctor in class.constructors {
            write_jsdoc(&mut out, "  ", ctor.doc);
            let _ = writeln!(out, "  constructor({});", format_public_ts_params(ctor.params));
        }
        for prop in class.properties {
            let Some(prop_name) = prop.js_name else { continue };
            write_jsdoc(&mut out, "  ", prop.doc);
            let modifier = if prop.writable { "" } else { "readonly " };
            let _ = writeln!(out, "  {modifier}{prop_name}: {};", prop.ts_type);
        }
        for method in class.methods {
            let Some(method_name) = method.js_name else { continue };
            write_jsdoc(&mut out, "  ", method.doc);
            let prefix = if method.static_method { "static " } else { "" };
            let _ = writeln!(
                out,
                "  {prefix}{method_name}({}): {};",
                format_public_ts_params(method.params),
                method.ts_ret
            );
        }
        out.push_str("}\n");
    }
    for func in spec.functions {
        let Some(name) = func.js_name else { continue };
        if !out.is_empty() {
            out.push('\n');
        }
        write_jsdoc(&mut out, "", func.doc);
        let _ = writeln!(
            out,
            "export function {name}({}): {};",
            format_public_ts_params(func.params),
            func.ts_ret
        );
        for alias in func.aliases {
            let _ = writeln!(out, "export {{ {name} as {alias} }};");
        }
    }
    out
}

/// Generates public Python `.pyi` stub declarations from a hand-authored [`PublicSpec`].
#[must_use]
pub fn emit_public_pyi(spec: &PublicSpec) -> String {
    let mut out = String::new();
    if let Some(doc) = spec.doc {
        let _ = writeln!(out, "\"\"\"{doc}\"\"\"\n");
    }
    out.push_str("from __future__ import annotations\n\n");
    out.push_str("from collections.abc import Callable\n");
    out.push_str("from types import CodeType\n");
    out.push_str("from typing import Any, Literal, TypeAlias, overload\n");
    for alias in spec.aliases {
        let _ = writeln!(out, "\n{}: TypeAlias = {}", alias.name, alias.py_def);
    }
    for class in spec.classes {
        let Some(name) = class.py_name else { continue };
        let _ = writeln!(out, "\nclass {name}:");
        let mut empty = true;
        if let Some(doc) = class.doc {
            let _ = writeln!(out, "    \"\"\"{doc}\"\"\"");
            empty = false;
        }
        let multi_ctor = class.constructors.len() > 1;
        for ctor in class.constructors {
            if multi_ctor {
                out.push_str("    @overload\n");
            }
            let _ = writeln!(
                out,
                "    def __init__({}) -> None: ...",
                format_public_py_params(ctor.params, Some("self"))
            );
            empty = false;
        }
        for prop in class.properties {
            let Some(prop_name) = prop.py_name else { continue };
            let _ = writeln!(out, "    @property\n    def {prop_name}(self) -> {}: ...", prop.py_type);
            if prop.writable {
                let _ = writeln!(
                    out,
                    "    @{prop_name}.setter\n    def {prop_name}(self, value: {}) -> None: ...",
                    prop.py_type
                );
            }
            empty = false;
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for method in class.methods {
            if let Some(mname) = method.py_name {
                *counts.entry(mname).or_insert(0) += 1;
            }
        }
        for method in class.methods {
            let Some(method_name) = method.py_name else { continue };
            if counts.get(method_name).copied().unwrap_or(0) > 1 {
                out.push_str("    @overload\n");
            }
            if method.static_method {
                let _ = writeln!(
                    out,
                    "    @staticmethod\n    def {method_name}({}) -> {}: ...",
                    format_public_py_params(method.params, None),
                    method.py_ret
                );
            } else {
                let _ = writeln!(
                    out,
                    "    def {method_name}({}) -> {}: ...",
                    format_public_py_params(method.params, Some("self")),
                    method.py_ret
                );
            }
            empty = false;
        }
        if empty {
            out.push_str("    ...\n");
        }
    }
    let mut fn_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for func in spec.functions {
        if let Some(fname) = func.py_name {
            *fn_counts.entry(fname).or_insert(0) += 1;
        }
    }
    for func in spec.functions {
        let Some(name) = func.py_name else { continue };
        out.push('\n');
        if fn_counts.get(name).copied().unwrap_or(0) > 1 {
            out.push_str("@overload\n");
        }
        let _ = writeln!(
            out,
            "def {name}({}) -> {}: ...",
            format_public_py_params(func.params, None),
            func.py_ret
        );
        for alias in func.aliases {
            let _ = writeln!(out, "{alias} = {name}");
        }
    }
    out
}

/// One discrepancy found when reconciling a runtime [`ModuleSchema`] against a hand-authored
/// [`PublicSpec`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileDiff {
    /// Exported by the runtime module, but missing from the public description.
    MissingInPublic {
        /// Kind of export (`"function"`, `"class"`, `"property"`, `"method"`).
        kind: &'static str,
        /// Export name (or `Class.member`).
        name: String,
    },
    /// Described as runtime-backed in the public spec, but absent at runtime.
    UnsupportedInRuntime {
        /// Kind of export (`"function"`, `"class"`, `"property"`, `"method"`).
        kind: &'static str,
        /// Export name (or `Class.member`).
        name: String,
    },
    /// The minimum required argument count differs between runtime and public overloads.
    RequiredArityMismatch {
        /// Export name (or `Class.member`).
        name: String,
        /// Runtime required parameter count.
        runtime_required: usize,
        /// Minimum required parameter count across public overloads.
        public_required: usize,
    },
    /// Property writability (`readonly` vs writable) differs between runtime and public spec.
    PropertyWritabilityMismatch {
        /// `Class.property`.
        name: String,
        /// Whether the runtime property has a setter.
        runtime_writable: bool,
        /// Whether the public property is writable.
        public_writable: bool,
    },
}

/// Outcome of reconciling a runtime [`ModuleSchema`] against a [`PublicSpec`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// All discrepancies found, in deterministic order.
    pub diffs: Vec<ReconcileDiff>,
}

impl ReconcileReport {
    /// True when the runtime exports and public API description agree completely.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.diffs.is_empty()
    }
}

const fn pick_name(py: Option<&'static str>, js: Option<&'static str>, lang: TargetLang) -> Option<&'static str> {
    match lang {
        TargetLang::Python => py,
        TargetLang::JavaScript => js,
    }
}

/// Reconciles the runtime [`ModuleSchema`] generated from `#[native]` items against a
/// hand-authored [`PublicSpec`] for `lang`, checking exports, aliases, overloads, required
/// argument counts and property writability.
#[must_use]
pub fn reconcile(runtime: &ModuleSchema, public: &PublicSpec, lang: TargetLang) -> ReconcileReport {
    let mut diffs = Vec::new();

    // 1. Reconcile module-level functions (grouping public overloads by name).
    let mut rt_fns: BTreeMap<&str, &FnSchema> = BTreeMap::new();
    for func in &runtime.functions {
        if let Some(name) = pick_name(func.py_name, func.js_name, lang) {
            rt_fns.insert(name, func);
        }
    }
    let mut pub_fns: BTreeMap<&str, Vec<&PublicFn>> = BTreeMap::new();
    let mut pub_aliases: BTreeSet<&str> = BTreeSet::new();
    for func in public.functions {
        if let Some(name) = pick_name(func.py_name, func.js_name, lang) {
            pub_fns.entry(name).or_default().push(func);
            for &alias in func.aliases {
                pub_aliases.insert(alias);
            }
        }
    }
    for (&name, rt_fn) in &rt_fns {
        if let Some(overloads) = pub_fns.get(name) {
            let pub_min = overloads.iter().map(|f| f.required_args()).min().unwrap_or(0);
            let rt_min = rt_fn.required_args();
            if rt_min != pub_min {
                diffs.push(ReconcileDiff::RequiredArityMismatch {
                    name: name.to_owned(),
                    runtime_required: rt_min,
                    public_required: pub_min,
                });
            }
        } else if !pub_aliases.contains(name) {
            diffs.push(ReconcileDiff::MissingInPublic {
                kind: "function",
                name: name.to_owned(),
            });
        }
    }
    for (&name, overloads) in &pub_fns {
        if !rt_fns.contains_key(name) && overloads.iter().any(|f| !f.wrapper_only) {
            diffs.push(ReconcileDiff::UnsupportedInRuntime {
                kind: "function",
                name: name.to_owned(),
            });
        }
    }

    // 2. Reconcile classes, properties, declared fields and methods.
    let mut rt_classes: BTreeMap<&str, &ClassSchema> = BTreeMap::new();
    for class in &runtime.classes {
        if let Some(name) = pick_name(class.py_name, class.js_name, lang) {
            rt_classes.insert(name, class);
        }
    }
    let mut pub_classes: BTreeMap<&str, &PublicClass> = BTreeMap::new();
    for class in public.classes {
        if let Some(name) = pick_name(class.py_name, class.js_name, lang) {
            pub_classes.insert(name, class);
        }
    }
    for (&class_name, rt_class) in &rt_classes {
        let Some(pub_class) = pub_classes.get(class_name) else {
            diffs.push(ReconcileDiff::MissingInPublic {
                kind: "class",
                name: class_name.to_owned(),
            });
            continue;
        };
        reconcile_class(class_name, rt_class, pub_class, lang, &mut diffs);
    }
    for &class_name in pub_classes.keys() {
        if !rt_classes.contains_key(class_name) {
            diffs.push(ReconcileDiff::UnsupportedInRuntime {
                kind: "class",
                name: class_name.to_owned(),
            });
        }
    }

    ReconcileReport { diffs }
}

fn reconcile_class(
    class_name: &str,
    rt_class: &ClassSchema,
    pub_class: &PublicClass,
    lang: TargetLang,
    diffs: &mut Vec<ReconcileDiff>,
) {
    // Properties (explicit #[getter]/#[setter] + declared fields).
    let mut rt_props: BTreeMap<&str, bool> = BTreeMap::new();
    for field in rt_class.fields {
        let name = match lang {
            TargetLang::Python => field.py_name,
            TargetLang::JavaScript => field.js_name,
        };
        rt_props.insert(name, field.write != FieldWrite::None);
    }
    for prop in rt_class.properties {
        if let Some(name) = pick_name(prop.py_name, prop.js_name, lang) {
            rt_props.insert(name, prop.writable);
        }
    }
    let mut pub_props: BTreeMap<&str, bool> = BTreeMap::new();
    for prop in pub_class.properties {
        if let Some(name) = pick_name(prop.py_name, prop.js_name, lang) {
            pub_props.insert(name, prop.writable);
        }
    }
    for (&name, &rt_writable) in &rt_props {
        if let Some(&pub_writable) = pub_props.get(name) {
            if rt_writable != pub_writable {
                diffs.push(ReconcileDiff::PropertyWritabilityMismatch {
                    name: format!("{class_name}.{name}"),
                    runtime_writable: rt_writable,
                    public_writable: pub_writable,
                });
            }
        } else {
            diffs.push(ReconcileDiff::MissingInPublic {
                kind: "property",
                name: format!("{class_name}.{name}"),
            });
        }
    }
    for &name in pub_props.keys() {
        if !rt_props.contains_key(name) {
            diffs.push(ReconcileDiff::UnsupportedInRuntime {
                kind: "property",
                name: format!("{class_name}.{name}"),
            });
        }
    }

    // Methods.
    let mut rt_methods: BTreeMap<&str, &FnSchema> = BTreeMap::new();
    for method in rt_class.methods {
        if let Some(name) = pick_name(method.py_name, method.js_name, lang) {
            rt_methods.insert(name, method);
        }
    }
    let mut pub_methods: BTreeMap<&str, Vec<&PublicFn>> = BTreeMap::new();
    for method in pub_class.methods {
        if let Some(name) = pick_name(method.py_name, method.js_name, lang) {
            pub_methods.entry(name).or_default().push(method);
        }
    }
    for (&name, rt_method) in &rt_methods {
        if let Some(overloads) = pub_methods.get(name) {
            let pub_min = overloads.iter().map(|m| m.required_args()).min().unwrap_or(0);
            let rt_min = rt_method.required_args();
            if rt_min != pub_min {
                diffs.push(ReconcileDiff::RequiredArityMismatch {
                    name: format!("{class_name}.{name}"),
                    runtime_required: rt_min,
                    public_required: pub_min,
                });
            }
        } else {
            diffs.push(ReconcileDiff::MissingInPublic {
                kind: "method",
                name: format!("{class_name}.{name}"),
            });
        }
    }
    for (&name, overloads) in &pub_methods {
        if !rt_methods.contains_key(name) && overloads.iter().any(|m| !m.wrapper_only) {
            diffs.push(ReconcileDiff::UnsupportedInRuntime {
                kind: "method",
                name: format!("{class_name}.{name}"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SAMPLE_PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "function",
            ty: TypeRef::Any,
            optional: false,
            nullable: false,
            variadic: false,
        },
        ParamSchema {
            name: "flag",
            ty: TypeRef::Bool,
            optional: true,
            nullable: true,
            variadic: false,
        },
    ];

    static SAMPLE_FN: FnSchema = FnSchema {
        py_name: Some("no_inline"),
        js_name: Some("noInline"),
        doc: Some("Disallows or allows inlining."),
        params: SAMPLE_PARAMS,
        ret: TypeRef::Void,
        method: false,
        static_method: false,
    };

    static SAMPLE_FIELDS: &[FieldDescriptor] = &[
        FieldDescriptor {
            py_name: "length",
            js_name: "length",
            offset: 32,
            kind: FieldKind::F64,
            write: FieldWrite::Scalar,
            doc: Some("Buffered byte count."),
        },
        FieldDescriptor {
            py_name: "ended",
            js_name: "ended",
            offset: 40,
            kind: FieldKind::Flag { mask: 1 },
            write: FieldWrite::None,
            doc: None,
        },
    ];

    static SAMPLE_CLASS: ClassSchema = ClassSchema {
        module: "_demo",
        py_name: Some("State"),
        js_name: Some("State"),
        doc: Some("Demo state."),
        subclass: false,
        constructor: None,
        properties: &[],
        fields: SAMPLE_FIELDS,
        methods: &[],
    };

    #[test]
    fn emits_dts_and_pyi_from_runtime_schema() {
        let module = ModuleSchema {
            py_name: Some("_demo"),
            js_name: Some("x2:demo"),
            doc: Some("Demo module."),
            functions: vec![&SAMPLE_FN],
            classes: vec![&SAMPLE_CLASS],
        };
        let dts = emit_dts(&module);
        assert!(dts.contains("export class State"));
        assert!(dts.contains("  length: number;"));
        assert!(dts.contains("  readonly ended: boolean;"));
        assert!(dts.contains("export function noInline(func: unknown, flag?: boolean | null): void;"));

        let pyi = emit_pyi(&module);
        assert!(pyi.contains("class State:"));
        assert!(pyi.contains("def length(self) -> float: ..."));
        assert!(pyi.contains("@length.setter"));
        assert!(pyi.contains("def ended(self) -> bool: ..."));
        assert!(!pyi.contains("@ended.setter"));
        assert!(pyi.contains("def no_inline(function: Any, flag: bool | None = None, /) -> None: ..."));
    }

    #[test]
    fn reconciles_runtime_and_public_specs() {
        let runtime = ModuleSchema {
            py_name: Some("_demo"),
            js_name: Some("x2:demo"),
            doc: None,
            functions: vec![&SAMPLE_FN],
            classes: vec![&SAMPLE_CLASS],
        };
        static GOOD: PublicSpec = PublicSpec {
            py_name: Some("_demo"),
            js_name: Some("x2:demo"),
            doc: None,
            aliases: &[],
            classes: &[PublicClass {
                py_name: Some("State"),
                js_name: Some("State"),
                doc: None,
                constructors: &[],
                properties: &[
                    PublicProp {
                        py_name: Some("length"),
                        js_name: Some("length"),
                        doc: None,
                        ts_type: "number",
                        py_type: "float",
                        writable: true,
                    },
                    PublicProp {
                        py_name: Some("ended"),
                        js_name: Some("ended"),
                        doc: None,
                        ts_type: "boolean",
                        py_type: "bool",
                        writable: false,
                    },
                ],
                methods: &[],
            }],
            functions: &[PublicFn {
                py_name: Some("no_inline"),
                js_name: Some("noInline"),
                aliases: &[],
                doc: None,
                params: &[
                    PublicParam {
                        name: "fn",
                        ts_type: "Function",
                        py_type: "Callable[..., Any]",
                        optional: false,
                        py_default: None,
                        variadic: false,
                    },
                    PublicParam {
                        name: "flag",
                        ts_type: "boolean | null",
                        py_type: "bool | None",
                        optional: true,
                        py_default: Some("None"),
                        variadic: false,
                    },
                ],
                ts_ret: "void",
                py_ret: "None",
                static_method: false,
                wrapper_only: false,
            }],
        };
        assert!(reconcile(&runtime, &GOOD, TargetLang::Python).is_clean());
        assert!(reconcile(&runtime, &GOOD, TargetLang::JavaScript).is_clean());

        static BAD: PublicSpec = PublicSpec {
            py_name: Some("_demo"),
            js_name: Some("x2:demo"),
            doc: None,
            aliases: &[],
            classes: &[PublicClass {
                py_name: Some("State"),
                js_name: Some("State"),
                doc: None,
                constructors: &[],
                properties: &[PublicProp {
                    py_name: Some("length"),
                    js_name: Some("length"),
                    doc: None,
                    ts_type: "number",
                    py_type: "float",
                    writable: false,
                }],
                methods: &[],
            }],
            functions: &[PublicFn {
                py_name: Some("ghost"),
                js_name: Some("ghost"),
                aliases: &[],
                doc: None,
                params: &[],
                ts_ret: "void",
                py_ret: "None",
                static_method: false,
                wrapper_only: false,
            }],
        };
        let report = reconcile(&runtime, &BAD, TargetLang::JavaScript);
        assert!(!report.is_clean());
        assert!(report.diffs.contains(&ReconcileDiff::MissingInPublic {
            kind: "function",
            name: "noInline".to_owned(),
        }));
        assert!(report.diffs.contains(&ReconcileDiff::UnsupportedInRuntime {
            kind: "function",
            name: "ghost".to_owned(),
        }));
        assert!(report.diffs.contains(&ReconcileDiff::PropertyWritabilityMismatch {
            name: "State.length".to_owned(),
            runtime_writable: true,
            public_writable: false,
        }));
        assert!(report.diffs.contains(&ReconcileDiff::MissingInPublic {
            kind: "property",
            name: "State.ended".to_owned(),
        }));
    }
}
