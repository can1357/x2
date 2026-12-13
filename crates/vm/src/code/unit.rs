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
//!   [`Constant::Template`], that of `BUILD_DICT_SHAPE` a [`Constant::DictShape`], and a call
//!   site's keyword names a [`Constant::KwNames`];
//! - every other entry is a [`Constant`] by its exact type; a tuple, frozenset or slice
//!   names the earlier entries holding its items (by identity, as [`super::load`] built it
//!   from them), a nested code object becomes a child unit, and an intrinsic's object
//!   becomes its [`Constant::Intrinsic`].
//!
//! A value no [`Constant`] can hold (an object `code.replace(co_consts=...)` put there, or a
//! container whose items are not earlier entries) makes the code unrepresentable.

use abi::{Op, Operands, Role, SiteKind, Value, Wide};
use compiler::{
    CallSite, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant, Int, NameIdx, Sites,
};
use frontend::ast::PyString;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, bytes, complex, dict, int, set, slice};

use super::wire::{ConstRole, constant_roles};
use super::{
    Code, NO_DOCSTRING, NO_KWNAMES, SiteState, class_pattern, function_spec, is_function_spec,
};
use crate::state::VmThread;

/// The unit `code` was loaded from, or an equivalent one (same words, tables and constant
/// values); `None` when a constant has no [`Constant`] form (see the module docs).
///
/// Nothing is allocated on the heap, so no collection moves or frees what is read.
pub fn to_unit(vm: &VmThread, code: Gc<Code>) -> Option<CodeUnit> {
    let consts = code.consts();
    let roles = constant_roles(code);
    let names_tuple = Gc::<Tuple>::exact(code.names())?;
    let names = (0..tuple::len(names_tuple))
        .map(|index| Gc::<Str>::downcast(tuple::item(names_tuple, index)).map(text))
        .collect::<Option<Vec<_>>>()?;
    let mut builder = Builder {
        vm,
        consts,
        roles: &roles,
        intrinsics: code.intrinsic_constants().iter(),
        names_tuple,
        names,
        children: Vec::new(),
    };
    let mut pool = (0..consts.len())
        .map(|index| builder.constant(index))
        .collect::<Option<Vec<_>>>()?;
    // A JS function's source text that stayed in its blob is `undefined` in `K`.
    if let Some((at, blob, id)) = code.kept_source() {
        pool[at] = Constant::Str(blob.string_at(id)?.to_py_string());
    }
    let Builder {
        names, children, ..
    } = builder;
    let flags = CodeFlags::from_bits_retain(code.flags());
    Some(CodeUnit {
        name: text(Gc::<Str>::downcast(code.name())?).into(),
        qualname: text(Gc::<Str>::downcast(code.qualname())?).into(),
        filename: text(Gc::<Str>::downcast(code.filename())?).into(),
        first_line: code.first_line(),
        flags: if code.user_created.get() { flags.without_js_live_locals() } else { flags },
        argcount: code.argcount.get(),
        posonly: u32::from(code.posonly.get()),
        kwonly: u32::from(code.kwonly.get()),
        nlocals: code.nlocals.get(),
        framesize: code.framesize.get(),
        code: code.canon().to_vec(),
        consts: pool,
        children,
        names: names.into_iter().map(String::into_boxed_str).collect(),
        slot_names: code.slot_names().to_vec(),
        virtual_tuples: code.virtual_tuples().to_vec(),
        membership: code.membership().to_vec(),
        cells: code.cells().to_vec(),
        sites: Sites {
            attr: code.block_table(&code.block_tables().attr_names).to_vec(),
            fields: code.block_table(&code.block_tables().field_sites).to_vec(),
            global: code.block_table(&code.block_tables().global_names).to_vec(),
            call: code
                .block_table(&code.block_tables().call_kwnames)
                .iter()
                .map(|&index| CallSite {
                    kwnames: (index != NO_KWNAMES).then(|| ConstIdx::new(index)),
                })
                .collect(),
            item: code.item_count.get(),
            iter: code.block_table(&code.block_tables().iter_kinds).to_vec(),
        },
        exceptions: code.exceptions().to_vec(),
        positions: code.positions().into_owned(),
        loops: code.loops().to_vec(),
        docstring: (code.docstring_index() != NO_DOCSTRING)
            .then(|| ConstIdx::new(code.docstring_index())),
        live_tops: if code.narrow_tops() {
            code.block_table(&code.block_tables().live_tops_narrow)
                .iter()
                .map(|&top| u16::from(top))
                .collect()
        } else {
            code.block_table(code.live_tops_wide()).to_vec()
        },
    })
}

impl Code {
    /// Snapshots each instruction's cache state and execution opcode, in word-offset order.
    ///
    /// A binary number cache has no [`SiteKind`] or explicit operand, so its kind is `None`.
    /// The code must have been prepared before iteration.
    pub fn instruction_sites(
        &self,
    ) -> impl Iterator<Item = (u32, Option<SiteKind>, SiteState, Op)> + '_ {
        let words = self.canon();
        let mut pc = 0;
        core::iter::from_fn(move || {
            while pc < words.len() {
                let start = pc;
                let (core, wide, prefix) = Wide::split(&words[start..])?;
                let op = core.op()?;
                let core_pc = start + prefix;
                pc = core_pc + op.words();
                let a = wide.map_or_else(|| core.a(), Wide::a);
                let c = wide.map_or_else(|| core.c(), Wide::c);

                let mut explicit = None;
                let mut field = |role, value| {
                    if let Role::Site(kind) = role {
                        explicit = Some((kind, value));
                    }
                };
                match op.operands_for_c(c as u32) {
                    Operands::Abc { a: ar, b, c: cr } => {
                        field(ar, a);
                        field(b, wide.map_or_else(|| core.b(), Wide::b));
                        field(cr, c);
                    }
                    Operands::Ad { a: ar, d } => {
                        field(ar, a);
                        field(d, wide.map_or_else(|| core.d(), Wide::d));
                    }
                }
                if let Some(role) = op.info().x {
                    field(role, words.get(pc - 1)?.bits() as usize);
                }
                let (kind, state) = if let Some((kind, index)) = explicit {
                    (Some(kind), self.site_state(kind, index))
                } else if op == Op::JS_BINOP
                    && words.get(core_pc + 1).is_some_and(|word| {
                        compiler::opflags::js_numeric_operator(word.bits())
                    })
                {
                    // SAFETY: verified instructions and the load block use the same
                    // opcode/selector predicate to identify the binary sites.
                    let state = unsafe { self.js_bin_site(start as u32).as_ref() };
                    (None, state.map(|site| site.state))
                } else {
                    continue;
                };
                if let Some(state) = state {
                    return Some((
                        start as u32,
                        kind,
                        state,
                        self.execution_op(core_pc as u32).unwrap_or(op),
                    ));
                }
            }
            None
        })
    }
}

/// Reconstruction state of one unit's constant pool.
struct Builder<'a> {
    vm: &'a VmThread,
    /// The code's `K`.
    consts: &'a [Value],
    /// The role of each entry of `consts`.
    roles: &'a [ConstRole],
    /// Runtime-provided objects in K order.
    intrinsics: core::slice::Iter<'a, (usize, compiler::Intrinsic)>,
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
            ConstRole::Function => {
                is_function_spec(value).then(|| Constant::Function(function_spec(value)))
            }
            ConstRole::KwNames => Some(Constant::KwNames(self.name_tuple(value)?)),
            ConstRole::DictShape => Some(Constant::DictShape(
                dict::literal_indices(value)?
                    .into_iter()
                    .map(ConstIdx::new)
                    .collect(),
            )),
            ConstRole::ClassPattern => {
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
            ConstRole::Template => {
                let items = Gc::<Tuple>::exact(value)?;
                let items = (0..tuple::len(items))
                    .map(|item| {
                        let part = self.earlier(index, tuple::item(items, item))?;
                        Gc::<Str>::exact(self.consts[part.index()]).map(|_| part)
                    })
                    .collect::<Option<_>>()?;
                Some(Constant::Template(items))
            }
            ConstRole::Intrinsic => Some(Constant::Intrinsic(self.intrinsics.next()?.1)),
            ConstRole::Public => self.value(index, value),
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
        if int::js_object(value).is_some() {
            return Some(Constant::BigInt(int_constant(value)));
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
        None
    }

    /// The ordinary entry before `index` that holds `value` itself.
    fn earlier(&self, index: usize, value: Value) -> Option<ConstIdx> {
        let position =
            self.consts[..index]
                .iter()
                .zip(self.roles)
                .position(|(&entry, &role)| {
                    role == ConstRole::Public && entry.to_bits() == value.to_bits()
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
    if let Some(small) = int::operand_small(value).and_then(|n| i64::try_from(n).ok()) {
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
