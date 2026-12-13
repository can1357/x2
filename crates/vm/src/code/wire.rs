//! Self-contained `co_code` for the `types.CodeType` field protocol (ADR 0011).
//!
//! The stream describes how to rebuild the tables; Python values are supplied by the other
//! fields, not serialized here. In particular, a public K entry may hold an arbitrary object.

use abi::{Ins, Op, Role, SiteKind, Value};
use compiler::cache::{INTRINSICS, magic};
use compiler::cpython::linetable::location_runs;
use compiler::{
    CallSite, CellDesc, CellSource, ClassPattern, CodeFlags, CodeUnit, ConstIdx, Constant,
    ExceptionEntry, FunctionInputs, FunctionSpec, Intrinsic, IterSite, Location, NameIdx,
    MembershipRegion, PositionEntry, Sites, VirtualTuple, decode, live_tops, verify,
};
use frontend::ast::PyString;
use objects::bytes::{self, Bytes};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, ErrArg, Exc, Gc, PyResult, Rt, dict, intern, string};

use super::{
    BlockParts, BlockPositions, Code, Counters, NO_KWNAMES, Part, SiteState, Tops, build_block,
    class_pattern, class_pattern_pair, function_spec, function_spec_value,
    intrinsic_value,
    set_frame_shape,
};
use crate::callables::{LAYOUT_FLAGS, cellvar_indices, instructions, local_slots, name_indices};
use crate::state::VmThread;

/// CPython 3.15's NOP, used for every opcode byte of the carrier.
const NOP: u8 = 25;
/// Format and version of the unwrapped payload.
const TAG: [u8; 4] = *b"x2w\x05";
/// No entry in the referenced table (or `__build_class__` in the global sites table).
const NONE: u32 = u32::MAX;
/// An unused global cache site, as distinct from a `LOAD_BUILD_CLASS` site.
const UNUSED_GLOBAL: u32 = NONE - 1;
/// An owned non-parameter cell slot names a `co_cellvars` position, not a `co_varnames` one.
const CELL_SLOT: u32 = 1 << 31;

/// How a K entry is projected into `co_consts` or described in `co_code`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ConstRole {
    /// A supplied value with no structural requirements.
    Public = 0,
    /// A private `MAKE_FUNCTION` input window.
    Function = 1,
    /// A private `BUILD_DICT_SHAPE` key layout.
    DictShape = 2,
    /// A private positional count with a public keyword-name tuple.
    ClassPattern = 3,
    /// A public t-string literal parts tuple.
    Template = 4,
    /// A public keyword-argument names tuple.
    KwNames = 5,
    /// A private runtime-provided object (tag followed by its intrinsic ID).
    Intrinsic = 6,
}

impl ConstRole {
    /// Whether this entry contributes an item to `co_consts`.
    pub const fn visible(self) -> bool {
        !matches!(self, Self::Function | Self::DictShape | Self::Intrinsic)
    }

    /// The actual value of a visible entry (the keyword tuple, not the class pattern pair).
    pub fn project(self, value: Value) -> Value {
        if self == Self::ClassPattern {
            class_pattern(value).1
        } else {
            value
        }
    }

    /// Whether a supplied value must be a tuple of strings.
    pub const fn string_tuple(self) -> bool {
        matches!(self, Self::KwNames | Self::ClassPattern | Self::Template)
    }
}

/// Identifies descriptors by their verified users, and intrinsics by how K was built.
pub fn constant_roles(code: Gc<Code>) -> Vec<ConstRole> {
    let mut roles = vec![ConstRole::Public; code.consts().len()];
    for &index in code.call_keywords() {
        if index != NO_KWNAMES {
            roles[index as usize] = ConstRole::KwNames;
        }
    }
    instructions(code, |op, operands, x| {
        let role = match op {
            Op::MAKE_FUNCTION => {
                roles[operands[2]] = ConstRole::Function;
                return;
            }
            Op::BUILD_DICT_SHAPE => ConstRole::DictShape,
            Op::MATCH_CLASS => ConstRole::ClassPattern,
            Op::BUILD_TEMPLATE => ConstRole::Template,
            _ => return,
        };
        roles[x.expect("descriptor X").bits() as usize] = role;
    });
    for &(index, _) in code.intrinsic_constants() {
        roles[index] = ConstRole::Intrinsic;
    }
    roles
}

/// Checks a constant tuple used structurally by a call, class pattern, or template.
pub fn valid_string_tuple(value: Value, count: usize) -> bool {
    Gc::<Tuple>::exact(value).is_some_and(|items| {
        let items = tuple::as_slice(&items);
        items.len() == count
            && items
                .iter()
                .all(|&item| Gc::<Str>::downcast(item).is_some())
    })
}

/// Writes the payload directly into its NOP carrier, without an intermediate byte buffer.
struct Writer(Vec<u8>);

impl Writer {
    /// Appends unwrapped payload bytes.
    fn bytes(&mut self, bytes: impl IntoIterator<Item = u8>) {
        self.0
            .extend(bytes.into_iter().flat_map(|byte| [NOP, byte]));
    }

    /// Appends one little-endian positional index or scalar.
    fn u32(&mut self, value: u32) {
        self.bytes(value.to_le_bytes());
    }

    /// Appends a count whose input is already bounded by the compiler or VM table layout.
    fn len(&mut self, len: usize) {
        self.u32(len as u32);
    }

    /// Appends one count-prefixed table of indices/scalars.
    fn indices(&mut self, values: impl ExactSizeIterator<Item = u32>) {
        self.len(values.len());
        for value in values {
            self.u32(value);
        }
    }
}

/// Encodes verified compiled code and its position-based execution tables.
pub fn encode(code: Gc<Code>) -> Vec<u8> {
    let words = code.canon();
    let mut out = Writer(Vec::with_capacity(2 * (16 + 4 * words.len())));
    out.bytes(TAG);
    out.bytes(magic().to_le_bytes());
    out.indices(words.iter().map(|word| word.bits()));
    out.len(code.membership().len());
    for region in code.membership() {
        for word in region.to_words() {
            out.u32(word);
        }
    }
    for scalar in [
        code.argcount() as u32,
        code.posonly() as u32,
        code.kwonly() as u32,
        code.flags() & LAYOUT_FLAGS,
        code.nlocals() as u32,
        code.framesize() as u32,
        code.docstring_index(),
        code.param_base() as u32,
        code.locals_slot().map_or(NONE, |slot| slot as u32),
    ] {
        out.u32(scalar);
    }

    let names = Gc::<Tuple>::exact(code.names()).expect("code names");
    let mut positions = vec![NONE; tuple::len(names)];
    for (public, internal) in name_indices(code).into_iter().enumerate() {
        positions[internal] = public as u32;
    }
    let mut direct = Vec::new();
    let (attr, global) = code.site_names();
    let mut build_class = vec![false; global.len()];
    instructions(code, |op, [a, b, c, d], x| {
        let mut record = |role, index: usize| {
            if role == Role::Name {
                if direct.len() <= index {
                    direct.resize(index + 1, NONE);
                }
                direct[index] = positions[index];
            }
        };
        match op.operands_for_c(c as u32) {
            abi::Operands::Abc {
                a: ar,
                b: br,
                c: cr,
            } => {
                record(ar, a);
                record(br, b);
                record(cr, c);
            }
            abi::Operands::Ad { a: ar, d: dr } => {
                record(ar, a);
                record(dr, d);
            }
        }
        if let Some(role) = op.info().x {
            record(role, x.expect("operand X").bits() as usize);
        }
        if op == Op::LOAD_BUILD_CLASS {
            build_class[d] = true;
        }
    });
    out.indices(direct.into_iter());

    let mut slots = vec![NONE; code.nlocals()];
    for (public, slot) in local_slots(code).enumerate() {
        slots[slot] = public as u32;
    }
    let mut cell_positions = vec![0; code.cells().len()];
    for (public, index) in cellvar_indices(code).into_iter().enumerate() {
        cell_positions[index] = public as u32;
        if let Some(slot) = code.cells()[index].source.local_slot()
            && slots[slot as usize] == NONE
        {
            slots[slot as usize] = CELL_SLOT | public as u32;
        }
    }
    out.indices(slots.into_iter());
    out.len(code.virtual_tuples().len());
    for tuple in code.virtual_tuples() {
        out.u32(tuple.slot);
        out.u32(tuple.first);
        out.u32(tuple.len);
    }
    out.len(code.cells().len());
    for (cell, position) in code.cells().iter().zip(cell_positions) {
        let (kind, source, public) = match cell.source {
            CellSource::Slot(slot) => (0, slot, position),
            CellSource::Closure(free) => (1, free, free),
            CellSource::LazySlot(slot) => (2, slot, position),
            CellSource::Value(free) => (3, free, free),
        };
        out.bytes([kind]);
        out.u32(source);
        out.u32(public);
    }
    out.indices(attr.iter().map(|name| positions[name.index()]));
    out.indices(code.block_table(&code.block_tables().field_sites).iter().copied());
    out.indices(global.iter().zip(build_class).map(|(name, build)| {
        if build {
            NONE
        } else {
            let index = positions[name.index()];
            if index == NONE { UNUSED_GLOBAL } else { index }
        }
    }));
    out.indices(code.call_keywords().iter().copied());
    out.len(code.item_site_count());
    out.len(code.iter_site_count());
    out.bytes(
        (0..code.iter_site_count()).map(|site| match code.iter_site_kind(site) {
            IterSite::For => 0,
            IterSite::AsyncFor => 1,
            IterSite::YieldFrom => 2,
        }),
    );
    out.len(code.exceptions().len());
    for entry in code.exceptions() {
        for value in [entry.start, entry.end, entry.target, entry.exc_dst] {
            out.u32(value);
        }
    }

    let roles = constant_roles(code);
    let mut intrinsics = code.intrinsic_constants().iter();
    out.len(roles.len());
    for (role, &value) in roles.into_iter().zip(code.consts()) {
        out.bytes([role as u8]);
        match role {
            ConstRole::Public => {}
            ConstRole::Function => {
                let spec = function_spec(value);
                // Bit 4: a shared environment (slot, length and one target per cell) follows.
                out.bytes([spec.inputs.bits() as u8 | u8::from(spec.env.is_some()) << 4]);
                out.u32(spec.base);
                out.u32(spec.cells);
                if let Some(env) = &spec.env {
                    out.u32(env.slot);
                    out.u32(env.len);
                    for &target in &env.targets {
                        out.u32(target);
                    }
                }
            }
            ConstRole::DictShape => out.indices(
                dict::literal_indices(value)
                    .expect("shape indices")
                    .into_iter(),
            ),
            ConstRole::ClassPattern => {
                let (positional, keywords) = class_pattern(value);
                out.len(positional);
                out.len(tuple::len(
                    Gc::<Tuple>::exact(keywords).expect("class keywords"),
                ));
            }
            ConstRole::Template | ConstRole::KwNames => {
                out.len(tuple::len(Gc::<Tuple>::exact(value).expect("string tuple")));
            }
            ConstRole::Intrinsic => out.bytes([intrinsics.next().expect("intrinsic K").1 as u8]),
        }
    }
    out.0
}

/// Reads the NOP carrier in place, with all count prefixes bounded by remaining input.
struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    /// Recognizes the unwrapped tag even if the following body is malformed.
    fn tagged(bytes: &[u8]) -> bool {
        bytes
            .get(..8)
            .is_some_and(|prefix| prefix.iter().skip(1).step_by(2).copied().eq(TAG))
    }

    /// Reads a fixed-size logical byte sequence from its carrier.
    fn bytes<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, tail) = self.0.split_at_checked(N * 2)?;
        if head.iter().step_by(2).any(|&byte| byte != NOP) {
            return None;
        }
        self.0 = tail;
        Some(core::array::from_fn(|index| head[index * 2 + 1]))
    }

    /// Reads one logical byte.
    fn byte(&mut self) -> Option<u8> {
        Some(self.bytes::<1>()?[0])
    }

    /// Reads a little-endian 32-bit integer.
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes()?))
    }

    /// Reads a counted vector, checking its minimum input size before allocation.
    fn vector<T>(
        &mut self,
        min_size: usize,
        mut item: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        let len = self.u32()? as usize;
        if len > self.0.len() / (2 * min_size) {
            return None;
        }
        (0..len).map(|_| item(self)).collect()
    }

    /// Reads a count-prefixed vector of u32 fields.
    fn indices(&mut self) -> Option<Vec<u32>> {
        self.vector(4, Self::u32)
    }

    /// Reads only the words, immediately after the tag and build ID.
    fn words(&mut self) -> Option<Vec<Ins>> {
        self.vector(4, |input| Some(Ins::from_bits(input.u32()?)))
    }

    /// Reads the membership regions, immediately after the words.
    fn membership(&mut self) -> Option<Vec<MembershipRegion>> {
        self.vector(16, |input| {
            let words = [input.u32()?, input.u32()?, input.u32()?, input.u32()?];
            Some(MembershipRegion::from_words(words))
        })
    }

    /// Reads one K layout entry and its descriptor, if any.
    fn constant(&mut self) -> Option<WireConst> {
        Some(match self.byte()? {
            0 => WireConst::Public,
            1 => {
                let bits = u32::from(self.byte()?);
                if bits & !31 != 0 {
                    return None;
                }
                let (base, cells) = (self.u32()?, self.u32()?);
                let env = if bits & 16 != 0 {
                    let (slot, len) = (self.u32()?, self.u32()?);
                    let mut targets = Vec::new();
                    for _ in 0..cells {
                        targets.push(self.u32()?);
                    }
                    Some(compiler::EnvSpec { slot, len, targets: targets.into() })
                } else {
                    None
                };
                WireConst::Function(FunctionSpec {
                    inputs: FunctionInputs::from_bits_retain(bits & 15),
                    base,
                    cells,
                    env,
                })
            }
            2 => WireConst::DictShape(
                self.vector(4, |input| Some(ConstIdx::new(input.u32()?)))?
                    .into_boxed_slice(),
            ),
            3 => WireConst::ClassPattern {
                positional: self.u32()?,
                count: self.u32()? as usize,
            },
            4 => WireConst::Template(self.u32()? as usize),
            5 => WireConst::KwNames(self.u32()? as usize),
            6 => WireConst::Intrinsic(*INTRINSICS.get(self.byte()? as usize)?),
            _ => return None,
        })
    }
}

/// The words and membership regions for `dis.findlabels`; no other table is read or allocated.
pub fn opaque_code(bytes: &[u8]) -> Option<(Vec<Ins>, Vec<MembershipRegion>)> {
    let mut input = Reader(bytes);
    if input.bytes::<4>()? != TAG || u64::from_le_bytes(input.bytes()?) != magic() {
        return None;
    }
    Some((input.words()?, input.membership()?))
}

/// Decoded K recipe, in canonical K order. Public positions are implicit in this order.
enum WireConst {
    /// Arbitrary Python constant from the supplied tuple.
    Public,
    /// Encoded register and closure inputs for `MAKE_FUNCTION`.
    Function(FunctionSpec),
    /// Constant indices for `BUILD_DICT_SHAPE`.
    DictShape(Box<[ConstIdx]>),
    /// Positional count and number of public keyword names for `MATCH_CLASS`.
    ClassPattern { positional: u32, count: usize },
    /// Number of public t-string literal parts.
    Template(usize),
    /// Number of public call keyword names.
    KwNames(usize),
    /// Intrinsic provided by the receiving interpreter.
    Intrinsic(Intrinsic),
}

impl WireConst {
    /// Whether the entry takes a public value.
    fn takes_value(&self) -> bool {
        matches!(
            self,
            Self::Public | Self::ClassPattern { .. } | Self::Template(_) | Self::KwNames(_)
        )
    }
    /// The expected size of its public string tuple, when the runtime reads it structurally.
    fn tuple_len(&self) -> Option<usize> {
        match *self {
            Self::ClassPattern { count, .. } | Self::Template(count) | Self::KwNames(count) => {
                Some(count)
            }
            _ => None,
        }
    }
}

/// Validated metadata fields plus the decoded skeleton and its Python-value recipes.
struct Body {
    /// Compiler-typed structure and tables (the placeholder values never reach the VM).
    unit: CodeUnit,
    /// The runtime name table, with `None` standing in for compiler-only names.
    names: Vec<Value>,
    /// Constants consumed from the public tuple or recreated privately.
    consts: Vec<WireConst>,
    /// Maps each supplied cellvar position to its internal cell descriptor.
    cell_order: Vec<usize>,
}

/// Reads and verifies a x2 carrier, or returns `None` for other kinds of `co_code`.
pub fn rebuild(
    rt: &mut Rt,
    bytes: &[u8],
    fields: &[Value; 18],
    ints: [i64; 18],
) -> PyResult<Option<Value>> {
    if !Reader::tagged(bytes) {
        return Ok(None);
    }
    let invalid = |rt: &mut Rt| {
        rt.raise(
            Exc::ValueError,
            "code: invalid x2 co_code payload or inconsistent fields",
        )
    };
    let mut input = Reader(bytes);
    if input.bytes::<4>() != Some(TAG) {
        return Err(invalid(rt));
    }
    let build = input
        .bytes()
        .map(u64::from_le_bytes)
        .ok_or_else(|| invalid(rt))?;
    if build != magic() {
        return Err(rt.raise(Exc::ValueError, "code: x2 co_code build mismatch"));
    }
    let mut body = read_body(&mut input, fields, ints).ok_or_else(|| invalid(rt))?;
    let verification = |rt: &mut Rt, error: compiler::VerifyError| {
        rt.raise(
            Exc::ValueError,
            format!("code: invalid x2 co_code: {error}"),
        )
    };
    // Check inputs before the liveness solver makes use of their layout; check the
    // derived live tops as well, including their consistency across exception edges.
    verify(&body.unit).map_err(|error| verification(rt, error))?;
    body.unit.live_tops = live_tops(&body.unit).ok_or_else(|| invalid(rt))?;
    verify(&body.unit).map_err(|error| verification(rt, error))?;
    // SAFETY: native code methods execute on the VM's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    load(vm, body, fields).map(Some)
}

/// Parses checked numeric fields and binds names by position without calling Python code.
fn read_body(input: &mut Reader<'_>, fields: &[Value; 18], ints: [i64; 18]) -> Option<Body> {
    let code = input.words()?;
    let membership = input.membership()?;
    let [argcount, posonly, kwonly, _, stacksize, field_flags, ..] = ints;
    let [argcount, posonly, kwonly] = [argcount as u32, posonly as u32, kwonly as u32];
    let flags = CodeFlags::from_bits_retain(field_flags as u32);
    if input.u32()? != argcount
        || input.u32()? != posonly
        || input.u32()? != kwonly
        || input.u32()? != flags.bits() & LAYOUT_FLAGS
    {
        return None;
    }
    let nlocals = input.u32()?;
    let framesize = input.u32()?;
    let docstring = input.u32()?;
    let param_base = flags.param_base();
    let locals_slot = if flags.contains(CodeFlags::OPTIMIZED) {
        NONE
    } else {
        param_base - 1
    };
    let clear_start = u64::from(param_base)
        + u64::from(argcount)
        + u64::from(kwonly)
        + u64::from(flags.contains(CodeFlags::VARARGS))
        + u64::from(flags.contains(CodeFlags::VARKEYWORDS));
    if clear_start > u64::from(nlocals)
        || nlocals > framesize
        || framesize > compiler::MAX_FRAMESIZE
        || stacksize != i64::from(framesize)
        || input.u32()? != param_base
        || input.u32()? != locals_slot
        || ints[13] < 0
        || bytes::len(fields[15]) != Some(0)
    {
        return None;
    }
    let first_line = ints[13] as u32;
    let field = |i| Gc::<Tuple>::downcast(fields[i]).expect("validated name tuple");
    let public_names = field(8);
    let varnames = field(9);
    let freevars = field(16);
    let cellvars = field(17);
    let direct = input.indices()?;
    let slots = input.indices()?;
    if slots.len() != nlocals as usize {
        return None;
    }
    let virtual_tuples = input.vector(12, |input| {
        Some(VirtualTuple { slot: input.u32()?, first: input.u32()?, len: input.u32()? })
    })?;
    let cell_records =
        input.vector(9, |input| Some((input.byte()?, input.u32()?, input.u32()?)))?;
    let attr_refs = input.indices()?;
    let field_sites = input.indices()?;
    let global_refs = input.indices()?;
    let call = input.vector(4, |input| {
        let index = input.u32()?;
        Some(CallSite {
            kwnames: (index != NO_KWNAMES).then(|| ConstIdx::new(index)),
        })
    })?;
    let item = input.u32()?;
    // Only site operands reference these allocations; a scalar cannot request an unbounded one.
    if item as usize > code.len() {
        return None;
    }
    let iter = input.vector(1, |input| {
        Some(match input.byte()? {
            0 => IterSite::For,
            1 => IterSite::AsyncFor,
            2 => IterSite::YieldFrom,
            _ => return None,
        })
    })?;
    let exceptions = input.vector(16, |input| {
        Some(ExceptionEntry {
            start: input.u32()?,
            end: input.u32()?,
            target: input.u32()?,
            exc_dst: input.u32()?,
        })
    })?;
    let consts = input.vector(1, Reader::constant)?;
    if !input.0.is_empty() || docstring != NONE && !consts.get(docstring as usize)?.takes_value() {
        return None;
    }

    let instructions = decode(&code).ok()?;
    let mut loops: Vec<u32> = instructions
        .iter()
        .filter_map(|ins| {
            let (target, displacement) = ins.jump()?;
            (displacement < 0)
                .then(|| u32::try_from(target).ok())
                .flatten()
        })
        .collect();
    loops.sort_unstable();
    loops.dedup();
    // A raw N operand keeps its canonical index; match any associated site to the same
    // internal slot. Names used only by sites can be appended after the direct range.
    let mut names = vec![Value::NONE; direct.len()];
    let mut public_to_internal = vec![None; tuple::len(public_names)];
    for (index, &public) in direct.iter().enumerate() {
        if public != NONE {
            let target = public_to_internal.get_mut(public as usize)?;
            if target
                .replace(NameIdx::new(u32::try_from(index).ok()?))
                .is_some()
            {
                return None;
            }
            names[index] = tuple::item(public_names, public as usize);
        }
    }
    for (public, target) in public_to_internal.iter_mut().enumerate() {
        if target.is_none() {
            *target = Some(append(&mut names, tuple::item(public_names, public))?);
        }
    }
    let unnamed = append(&mut names, Value::NONE)?;
    let synthetic_global = append(&mut names, Value::NONE)?;
    let name_for = |public: u32| public_to_internal.get(public as usize).copied().flatten();
    let attr = attr_refs
        .iter()
        .map(|&public| {
            if public == NONE {
                Some(unnamed)
            } else {
                name_for(public)
            }
        })
        .collect::<Option<_>>()?;
    let global = global_refs
        .iter()
        .map(|&public| match public {
            NONE => Some(synthetic_global),
            UNUSED_GLOBAL => Some(unnamed),
            _ => name_for(public),
        })
        .collect::<Option<_>>()?;

    // Referenced names must use their public first-use order. An absent/synthetic
    // entry may not be read as a regular name by a corrupted opcode.
    let mut next_name = 0;
    let mut used_names = vec![false; tuple::len(public_names)];
    for ins in &instructions {
        for field in ins.fields {
            let index = field.value as usize;
            let public = match field.role {
                Role::Name => *direct.get(index)?,
                Role::Site(SiteKind::Attr) => *attr_refs.get(index)?,
                Role::Site(SiteKind::Global) if ins.op == Op::LOAD_BUILD_CLASS => {
                    if *global_refs.get(index)? != NONE {
                        return None;
                    }
                    continue;
                }
                Role::Site(SiteKind::Global) => *global_refs.get(index)?,
                _ => continue,
            };
            let seen = used_names.get_mut(public as usize)?;
            if !*seen {
                if public as usize != next_name {
                    return None;
                }
                next_name += 1;
                *seen = true;
            }
        }
    }
    if next_name != used_names.len() {
        return None;
    }

    let varnames = append_tuple(&mut names, varnames)?;
    let cellvars = append_tuple(&mut names, cellvars)?;
    let freevars = append_tuple(&mut names, freevars)?;
    let mut owned_slots = vec![None; slots.len()];
    let mut cell_order = vec![usize::MAX; cellvars.len()];
    let mut free_count = 0;
    let mut cells = Vec::with_capacity(cell_records.len());
    for (kind, source, public) in cell_records {
        let source_index = source as usize;
        let public_index = public as usize;
        let (source, name) = match kind {
            0 | 2 => {
                let order = cell_order.get_mut(public_index)?;
                if *order != usize::MAX
                    || source < param_base
                    || owned_slots.get_mut(source_index)?.replace(public).is_some()
                {
                    return None;
                }
                *order = cells.len();
                let source = if kind == 0 {
                    CellSource::Slot(source)
                } else {
                    CellSource::LazySlot(source)
                };
                (source, cellvars[public_index])
            }
            1 | 3 if public == source && source_index == free_count => {
                free_count += 1;
                let source = if kind == 1 { CellSource::Closure(source) } else { CellSource::Value(source) };
                (source, *freevars.get(public_index)?)
            }
            _ => return None,
        };
        cells.push(CellDesc { name, source, constant: false });
    }
    if free_count != freevars.len() || cell_order.contains(&usize::MAX) {
        return None;
    }
    let clear_start = clear_start as usize;
    let mut next_var = 0;
    let mut slot_names = Vec::with_capacity(slots.len());
    let mut components = virtual_tuples.iter().peekable();
    let mut hidden_names = Vec::new();
    for (slot, &public) in slots.iter().enumerate() {
        let name = if slot < param_base as usize {
            if public != NONE {
                return None;
            }
            unnamed
        } else if let Some(cell) = owned_slots[slot].filter(|_| slot >= clear_start) {
            if public != CELL_SLOT | cell {
                return None;
            }
            cellvars[cell as usize]
        } else if public == NONE {
            let tuple = components.peek()?;
            let component = slot.checked_sub(tuple.first as usize)?;
            if component >= tuple.len as usize {
                return None;
            }
            let owner = *slots.get(tuple.slot as usize)?;
            let index = varnames.get(owner as usize)?.index();
            let text = Gc::<Str>::downcast(names[index])?;
            let name = append(&mut names, Value::NONE)?;
            hidden_names.push((name, format!(".{}{component}", &*text).into_boxed_str()));
            if component + 1 == tuple.len as usize {
                components.next();
            }
            name
        } else {
            if public as usize != next_var {
                return None;
            }
            next_var += 1;
            *varnames.get(public as usize)?
        };
        slot_names.push(name);
    }
    if next_var != varnames.len() || components.next().is_some() {
        return None;
    }

    let values = Gc::<Tuple>::downcast(fields[7])?;
    let (pool, children) = verifier_constants(&consts, values, &instructions, &call, unnamed)?;
    let linetable = Gc::<Bytes>::downcast(fields[14])?;
    let positions = location_runs(bytes::as_bytes(&linetable), first_line as i32, code.len())?;
    // Identifier spellings are immaterial to verification except the synthetic class site.
    // Preserve the Python objects separately (including strings with lone surrogates).
    let mut verifier_names = vec![Box::<str>::default(); names.len()];
    verifier_names[synthetic_global.index()] = "__build_class__".into();
    for (index, name) in hidden_names {
        verifier_names[index.index()] = name;
    }
    let qualname = Gc::<Str>::downcast(fields[12])?.to_string().into();
    let unit = CodeUnit {
        name: Box::default(),
        qualname,
        filename: Box::default(),
        first_line,
        flags,
        argcount,
        posonly,
        kwonly,
        nlocals,
        framesize,
        code,
        consts: pool,
        children,
        names: verifier_names,
        slot_names,
        virtual_tuples,
        membership,
        cells,
        sites: Sites {
            attr,
            fields: field_sites,
            global,
            call,
            item,
            iter,
        },
        exceptions,
        positions,
        loops,
        docstring: (docstring != NONE).then(|| ConstIdx::new(docstring)),
        live_tops: Vec::new(),
    };
    Some(Body {
        unit,
        names,
        consts,
        cell_order,
    })
}

/// Adds one internal name, keeping every stored index representable.
fn append(names: &mut Vec<Value>, value: Value) -> Option<NameIdx> {
    let index = NameIdx::new(u32::try_from(names.len()).ok()?);
    names.push(value);
    Some(index)
}

/// Appends a public name tuple by position, never by value.
fn append_tuple(names: &mut Vec<Value>, tuple: Gc<Tuple>) -> Option<Vec<NameIdx>> {
    tuple::as_slice(&tuple)
        .iter()
        .map(|&name| append(names, name))
        .collect()
}

/// Checks the real constants the runtime reads structurally, and supplies compiler-typed
/// placeholders for verification without requiring the values to be marshalable.
fn verifier_constants(
    recipes: &[WireConst],
    values: Gc<Tuple>,
    instructions: &[compiler::Instruction],
    calls: &[CallSite],
    dummy_name: NameIdx,
) -> Option<(Vec<Constant>, Vec<CodeUnit>)> {
    let mut child_indices = vec![false; recipes.len()];
    for ins in instructions {
        if ins.op == Op::MAKE_FUNCTION {
            *child_indices.get_mut(ins.value(1) as usize)? = true;
        }
        if ins.op == Op::MATCH_CLASS {
            let WireConst::ClassPattern { positional, count } =
                *recipes.get(ins.value(3) as usize)?
            else {
                return None;
            };
            if positional as usize + count > compiler::MAX_FRAMESIZE as usize {
                return None;
            }
        }
    }
    for call in calls {
        if let Some(index) = call.kwnames
            && !matches!(recipes.get(index.index()), Some(WireConst::KwNames(_)))
        {
            return None;
        }
    }
    let mut supplied = tuple::as_slice(&values).iter().copied();
    let mut children = Vec::new();
    let mut pool = Vec::with_capacity(recipes.len());
    let mut dummy_string = None;
    for (index, recipe) in recipes.iter().enumerate() {
        let value = if recipe.takes_value() {
            let value = supplied.next()?;
            if recipe
                .tuple_len()
                .is_some_and(|count| !valid_string_tuple(value, count))
            {
                return None;
            }
            value
        } else {
            Value::NONE
        };
        pool.push(match recipe {
            WireConst::Public if child_indices[index] => {
                let child = Gc::<Code>::downcast(value)?;
                let closure = u32::try_from(child.free_count()).ok()?;
                let index = u32::try_from(children.len()).ok()?;
                children.push(child_skeleton(closure));
                Constant::Code(index)
            }
            WireConst::Public => {
                dummy_string.get_or_insert_with(|| ConstIdx::new(index as u32));
                Constant::Str(PyString::new())
            }
            WireConst::Function(spec) => Constant::Function(spec.clone()),
            WireConst::DictShape(keys) => Constant::DictShape(keys.clone()),
            WireConst::ClassPattern { positional, count } => Constant::ClassPattern(ClassPattern {
                positional: *positional,
                keywords: vec![dummy_name; *count].into(),
            }),
            WireConst::Template(count) => Constant::Template(vec![dummy_string?; *count].into()),
            WireConst::KwNames(count) => Constant::KwNames(vec![dummy_name; *count].into()),
            WireConst::Intrinsic(intrinsic) => Constant::Intrinsic(*intrinsic),
        });
    }
    supplied.next().is_none().then_some((pool, children))
}

/// Minimal valid child: only its closure count is consumed by the parent's verifier.
/// The original value, which already is a code object, is installed in the actual K.
fn child_skeleton(closure: u32) -> CodeUnit {
    CodeUnit {
        name: Box::default(),
        qualname: Box::default(),
        filename: Box::default(),
        first_line: 1,
        flags: CodeFlags::OPTIMIZED,
        argcount: 0,
        posonly: 0,
        kwonly: 0,
        nlocals: 0,
        framesize: 0,
        code: vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
        consts: Vec::new(),
        children: Vec::new(),
        names: vec![Box::default()],
        slot_names: Vec::new(),
        virtual_tuples: Vec::new(),
        membership: Vec::new(),
        cells: (0..closure)
            .map(|index| CellDesc {
                name: NameIdx::new(0),
                source: CellSource::Closure(index),
                constant: false,
            })
            .collect(),
        sites: Sites::default(),
        exceptions: Vec::new(),
        positions: vec![PositionEntry {
            pc: 0,
            location: Location::NONE,
        }],
        loops: Vec::new(),
        docstring: None,
        live_tops: Vec::new(),
    }
}

/// Materializes a checked skeleton using the exact Python objects in the supplied fields.
fn load(vm: &mut VmThread, body: Body, fields: &[Value; 18]) -> PyResult<Value> {
    let Body {
        unit,
        names,
        consts,
        cell_order,
    } = body;
    abi::try_rooted(vm, 2 + consts.len(), |vm, roots| {
        let rt = &mut vm.rt;
        let internal = tuple::new_uninitialized(rt, names.len())?;
        roots.set(0, internal.value(rt));
        let mut unnamed = None;
        for (index, name) in names.into_iter().enumerate() {
            let name = if let Some(name) = Gc::<Str>::downcast(name) {
                intern::intern(rt, name)?
            } else if let Some(value) = unnamed.filter(|_| unit.names[index].is_empty()) {
                value
            } else {
                let text = string::from_str(rt, &unit.names[index])?;
                let value = intern::intern(rt, Gc::<Str>::exact(text).expect("string"))?;
                if unit.names[index].is_empty() {
                    unnamed = Some(value);
                }
                value
            };
            // SAFETY: this tuple is private while its initial items are written.
            unsafe { tuple::set_initial_item(rt, internal, index, name) };
        }
        let values = Gc::<Tuple>::downcast(fields[7]).expect("validated co_consts");
        let mut supplied = tuple::as_slice(&values).iter().copied();
        let mut intrinsics = Vec::new();
        for (index, recipe) in consts.into_iter().enumerate() {
            let value = match recipe {
                WireConst::Public | WireConst::Template(_) | WireConst::KwNames(_) => {
                    supplied.next().expect("verified value count")
                }
                WireConst::Function(spec) => function_spec_value(&mut vm.rt, &spec)?,
                WireConst::DictShape(keys) => dict::literal_descriptor(
                    &mut vm.rt,
                    keys.iter().map(|&key| (key.raw(), roots[key.index() + 2])),
                )?,
                WireConst::ClassPattern { positional, .. } => class_pattern_pair(
                    &mut vm.rt,
                    positional,
                    supplied.next().expect("verified class keywords"),
                )?,
                WireConst::Intrinsic(intrinsic) => {
                    intrinsics.push((index, intrinsic));
                    intrinsic_value(vm, intrinsic)?
                }
            };
            roots.set(index + 2, value);
        }
        let cold = SiteState::cold(vm.config().quicken).counter;
        let counters = Counters::of(vm);
        let rt = &mut vm.rt;
        let ty = rt.ty(BuiltinType::Code);
        let code = rt.alloc::<Code>(ty, core::mem::size_of::<Code>())?;
        roots.set(1, code.value(rt));
        code.user_created.set(true);
        set_frame_shape(
            code,
            [
                unit.argcount,
                unit.posonly,
                unit.kwonly,
                unit.nlocals,
                unit.framesize,
            ],
            unit.flags,
            unit.first_line,
            unit.docstring,
        );
        code.cold_counter.set(cold);
        let call = unit
            .sites
            .call
            .iter()
            .map(|site| site.kwnames.map_or(NO_KWNAMES, ConstIdx::raw))
            .collect::<Vec<_>>();
        let tops = Part::Slice(&unit.live_tops);
        let parts = BlockParts {
            consts: &roots[2..],
            canon: Part::Slice(&unit.code),
            slot_names: Part::Slice(&unit.slot_names),
            virtual_tuples: Part::Slice(&unit.virtual_tuples),
            membership: Part::Slice(&unit.membership),
            cells: Part::Slice(&unit.cells),
            exceptions: Part::Slice(&unit.exceptions),
            positions: BlockPositions::Wide(Part::Slice(&unit.positions)),
            loops: Part::Slice(&unit.loops),
            attr_names: Part::Slice(&unit.sites.attr),
            field_sites: Part::Slice(&unit.sites.fields),
            global_names: Part::Slice(&unit.sites.global),
            call_kwnames: super::CallNames::Indices(Part::Slice(&call)),
            item_count: unit.sites.item,
            steps: compiler::step_sites(&unit.code),
            iter_kinds: Part::Slice(&unit.sites.iter),
            tops: if u8::try_from(unit.framesize).is_ok() {
                Tops::Narrowing(tops)
            } else {
                Tops::Wide(tops)
            },
        };
        build_block(rt, code, &parts, counters)?;
        code.name.set(rt, code, fields[11]);
        code.qualname.set(rt, code, fields[12]);
        code.filename.set(rt, code, fields[10]);
        code.names.set(rt, code, roots[0]);
        code.set_intrinsic_constants(intrinsics.into_boxed_slice());
        code.analyses().wire_linetable.set(rt, code, fields[14]);
        if !cell_order.is_empty() && cell_order != cellvar_indices(code) {
            let _ = code
                .analyses()
                .wire_cellvars
                .set(cell_order.into_boxed_slice());
        }
        Ok(code.value(rt))
    })
    .map_err(|_| vm.rt.raise(Exc::MemoryError, ErrArg::Empty))?
}
