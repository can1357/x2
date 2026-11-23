//! A code object turned back into the [`CodeUnit`] it is equivalent to (`marshal`, ADR 0079).
//!
//! Every table a [`Code`] holds is the unit's own (canonical words, slot names, cells, site
//! descriptors, exception, position and loop tables, live tops), so they are copied back.
//! Only the constants need reconstruction: `K` holds materialised values. Their pool entries
//! are rebuilt in place, at the same indices the instructions name:
//!
//! - entries whose value alone is ambiguous get their kind from their users: the `C` operand
//!   of `MAKE_FUNCTION` is a [`Constant::Function`] (a private immediate int), the `X` word
//!   of `MATCH_CLASS` a [`Constant::ClassPattern`], that of `BUILD_TEMPLATE` a
//!   [`Constant::Template`], that of `JS_BUILD_OBJECT` a [`Constant::JsShape`], and a call
//!   site's keyword names a [`Constant::KwNames`];
//! - every other entry is a [`Constant`] by its exact type; a tuple, frozenset or slice
//!   names the earlier entries holding its items (by identity, as [`super::load`] built it
//!   from them), a nested code object becomes a child unit, and an intrinsic's object
//!   becomes its [`Constant::Intrinsic`].
//!
//! A value no [`Constant`] can hold (an object `code.replace(co_consts=...)` put there, or a
//! container whose items are not earlier entries) makes the code unrepresentable.

use abi::{Op, Value, Wide};
use compiler::cache::INTRINSICS;
use compiler::{
    CallSite, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant, Int, NameIdx, Sites,
};
use frontend::ast::PyString;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, bytes, complex, dict, int, set, slice};

use super::{Code, NO_DOCSTRING, NO_KWNAMES, class_pattern, function_spec};
use crate::state::VmThread;

/// What the users of a constant make of it, when its value alone does not tell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// An ordinary value, classified by its type.
    Value,
    /// A `MAKE_FUNCTION` spec.
    Function,
    /// A call site's keyword names.
    KwNames,
    /// A `MATCH_CLASS` spec.
    ClassPattern,
    /// A `JS_BUILD_OBJECT`'s ordered property names.
    JsShape,
    /// A `BUILD_TEMPLATE`'s string parts.
    Template,
}

/// The unit `code` was loaded from, or an equivalent one (same words, tables and constant
/// values); `None` when a constant has no [`Constant`] form (see the module docs).
///
/// Nothing is allocated on the heap, so no collection moves or frees what is read.
pub fn to_unit(vm: &VmThread, code: Gc<Code>) -> Option<CodeUnit> {
    let consts = code.consts();
    let roles = roles(code)?;
    let names_tuple = Gc::<Tuple>::exact(code.names())?;
    let names = (0..tuple::len(names_tuple))
        .map(|index| Gc::<Str>::downcast(tuple::item(names_tuple, index)).map(text))
        .collect::<Option<Vec<_>>>()?;
    let mut builder = Builder {
        vm,
        consts,
        roles: &roles,
        names_tuple,
        names,
        children: Vec::new(),
    };
    let pool = (0..consts.len())
        .map(|index| builder.constant(index))
        .collect::<Option<Vec<_>>>()?;
    let Builder {
        names, children, ..
    } = builder;
    Some(CodeUnit {
        name: text(Gc::<Str>::downcast(code.name())?).into(),
        qualname: text(Gc::<Str>::downcast(code.qualname())?).into(),
        filename: text(Gc::<Str>::downcast(code.filename())?).into(),
        first_line: code.first_line(),
        flags: CodeFlags::from_bits_retain(code.flags()),
        argcount: code.argcount.get(),
        posonly: code.posonly.get(),
        kwonly: code.kwonly.get(),
        nlocals: code.nlocals.get(),
        framesize: code.framesize.get(),
        code: code.canon().to_vec(),
        consts: pool,
        children,
        names: names.into_iter().map(String::into_boxed_str).collect(),
        slot_names: code.slot_names().to_vec(),
        cells: code.cells().to_vec(),
        sites: Sites {
            attr: code.block_table(&code.attr_names).to_vec(),
            global: code.block_table(&code.global_names).to_vec(),
            call: code
                .block_table(&code.call_kwnames)
                .iter()
                .map(|&index| CallSite {
                    kwnames: (index != NO_KWNAMES).then(|| ConstIdx::new(index)),
                })
                .collect(),
            item: code.item_count.get(),
            iter: code.block_table(&code.iter_kinds).to_vec(),
        },
        exceptions: code.exceptions().to_vec(),
        positions: code.positions().into_owned(),
        loops: code.loops().to_vec(),
        docstring: (code.docstring_index() != NO_DOCSTRING)
            .then(|| ConstIdx::new(code.docstring_index())),
        live_tops: if code.narrow_tops() {
            code.block_table(&code.live_tops_narrow)
                .iter()
                .map(|&top| u16::from(top))
                .collect()
        } else {
            code.block_table(code.live_tops_wide()).to_vec()
        },
    })
}

/// The [`Role`] of every constant of `code`; `None` when an operand is out of range.
fn roles(code: Gc<Code>) -> Option<Vec<Role>> {
    let mut roles = vec![Role::Value; code.consts().len()];
    for &index in code.block_table(&code.call_kwnames) {
        if index != NO_KWNAMES {
            *roles.get_mut(index as usize)? = Role::KwNames;
        }
    }
    let words = code.canon();
    let mut pc = 0;
    while pc < words.len() {
        let first = words[pc];
        let (op, c) = if first.op() == Some(Op::WIDE) {
            pc += 1;
            let wide = Wide::new(first, *words.get(pc)?);
            (wide.core().op()?, wide.c())
        } else {
            (first.op()?, first.c())
        };
        let x = words.get(pc + 1).map(|word| word.bits() as usize);
        let used = match op {
            Op::MAKE_FUNCTION => Some((c, Role::Function)),
            Op::MATCH_CLASS => Some((x?, Role::ClassPattern)),
            Op::BUILD_TEMPLATE => Some((x?, Role::Template)),
            Op::JS_BUILD_OBJECT => Some((x?, Role::JsShape)),
            _ => None,
        };
        if let Some((index, role)) = used {
            *roles.get_mut(index)? = role;
        }
        pc += op.words();
    }
    Some(roles)
}

/// Reconstruction state of one unit's constant pool.
struct Builder<'a> {
    vm: &'a VmThread,
    /// The code's `K`.
    consts: &'a [Value],
    /// The role of each entry of `consts`.
    roles: &'a [Role],
    /// The code's names tuple, indexed like `names`.
    names_tuple: Gc<Tuple>,
    /// The unit's names: the code's, then any a keyword-name constant adds.
    names: Vec<String>,
    /// Child units, in the order of their `Code` entries.
    children: Vec<CodeUnit>,
}

impl Builder<'_> {
    /// Pool entry `index`.
    fn constant(&mut self, index: usize) -> Option<Constant> {
        let value = self.consts[index];
        match self.roles[index] {
            Role::Function => value
                .is_int()
                .then(|| Constant::Function(function_spec(value))),
            Role::KwNames => Some(Constant::KwNames(self.name_tuple(value)?)),
            Role::JsShape => {
                if !self.vm.rt.is_exact(value, BuiltinType::FrozenDict) {
                    return None;
                }
                let table = dict::frozen_storage(value)?;
                let mut cursor = 0;
                let keys = core::iter::from_fn(|| dict::next_item(table, &mut cursor))
                    .map(|(key, _)| self.name(key))
                    .collect::<Option<_>>()?;
                Some(Constant::JsShape(keys))
            }
            Role::ClassPattern => {
                let pair = Gc::<Tuple>::exact(value).filter(|pair| tuple::len(*pair) == 2)?;
                if !tuple::item(pair, 0).is_int() {
                    return None;
                }
                let (positional, keywords) = class_pattern(value);
                Some(Constant::ClassPattern(ClassPattern {
                    positional: u32::try_from(positional).ok()?,
                    keywords: self.name_tuple(keywords)?,
                }))
            }
            Role::Template => {
                let items = Gc::<Tuple>::exact(value)?;
                let items = (0..tuple::len(items))
                    .map(|item| {
                        let part = self.earlier(index, tuple::item(items, item))?;
                        Gc::<Str>::exact(self.consts[part.index()]).map(|_| part)
                    })
                    .collect::<Option<_>>()?;
                Some(Constant::Template(items))
            }
            Role::Value => self.value(index, value),
        }
    }

    /// An ordinary entry `index` holding `value`, by its exact type.
    fn value(&mut self, index: usize, value: Value) -> Option<Constant> {
        let vm = self.vm;
        let rt = &vm.rt;
        if value.is_none() {
            return Some(Constant::None);
        }
        if value == Value::ELLIPSIS {
            return Some(Constant::Ellipsis);
        }
        if value.is_undefined() {
            return Some(Constant::Undefined);
        }
        if value == Value::TRUE || value == Value::FALSE {
            return Some(Constant::Bool(value == Value::TRUE));
        }
        if rt.is_exact(value, BuiltinType::Int) {
            return Some(Constant::Int(int_constant(value)));
        }
        if rt.is_exact(value, BuiltinType::Float) {
            return Some(Constant::Float(value.as_f64().to_bits()));
        }
        if rt.is_exact(value, BuiltinType::Complex) {
            let (real, imag) = complex::parts(rt, value)?;
            return Some(Constant::Complex {
                real: real.to_bits(),
                imag: imag.to_bits(),
            });
        }
        if rt.is_exact(value, BuiltinType::Str) {
            let mut text = PyString::new();
            for point in string::code_points(Gc::<Str>::downcast(value)?) {
                text.push_code_point(point);
            }
            return Some(Constant::Str(text));
        }
        if rt.is_exact(value, BuiltinType::Bytes) {
            let data = Gc::<bytes::Bytes>::downcast(value)?;
            return Some(Constant::Bytes(bytes::as_bytes(&data).into()));
        }
        if rt.is_exact(value, BuiltinType::Tuple) {
            let items = Gc::<Tuple>::downcast(value)?;
            let items = (0..tuple::len(items))
                .map(|item| self.earlier(index, tuple::item(items, item)))
                .collect::<Option<_>>()?;
            return Some(Constant::Tuple(items));
        }
        if rt.is_exact(value, BuiltinType::FrozenSet) {
            let mut items = Vec::new();
            let mut cursor = 0;
            while let Some((item, _)) = set::next_entry(value, &mut cursor) {
                items.push(self.earlier(index, item)?);
            }
            return Some(Constant::FrozenSet(items.into()));
        }
        if rt.is_exact(value, BuiltinType::Slice) {
            let (start, stop, step) = slice::parts(Gc::<slice::Slice>::downcast(value)?);
            return Some(Constant::Slice {
                start: self.earlier(index, start)?,
                stop: self.earlier(index, stop)?,
                step: self.earlier(index, step)?,
            });
        }
        if let Some(child) = Gc::<Code>::downcast(value) {
            let unit = to_unit(vm, child)?;
            let position = u32::try_from(self.children.len()).ok()?;
            self.children.push(unit);
            return Some(Constant::Code(position));
        }
        INTRINSICS
            .iter()
            .find(|&&intrinsic| vm.intrinsic(intrinsic) == value)
            .map(|&intrinsic| Constant::Intrinsic(intrinsic))
    }

    /// The ordinary entry before `index` that holds `value` itself.
    fn earlier(&self, index: usize, value: Value) -> Option<ConstIdx> {
        let position =
            self.consts[..index]
                .iter()
                .zip(self.roles)
                .position(|(&entry, &role)| {
                    role == Role::Value && entry.to_bits() == value.to_bits()
                })?;
        Some(ConstIdx::new(u32::try_from(position).ok()?))
    }

    /// The names of a tuple of `str`, added to the unit's names when absent.
    fn name_tuple(&mut self, value: Value) -> Option<Box<[NameIdx]>> {
        let items = Gc::<Tuple>::exact(value)?;
        (0..tuple::len(items))
            .map(|item| self.name(tuple::item(items, item)))
            .collect()
    }

    /// The index of name `value` (the code's own interned name, or an equal one).
    fn name(&mut self, value: Value) -> Option<NameIdx> {
        let known = tuple::len(self.names_tuple);
        let position = (0..known)
            .find(|&index| tuple::item(self.names_tuple, index) == value)
            .or_else(|| {
                let wanted = text(Gc::<Str>::downcast(value)?);
                let found = self.names.iter().position(|name| *name == wanted);
                Some(found.unwrap_or_else(|| {
                    self.names.push(wanted);
                    self.names.len() - 1
                }))
            })?;
        Some(NameIdx::new(u32::try_from(position).ok()?))
    }
}

/// An exact int's canonical [`Int`].
pub(super) fn int_constant(value: Value) -> Int {
    if let Some(small) = int::to_i64(value) {
        return Int::Small(small);
    }
    let magnitude = Int::from_limbs(&int::with_big(value, |big| big.magnitude().to_u32_digits()));
    if int::is_negative(value) {
        magnitude.negated()
    } else {
        magnitude
    }
}

/// The text of a `str`, lone surrogates replaced by U+FFFD (the compiler's names and file
/// names are UTF-8).
fn text(value: Gc<Str>) -> String {
    string::code_points(value)
        .map(|point| char::from_u32(point).unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}
