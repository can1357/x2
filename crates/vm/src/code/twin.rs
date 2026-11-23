//! CPython bytecode twins (ADR 0181): `_x2.cpython_code(code)`.
//!
//! A twin is a copy of a function's code object ([`super::new_twin`]) whose attributes report
//! the code object CPython 3.15.2 builds for the same source, emitted by
//! [`compiler::cpython`]. The source is the code's file: it is recompiled with this
//! interpreter's options, and the function's recompiled unit must equal the live code
//! ([`super::to_unit`]), so stale or modified code gets an error rather than bytecode for
//! other code. A name-only replacement twins the original and rebinds the emitted names.
//! Constant folding runs on this runtime's arithmetic ([`RuntimeFold`]).

use core::fmt::Write as _;
use std::sync::Arc;

use abi::Value;
use compiler::cpython::{self, CodeObject, Const, Fold, UnaryKind};
use compiler::{CodeUnit, Constant, Int};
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
