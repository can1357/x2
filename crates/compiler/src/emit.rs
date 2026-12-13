//! The emitter: builds one code object's instructions and tables, then lays them out.
//!
//! **Line markers.** A statement that would leave its line without an instruction (`pass`, a
//! constant expression statement, `try:`, an `if`/`while` with a constant test) emits a
//! `NOP` at its position ([`Emitter::line_nop`]), as CPython does, so line events
//! (`sys.settrace`, `sys.monitoring`) fire for that line. Layout first drops every such marker
//! that marks no line of its own (`Emitter::remove_redundant_nops`, CPython's rule: one whose
//! fall-through predecessor or successor is on the same line).
//!
//! Instructions stay symbolic until [`ScratchStack::finish`]: operands are typed and checked
//! against the opcode table when emitted, jumps name [`Label`]s, and every table refers to
//! instruction positions. Layout then decides which instructions need a widening prefix
//! (growing short jumps until every displacement fits), assigns PCs and encodes the words,
//! the exception table, the position table and the loop headers. Nothing is ever patched
//! through a displacement chain. Before layout, conditional branches over a `JMP` are
//! inverted, jumps to the next instruction dropped and jump chains threaded
//! (`Emitter::optimise_jumps`).
//!
//! **Dead code.** Lowering runs for every statement and expression, so every compile-time
//! diagnostic fires as in CPython, but an instruction emitted while control cannot reach it
//! is dropped (its handle is `InsId::DEAD`). Control becomes unreachable after an
//! unconditional `JMP`, `RETURN`, `RETURN_NONE`, `RAISE`, `RERAISE` or `ASSERT_FAIL`, and
//! reachable again only when a label with a live incoming jump (or exception region, or loop
//! entry) is bound. Dropped jumps add no incoming edge, dropped back edges make no loop
//! header, and dropped instructions get no exception-table or position entries.

use core::hint::cold_path;
use std::cell::RefCell;
use std::mem;
use std::num::NonZeroU32;

use abi::{Access, BranchSense, CmpFlags, Ins, Op, Operands, Role, SiteKind, Span as Window};

use crate::code::{
    BranchHint, CallSite, CellDesc, CellIdx, CodeFlags, CodeUnit, ConstIdx, Constant,
    ExceptionEntry, Int, IterSite, LimitError, Location, MAX_FRAMESIZE, MembershipJump,
    MembershipRegion, NameIdx, PositionEntry, Sites, VirtualTuple,
};
use crate::flow::{Flow, SlotSet, merge};
use crate::operand::{Label, Operand, Reg, Site};
use crate::opflags;
use crate::pool::{ConstPool, NamePool};

/// Handle to an emitted instruction, for placing a pending destination.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct InsId(u32);

impl InsId {
    /// The handle of an instruction dropped because control could not reach it.
    pub const DEAD: Self = Self(u32::MAX);
}

/// An active exception region; [`Emitter::pop_handler`] closes it.
#[must_use = "an exception region must be popped"]
#[derive(Debug)]
pub struct Region(usize);

/// Exception regions taken off the active stack while a cleanup is emitted.
#[must_use = "suspended regions must be resumed"]
#[derive(Debug)]
pub struct Suspended(Vec<NonZeroU32>);

/// Identity and frame shape of a finished unit, besides what the emitter collected.
#[derive(Clone, Debug)]
pub struct UnitMeta {
    /// `co_name`.
    pub name: Box<str>,
    /// `co_qualname`.
    pub qualname: Box<str>,
    /// `co_filename`.
    pub filename: Box<str>,
    /// `co_firstlineno`.
    pub first_line: u32,
    /// `co_flags`.
    pub flags: CodeFlags,
    /// Positional parameters.
    pub argcount: u32,
    /// Positional-only parameters.
    pub posonly: u32,
    /// Keyword-only parameters.
    pub kwonly: u32,
    /// Fixed frame slots.
    pub nlocals: u32,
    /// Register high-water mark; the finished frame covers every slot an operand touches too.
    pub framesize: u32,
    /// Name of every fixed slot.
    pub slot_names: Vec<NameIdx>,
    /// Tuple locals reconstructed from hidden components.
    pub virtual_tuples: Vec<VirtualTuple>,
    /// Docstring constant of a function.
    pub docstring: Option<ConstIdx>,
    /// Number of JavaScript parameters preceding the first default or rest parameter.
    pub js_length: u32,
    /// Original JavaScript function source, if this unit originates in a function expression.
    pub js_source: Option<String>,
}

/// Only D and X can contain a symbolic jump. Keep its position beside the opcode:
/// layout and the CFG passes need not search or decode the four operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JumpField {
    None,
    D,
    X,
}

#[derive(Clone, Copy, Debug)]
struct Inst {
    op: Op,
    // Operand types have already been checked against the opcode. A jump stores
    // its label number rather than its (as yet unknown) displacement.
    fields: [u32; 3],
    x: u32,
    jump: JumpField,
    location: Location,
    // One-based so absence needs no extra word in every instruction.
    handler: Option<NonZeroU32>,
    flags: u8,
}

impl Inst {
    const LINE_MARKER: u8 = 1 << 0;
    const IMPLICIT_RETURN: u8 = 1 << 1;
    const HIDDEN: u8 = 1 << 2;
    /// The JS async driver may skip this jump and resume at the following instruction.
    const RESUME_SKIP: u8 = 1 << 3;
    /// Static hint: this branch is likely taken.
    const BRANCH_LIKELY: u8 = 1 << 4;
    /// Static hint: this branch is unlikely taken.
    const BRANCH_UNLIKELY: u8 = 1 << 5;

    const fn has_flag(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    const fn branch_hint(&self) -> BranchHint {
        if self.has_flag(Self::BRANCH_LIKELY) {
            BranchHint::Likely
        } else if self.has_flag(Self::BRANCH_UNLIKELY) {
            BranchHint::Unlikely
        } else {
            BranchHint::Neutral
        }
    }

    fn set_branch_hint(&mut self, hint: BranchHint) {
        self.flags &= !(Self::BRANCH_LIKELY | Self::BRANCH_UNLIKELY);
        match hint {
            BranchHint::Neutral => {}
            BranchHint::Likely => self.flags |= Self::BRANCH_LIKELY,
            BranchHint::Unlikely => self.flags |= Self::BRANCH_UNLIKELY,
        }
    }

    /// Whether control can continue to the next instruction.
    const fn falls_through(&self) -> bool {
        self.has_flag(Self::RESUME_SKIP) || !matches!(
            self.op,
            Op::JMP | Op::RETURN | Op::RETURN_NONE | Op::RAISE | Op::RERAISE | Op::ASSERT_FAIL
        )
    }

    /// Words this instruction occupies without a widening prefix.
    const fn words(&self) -> u32 {
        self.op.words() as u32
    }

    /// Words of widening prefix needed before considering the displacement of a D jump.
    fn prefix_words(&self) -> u8 {
        let [a, b, c] = self.fields;
        match self.op.info().operands {
            Operands::Abc { .. } if (b | c) > 0xffff => 2,
            Operands::Abc { .. } => u8::from((a | b | c) > 0xff),
            Operands::Ad { d, .. } => u8::from(
                a > 0xff
                    || match d {
                        Role::Jump => false,
                        Role::Imm => i16::try_from(b as i32).is_err(),
                        _ => b > 0xffff,
                    },
            ),
        }
    }

    /// The label any jump operand (D or X) targets.
    const fn jump_label(&self) -> Option<Label> {
        match self.jump {
            JumpField::None => None,
            JumpField::D => Some(Label::new(self.fields[1])),
            JumpField::X => Some(Label::new(self.x)),
        }
    }

    /// Points the jump operand at `label`.
    fn set_jump_label(&mut self, label: Label) {
        match self.jump {
            JumpField::D => self.fields[1] = label.index() as u32,
            JumpField::X => self.x = label.index() as u32,
            JumpField::None => unreachable!("retargeting a non-branch"),
        }
    }

    /// Whether this is a conditional branch that only tests and jumps.
    const fn is_conditional_branch(&self) -> bool {
        matches!(
            self.op,
            Op::BR_TRUE
                | Op::BR_FALSE
                | Op::BR_CMP_VV
                | Op::BR_CMP_VK
                | Op::JS_BR_TRUTHY
                | Op::JS_BR_CMP
        )
    }

    /// Flips the sense of a conditional branch.
    fn invert(&mut self) {
        match self.op {
            Op::BR_TRUE => self.op = Op::BR_FALSE,
            Op::BR_FALSE => self.op = Op::BR_TRUE,
            Op::JS_BR_TRUTHY => self.fields[1] ^= opflags::JS_BR_IF_TRUE,
            Op::JS_BR_CMP => self.fields[2] ^= opflags::JS_BR_CMP_SENSE_BIT,
            _ => {
                let flags = u8::try_from(self.fields[2])
                    .ok()
                    .and_then(CmpFlags::from_u8)
                    .expect("BR_CMP_* flags were checked when emitted");
                self.fields[2] = u32::from(flags.inverted().to_u8());
            }
        }
        self.set_branch_hint(self.branch_hint().inverted());
    }

    /// The target of a jump held in D, whose width layout decides.
    const fn short_jump(&self) -> Option<Label> {
        match self.jump {
            JumpField::D => Some(Label::new(self.fields[1])),
            _ => None,
        }
    }

    /// Roles of the three fields; `None` for the third field of an AD instruction.
    const fn roles(&self) -> [Option<Role>; 3] {
        field_roles(self.op.operands_for_c(self.fields[2]))
    }

    /// The core count operand, which sizes `Count`, `Pairs` and call windows.
    fn count(&self) -> u32 {
        self.fields
            .iter()
            .zip(self.roles())
            .find_map(|(field, role)| (role == Some(Role::Count)).then_some(*field))
            .unwrap_or(0)
    }

    /// Every register window the instruction touches: `(access, first, end)`.
    fn windows(&self) -> impl Iterator<Item = (Access, u32, u32)> + '_ {
        self.fields.iter().zip(self.roles()).filter_map(move |(&start, role)| {
            if start == Reg::PENDING.index() {
                return None;
            }
            match role? {
                Role::Reg(access) => Some((access, start, start + 1)),
                Role::Window(access, span) => {
                    let (first, end) = match span {
                        Window::Fixed(n) => (start, start + u32::from(n)),
                        Window::Count => (start, start + self.count()),
                        Window::Pairs => (start, start + 2 * self.count()),
                        Window::UnpackEx => (start, start + self.count() + 1 + self.x),
                        Window::Call | Window::CallMethod | Window::CallEx => {
                            let header = start.checked_sub(4).unwrap_or_else(|| {
                                panic!("{:?}: call window at {start} has no room for its frame header", self.op)
                            });
                            let args = match span {
                                Window::Call => self.count(),
                                Window::CallMethod => self.count() + 1,
                                _ => 0,
                            };
                            (header, start + args)
                        }
                    };
                    Some((access, first, end))
                }
                _ => None,
            }
        })
    }
}

const fn field_roles(operands: Operands) -> [Option<Role>; 3] {
    match operands {
        Operands::Abc { a, b, c } => [Some(a), Some(b), Some(c)],
        Operands::Ad { a, d } => [Some(a), Some(d), None],
    }
}

/// Most instructions access a prefix of A, B, C as individual registers, with
/// at most a single write to A. Decode that footprint from the ABI once rather
/// than interpreting three operand roles at every emission.
#[derive(Clone, Copy)]
struct RegisterEffect {
    prefix: u8,
    write_a: bool,
}

impl RegisterEffect {
    const WINDOWS: Self = Self { prefix: 4, write_a: false };

    const fn of(operands: Operands) -> Self {
        let roles = field_roles(operands);
        let mut prefix = 0;
        let mut i = 0;
        while i < roles.len() {
            match roles[i] {
                Some(Role::Reg(access)) => {
                    if i != prefix || (i != 0 && matches!(access, Access::Write)) {
                        return Self::WINDOWS;
                    }
                    prefix += 1;
                }
                Some(Role::Window(..)) => return Self::WINDOWS,
                _ => {}
            }
            i += 1;
        }
        Self { prefix: prefix as u8, write_a: matches!(roles[0], Some(Role::Reg(Access::Write))) }
    }

    const TABLE: [Self; 256] = {
        let mut effects = [Self::WINDOWS; 256];
        let mut i = 0;
        while i < Op::ALL.len() {
            let op = Op::ALL[i];
            effects[op as usize] = Self::of(op.operands_for_c(0));
            i += 1;
        }
        effects
    };
}

/// When the caller's allocator accounts for the entire frame, an ordinary
/// instruction affects flow only if it writes a fixed slot. Read windows (including
/// call arguments and builders) then need not be decoded at all.
#[derive(Clone, Copy)]
enum LocalEffect {
    None,
    BindA,
    Other,
}

impl LocalEffect {
    const fn of(op: Op) -> Self {
        if matches!(op, Op::JMP | Op::RETURN | Op::RETURN_NONE | Op::RAISE | Op::RERAISE
            | Op::ASSERT_FAIL | Op::CLEAR | Op::DELETE_LOCAL | Op::LOAD_LOCAL | Op::IMPORT_FROM)
            || matches!(op.info().x, Some(Role::Jump))
        {
            return Self::Other;
        }
        let roles = field_roles(op.operands_for_c(0));
        let mut effect = Self::None;
        let mut i = 0;
        while i < roles.len() {
            match roles[i] {
                Some(Role::Reg(Access::Write)) if i == 0 => effect = Self::BindA,
                Some(Role::Reg(Access::Write) | Role::Window(Access::Write, _) | Role::Jump) => {
                    return Self::Other;
                }
                _ => {}
            }
            i += 1;
        }
        effect
    }

    const TABLE: [Self; 256] = {
        let mut effects = [Self::Other; 256];
        let mut i = 0;
        while i < Op::ALL.len() {
            let op = Op::ALL[i];
            effects[op as usize] = Self::of(op);
            i += 1;
        }
        effects
    };
}

/// Whether `inst` names an inline cache site, which a copy would share.
fn has_site(inst: &Inst) -> bool {
    inst.roles()
        .into_iter()
        .chain([inst.op.info().x])
        .any(|role| matches!(role, Some(Role::Site(_))))
}

/// Whether a jump from `from` may skip the `JMP` `jump` without losing a line: `jump` has no
/// position or is on `from`'s line (CPython threads only such jumps, so a `break` or
/// `continue` keeps its line event).
fn same_line(jump: &Inst, from: &Inst) -> bool {
    jump.location == Location::NONE || jump.location.line == from.location.line
}

#[derive(Clone, Debug)]
struct LabelState {
    at: Option<u32>,
    incoming: Option<SlotSet>,
    header: bool,
    back_edge: bool,
}

/// A lowered membership test ([`Emitter::membership`]) between instruction indices, which
/// compaction and exit copies remap as they remap label positions.
#[derive(Clone, Copy, Debug)]
struct PendingMembership {
    start: u32,
    end: u32,
    items: u32,
    negated: bool,
    condition: bool,
}

#[derive(Clone, Copy, Debug)]
struct Handler {
    target: Label,
    exc: Reg,
}

/// PCs of every instruction (plus the end) and number of words of prefix before each core.
#[derive(Debug, Default)]
struct Layout {
    pcs: Vec<u32>,
    prefixes: Vec<u8>,
}

/// Emitters are boxed so entering/leaving a nested function moves one pointer, not
/// the inline state of every pool, site table, flow set and instruction buffer.
#[derive(Debug, Default)]
struct Cache {
    #[allow(clippy::vec_box, reason = "recycle the whole allocation across compilation units")]
    idle: Vec<Box<Emitter>>,
    // Finish is synchronous and never emits a child: all nesting levels can share this.
    finish: FinishScratch,
}

thread_local! {
    static SAVED_SCRATCH: RefCell<Option<Cache>> = const { RefCell::new(None) };
}

/// Workspaces reused between units and, on the same thread, compilations.
#[derive(Debug)]
pub struct ScratchStack(Cache);

impl Default for ScratchStack {
    fn default() -> Self {
        Self(SAVED_SCRATCH.with(|saved| saved.borrow_mut().take().unwrap_or_default()))
    }
}

impl ScratchStack {
    /// Begins a unit with fresh entry flow and empty instruction/pool state.
    pub fn open(&mut self, bound: SlotSet, stable: SlotSet, slot_names: usize) -> Box<Emitter> {
        let flow = Flow::new(bound, stable);
        let mut emit = if let Some(mut idle) = self.0.idle.pop() {
            idle.flow = flow;
            idle
        } else {
            Box::new(Emitter::new(flow))
        };
        emit.names.reserve(slot_names);
        emit
    }

    /// Opens a unit whose fixed slots and temporary windows all come from the
    /// caller's `Registers`. Its final high-water mark supplies `UnitMeta::framesize`.
    pub fn open_allocated(&mut self, bound: SlotSet, stable: SlotSet, slot_names: usize) -> Box<Emitter> {
        let mut emit = self.open(bound, stable, slot_names);
        emit.allocated_frame = true;
        emit
    }

    /// Encodes the unit, transfers its owned tables and recycles its emitter.
    pub fn finish(&mut self, mut emit: Box<Emitter>, meta: UnitMeta) -> CodeUnit {
        let code = emit.finish(meta, &mut self.0.finish);
        self.0.idle.push(emit);
        code
    }
}

impl Drop for ScratchStack {
    fn drop(&mut self) {
        // Keep the TLS emitter cache compact so compiling small files after `fork()`
        // touches minimal CoW pages.
        let count = self.0.idle.len();
        self.0.idle.retain(|emit| {
            emit.insts.capacity() <= 2048 && emit.flow.nlocals() <= 512
        });
        if self.0.idle.len() != count || self.0.finish.copied_insts.capacity() > 2048 {
            self.0.finish = FinishScratch::default();
        }
        self.0.idle.truncate(4);
        let _ = SAVED_SCRATCH.try_with(|saved| {
            let mut saved = saved.borrow_mut();
            if saved.as_ref().is_none_or(|old| self.0.idle.len() >= old.idle.len()) {
                *saved = Some(mem::take(&mut self.0));
            }
        });
    }
}

#[derive(Debug, Default)]
struct FinishScratch {
    entered: Vec<bool>,
    removed: Vec<bool>,
    offsets: Vec<u32>,
    paths: Vec<u32>,
    jump_entries: Vec<(u32, usize)>,
    handler_entries: Vec<bool>,
    exit_copies: Vec<(usize, usize, usize)>,
    copied_insts: Vec<Inst>,
    layout: Layout,
}

/// Builder of one code unit.
#[derive(Debug)]
pub struct Emitter {
    insts: Vec<Inst>,
    labels: Vec<LabelState>,
    handlers: Vec<Handler>,
    active: Vec<NonZeroU32>,
    location: Location,
    last_target: u32,
    has_line_markers: bool,
    has_none_loc: bool,
    has_branch_hints: bool,
    /// Emitted register destinations still awaiting placement.
    pending_dests: usize,
    /// In instruction order. Compaction remaps these; jump rewrites may leave a
    /// non-branch at a listed index, but no unlisted instruction can be a jump.
    jumps: Vec<usize>,
    /// X words emitted before CFG edits, a capacity hint for final encoding.
    extra_words: usize,
    flow: Flow,
    consts: ConstPool,
    names: NamePool,
    cells: Vec<CellDesc>,
    sites: Sites,
    js_entry_pairs: Vec<(Site, Reg, Reg, Label)>,
    membership: Vec<PendingMembership>,
    extent: u32,
    allocated_frame: bool,
    limit: Option<LimitError>,
}

impl Emitter {
    fn new(flow: Flow) -> Self {
        Self {
            insts: Vec::with_capacity(48),
            labels: Vec::new(),
            handlers: Vec::new(),
            active: Vec::new(),
            location: Location::NONE,
            last_target: 0,
            has_line_markers: false,
            has_none_loc: false,
            has_branch_hints: false,
            pending_dests: 0,
            jumps: Vec::new(),
            extra_words: 0,
            flow,
            consts: ConstPool::default(),
            names: NamePool::default(),
            cells: Vec::new(),
            sites: Sites::default(),
            js_entry_pairs: Vec::new(),
            membership: Vec::new(),
            extent: 0,
            allocated_frame: false,
            limit: None,
        }
    }

    // ── pools, cells and sites ────────────────────────────────────────────────────

    /// The pool index of `constant`, shared with every equal constant of the unit.
    pub fn constant(&mut self, constant: Constant) -> ConstIdx {
        self.consts.add(constant)
    }

    /// Adds a nested code unit to the pool.
    pub fn code(&mut self, code: CodeUnit) -> ConstIdx {
        self.consts.add_code(code)
    }

    /// Attaches a static [`BranchHint`] to a previously emitted conditional branch.
    pub fn set_branch_hint(&mut self, id: InsId, hint: BranchHint) {
        if hint == BranchHint::Neutral || id == InsId::DEAD {
            return;
        }
        if let Some(inst) = self.insts.get_mut(id.0 as usize)
            && inst.is_conditional_branch()
        {
            inst.set_branch_hint(hint);
            self.has_branch_hints = true;
        }
    }

    /// Records the lowered membership test (codegen.md §2.2.3) of `items` display items
    /// emitted from instruction index `start` ([`Emitter::position`]) to here: the compare
    /// chain, then in a value context the result's loads. A condition region ends with the
    /// chain's last compare-and-branch, whose final target and sense become the region's jump.
    pub fn membership(&mut self, start: u32, items: u32, negated: bool, condition: bool) {
        let end = self.position();
        if start < end {
            self.membership.push(PendingMembership {
                start,
                end,
                items,
                negated,
                condition,
            });
        }
    }

    /// The recorded membership regions in PCs; a condition's jump is read from the chain's
    /// last branch after jump optimisation.
    fn membership_regions(&mut self, layout: &Layout) -> Vec<MembershipRegion> {
        let pending = mem::take(&mut self.membership);
        pending
            .into_iter()
            .map(|region| {
                let jump = region.condition.then(|| {
                    let last = &self.insts[region.end as usize - 1];
                    let flags = CmpFlags::from_u8(last.fields[2] as u8)
                        .expect("a membership chain ends with a compare-and-branch");
                    let label = last.jump_label().expect("a compare-and-branch jumps");
                    MembershipJump {
                        if_true: (flags.sense() == BranchSense::IfTrue) != region.negated,
                        target: self.label_pc(label, layout),
                    }
                });
                MembershipRegion {
                    start: layout.pcs[region.start as usize],
                    end: layout.pcs[region.end as usize],
                    items: region.items,
                    negated: region.negated,
                    jump,
                }
            })
            .collect()
    }

    /// Constant `index`.
    pub fn constant_at(&self, index: ConstIdx) -> &Constant {
        self.consts.get(index)
    }

    /// The names-table index of `name`.
    pub fn name(&mut self, name: &str) -> NameIdx {
        self.names.intern(name)
    }

    /// Reserves the cell descriptors known before opening the body.
    pub fn reserve_cells(&mut self, count: usize) {
        self.cells.reserve(count);
    }

    /// Adds a cell descriptor.
    pub fn add_cell(&mut self, cell: CellDesc) -> CellIdx {
        let index = CellIdx::new(u32::try_from(self.cells.len()).expect("fewer than 2**32 cells"));
        self.cells.push(cell);
        index
    }

    /// A new attribute site for `name` (already mangled).
    pub fn attr_site(&mut self, name: &str) -> Site {
        let name = self.name(name);
        self.sites.attr.push(name);
        Self::site(SiteKind::Attr, self.sites.attr.len())
    }

    /// A new attribute site for `name` whose `JS_SET_PROP` defines a class field
    /// ([`Sites::fields`]).
    pub fn field_site(&mut self, name: &str) -> Site {
        let site = self.attr_site(name);
        self.sites.fields.push(site.index);
        site
    }

    /// A new global site for `name`.
    pub fn global_site(&mut self, name: &str) -> Site {
        let name = self.name(name);
        self.sites.global.push(name);
        Self::site(SiteKind::Global, self.sites.global.len())
    }

    /// A new call site; `kwnames` names the trailing keyword values, if any.
    pub fn call_site(&mut self, kwnames: Option<ConstIdx>) -> Site {
        self.sites.call.push(CallSite { kwnames });
        Self::site(SiteKind::Call, self.sites.call.len())
    }

    /// A new subscript site.
    pub fn item_site(&mut self) -> Site {
        self.sites.item += 1;
        Self::site(SiteKind::Item, self.sites.item as usize)
    }

    /// A new iterator site for an iterator used as `purpose`.
    pub fn iter_site(&mut self, purpose: IterSite) -> Site {
        self.sites.iter.push(purpose);
        Self::site(SiteKind::Iter, self.sites.iter.len())
    }

    /// An optional interpreter shortcut for a JS for-of: once an exact builtin entry
    /// has initialized these two plain slots, resume at the first instruction of the body.
    /// Keep labels symbolic through jump rewriting and WIDE layout.
    pub fn js_entry_pair(&mut self, site: Site, first: Reg, second: Reg, body: Label) {
        self.js_entry_pairs.push((site, first, second, body));
    }

    fn site(kind: SiteKind, count: usize) -> Site {
        Site {
            kind,
            index: u32::try_from(count - 1).expect("fewer than 2**32 sites"),
        }
    }

    const fn site_count(&self, kind: SiteKind) -> usize {
        match kind {
            SiteKind::Attr => self.sites.attr.len(),
            SiteKind::Global => self.sites.global.len(),
            SiteKind::Call => self.sites.call.len(),
            SiteKind::Item => self.sites.item as usize,
            SiteKind::Iter => self.sites.iter.len(),
        }
    }

    // ── emission ─────────────────────────────────────────────────────────────────

    /// Emits an ABC instruction without an X word.
    pub fn abc(
        &mut self,
        op: Op,
        a: impl Into<Operand>,
        b: impl Into<Operand>,
        c: impl Into<Operand>,
    ) -> InsId {
        self.push(op, [a.into(), b.into(), c.into()], None)
    }

    /// Emits an ABC instruction with its X word.
    pub fn abcx(
        &mut self,
        op: Op,
        a: impl Into<Operand>,
        b: impl Into<Operand>,
        c: impl Into<Operand>,
        x: impl Into<Operand>,
    ) -> InsId {
        self.push(op, [a.into(), b.into(), c.into()], Some(x.into()))
    }

    /// Emits an AD instruction without an X word.
    pub fn ad(&mut self, op: Op, a: impl Into<Operand>, d: impl Into<Operand>) -> InsId {
        self.push(op, [a.into(), d.into(), Operand::Zero], None)
    }

    /// Emits an AD instruction with its X word.
    pub fn adx(
        &mut self,
        op: Op,
        a: impl Into<Operand>,
        d: impl Into<Operand>,
        x: impl Into<Operand>,
    ) -> InsId {
        self.push(op, [a.into(), d.into(), Operand::Zero], Some(x.into()))
    }

    /// Emits `JMP target`.
    pub fn jump(&mut self, target: Label) -> InsId {
        self.ad(Op::JMP, (), target)
    }

    /// Jumps over a scheduler-only `YIELD` following a zero-argument `CALL_METHOD`.
    /// The native method cache can enter that `YIELD` instead of running this jump.
    pub fn jump_over_projected_call(&mut self, ordinary: Label) {
        debug_assert!(!self.is_reachable() || self.last_op() == Some(Op::CALL_METHOD));
        self.push_inst(Op::JMP, [Operand::Zero, Operand::Jump(ordinary), Operand::Zero], None, true);
    }

    /// A `JMP` CPython's layout does not have: over handler code (CPython places handlers at
    /// the end of the unit), out of a handler, or into a loop's test at its bottom (CPython
    /// tests at the top). It keeps no position, so it starts no line and reports no `JUMP`
    /// event ([`ScratchStack::finish`]).
    pub fn jump_hidden(&mut self, target: Label) -> InsId {
        let location = self.set_location(Location::NONE);
        let id = self.jump(target);
        self.set_location(location);
        if id != InsId::DEAD {
            self.insts[id.0 as usize].flags |= Inst::HIDDEN;
        }
        id
    }

    #[inline]
    fn push(&mut self, op: Op, fields: [Operand; 3], x: Option<Operand>) -> InsId {
        let resume_skip = op == Op::JMP && self.insts.last().is_some_and(|previous| {
            previous.op == Op::YIELD && matches!(
                previous.fields[2],
                opflags::YIELD_JS_AWAIT_NEXT_ITEM | opflags::YIELD_JS_AWAIT_CALL_ITEM
            )
        });
        self.push_inst(op, fields, x, resume_skip)
    }

    // Inline into the typed abc/ad entry points so constant operand tags disappear
    // before crossing into the shared instruction buffer and flow machinery.
    #[inline]
    fn push_inst(&mut self, op: Op, fields: [Operand; 3], x: Option<Operand>, resume_skip: bool) -> InsId {
        debug_assert!(
            !op.is_quickened() && !matches!(op, Op::WIDE | Op::WIDE32),
            "{op:?} is never emitted by the compiler"
        );
        if cfg!(debug_assertions) {
            let operands = op.operands_for_c(fields[2].value());
            for (field, (role, operand)) in field_roles(operands)
                .into_iter()
                .zip(fields)
                .enumerate()
            {
                match role {
                    Some(role) => self.check(op, field, role, operand),
                    None => assert_eq!(operand, Operand::Zero, "{op:?} has only A and D"),
                }
            }
            match (op.info().x, x) {
                (Some(role), Some(operand)) => self.check(op, 3, role, operand),
                (None, None) => {}
                (role, operand) => panic!("{op:?}: X word role {role:?} cannot take {operand:?}"),
            }
        }
        let [a, mut b, c] = fields.map(Operand::value);
        if (a | b | c) > u32::from(u16::MAX) {
            if fields[0] == Operand::Reg(Reg::PENDING) && self.flow.is_reachable() {
                self.pending_dests += 1;
            }
            self.check_wide_limit(fields[0]);
            if matches!(op.info().operands, Operands::Abc { .. }) {
                for operand in [fields[1], fields[2]] {
                    if !matches!(operand, Operand::Const(_) | Operand::Name(_) | Operand::Cell(_) | Operand::Site(_)) {
                        self.check_wide_limit(operand);
                    }
                }
            }
        }
        let mut x_value = x.map_or(0, Operand::value);
        let jump = if let Operand::Jump(target) = fields[1] {
            b = target.index() as u32;
            JumpField::D
        } else if let Some(Operand::Jump(target)) = x {
            x_value = target.index() as u32;
            JumpField::X
        } else {
            JumpField::None
        };
        self.append(op, [a, b, c], x_value, jump, resume_skip)
    }

    fn append(&mut self, op: Op, fields: [u32; 3], x: u32, jump: JumpField, resume_skip: bool) -> InsId {
        let index = u32::try_from(self.insts.len()).expect("fewer than 2**32 instructions");
        if !self.flow.is_reachable() {
            cold_path();
            // Dead code: its operands were checked, but nothing can be emitted or
            // retargeted here.
            self.last_target = index;
            return InsId::DEAD;
        }
        let inst = Inst {
            op,
            fields,
            x,
            jump,
            location: self.location,
            handler: self.active.last().copied(),
            flags: if resume_skip { Inst::RESUME_SKIP } else { 0 },
        };
        if jump != JumpField::None {
            if self.jumps.capacity() == 0 {
                self.jumps.reserve(8);
            }
            self.jumps.push(index as usize);
        }
        self.extra_words += op.x_words();
        self.has_none_loc |= inst.location == Location::NONE;
        if self.allocated_frame {
            #[cfg(debug_assertions)]
            for (_, _, end) in inst.windows() {
                self.extent = self.extent.max(end);
            }
            match LocalEffect::TABLE[op as usize] {
                LocalEffect::None => {}
                LocalEffect::BindA => self.flow.bind_slot(fields[0]),
                LocalEffect::Other => self.note_flow(&inst),
            }
        } else {
            self.note_flow(&inst);
        }
        self.insts.push(inst);
        InsId(index)
    }

    fn check(&self, op: Op, field: usize, role: Role, operand: Operand) {
        let fits = match (role, operand) {
            (Role::Unused, Operand::Zero)
            | (Role::Imm, Operand::Imm(_))
            | (Role::Count, Operand::Count(_))
            | (Role::Flags, Operand::Flags(_)) => true,
            (Role::Reg(_) | Role::Window(..), Operand::Reg(reg)) => {
                reg != Reg::PENDING || (field == 0 && role == Role::Reg(Access::Write))
            }
            (Role::Const, Operand::Const(index)) => index.index() < self.consts.len(),
            (Role::Name, Operand::Name(index)) => index.index() < self.names.len(),
            (Role::Cell, Operand::Cell(index)) => index.index() < self.cells.len(),
            (Role::Site(kind), Operand::Site(site)) => {
                site.kind == kind && (site.index as usize) < self.site_count(kind)
            }
            (Role::Jump, Operand::Jump(label)) => label.index() < self.labels.len(),
            _ => false,
        };
        assert!(
            fits,
            "{op:?}: operand {operand:?} cannot fill role {role:?}"
        );
    }

    fn check_wide_limit(&mut self, operand: Operand) {
        if operand.value() > u32::from(u16::MAX)
            && !matches!(operand, Operand::Imm(_) | Operand::Jump(_))
            && operand != Operand::Reg(Reg::PENDING)
        {
            cold_path();
            self.limit.get_or_insert_with(|| LimitError {
                what: operand.noun(),
            });
        }
    }

    fn note_flow(&mut self, inst: &Inst) {
        let jump = inst.jump_label();
        // SEND writes on both paths. ITER_NEXT writes only on the taken path.
        let edge_after_write = matches!(inst.op, Op::SEND | Op::ITER_NEXT);
        let fall_through = (inst.op == Op::ITER_NEXT && jump.is_some()).then(|| self.flow.clone());
        if !edge_after_write && let Some(target) = jump {
            self.edge(target);
        }
        let [a, b, c] = inst.fields;
        let effect = if inst.op == Op::JS_BR_CMP && c & opflags::JS_BR_CMP_CONST != 0 {
            const CMP_K: RegisterEffect = RegisterEffect::of(Op::JS_BR_CMP.operands_for_c(opflags::JS_BR_CMP_CONST));
            CMP_K
        } else {
            RegisterEffect::TABLE[inst.op as usize]
        };
        if effect.write_a {
            self.flow.bind_slot(a);
        }
        // PENDING is u32::MAX: until placed, that operand contributes no extent.
        let extent = match effect.prefix {
            0 => 0,
            1 => a.wrapping_add(1),
            2 => a.wrapping_add(1).max(b + 1),
            3 => a.wrapping_add(1).max(b.max(c) + 1),
            _ => self.note_windows(inst),
        };
        if extent > self.extent {
            self.extent = extent;
            self.note_framesize(extent);
        }
        if edge_after_write && let Some(target) = jump {
            self.edge(target);
        }
        if let Some(flow) = fall_through {
            self.flow = flow;
        }
        match inst.op {
            Op::DELETE_LOCAL => self.flow.unbind(a, 1),
            Op::CLEAR => self.flow.unbind(a, inst.fields[1]),
            Op::LOAD_LOCAL => self.flow.bind_slot(b),
            Op::JMP | Op::RETURN | Op::RETURN_NONE | Op::RAISE | Op::RERAISE | Op::ASSERT_FAIL
                if !inst.has_flag(Inst::RESUME_SKIP) => {
                self.flow.stop();
            }
            _ => {}
        }
    }

    fn note_windows(&mut self, inst: &Inst) -> u32 {
        let mut extent = 0;
        for (access, first, end) in inst.windows() {
            extent = extent.max(end);
            match access {
                Access::Write => self.flow.bind(first, end - first),
                Access::ReadWrite if inst.op == Op::IMPORT_FROM => self.flow.bind_slot(first),
                Access::Read | Access::ReadWrite => {}
            }
        }
        extent
    }

    /// Places the pending destination of `ins`, the instruction emitted last.
    ///
    /// Panics if anything was emitted after it or a label was bound after it: by then its
    /// destination could clash with registers the later code used.
    ///
    /// A dropped (dead) instruction has nothing to place.
    pub fn set_dest(&mut self, ins: InsId, dst: Reg) {
        if ins == InsId::DEAD {
            cold_path();
            return;
        }
        let index = ins.0 as usize;
        assert_eq!(
            index + 1,
            self.insts.len(),
            "a pending result must be placed before more code is emitted"
        );
        assert!(
            self.last_target <= ins.0,
            "a label was bound after a pending result"
        );
        let inst = &mut self.insts[index];
        assert_eq!(
            inst.fields[0],
            Reg::PENDING.index(),
            "{:?} has no pending destination",
            inst.op
        );
        assert_ne!(
            inst.op,
            Op::ITER_NEXT,
            "ITER_NEXT delivers its item at the loop body, not here"
        );
        inst.fields[0] = dst.index();
        self.pending_dests -= 1;
        self.note_dest(dst);
    }

    /// Peephole that makes the last instruction write `to` instead of `from`.
    ///
    /// Applies when that instruction is a plain register write and no label was bound after
    /// it. Returns whether it did.
    pub fn retarget(&mut self, from: Reg, to: Reg) -> bool {
        let Some(index) = self.insts.len().checked_sub(1) else {
            return false;
        };
        let inst = &mut self.insts[index];
        let plain_write = matches!(
            inst.op.info().operands,
            Operands::Abc {
                a: Role::Reg(Access::Write),
                ..
            } | Operands::Ad {
                a: Role::Reg(Access::Write),
                ..
            }
        );
        // SEND and ITER_NEXT deliver A at their jump target, which a retarget would miss.
        let delivers_at_target = matches!(inst.op, Op::SEND | Op::ITER_NEXT);
        if (self.last_target as usize) > index
            || !plain_write
            || delivers_at_target
            || inst.fields[0] != from.index()
        {
            return false;
        }
        inst.fields[0] = to.index();
        if from == Reg::PENDING {
            self.pending_dests -= 1;
        }
        self.note_dest(to);
        true
    }

    fn note_dest(&mut self, dst: Reg) {
        assert_ne!(dst, Reg::PENDING, "a destination must be a real register");
        if dst.index() > 0xffff {
            cold_path();
            self.limit.get_or_insert(LimitError { what: "registers" });
        }
        self.extent = self.extent.max(dst.index() + 1);
        self.flow.bind_slot(dst.index());
    }

    // ── labels and flow ──────────────────────────────────────────────────────────

    /// A new label for a forward jump.
    pub fn label(&mut self) -> Label {
        let label = Label::new(u32::try_from(self.labels.len()).expect("fewer than 2**32 labels"));
        self.labels.push(LabelState {
            at: None,
            incoming: None,
            header: false,
            back_edge: false,
        });
        label
    }

    /// A new loop header: the only kind of label a backward jump may target.
    ///
    /// Create it where the loop is entered (before any jump into the loop), bind it at the header.
    pub fn loop_label(&mut self) -> Label {
        let label = self.label();
        let state = &mut self.labels[label.index()];
        state.header = true;
        state.incoming = self.flow.stable_edge();
        label
    }

    /// Binds `label` to the next instruction.
    pub fn bind(&mut self, label: Label) {
        let at = u32::try_from(self.insts.len()).expect("fewer than 2**32 instructions");
        let state = &mut self.labels[label.index()];
        assert!(state.at.is_none(), "label bound twice");
        state.at = Some(at);
        let mut merged = state.incoming.take();
        if let Some(edge) = self.flow.edge() {
            merge(&mut merged, edge);
        }
        if state.header
            && let Some(merged) = merged.as_mut()
        {
            self.flow.stabilise(merged);
        }
        self.flow.resume(merged);
        self.last_target = at;
    }

    fn edge(&mut self, target: Label) {
        let state = &mut self.labels[target.index()];
        if state.at.is_some() {
            assert!(
                state.header,
                "backward jump to a label not made by loop_label"
            );
            state.back_edge = true;
            return;
        }
        if let Some(edge) = self.flow.edge() {
            merge(&mut state.incoming, edge);
        }
    }

    /// The index of the next instruction: a mark for [`Emitter::straight_since`].
    pub fn position(&self) -> u32 {
        u32::try_from(self.insts.len()).expect("fewer than 2**32 instructions")
    }

    /// Whether every instruction emitted since [`Emitter::position`] returned `mark` runs
    /// only after the one before it: no label was bound and no code was dropped since.
    pub const fn straight_since(&self, mark: u32) -> bool {
        self.last_target < mark
    }

    /// Whether control can reach the next instruction.
    pub const fn is_reachable(&self) -> bool {
        self.flow.is_reachable()
    }

    /// Whether fast-local `reg` is proven to hold a value here.
    pub fn is_bound(&self, reg: Reg) -> bool {
        self.flow.is_bound(reg.index())
    }

    /// Records that fast-local `reg` holds a value here (it is written on every path that
    /// reaches this point, e.g. by the `ITER_NEXT` back edge into a loop body).
    pub fn mark_bound(&mut self, reg: Reg) {
        self.flow.bind(reg.index(), 1);
    }

    /// Records that fast-local `reg` may be unbound from here on (a raw restore of a value that was not proven bound).
    pub fn unbind(&mut self, reg: Reg) {
        self.flow.unbind(reg.index(), 1);
    }

    // ── exception regions ────────────────────────────────────────────────────────

    /// Opens an exception region.
    ///
    /// Until it is popped, an exception raised by an emitted instruction is stored in `exc` and
    /// control goes to `target`, which must not be bound yet. Regions nest; the table maps each
    /// instruction to its innermost region.
    pub fn push_handler(&mut self, target: Label, exc: Reg) -> Region {
        let state = &mut self.labels[target.index()];
        assert!(
            state.at.is_none(),
            "an exception handler must follow its region"
        );
        if let Some(edge) = self.flow.stable_edge() {
            merge(&mut state.incoming, &edge);
        }
        self.extent = self.extent.max(exc.index() + 1);
        self.handlers.push(Handler { target, exc });
        let id = u32::try_from(self.handlers.len()).expect("fewer than 2**32 handlers");
        self.active.push(NonZeroU32::new(id).expect("just pushed a handler"));
        Region(self.active.len())
    }

    /// Closes the innermost exception region.
    pub fn pop_handler(&mut self, region: Region) {
        assert_eq!(
            region.0,
            self.active.len(),
            "exception regions close innermost first"
        );
        self.active.pop();
    }

    /// Number of active exception regions.
    pub const fn handler_depth(&self) -> usize {
        self.active.len()
    }

    /// Deactivates the regions above `depth`, while a cleanup for an outer block is emitted.
    pub fn suspend_handlers(&mut self, depth: usize) -> Suspended {
        Suspended(self.active.split_off(depth))
    }

    /// Reactivates regions taken by [`Emitter::suspend_handlers`].
    pub fn resume_handlers(&mut self, suspended: Suspended) {
        self.active.extend(suspended.0);
    }

    // ── positions and limits ─────────────────────────────────────────────────────

    /// Sets the source range of the following instructions; returns the previous one.
    pub const fn set_location(&mut self, location: Location) -> Location {
        let previous = self.location;
        self.location = location;
        previous
    }

    /// The first operand that overflowed its field even with widening.
    pub const fn limit(&self) -> Option<LimitError> {
        self.limit
    }

    /// Records the register allocator's frame size: beyond [`MAX_FRAMESIZE`] the unit
    /// is too large (`too many registers in one code object`).
    pub fn note_framesize(&mut self, framesize: u32) {
        if framesize > MAX_FRAMESIZE {
            self.limit.get_or_insert(LimitError { what: "registers" });
        }
    }

    // ── layout and encoding ──────────────────────────────────────────────────────

    /// Lays out and encodes the unit, and resets the emitter for reuse.
    ///
    /// Panics on compiler bugs: a missing `ENTER`, an open region, a pending destination or
    /// a jump to a label that was never bound. Operands beyond their widened range are
    /// reported by [`Emitter::limit`] and truncated here.
    fn finish(&mut self, meta: UnitMeta, scratch: &mut FinishScratch) -> CodeUnit {
        assert!(self.active.is_empty(), "exception regions left open");
        assert_eq!(
            self.insts.first().map(|inst| inst.op),
            Some(Op::ENTER),
            "ENTER must come first"
        );
        assert_eq!(self.pending_dests, 0, "a pending destination was never placed");
        // Without control-flow rewrites, the sole marker pass can apply the final rules.
        // A handler can make a return reachable following a terminator, even without JMPs.
        if !self.jumps.is_empty() || !self.handlers.is_empty() {
            if self.has_line_markers {
                self.remove_redundant_nops(false, scratch);
            }
            self.optimise_jumps(scratch);
        }
        if self.has_line_markers {
            self.remove_redundant_nops(true, scratch);
        }
        // Hidden jumps transmit a predecessor's location to unpositioned successors,
        // but never acquire one themselves. In a fully positioned loop body there is
        // nobody to transmit to. Check after CFG rewrites (a former hidden JMP can
        // now be a return); avoid building predecessor tables for the whole unit.
        if self.has_none_loc && self.insts.iter().any(|inst| {
            inst.location == Location::NONE && !(inst.op == Op::JMP && inst.has_flag(Inst::HIDDEN))
        }) {
            if !self.jumps.is_empty() {
                self.duplicate_exits(scratch);
            }
            self.propagate_locations(scratch);
        }
        let (code, exceptions, positions) = self.encode(&mut scratch.layout);
        let membership = self.membership_regions(&scratch.layout);
        let mut loops: Vec<u32> = self
            .labels
            .iter()
            .filter(|label| label.header && label.back_edge)
            .filter_map(|label| label.at.map(|at| scratch.layout.pcs[at as usize]))
            .collect();
        loops.sort_unstable();
        loops.dedup();
        // The generic decoder still computes the full operand extent in debug builds.
        debug_assert!(!self.allocated_frame || self.extent <= meta.framesize);
        let framesize = meta.framesize.max(self.extent).max(meta.nlocals);
        let (mut consts, children) = self.consts.take_parts();
        let names = self.names.take_names();
        let mut flags = meta.flags;
        let mut branch_hint_bytes = Vec::new();
        if self.has_branch_hints {
            for &idx in &self.jumps {
                let inst = &self.insts[idx];
                let hint = inst.branch_hint();
                if hint != BranchHint::Neutral && inst.is_conditional_branch() {
                    branch_hint_bytes.extend_from_slice(&scratch.layout.pcs[idx].to_le_bytes());
                    branch_hint_bytes.push(hint as u8);
                }
            }
        }
        let has_branch_hints = !branch_hint_bytes.is_empty();
        if flags.contains(CodeFlags::JS) {
            consts.reserve(3 + usize::from(has_branch_hints));
            let length = ConstIdx::new(u32::try_from(consts.len()).expect("constant index"));
            consts.push(Constant::Int(Int::Small(i64::from(meta.js_length))));
            let source = ConstIdx::new(u32::try_from(consts.len()).expect("constant index"));
            consts.push(meta.js_source.map_or(Constant::None, |source| {
                Constant::Str(frontend::ast::PyString::from_utf8(source))
            }));
            let metadata: Box<[_]> = if self.js_entry_pairs.is_empty() {
                Box::new([length, source])
            } else {
                // Sparse fixed-width records (site, two slots, body word). Kept only by JS
                // units with eligible bindings; no extra operands or Python cache records.
                let pairs = ConstIdx::new(u32::try_from(consts.len()).expect("constant index"));
                let mut bytes = Vec::with_capacity(self.js_entry_pairs.len() * 16);
                for (site, first, second, body) in self.js_entry_pairs.drain(..) {
                    let at = self.labels[body.index()].at.expect("bound JS entry body");
                    for field in [site.index, first.index(), second.index(), scratch.layout.pcs[at as usize]] {
                        bytes.extend_from_slice(&field.to_le_bytes());
                    }
                }
                consts.push(Constant::Bytes(bytes.into()));
                Box::new([length, source, pairs])
            };
            if has_branch_hints {
                consts.push(Constant::Bytes(branch_hint_bytes.into()));
                flags.insert(CodeFlags::BRANCH_HINTS);
            }
            consts.push(Constant::Tuple(metadata));
            flags.insert(CodeFlags::JS_FUNCTION_METADATA);
        } else if has_branch_hints {
            consts.push(Constant::Bytes(branch_hint_bytes.into()));
            flags.insert(CodeFlags::BRANCH_HINTS);
        }
        let unit = CodeUnit {
            name: meta.name,
            qualname: meta.qualname,
            filename: meta.filename,
            first_line: meta.first_line,
            flags,
            argcount: meta.argcount,
            posonly: meta.posonly,
            kwonly: meta.kwonly,
            nlocals: meta.nlocals,
            framesize,
            code,
            consts,
            children,
            names,
            slot_names: meta.slot_names,
            virtual_tuples: meta.virtual_tuples,
            membership,
            cells: mem::take(&mut self.cells),
            sites: mem::take(&mut self.sites),
            exceptions,
            positions,
            loops,
            docstring: meta.docstring,
            live_tops: Vec::new(),
        };
        self.insts.clear();
        self.jumps.clear();
        self.extra_words = 0;
        self.labels.clear();
        self.handlers.clear();
        self.location = Location::NONE;
        self.last_target = 0;
        self.has_line_markers = false;
        self.has_none_loc = false;
        self.has_branch_hints = false;
        self.allocated_frame = false;
        self.extent = 0;
        self.limit = None;
        unit
    }

    // ── line markers ─────────────────────────────────────────────────────────────

    /// The position of the last instruction emitted ([`Location::NONE`] before any).
    pub fn last_location(&self) -> Location {
        self.insts
            .last()
            .map_or(Location::NONE, |inst| inst.location)
    }

    /// Whether the last instruction emitted is on another line than the instructions that
    /// follow.
    pub fn on_other_line(&self) -> bool {
        self.insts
            .last()
            .is_some_and(|inst| inst.location.line != self.location.line)
    }

    /// The opcode of the last instruction emitted (`None` before any).
    pub fn last_op(&self) -> Option<Op> {
        self.insts.last().map(|inst| inst.op)
    }

    /// Whether a jump emitted so far targets the next instruction (a label bound here).
    pub fn jumped_to_here(&self) -> bool {
        let here = u32::try_from(self.insts.len()).ok();
        self.jumps.iter().any(|&i| {
            self.insts[i].jump_label()
                .is_some_and(|label| self.labels[label.index()].at == here)
        })
    }

    /// Emits the `return None` that falls off the end of a body, CPython's exit block without
    /// a line number: it takes the position of the instruction before it, and every `JMP` to
    /// it becomes a copy that keeps the jump's position (`duplicate_exits_without_lineno`),
    /// so returning starts no line of its own.
    pub fn implicit_return(&mut self) -> InsId {
        // After only the prologue (`ENTER`, `RESUME`, no position) it stays where the body
        // left it: a docstring-only function returns on its `def` line.
        let previous = self.last_location();
        let location = if previous.line == 0 {
            self.location
        } else {
            previous
        };
        let saved = self.set_location(location);
        let id = self.ad(Op::RETURN_NONE, (), ());
        self.set_location(saved);
        if id != InsId::DEAD {
            self.insts[id.0 as usize].flags |= Inst::IMPLICIT_RETURN;
        }
        id
    }

    /// Emits a `NOP` at the current location: the line marker of a statement that leaves its
    /// line without an instruction of its own. Dropped at layout when it turns out to mark no
    /// line ([`ScratchStack::finish`]).
    pub fn line_nop(&mut self) -> InsId {
        let id = self.ad(Op::NOP, (), ());
        if id != InsId::DEAD {
            self.insts[id.0 as usize].flags |= Inst::LINE_MARKER;
            self.has_line_markers = true;
        }
        id
    }

    /// Drops the line-marker `NOP`s ([`Emitter::line_nop`]) that mark no line of their own
    /// (CPython's `basicblock_remove_redundant_nops`): one without a position, one whose
    /// fall-through predecessor is on its line (when no jump or handler enters it), and one
    /// whose successor is on its line (a `JMP` successor counts only once `jumps_final`, after
    /// [`Emitter::optimise_jumps`]; the implicit return only then, for a marker no jump enters).
    /// A marker that stays is the only
    /// instruction of its line on
    /// its path. `NOP`s cannot raise, so the exception table of every other instruction is
    /// unchanged.
    fn remove_redundant_nops(&mut self, jumps_final: bool, scratch: &mut FinishScratch) {
        self.entered(&mut scratch.entered);
        let entered = &scratch.entered;
        let count = self.insts.len();
        scratch.removed.clear();
        scratch.removed.resize(count, false);
        let removed = &mut scratch.removed;
        let mut previous: Option<usize> = None;
        self.has_line_markers = false;
        for index in 0..count {
            let inst = &self.insts[index];
            if inst.has_flag(Inst::LINE_MARKER) {
                let line = inst.location.line;
                let after_same = !entered[index]
                    && previous.is_some_and(|before| {
                        let before = &self.insts[before];
                        before.falls_through() && before.location.line == line
                    });
                // Before jump optimisation a `JMP` successor may still go (a branch over it is
                // inverted), taking the line with it: only the final pass trusts it. Nor may
                // the implicit return carry the line of a marker some jump enters: branches to
                // it get a copy at their own line.
                let before_same = self.insts.get(index + 1).is_some_and(|next| {
                    next.location.line == line
                        && (!next.has_flag(Inst::IMPLICIT_RETURN) || (jumps_final && !entered[index]))
                        && (jumps_final || next.op != Op::JMP)
                });
                if line == 0 || after_same || before_same {
                    removed[index] = true;
                    continue;
                }
                self.has_line_markers = true;
            }
            previous = Some(index);
        }
        self.remove_insts(removed, &mut scratch.offsets);
    }

    /// CPython's `duplicate_exits_without_lineno`: a forward `JMP` to a straight run of
    /// instructions without a position that ends in a return (a class body's trailer after an
    /// `if`/`else`), which more than one path enters, becomes a copy of that run with the
    /// jump's position, so returning reports the line it came from. Runs that touch an inline
    /// cache site are not copied; copies keep the original's handlers.
    fn duplicate_exits(&mut self, scratch: &mut FinishScratch) {
        // Most jumps land on source code. Without a forward JMP to an unlocated
        // instruction there is no candidate exit, so do not build predecessor maps.
        if !self.jumps.iter().any(|&i| {
            let jump = &self.insts[i];
            jump.op == Op::JMP && !jump.has_flag(Inst::RESUME_SKIP) && jump.jump_label()
                .and_then(|label| self.labels[label.index()].at)
                .is_some_and(|at| at as usize > i && self.insts.get(at as usize)
                    .is_some_and(|inst| inst.location == Location::NONE))
        }) {
            return;
        }
        let count = self.insts.len();
        self.entered(&mut scratch.entered);
        let entered = &scratch.entered;
        let target_of = |inst: &Inst| {
            inst.jump_label()
                .and_then(|label| self.labels[label.index()].at)
                .map(|at| at as usize)
        };
        scratch.paths.clear();
        scratch.paths.resize(count, 0);
        let paths = &mut scratch.paths;
        for (index, inst) in self.insts.iter().enumerate() {
            if let Some(at) = target_of(inst).filter(|&at| at < count) {
                paths[at] += 1;
            }
            if inst.falls_through() && index + 1 < count {
                paths[index + 1] += 1;
            }
        }
        let run_end = |start: usize| {
            let mut index = start;
            loop {
                let inst = self.insts.get(index)?;
                if inst.location != Location::NONE
                    || inst.jump_label().is_some()
                    || has_site(inst)
                    || (index > start && entered[index])
                {
                    return None;
                }
                if matches!(inst.op, Op::RETURN | Op::RETURN_NONE) {
                    return Some(index);
                }
                if !inst.falls_through() {
                    return None;
                }
                index += 1;
            }
        };
        let copies = &mut scratch.exit_copies;
        copies.clear();
        for &index in &self.jumps {
            let inst = &self.insts[index];
            if inst.op != Op::JMP || inst.has_flag(Inst::RESUME_SKIP) {
                continue;
            }
            let Some(start) = target_of(inst).filter(|&at| at > index && at < count && paths[at] > 1) else {
                continue;
            };
            if let Some(end) = run_end(start) {
                paths[start] -= 1;
                copies.push((index, start, end));
            }
        }
        if copies.is_empty() {
            return;
        }
        let insts = &mut scratch.copied_insts;
        insts.reserve(count + copies.len() * 4);
        scratch.offsets.resize(count + 1, 0);
        let moved = &mut scratch.offsets;
        let mut pending = copies.iter().copied().peekable();
        for index in 0..count {
            moved[index] = u32::try_from(insts.len()).expect("fewer than 2**32 instructions");
            let Some((_, start, end)) = pending.next_if(|&(jump, _, _)| jump == index) else {
                insts.push(self.insts[index]);
                continue;
            };
            let location = self.insts[index].location;
            for (offset, source) in self.insts[start..=end].iter().enumerate() {
                insts.push(Inst {
                    location: if offset == 0 {
                        location
                    } else {
                        source.location
                    },
                    flags: source.flags & !Inst::LINE_MARKER,
                    ..*source
                });
            }
        }
        moved[count] = u32::try_from(insts.len()).expect("fewer than 2**32 instructions");
        for label in &mut self.labels {
            if let Some(at) = label.at.as_mut() {
                *at = moved[*at as usize];
            }
        }
        for region in &mut self.membership {
            region.start = moved[region.start as usize];
            region.end = moved[region.end as usize];
        }
        for i in &mut self.jumps {
            *i = moved[*i] as usize;
        }
        mem::swap(&mut self.insts, insts);
        insts.clear();
    }

    /// Gives an instruction without a position ([`Location::NONE`]: generated cleanup, a jump
    /// leaving a block) the position of its only predecessor, as CPython's
    /// `propagate_line_numbers`: the instruction before it when that one falls through and no
    /// jump enters it, else the one jump entering it when nothing falls through. Exceptions
    /// are no predecessors: a handler's generated entry keeps no position, so it starts no
    /// line, and neither does an instruction several paths reach. A hidden `JMP`
    /// ([`Emitter::jump_hidden`]) passes the position on but keeps none itself.
    fn propagate_locations(&mut self, scratch: &mut FinishScratch) {
        if self.jumps.is_empty() && self.handlers.is_empty() {
            let mut previous = Location::NONE;
            for inst in &mut self.insts {
                if inst.location == Location::NONE {
                    inst.location = previous;
                }
                previous = if inst.falls_through() { inst.location } else { Location::NONE };
            }
            return;
        }
        let count = self.insts.len();
        // Per instruction: the jumps entering it (how many, the last one), and whether a
        // handler starts there.
        scratch.jump_entries.clear();
        scratch.jump_entries.resize(count, (0, 0));
        scratch.handler_entries.clear();
        scratch.handler_entries.resize(count, false);
        let jumps = &mut scratch.jump_entries;
        let handlers = &mut scratch.handler_entries;
        for &index in &self.jumps {
            let target = self.insts[index].jump_label().and_then(|label| self.labels[label.index()].at);
            if let Some(entry) = target.and_then(|at| jumps.get_mut(at as usize)) {
                *entry = (entry.0 + 1, index);
            }
        }
        if !self.handlers.is_empty() {
            for id in self.insts.iter().filter_map(|inst| inst.handler) {
                let target = self.handlers[id.get() as usize - 1].target;
                if let Some(entry) = self.labels[target.index()].at.and_then(|at| handlers.get_mut(at as usize)) {
                    *entry = true;
                }
            }
        }
        for index in 0..count {
            if self.insts[index].location != Location::NONE || handlers[index] {
                continue;
            }
            let before = index
                .checked_sub(1)
                .filter(|&before| self.insts[before].falls_through());
            let from = match (before, jumps[index]) {
                (Some(before), (0, _)) => Some(before),
                (None, (1, jump)) => Some(jump),
                _ => None,
            };
            if let Some(from) = from {
                self.insts[index].location = self.insts[from].location;
            }
        }
        for &index in &self.jumps {
            let inst = &mut self.insts[index];
            if inst.op == Op::JMP && inst.has_flag(Inst::HIDDEN) {
                inst.location = Location::NONE;
            }
        }
    }

    /// Per instruction (plus one past the end), whether a jump or an exception handler
    /// enters it (labels nothing targets do not count).
    fn entered(&self, entered: &mut Vec<bool>) {
        entered.clear();
        entered.resize(self.insts.len() + 1, false);
        for &i in &self.jumps {
            if let Some(at) = self.insts[i].jump_label().and_then(|label| self.labels[label.index()].at) {
                entered[at as usize] = true;
            }
        }
        if !self.handlers.is_empty() {
            for handler in self.insts.iter().filter_map(|inst| inst.handler) {
                let target = self.handlers[handler.get() as usize - 1].target;
                if let Some(at) = self.labels[target.index()].at {
                    entered[at as usize] = true;
                }
            }
        }
    }

    /// Deletes the instructions marked in `removed`; a label bound to a deleted instruction
    /// moves to the next one kept.
    fn remove_insts(&mut self, removed: &[bool], kept_before: &mut Vec<u32>) {
        if !removed.contains(&true) {
            return;
        }
        kept_before.clear();
        kept_before.reserve(removed.len() + 1);
        let mut kept = 0_u32;
        for &gone in removed {
            kept_before.push(kept);
            kept += u32::from(!gone);
        }
        kept_before.push(kept);
        self.jumps.retain_mut(|index| {
            let i = *index;
            *index = kept_before[i] as usize;
            !removed[i]
        });
        for label in &mut self.labels {
            if let Some(at) = label.at.as_mut() {
                *at = kept_before[*at as usize];
            }
        }
        for region in &mut self.membership {
            region.start = kept_before[region.start as usize];
            region.end = kept_before[region.end as usize];
        }
        let mut index = 0;
        self.insts.retain(|_| {
            index += 1;
            !removed[index - 1]
        });
    }

    // ── jump optimisation ────────────────────────────────────────────────────────

    /// Branch inversion and jump threading before layout (codegen.md §2.0), in this order:
    ///
    /// - a conditional branch over an unconditional `JMP` (the branch targets the instruction
    ///   after the `JMP`, which no other jump or handler enters) becomes the inverted branch to
    ///   the `JMP`'s target, and the `JMP` goes, when the `JMP` has no position or is on the
    ///   branch's line ([`same_line`]: an `if c: break` keeps the `break` line);
    /// - a `JMP` to the next instruction becomes a line marker `NOP` with its position, which
    ///   the next [`Emitter::remove_redundant_nops`] drops unless it is the only instruction of
    ///   its line (CPython keeps the line of `break`, `continue` and a constant `if`/`while`
    ///   test this way);
    /// - a jump or conditional branch whose target is an unconditional `JMP` goes straight to
    ///   that jump's final target, hopping only over `JMP`s [`same_line`] allows;
    /// - a `JMP` that then reaches the implicit `return None` ([`Emitter::implicit_return`])
    ///   becomes a copy of it with the jump's position, and a conditional branch to it goes
    ///   to a copy appended after the last instruction, with the branch's position.
    ///
    /// Only `JMP`s are removed or turned into `NOP`s or returns, none of which can raise, so
    /// positions and the exception table of every raising instruction are unchanged. Loop
    /// headers are recomputed afterwards.
    fn optimise_jumps(&mut self, scratch: &mut FinishScratch) {
        let count = self.insts.len();
        // Only branch inversion needs to know whether a second edge enters the
        // JMP. Most branches have no such JMP and need no per-instruction maps.
        scratch.entered.clear();
        scratch.removed.clear();
        for &index in &self.jumps {
            if scratch.removed.get(index) == Some(&true) {
                continue;
            }
            let inst = self.insts[index];
            let target = |label: Label| self.labels[label.index()].at.map(|at| at as usize);
            if inst.op == Op::JMP {
                let to = target(inst.jump_label().expect("JMP has a label"));
                if to == Some(index + 1) {
                    let marker = &mut self.insts[index];
                    marker.op = Op::NOP;
                    marker.fields = [0; 3];
                    marker.x = 0;
                    marker.jump = JumpField::None;
                    marker.flags |= Inst::LINE_MARKER;
                    self.has_line_markers = true;
                }
            } else if inst.is_conditional_branch()
                && let Some(next) = self.insts.get(index + 1)
                && next.op == Op::JMP
                && !next.has_flag(Inst::RESUME_SKIP)
                && same_line(next, &inst)
                && target(inst.jump_label().expect("branches carry a label")) == Some(index + 2)
            {
                let over = next.jump_label().expect("JMP has a label");
                if scratch.entered.is_empty() {
                    self.entered(&mut scratch.entered);
                }
                if scratch.entered[index + 1] {
                    continue;
                }
                let branch = &mut self.insts[index];
                branch.invert();
                branch.set_jump_label(over);
                scratch.removed.resize(count, false);
                scratch.removed[index + 1] = true;
            }
        }
        self.remove_insts(&scratch.removed, &mut scratch.offsets);
        for &index in &self.jumps {
            let inst = self.insts[index];
            if inst.has_flag(Inst::RESUME_SKIP) || (inst.op != Op::JMP && !inst.is_conditional_branch()) {
                continue;
            }
            let label = inst.jump_label().expect("jumps carry a label");
            let threaded = self.thread(label, index);
            if threaded != label {
                self.insts[index].set_jump_label(threaded);
            }
            let to = self.labels[threaded.index()].at.map(|at| at as usize);
            let exit = to.and_then(|at| self.insts.get(at).copied());
            // CPython inlines a small exit block into the jump reaching it: a forward jump to
            // an explicit `return` returns in place. The copy keeps the return's position and
            // handler, so it behaves as the original; only the jump is saved.
            // A jump on another line (a `break` before the `return`) keeps its line: CPython
            // keeps a `NOP` there, x2 the jump.
            if inst.op == Op::JMP
                && let Some(exit) = exit
                && !exit.has_flag(Inst::IMPLICIT_RETURN)
                && matches!(exit.op, Op::RETURN | Op::RETURN_NONE)
                && to.is_some_and(|at| at > index + 1)
                && same_line(&inst, &exit)
            {
                self.insts[index] = Inst {
                    flags: exit.flags & !Inst::LINE_MARKER,
                    ..exit
                };
                continue;
            }
            let Some(exit) = exit.filter(|exit| {
                exit.has_flag(Inst::IMPLICIT_RETURN) && (to != Some(index + 1) || inst.op != Op::JMP)
            }) else {
                continue;
            };
            if inst.op == Op::JMP {
                // A jump to the implicit `return None` returns in place, at its own line.
                let copy = &mut self.insts[index];
                copy.op = Op::RETURN_NONE;
                copy.fields = [0; 3];
                copy.x = 0;
                copy.jump = JumpField::None;
                copy.flags |= Inst::IMPLICIT_RETURN;
            } else {
                // A branch gets a copy of its own after the last instruction, at its line.
                let label =
                    Label::new(u32::try_from(self.labels.len()).expect("fewer than 2**32 labels"));
                let at = u32::try_from(self.insts.len()).expect("fewer than 2**32 instructions");
                self.labels.push(LabelState {
                    at: Some(at),
                    incoming: None,
                    header: false,
                    back_edge: false,
                });
                self.insts.push(Inst {
                    location: inst.location,
                    handler: None,
                    flags: exit.flags & !Inst::LINE_MARKER,
                    ..exit
                });
                self.insts[index].set_jump_label(label);
            }
        }
        // A return that every predecessor now has a copy of is unreachable.
        scratch.entered.clear();
        scratch.removed.clear();
        // ENTER is always first. Only a return after a terminator can be dead.
        for (before, inst) in self.insts.windows(2).enumerate() {
            if matches!(inst[1].op, Op::RETURN | Op::RETURN_NONE) && !inst[0].falls_through() {
                if scratch.entered.is_empty() {
                    self.entered(&mut scratch.entered);
                }
                if !scratch.entered[before + 1] {
                    scratch.removed.resize(self.insts.len(), false);
                    scratch.removed[before + 1] = true;
                }
            }
        }
        self.remove_insts(&scratch.removed, &mut scratch.offsets);
        for label in &mut self.labels {
            label.back_edge = false;
        }
        for &index in &self.jumps {
            if let Some(label) = self.insts[index].jump_label() {
                let state = &mut self.labels[label.index()];
                if state.at.is_some_and(|at| at as usize <= index) {
                    state.back_edge = true;
                }
            }
        }
    }

    /// The final label of the chain of unconditional `JMP`s starting at `label`, for a jump
    /// at instruction `from`. A hop that would turn the jump backwards is taken only into a
    /// loop header, the only kind of label a backward jump may target.
    fn thread(&self, mut label: Label, from: usize) -> Label {
        for _ in 0..8 {
            let Some(at) = self.labels[label.index()].at.map(|at| at as usize) else {
                break;
            };
            let jump = |inst: &&Inst| {
                inst.op == Op::JMP && at != from && same_line(inst, &self.insts[from])
            };
            let Some(next) = self.insts.get(at).filter(jump) else {
                break;
            };
            let hop = next.jump_label().expect("JMP has a label");
            let state = &self.labels[hop.index()];
            let backward = state.at.is_none_or(|at| at as usize <= from);
            if hop == label || (backward && !state.header) {
                break;
            }
            label = hop;
        }
        label
    }

    fn label_pc(&self, label: Label, layout: &Layout) -> u32 {
        let at = self.labels[label.index()]
            .at
            .expect("jump to a label that was never bound");
        layout.pcs[at as usize]
    }

    /// Assigns PCs, growing short jumps whose displacement does not fit 16 bits until none changes.
    ///
    /// Sizes only grow, so this terminates.
    fn layout(&self, layout: &mut Layout) {
        layout.prefixes.clear();
        layout.prefixes.reserve(self.insts.len());
        layout.pcs.clear();
        layout.pcs.reserve(self.insts.len() + 1);
        let mut pc = 0u32;
        for inst in &self.insts {
            let prefix = inst.prefix_words();
            layout.prefixes.push(prefix);
            layout.pcs.push(pc);
            pc = Self::advance_pc(pc, inst, prefix);
        }
        layout.pcs.push(pc);
        // Every possible displacement fits. Ordinary units need just the first
        // layout pass, without collecting and revisiting their branch instructions.
        if i16::try_from(pc).is_ok() || self.jumps.is_empty() {
            return;
        }
        loop {
            let mut first_growth = self.insts.len();
            for &i in &self.jumps {
                if self.insts[i].jump == JumpField::D && layout.prefixes[i] == 0 {
                    let target = self.insts[i].short_jump().expect("short jump");
                    let displacement =
                        i64::from(self.label_pc(target, layout)) - i64::from(layout.pcs[i + 1]);
                    if i16::try_from(displacement).is_err() {
                        layout.prefixes[i] = 1;
                        first_growth = first_growth.min(i);
                    }
                }
            }
            if first_growth == self.insts.len() {
                return;
            }
            let mut pc = layout.pcs[first_growth];
            for (offset, inst) in self.insts[first_growth..].iter().enumerate() {
                let i = first_growth + offset;
                pc = Self::advance_pc(pc, inst, layout.prefixes[i]);
                layout.pcs[i + 1] = pc;
            }
        }
    }

    fn advance_pc(pc: u32, inst: &Inst, prefix: u8) -> u32 {
        let next = pc + inst.words() + u32::from(prefix);
        assert!(i32::try_from(next).is_ok(), "code object fits in 2**31 words");
        next
    }

    fn encode(&self, layout: &mut Layout) -> (Vec<Ins>, Vec<ExceptionEntry>, Vec<PositionEntry>) {
        // An instruction occupies at most four words (WIDE32, extension, core, X). Below
        // this bound every displacement fits i16: emit once, recording PCs as
        // we go, then fix up just the branches. Only large branching units need
        // the iterative width layout before encoding.
        let prelayout = self.insts.len() > i16::MAX as usize / 4 && !self.jumps.is_empty();
        let capacity = if prelayout {
            self.layout(layout);
            layout.pcs[self.insts.len()] as usize
        } else {
            self.insts.len() + self.extra_words
        };
        let mut words = Vec::with_capacity(capacity);
        // Branches, exception handlers, loop headers and JS entry points all
        // target labels. Without any, no consumer needs the instruction-PC map.
        let need_pcs = !self.labels.is_empty();
        layout.pcs.clear();
        if need_pcs {
            layout.pcs.reserve(self.insts.len() + 1);
        }
        let mut entries: Vec<ExceptionEntry> = Vec::new();
        let mut positions: Vec<PositionEntry> = Vec::with_capacity(self.insts.len());
        for (i, inst) in self.insts.iter().enumerate() {
            let start = u32::try_from(words.len()).expect("code object fits in 2**31 words");
            if need_pcs {
                layout.pcs.push(start);
            }
            let op = inst.op;
            let prefix = if prelayout { layout.prefixes[i] } else { inst.prefix_words() };
            let [a, b, mut c] = inst.fields;
            // A projected await followed by a WIDE jump takes the ordinary boxed path.
            if op == Op::YIELD && c == opflags::YIELD_JS_AWAIT_NEXT_ITEM
                && (if prelayout { layout.prefixes[i + 1] } else { self.insts[i + 1].prefix_words() }) != 0
            {
                c = opflags::YIELD_JS_AWAIT_NEXT;
            }
            match op.info().operands {
                Operands::Abc { .. } if prefix == 2 => {
                    words.extend(Ins::wide32_abc(op, a as u16, b, c));
                }
                Operands::Abc { .. } if prefix == 1 => {
                    words.extend(Ins::wide_abc(op, a as u16, b as u16, c as u16));
                }
                Operands::Abc { .. } => words.push(Ins::abc(op, a as u8, b as u8, c as u8)),
                Operands::Ad { d, .. } if d.is_signed() && prefix != 0 => {
                    words.extend(Ins::wide_aj(op, a as u16, b as i32));
                }
                Operands::Ad { d, .. } if d.is_signed() => {
                    words.push(Ins::aj(op, a as u8, b as i32 as i16));
                }
                Operands::Ad { .. } if prefix != 0 => words.extend(Ins::wide_ad(op, a as u16, b)),
                Operands::Ad { .. } => words.push(Ins::ad(op, a as u8, b as u16)),
            }
            if op.info().x.is_some() {
                words.push(Ins::x(inst.x));
            }
            if positions
                .last()
                .is_none_or(|last| last.location != inst.location)
            {
                positions.push(PositionEntry {
                    pc: start,
                    location: inst.location,
                });
            }
            let Some(handler) = inst.handler else {
                continue;
            };
            let handler = self.handlers[handler.get() as usize - 1];
            let entry = ExceptionEntry {
                start,
                end: u32::try_from(words.len()).expect("code object fits in 2**31 words"),
                target: self.labels[handler.target.index()].at.expect("unbound exception handler"),
                exc_dst: handler.exc.index(),
            };
            if let Some(last) = entries.last_mut()
                && last.end == entry.start
                && last.target == entry.target
                && last.exc_dst == entry.exc_dst
            {
                last.end = entry.end;
            } else if !matches!(inst.op, Op::RETURN | Op::RETURN_NONE) {
                // A return cannot raise in its frame, so an entry that would cover only it (a
                // `return` after a `finally` copy, under the restored lexical regions) is inert.
                entries.push(entry);
            }
        }
        assert!(i32::try_from(words.len()).is_ok(), "code object fits in 2**31 words");
        if need_pcs {
            layout.pcs.push(words.len() as u32);
        }
        for &i in &self.jumps {
            let inst = &self.insts[i];
            let Some(label) = inst.jump_label() else { continue };
            let end = layout.pcs[i + 1];
            let displacement = self.label_pc(label, layout).wrapping_sub(end);
            if inst.jump == JumpField::X {
                words[end as usize - 1] = Ins::x(displacement);
            } else {
                let start = layout.pcs[i] as usize;
                let a = inst.fields[0];
                if words[start].op_byte() == Op::WIDE as u8 {
                    words[start..start + 2].copy_from_slice(&Ins::wide_aj(inst.op, a as u16, displacement as i32));
                } else {
                    words[start] = Ins::aj(inst.op, a as u8, displacement as i16);
                }
            }
        }
        for entry in &mut entries {
            entry.target = layout.pcs[entry.target as usize];
        }
        (words, entries, positions)
    }
}

#[cfg(test)]
mod tests {
    use abi::{BranchSense, CmpFlags, CmpOp, Ins, Op, Operands, Role, Wide};

    use super::{Emitter, FinishScratch, InsId, ScratchStack, UnitMeta};
    use crate::code::{
        CodeFlags, CodeUnit, Constant, ExceptionEntry, Int, Location, PositionEntry,
    };
    use crate::flow::{Flow, SlotSet};
    use crate::operand::{Count, Flags, Imm, Reg};

    fn emitter(nlocals: u32) -> Emitter {
        let mut e = Emitter::new(Flow::new(SlotSet::empty(nlocals), SlotSet::full(nlocals)));
        e.ad(Op::ENTER, (), ());
        e
    }

    fn meta() -> UnitMeta {
        UnitMeta {
            name: "f".into(),
            qualname: "f".into(),
            filename: "t.py".into(),
            first_line: 1,
            flags: CodeFlags::empty(),
            argcount: 0,
            posonly: 0,
            kwonly: 0,
            nlocals: 0,
            framesize: 0,
            slot_names: Vec::new(),
            virtual_tuples: Vec::new(),
            docstring: None,
            js_length: 0,
            js_source: None,
        }
    }

    fn finish(mut e: Emitter) -> CodeUnit {
        assert_eq!(e.limit(), None);
        e.finish(meta(), &mut FinishScratch::default())
    }

    #[test]
    fn recycling_transfers_tables_and_resets_unit_state() {
        let mut stack = ScratchStack::default();
        let mut outer = stack.open(SlotSet::empty(1), SlotSet::full(1), 1);
        outer.set_location(Location::line(7));
        outer.ad(Op::ENTER, (), ());
        let mut child = stack.open(SlotSet::full(1), SlotSet::full(1), 1);
        child.ad(Op::ENTER, (), ());
        let site = child.global_site("child");
        child.ad(Op::LOAD_GLOBAL, Reg::new(20), site);
        child.ad(Op::RETURN, Reg::new(20), ());
        let code = stack.finish(child, meta());
        assert_eq!(code.framesize, 21);
        assert_eq!(code.sites.global.len(), 1);
        outer.code(code);

        let mut sibling = stack.open(SlotSet::empty(1), SlotSet::full(1), 0);
        assert!(!sibling.is_bound(Reg::new(0)));
        sibling.ad(Op::ENTER, (), ());
        sibling.ad(Op::RETURN_NONE, (), ());
        let code = stack.finish(sibling, meta());
        assert!(code.names.is_empty() && code.sites.global.is_empty());
        assert_eq!(code.framesize, 0);
        assert_eq!(code.positions[0].location, Location::NONE);
        outer.code(code);
        let code = stack.finish(outer, meta());
        assert_eq!(code.children.len(), 2);
        assert_eq!(&*code.children[0].names[0], "child");
        assert_eq!(code.positions[0].location, Location::line(7));
    }

    /// One decoded instruction: its PC, opcode, whether it is wide, and its jump target.
    #[derive(Debug, PartialEq, Eq)]
    struct Decoded {
        pc: usize,
        op: Op,
        wide: Option<Wide>,
        target: Option<usize>,
    }

    fn decode(code: &[Ins]) -> Vec<Decoded> {
        let mut out = Vec::new();
        let mut pc = 0;
        while pc < code.len() {
            let start = pc;
            let (core, wide, prefix) = Wide::split(&code[pc..]).expect("valid instruction");
            pc += prefix + 1;
            let op = core.op().expect("valid opcode");
            let x = (op.x_words() == 1).then(|| code[pc]);
            pc += op.x_words();
            let displacement = match (op.info().x, x, op.info().operands) {
                (Some(Role::Jump), Some(x), _) => Some(x.x_displacement()),
                (_, _, Operands::Ad { d: Role::Jump, .. }) => {
                    Some(wide.map_or_else(|| core.sd(), Wide::sd))
                }
                _ => None,
            };
            let target = displacement.map(|d| (pc as isize + d) as usize);
            out.push(Decoded {
                pc: start,
                op,
                wide,
                target,
            });
        }
        out
    }

    #[test]
    fn register_flow_distinguishes_constants_and_nonleading_destinations() {
        let mut e = emitter(4);
        let literal = (0..300)
            .map(|i| e.constant(Constant::Int(Int::Small(i))))
            .last()
            .expect("constants");
        let target = e.label();
        e.ad(Op::LOAD_CONST, Reg::new(0), literal);
        e.abcx(Op::JS_BR_CMP, Reg::new(0), literal, Flags(crate::opflags::JS_BR_CMP_CONST), target);
        e.abc(Op::YIELD, Reg::new(0), Reg::new(3), Flags(0));
        assert!(e.is_bound(Reg::new(3)), "YIELD writes its second operand");
        e.bind(target);
        assert!(!e.is_bound(Reg::new(3)), "the branch skips that write");
        e.ad(Op::RETURN_NONE, (), ());
        assert_eq!(finish(e).framesize, 4, "a VK branch's B is not a register");
    }

    #[test]
    fn wide_is_inserted_when_an_operand_does_not_fit() {
        let mut e = emitter(0);
        e.ad(Op::MOVE, Reg::new(300), Reg::new(2));
        e.abc(Op::ADDVV, Reg::new(1), Reg::new(2), Reg::new(3));
        let k = (0..300)
            .map(|i| e.constant(Constant::Int(Int::Small(i))))
            .last()
            .expect("constants");
        e.abc(Op::ADDVK, Reg::new(1), Reg::new(2), k);
        e.ad(Op::LOAD_CONST, Reg::new(0), k);
        e.ad(Op::LOAD_SMALLINT, Reg::new(0), Imm(-40_000));
        e.ad(Op::LOAD_SMALLINT, Reg::new(0), Imm(-300));
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let decoded = decode(&code.code);
        let ops: Vec<(Op, bool)> = decoded.iter().map(|d| (d.op, d.wide.is_some())).collect();
        assert_eq!(
            ops,
            [
                (Op::ENTER, false),
                (Op::MOVE, true),
                (Op::ADDVV, false),
                (Op::ADDVK, true),
                (Op::LOAD_CONST, false),
                (Op::LOAD_SMALLINT, true),
                (Op::LOAD_SMALLINT, false),
                (Op::RETURN_NONE, false),
            ]
        );
        let wide_move = decoded[1].wide.expect("wide MOVE");
        assert_eq!((wide_move.a(), wide_move.d()), (300, 2));
        assert_eq!(decoded[3].wide.expect("wide ADDVK").c(), 299);
        assert_eq!(decoded[5].wide.expect("wide LOAD_SMALLINT").sd(), -40_000);
        assert_eq!(code.code[9].sd(), -300);
        assert_eq!(code.code.len(), 11);
        assert_eq!(code.framesize, 301);
    }

    #[test]
    fn table_indices_keep_their_high_bits_in_each_operand_layout() {
        let mut e = emitter(1);
        let constant = (0..=0x1_0000)
            .map(|i| e.constant(Constant::Int(Int::Small(i))))
            .last()
            .expect("constants");
        let name = (0..=0x1_0000)
            .map(|i| e.name(&format!("name{i}")))
            .last()
            .expect("names");
        let site = (0..=0x1_0000)
            .map(|_| e.global_site("g"))
            .last()
            .expect("global sites");
        let target = e.label();
        e.ad(Op::LOAD_CONST, Reg::new(0), constant);
        e.ad(Op::STORE_NAME, Reg::new(0), name);
        e.ad(Op::STORE_GLOBAL, Reg::new(0), site);
        e.abcx(Op::JS_BR_CMP, Reg::new(0), constant, Flags(crate::opflags::JS_BR_CMP_CONST), target);
        e.abc(Op::ADDVK, Reg::new(0), Reg::new(0), constant);
        e.bind(target);
        e.ad(Op::RETURN, Reg::new(0), ());
        let code = finish(e);
        let ins = crate::decode::decode(&code.code).expect("valid encoded instructions");
        assert_eq!(ins[1].value(1), 0x1_0000, "32-bit AD constant");
        assert_eq!(ins[2].value(1), 0x1_0000, "32-bit AD name");
        assert_eq!(ins[3].value(1), 0x1_0000, "32-bit AD global site");
        assert_eq!(ins[4].value(1), 0x1_0000, "32-bit ABC B constant");
        assert_eq!(ins[5].value(2), 0x1_0000, "32-bit ABC C constant");
        assert_eq!(ins[4].jump().unwrap().0, i64::from(ins[6].pc));
    }

    #[test]
    fn exits_without_a_position_are_copied_and_positions_propagate() {
        let mut e = emitter(1);
        let otherwise = e.label();
        let end = e.label();
        e.set_location(Location::line(2));
        e.ad(Op::BR_FALSE, Reg::new(0), otherwise);
        e.set_location(Location::line(3));
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.set_location(Location::NONE);
        e.jump(end);
        e.bind(otherwise);
        e.set_location(Location::line(5));
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        // A trailer without a position that two paths reach: each gets its own copy, on the
        // line it came from.
        e.bind(end);
        e.set_location(Location::NONE);
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let ops: Vec<Op> = decode(&code.code)
            .iter()
            .map(|decoded| decoded.op)
            .collect();
        assert_eq!(
            ops,
            [
                Op::ENTER,
                Op::BR_FALSE,
                Op::LOAD_NONE,
                Op::LOAD_NONE,
                Op::RETURN_NONE,
                Op::LOAD_NONE,
                Op::LOAD_NONE,
                Op::RETURN_NONE,
            ]
        );
        assert_eq!(
            code.positions,
            [
                PositionEntry {
                    pc: 0,
                    location: Location::NONE,
                },
                PositionEntry {
                    pc: 1,
                    location: Location::line(2),
                },
                PositionEntry {
                    pc: 2,
                    location: Location::line(3),
                },
                PositionEntry {
                    pc: 5,
                    location: Location::line(5),
                },
            ]
        );
    }

    #[test]
    fn labels_resolve_forward_and_backward_beyond_16_bits() {
        let mut e = emitter(2);
        let top = e.loop_label();
        let far = e.label();
        let body = e.label();
        e.bind(top);
        let lt = u32::from(CmpFlags::new(CmpOp::Lt, BranchSense::IfTrue).to_u8());
        let ge = u32::from(CmpFlags::new(CmpOp::Lt, BranchSense::IfFalse).to_u8());
        e.abcx(Op::BR_CMP_VV, Reg::new(0), Reg::new(1), Flags(lt), far);
        e.abcx(Op::BR_CMP_VV, Reg::new(0), Reg::new(1), Flags(ge), body);
        // Something between the branch and the jump, so the branch is not inverted over it.
        e.ad(Op::LOAD_NONE, Reg::new(1), ());
        e.jump(far);
        // The padding is reachable (through `body`), so the emitter keeps it.
        e.bind(body);
        for _ in 0..40_000 {
            e.ad(Op::NOP, (), ());
        }
        e.jump(top);
        e.bind(far);
        // Not a return at `far`, and a position: a jump to a return, or to a run without a
        // position ending in one, would become a copy of it.
        e.set_location(Location::line(2));
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let decoded = decode(&code.code);
        let far_pc = decoded[decoded.len() - 2].pc;
        assert_eq!(
            (decoded[1].op, decoded[1].target),
            (Op::BR_CMP_VV, Some(far_pc))
        );
        assert_eq!((decoded[2].op, decoded[2].target), (Op::BR_CMP_VV, Some(8)));
        assert_eq!(decoded[3].op, Op::LOAD_NONE);
        assert_eq!(
            (decoded[4].op, decoded[4].wide.is_some(), decoded[4].target),
            (Op::JMP, true, Some(far_pc))
        );
        let back = &decoded[decoded.len() - 3];
        assert_eq!(
            (back.op, back.wide.is_some(), back.target),
            (Op::JMP, true, Some(1))
        );
        assert_eq!(far_pc, 1 + 2 + 2 + 1 + 2 + 40_000 + 2);
        assert_eq!(code.loops, [1]);
    }

    #[test]
    fn branches_over_jumps_are_inverted_and_jump_chains_threaded() {
        let mut e = emitter(1);
        let skip = e.label();
        let top = e.loop_label();
        let exit = e.label();
        let over = e.label();
        let hop = e.label();
        e.jump(skip); // to the next instruction: dropped
        e.bind(skip);
        e.bind(top);
        e.ad(Op::BR_FALSE, Reg::new(0), over);
        e.jump(exit); // the branch skips only this jump: one inverted branch remains
        e.bind(over);
        e.ad(Op::BR_TRUE, Reg::new(0), hop); // threaded through `hop: JMP top`
        e.ad(Op::NOP, (), ());
        e.bind(hop);
        e.jump(top);
        e.bind(exit);
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::aj(Op::BR_TRUE, 0, 3),
                Ins::aj(Op::BR_TRUE, 0, -2),
                Ins::ad(Op::NOP, 0, 0),
                Ins::aj(Op::JMP, 0, -4),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ]
        );
        assert_eq!(code.loops, [1]);
    }

    #[test]
    fn an_inverted_compare_and_branch_flips_its_sense() {
        let mut e = emitter(2);
        let exit = e.label();
        let over = e.label();
        let lt = |sense| u32::from(CmpFlags::new(CmpOp::Lt, sense).to_u8());
        e.abcx(
            Op::BR_CMP_VV,
            Reg::new(0),
            Reg::new(1),
            Flags(lt(BranchSense::IfFalse)),
            over,
        );
        e.jump(exit);
        e.bind(over);
        e.ad(Op::NOP, (), ());
        e.bind(exit);
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::BR_CMP_VV, 0, 1, lt(BranchSense::IfTrue) as u8),
                Ins::x_jump(1),
                Ins::ad(Op::NOP, 0, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ]
        );
    }

    #[test]
    fn a_jump_grows_when_a_jump_it_crosses_grows() {
        // Conditional branches, so the padding after them stays reachable and is emitted.
        let mut e = emitter(1);
        let inner_target = e.label();
        let outer_target = e.label();
        e.ad(Op::BR_TRUE, Reg::new(0), inner_target);
        e.ad(Op::BR_FALSE, Reg::new(0), outer_target);
        for _ in 0..32_766 {
            e.ad(Op::NOP, (), ());
        }
        e.bind(inner_target);
        for _ in 0..40_000 {
            e.ad(Op::NOP, (), ());
        }
        e.bind(outer_target);
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let decoded = decode(&code.code);
        let inner_pc = decoded[3 + 32_766].pc;
        let outer_pc = decoded.last().expect("RETURN_NONE").pc;
        assert_eq!(
            (decoded[1].wide.is_some(), decoded[1].target),
            (true, Some(inner_pc))
        );
        assert_eq!(
            (decoded[2].wide.is_some(), decoded[2].target),
            (true, Some(outer_pc))
        );
        assert_eq!(inner_pc, 1 + 2 + 2 + 32_766);
    }

    #[test]
    fn nested_regions_flatten_to_innermost_handlers() {
        let mut e = emitter(0);
        let outer = e.label();
        let inner = e.label();
        let outer_region = e.push_handler(outer, Reg::new(1));
        e.ad(Op::NOP, (), ());
        let inner_region = e.push_handler(inner, Reg::new(2));
        e.ad(Op::NOP, (), ());
        e.pop_handler(inner_region);
        e.ad(Op::NOP, (), ());
        e.pop_handler(outer_region);
        e.ad(Op::RETURN_NONE, (), ());
        e.bind(inner);
        e.ad(Op::RETURN_NONE, (), ());
        e.bind(outer);
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let entry = |start, end, target, exc_dst| ExceptionEntry {
            start,
            end,
            target,
            exc_dst,
        };
        assert_eq!(
            code.exceptions,
            [entry(1, 2, 6, 1), entry(2, 3, 5, 2), entry(3, 4, 6, 1)]
        );
        assert_eq!(code.framesize, 3);
    }

    #[test]
    fn a_return_alone_in_a_region_gets_no_entry() {
        let mut e = emitter(1);
        let handler = e.label();
        let first = e.push_handler(handler, Reg::new(0));
        e.ad(Op::NOP, (), ());
        let suspended = e.suspend_handlers(0);
        e.ad(Op::NOP, (), ());
        e.resume_handlers(suspended);
        e.ad(Op::RETURN_NONE, (), ());
        e.pop_handler(first);
        e.bind(handler);
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let entry = ExceptionEntry {
            start: 1,
            end: 2,
            target: 4,
            exc_dst: 0,
        };
        assert_eq!(
            code.exceptions,
            [entry],
            "the RETURN_NONE at pc 3 starts no entry"
        );
    }

    #[test]
    fn line_markers_stay_only_where_they_mark_a_line_of_their_own() {
        let mut e = emitter(1);
        let target = e.label();
        e.set_location(Location::line(2));
        e.line_nop(); // the next instruction is on line 2: dropped
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.set_location(Location::line(3));
        e.line_nop(); // alone on line 3: kept
        e.set_location(Location::line(4));
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.ad(Op::BR_TRUE, Reg::new(0), target);
        e.line_nop(); // falls from a line-4 instruction: dropped
        e.set_location(Location::line(5));
        e.line_nop(); // two markers on line 5: the second stays
        e.line_nop();
        e.bind(target);
        e.set_location(Location::line(4));
        e.line_nop(); // a jump target: kept although the instruction before is on line 4
        e.set_location(Location::line(6));
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        let ops: Vec<Op> = decode(&code.code).into_iter().map(|d| d.op).collect();
        assert_eq!(
            ops,
            [
                Op::ENTER,
                Op::LOAD_NONE,
                Op::NOP,
                Op::LOAD_NONE,
                Op::BR_TRUE,
                Op::NOP,
                Op::NOP,
                Op::RETURN_NONE,
            ]
        );
        let lines: Vec<u32> = code
            .positions
            .iter()
            .map(|entry| entry.location.line)
            .collect();
        assert_eq!(lines, [0, 2, 3, 4, 5, 4, 6]);
    }

    #[test]
    fn a_jump_to_the_next_instruction_keeps_its_line_as_a_marker() {
        let mut e = emitter(1);
        let next = e.label();
        e.set_location(Location::line(2));
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.set_location(Location::line(3));
        e.jump(next); // `break` to the next instruction: a NOP on line 3 stays
        e.bind(next);
        e.set_location(Location::line(4));
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::LOAD_NONE, 0, 0),
                Ins::ad(Op::NOP, 0, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ]
        );
    }

    #[test]
    fn positions_are_run_length_encoded() {
        let mut e = emitter(0);
        e.set_location(Location::line(2));
        e.ad(Op::NOP, (), ());
        e.ad(Op::NOP, (), ());
        e.set_location(Location::line(3));
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(
            code.positions,
            [
                PositionEntry {
                    pc: 0,
                    location: Location::NONE
                },
                PositionEntry {
                    pc: 1,
                    location: Location::line(2)
                },
                PositionEntry {
                    pc: 3,
                    location: Location::line(3)
                },
            ]
        );
    }

    #[test]
    fn definite_assignment_follows_jumps() {
        let mut e = emitter(3);
        let x = Reg::new(0);
        let y = Reg::new(1);
        assert!(!e.is_bound(x));
        e.ad(Op::LOAD_NONE, x, ());
        assert!(e.is_bound(x));
        let skip = e.label();
        e.ad(Op::BR_TRUE, x, skip);
        e.ad(Op::LOAD_NONE, y, ());
        e.bind(skip);
        assert!(
            e.is_bound(x) && !e.is_bound(y),
            "y is bound on one path only"
        );
        e.ad(Op::DELETE_LOCAL, x, ());
        assert!(!e.is_bound(x));
        e.ad(Op::LOAD_LOCAL, Reg::new(2), x);
        assert!(
            e.is_bound(x),
            "a successful checked load proves the local bound"
        );
        e.abc(Op::BUILD_TUPLE, y, Reg::new(0), Count(0));
        e.ad(Op::RETURN_NONE, (), ());
        assert!(e.is_bound(y), "unreachable code sees every slot bound");
        let skipped = e.label();
        e.bind(skipped);
        assert!(!e.is_reachable());
    }

    #[test]
    fn loop_headers_keep_only_stable_slots() {
        let mut stable = SlotSet::full(2);
        stable.remove(1);
        let mut e = Emitter::new(Flow::new(SlotSet::empty(2), stable));
        e.ad(Op::ENTER, (), ());
        e.ad(Op::LOAD_NONE, Reg::new(0), ());
        e.ad(Op::LOAD_NONE, Reg::new(1), ());
        let top = e.loop_label();
        e.bind(top);
        assert!(e.is_bound(Reg::new(0)));
        assert!(
            !e.is_bound(Reg::new(1)),
            "a slot that may be deleted in the loop is not proven at the header"
        );
    }

    #[test]
    fn dead_code_is_lowered_but_not_emitted() {
        let mut e = emitter(1);
        let live = e.label();
        e.ad(Op::BR_FALSE, Reg::new(0), live);
        e.ad(Op::RETURN_NONE, (), ());
        assert_eq!(
            e.ad(Op::LOAD_NONE, Reg::new(0), ()),
            InsId::DEAD,
            "x = None after return"
        );
        let site = e.attr_site("a");
        let pending = e.abc(Op::LOAD_ATTR, Reg::PENDING, Reg::new(0), site);
        e.set_dest(pending, Reg::new(0));
        let dead_loop = e.loop_label();
        e.bind(dead_loop);
        assert!(
            !e.is_reachable(),
            "a label with no live incoming jump leaves the code dead"
        );
        e.jump(dead_loop);
        let dead_region_handler = e.label();
        let region = e.push_handler(dead_region_handler, Reg::new(0));
        e.ad(Op::NOP, (), ());
        e.pop_handler(region);
        e.bind(dead_region_handler);
        assert!(
            !e.is_reachable(),
            "a dead region gives its handler no incoming edge"
        );
        e.bind(live);
        assert!(e.is_reachable());
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(
            code.code,
            [
                Ins::ad(Op::ENTER, 0, 0),
                Ins::aj(Op::BR_FALSE, 0, 1),
                Ins::ad(Op::RETURN_NONE, 0, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ]
        );
        assert!(code.loops.is_empty() && code.exceptions.is_empty());
    }

    #[test]
    fn only_loop_labels_with_a_back_edge_are_loop_headers() {
        let mut e = emitter(0);
        let unused = e.loop_label();
        e.bind(unused);
        e.ad(Op::NOP, (), ());
        let used = e.loop_label();
        e.bind(used);
        e.ad(Op::NOP, (), ());
        e.jump(used);
        let code = finish(e);
        assert_eq!(
            code.loops,
            [2],
            "the header at pc 1 that nothing jumps back to is not listed"
        );
    }

    /// Role checks run in debug builds only; release units are verified where they persist.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "cannot fill role")]
    fn operands_are_checked_against_roles() {
        let mut e = emitter(0);
        let k = e.constant(Constant::None);
        e.ad(Op::MOVE, Reg::new(0), k);
    }

    #[test]
    #[should_panic(expected = "backward jump")]
    fn backward_jumps_need_a_loop_label() {
        let mut e = emitter(0);
        let label = e.label();
        e.bind(label);
        e.jump(label);
    }

    #[test]
    fn pending_destinations_and_retargeting() {
        let mut e = emitter(1);
        let site = e.attr_site("a");
        let ins = e.abc(Op::LOAD_ATTR, Reg::PENDING, Reg::new(3), site);
        e.set_dest(ins, Reg::new(0));
        assert!(e.is_bound(Reg::new(0)));
        e.abc(Op::ADDVV, Reg::new(4), Reg::new(3), Reg::new(3));
        assert!(e.retarget(Reg::new(4), Reg::new(5)));
        assert!(!e.retarget(Reg::new(4), Reg::new(5)));
        let label = e.label();
        e.bind(label);
        assert!(
            !e.retarget(Reg::new(5), Reg::new(6)),
            "never across a jump target"
        );
        e.ad(Op::RETURN_NONE, (), ());
        let code = finish(e);
        assert_eq!(code.code[1], Ins::abc(Op::LOAD_ATTR, 0, 3, 0));
        assert_eq!(code.code[2], Ins::abc(Op::ADDVV, 5, 3, 3));
        assert_eq!(code.sites.attr.len(), 1);
    }
}
