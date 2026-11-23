//! CPython 3.15 AST objects and the frontend arena bridge.
//!
//! Regenerate the oracle-derived schema and exhaustive arena matches with
//! `python3.15 crates/builtins/src/stdlib/ast/generate.py` using CPython 3.15.2.
//! The frontend currently omits type comments and type ignores; parsing sources
//! that request those annotations fails explicitly rather than dropping them.
//! Object compilation also rejects frontend-unrepresentable frozenset constants,
//! surrogate identifiers, negative positions and sign-sensitive complex zeros.
//! Ordinary tuple and signed numeric constants lower to equivalent arena expressions;
//! AST-only copying preserves their original Python values.
//! Source callers decode bytes and normalize newlines before calling `from_text`;
//! this module never interprets encoding cookies in already-decoded text.

use abi::{RootRange, Value};
use frontend::ast::{Ast, Mode};
use objects::{
    BinOp, BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute,
    call, container, dict, instance, int, intern, list, mro, number, repr, string, tuple, typeops,
};
use vm::{StateKey, VmThread};

mod convert;
mod from_python;
mod schema;
mod to_python;
mod validate;
mod validation;

use convert::ToValue;
pub use schema::AST_TYPES;
use schema::{ABSTRACT, NODES};

/// Per-interpreter parsed-tree singleton operators and contexts.
pub static AST_SINGLETONS: StateKey = StateKey::new("_ast.singletons");

struct NodeSpec {
    name: &'static str,
    base: Option<usize>,
    fields: &'static [&'static str],
    attributes: &'static [&'static str],
    field_types: Option<&'static [(&'static str, &'static str)]>,
    defaults: &'static [&'static str],
    doc: Option<&'static str>,
}

/// Options for source parsing into Python AST nodes.
pub struct SourceOptions {
    /// The compiler's parse mode; includes `FunctionType`.
    pub mode: Mode,
    /// CPython minor grammar version, or -1 for the current grammar.
    pub feature_version: isize,
    /// `PyCF_OPTIMIZED_AST` at this optimization level (0, 1 or 2); `None` for a plain AST.
    pub optimize: Option<u8>,
    /// Whether to preserve PEP 484 type comments.
    pub type_comments: bool,
}

/// Initializes the complete `_ast` node class hierarchy, metadata and flags.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_ast")?;
    let cache = dict::new(&mut vm.rt)?;
    vm.set_state(&AST_SINGLETONS, cache);
    for (index, spec) in NODES.iter().enumerate() {
        let mut bases = [vm.rt.ty(BuiltinType::Object)];
        if let Some(base) = spec.base {
            bases[0] = vm
                .registered_type(&AST_TYPES[base])
                .expect("base precedes derived node");
        }
        let mut layout = instance::layout(1);
        layout.dict_field = 0;
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name: spec.name,
                module: "ast",
                doc: spec.doc,
                layout,
                flags: TypeFlags::BASE_TYPE,
                methods: if index == 0 { METHODS } else { &[] },
            },
            &bases,
        )?;
        if index != 0 {
            let name = intern::intern_static(&mut vm.rt, spec.name)?;
            ty.name.set(&vm.rt, ty, name);
        }
        // CPython's generated AST types are user-mutable classes.
        let flags = ty.flags().without(TypeFlags::IMMUTABLE);
        ty.flags.set(if index == 0 {
            flags
        } else {
            flags.union(TypeFlags::HEAP_TYPE)
        });
        vm.register_type(&AST_TYPES[index], ty);
        let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type namespace");
        set_names(&mut vm.rt, namespace, "_fields", spec.fields)?;
        set_names(&mut vm.rt, namespace, "_attributes", spec.attributes)?;
        if spec.base.is_some() {
            set_names(&mut vm.rt, namespace, "__match_args__", spec.fields)?;
        }
        for &name in spec.defaults {
            let key = intern::intern_static(&mut vm.rt, name)?;
            dict::setitem(&mut vm.rt, namespace, key, Value::NONE)?;
        }
        let value = ty.value(&vm.rt);
        crate::module::add(vm, module, spec.name, value)?;
    }
    for (index, spec) in NODES.iter().enumerate() {
        if let Some(fields) = spec.field_types {
            let types = dict::new(&mut vm.rt)?;
            let mapping = Gc::<dict::Dict>::exact(types).expect("new dict");
            for &(name, expression) in fields {
                let value = field_type(vm, expression)?;
                let key = intern::intern_static(&mut vm.rt, name)?;
                dict::setitem(&mut vm.rt, mapping, key, value)?;
            }
            let ty = vm.registered_type(&AST_TYPES[index]).expect("AST class");
            let namespace = Gc::<dict::Dict>::downcast(ty.dict.get()).expect("type namespace");
            for name in ["_field_types", "__annotations__"] {
                let key = intern::intern_static(&mut vm.rt, name)?;
                dict::setitem(&mut vm.rt, namespace, key, types)?;
            }
        }
    }
    crate::module::native(&mut vm.rt, module, &IS_ABSTRACT)?;
    for (name, value) in [
        ("PyCF_ONLY_AST", 0x400),
        ("PyCF_TYPE_COMMENTS", 0x1000),
        ("PyCF_ALLOW_TOP_LEVEL_AWAIT", 0x2000),
        ("PyCF_OPTIMIZED_AST", 0x8400),
    ] {
        crate::module::add(vm, module, name, Value::int(value).expect("compile flag"))?;
    }
    Ok(module)
}

fn set_names(
    rt: &mut Rt,
    namespace: Gc<dict::Dict>,
    name: &'static str,
    names: &'static [&'static str],
) -> PyResult<()> {
    let values = list::from_slice(rt, &[])?;
    let output = Gc::<list::List>::exact(values).expect("list");
    for &name in names {
        let value = intern::intern_static(rt, name)?;
        list::append(rt, output, value)?;
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let values = call::call(rt, tuple_type, &[values], Value::NONE)?;
    let key = intern::intern_static(rt, name)?;
    dict::setitem(rt, namespace, key, values)
}

fn field_type(vm: &mut VmThread, expression: &str) -> PyResult<Value> {
    if let Some((left, right)) = expression.split_once('|') {
        let left = field_type(vm, left)?;
        let right = field_type(vm, right)?;
        return number::binary_op(&mut vm.rt, BinOp::Or, left, right);
    }
    if let Some(inner) = expression
        .strip_prefix("list[")
        .and_then(|value| value.strip_suffix(']'))
    {
        let inner = field_type(vm, inner)?;
        let list = vm.rt.ty(BuiltinType::List).value(&vm.rt);
        return crate::generics::alias(&mut vm.rt, list, inner);
    }
    let builtin = match expression {
        "str" => Some(BuiltinType::Str),
        "int" => Some(BuiltinType::Int),
        "object" => Some(BuiltinType::Object),
        "None" => Some(BuiltinType::NoneType),
        _ => None,
    };
    if let Some(builtin) = builtin {
        return Ok(vm.rt.ty(builtin).value(&vm.rt));
    }
    Ok(node_type(vm, expression).value(&vm.rt))
}

fn node_type(vm: &VmThread, name: &str) -> Gc<Type> {
    let index = NODES
        .iter()
        .position(|spec| spec.name == name)
        .expect("generated AST name");
    vm.registered_type(&AST_TYPES[index])
        .expect("AST initialized")
}

const fn as_vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native AST methods run with the runtime embedded in their VM thread.
    unsafe { VmThread::from_rt(rt) }
}

fn names(rt: &mut Rt, class: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, class, key)
}

fn namespace(rt: &mut Rt, this: Value) -> PyResult<Gc<dict::Dict>> {
    let fields = rt.fields(this).expect("AST instance fields");
    let value = fields.get(0);
    if let Some(dict) = Gc::<dict::Dict>::downcast(value) {
        return Ok(dict);
    }
    let value = dict::new(rt)?;
    fields.set(rt, 0, value);
    Ok(Gc::<dict::Dict>::exact(value).expect("new dict"))
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    instance::new(rt, Gc::<Type>::downcast(class).expect("__new__ class"))
}

fn warn(rt: &mut Rt, message: String) -> PyResult<()> {
    let category = rt.ty(BuiltinType::DeprecationWarning).value(rt);
    crate::stdlib::warnings::warn(as_vm(rt), category, &message, 1)
}

/// `repr(value)` as Rust text, for messages.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = repr::repr(rt, value)?;
    Ok(Gc::<string::Str>::downcast(text).expect("repr").to_string())
}

/// The index of the first entry of `fields` equal to `key` (`PySequence_Contains`'s test).
fn field_index(rt: &mut Rt, fields: Value, count: usize, key: Value) -> PyResult<Option<usize>> {
    for i in 0..count {
        let field = container::getitem(rt, fields, Value::int(i as i64).expect("field index"))?;
        if objects::compare::eq(rt, field, key)? {
            return Ok(Some(i));
        }
    }
    Ok(None)
}

/// `AST.__init__` as CPython 3.15's `ast_type_init`: abstract node classes warn; positional
/// arguments fill `_fields` in order; a keyword names a field (once) or one of
/// `_attributes`, anything else is a `TypeError`; fields left out get their default from
/// `_field_types` (optional: the class's `None`, list: `[]`, `expr_context`: `Load()`), and
/// the others are reported missing, in `_fields` order.
fn initialize(rt: &mut Rt, this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    let class_type = rt.type_of(this);
    let class = class_type.value(rt);
    let vm = as_vm(rt);
    let abstract_class = ABSTRACT.iter().any(|&index| {
        vm.registered_type(&AST_TYPES[index])
            .is_some_and(|ty| ty == class_type)
    });
    if abstract_class {
        let name = typeops::fully_qualified_name(rt, class_type)?;
        warn(
            rt,
            format!(
                "Instantiating abstract AST node class {name} is deprecated. This will become an error in Python 3.20"
            ),
        )?;
    }
    let fields = names(rt, class, "_fields")?;
    let count = container::len(rt, fields)?;
    let keys = Gc::<tuple::Tuple>::downcast(keywords);
    let keyword_count = keys.map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional > count {
        let name = rt.type_name(this).to_string();
        let short = name.rsplit('.').next().unwrap_or(&name);
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{short} constructor takes at most {count} positional argument{}",
                if count == 1 { "" } else { "s" }
            ),
        ));
    }
    // `remaining[i]`: field `i` (the first of equal names) has not been given yet.
    let mut remaining = vec![true; count];
    for (i, &value) in args[..positional].iter().enumerate() {
        let key = container::getitem(rt, fields, Value::int(i as i64).expect("field index"))?;
        let first = field_index(rt, fields, count, key)?.unwrap_or(i);
        remaining[first] = false;
        attribute::setattr(rt, this, key, value)?;
    }
    let mut attributes = None;
    for i in 0..keyword_count {
        let key = tuple::item(keys.expect("keyword tuple"), i);
        if let Some(index) = field_index(rt, fields, count, key)? {
            if !remaining[index] {
                let name = typeops::fully_qualified_name(rt, class_type)?;
                let key = repr_text(rt, key)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name} got multiple values for argument {key}"),
                ));
            }
            remaining[index] = false;
        } else {
            let known = if let Some(known) = attributes {
                known
            } else {
                let known = names(rt, class, "_attributes")?;
                attributes = Some(known);
                known
            };
            if !container::contains(rt, known, key)? {
                let name = typeops::fully_qualified_name(rt, class_type)?;
                let key = repr_text(rt, key)?;
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("{name}.__init__ got an unexpected keyword argument {key}"),
                ));
            }
        }
        attribute::setattr(rt, this, key, args[positional + i])?;
    }
    if !remaining.contains(&true) {
        return Ok(Value::NONE);
    }
    let type_key = intern::intern_static(rt, "_field_types")?;
    let Some(types) = attribute::getattr_opt(rt, class, type_key)? else {
        // A user-defined subclass without `_field_types`: fields left out stay unset.
        return Ok(Value::NONE);
    };
    let mapping = Gc::<dict::Dict>::downcast(types)
        .ok_or_else(|| rt.raise(Exc::TypeError, "_field_types must be a dict"))?;
    let mut missing = Vec::new();
    for (i, _) in remaining.iter().enumerate().filter(|(_, left)| **left) {
        let key = container::getitem(rt, fields, Value::int(i as i64).expect("field index"))?;
        let Some(field_type) = dict::lookup(rt, mapping, key)? else {
            let key = repr_text(rt, key)?;
            let name = typeops::fully_qualified_name(rt, class_type)?;
            return Err(rt.raise(
                Exc::TypeError,
                format!("Field {key} is missing from {name}._field_types"),
            ));
        };
        let vm = as_vm(rt);
        if vm.is_registered_exact(field_type, &crate::generics::UNION) {
            continue;
        }
        if vm.is_registered_exact(field_type, &crate::generics::GENERIC_ALIAS) {
            let value = list::from_slice(&mut vm.rt, &[])?;
            attribute::setattr(&mut vm.rt, this, key, value)?;
        } else if field_type == node_type(vm, "expr_context").value(&vm.rt) {
            let value = singleton(vm, "Load")?;
            attribute::setattr(&mut vm.rt, this, key, value)?;
        } else {
            missing.push(repr_text(rt, key)?);
        }
    }
    if missing.is_empty() {
        return Ok(Value::NONE);
    }
    let total = missing.len();
    let mut list = String::new();
    for (i, name) in missing.iter().enumerate() {
        let left = total - i;
        list.push_str(name);
        list.push_str(match (left, total) {
            (1, _) => "",
            (_, 2) => " and ",
            (2, _) => ", and ",
            _ => ", ",
        });
    }
    let name = typeops::fully_qualified_name(rt, class_type)?;
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "{name}.__init__ missing {total} required positional argument{}: {list}",
            if total == 1 { "" } else { "s" }
        ),
    ))
}

fn singleton(vm: &mut VmThread, name: &'static str) -> PyResult<Value> {
    let cache = Gc::<dict::Dict>::downcast(vm.state(&AST_SINGLETONS)).expect("AST singleton cache");
    let key = intern::intern_static(&mut vm.rt, name)?;
    if let Some(value) = dict::lookup(&mut vm.rt, cache, key)? {
        return Ok(value);
    }
    let ty = node_type(vm, name);
    let value = instance::new(&mut vm.rt, ty)?;
    dict::setitem(&mut vm.rt, cache, key, value)?;
    Ok(value)
}

fn get_dict(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(namespace(rt, this)?.value(rt))
}

fn set_dict(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value.filter(|value| Gc::<dict::Dict>::downcast(*value).is_some()) else {
        return Err(rt.raise(Exc::TypeError, "__dict__ must be set to a dictionary"));
    };
    rt.fields(this)
        .expect("AST instance fields")
        .set(rt, 0, value);
    Ok(())
}

fn append_repr(output: &mut Vec<u32>, value: Value) {
    output.extend(string::code_points(
        Gc::<string::Str>::downcast(value).expect("repr string"),
    ));
}

fn represent_value(rt: &mut Rt, value: Value, depth: usize) -> PyResult<Value> {
    if is_ast(as_vm(rt), value) {
        return represent_depth(rt, value, depth.saturating_sub(1));
    }
    if Gc::<list::List>::downcast(value).is_some() || Gc::<tuple::Tuple>::downcast(value).is_some()
    {
        let count = container::len(rt, value)?;
        if count == 0 {
            return repr::repr(rt, value);
        }
        let is_list = Gc::<list::List>::downcast(value).is_some();
        let mut output = vec![u32::from(if is_list { '[' } else { '(' })];
        for i in 0..count.min(2) {
            if i != 0 {
                output.extend(", ".bytes().map(u32::from));
            }
            let index = if i == 0 { 0 } else { count - 1 };
            let item =
                container::getitem(rt, value, Value::int(index as i64).expect("sequence index"))?;
            let rendered = if is_ast(as_vm(rt), item) {
                represent_depth(rt, item, depth.saturating_sub(1))?
            } else {
                repr::repr(rt, item)?
            };
            append_repr(&mut output, rendered);
            if i == 0 && count > 2 {
                output.extend(", ...".bytes().map(u32::from));
            }
        }
        output.push(u32::from(if is_list { ']' } else { ')' }));
        return string::from_code_points(rt, &output);
    }
    repr::repr(rt, value)
}

fn represent_depth(rt: &mut Rt, this: Value, depth: usize) -> PyResult<Value> {
    let name = rt.type_name(this).to_string();
    if depth == 0 {
        return string::from_str(rt, &format!("{name}(...)"));
    }
    let result = rt.repr_guard(this, |rt| {
        let class = rt.type_of(this).value(rt);
        let fields = names(rt, class, "_fields")?;
        let count = container::len(rt, fields)?;
        let mut output: Vec<u32> = name.chars().map(u32::from).collect();
        output.push(u32::from('('));
        for i in 0..count {
            if i != 0 {
                output.extend(", ".bytes().map(u32::from));
            }
            let field = container::getitem(rt, fields, Value::int(i as i64).expect("field index"))?;
            let value = attribute::getattr(rt, this, field)?;
            let rendered = represent_value(rt, value, depth)?;
            append_repr(&mut output, field);
            output.push(u32::from('='));
            append_repr(&mut output, rendered);
        }
        output.push(u32::from(')'));
        string::from_code_points(rt, &output)
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, &format!("{name}(...)")),
    }
}

fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    represent_depth(rt, this, 3)
}

fn reduce(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mapping = namespace(rt, this)?;
    let class = rt.type_of(this).value(rt);
    let fields = names(rt, class, "_fields")?;
    let count = container::len(rt, fields)?;
    let values = list::from_slice(rt, &[])?;
    let args = Gc::<list::List>::exact(values).expect("list");
    for i in 0..count {
        let key = container::getitem(rt, fields, Value::int(i as i64).expect("field index"))?;
        if dict::lookup(rt, mapping, key)?.is_none() {
            break;
        }
        list::append(rt, args, Value::NONE)?;
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    let args = call::call(rt, tuple_type, &[values], Value::NONE)?;
    let mapping = mapping.value(rt);
    tuple::from_slice(rt, &[class, args, mapping])
}

fn replace(rt: &mut Rt, this: Value, args: &[Value], keywords: Value) -> PyResult<Value> {
    let keyword_count = Gc::<tuple::Tuple>::downcast(keywords).map_or(0, tuple::len);
    if args.len() != keyword_count {
        return Err(rt.raise(
            Exc::TypeError,
            "__replace__() takes no positional arguments",
        ));
    }
    let class = rt.type_of(this).value(rt);
    let fields = names(rt, class, "_fields")?;
    let attributes = names(rt, class, "_attributes")?;
    let payload = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::exact(payload).expect("dict");
    let current = namespace(rt, this)?;
    for sequence in [fields, attributes] {
        let count = container::len(rt, sequence)?;
        for i in 0..count {
            let key = container::getitem(rt, sequence, Value::int(i as i64).expect("field index"))?;
            if let Some(value) = dict::lookup(rt, current, key)? {
                dict::setitem(rt, mapping, key, value)?;
            }
        }
    }
    let keys = Gc::<tuple::Tuple>::downcast(keywords);
    for (i, &value) in args.iter().enumerate() {
        dict::setitem(
            rt,
            mapping,
            tuple::item(keys.expect("keyword tuple"), i),
            value,
        )?;
    }
    call_with_mapping(rt, class, mapping)
}

fn call_with_mapping(rt: &mut Rt, class: Value, mapping: Gc<dict::Dict>) -> PyResult<Value> {
    let count = dict::len(mapping);
    let mut args = vec![Value::NONE; count];
    let mut keys = vec![Value::NONE; count];
    let mut cursor = 0;
    for i in 0..count {
        let (key, value) = dict::next_item(mapping, &mut cursor).expect("dict length");
        args[i] = value;
        keys[i] = key;
    }
    let mut arg_roots = RootRange::new(args.as_ptr(), count);
    let mut key_roots = RootRange::new(keys.as_ptr(), count);
    // SAFETY: fixed-size vectors and root records stay alive until unlinked below.
    unsafe {
        rt.thread_mut().link_roots(&raw mut arg_roots);
        rt.thread_mut().link_roots(&raw mut key_roots);
    }
    let result = (|| {
        let names = tuple::from_slice(rt, &keys)?;
        call::call(rt, class, &args, names)
    })();
    // SAFETY: both records were linked above and no early return bypasses unlinking.
    unsafe {
        rt.thread_mut().unlink_roots(&raw mut key_roots);
        rt.thread_mut().unlink_roots(&raw mut arg_roots);
    }
    result
}

static IS_ABSTRACT: MethodDef = MethodDef::method("_is_abstract", NativeFn::OneArg(is_abstract));

/// `_ast._is_abstract(object)`: whether `object` is one of the abstract node classes.
fn is_abstract(rt: &mut Rt, _: Value, object: Value) -> PyResult<Value> {
    let vm = as_vm(rt);
    let found = ABSTRACT.iter().any(|&index| {
        vm.registered_type(&AST_TYPES[index])
            .is_some_and(|ty| ty.value(&vm.rt) == object)
    });
    Ok(Value::from_bool(found))
}

static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(initialize)),
    MethodDef::getset("__dict__", get_dict, set_dict),
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::method("__reduce__", NativeFn::NoArgs(reduce)),
    MethodDef::method("__replace__", NativeFn::Keywords(replace)),
];

/// Whether an object derives from the registered `ast.AST` base class.
pub fn is_ast(vm: &VmThread, object: Value) -> bool {
    vm.registered_type(&AST_TYPES[0])
        .is_some_and(|base| mro::is_subtype(vm.rt.type_of(object), base))
}

fn ensure(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&AST_TYPES[0]).is_none() {
        init(vm)?;
    }
    Ok(())
}

/// Parses decoded, newline-normalized source with byte-based AST positions.
///
/// The caller must decode bytes through the source codec registry first. Unicode
/// source and this entrypoint ignore encoding cookies rather than decoding twice.
pub fn from_text(
    vm: &mut VmThread,
    source: &str,
    filename: &str,
    options: &SourceOptions,
    module: Value,
) -> PyResult<Value> {
    ensure(vm)?;
    // `ast.parse` issues the tokenizer's and parser's warnings too; escape sequences are
    // `DeprecationWarning`s for a `feature_version` below 3.12.
    let digits = vm.rt.shared().int_max_str_digits;
    let (parsed, warnings) = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            frontend::parse::parse_with_options(source, options.mode, options.type_comments)
        })
    });
    let parsed = match (parsed, vm::source::named_escape_check(vm)) {
        (Ok(_), Some(error)) => Err(error),
        (parsed, _) => parsed,
    };
    let escapes_deprecated = (0..12).contains(&options.feature_version);
    let parsed =
        match vm::source::warn_compile(vm, &warnings, filename, module, escapes_deprecated)? {
            Some(error) => Err(error),
            None => parsed,
        };
    let ast = parsed.map_err(|error| {
        crate::scope::syntax_error_text(&mut vm.rt, error, source, filename, options.mode)
    })?;
    if (0..6).contains(&options.feature_version)
        && frontend::lex::tokenize(source).is_ok_and(|tokens| {
            tokens.iter().any(|token| {
                token.kind == frontend::token::TokenKind::Number
                    && source[token.span.lo as usize..token.span.hi as usize].contains('_')
            })
        })
    {
        return Err(vm.rt.raise(
            Exc::SyntaxError,
            "Underscores in numeric literals are only supported in Python 3.6 and greater",
        ));
    }
    let mut cx = convert::ToPy {
        vm,
        ast: &ast,
        feature_version: options.feature_version,
        optimize: options.optimize,
    };
    ast.root().to_value(&mut cx)
}

/// Validates and copies an AST object, as `compile(..., PyCF_ONLY_AST)` does.
pub fn from_object(
    vm: &mut VmThread,
    object: Value,
    filename: &str,
    options: &SourceOptions,
) -> PyResult<Value> {
    ensure(vm)?;
    let arena = convert::arena(vm, object, options.mode)?;
    let _ = (arena, filename);
    clone_node(vm, object, options.optimize)
}

fn clone_node(vm: &mut VmThread, object: Value, optimize: Option<u8>) -> PyResult<Value> {
    vm.rt.check_native_stack(" while copying an AST")?;
    let index = NODES
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, _)| {
            let base = vm.registered_type(&AST_TYPES[i]).expect("AST class");
            mro::is_subtype(vm.rt.type_of(object), base).then_some(i)
        })
        .expect("validated AST node");
    let spec = &NODES[index];
    if spec.base.is_some_and(|base| {
        matches!(
            NODES[base].name,
            "expr_context" | "operator" | "unaryop" | "boolop" | "cmpop"
        )
    }) {
        return singleton(vm, spec.name);
    }
    if let Some(level) = optimize
        && spec.name == "Name"
    {
        let id = names(&mut vm.rt, object, "id")?;
        let ctx = names(&mut vm.rt, object, "ctx")?;
        if crate::module::name_is(id, "__debug__")
            && mro::is_subtype(vm.rt.type_of(ctx), node_type(vm, "Load"))
        {
            let ty = node_type(vm, "Constant");
            let output = instance::new(&mut vm.rt, ty)?;
            let mapping = namespace(&mut vm.rt, output)?;
            for (name, value) in [
                ("value", Value::from_bool(level == 0)),
                ("kind", Value::NONE),
            ] {
                let key = intern::intern_static(&mut vm.rt, name)?;
                dict::setitem(&mut vm.rt, mapping, key, value)?;
            }
            copy_positions(vm, object, output)?;
            return Ok(output);
        }
    }
    let ty = vm.registered_type(&AST_TYPES[index]).expect("AST class");
    let output = instance::new(&mut vm.rt, ty)?;
    for &name in spec.fields {
        let key = intern::intern_static(&mut vm.rt, name)?;
        if let Some(mut value) = attribute::getattr_opt(&mut vm.rt, object, key)? {
            if is_ast(vm, value) {
                value = clone_node(vm, value, optimize)?;
            } else if let Some(source) = Gc::<list::List>::downcast(value) {
                let copied = list::from_slice(&mut vm.rt, &[])?;
                let target = Gc::<list::List>::exact(copied).expect("new list");
                let count = list::len(source);
                let doc_owner = matches!(
                    spec.name,
                    "Module" | "FunctionDef" | "AsyncFunctionDef" | "ClassDef"
                );
                let skip = if matches!(optimize, Some(2..)) && name == "body" && doc_owner {
                    if let Some(item) = list::item_at(source, 0) {
                        usize::from(is_docstring(vm, item)?)
                    } else {
                        0
                    }
                } else {
                    0
                };
                for i in skip..count {
                    let item = list::item_at(source, i).ok_or_else(|| {
                        vm.rt
                            .raise(Exc::RuntimeError, "AST list changed during conversion")
                    })?;
                    let item = if is_ast(vm, item) {
                        clone_node(vm, item, optimize)?
                    } else {
                        item
                    };
                    list::append(&mut vm.rt, target, item)?;
                }
                if skip == 1 && count == 1 && spec.name != "Module" {
                    let ty = node_type(vm, "Pass");
                    let pass = instance::new(&mut vm.rt, ty)?;
                    let doc = list::item_at(source, 0).ok_or_else(|| {
                        vm.rt
                            .raise(Exc::RuntimeError, "AST list changed during conversion")
                    })?;
                    copy_positions(vm, doc, pass)?;
                    list::append(&mut vm.rt, target, pass)?;
                }
                value = copied;
            }
            let mapping = namespace(&mut vm.rt, output)?;
            dict::setitem(&mut vm.rt, mapping, key, value)?;
        }
    }
    copy_positions(vm, object, output)?;
    Ok(output)
}

fn is_docstring(vm: &mut VmThread, node: Value) -> PyResult<bool> {
    if !mro::is_subtype(vm.rt.type_of(node), node_type(vm, "Expr")) {
        return Ok(false);
    }
    let value = names(&mut vm.rt, node, "value")?;
    if !mro::is_subtype(vm.rt.type_of(value), node_type(vm, "Constant")) {
        return Ok(false);
    }
    let value = names(&mut vm.rt, value, "value")?;
    Ok(Gc::<string::Str>::downcast(value).is_some())
}

fn copy_positions(vm: &mut VmThread, source: Value, target: Value) -> PyResult<()> {
    let class = vm.rt.type_of(source).value(&vm.rt);
    let attributes = names(&mut vm.rt, class, "_attributes")?;
    let count = container::len(&mut vm.rt, attributes)?;
    for i in 0..count {
        let key = container::getitem(
            &mut vm.rt,
            attributes,
            Value::int(i as i64).expect("attribute index"),
        )?;
        if let Some(mut value) = attribute::getattr_opt(&mut vm.rt, source, key)? {
            if value.is_none() && crate::module::name_is(key, "end_lineno") {
                value = names(&mut vm.rt, source, "lineno")?;
            } else if value.is_none() && crate::module::name_is(key, "end_col_offset") {
                value = names(&mut vm.rt, source, "col_offset")?;
            }
            let mapping = namespace(&mut vm.rt, target)?;
            dict::setitem(&mut vm.rt, mapping, key, value)?;
        }
    }
    Ok(())
}

/// Validates an AST and compiles its frontend arena through the ordinary compiler.
pub fn compile_object(
    vm: &mut VmThread,
    object: Value,
    filename: &str,
    mode: Mode,
    options: compiler::Options,
    module: Value,
) -> PyResult<Value> {
    ensure(vm)?;
    let mut ast = convert::arena(vm, object, mode)?;
    // CPython's AST preprocessing warnings come before the symbol table, code generation's
    // after it.
    let mut warnings = compiler::preprocess_warnings(&ast);
    let mut table = None;
    let compiled = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::symtable::build_with_options(
            &mut ast,
            frontend::symtable::SymtableOptions {
                future_annotations: options.future_annotations,
                top_level_await: options.top_level_await,
            },
        )
        .and_then(|symbols| {
            let (code, generated) =
                compiler::compile_with_warnings(&ast, &symbols, filename, options);
            warnings.extend(generated);
            table = Some(symbols);
            code
        })
    });
    let compiled = match vm::source::warn_compile(vm, &warnings, filename, module, false)? {
        Some(error) => Err(error),
        None => compiled,
    };
    let code = compiled.map_err(|error| source_error(&mut vm.rt, error, filename))?;
    let code = vm::code::load_owned(vm, code)?;
    // The converted tree stays with the code for CPython bytecode twins once a consumer asked
    // for it (ADR 0181): an AST object has no source text to recompile.
    if let Some(table) = table
        && vm::code::keeps_sources(vm)
    {
        vm::code::retain(
            code,
            vm::code::Retained::Tree {
                ast: Box::new(ast),
                table: Box::new(table),
                options,
            },
        );
    }
    Ok(code.value(&vm.rt))
}

fn source_error(rt: &mut Rt, error: frontend::SyntaxError, filename: &str) -> objects::Raised {
    if !error.kind.is_syntax() {
        return vm::source::raise_unlocated(rt, &error);
    }
    let kind = vm::source::compile_error_class(error.kind);
    let result = (|| {
        let filename = string::from_str(rt, filename)?;
        let message = string::from_str(rt, &error.message)?;
        let line = int::from_i64(rt, i64::from(error.line))?;
        let details = tuple::from_slice(rt, &[filename, line, Value::NONE, Value::NONE])?;
        let arguments = tuple::from_slice(rt, &[message, details])?;
        Ok(rt.raise(kind, objects::ErrArg::Args(arguments)))
    })();
    result.unwrap_or_else(|raised| raised)
}
