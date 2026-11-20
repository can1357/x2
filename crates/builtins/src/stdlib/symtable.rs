//! The native `_symtable` module, as CPython 3.15's `Modules/symtablemodule.c`.
//!
//! `symtable(source, filename, startstr)` runs x2's own parser and symbol-table pass
//! (`frontend::symtable`, whose scopes and flags mirror CPython's `pycore_symtable.h`) and
//! converts the scopes into `symtable entry` objects with CPython's members. Symbol values are
//! `flags | scope << SCOPE_OFF`; `id` is the entry object's identity, where CPython uses the
//! address of the AST node that opened the scope.

use abi::Value;
use frontend::ast::{Ast, Mode};
use frontend::scope::{ScopeId, ScopeKind, SymbolFlags, SymbolScope, SymbolTable};
use objects::string::Str;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, attribute, buffer, bytes, call,
    dict, instance, int, intern, list, string,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};

/// Registry identity of the `symtable entry` type.
pub static ENTRY_TYPE: TypeKey = TypeKey::new("_symtable.symtable entry");

const NAME: usize = 0;
const SYMBOLS: usize = 1;
const CHILDREN: usize = 2;
const TYPE: usize = 3;
const LINENO: usize = 4;
const NESTED: usize = 5;
const VARNAMES: usize = 6;
const ID: usize = 7;
const FIELDS: u16 = 8;

/// CPython's `SCOPE_OFFSET`: where a symbol's resolved scope sits in its flags.
const SCOPE_OFF: i64 = 12;
/// CPython's `SCOPE_MASK`.
const SCOPE_MASK: i64 = 0xf;

const SIGNATURE: Signature = Signature {
    name: "symtable",
    qualified: "symtable",
    params: &["source", "filename", "startstr", "module"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

/// `_symtable` `TYPE_*` value of a scope kind (CPython's `_Py_block_ty`).
const fn block_type(kind: ScopeKind) -> i64 {
    match kind {
        ScopeKind::Function => 0,
        ScopeKind::Class => 1,
        ScopeKind::Module => 2,
        ScopeKind::Annotation => 3,
        ScopeKind::TypeAlias => 4,
        ScopeKind::TypeParameters => 5,
        ScopeKind::TypeVariable => 6,
    }
}

fn field(rt: &Rt, this: Value, index: usize) -> Value {
    rt.fields(this).expect("symtable entry").get(index)
}

fn set_field(rt: &Rt, this: Value, index: usize, value: Value) {
    rt.fields(this)
        .expect("symtable entry")
        .set(rt, index, value);
}

fn get_name(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, NAME))
}

fn get_symbols(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, SYMBOLS))
}

fn get_children(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, CHILDREN))
}

fn get_type(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, TYPE))
}

fn get_lineno(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, LINENO))
}

fn get_nested(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, NESTED))
}

fn get_varnames(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, VARNAMES))
}

fn get_id(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(field(rt, this, ID))
}

/// `ste_repr`: `<symtable entry NAME(ID), line N>`.
fn represent(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let name = Gc::<Str>::downcast(field(rt, this, NAME)).expect("entry name");
    let id = objects::repr::repr(rt, field(rt, this, ID))?;
    let id = Gc::<Str>::downcast(id).expect("repr str");
    let lineno = objects::repr::repr(rt, field(rt, this, LINENO))?;
    let lineno = Gc::<Str>::downcast(lineno).expect("repr str");
    string::from_str(
        rt,
        &format!("<symtable entry {}({}), line {}>", *name, *id, *lineno),
    )
}

static ENTRY_METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(represent)),
    MethodDef::getter("id", get_id).as_member(),
    MethodDef::getter("name", get_name).as_member(),
    MethodDef::getter("symbols", get_symbols).as_member(),
    MethodDef::getter("varnames", get_varnames).as_member(),
    MethodDef::getter("children", get_children).as_member(),
    MethodDef::getter("type", get_type).as_member(),
    MethodDef::getter("lineno", get_lineno).as_member(),
    MethodDef::getter("nested", get_nested).as_member(),
];

fn entry_type(vm: &mut VmThread) -> PyResult<Gc<objects::Type>> {
    if let Some(ty) = vm.registered_type(&ENTRY_TYPE) {
        return Ok(ty);
    }
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name: "symtable entry",
            module: "builtins",
            doc: None,
            layout: instance::layout(FIELDS),
            flags: TypeFlags::NONE,
            methods: ENTRY_METHODS,
        },
        &[],
    )?;
    vm.register_type(&ENTRY_TYPE, ty);
    Ok(ty)
}

/// Builds the entry for scope `id` and, recursively, its children.
fn entry(
    vm: &mut VmThread,
    class: Gc<objects::Type>,
    ast: &Ast,
    table: &SymbolTable,
    id: ScopeId,
) -> PyResult<Value> {
    let scope = &table[id];
    let this = instance::new(&mut vm.rt, class)?;
    let identity = int::from_i128(&mut vm.rt, this.id() as i128)?;
    set_field(&vm.rt, this, ID, identity);
    let name = string::from_str(&mut vm.rt, &ast[scope.name])?;
    set_field(&vm.rt, this, NAME, name);
    let kind = int::from_i64(&mut vm.rt, block_type(scope.kind))?;
    set_field(&vm.rt, this, TYPE, kind);
    let lineno = int::from_i64(&mut vm.rt, i64::from(scope.lineno))?;
    set_field(&vm.rt, this, LINENO, lineno);
    // `ste_nested` is a C int: `nested` reads as 0 or 1, not a bool.
    let nested = int::from_i64(&mut vm.rt, i64::from(scope.nested))?;
    set_field(&vm.rt, this, NESTED, nested);
    let symbols = dict::new(&mut vm.rt)?;
    set_field(&vm.rt, this, SYMBOLS, symbols);
    let symbol_dict = Gc::<dict::Dict>::downcast(symbols).expect("new dict");
    for symbol in scope.symbols() {
        let key = string::from_str(&mut vm.rt, &ast[symbol.name])?;
        let bits = i64::from(symbol.flags.bits()) | (i64::from(symbol.scope as u8) << SCOPE_OFF);
        let value = int::from_i64(&mut vm.rt, bits)?;
        dict::setitem(&mut vm.rt, symbol_dict, key, value)?;
    }
    let varnames = list::from_slice(&mut vm.rt, &[])?;
    set_field(&vm.rt, this, VARNAMES, varnames);
    let varname_list = Gc::<list::List>::downcast(varnames).expect("new list");
    for &name in &scope.varnames {
        let text = string::from_str(&mut vm.rt, &ast[name])?;
        list::append(&mut vm.rt, varname_list, text)?;
    }
    let children = list::from_slice(&mut vm.rt, &[])?;
    set_field(&vm.rt, this, CHILDREN, children);
    let child_list = Gc::<list::List>::downcast(children).expect("new list");
    for &child in &scope.children {
        let value = entry(vm, class, ast, table, child)?;
        list::append(&mut vm.rt, child_list, value)?;
    }
    Ok(this)
}

/// `_Py_SourceAsString(source, "symtable", "string or bytes", ...)`: the UTF-8 bytes of a
/// `str`, or the contents of a bytes-like object.
fn source_bytes(rt: &mut Rt, source: Value) -> PyResult<Vec<u8>> {
    let raw = if let Some(text) = Gc::<Str>::downcast(source) {
        let mut raw = Vec::new();
        for (index, point) in string::code_points(text).enumerate() {
            let Some(ch) = char::from_u32(point) else {
                return Err(crate::io::encode_error(rt, source, index));
            };
            let mut buf = [0; 4];
            raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        }
        raw
    } else if let Some(data) = bytes::as_vec(source) {
        data
    } else if buffer::supports(rt, source)? {
        buffer::to_vec(rt, source)?
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            "symtable() arg 1 must be a string or bytes object",
        ));
    };
    if raw.contains(&0) {
        return Err(rt.raise(
            Exc::SyntaxError,
            "source code string cannot contain null bytes",
        ));
    }
    Ok(raw)
}

/// `PyUnicode_FSDecoder`: a `str`, `bytes` or `os.PathLike` file name as text.
fn filename_text(rt: &mut Rt, filename: Value) -> PyResult<String> {
    let path = if Gc::<Str>::downcast(filename).is_some()
        || rt.has_type_flags(filename, TypeFlags::BYTES_SUBCLASS)
    {
        filename
    } else if let Some(method) =
        objects::slots::lookup_special(rt, filename, objects::Name::Fspath)?
            .filter(|method| !method.is_none())
    {
        let path = call::call(rt, method, &[], Value::NONE)?;
        if Gc::<Str>::downcast(path).is_none()
            && !rt.has_type_flags(path, TypeFlags::BYTES_SUBCLASS)
        {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "expected {}.__fspath__() to return str or bytes, not {}",
                    rt.type_name(filename),
                    rt.type_name(path)
                ),
            ));
        }
        path
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(filename)
            ),
        ));
    };
    let text = if let Some(text) = Gc::<Str>::downcast(path) {
        text.to_string()
    } else {
        let raw = bytes::as_vec(path).expect("bytes contents");
        String::from_utf8_lossy(&raw).into_owned()
    };
    if text.contains('\0') {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(text)
}

/// Byte offset of the start of the line holding byte `at` of `text`, and that line's number.
fn line_of(text: &str, at: usize) -> (usize, usize) {
    let head = text.get(..at.min(text.len())).unwrap_or(text);
    let start = head.rfind('\n').map_or(0, |newline| newline + 1);
    (start, head.matches('\n').count() + 1)
}

/// Raises a future-statement or symbol-table error the way `SET_ERROR_LOCATION` does: a
/// `SyntaxError(msg)` whose location attributes are set afterwards (`args` stays `(msg,)`),
/// with UTF-8 byte offsets and the line read from the file `filename` names.
fn located_error(
    vm: &mut VmThread,
    error: &frontend::SyntaxError,
    text: &str,
    filename: &str,
) -> Raised {
    if !error.kind.is_syntax() {
        return vm::source::raise_unlocated(&mut vm.rt, error);
    }
    let class = vm::source::compile_error_class(error.kind);
    let result = (|| -> PyResult<Raised> {
        let class = vm.rt.ty(class.builtin()).value(&vm.rt);
        let message = string::from_str(&mut vm.rt, &error.message)?;
        let exception = call::call(&mut vm.rt, class, &[message], Value::NONE)?;
        let lo = error.span.lo as usize;
        let hi = (error.span.hi as usize).max(lo);
        let (start, _) = line_of(text, lo);
        let (end_start, end_line) = line_of(text, hi);
        let line = error.line;
        let program = vm::source::program_text(filename, line);
        let values = [
            ("filename", string::from_str(&mut vm.rt, filename)?),
            ("lineno", int::from_i64(&mut vm.rt, i64::from(line))?),
            (
                "offset",
                int::from_i64(&mut vm.rt, (lo - start + 1) as i64)?,
            ),
            ("end_lineno", int::from_i64(&mut vm.rt, end_line as i64)?),
            (
                "end_offset",
                int::from_i64(&mut vm.rt, (hi - end_start + 1) as i64)?,
            ),
        ];
        for (name, value) in values {
            let key = intern::intern_static(&mut vm.rt, name)?;
            attribute::setattr(&mut vm.rt, exception, key, value)?;
        }
        if let Some(program) = program {
            let value = string::from_str(&mut vm.rt, &program)?;
            let key = intern::intern_static(&mut vm.rt, "text")?;
            attribute::setattr(&mut vm.rt, exception, key, value)?;
        }
        Ok(vm.rt.raise_value(exception))
    })();
    result.unwrap_or_else(|raised| raised)
}

fn symtable(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [source, filename, startstr, module] = clinic::bind(rt, &SIGNATURE, args, names)?;
    let filename = filename_text(rt, filename)?;
    let Some(start) = Gc::<Str>::downcast(startstr) else {
        let given = if startstr.is_none() {
            "None".to_owned()
        } else {
            rt.type_name(startstr).to_string()
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!("symtable() argument 3 must be str, not {given}"),
        ));
    };
    let start = start.to_string();
    if start.contains('\0') {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    let raw = source_bytes(rt, source)?;
    let mode = match start.as_str() {
        "exec" => Mode::Module,
        "eval" => Mode::Expression,
        "single" => Mode::Interactive,
        _ => {
            return Err(rt.raise(
                Exc::ValueError,
                "symtable() arg 3 must be 'exec' or 'eval' or 'single'",
            ));
        }
    };
    let module = if module.is_missing() || module.is_none() {
        Value::NONE
    } else if Gc::<Str>::downcast(module).is_some() {
        module
    } else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "symtable() argument 'module' must be str or None, not {}",
                rt.type_name(module)
            ),
        ));
    };
    // SAFETY: builtins native functions run on their enclosing VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let kind = if Gc::<Str>::downcast(source).is_some() {
        frontend::lex::SourceKind::Unicode
    } else {
        frontend::lex::SourceKind::Bytes
    };
    let text = vm::source::decode(vm, &raw, &filename, kind)?;
    let digits = vm.rt.shared().int_max_str_digits;
    let (parsed, warnings) = frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            frontend::parse::parse_with_warnings(&text, mode)
        })
    });
    let parsed = match vm::source::warn_compile(vm, &warnings, &filename, module, false)? {
        Some(error) => Err(error),
        None => parsed,
    };
    let mut ast = match parsed {
        Ok(ast) => ast,
        // Future-statement errors (`not a chance`) come from CPython's `future.c`, located as
        // the symbol table's are.
        Err(error) if !error.source_text => {
            return Err(located_error(vm, &error, &text, &filename));
        }
        Err(error) => {
            let raised = crate::scope::syntax_error_text(&mut vm.rt, error, &text, &filename, mode);
            vm::source::set_syntax_metadata(vm, &text, mode);
            return Err(raised);
        }
    };
    let table = match frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::symtable::build(&mut ast)
    }) {
        Ok(table) => table,
        Err(error) => return Err(located_error(vm, &error, &text, &filename)),
    };
    let class = entry_type(vm)?;
    entry(vm, class, &ast, &table, ScopeId::MODULE)
}

static SYMTABLE: MethodDef = MethodDef::method("symtable", NativeFn::Keywords(symtable)).with_doc(
    "symtable($module, source, filename, startstr, /, *, module=None)\n--\n\nReturn symbol and scope dictionaries used internally by compiler.",
);

/// Creates `_symtable`, the interface `symtable` uses to the compiler's symbol tables.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_symtable")?;
    crate::module::native(&mut vm.rt, module, &SYMTABLE)?;
    let flags = [
        ("USE", SymbolFlags::USE),
        ("DEF_GLOBAL", SymbolFlags::DEF_GLOBAL),
        ("DEF_NONLOCAL", SymbolFlags::DEF_NONLOCAL),
        ("DEF_LOCAL", SymbolFlags::DEF_LOCAL),
        ("DEF_PARAM", SymbolFlags::DEF_PARAM),
        ("DEF_TYPE_PARAM", SymbolFlags::DEF_TYPE_PARAM),
        ("DEF_FREE_CLASS", SymbolFlags::DEF_FREE_CLASS),
        ("DEF_IMPORT", SymbolFlags::DEF_IMPORT),
        ("DEF_BOUND", SymbolFlags::DEF_BOUND),
        ("DEF_ANNOT", SymbolFlags::DEF_ANNOT),
        ("DEF_COMP_ITER", SymbolFlags::DEF_COMP_ITER),
        ("DEF_COMP_CELL", SymbolFlags::DEF_COMP_CELL),
    ];
    let constants = flags
        .into_iter()
        .map(|(name, flag)| (name, i64::from(flag.bits())))
        .chain([
            ("TYPE_FUNCTION", block_type(ScopeKind::Function)),
            ("TYPE_CLASS", block_type(ScopeKind::Class)),
            ("TYPE_MODULE", block_type(ScopeKind::Module)),
            ("TYPE_ANNOTATION", block_type(ScopeKind::Annotation)),
            ("TYPE_TYPE_ALIAS", block_type(ScopeKind::TypeAlias)),
            (
                "TYPE_TYPE_PARAMETERS",
                block_type(ScopeKind::TypeParameters),
            ),
            ("TYPE_TYPE_VARIABLE", block_type(ScopeKind::TypeVariable)),
            ("LOCAL", SymbolScope::Local as i64),
            ("GLOBAL_EXPLICIT", SymbolScope::GlobalExplicit as i64),
            ("GLOBAL_IMPLICIT", SymbolScope::GlobalImplicit as i64),
            ("FREE", SymbolScope::Free as i64),
            ("CELL", SymbolScope::Cell as i64),
            ("SCOPE_OFF", SCOPE_OFF),
            ("SCOPE_MASK", SCOPE_MASK),
        ]);
    for (name, number) in constants {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    Ok(module)
}
