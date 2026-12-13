//! CPython bytecode twins (ADR 0181): `_x2.cpython_code(code)`.
//!
//! A twin is a copy of a function's code object ([`super::new_twin`]) whose attributes report
//! the code object CPython 3.15.2 builds for the same source, emitted by
//! [`compiler::cpython`]. The source is the code's file: it is recompiled with this
//! interpreter's options, and the function's recompiled unit must equal the live code
//! ([`super::to_unit`]), so stale or modified code gets an error rather than bytecode for
//! other code. A name-only replacement twins the original and rebinds the emitted names.
//! Constant folding runs on this runtime's arithmetic ([`RuntimeFold`]).

use core::cmp::Reverse;
use core::fmt::Write as _;
use std::sync::Arc;

use abi::{Op, Value, Wide};
use compiler::cpython::opcode::Opcode;
use compiler::cpython::{self, CodeObject, Const, Fold, UnaryKind, linetable};
use compiler::{CodeUnit, Constant, Int, Location};
use frontend::ast::{Ast, Mode, PyString};
use frontend::lex::SourceKind;
use frontend::scope::{ScopeId, SymbolTable};
use objects::number::{self, BinOp, UnaryOp};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, PyResult, bytes, call, complex, container, int, set, slice};

use super::{Code, StandIn, new_stand_in, new_twin, prepare_tree, to_unit, unit::int_constant};
use crate::registry::StateKey;
use crate::scratch::rooted;
use crate::source;
use crate::state::VmThread;

/// The input of a compilation, kept so the functions it defines can be twinned.
///
/// Code read from a file is recompiled from the file; code compiled from a string or an
/// AST object has no file, so `compile()`, `exec()` and `eval()` keep their input once a
/// consumer asked for it ([`keep_sources`]). All code objects of one compilation share it.
pub enum Retained {
    /// Source text.
    Text {
        /// The decoded text.
        text: Box<str>,
        /// The parse mode (`exec`, `eval` or `single`).
        mode: Mode,
        /// The compiler options of the compilation.
        options: compiler::Options,
    },
    /// An AST object, as converted to x2's arena and analysed for the compilation.
    Tree {
        /// The converted AST.
        ast: Box<Ast>,
        /// Its symbol table.
        table: Box<SymbolTable>,
        /// The compiler options of the compilation.
        options: compiler::Options,
    },
}

/// Whether compilations keep their input (`True` once [`keep_sources`] ran).
static KEEP_SOURCES: StateKey = StateKey::new("code.keep_sources");

/// `_x2.keep_compiled_sources()`: from now on, compilations keep their input ([`retain`]).
///
/// Code compiled from a string or an AST object then has a source [`cpython_code`] can twin
/// its functions from. numba's wheel patch calls it at import: numba compiles functions it
/// generates with `exec()` and `compile()`.
pub fn keep_sources(vm: &mut VmThread) {
    vm.set_state(&KEEP_SOURCES, Value::TRUE);
}

/// Whether compilations keep their input ([`keep_sources`]).
pub fn keeps_sources(vm: &VmThread) -> bool {
    vm.state(&KEEP_SOURCES) == Value::TRUE
}

/// Records that `code` (the module, expression or interactive code a compilation just
/// loaded) was compiled from `input`; its nested code objects share the record as they load.
pub fn retain(code: Gc<Code>, input: Retained) {
    let input = Arc::new(input);
    code.set_retained(&input);
    for &value in code.consts() {
        if let Some(child) = Gc::<Code>::downcast(value) {
            child.set_retained(&input);
        }
    }
}

/// `_x2.cpython_code(code)`: the CPython twin of `code`, made on first request and cached;
/// a twin is its own twin.
///
/// # Errors
/// `NotImplementedError` when no twin can be made: the source file cannot be read or no
/// longer matches the code, the code object was changed beyond name substitutions after
/// compilation, the source of string code was not kept, or the emitter cannot cover it.
pub fn cpython_code(vm: &mut VmThread, code: Gc<Code>) -> PyResult<Gc<Code>> {
    if code.twin_original().is_some() {
        return Ok(code);
    }
    if let Some(twin) = code.cached_twin() {
        return Ok(twin);
    }
    if let Some(source) = code.name_source() {
        return renamed_twin(vm, code, source);
    }
    let emitted = emit(vm, code)?;
    build(vm, &emitted, Some(code), code.filename())
}

/// The text of a `str` (lone surrogates replaced; file and function names).
fn text(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_default(|text| {
        string::code_points(text)
            .map(|point| char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    })
}

/// The CPython code object for `code`, emitted from the input it was compiled from: the
/// kept string or AST ([`retain`]), else its source file, recompiled.
fn emit(vm: &mut VmThread, code: Gc<Code>) -> PyResult<CodeObject> {
    let qualname = text(code.qualname());
    let filename = text(code.filename());
    let unavailable = |vm: &mut VmThread, reason: String| {
        vm.rt.raise(
            Exc::NotImplementedError,
            format!("no CPython bytecode for {qualname}: {reason}"),
        )
    };
    // `to_unit` reads the nested code objects' tables, which load lazily; preparing them
    // also hands them the kept input.
    prepare_tree(vm, code)?;
    let Some(live) = to_unit(vm, code).map(frozensets_sorted) else {
        return Err(unavailable(
            vm,
            "the code object was changed after compilation".into(),
        ));
    };
    let kept = code.retained();
    let parsed: (Ast, SymbolTable);
    let (ast, table, options) = match kept.as_deref() {
        Some(Retained::Tree {
            ast,
            table,
            options,
        }) => (&**ast, &**table, *options),
        Some(Retained::Text {
            text,
            mode,
            options,
        }) => {
            let Some(tree) = analyse(vm, text, *mode, *options) else {
                return Err(unavailable(vm, "its kept source no longer parses".into()));
            };
            parsed = tree;
            (&parsed.0, &parsed.1, *options)
        }
        None => {
            let raw = match std::fs::read(&filename) {
                Ok(raw) => raw,
                Err(_) if filename.starts_with('<') => {
                    return Err(unavailable(
                        vm,
                        format!(
                            "it was compiled from a string ({filename}) while sources were \
                             not kept (`_x2.keep_compiled_sources()`)"
                        ),
                    ));
                }
                Err(error) => {
                    return Err(unavailable(
                        vm,
                        format!("its source file {filename:?} cannot be read: {error}"),
                    ));
                }
            };
            let decoded = source::decode(vm, &raw, &filename, SourceKind::Bytes)?;
            let options = source::compile_options(vm);
            let Some(tree) = analyse(vm, &decoded, Mode::Module, options) else {
                return Err(unavailable(
                    vm,
                    format!("its source file {filename:?} no longer compiles"),
                ));
            };
            parsed = tree;
            (&parsed.0, &parsed.1, options)
        }
    };
    let first_line = code.first_line();
    let budget = vm.rt.native_stack_budget();
    let unit = frontend::stack::with_budget(budget, || {
        compiler::compile_with_options(ast, table, &filename, options).ok()
    });
    let Some(unit) = unit else {
        return Err(unavailable(
            vm,
            format!("its source {filename:?} no longer compiles"),
        ));
    };
    let unit = frozensets_sorted(unit);
    // Which of the units named like the live code it is, in pre-order; identical
    // definitions on one line are interchangeable.
    let mut same = 0;
    let mut ordinal = None;
    let mut pending = vec![&unit];
    while let Some(candidate) = pending.pop() {
        if *candidate.qualname == *qualname && candidate.first_line == first_line {
            if *candidate == live {
                ordinal = Some(same);
                break;
            }
            same += 1;
        }
        pending.extend(candidate.children.iter().rev());
    }
    let Some(ordinal) = ordinal else {
        return Err(unavailable(
            vm,
            format!("its source file {filename:?} changed since it was compiled"),
        ));
    };
    let scope = (0..table.scopes.len())
        .map(|index| ScopeId(index as u32))
        .filter(|&scope| {
            cpython::scope_identity(ast, table, scope)
                .is_some_and(|(name, line)| *name == *qualname && line == first_line)
        })
        .nth(ordinal);
    let Some(scope) = scope else {
        return Err(unavailable(vm, "no scope of its source defines it".into()));
    };
    let emit_options = cpython::Options {
        optimize: u32::from(options.optimize),
        future: code.flags() & cpython::flags::FUTURE_MASK,
    };
    let result = frontend::stack::with_budget(budget, || {
        cpython::emit(
            ast,
            table,
            scope,
            &filename,
            emit_options,
            &mut RuntimeFold { vm: &mut *vm },
        )
    });
    result.map_err(|error| unavailable(vm, error.to_string()))
}

/// The AST and symbol table of `text` parsed in `mode`, as `compiler::compile_source` builds
/// them; `None` on a syntax error.
fn analyse(
    vm: &VmThread,
    text: &str,
    mode: Mode,
    options: compiler::Options,
) -> Option<(Ast, SymbolTable)> {
    let digits = vm.rt.shared().int_max_str_digits;
    frontend::stack::with_budget(vm.rt.native_stack_budget(), || {
        frontend::with_int_max_str_digits(digits, || {
            let mut ast = frontend::parse::parse(text, mode).ok()?;
            let table = frontend::symtable::build_with_options(
                &mut ast,
                frontend::symtable::SymtableOptions {
                    future_annotations: options.future_annotations,
                    top_level_await: options.top_level_await,
                },
            )
            .ok()?;
            Some((ast, table))
        })
    })
}

/// `unit` with the items of every frozenset constant in pool order, in it and its children.
///
/// [`to_unit`] lists a live frozenset's items in iteration order, which follows string hashes
/// (randomized per process), while the compiler lists them in source order; sorted, the two
/// compare equal exactly when the sets are.
fn frozensets_sorted(mut unit: CodeUnit) -> CodeUnit {
    for constant in &mut unit.consts {
        if let Constant::FrozenSet(items) = constant {
            items.sort_unstable();
        }
    }
    unit.children = unit.children.into_iter().map(frozensets_sorted).collect();
    unit
}

/// Twins of `emitted` and its nested code objects over `live` and the nested code objects
/// of `live`, matched by qualified name and first line in order.
///
/// A code object CPython makes and x2 does not (a class body's `__annotate__`) is twinned
/// over a stand-in ([`super::new_stand_in`]): its fields are reported, running it raises
/// `SystemError`.
fn build(
    vm: &mut VmThread,
    emitted: &CodeObject,
    live: Option<Gc<Code>>,
    filename: Value,
) -> PyResult<Gc<Code>> {
    let nested: Vec<Gc<Code>> = live.map_or_default(|live| {
        live.consts()
            .iter()
            .filter_map(|&value| Gc::<Code>::downcast(value))
            .collect()
    });
    let mut used = vec![false; nested.len()];
    rooted(vm, emitted.consts.len() + 20, |vm, roots| {
        roots.set(18 + emitted.consts.len(), filename);
        for (index, constant) in emitted.consts.iter().enumerate() {
            let value = const_value(vm, constant, &mut |vm, child| {
                let matched = nested.iter().enumerate().position(|(at, candidate)| {
                    !used[at]
                        && text(candidate.qualname()) == *child.qualname
                        && candidate.first_line() == child.firstlineno
                });
                let twin = match matched {
                    Some(at) => {
                        used[at] = true;
                        match nested[at].cached_twin() {
                            Some(twin) => twin,
                            None => build(vm, child, Some(nested[at]), filename)?,
                        }
                    }
                    None => build(vm, child, None, filename)?,
                };
                Ok(twin.value(&vm.rt))
            })?;
            roots.set(18 + index, value);
        }
        let rt = &mut vm.rt;
        let names: Vec<&str> = emitted.names.iter().map(|name| &**name).collect();
        let varnames: Vec<&str> = emitted.varnames().collect();
        let freevars: Vec<&str> = emitted.freevars().collect();
        let cellvars: Vec<&str> = emitted.cellvars().collect();
        roots.set(0, int::from_i64(rt, i64::from(emitted.argcount))?);
        roots.set(1, int::from_i64(rt, i64::from(emitted.posonlyargcount))?);
        roots.set(2, int::from_i64(rt, i64::from(emitted.kwonlyargcount))?);
        roots.set(3, int::from_i64(rt, varnames.len() as i64)?);
        roots.set(4, int::from_i64(rt, i64::from(emitted.stacksize))?);
        roots.set(5, int::from_i64(rt, i64::from(emitted.flags))?);
        roots.set(6, bytes::from_bytes(rt, &emitted.code)?);
        let consts = tuple::from_slice(rt, &roots[18..18 + emitted.consts.len()])?;
        roots.set(7, consts);
        roots.set(8, str_tuple(rt, &names)?);
        roots.set(9, str_tuple(rt, &varnames)?);
        roots.set(10, filename);
        roots.set(11, string::from_str(rt, &emitted.name)?);
        roots.set(12, string::from_str(rt, &emitted.qualname)?);
        roots.set(13, int::from_i64(rt, i64::from(emitted.firstlineno))?);
        roots.set(14, bytes::from_bytes(rt, &emitted.linetable)?);
        roots.set(15, bytes::from_bytes(rt, &emitted.exceptiontable)?);
        roots.set(16, str_tuple(rt, &freevars)?);
        roots.set(17, str_tuple(rt, &cellvars)?);
        let mut fields = [Value::NONE; 18];
        fields.copy_from_slice(&roots[..18]);
        let live = if let Some(live) = live {
            live
        } else {
            let held = 19 + emitted.consts.len();
            roots.set(held, tuple::from_slice(&mut vm.rt, &fields)?);
            let spec = StandIn {
                argcount: emitted.argcount,
                posonly: emitted.posonlyargcount,
                kwonly: emitted.kwonlyargcount,
                flags: emitted.flags,
                first_line: i64::from(emitted.firstlineno),
                filename: fields[10],
                name: fields[11],
                qualname: fields[12],
                fields: roots[held],
            };
            new_stand_in(vm, &spec)?
        };
        new_twin(vm, live, &fields)
    })
}

/// The emitted CPython name table, with native `co_names` substitutions applied by name.
fn renamed_twin(vm: &mut VmThread, code: Gc<Code>, source: Gc<Code>) -> PyResult<Gc<Code>> {
    let original = cpython_code(vm, source)?;
    let reported = original.stand_in().expect("twin fields");
    let mut fields = core::array::from_fn(|index| tuple::item(reported, index));
    let names = Gc::<Tuple>::exact(fields[8]).expect("twin name tuple");
    let before = Gc::<Tuple>::exact(source.names()).expect("source names");
    let after = Gc::<Tuple>::exact(code.names()).expect("replacement names");
    let changes = tuple::as_slice(&before)
        .iter()
        .copied()
        .zip(tuple::as_slice(&after).iter().copied())
        .filter(|(old, new)| old != new);
    let len = tuple::len(names);
    rooted(vm, len + 1, |vm, roots| {
        for (index, &name) in tuple::as_slice(&names).iter().enumerate() {
            let text = Gc::<Str>::exact(name).expect("reported name is a string");
            let value = changes
                .clone()
                .find_map(|(old, new)| {
                    let old = Gc::<Str>::exact(old).expect("native name is a string");
                    (old == text || string::code_points(old).eq(string::code_points(text)))
                        .then_some(new)
                })
                .unwrap_or(name);
            roots.set(index, value);
        }
        fields[8] = tuple::from_slice(&mut vm.rt, &roots[..len])?;
        roots.set(len, fields[8]);
        new_twin(vm, code, &fields)
    })
}

/// A tuple of `str`.
fn str_tuple(rt: &mut objects::Rt, names: &[&str]) -> PyResult<Value> {
    rooted(rt, names.len(), |rt, slots| {
        for (index, name) in names.iter().enumerate() {
            slots.set(index, string::from_str(rt, name)?);
        }
        tuple::from_slice(rt, slots)
    })
}

/// The Python value of `constant`; `code` makes the value of a nested code object.
fn const_value(
    vm: &mut VmThread,
    constant: &Const,
    code: &mut dyn FnMut(&mut VmThread, &CodeObject) -> PyResult<Value>,
) -> PyResult<Value> {
    let rt = &mut vm.rt;
    Ok(match constant {
        Const::None => Value::NONE,
        Const::Ellipsis => Value::ELLIPSIS,
        Const::Bool(value) => Value::from_bool(*value),
        Const::Int(Int::Small(value)) => int::from_i64(rt, *value)?,
        Const::Int(Int::Big {
            negative,
            magnitude,
        }) => {
            let mut digits = String::from(if *negative { "-" } else { "" });
            let mut limbs = magnitude.iter().rev();
            if let Some(top) = limbs.next() {
                let _ = write!(digits, "{top:x}");
            }
            for limb in limbs {
                let _ = write!(digits, "{limb:08x}");
            }
            int::from_str_radix(rt, &digits, 16)?
        }
        Const::Float(bits) => Value::from_f64(f64::from_bits(*bits)),
        Const::Complex { real, imag } => {
            complex::new(rt, f64::from_bits(*real), f64::from_bits(*imag))?
        }
        Const::Str(text) => {
            let points: Vec<u32> = text.as_py_str().code_points().collect();
            string::from_code_points(rt, &points)?
        }
        Const::Bytes(data) => bytes::from_bytes(rt, data)?,
        Const::Tuple(items) => items_tuple(vm, items, code)?,
        Const::FrozenSet(items) => {
            let items = items_tuple(vm, items, code)?;
            rooted(vm, 1, |vm, roots| {
                roots.set(0, items);
                let frozenset = vm.rt.ty(BuiltinType::FrozenSet).value(&vm.rt);
                call::call(&mut vm.rt, frozenset, &[roots[0]], Value::NONE)
            })?
        }
        Const::Slice(parts) => rooted(vm, 3, |vm, roots| {
            for (index, part) in parts.iter().enumerate() {
                roots.set(index, const_value(vm, part, code)?);
            }
            slice::new(&mut vm.rt, roots[0], roots[1], roots[2])
        })?,
        Const::Code(nested) => code(vm, nested)?,
    })
}

/// A tuple of the values of `items`.
fn items_tuple(
    vm: &mut VmThread,
    items: &[Const],
    code: &mut dyn FnMut(&mut VmThread, &CodeObject) -> PyResult<Value>,
) -> PyResult<Value> {
    rooted(vm, items.len(), |vm, roots| {
        for (index, item) in items.iter().enumerate() {
            roots.set(index, const_value(vm, item, code)?);
        }
        tuple::from_slice(&mut vm.rt, roots)
    })
}

/// The constant `value` is, by its exact type; `None` for other objects.
fn value_const(vm: &VmThread, value: Value) -> Option<Const> {
    let rt = &vm.rt;
    if value.is_none() {
        return Some(Const::None);
    }
    if value == Value::ELLIPSIS {
        return Some(Const::Ellipsis);
    }
    if value == Value::TRUE || value == Value::FALSE {
        return Some(Const::Bool(value == Value::TRUE));
    }
    if rt.is_exact(value, BuiltinType::Int) {
        return Some(Const::Int(int_constant(value)));
    }
    if rt.is_exact(value, BuiltinType::Float) {
        return Some(Const::Float(value.as_f64().to_bits()));
    }
    if rt.is_exact(value, BuiltinType::Complex) {
        let (real, imag) = complex::parts(rt, value)?;
        return Some(Const::Complex {
            real: real.to_bits(),
            imag: imag.to_bits(),
        });
    }
    if rt.is_exact(value, BuiltinType::Str) {
        let mut text = PyString::new();
        for point in string::code_points(Gc::<Str>::downcast(value)?) {
            text.push_code_point(point);
        }
        return Some(Const::Str(text));
    }
    if rt.is_exact(value, BuiltinType::Bytes) {
        let data = Gc::<bytes::Bytes>::downcast(value)?;
        return Some(Const::Bytes(bytes::as_bytes(&data).into()));
    }
    if rt.is_exact(value, BuiltinType::Tuple) {
        let items = Gc::<Tuple>::downcast(value)?;
        let items = (0..tuple::len(items))
            .map(|index| value_const(vm, tuple::item(items, index)))
            .collect::<Option<_>>()?;
        return Some(Const::Tuple(items));
    }
    if rt.is_exact(value, BuiltinType::FrozenSet) {
        let mut items = Vec::new();
        let mut cursor = 0;
        while let Some((item, _)) = set::next_entry(value, &mut cursor) {
            items.push(value_const(vm, item)?);
        }
        return Some(Const::FrozenSet(items.into()));
    }
    None
}

/// Constant folding with this runtime's arithmetic ([`cpython::Fold`]).
struct RuntimeFold<'a> {
    vm: &'a mut VmThread,
}

impl RuntimeFold<'_> {
    /// Evaluates `operate` over the values of `operands`; `None` when a value cannot be made,
    /// the operation raises (the exception is dropped, as CPython's optimiser does) or the
    /// result is not a constant.
    fn evaluate<const N: usize>(
        &mut self,
        operands: [&Const; N],
        operate: impl FnOnce(&mut VmThread, [Value; N]) -> PyResult<Value>,
    ) -> Option<Const> {
        let result: PyResult<Option<Const>> = rooted(&mut *self.vm, N + 1, |vm, roots| {
            for (index, operand) in operands.iter().enumerate() {
                roots.set(
                    index,
                    const_value(vm, operand, &mut |vm, _| {
                        Err(vm.rt.raise(Exc::TypeError, "code objects do not fold"))
                    })?,
                );
            }
            let mut values = [Value::NONE; N];
            values.copy_from_slice(&roots[..N]);
            let result = operate(vm, values)?;
            roots.set(N, result);
            Ok(value_const(vm, result))
        });
        result.unwrap_or_else(|_| {
            self.vm.rt.take_exception();
            None
        })
    }
}

impl Fold for RuntimeFold<'_> {
    fn binary(&mut self, nb_op: u32, left: &Const, right: &Const) -> Option<Const> {
        // `NB_*` in CPython's `BINARY_OP` argument order (`_opcode.get_nb_ops()`).
        let op = match nb_op {
            0 => BinOp::Add,
            1 => BinOp::And,
            2 => BinOp::FloorDiv,
            3 => BinOp::LShift,
            4 => BinOp::MatMul,
            5 => BinOp::Mul,
            6 => BinOp::Mod,
            7 => BinOp::Or,
            8 => BinOp::Pow,
            9 => BinOp::RShift,
            10 => BinOp::Sub,
            11 => BinOp::TrueDiv,
            12 => BinOp::Xor,
            26 => {
                return self.evaluate([left, right], |vm, [a, b]| {
                    container::getitem(&mut vm.rt, a, b)
                });
            }
            _ => return None,
        };
        self.evaluate([left, right], |vm, [a, b]| match op {
            BinOp::Pow => number::power(&mut vm.rt, a, b, Value::NONE),
            _ => number::binary_op(&mut vm.rt, op, a, b),
        })
    }

    fn unary(&mut self, op: UnaryKind, operand: &Const) -> Option<Const> {
        let op = match op {
            UnaryKind::Negative => UnaryOp::Neg,
            UnaryKind::Invert => UnaryOp::Invert,
            UnaryKind::Positive => UnaryOp::Pos,
        };
        self.evaluate([operand], |vm, [a]| number::unary_op(&mut vm.rt, op, a))
    }
}

/// Cached mapping from x2 word offsets to CPython bytecode offsets for a twin [`Code`]
/// object (ADR 0181): `f_lasti`, `tb_lasti`, `co_branches()` and `sys.monitoring`.
#[derive(Debug)]
pub(crate) struct TwinOffsets {
    /// CPython byte offset (even) for each x2 word offset (`0..code.canon().len()`).
    pc_to_lasti: Box<[u32]>,
    /// `PY_START` byte offset (`RESUME 0`).
    entry: u32,
    /// `f_lasti` of a newly created, unstarted generator/coroutine/async-generator frame.
    created: u32,
    /// Sorted `(x2_pc, cp_resume_offset)` pairs for suspending `YIELD`/`SEND` instructions.
    suspended: Box<[(u32, u32)]>,
    /// CPython's `(source, left, right)` byte-offset branches (`co_branches()`).
    branches: Box<[(u32, u32, u32)]>,
    /// Sorted `(x2_src_pc, cp_branch_index, swapped)` mapping x2 branches to `branches`.
    branch_map: Box<[(u32, usize, bool)]>,
}

/// One decoded CPython 3.15 instruction from a twin's `co_code` and `co_linetable`.
#[derive(Clone, Copy)]
struct CpInst {
    offset: u32,
    next_offset: u32,
    op: Opcode,
    arg: u32,
    pos: [Option<i32>; 4],
}

impl TwinOffsets {
    /// Builds the x2-to-CPython offset map for a twin `code` (a code object whose
    /// `stand_in()` holds the 18 CPython fields and whose `twin_original()` is `Some`).
    pub(crate) fn build(code: &Code) -> Self {
        let Some(fields) = code.stand_in() else {
            return Self::empty(code);
        };
        let bytes_of = |index: usize| {
            Gc::<bytes::Bytes>::downcast(tuple::item(fields, index))
                .map_or_default(|data| bytes::as_bytes(&data).to_vec())
        };
        let bytecode = bytes_of(6);
        let first_line = int::to_i64(tuple::item(fields, 13))
            .and_then(|line| i32::try_from(line).ok())
            .unwrap_or(0);
        let table = bytes_of(14);
        let code_units = bytecode.len() / 2;
        let positions = linetable::positions(&table, first_line, code_units);

        let cp_insts = decode_cpython_instructions(&bytecode, &positions);
        let (entry_resume_idx, entry_resume) = cp_insts
            .iter()
            .enumerate()
            .find(|(_, inst)| inst.op == Opcode::RESUME && inst.arg == 0)
            .or_else(|| cp_insts.first().map(|inst| (0, inst)))
            .map_or((0, 0), |(idx, inst)| (idx, inst.offset));
        let created = if cp_insts
            .first()
            .is_some_and(|inst| inst.op == Opcode::RETURN_GENERATOR)
        {
            cp_insts[0].next_offset
        } else {
            entry_resume
        };

        let (branches, branch_is_for) = extract_cpython_branches(&cp_insts);

        let canon = code.canon();
        let x2_len = canon.len();
        let cp_len = cp_insts.len();
        let mut pc_to_lasti = vec![entry_resume; x2_len];
        let mut suspended = Vec::new();
        let cp_resumes: Vec<(usize, CpInst)> = cp_insts
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, inst)| inst.op == Opcode::RESUME && inst.arg != 0)
            .collect();

        let mut prev_mapped = entry_resume;
        let mut last_cp_idx = entry_resume_idx;
        let mut pc = 0usize;
        while pc < x2_len {
            let Some((core, _wide, prefix)) = Wide::split(&canon[pc..]) else {
                pc_to_lasti[pc] = prev_mapped;
                pc += 1;
                continue;
            };
            let Some(op) = core.op() else {
                pc_to_lasti[pc] = prev_mapped;
                pc += 1;
                continue;
            };
            let len = (prefix + op.words()).max(1).min(x2_len - pc);
            let pc_u32 = pc as u32;
            let loc = code.location(pc_u32);

            let (mapped, chosen_idx) = if matches!(op, Op::ENTER | Op::MAKE_CELL) {
                (entry_resume, entry_resume_idx)
            } else if loc == Location::NONE {
                map_positionless(op, &cp_insts, prev_mapped, last_cp_idx)
            } else {
                map_instruction(
                    op,
                    loc,
                    pc,
                    x2_len,
                    &cp_insts,
                    prev_mapped,
                    last_cp_idx,
                )
            };

            for slot in &mut pc_to_lasti[pc..pc + len] {
                *slot = mapped;
            }
            prev_mapped = mapped;
            last_cp_idx = chosen_idx;

            if matches!(op, Op::YIELD | Op::SEND) && !cp_resumes.is_empty() {
                let best = cp_resumes
                    .iter()
                    .max_by_key(|&&(idx, inst)| {
                        let score = location_score(loc, inst.pos);
                        let dist = proportional_distance(pc, x2_len, idx, cp_len);
                        (score, Reverse(dist))
                    })
                    .map_or(mapped, |&(_, inst)| inst.offset);
                suspended.push((pc_u32, best));
            }

            pc += len;
        }

        // Align x2 branches with CPython's `co_branches()` so monitoring and `co_branches()`
        // always agree on branch sources, targets and left/right polarity.
        let x2_branches = crate::trace::branches(code);
        let mut used = vec![false; branches.len()];
        let mut branch_map = Vec::new();
        for (x2_src, x2_left, x2_right) in x2_branches {
            let Some((core, _wide, prefix)) = canon.get(x2_src as usize..).and_then(Wide::split)
            else {
                continue;
            };
            let Some(x2_op) = core.op() else {
                continue;
            };
            let src_loc = code.location(x2_src);
            if src_loc == Location::NONE {
                continue;
            }
            let want_for = x2_op == Op::ITER_NEXT;
            let best = branches
                .iter()
                .enumerate()
                .filter(|&(i, _)| !used[i] && branch_is_for[i] == want_for)
                .filter_map(|(i, &(cp_src, _, _))| {
                    let cp_idx = cp_index_at(&cp_insts, cp_src)?;
                    let score = location_score(src_loc, cp_insts[cp_idx].pos);
                    if score == 0 {
                        return None;
                    }
                    let dist = proportional_distance(x2_src as usize, x2_len, cp_idx, cp_len);
                    Some((i, score, dist))
                })
                .max_by_key(|&(_, score, dist)| (score, Reverse(dist)));

            if let Some((cp_branch_idx, _, _)) = best {
                used[cp_branch_idx] = true;
                let (cp_src, cp_left, cp_right) = branches[cp_branch_idx];
                let left_loc = code.location(x2_left);
                let right_loc = code.location(x2_right);
                let cp_left_pos = cp_at(&cp_insts, cp_left).map_or([None; 4], |inst| inst.pos);
                let cp_right_pos = cp_at(&cp_insts, cp_right).map_or([None; 4], |inst| inst.pos);
                let direct =
                    location_score(left_loc, cp_left_pos) + location_score(right_loc, cp_right_pos);
                let flipped =
                    location_score(left_loc, cp_right_pos) + location_score(right_loc, cp_left_pos);
                let swapped = flipped > direct;
                branch_map.push((x2_src, cp_branch_idx, swapped));
                let len = (prefix + x2_op.words()).max(1).min(x2_len - x2_src as usize);
                for slot in &mut pc_to_lasti[x2_src as usize..x2_src as usize + len] {
                    *slot = cp_src;
                }
            }
        }
        branch_map.sort_unstable_by_key(|&(src, _, _)| src);

        Self {
            pc_to_lasti: pc_to_lasti.into_boxed_slice(),
            entry: entry_resume,
            created,
            suspended: suspended.into_boxed_slice(),
            branches: branches.into_boxed_slice(),
            branch_map: branch_map.into_boxed_slice(),
        }
    }

    fn empty(code: &Code) -> Self {
        let pc_to_lasti = (0..code.canon().len())
            .map(|pc| (pc as u32).saturating_mul(2))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            pc_to_lasti,
            entry: 0,
            created: 0,
            suspended: Box::new([]),
            branches: Box::new([]),
            branch_map: Box::new([]),
        }
    }

    /// CPython byte offset for x2 word offset `pc`.
    #[inline]
    pub(crate) fn lasti(&self, pc: u32) -> u32 {
        self.pc_to_lasti
            .get(pc as usize)
            .copied()
            .unwrap_or(self.entry)
    }

    /// CPython `PY_START` byte offset (`RESUME 0`).
    #[inline]
    pub(crate) const fn entry_lasti(&self) -> u32 {
        self.entry
    }

    /// CPython byte offset for a newly created, unstarted generator/coroutine frame.
    #[inline]
    pub(crate) const fn created_lasti(&self) -> u32 {
        self.created
    }

    /// CPython byte offset (`RESUME` after `YIELD_VALUE`) for a suspended `YIELD`/`SEND`.
    pub(crate) fn suspended_lasti(&self, pc: u32) -> u32 {
        match self.suspended.binary_search_by_key(&pc, |&(x2_pc, _)| x2_pc) {
            Ok(index) => self.suspended[index].1,
            Err(_) => self.lasti(pc),
        }
    }

    /// CPython's `(source, left, right)` byte-offset branches (`co_branches()`).
    #[inline]
    pub(crate) fn branches(&self) -> &[(u32, u32, u32)] {
        &self.branches
    }

    /// Maps an x2 branch event at `x2_src` (`x2_is_left` = took x2's left edge) to CPython's
    /// `(cp_is_left, cp_destination_byte_offset)`, or `None` if no CPython branch matches.
    pub(crate) fn branch_event(&self, x2_src: u32, x2_is_left: bool) -> Option<(bool, u32)> {
        let index = self
            .branch_map
            .binary_search_by_key(&x2_src, |&(src, _, _)| src)
            .ok()?;
        let (_, cp_index, swapped) = self.branch_map[index];
        let (_, cp_left, cp_right) = self.branches[cp_index];
        let cp_is_left = x2_is_left ^ swapped;
        let cp_dst = if cp_is_left { cp_left } else { cp_right };
        Some((cp_is_left, cp_dst))
    }
}

/// Decodes CPython 3.15 instructions from `co_code`, collapsing `EXTENDED_ARG` prefixes and
/// skipping inline `CACHE` words.
fn decode_cpython_instructions(bytecode: &[u8], positions: &[[Option<i32>; 4]]) -> Vec<CpInst> {
    let code_units = bytecode.len() / 2;
    let mut out = Vec::new();
    let mut unit = 0usize;
    let mut ext = 0u32;
    while unit < code_units {
        let op = Opcode(u16::from(bytecode[unit * 2]));
        let arg = (ext << 8) | u32::from(bytecode[unit * 2 + 1]);
        if op == Opcode::EXTENDED_ARG {
            ext = arg;
            unit += 1;
            continue;
        }
        ext = 0;
        let caches = if op.is_valid() {
            usize::from(op.caches())
        } else {
            0
        };
        let next_unit = (unit + 1 + caches).min(code_units);
        let pos = positions.get(unit).copied().unwrap_or([None; 4]);
        out.push(CpInst {
            offset: (unit * 2) as u32,
            next_offset: (next_unit * 2) as u32,
            op,
            arg,
            pos,
        });
        unit = next_unit;
    }
    out
}

fn cp_index_at(cp_insts: &[CpInst], offset: u32) -> Option<usize> {
    cp_insts
        .binary_search_by_key(&offset, |inst| inst.offset)
        .ok()
}

fn cp_at(cp_insts: &[CpInst], offset: u32) -> Option<&CpInst> {
    cp_index_at(cp_insts, offset).map(|i| &cp_insts[i])
}

/// Extracts CPython 3.15's `co_branches()` triples `(source, left, right)` in byte offsets,
/// skipping `NOT_TAKEN` on fall-through and `END_FOR`/`POP_ITER` on `FOR_ITER` exit.
fn extract_cpython_branches(cp_insts: &[CpInst]) -> (Vec<(u32, u32, u32)>, Vec<bool>) {
    let mut branches = Vec::new();
    let mut is_for = Vec::new();
    for inst in cp_insts {
        if !matches!(
            inst.op,
            Opcode::POP_JUMP_IF_FALSE
                | Opcode::POP_JUMP_IF_TRUE
                | Opcode::POP_JUMP_IF_NONE
                | Opcode::POP_JUMP_IF_NOT_NONE
                | Opcode::FOR_ITER
        ) {
            continue;
        }
        let src = inst.offset;
        let mut left = inst.next_offset;
        if let Some(next) = cp_at(cp_insts, left)
            && next.op == Opcode::NOT_TAKEN
        {
            left = next.next_offset;
        }
        let mut right = inst.next_offset.saturating_add(inst.arg.saturating_mul(2));
        if inst.op == Opcode::FOR_ITER {
            if let Some(end_for) = cp_at(cp_insts, right)
                && end_for.op == Opcode::END_FOR
            {
                right = end_for.next_offset;
            }
            if let Some(pop_iter) = cp_at(cp_insts, right)
                && pop_iter.op == Opcode::POP_ITER
            {
                right = pop_iter.next_offset;
            }
        }
        branches.push((src, left, right));
        is_for.push(inst.op == Opcode::FOR_ITER);
    }
    (branches, is_for)
}

fn location_score(loc: Location, cp: [Option<i32>; 4]) -> u8 {
    if loc == Location::NONE {
        return 0;
    }
    let line = i32::try_from(loc.line).ok();
    let end_line = i32::try_from(loc.end_line).ok();
    let col = i32::try_from(loc.col).ok();
    let end_col = i32::try_from(loc.end_col).ok();
    if cp[0] != line {
        return 0;
    }
    if cp[1] == end_line && cp[2] == col && cp[3] == end_col {
        return 3;
    }
    if cp[2] == col || (cp[1] == end_line && cp[2].is_some() && cp[2] <= col && cp[3] >= end_col) {
        return 2;
    }
    1
}

fn proportional_distance(x2_pc: usize, x2_len: usize, cp_idx: usize, cp_len: usize) -> usize {
    if x2_len == 0 || cp_len == 0 {
        return 0;
    }
    let lhs = (x2_pc as u128) * (cp_len as u128);
    let rhs = (cp_idx as u128) * (x2_len as u128);
    lhs.abs_diff(rhs) as usize
}

fn map_positionless(
    op: Op,
    cp_insts: &[CpInst],
    prev_mapped: u32,
    last_cp_idx: usize,
) -> (u32, usize) {
    if matches!(op, Op::RETURN | Op::RETURN_NONE)
        && let Some((idx, inst)) = cp_insts
            .iter()
            .enumerate()
            .rev()
            .find(|(_, inst)| inst.op == Opcode::RETURN_VALUE)
    {
        return (inst.offset, idx);
    }
    if op == Op::RERAISE
        && let Some((idx, inst)) = cp_insts
            .iter()
            .enumerate()
            .rev()
            .find(|(_, inst)| inst.op == Opcode::RERAISE && inst.pos[0].is_none())
    {
        return (inst.offset, idx);
    }
    (prev_mapped, last_cp_idx)
}

fn map_instruction(
    op: Op,
    loc: Location,
    pc: usize,
    x2_len: usize,
    cp_insts: &[CpInst],
    prev_mapped: u32,
    last_cp_idx: usize,
) -> (u32, usize) {
    let cp_len = cp_insts.len();
    let best = cp_insts
        .iter()
        .enumerate()
        .filter_map(|(idx, inst)| {
            let loc_s = location_score(loc, inst.pos);
            if loc_s == 0 {
                return None;
            }
            let op_s = opcode_affinity(op, inst.op, inst.arg);
            let monotonic = u8::from(idx >= last_cp_idx);
            let dist = proportional_distance(pc, x2_len, idx, cp_len);
            Some((idx, inst.offset, loc_s, op_s, monotonic, dist))
        })
        .max_by_key(|&(_, _, loc_s, op_s, monotonic, dist)| {
            (loc_s, op_s, monotonic, Reverse(dist))
        });
    match best {
        Some((idx, offset, _, _, _, _)) => (offset, idx),
        None => (prev_mapped, last_cp_idx),
    }
}

fn opcode_affinity(x2_op: Op, cp_op: Opcode, cp_arg: u32) -> u8 {
    let matched = match x2_op {
        Op::CALL | Op::CALL_KW | Op::CALL_METHOD | Op::CALL_EX => {
            matches!(cp_op, Opcode::CALL | Opcode::CALL_KW | Opcode::CALL_FUNCTION_EX)
        }
        Op::YIELD => cp_op == Opcode::YIELD_VALUE,
        Op::SEND => matches!(cp_op, Opcode::SEND | Opcode::YIELD_VALUE),
        Op::RESUME => cp_op == Opcode::RESUME && cp_arg != 0,
        Op::ENTER | Op::MAKE_CELL => cp_op == Opcode::RESUME && cp_arg == 0,
        Op::RETURN | Op::RETURN_NONE => cp_op == Opcode::RETURN_VALUE,
        Op::RAISE => cp_op == Opcode::RAISE_VARARGS,
        Op::RERAISE => cp_op == Opcode::RERAISE,
        Op::ITER_NEXT => cp_op == Opcode::FOR_ITER,
        Op::BR_TRUE | Op::BR_FALSE | Op::BR_CMP_VV | Op::BR_CMP_VK => matches!(
            cp_op,
            Opcode::POP_JUMP_IF_FALSE
                | Opcode::POP_JUMP_IF_TRUE
                | Opcode::POP_JUMP_IF_NONE
                | Opcode::POP_JUMP_IF_NOT_NONE
        ),
        Op::JMP => matches!(
            cp_op,
            Opcode::JUMP_FORWARD | Opcode::JUMP_BACKWARD | Opcode::JUMP_BACKWARD_NO_INTERRUPT
        ),
        Op::LOAD_ATTR | Op::LOAD_METHOD | Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD => {
            matches!(cp_op, Opcode::LOAD_ATTR | Opcode::LOAD_SUPER_ATTR)
        }
        Op::STORE_ATTR => cp_op == Opcode::STORE_ATTR,
        Op::DELETE_ATTR => cp_op == Opcode::DELETE_ATTR,
        Op::GET_ITEM | Op::GET_ITEM_K => {
            matches!(cp_op, Opcode::BINARY_OP | Opcode::BINARY_SLICE)
        }
        Op::SET_ITEM | Op::SET_ITEM_K => {
            matches!(cp_op, Opcode::STORE_SUBSCR | Opcode::STORE_SLICE)
        }
        Op::DEL_ITEM => cp_op == Opcode::DELETE_SUBSCR,
        Op::ADDVV
        | Op::SUBVV
        | Op::MULVV
        | Op::MATMULVV
        | Op::TRUEDIVVV
        | Op::FLOORDIVVV
        | Op::MODVV
        | Op::POWVV
        | Op::LSHIFTVV
        | Op::RSHIFTVV
        | Op::ANDVV
        | Op::XORVV
        | Op::ORVV
        | Op::ADDVK
        | Op::SUBVK
        | Op::MULVK
        | Op::MATMULVK
        | Op::TRUEDIVVK
        | Op::FLOORDIVVK
        | Op::MODVK
        | Op::POWVK
        | Op::LSHIFTVK
        | Op::RSHIFTVK
        | Op::ANDVK
        | Op::XORVK
        | Op::ORVK
        | Op::ADDKV
        | Op::SUBKV
        | Op::MULKV
        | Op::MATMULKV
        | Op::TRUEDIVKV
        | Op::FLOORDIVKV
        | Op::MODKV
        | Op::POWKV
        | Op::LSHIFTKV
        | Op::RSHIFTKV
        | Op::ANDKV
        | Op::XORKV
        | Op::ORKV
        | Op::IADDVV
        | Op::ISUBVV
        | Op::IMULVV
        | Op::IMATMULVV
        | Op::ITRUEDIVVV
        | Op::IFLOORDIVVV
        | Op::IMODVV
        | Op::IPOWVV
        | Op::ILSHIFTVV
        | Op::IRSHIFTVV
        | Op::IANDVV
        | Op::IXORVV
        | Op::IORVV
        | Op::IADDVK
        | Op::ISUBVK
        | Op::IMULVK
        | Op::IMATMULVK
        | Op::ITRUEDIVVK
        | Op::IFLOORDIVVK
        | Op::IMODVK
        | Op::IPOWVK
        | Op::ILSHIFTVK
        | Op::IRSHIFTVK
        | Op::IANDVK
        | Op::IXORVK
        | Op::IORVK => cp_op == Opcode::BINARY_OP,
        Op::CMP_EQ | Op::CMP_NE | Op::CMP_LT | Op::CMP_LE | Op::CMP_GT | Op::CMP_GE | Op::CMP_K => {
            cp_op == Opcode::COMPARE_OP
        }
        Op::CMP_IS | Op::CMP_IS_NOT => cp_op == Opcode::IS_OP,
        Op::CMP_IN | Op::CMP_NOT_IN => cp_op == Opcode::CONTAINS_OP,
        Op::NEG => cp_op == Opcode::UNARY_NEGATIVE,
        Op::NOT => cp_op == Opcode::UNARY_NOT,
        Op::INVERT => cp_op == Opcode::UNARY_INVERT,
        Op::BOOL => cp_op == Opcode::TO_BOOL,
        Op::GET_ITER => cp_op == Opcode::GET_ITER,
        Op::GET_AITER => cp_op == Opcode::GET_AITER,
        Op::AITER_NEXT => cp_op == Opcode::GET_ANEXT,
        Op::GET_AWAITABLE => cp_op == Opcode::GET_AWAITABLE,
        Op::EXC_MATCH => cp_op == Opcode::CHECK_EXC_MATCH,
        Op::EXC_GROUP_SPLIT => cp_op == Opcode::CHECK_EG_MATCH,
        Op::LOAD_GLOBAL => cp_op == Opcode::LOAD_GLOBAL,
        Op::STORE_GLOBAL => cp_op == Opcode::STORE_GLOBAL,
        Op::DELETE_GLOBAL => cp_op == Opcode::DELETE_GLOBAL,
        Op::LOAD_NAME => cp_op == Opcode::LOAD_NAME,
        Op::STORE_NAME => cp_op == Opcode::STORE_NAME,
        Op::DELETE_NAME => cp_op == Opcode::DELETE_NAME,
        Op::LOAD_LOCAL => matches!(
            cp_op,
            Opcode::LOAD_FAST
                | Opcode::LOAD_FAST_BORROW
                | Opcode::LOAD_FAST_CHECK
                | Opcode::LOAD_FAST_LOAD_FAST
                | Opcode::LOAD_FAST_BORROW_LOAD_FAST_BORROW
                | Opcode::LOAD_FAST_AND_CLEAR
        ),
        Op::DELETE_LOCAL => cp_op == Opcode::DELETE_FAST,
        Op::LOAD_CELL => cp_op == Opcode::LOAD_DEREF,
        Op::STORE_CELL => cp_op == Opcode::STORE_DEREF,
        Op::DELETE_CELL => cp_op == Opcode::DELETE_DEREF,
        Op::LOAD_CONST
        | Op::LOAD_SMALLINT
        | Op::LOAD_NONE
        | Op::LOAD_BOOL
        | Op::LOAD_COMMON_CONST => matches!(
            cp_op,
            Opcode::LOAD_CONST | Opcode::LOAD_SMALL_INT | Opcode::LOAD_COMMON_CONSTANT
        ),
        Op::BUILD_LIST => cp_op == Opcode::BUILD_LIST,
        Op::BUILD_TUPLE => cp_op == Opcode::BUILD_TUPLE,
        Op::BUILD_SET => cp_op == Opcode::BUILD_SET,
        Op::BUILD_DICT | Op::BUILD_DICT_SHAPE => cp_op == Opcode::BUILD_MAP,
        Op::BUILD_STR => cp_op == Opcode::BUILD_STRING,
        Op::BUILD_SLICE => cp_op == Opcode::BUILD_SLICE,
        Op::UNPACK => cp_op == Opcode::UNPACK_SEQUENCE,
        Op::UNPACK_EX => cp_op == Opcode::UNPACK_EX,
        Op::IMPORT_NAME => cp_op == Opcode::IMPORT_NAME,
        Op::IMPORT_FROM => cp_op == Opcode::IMPORT_FROM,
        Op::MAKE_FUNCTION => cp_op == Opcode::MAKE_FUNCTION,
        Op::MOVE => {
            if matches!(
                cp_op,
                Opcode::STORE_FAST | Opcode::STORE_FAST_LOAD_FAST | Opcode::STORE_FAST_STORE_FAST
            ) {
                return 2;
            }
            false
        }
        _ => false,
    };
    if matched {
        3
    } else if matches!(
        cp_op,
        Opcode::NOT_TAKEN | Opcode::NOP | Opcode::CACHE | Opcode::RESUME | Opcode::EXTENDED_ARG
    ) {
        0
    } else {
        1
    }
}
