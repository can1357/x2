//! The stdlib `dis` over x2 code objects (ADR 0094): every canonical x2 instruction is
//! presented as the CPython 3.15 instruction that performs the same operation, so `dis`,
//! `pdb`, `inspect` and `modulefinder` work on x2 code without CPython bytecode.
//!
//! [`install`] replaces the `dis` entry points that decode `co_code`; each serves the code
//! objects x2 compiled and hands anything else (stand-ins, raw CPython bytes) to the function
//! it replaced. The view's rows are computed from the code tables without allocating; `dis`'s
//! own `ArgResolver`, `Instruction`, `Positions` and `Formatter` turn them into Python objects
//! and text.

use abi::{BranchSense, CmpFlags, CmpOp, Ins, Op, Operands, Role, Value, Wide};
use compiler::opflags::{
    FORMAT_HAS_SPEC, IMPORT_LEVEL_SHIFT, IMPORT_MODE_MASK, RAISE_CAUSE, RAISE_EXC, SUPER_TWO_ARGS,
    YIELD_DELEGATED,
};
use compiler::{CellSource, IterSite, MembershipRegion};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, PyResult, Rt, attribute, container, int, intern, number};
use vm::callables::{LocalPlus, locals_plus, name_indices, visible_consts};
use vm::code::{Code, class_pattern, opaque_code};
use vm::{StateKey, VmThread};

/// Per-interpreter dict: the `dis` module the view is installed in (under `"module"`) and the
/// functions the view replaced (under their names, `Bytecode` methods as `"Bytecode.NAME"`).
static DIS_STATE: StateKey = StateKey::new("_x2.dis_view");

/// `dis` functions the view replaces, with the `_x2` natives that replace them.
const FUNCTIONS: [(&str, &str); 6] = [
    ("get_instructions", "_dis_get_instructions"),
    ("disassemble", "_dis_disassemble"),
    ("findlabels", "_dis_findlabels"),
    ("_parse_exception_table", "_dis_parse_exception_table"),
    ("_find_imports", "_dis_find_imports"),
    ("_find_store_names", "_dis_find_store_names"),
];

/// `dis.Bytecode` methods the view replaces: method name, `_x2` native, state key.
const METHODS: [(&str, &str, &str); 2] = [
    ("__iter__", "_dis_bytecode_iter", "Bytecode.__iter__"),
    ("dis", "_dis_bytecode_dis", "Bytecode.dis"),
];

/// Installs the view into the freshly executed stdlib `dis` module `module`; `x2` is the
/// `_x2` module holding the natives.
pub(super) fn install(rt: &mut Rt, x2: Value, module: Value) -> PyResult<()> {
    let state = dict::new(rt)?;
    let table = Gc::<Dict>::exact(state).expect("a dict");
    let key = intern::intern_static(rt, "module")?;
    dict::setitem(rt, table, key, module)?;
    for (name, native) in FUNCTIONS {
        let key = intern::intern_static(rt, name)?;
        let original = attribute::getattr(rt, module, key)?;
        dict::setitem(rt, table, key, original)?;
        let native = intern::intern_static(rt, native)?;
        let replacement = attribute::getattr(rt, x2, native)?;
        attribute::setattr(rt, module, key, replacement)?;
        if name == "disassemble" {
            // `disco = disassemble` was bound when `dis.py` executed.
            let alias = intern::intern_static(rt, "disco")?;
            attribute::setattr(rt, module, alias, replacement)?;
        }
    }
    // SAFETY: natives receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "functools")?;
    let functools = vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )?;
    let rt = &mut vm.rt;
    let key = intern::intern_static(rt, "partialmethod")?;
    let partialmethod = attribute::getattr(rt, functools, key)?;
    let key = intern::intern_static(rt, "Bytecode")?;
    let bytecode = attribute::getattr(rt, module, key)?;
    for (method, native, state_key) in METHODS {
        let key = intern::intern_static(rt, method)?;
        let original = attribute::getattr(rt, bytecode, key)?;
        let saved = intern::intern_static(rt, state_key)?;
        dict::setitem(rt, table, saved, original)?;
        let native = intern::intern_static(rt, native)?;
        let native = attribute::getattr(rt, x2, native)?;
        // A builtin function does not bind `self`; `partialmethod` passes it.
        let replacement = rt.call(partialmethod, &[native])?;
        attribute::setattr(rt, bytecode, key, replacement)?;
    }
    vm.set_state(&DIS_STATE, state);
    Ok(())
}

/// Entry `key` of the view's state ([`DIS_STATE`]).
fn state_item(rt: &mut Rt, key: &'static str) -> PyResult<Value> {
    // SAFETY: natives receive the current interpreter's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let state = vm.state(&DIS_STATE);
    let rt = &mut vm.rt;
    let Some(table) = Gc::<Dict>::exact(state) else {
        return Err(rt.raise(Exc::RuntimeError, "the dis module is not loaded"));
    };
    let name = intern::intern_static(rt, key)?;
    dict::lookup(rt, table, name)?
        .ok_or_else(|| rt.raise(Exc::RuntimeError, "the dis module is not loaded"))
}

/// `obj.name`.
fn get(rt: &mut Rt, obj: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, obj, key)
}

/// `obj.name(*args)`.
fn call_method(rt: &mut Rt, obj: Value, name: &'static str, args: &[Value]) -> PyResult<Value> {
    let method = get(rt, obj, name)?;
    rt.call(method, args)
}

/// `obj` as code x2 compiled: `None` for anything else, stand-ins built from foreign
/// bytecode included.
fn compiled(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Code>>> {
    let code = Gc::<Code>::downcast(obj).filter(|code| code.stand_in().is_none());
    if let Some(code) = code {
        vm::code::prepare_rt(rt, code)?;
    }
    Ok(code)
}

/// Raises CPython's error when more than `most` arguments are positional.
fn check_positional(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    most: usize,
) -> PyResult<()> {
    let keywords = Gc::<Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional <= most {
        return Ok(());
    }
    let expected = if most == 1 {
        "1 positional argument".to_owned()
    } else {
        format!("from 1 to {most} positional arguments")
    };
    Err(rt.raise(
        Exc::TypeError,
        format!("{function}() takes {expected} but {positional} were given"),
    ))
}

/// An int argument (`default` when omitted or `None`).
fn int_or(rt: &mut Rt, value: Value, default: i64) -> PyResult<i64> {
    if value.is_unbound() || value.is_none() {
        return Ok(default);
    }
    let exact = number::index(rt, value)?;
    int::to_i64(exact).ok_or_else(|| rt.raise(Exc::OverflowError, "Python int too large"))
}

/// A truth-value argument (`false` when omitted).
fn flag(rt: &mut Rt, value: Value) -> PyResult<bool> {
    if value.is_unbound() {
        return Ok(false);
    }
    number::truthy(rt, value)
}

/// One decoded canonical x2 instruction.
#[derive(Clone, Copy)]
struct Decoded {
    /// Word of the `WIDE` prefix, or of the core word without one.
    start: usize,
    /// Word of the core instruction.
    core: usize,
    /// Word after the instruction, its X word included.
    next: usize,
    /// The canonical opcode.
    op: Op,
    a: usize,
    b: usize,
    c: usize,
    d: usize,
    /// D sign-extended.
    sd: isize,
    /// The X word, for opcodes that have one.
    x: Option<Ins>,
}

impl Decoded {
    /// The word this instruction's jump goes to, if it has a jump operand.
    fn jump(&self) -> Option<usize> {
        let info = self.op.info();
        let displacement = if info.x == Some(Role::Jump) {
            self.x?.x_displacement()
        } else if matches!(info.operands, Operands::Ad { d: Role::Jump, .. }) {
            self.sd
        } else {
            return None;
        };
        self.next.checked_add_signed(displacement)
    }

    /// The jump target of the view's jump instructions (the x2 jumps the view presents as
    /// CPython jumps), as a word.
    fn view_jump(&self) -> Option<usize> {
        match self.op {
            Op::BR_TRUE
            | Op::BR_FALSE
            | Op::JMP
            | Op::BR_CMP_VV
            | Op::BR_CMP_VK
            | Op::ITER_NEXT
            | Op::SEND => self.jump(),
            _ => None,
        }
    }

    /// The X word's payload.
    fn x_payload(&self) -> Option<usize> {
        self.x.map(|x| x.bits() as usize)
    }
}

/// The canonical instructions of `words`; decoding stops at the first word that does not
/// start a whole instruction (only foreign opaque bytes contain one).
fn decode(words: &[Ins]) -> Vec<Decoded> {
    let mut decoded = Vec::new();
    let mut pc = 0;
    while pc < words.len() {
        let start = pc;
        let Some((word, wide, prefix)) = Wide::split(&words[pc..]) else { break };
        pc += prefix;
        let Some(op) = word.op() else { break };
        if word.prefix_words() != 0 || pc + op.words() > words.len() {
            break;
        }
        let core = pc;
        pc += op.words();
        decoded.push(Decoded {
            start,
            core,
            next: pc,
            op: op.canonical(),
            a: wide.map_or_else(|| word.a(), Wide::a),
            b: wide.map_or_else(|| word.b(), Wide::b),
            c: wide.map_or_else(|| word.c(), Wide::c),
            d: wide.map_or_else(|| word.d(), Wide::d),
            sd: wide.map_or_else(|| word.sd(), Wide::sd),
            x: (op.x_words() != 0).then(|| words[pc - 1]),
        });
    }
    decoded
}

/// The CPython argument values of a code object's operands: `co_consts` and `co_names`
/// positions and fast-locals-plus indices.
struct Tables {
    code: Gc<Code>,
    locals: Vec<LocalPlus>,
    /// `co_consts` position of each `K` index.
    consts: Vec<Option<usize>>,
    /// `co_names` position of each names-tuple index.
    names: Vec<Option<usize>>,
}

impl Tables {
    fn new(code: Gc<Code>) -> Self {
        let mut consts = vec![None; code.consts().len()];
        for (position, index) in visible_consts(code).into_iter().enumerate() {
            consts[index] = Some(position);
        }
        let count = Gc::<Tuple>::exact(code.names()).map_or(0, tuple::len);
        let mut names = vec![None; count];
        for (position, index) in name_indices(code).into_iter().enumerate() {
            names[index] = Some(position);
        }
        Self {
            code,
            locals: locals_plus(code),
            consts,
            names,
        }
    }

    /// The `co_consts` position of `K[index]`.
    fn constant(&self, index: usize) -> Option<i64> {
        self.consts
            .get(index)
            .copied()
            .flatten()
            .map(|position| position as i64)
    }

    /// The `co_names` position of names-tuple entry `index`.
    fn name(&self, index: usize) -> Option<i64> {
        self.names
            .get(index)
            .copied()
            .flatten()
            .map(|position| position as i64)
    }

    /// The `co_names` position of attribute site `site`'s name.
    fn attr(&self, site: usize) -> Option<i64> {
        self.name(self.code.site_names().0.get(site)?.index())
    }

    /// The `co_names` position of global site `site`'s name.
    fn global(&self, site: usize) -> Option<i64> {
        self.name(self.code.site_names().1.get(site)?.index())
    }

    /// The fast-locals-plus index of frame slot `slot`: a `co_varnames` slot or a cell's.
    fn slot(&self, slot: usize) -> Option<i64> {
        let cells = self.code.cells();
        self.locals
            .iter()
            .position(|&entry| match entry {
                LocalPlus::Slot(index) => index == slot,
                LocalPlus::Cell(index) => cells[index].source == CellSource::Slot(slot as u32),
            })
            .map(|position| position as i64)
    }

    /// The fast-locals-plus index of cell `index`.
    fn cell(&self, index: usize) -> Option<i64> {
        let source = self.code.cells().get(index)?.source;
        self.locals
            .iter()
            .position(|&entry| match entry {
                LocalPlus::Cell(cell) => cell == index,
                LocalPlus::Slot(slot) => source == CellSource::Slot(slot as u32),
            })
            .map(|position| position as i64)
    }
}

/// One instruction of the view.
struct Row {
    opname: &'static str,
    arg: Option<i64>,
    /// Offset of the instruction, two bytes per word: a `WIDE` prefix's, which jumps target.
    offset: usize,
    /// The same offset (x2 has no separate `EXTENDED_ARG` instructions).
    start_offset: usize,
    /// Word whose position and line the instruction reports.
    word: usize,
    /// Offset of the jump target, for jumps.
    target: Option<usize>,
    /// Offsets `[start, end)` of the x2 instruction, on the first row presenting it.
    owner: Option<(usize, usize)>,
}

impl Row {
    /// The first (usually only) instruction presenting `ins`.
    const fn first(ins: &Decoded, opname: &'static str, arg: Option<i64>) -> Self {
        Self {
            opname,
            arg,
            offset: 2 * ins.start,
            start_offset: 2 * ins.start,
            word: ins.start,
            target: None,
            owner: Some((2 * ins.start, 2 * ins.next)),
        }
    }

    /// The second instruction presenting `ins`, at its X word.
    const fn second(ins: &Decoded, opname: &'static str, arg: Option<i64>) -> Self {
        Self::at(ins.next - 1, opname, arg)
    }

    /// An instruction at `word` that owns no x2 instruction.
    const fn at(word: usize, opname: &'static str, arg: Option<i64>) -> Self {
        Self {
            opname,
            arg,
            offset: 2 * word,
            start_offset: 2 * word,
            word,
            target: None,
            owner: None,
        }
    }

    /// This row as a jump to word `target`: CPython's relative argument, whose decoding by
    /// `ArgResolver.offset_from_jump_arg` and `Instruction.jump_target` (inline cache entries
    /// included: none after `JUMP_FORWARD`, one after the other jumps in CPython 3.15) gives
    /// the target's offset back.
    fn jumping(mut self, target: Option<usize>) -> Self {
        if let Some(target) = target {
            let target = 2 * target;
            let caches = i64::from(self.opname != "JUMP_FORWARD");
            let after = self.offset as i64 + 2 + 2 * caches;
            self.arg = Some(if self.opname == "JUMP_BACKWARD" {
                (after - target as i64) / 2
            } else {
                (target as i64 - after) / 2
            });
            self.target = Some(target);
        }
        self
    }
}

/// CPython's comparison instruction for `op`: `COMPARE_OP` with `cmp_op` index `<< 5`, the
/// outcome mask and, before a conditional jump, the bool-coercion bit; `IS_OP`/`CONTAINS_OP`
/// with the inversion flag.
const fn comparison(op: CmpOp, as_bool: bool) -> (&'static str, i64) {
    let (index, mask) = match op {
        CmpOp::Lt => (0, 2),
        CmpOp::Le => (1, 10),
        CmpOp::Eq => (2, 8),
        CmpOp::Ne => (3, 7),
        CmpOp::Gt => (4, 4),
        CmpOp::Ge => (5, 12),
        CmpOp::Is => return ("IS_OP", 0),
        CmpOp::IsNot => return ("IS_OP", 1),
        CmpOp::In => return ("CONTAINS_OP", 0),
        CmpOp::NotIn => return ("CONTAINS_OP", 1),
    };
    (
        "COMPARE_OP",
        (index << 5) | mask | if as_bool { 16 } else { 0 },
    )
}

/// The `_nb_ops` index of an x2 arithmetic opcode (VV, VK, KV and in-place families), or
/// `None` for other opcodes.
fn binary_op(op: Op) -> Option<i64> {
    /// `_nb_ops` index by position in x2's arithmetic families: add, sub, mul, matmul,
    /// truediv, floordiv, mod, pow, lshift, rshift, and, xor, or.
    const NB: [i64; 13] = [0, 10, 5, 4, 11, 2, 6, 8, 3, 9, 1, 12, 7];
    let byte = op as u8;
    let position = usize::from(byte & 0x0f);
    if !(0x70..=0xbc).contains(&byte) || position >= NB.len() {
        return None;
    }
    // The in-place families (0xa0, 0xb0) follow the binary ones in `_nb_ops`.
    Some(NB[position] + if byte >= 0xa0 { 13 } else { 0 })
}

/// The CPython 3.15 opname `dis` presents for the x2 instruction covering word `pc` of `code`.
///
/// The first of two when the instruction presents as two; `_remote_debugging` reports it as
/// a frame's opcode (ADR 0122). Reads the code only and allocates nothing on the heap.
pub fn opname_at(code: Gc<Code>, pc: u32) -> Option<&'static str> {
    let offset = 2 * pc as usize;
    rows(code)
        .into_iter()
        .find(|row| {
            row.owner
                .is_some_and(|(start, end)| (start..end).contains(&offset))
        })
        .map(|row| row.opname)
}

/// The view of `code`, in offset order.
fn rows(code: Gc<Code>) -> Vec<Row> {
    let tables = Tables::new(code);
    let decoded = decode(code.canon());
    let mut rows = Vec::with_capacity(decoded.len());
    let covered = prologue(&tables, &decoded, &mut rows);
    let mut regions = code.membership().iter().peekable();
    let mut skip_to = 0;
    for ins in &decoded[covered..] {
        if ins.start < skip_to {
            continue;
        }
        if let Some(region) = regions.next_if(|region| region.start as usize == ins.start) {
            present_membership(region, &mut rows);
            skip_to = region.end as usize;
            continue;
        }
        project(&tables, ins, &mut rows);
    }
    rows
}

/// Presents a lowered membership region (codegen.md §2.2.3, ADR 0230) as CPython compiles
/// the test once its items are loaded: `BUILD_TUPLE n`, `CONTAINS_OP 0|1` and, in a
/// condition, `POP_JUMP_IF_TRUE`/`FALSE`, on the region's first words. `CONTAINS_OP` owns
/// the whole region: an equality check that raises is CPython's `CONTAINS_OP` raising.
fn present_membership(region: &MembershipRegion, rows: &mut Vec<Row>) {
    let start = region.start as usize;
    rows.push(Row::at(start, "BUILD_TUPLE", Some(i64::from(region.items))));
    let mut contains = Row::at(start + 1, "CONTAINS_OP", Some(i64::from(region.negated)));
    contains.owner = Some((2 * start, 2 * region.end as usize));
    rows.push(contains);
    if let Some(jump) = region.jump {
        let opname = if jump.if_true {
            "POP_JUMP_IF_TRUE"
        } else {
            "POP_JUMP_IF_FALSE"
        };
        rows.push(Row::at(start + 2, opname, None).jumping(Some(jump.target as usize)));
    }
}

/// Presents the prologue (`ENTER`, the `MAKE_CELL`s after it and a resumable code object's
/// `RESUME`) in CPython's order over the same offsets: the `MAKE_CELL`s, `RETURN_GENERATOR`
/// for resumable code, then `RESUME 0`. Returns how many instructions it covered.
fn prologue(tables: &Tables, decoded: &[Decoded], rows: &mut Vec<Row>) -> usize {
    if decoded.first().is_none_or(|ins| ins.op != Op::ENTER) {
        return 0;
    }
    let cells = decoded[1..]
        .iter()
        .take_while(|ins| ins.op == Op::MAKE_CELL)
        .count();
    let resume = tables.code.is_resumable()
        && decoded
            .get(1 + cells)
            .is_some_and(|ins| ins.op == Op::RESUME);
    let mut presented: Vec<(&'static str, Option<i64>)> = decoded[1..=cells]
        .iter()
        .map(|ins| ("MAKE_CELL", tables.slot(ins.a)))
        .collect();
    if resume {
        presented.push(("RETURN_GENERATOR", None));
    }
    presented.push(("RESUME", Some(0)));
    let covered = presented.len();
    for (ins, (opname, arg)) in decoded.iter().zip(presented) {
        rows.push(Row::first(ins, opname, arg));
    }
    covered
}

/// Appends the instructions presenting `ins` (ADR 0094's table).
fn project(t: &Tables, ins: &Decoded, rows: &mut Vec<Row>) {
    let first = |opname, arg| Row::first(ins, opname, arg);
    let row = match ins.op {
        Op::MOVE => match (t.slot(ins.a), t.slot(ins.d)) {
            (Some(target), _) => first("STORE_FAST", Some(target)),
            (None, Some(source)) => first("LOAD_FAST", Some(source)),
            (None, None) => first("COPY", Some(1)),
        },
        Op::CLEAR | Op::DELETE_LOCAL => t.slot(ins.a).map_or_else(
            || first("POP_TOP", None),
            |slot| first("DELETE_FAST", Some(slot)),
        ),
        Op::LOAD_LOCAL => t.slot(ins.d).map_or_else(
            || first("COPY", Some(1)),
            |slot| first("LOAD_FAST_CHECK", Some(slot)),
        ),
        Op::LOAD_CONST => first("LOAD_CONST", t.constant(ins.d)),
        // `_common_constants`: None is 7, True 9, False 10, -1 11.
        Op::LOAD_SMALLINT if ins.sd == -1 => first("LOAD_COMMON_CONSTANT", Some(11)),
        Op::LOAD_SMALLINT => first("LOAD_SMALL_INT", Some(ins.sd as i64)),
        Op::LOAD_NONE => first("LOAD_COMMON_CONSTANT", Some(7)),
        Op::LOAD_BOOL => first(
            "LOAD_COMMON_CONSTANT",
            Some(if ins.d == 1 { 9 } else { 10 }),
        ),
        Op::LOAD_COMMON_CONST => first("LOAD_COMMON_CONSTANT", Some(ins.d as i64)),
        Op::LOAD_CELL => first("LOAD_DEREF", t.cell(ins.d)),
        Op::STORE_CELL => first("STORE_DEREF", t.cell(ins.a)),
        Op::DELETE_CELL => first("DELETE_DEREF", t.cell(ins.a)),
        Op::CELL_REF => first("LOAD_FAST", t.cell(ins.d)),
        Op::MAKE_CELL => first("MAKE_CELL", t.slot(ins.a)),
        Op::LOAD_GLOBAL => first("LOAD_GLOBAL", t.global(ins.d).map(|name| name << 1)),
        Op::STORE_GLOBAL => first("STORE_GLOBAL", t.global(ins.d)),
        Op::DELETE_GLOBAL => first("DELETE_GLOBAL", t.global(ins.d)),
        Op::LOAD_NAME => first("LOAD_NAME", t.name(ins.d)),
        Op::STORE_NAME => first("STORE_NAME", t.name(ins.d)),
        Op::DELETE_NAME => first("DELETE_NAME", t.name(ins.d)),
        Op::LOAD_ATTR => first("LOAD_ATTR", t.attr(ins.c).map(|name| name << 1)),
        Op::LOAD_METHOD => first("LOAD_ATTR", t.attr(ins.c).map(|name| (name << 1) | 1)),
        Op::STORE_ATTR => first("STORE_ATTR", t.attr(ins.c)),
        Op::DELETE_ATTR => first("DELETE_ATTR", t.attr(ins.c)),
        Op::LOAD_SUPER_ATTR | Op::LOAD_SUPER_METHOD => {
            let two_args = ins
                .x_payload()
                .is_some_and(|flags| flags & SUPER_TWO_ARGS as usize != 0);
            let method = ins.op == Op::LOAD_SUPER_METHOD;
            first(
                "LOAD_SUPER_ATTR",
                t.attr(ins.c)
                    .map(|name| (name << 2) | (i64::from(two_args) << 1) | i64::from(method)),
            )
        }
        Op::LOAD_FROM_DICT_OR_GLOBALS => first("LOAD_FROM_DICT_OR_GLOBALS", t.name(ins.c)),
        Op::LOAD_FROM_DICT_OR_DEREF => first("LOAD_FROM_DICT_OR_DEREF", t.cell(ins.c)),
        Op::IMPORT_NAME => {
            let mode = i64::from(ins.c as u32 & IMPORT_MODE_MASK);
            first(
                "IMPORT_NAME",
                ins.x_payload()
                    .and_then(|name| t.name(name))
                    .map(|name| (name << 2) | mode),
            )
        }
        Op::IMPORT_FROM => first("IMPORT_FROM", t.name(ins.d)),
        // `_intrinsic_1_descs`: INTRINSIC_IMPORT_STAR is 2, INTRINSIC_UNARY_POSITIVE 5.
        Op::IMPORT_STAR => first("CALL_INTRINSIC_1", Some(2)),
        Op::POS => first("CALL_INTRINSIC_1", Some(5)),
        Op::NEG => first("UNARY_NEGATIVE", None),
        Op::INVERT => first("UNARY_INVERT", None),
        Op::NOT => first("UNARY_NOT", None),
        Op::BOOL => first("TO_BOOL", None),
        Op::GET_ITEM | Op::GET_ITEM_K => first("BINARY_OP", Some(26)),
        Op::SET_ITEM | Op::SET_ITEM_K => first("STORE_SUBSCR", None),
        Op::DEL_ITEM => first("DELETE_SUBSCR", None),
        Op::CMP_EQ
        | Op::CMP_NE
        | Op::CMP_LT
        | Op::CMP_LE
        | Op::CMP_GT
        | Op::CMP_GE
        | Op::CMP_IS
        | Op::CMP_IS_NOT
        | Op::CMP_IN
        | Op::CMP_NOT_IN
        | Op::CMP_K => {
            let op = if ins.op == Op::CMP_K {
                ins.x_payload()
                    .and_then(|x| CmpFlags::from_u8(x as u8))
                    .map(CmpFlags::op)
            } else {
                CmpOp::from_u8(ins.op as u8 - Op::CMP_EQ as u8)
            };
            let Some(op) = op else {
                return;
            };
            let (opname, arg) = comparison(op, false);
            first(opname, Some(arg))
        }
        Op::BR_TRUE => first("POP_JUMP_IF_TRUE", None).jumping(ins.view_jump()),
        Op::BR_FALSE => first("POP_JUMP_IF_FALSE", None).jumping(ins.view_jump()),
        Op::JMP => {
            let target = ins.view_jump();
            let opname = if target.is_some_and(|target| target > ins.core) {
                "JUMP_FORWARD"
            } else {
                "JUMP_BACKWARD"
            };
            first(opname, None).jumping(target)
        }
        Op::BR_CMP_VV | Op::BR_CMP_VK => {
            let Some(flags) = CmpFlags::from_u8(ins.c as u8) else {
                return;
            };
            let target = ins.view_jump();
            let if_true = flags.sense() == BranchSense::IfTrue;
            let against_none = ins.op == Op::BR_CMP_VK
                && !flags.constant_left()
                && matches!(flags.op(), CmpOp::Is | CmpOp::IsNot)
                && t.code
                    .consts()
                    .get(ins.b)
                    .is_some_and(|value| value.is_none());
            if against_none {
                let if_none = (flags.op() == CmpOp::Is) == if_true;
                let opname = if if_none {
                    "POP_JUMP_IF_NONE"
                } else {
                    "POP_JUMP_IF_NOT_NONE"
                };
                rows.push(first(opname, None).jumping(target));
                return;
            }
            let (opname, arg) = comparison(flags.op(), true);
            rows.push(first(opname, Some(arg)));
            let opname = if if_true {
                "POP_JUMP_IF_TRUE"
            } else {
                "POP_JUMP_IF_FALSE"
            };
            Row::second(ins, opname, None).jumping(target)
        }
        Op::GET_ITER => {
            let yield_from = ins.x_payload().is_some_and(|site| {
                site < t.code.iter_site_count()
                    && t.code.iter_site_kind(site) == IterSite::YieldFrom
            });
            first("GET_ITER", Some(if yield_from { 3 } else { 0 }))
        }
        Op::GET_AITER => first("GET_AITER", None),
        Op::ITER_NEXT => first("FOR_ITER", None).jumping(ins.view_jump()),
        Op::AITER_NEXT => first("GET_ANEXT", None),
        Op::SEND => first("SEND", None).jumping(ins.view_jump()),
        Op::GET_AWAITABLE => first("GET_AWAITABLE", Some(0)),
        Op::YIELD => first(
            "YIELD_VALUE",
            Some(i64::from(ins.c as u32 == YIELD_DELEGATED)),
        ),
        Op::ENTER | Op::RESUME => first("RESUME", Some(0)),
        Op::RETURN | Op::RETURN_NONE => first("RETURN_VALUE", None),
        Op::RAISE => {
            let flags = ins.c as u32;
            let arg = i64::from(flags & RAISE_EXC != 0) + i64::from(flags & RAISE_CAUSE != 0);
            first("RAISE_VARARGS", Some(arg))
        }
        Op::ASSERT_FAIL => first("RAISE_VARARGS", Some(1)),
        Op::RERAISE => first("RERAISE", Some(ins.d as i64)),
        Op::EXC_ENTER => first("PUSH_EXC_INFO", None),
        Op::EXC_LEAVE => first("POP_EXCEPT", None),
        Op::EXC_MATCH => first("CHECK_EXC_MATCH", None),
        Op::EXC_GROUP_SPLIT => first("CHECK_EG_MATCH", None),
        // `_intrinsic_2_descs`: INTRINSIC_PREP_RERAISE_STAR is 1.
        Op::EXC_GROUP_MERGE => first("CALL_INTRINSIC_2", Some(1)),
        // `_special_method_names`: __enter__, __exit__, __aenter__, __aexit__.
        Op::WITH_ENTER => first("LOAD_SPECIAL", Some(0)),
        Op::WITH_EXIT => first("LOAD_SPECIAL", Some(1)),
        Op::ASYNC_WITH_ENTER => first("LOAD_SPECIAL", Some(2)),
        Op::ASYNC_WITH_EXIT => first("LOAD_SPECIAL", Some(3)),
        Op::BUILD_LIST => first("BUILD_LIST", Some(ins.c as i64)),
        Op::BUILD_TUPLE => first("BUILD_TUPLE", Some(ins.c as i64)),
        Op::BUILD_SET => first("BUILD_SET", Some(ins.c as i64)),
        Op::BUILD_DICT | Op::BUILD_DICT_SHAPE => first("BUILD_MAP", Some(ins.c as i64)),
        Op::BUILD_STR => first("BUILD_STRING", Some(ins.c as i64)),
        Op::BUILD_SLICE => first("BUILD_SLICE", Some(ins.c as i64)),
        Op::BUILD_TEMPLATE => first("BUILD_TEMPLATE", None),
        Op::BUILD_INTERPOLATION => {
            let flags = ins.c as u32;
            let spec = i64::from(flags & FORMAT_HAS_SPEC != 0);
            first(
                "BUILD_INTERPOLATION",
                Some((i64::from(flags & 3) << 2) | 2 | spec),
            )
        }
        // Stack positions have no register equivalent: the view says 1.
        Op::LIST_APPEND => first("LIST_APPEND", Some(1)),
        Op::SET_ADD => first("SET_ADD", Some(1)),
        Op::DICT_SET => first("MAP_ADD", Some(1)),
        Op::LIST_EXTEND => first("LIST_EXTEND", Some(1)),
        Op::SET_UPDATE => first("SET_UPDATE", Some(1)),
        Op::DICT_UPDATE => first("DICT_UPDATE", Some(1)),
        Op::DICT_MERGE => first("DICT_MERGE", Some(1)),
        Op::COPY_RANGE => first("COPY", Some(1)),
        Op::UNPACK => first("UNPACK_SEQUENCE", Some(ins.c as i64)),
        Op::UNPACK_EX => {
            let after = ins.x_payload().unwrap_or(0) as i64;
            first("UNPACK_EX", Some(ins.c as i64 | (after << 8)))
        }
        Op::FORMAT_VALUE => {
            let flags = ins.x_payload().unwrap_or(0) as u32;
            let format = if flags & FORMAT_HAS_SPEC == 0 {
                "FORMAT_SIMPLE"
            } else {
                "FORMAT_WITH_SPEC"
            };
            let conversion = flags & 3;
            if conversion == 0 {
                first(format, None)
            } else {
                rows.push(first("CONVERT_VALUE", Some(i64::from(conversion))));
                Row::second(ins, format, None)
            }
        }
        Op::MAKE_FUNCTION => first("MAKE_FUNCTION", None),
        Op::LOAD_BUILD_CLASS => first("LOAD_BUILD_CLASS", None),
        Op::LOAD_LOCALS => first("LOAD_LOCALS", None),
        Op::MATCH_SEQUENCE => first("MATCH_SEQUENCE", None),
        Op::MATCH_MAPPING => first("MATCH_MAPPING", None),
        Op::MATCH_KEYS => first("MATCH_KEYS", None),
        Op::MATCH_CLASS => {
            let positional = ins
                .x_payload()
                .and_then(|index| t.code.consts().get(index).copied())
                .filter(|&spec| Gc::<Tuple>::exact(spec).is_some())
                .map(|spec| class_pattern(spec).0 as i64);
            first("MATCH_CLASS", positional)
        }
        Op::GET_LEN => first("GET_LEN", None),
        Op::CALL_METHOD
            if ins
                .x_payload()
                .is_some_and(|site| !t.code.call_kwnames(site).is_none()) =>
        {
            first("CALL_KW", Some(ins.c as i64))
        }
        Op::CALL | Op::CALL_METHOD => first("CALL", Some(ins.c as i64)),
        Op::CALL_KW => first("CALL_KW", Some(ins.c as i64)),
        Op::CALL_EX => first("CALL_FUNCTION_EX", None),
        op => binary_op(op).map_or_else(
            || first("NOP", None),
            |index| first("BINARY_OP", Some(index)),
        ),
    };
    rows.push(row);
}

/// The view's instructions of `code` as a list of `dis.Instruction`s, with the rows and the
/// number of labels. Labels number the jump targets and, with `entries` (a sequence of
/// `_ExceptionTableEntry`), the exception-table boundaries, which get their `start_label`,
/// `end_label` and `target_label` as `_make_labels_map` sets them.
fn build(
    rt: &mut Rt,
    module: Value,
    code: Gc<Code>,
    co: Value,
    line_offset: i64,
    entries: Option<Value>,
) -> PyResult<(Value, Vec<Row>, usize)> {
    let rows = rows(code);
    let mut labels: Vec<usize> = rows.iter().filter_map(|row| row.target).collect();
    if let Some(entries) = entries {
        let iterator = container::iter(rt, entries)?;
        while let Some(entry) = container::next(rt, iterator)? {
            for field in ["start", "end", "target"] {
                let value = get(rt, entry, field)?;
                if let Some(offset) =
                    int::to_i64(value).and_then(|value| usize::try_from(value).ok())
                {
                    labels.push(offset);
                }
            }
        }
    }
    labels.sort_unstable();
    labels.dedup();
    let labels_map = dict::new(rt)?;
    let table = Gc::<Dict>::exact(labels_map).expect("a dict");
    for (index, &offset) in labels.iter().enumerate() {
        let key = int::from_i64(rt, offset as i64)?;
        let label = int::from_i64(rt, index as i64 + 1)?;
        dict::setitem(rt, table, key, label)?;
    }
    if let Some(entries) = entries {
        let iterator = container::iter(rt, entries)?;
        while let Some(entry) = container::next(rt, iterator)? {
            for (field, label_field) in [
                ("start", "start_label"),
                ("end", "end_label"),
                ("target", "target_label"),
            ] {
                let offset = get(rt, entry, field)?;
                let label = dict::lookup(rt, table, offset)?.unwrap_or(Value::NONE);
                let key = intern::intern_static(rt, label_field)?;
                attribute::setattr(rt, entry, key, label)?;
            }
        }
    }
    let consts = get(rt, co, "co_consts")?;
    let names = get(rt, co, "co_names")?;
    let varname = get(rt, co, "_varname_from_oparg")?;
    let resolver = call_method(
        rt,
        module,
        "ArgResolver",
        &[consts, names, varname, labels_map],
    )?;
    let resolve = get(rt, resolver, "get_argval_argrepr")?;
    let instruction = get(rt, module, "Instruction")?;
    let positions = get(rt, module, "Positions")?;
    let opmap = get(rt, module, "_all_opmap")?;
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<List>::exact(result).expect("a list");
    let shown = code.shown_locations();
    for row in &rows {
        let opname = intern::intern_static(rt, row.opname)?;
        let opcode = container::getitem(rt, opmap, opname)?;
        let arg = row
            .arg
            .map_or(Ok(Value::NONE), |arg| int::from_i64(rt, arg))?;
        let offset = int::from_i64(rt, row.offset as i64)?;
        let resolved = rt.call(resolve, &[opcode, arg, offset])?;
        let Some(resolved) = Gc::<Tuple>::exact(resolved).filter(|pair| tuple::len(*pair) == 2)
        else {
            return Err(rt.raise(
                Exc::TypeError,
                "ArgResolver.get_argval_argrepr() must return a pair",
            ));
        };
        let start_offset = int::from_i64(rt, row.start_offset as i64)?;
        let location = shown[row.word];
        let starts_line = row.word == 0 || shown[row.word - 1].line != location.line;
        let line_number = if location.line == 0 {
            Value::NONE
        } else {
            int::from_i64(rt, i64::from(location.line) + line_offset)?
        };
        let label = dict::lookup(rt, table, offset)?.unwrap_or(Value::NONE);
        let mut fields = [Value::NONE; 4];
        if location.line != 0 {
            for (field, value) in fields.iter_mut().zip([
                location.line,
                location.end_line,
                location.col,
                location.end_col,
            ]) {
                *field = int::from_i64(rt, i64::from(value))?;
            }
        }
        let position = rt.call(positions, &fields)?;
        let made = rt.call(
            instruction,
            &[
                opname,
                opcode,
                arg,
                tuple::item(resolved, 0),
                tuple::item(resolved, 1),
                offset,
                start_offset,
                Value::from_bool(starts_line),
                line_number,
                label,
                position,
                Value::NONE,
            ],
        )?;
        list::append(rt, list, made)?;
    }
    Ok((result, rows, labels.len()))
}

/// `{offset: line}` for the first word of every run of words on one line, as
/// `dict(dis.findlinestarts(co))` (`None` for words without a line).
fn line_starts(rt: &mut Rt, code: Gc<Code>) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let table = Gc::<Dict>::exact(result).expect("a dict");
    let mut previous = None;
    for (pc, location) in code.shown_locations().iter().enumerate() {
        let line = location.line;
        if previous == Some(line) {
            continue;
        }
        previous = Some(line);
        let key = int::from_i64(rt, 2 * pc as i64)?;
        let value = if line == 0 {
            Value::NONE
        } else {
            int::from_i64(rt, i64::from(line))?
        };
        dict::setitem(rt, table, key, value)?;
    }
    Ok(result)
}

/// x2's handler table as `dis._ExceptionTableEntry(start, end, target, depth, lasti)`s in
/// offsets; a register machine has no stack depth to restore and no `lasti` to push.
fn exception_entries(rt: &mut Rt, module: Value, code: Gc<Code>) -> PyResult<Value> {
    let class = get(rt, module, "_ExceptionTableEntry")?;
    let spans: Vec<(u32, u32, u32)> = code
        .exceptions()
        .iter()
        .map(|entry| (entry.start, entry.end, entry.target))
        .collect();
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<List>::exact(result).expect("a list");
    for (start, end, target) in spans {
        let start = int::from_i64(rt, 2 * i64::from(start))?;
        let end = int::from_i64(rt, 2 * i64::from(end))?;
        let target = int::from_i64(rt, 2 * i64::from(target))?;
        let depth = int::from_i64(rt, 0)?;
        let entry = rt.call(class, &[start, end, target, depth, Value::from_bool(false)])?;
        list::append(rt, list, entry)?;
    }
    Ok(result)
}

/// What [`print_view`] prints besides the instructions.
struct Listing {
    file: Value,
    lasti: i64,
    line_offset: i64,
    show_caches: Value,
    show_offsets: bool,
    show_positions: Value,
    entries: Value,
    linestarts: Value,
}

/// Prints the view of `code` with `dis.Formatter`, as `dis.disassemble` and
/// `dis.Bytecode.dis` print CPython bytecode: the `-->` mark on the instruction presenting the
/// x2 instruction that contains offset `lasti`, then the exception table.
fn print_view(
    rt: &mut Rt,
    module: Value,
    code: Gc<Code>,
    co: Value,
    listing: &Listing,
) -> PyResult<()> {
    let (instructions, rows, label_count) = build(
        rt,
        module,
        code,
        co,
        listing.line_offset,
        Some(listing.entries),
    )?;
    let show_positions = number::truthy(rt, listing.show_positions)?;
    let lineno_width = if show_positions {
        call_method(rt, module, "_get_positions_width", &[co])?
    } else {
        call_method(rt, module, "_get_lineno_width", &[listing.linestarts])?
    };
    let offset_width = if listing.show_offsets {
        let last = (2 * code.canon().len()).saturating_sub(2).max(9999);
        last.to_string().len()
    } else {
        0
    };
    let offset_width = int::from_i64(rt, offset_width as i64)?;
    let label_width = int::from_i64(rt, 4 + label_count.to_string().len() as i64)?;
    let line_offset = int::from_i64(rt, listing.line_offset)?;
    let class = get(rt, module, "Formatter")?;
    let keyword = intern::intern_static(rt, "show_positions")?;
    let keywords = tuple::from_slice(rt, &[keyword])?;
    let formatter = rt.call_kw(
        class,
        &[
            listing.file,
            lineno_width,
            offset_width,
            label_width,
            line_offset,
            listing.show_caches,
            Value::from_bool(show_positions),
        ],
        keywords,
    )?;
    let print = get(rt, formatter, "print_instruction")?;
    let list = Gc::<List>::exact(instructions).expect("a list");
    for (index, row) in rows.iter().enumerate() {
        let Some(instruction) = list::item_at(list, index) else {
            break;
        };
        let current = row.owner.is_some_and(|(start, end)| {
            start as i64 <= listing.lasti && listing.lasti < end as i64
        });
        rt.call(print, &[instruction, Value::from_bool(current)])?;
    }
    call_method(rt, formatter, "print_exception_table", &[listing.entries])?;
    Ok(())
}

/// `dis.get_instructions(x, *, first_line=None, show_caches=None, adaptive=False)`.
pub(super) fn get_instructions(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    check_positional(rt, "get_instructions", args, names, 1)?;
    let [x, first_line, _show_caches, _adaptive] = crate::scope::bind(
        rt,
        "get_instructions",
        args,
        names,
        ["x", "first_line", "show_caches", "adaptive"],
        1,
    )?;
    let module = state_item(rt, "module")?;
    let co = call_method(rt, module, "_get_code_object", &[x])?;
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "get_instructions")?;
        return rt.call_kw(original, args, names);
    };
    let first_line = int_or(rt, first_line, i64::from(code.first_line()))?;
    let line_offset = first_line - i64::from(code.first_line());
    let (instructions, _, _) = build(rt, module, code, co, line_offset, None)?;
    container::iter(rt, instructions)
}

/// `dis.disassemble(co, lasti=-1, *, file=None, show_caches=False, adaptive=False,
/// show_offsets=False, show_positions=False)` (also `dis.disco`).
pub(super) fn disassemble(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    check_positional(rt, "disassemble", args, names, 2)?;
    let [
        co,
        lasti,
        file,
        show_caches,
        _adaptive,
        show_offsets,
        show_positions,
    ] = crate::scope::bind(
        rt,
        "disassemble",
        args,
        names,
        [
            "co",
            "lasti",
            "file",
            "show_caches",
            "adaptive",
            "show_offsets",
            "show_positions",
        ],
        1,
    )?;
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "disassemble")?;
        return rt.call_kw(original, args, names);
    };
    let module = state_item(rt, "module")?;
    let listing = Listing {
        file: if file.is_unbound() { Value::NONE } else { file },
        lasti: int_or(rt, lasti, -1)?,
        line_offset: 0,
        show_caches: if show_caches.is_unbound() {
            Value::from_bool(false)
        } else {
            show_caches
        },
        show_offsets: flag(rt, show_offsets)?,
        show_positions: if show_positions.is_unbound() {
            Value::from_bool(false)
        } else {
            show_positions
        },
        entries: exception_entries(rt, module, code)?,
        linestarts: line_starts(rt, code)?,
    };
    print_view(rt, module, code, co, &listing)?;
    Ok(Value::NONE)
}

/// `dis.Bytecode.__iter__(self)`.
pub(super) fn bytecode_iter(rt: &mut Rt, _: Value, this: Value) -> PyResult<Value> {
    let co = get(rt, this, "codeobj")?;
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "Bytecode.__iter__")?;
        return rt.call(original, &[this]);
    };
    let module = state_item(rt, "module")?;
    let line_offset = get(rt, this, "_line_offset")?;
    let line_offset = int_or(rt, line_offset, 0)?;
    let entries = get(rt, this, "exception_entries")?;
    let (instructions, _, _) = build(rt, module, code, co, line_offset, Some(entries))?;
    container::iter(rt, instructions)
}

/// `dis.Bytecode.dis(self)`: the formatted view as a string.
pub(super) fn bytecode_dis(rt: &mut Rt, _: Value, this: Value) -> PyResult<Value> {
    let co = get(rt, this, "codeobj")?;
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "Bytecode.dis")?;
        return rt.call(original, &[this]);
    };
    let module = state_item(rt, "module")?;
    let io = get(rt, module, "io")?;
    let output = call_method(rt, io, "StringIO", &[])?;
    let lasti = get(rt, this, "current_offset")?;
    let line_offset = get(rt, this, "_line_offset")?;
    let show_offsets = get(rt, this, "show_offsets")?;
    let listing = Listing {
        file: output,
        lasti: int_or(rt, lasti, -1)?,
        line_offset: int_or(rt, line_offset, 0)?,
        show_caches: get(rt, this, "show_caches")?,
        show_offsets: number::truthy(rt, show_offsets)?,
        show_positions: get(rt, this, "show_positions")?,
        entries: get(rt, this, "exception_entries")?,
        linestarts: get(rt, this, "_linestarts")?,
    };
    print_view(rt, module, code, co, &listing)?;
    call_method(rt, output, "getvalue", &[])
}

/// `dis.findlabels(code)`: for x2's opaque `co_code`, the offsets of the view's jump
/// targets in order of first use.
pub(super) fn findlabels(rt: &mut Rt, _: Value, code: Value) -> PyResult<Value> {
    let opaque = Gc::<objects::bytes::Bytes>::downcast(code)
        .and_then(|bytes| opaque_code(objects::bytes::as_bytes(&bytes)));
    let Some((words, regions)) = opaque else {
        let original = state_item(rt, "findlabels")?;
        return rt.call(original, &[code]);
    };
    let mut labels: Vec<usize> = Vec::new();
    let mut regions = regions.iter().peekable();
    let mut skip_to = 0;
    for ins in decode(&words) {
        if ins.start < skip_to {
            continue;
        }
        let target = if let Some(region) =
            regions.next_if(|region| region.start as usize == ins.start)
        {
            skip_to = region.end as usize;
            region.jump.map(|jump| 2 * jump.target as usize)
        } else {
            ins.view_jump().map(|target| 2 * target)
        };
        if let Some(target) = target
            && !labels.contains(&target)
        {
            labels.push(target);
        }
    }
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<List>::exact(result).expect("a list");
    for offset in labels {
        let offset = int::from_i64(rt, offset as i64)?;
        list::append(rt, list, offset)?;
    }
    Ok(result)
}

/// `dis._parse_exception_table(code)`: x2's handler table ([`exception_entries`]).
pub(super) fn parse_exception_table(rt: &mut Rt, _: Value, co: Value) -> PyResult<Value> {
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "_parse_exception_table")?;
        return rt.call(original, &[co]);
    };
    let module = state_item(rt, "module")?;
    exception_entries(rt, module, code)
}

/// `dis._find_imports(co)`: `(name, level, fromlist)` for every `IMPORT_NAME` whose fromlist
/// register the previous instruction loaded with a constant (CPython also requires constant
/// operands), as `modulefinder` scans code.
pub(super) fn find_imports(rt: &mut Rt, _: Value, co: Value) -> PyResult<Value> {
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "_find_imports")?;
        return rt.call(original, &[co]);
    };
    let decoded = decode(code.canon());
    // (names-tuple index, level, fromlist `K` index or `None` for `None`)
    let mut found: Vec<(usize, i64, Option<usize>)> = Vec::new();
    for (index, ins) in decoded.iter().enumerate() {
        if ins.op != Op::IMPORT_NAME {
            continue;
        }
        let Some(name) = ins.x_payload() else {
            continue;
        };
        let fromlist = match index.checked_sub(1).map(|previous| decoded[previous]) {
            Some(previous) if previous.a == ins.b && previous.op == Op::LOAD_NONE => None,
            Some(previous) if previous.a == ins.b && previous.op == Op::LOAD_CONST => {
                Some(previous.d)
            }
            _ => continue,
        };
        found.push((
            name,
            i64::from(ins.c as u32 >> IMPORT_LEVEL_SHIFT),
            fromlist,
        ));
    }
    let names = Gc::<Tuple>::exact(code.names()).expect("code names");
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<List>::exact(result).expect("a list");
    for (name, level, fromlist) in found {
        if name >= tuple::len(names) {
            continue;
        }
        let level = int::from_i64(rt, level)?;
        let fromlist = fromlist
            .and_then(|index| code.consts().get(index).copied())
            .unwrap_or(Value::NONE);
        let item = tuple::from_slice(rt, &[tuple::item(names, name), level, fromlist])?;
        list::append(rt, list, item)?;
    }
    container::iter(rt, result)
}

/// `dis._find_store_names(co)`: the name every `STORE_NAME` and `STORE_GLOBAL` stores to.
pub(super) fn find_store_names(rt: &mut Rt, _: Value, co: Value) -> PyResult<Value> {
    let Some(code) = compiled(rt, co)? else {
        let original = state_item(rt, "_find_store_names")?;
        return rt.call(original, &[co]);
    };
    let names = Gc::<Tuple>::exact(code.names()).expect("code names");
    let stores: Vec<(Op, usize)> = decode(code.canon())
        .into_iter()
        .filter(|ins| matches!(ins.op, Op::STORE_NAME | Op::STORE_GLOBAL))
        .map(|ins| (ins.op, ins.d))
        .collect();
    let result = list::from_slice(rt, &[])?;
    let list = Gc::<List>::exact(result).expect("a list");
    for (op, index) in stores {
        let name = if op == Op::STORE_NAME {
            if index >= tuple::len(names) {
                continue;
            }
            tuple::item(names, index)
        } else {
            if index >= code.global_site_count() {
                continue;
            }
            code.global_name(index)
        };
        list::append(rt, list, name)?;
    }
    container::iter(rt, result)
}
