//! The engine's machine code and state as a crash report reads them (the `x2` crash handler,
//! crates/cli/src/crash.rs), taken once on the crashing thread by [`Snapshot::take`].
//!
//! The regions are the code the JIT made (trace bodies, promoted fast exit blocks, baseline
//! functions, baseline runtime stubs), titled as `--jit-dump=asm` and `--jit-perf` name them.
//! A pc maps to its region ([`Snapshot::find`]), then to the exit a trace was heading for
//! ([`Place::next_exit`]) or the bytecode word baseline code ran ([`Place::word`]); each region
//! lists as `--jit-dump=asm` does ([`Region::lines`]).
//!
//! The crash may come in the middle of an engine change: taking a snapshot borrows the
//! engine's state with `try_borrow` (a busy part is missing, [`Snapshot::busy`]), never panics
//! and reads no file.

use core::ptr::NonNull;
use std::rc::Rc;

use objects::Gc;
use vm::code::Code;

use crate::engine::{Engine, Options, Stats};
use crate::listing::{Listing, Marking, Note, NoteKind, Stubs, code_title, text, trace_title};
use crate::target::EXIT_STUB_BYTES;
use crate::trace::Trace;

/// Instructions [`Place::next_exit`] decodes at most.
const MAX_DECODE: usize = 1 << 16;

/// Instructions [`Place::caller`] scans forward at most.
const MAX_SCAN: usize = 1 << 12;

/// The address bits of a return address: arm64 pointer authentication signs the bits above.
const ADDRESS_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// The title of the baseline runtime's direct entry stub (handler registers, the driver's
/// return address).
const RUNTIME_DIRECT: &str = "runtime direct";
/// The title of the baseline runtime's C-ABI trampoline.
const RUNTIME_TRAMPOLINE: &str = "runtime trampoline";
/// The title of the stub that leaves an activation for the interpreter (with the
/// trampoline's return after it).
const RUNTIME_EXIT_CONTINUE: &str = "runtime exit_continue";
/// The title of the stub that leaves an activation with a driver word.
const RUNTIME_EXIT_WORD: &str = "runtime exit_word";

/// The engine's code and state at one moment.
#[derive(Debug)]
pub struct Snapshot {
    /// The code regions, sorted by start, non-overlapping.
    pub regions: Vec<Region>,
    /// The traces of the current generation and of the retired generations still kept, in
    /// id order.
    pub traces: Vec<Rc<Trace>>,
    /// The engine's options.
    pub options: Options,
    /// The event counters (`None` when the state was busy).
    pub stats: Option<Stats>,
    /// The recording in progress.
    pub recording: Option<Recording>,
    /// A part of the engine's state was mutably borrowed (the crash came during an install,
    /// a flush or a compilation): what that part holds is missing.
    pub busy: bool,
}

/// A recording in progress.
#[derive(Clone, Copy, Debug)]
pub struct Recording {
    /// The code object it started in.
    pub code: Gc<Code>,
    /// Its start pc: a word offset in `code`.
    pub pc: u32,
}

/// A range of machine code the JIT made.
#[derive(Debug)]
pub struct Region {
    /// The address of its first byte.
    pub start: u64,
    /// Its bytes.
    pub len: u64,
    /// Its name in `--jit-dump=asm` and `--jit-perf`.
    pub title: String,
    /// What it is.
    pub kind: RegionKind,
}

/// What a [`Region`] holds.
#[derive(Debug)]
pub enum RegionKind {
    /// A trace's code: its body, exit stubs and data.
    Trace(Rc<Trace>),
    /// The restore block a trace's exit was promoted to.
    FastExit {
        /// The trace.
        trace: Rc<Trace>,
        /// The exit.
        exit: u32,
    },
    /// A baseline-compiled function.
    Baseline {
        /// Its code object.
        code: Gc<Code>,
        /// The address of the code of word 0 (`ENTER`).
        entry: u64,
        /// Code offset per execution-copy word (0: none).
        map: Vec<u32>,
        /// Bytes of the instructions' section (the slow paths follow).
        hot: u64,
        /// Offset of the constant pool (the region's length without one).
        pool: u64,
        /// A flush retired it while activations of it ran.
        retired: bool,
        /// The baseline runtime stubs by address, which its branches name.
        symbols: Rc<[(u64, &'static str)]>,
    },
    /// Baseline runtime stubs.
    Runtime {
        /// The stubs by address, which their branches name.
        symbols: Rc<[(u64, &'static str)]>,
    },
}

/// A pc inside a region.
#[derive(Clone, Copy, Debug)]
pub struct Place<'a> {
    /// The region.
    pub region: &'a Region,
    /// The pc's offset from its start.
    pub offset: u64,
}

/// One line of a region's annotated disassembly.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Line {
    /// The address of the code an instruction (or data) line lists; `None` for a note or the
    /// region's title.
    pub address: Option<u64>,
    /// The line's text, without a newline.
    pub text: String,
}

/// What a crash report names a code object by.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct CodeInfo {
    /// The code object's address.
    pub address: u64,
    /// Its `co_qualname`.
    pub qualname: String,
    /// Its file name.
    pub file: String,
    /// Its first line.
    pub first_line: u32,
    /// It was compiled from JavaScript (`CodeFlags::JS`), not Python.
    pub javascript: bool,
}

impl CodeInfo {
    /// The names of `code`.
    pub fn of(code: Gc<Code>) -> Self {
        Self {
            address: code.as_ptr().addr() as u64,
            qualname: text(code.qualname()),
            file: text(code.filename()),
            first_line: code.first_line(),
            javascript: code.has_flags(compiler::CodeFlags::JS),
        }
    }
}

/// The code object exit `exit` of `trace` resumes in and the source line of its resume pc.
///
/// The code is the innermost inlined frame's, else the trace's; `None` for an exit inside
/// inlined generator bodies, whose code the snapshot does not name, or no such exit.
pub fn resume(trace: &Trace, exit: usize) -> Option<(Gc<Code>, u32)> {
    let snapshot = trace.snapshots.get(exit)?;
    if !snapshot.generators.is_empty() {
        return None;
    }
    let code = snapshot
        .frames
        .last()
        .map_or(Some(trace.code), |frame| frame.function.code())?;
    Some((code, code.location(snapshot.pc).line))
}

/// A baseline function's record, read before the runtime stubs are known.
struct Function {
    code: Gc<Code>,
    start: u64,
    len: u64,
    entry: u64,
    map: Vec<u32>,
    hot: u64,
    pool: u64,
    retired: bool,
}

impl Snapshot {
    /// The code and state of `engine` now.
    pub fn take(engine: &Engine) -> Self {
        let mut busy = false;
        let current = engine.try_traces();
        busy |= current.is_none();
        let (mut traces, stats) = current.map_or_else(
            || (Vec::new(), None),
            |(traces, stats)| (traces, Some(stats)),
        );
        match engine.try_retired_traces() {
            Some(retired) => traces.extend(retired),
            None => busy = true,
        }
        traces.sort_by_key(|trace| trace.id);
        traces.dedup_by_key(|trace| trace.id);
        let mut regions = Vec::new();
        for trace in &traces {
            regions.push(Region {
                start: trace.start.addr() as u64,
                len: trace.len as u64,
                title: trace_title(trace.id, trace.code, trace.kind, trace.anchor, trace.parent),
                kind: RegionKind::Trace(Rc::clone(trace)),
            });
            let slots = trace.fast_slots.get().map_or(&[][..], |slots| &slots[..]);
            for (exit, slot) in slots.iter().enumerate() {
                let (block, len) = slot.block.get();
                let exit = u32::try_from(exit).unwrap_or(u32::MAX);
                if slot.tail.get() != 0 && len != 0 {
                    regions.push(Region {
                        start: block as u64,
                        len: len as u64,
                        title: crate::listing::fast_exit_title(trace, exit),
                        kind: RegionKind::FastExit {
                            trace: Rc::clone(trace),
                            exit,
                        },
                    });
                }
            }
        }
        if let Some(tier) = engine.baseline() {
            let mut functions = Vec::new();
            let runtime = tier.inspect(|record, retired| {
                functions.push(Function {
                    code: record.code(),
                    start: record.start.addr() as u64,
                    len: record.len() as u64,
                    entry: record.entry.addr() as u64,
                    map: record.offsets().to_vec(),
                    hot: record.hot() as u64,
                    pool: record.pool() as u64,
                    retired,
                });
            });
            let runtime = runtime.unwrap_or_else(|| {
                busy = true;
                None
            });
            let symbols: Rc<[(u64, &'static str)]> = runtime
                .map_or_else(Vec::new, |block| block.stubs.symbols())
                .into();
            for function in functions {
                regions.push(Region {
                    start: function.start,
                    len: function.len,
                    title: format!("baseline {}", code_title(function.code)),
                    kind: RegionKind::Baseline {
                        code: function.code,
                        entry: function.entry,
                        map: function.map,
                        hot: function.hot,
                        pool: function.pool,
                        retired: function.retired,
                        symbols: Rc::clone(&symbols),
                    },
                });
            }
            if let Some(block) = runtime {
                runtime_regions(&mut regions, &block, &symbols);
            }
        }
        regions.sort_by_key(|region| region.start);
        let mut end = 0;
        regions.retain(|region| {
            let keep = region.len != 0 && region.start >= end;
            if keep {
                end = region.start.saturating_add(region.len);
            }
            keep
        });
        let recording = engine.recording().and_then(|(code, pc)| {
            let header = NonNull::new(core::ptr::with_exposed_provenance_mut::<abi::GcHeader>(
                code,
            ))?;
            // SAFETY: the engine records the address of the live code object the recording
            // started in, which the recorder roots until the recording ends.
            let code = unsafe { Gc::<Code>::from_header(header) };
            let word = pc.checked_sub(code.at(0).addr())? / size_of::<abi::Ins>();
            Some(Recording {
                code,
                pc: u32::try_from(word).ok()?,
            })
        });
        Self {
            regions,
            traces,
            options: *engine.options(),
            stats,
            recording,
            busy,
        }
    }

    /// The region `pc` lies in, and where.
    pub fn find(&self, pc: u64) -> Option<Place<'_>> {
        let index = self
            .regions
            .partition_point(|region| region.start <= pc)
            .checked_sub(1)?;
        let region = &self.regions[index];
        let offset = pc - region.start;
        (offset < region.len).then_some(Place { region, offset })
    }
}

/// Adds the baseline runtime stubs of `block` as regions, each up to the next one, named by
/// `symbols` (code before the first stub is `x2 baseline runtime`).
fn runtime_regions(
    regions: &mut Vec<Region>,
    block: &crate::baseline::RuntimeBlock,
    symbols: &Rc<[(u64, &'static str)]>,
) {
    let start = block.start as u64;
    let end = start.saturating_add(block.len as u64);
    let mut stubs: Vec<(u64, &'static str)> = [
        (block.stubs.direct.addr() as u64, RUNTIME_DIRECT),
        (block.stubs.trampoline.addr() as u64, RUNTIME_TRAMPOLINE),
    ]
    .into_iter()
    .chain(symbols.iter().copied())
    .filter(|&(address, _)| (start..end).contains(&address))
    .collect();
    stubs.sort_by_key(|&(address, _)| address);
    stubs.dedup_by_key(|&mut (address, _)| address);
    let first = stubs.first().map_or(end, |&(address, _)| address);
    if first > start {
        stubs.insert(0, (start, "x2 baseline runtime"));
    }
    for (index, &(address, name)) in stubs.iter().enumerate() {
        let next = stubs.get(index + 1).map_or(end, |&(next, _)| next);
        regions.push(Region {
            start: address,
            len: next - address,
            title: name.to_owned(),
            kind: RegionKind::Runtime {
                symbols: Rc::clone(symbols),
            },
        });
    }
}

impl Region {
    /// Its machine code, read in place.
    fn bytes(&self) -> &[u8] {
        let len = usize::try_from(self.len).unwrap_or(0);
        // SAFETY: the engine mapped `[start, start + len)` for this code and unmaps it only in
        // a flush, after the code it lists was dropped; a crash report reads it under a
        // fault-recovery section anyway (other threads keep running).
        unsafe {
            core::slice::from_raw_parts(
                core::ptr::with_exposed_provenance(self.start as usize),
                len,
            )
        }
    }

    /// Its annotated disassembly as `--jit-dump=asm` prints it, line by line, read in place:
    /// [`Self::lines_of`] its bytes.
    pub fn lines(&self) -> Vec<Line> {
        self.lines_of(self.bytes())
    }

    /// The annotated disassembly of `code`, the region's bytes (a copy, perhaps a prefix):
    /// the title, then the notes of its listing interleaved with its instructions.
    ///
    /// A trace installed with a listing (`--jit-dump`, `--jit-perf`) has its notes (regions,
    /// IR, exits, bytecode, source); one without has its region starts, and branches to its
    /// exit stubs and loop start named and its data printed as words. A fast exit block has
    /// its header, a baseline function the bytecode notes of its map (source notes without
    /// their text: no file is read) and the runtime stubs named, the runtime stubs the names
    /// of the stubs they branch to.
    pub fn lines_of(&self, code: &[u8]) -> Vec<Line> {
        let mut lines = Vec::new();
        let mut line = |address, text: &str| {
            lines.push(Line {
                address,
                text: text.to_owned(),
            });
        };
        let origin = self.start;
        match &self.kind {
            RegionKind::Trace(trace) => {
                if let Some(listing) = trace.listing.get() {
                    listing.render_lines(code, origin, &mut line);
                } else {
                    let layout = trace.layout.get().copied().unwrap_or_default();
                    let entry = trace.entry.addr().saturating_sub(trace.start.addr());
                    let region = |offset, text: &str| Note {
                        offset,
                        kind: NoteKind::Region,
                        text: text.to_owned(),
                    };
                    let mut notes = Vec::with_capacity(3);
                    if entry != 0 {
                        notes.push(region(0, "-- cold paths"));
                    }
                    notes.push(region(entry, "-- body"));
                    notes.push(region(trace.exit_stubs, "-- exit stubs"));
                    notes.sort_by_key(|note| note.offset);
                    Marking {
                        notes: &notes,
                        stubs: Some(Stubs {
                            offset: trace.exit_stubs,
                            count: trace.snapshots.len() + 1,
                        }),
                        loop_start: layout.loop_start,
                        symbols: &[],
                        data: layout.data.unwrap_or(usize::MAX),
                    }
                    .render(&self.title, code, origin, &mut line);
                }
            }
            RegionKind::FastExit { trace, exit } => {
                Listing::fast_exit(trace, *exit).render_lines(code, origin, &mut line);
            }
            RegionKind::Baseline {
                code: function,
                map,
                pool,
                symbols,
                ..
            } => {
                Listing::baseline_with(*function, map, symbols.to_vec(), false)
                    .with_data(usize::try_from(*pool).unwrap_or(usize::MAX))
                    .render_lines(code, origin, &mut line);
            }
            RegionKind::Runtime { symbols } => Marking {
                notes: &[],
                stubs: None,
                loop_start: None,
                symbols,
                data: usize::MAX,
            }
            .render(&self.title, code, origin, &mut line),
        }
        lines
    }
}

impl Place<'_> {
    /// In a trace: the exit whose stub the first branch to an exit stub at or after the
    /// offset reaches (decoding forward from it, bounded), the snapshot of where the trace was
    /// in the bytecode; in an exit stub, its exit. In a fast exit block: its exit. `None`
    /// elsewhere.
    pub fn next_exit(&self) -> Option<u32> {
        let trace = match &self.region.kind {
            RegionKind::FastExit { exit, .. } => return Some(*exit),
            RegionKind::Trace(trace) => trace,
            RegionKind::Baseline { .. } | RegionKind::Runtime { .. } => return None,
        };
        let count = trace.snapshots.len() + 1;
        let stubs = trace.exit_stubs;
        // The exit of the stub containing `offset`.
        let stub = |offset: usize| {
            let index = offset.checked_sub(stubs)? / EXIT_STUB_BYTES;
            u32::try_from(index).ok().filter(|_| index < count)
        };
        let mut at = usize::try_from(self.offset).ok()?;
        if at >= stubs {
            return stub(at);
        }
        let code = self.region.bytes();
        let end = stubs.min(code.len());
        let origin = self.region.start;
        for _ in 0..MAX_DECODE {
            if at >= end {
                break;
            }
            let insn = isa::decode(&code[at..end], origin.wrapping_add(at as u64));
            // A branch to the first byte of a stub.
            if let Some(exit) = insn
                .target
                .and_then(|target| target.checked_sub(origin))
                .and_then(|offset| usize::try_from(offset).ok())
                .filter(|&offset| {
                    offset >= stubs && (offset - stubs).is_multiple_of(EXIT_STUB_BYTES)
                })
                .and_then(stub)
            {
                return Some(exit);
            }
            at += insn.len.max(1);
        }
        None
    }

    /// In a baseline function: the execution-copy word (bytecode pc) whose instruction's code
    /// (in the instructions' section, not a slow path) contains the offset.
    pub fn word(&self) -> Option<u32> {
        let RegionKind::Baseline { map, hot, .. } = &self.region.kind else {
            return None;
        };
        if self.offset >= *hot {
            return None;
        }
        let mut best: Option<(u32, usize)> = None;
        for (word, &at) in map.iter().enumerate() {
            if at != 0 && u64::from(at) <= self.offset && best.is_none_or(|(found, _)| at >= found)
            {
                best = Some((at, word));
            }
        }
        best.and_then(|(_, word)| u32::try_from(word).ok())
    }
}

/// Where the code that entered a JIT frame resumes, and its registers then.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Caller {
    /// The return address into the caller.
    pub pc: u64,
    /// The caller's stack pointer after the return (the JIT frame's canonical frame address).
    pub sp: u64,
    /// The caller's frame pointer (x29 / rbp) after the return.
    pub fp: u64,
}

impl Place<'_> {
    /// The frame the JIT code at this place runs in, unwound: given the registers it ran with
    /// (`sp`, `fp` = x29/rbp, and on arm64 `lr`), whether the place is the interrupted pc
    /// (`innermost`) or a return address into it (a helper or runtime call returns here;
    /// looked up at `ret - 1`, the call's last byte, as a stack walk does), and `read`, which
    /// reads a stack word (`None`: unreadable). `None` when the rule cannot tell.
    ///
    /// Trace code (side and linked traces too) runs in `x2_jit_enter`'s frame, whose caller
    /// is the Rust function that called it. A frame `x2_jit_enter_direct` built for a direct
    /// entry from the threaded driver (its return address is that stub's resume point) is
    /// skipped with the stub: the caller is the driver's, whose return address the stub saved
    /// in the frame (arm64: the x28 slot; x86-64: the rbx slot). Baseline code runs in an
    /// activation, whose caller is what its trampoline or direct entry returns to.
    ///
    /// - **arm64 traces and fast exit blocks**: x29 is `x2_jit_enter`'s frame record
    ///   throughout. In a fast exit block's epilogue the record is read at sp from its
    ///   `ldp x29, x30, [sp], #96` on, and after that load the caller is `lr`.
    /// - **x86-64 traces and fast exit blocks**: `rbp` is a value register, so the frame is
    ///   found from rsp, which is the spill base apart from pushes and save areas. The code is
    ///   decoded forward from the pc, counting rsp's changes, to a branch whose target fixes rsp
    ///   (an exit stub, another trace), or to the fast exit epilogue's `ret`. `None` when the
    ///   decoding reaches an indirect jump or the trace's own code from a fast exit block,
    ///   or finds no such point within its bound.
    /// - **arm64 baseline code**: x29 is the activation's frame record; the dispatch-table
    ///   slot tells a trampoline activation (0; the trampoline's frame record lies above)
    ///   from a direct one.
    /// - **x86-64 baseline functions**: rsp is the activation (templates never move it), and
    ///   `rbp` stays the entering code's.
    /// - **Runtime stubs**: the activation as above. An interrupted pc is decoded forward to
    ///   where the stub sets up or pops the activation or the entry frame, so prologues and
    ///   epilogues are handled; on x86-64 a direct jump to another stub takes that stub's rsp
    ///   at entry (a `call`ed stub's is 8 below the activation). `None` for a stub this rule
    ///   does not know.
    pub fn caller(
        &self,
        sp: u64,
        fp: u64,
        lr: u64,
        innermost: bool,
        read: &dyn Fn(u64) -> Option<u64>,
    ) -> Option<Caller> {
        let at = if innermost {
            self.offset
        } else {
            self.offset.checked_add(1)?
        };
        Frame {
            region: self.region,
            at: usize::try_from(at).ok()?,
            sp,
            fp,
            lr,
            innermost,
            read,
        }
        .caller()
    }
}

/// One JIT frame being unwound: [`Place::caller`]'s inputs.
struct Frame<'a> {
    /// The region the pc lies in.
    region: &'a Region,
    /// The pc's offset in the region (a return address's for an outer frame).
    at: usize,
    /// The stack pointer.
    sp: u64,
    /// x29 / rbp.
    fp: u64,
    /// The link register (arm64).
    #[cfg_attr(not(target_arch = "aarch64"), expect(dead_code, reason = "arm64 only"))]
    lr: u64,
    /// Whether the pc was interrupted (else it is a return address).
    #[cfg_attr(not(target_arch = "aarch64"), expect(dead_code, reason = "arm64 only"))]
    innermost: bool,
    /// Reads a stack word.
    read: &'a dyn Fn(u64) -> Option<u64>,
}

impl Frame<'_> {
    /// Whether this is a runtime stub's region titled `title`.
    fn is_stub(&self, title: &str) -> bool {
        matches!(self.region.kind, RegionKind::Runtime { .. }) && self.region.title == title
    }

    /// The offset in the region of an address, when it lies in it.
    fn inside(&self, address: u64) -> Option<usize> {
        address
            .checked_sub(self.region.start)
            .filter(|&offset| offset < self.region.len)
            .and_then(|offset| usize::try_from(offset).ok())
    }
}

/// Bytes of `x2_jit_enter`'s frame from its frame record (x29) to the caller's sp
/// (entry/arm64.rs: x29/x30 and x19-x28).
#[cfg(target_arch = "aarch64")]
const ENTER_FRAME: u64 = 96;

/// Bytes of the baseline trampoline's frame from its frame record to the caller's sp (x29/x30,
/// then the saved register pairs).
#[cfg(target_arch = "aarch64")]
const TRAMPOLINE_FRAME: u64 = 16 + 16 * crate::baseline::arm64::SAVED_PAIRS.len() as u64;

/// Where `x2_jit_enter_direct` keeps the driver's lr in `x2_jit_enter`'s frame: the x28 slot,
/// above the frame record (entry/arm64.rs).
#[cfg(target_arch = "aarch64")]
const DIRECT_LR_SLOT: u64 = 88;

/// The resume point of `x2_jit_enter_direct`, the return address of the frames it builds: the
/// target of its `adr x16` (entry/arm64.rs).
#[cfg(target_arch = "aarch64")]
fn direct_resume() -> Option<u64> {
    let stub = crate::entry::x2_jit_enter_direct as *const () as u64;
    (0..32u64).find_map(|index| {
        let at = stub + 4 * index;
        // SAFETY: the stub's code is mapped, longer than the `adr` this stops at.
        let word = unsafe { core::ptr::with_exposed_provenance::<u32>(at as usize).read() };
        // `adr x16, label`.
        (word & 0x9f00_001f == 0x1000_0010).then(|| {
            let imm = ((word >> 5) & 0x7_ffff) << 2 | (word >> 29) & 3;
            at.wrapping_add_signed(i64::from((imm << 11).cast_signed() >> 11))
        })
    })
}

/// `mov x29, sp`.
#[cfg(target_arch = "aarch64")]
const MOV_FP_SP: u32 = 0x9100_03fd;

/// What decoding arm64 code forward from a pc meets first ([`Frame::ahead`]).
#[cfg(target_arch = "aarch64")]
enum Ahead {
    /// `stp x29, x30, [sp, #-n]!`: no frame record pushed yet; sp at it.
    Push(u64),
    /// `mov x29, sp`, with sp at it; `last`: no other one follows in the region.
    SetFp { sp: u64, last: bool },
    /// `ldp x29, x30, [sp], #n`: the frame record at `record` (sp at it) pops a `size`-byte
    /// frame.
    Pop { record: u64, size: u64 },
    /// A call, a frame-record load without writeback, a branch out of the region: the frame
    /// record at x29 is in place.
    Intact,
    /// `ret` or `br`, with sp at it.
    Leave(u64),
}

/// Whether `word` is a 64-bit `stp`/`ldp` of x29, x30 with base sp, of the form `op` (its
/// bits 22-31, the immediate cleared).
#[cfg(target_arch = "aarch64")]
const fn frame_pair(word: u32, op: u32) -> bool {
    // Rt2 = x30, Rn = sp, Rt = x29.
    word & 0xffc0_7fff == op | 0x7bfd
}

/// The scaled immediate of a load/store pair `word`.
#[cfg(target_arch = "aarch64")]
const fn pair_offset(word: u32, scale: i64) -> i64 {
    ((((word >> 15) & 0x7f) as i64) << 57 >> 57) * scale
}

/// How much `word` moves sp: `add`/`sub sp, sp, #imm` and load/store pairs with writeback to
/// sp.
#[cfg(target_arch = "aarch64")]
const fn sp_change(word: u32) -> i64 {
    let imm = (((word >> 10) & 0xfff) as i64) << (12 * ((word >> 22) & 1));
    if word & 0xff80_03ff == 0x9100_03ff {
        return imm;
    }
    if word & 0xff80_03ff == 0xd100_03ff {
        return -imm;
    }
    let writeback = matches!((word >> 23) & 7, 0b001 | 0b011);
    if (word >> 27) & 7 != 0b101 || !writeback || (word >> 5) & 31 != 31 {
        return 0;
    }
    let scale = match ((word >> 26) & 1, word >> 30) {
        (0, 2) | (1, 1) => 8,
        (1, 2) => 16,
        _ => 4,
    };
    pair_offset(word, scale)
}

#[cfg(target_arch = "aarch64")]
impl Frame<'_> {
    /// The caller of a `size`-byte frame whose frame record (the caller's frame pointer, then
    /// the return address) is at `record`, its lowest word.
    fn record(&self, record: u64, size: u64) -> Option<Caller> {
        Some(Caller {
            pc: (self.read)(record.checked_add(8)?)? & ADDRESS_MASK,
            sp: record.checked_add(size)?,
            fp: (self.read)(record)?,
        })
    }

    /// See [`Place::caller`].
    fn caller(&self) -> Option<Caller> {
        match &self.region.kind {
            RegionKind::Trace(_) => self.enter_frame(self.fp),
            RegionKind::FastExit { .. } if self.innermost => match self.ahead()? {
                Ahead::Pop { record, .. } => self.enter_frame(record),
                Ahead::Leave(sp) => {
                    let caller = self.to_lr(sp);
                    if Some(caller.pc) != direct_resume() {
                        return Some(caller);
                    }
                    // The epilogue loaded the driver's lr into x28 from its slot, now just
                    // below sp.
                    let pc = (self.read)(sp.checked_sub(ENTER_FRAME - DIRECT_LR_SLOT)?)?;
                    Some(Caller {
                        pc: pc & ADDRESS_MASK,
                        ..caller
                    })
                }
                Ahead::Intact => self.enter_frame(self.fp),
                Ahead::Push(_) | Ahead::SetFp { .. } => None,
            },
            RegionKind::FastExit { .. } => self.enter_frame(self.fp),
            RegionKind::Baseline { .. } => self.activation(self.fp),
            RegionKind::Runtime { .. } if self.innermost => match self.ahead()? {
                Ahead::Push(sp) => Some(self.to_lr(sp)),
                Ahead::SetFp { sp, .. } if self.is_stub(RUNTIME_DIRECT) => {
                    Some(self.to_lr(sp.checked_add(crate::baseline::arm64::ACTIVATION as u64)?))
                }
                // The trampoline's own frame record is set up first, then the activation's.
                Ahead::SetFp { last: true, .. } if self.is_stub(RUNTIME_TRAMPOLINE) => {
                    self.record(self.fp, TRAMPOLINE_FRAME)
                }
                Ahead::SetFp { sp, .. } if self.is_stub(RUNTIME_TRAMPOLINE) => {
                    Some(self.to_lr(sp.checked_add(TRAMPOLINE_FRAME)?))
                }
                Ahead::SetFp { .. } => None,
                Ahead::Pop { record, size } => self.record(record, size),
                Ahead::Leave(sp)
                    if self.is_stub(RUNTIME_EXIT_CONTINUE) || self.is_stub(RUNTIME_EXIT_WORD) =>
                {
                    Some(self.to_lr(sp))
                }
                Ahead::Leave(_) | Ahead::Intact => self.activation(self.fp),
            },
            RegionKind::Runtime { .. } => self.activation(self.fp),
        }
    }

    /// The caller of `x2_jit_enter`'s frame whose frame record is at `record`: the record's
    /// return address, or, when that is `x2_jit_enter_direct`'s resume point (a direct entry
    /// from the threaded driver), the driver's return address the stub saved.
    fn enter_frame(&self, record: u64) -> Option<Caller> {
        let caller = self.record(record, ENTER_FRAME)?;
        if Some(caller.pc) != direct_resume() {
            return Some(caller);
        }
        let pc = (self.read)(record.checked_add(DIRECT_LR_SLOT)?)?;
        Some(Caller {
            pc: pc & ADDRESS_MASK,
            ..caller
        })
    }

    /// The caller when the frame is gone (or not set up yet): `lr`, with sp `sp` and x29.
    const fn to_lr(&self, sp: u64) -> Caller {
        Caller {
            pc: self.lr & ADDRESS_MASK,
            sp,
            fp: self.fp,
        }
    }

    /// The caller of the baseline activation whose frame record is at `fp`.
    fn activation(&self, fp: u64) -> Option<Caller> {
        use crate::baseline::arm64::{ACTIVATION, F_SHARED};
        // The dispatch table follows the shared block; 0 in a trampoline activation.
        let trampoline = if self.is_stub(RUNTIME_DIRECT) {
            false
        } else if self.is_stub(RUNTIME_TRAMPOLINE) {
            true
        } else {
            (self.read)(fp.checked_add(F_SHARED as u64 + 8)?)? == 0
        };
        if trampoline {
            self.record(fp.checked_add(ACTIVATION as u64)?, TRAMPOLINE_FRAME)
        } else {
            self.record(fp, ACTIVATION as u64)
        }
    }

    /// Decodes forward from the pc (following `b` inside the region, through conditional
    /// branches) to the first instruction that sets up, pops or leaves a frame.
    fn ahead(&self) -> Option<Ahead> {
        let code = self.region.bytes();
        let mut at = self.at;
        let mut sp = self.sp;
        for _ in 0..MAX_SCAN {
            let word = u32::from_le_bytes(*code.get(at..)?.first_chunk()?);
            if frame_pair(word, 0xa980_0000) {
                return Some(Ahead::Push(sp));
            }
            if word == MOV_FP_SP {
                let (rest, _) = code.get(at + 4..)?.as_chunks::<4>();
                let last = !rest.contains(&MOV_FP_SP.to_le_bytes());
                return Some(Ahead::SetFp { sp, last });
            }
            if frame_pair(word, 0xa8c0_0000) {
                return Some(Ahead::Pop {
                    record: sp,
                    size: u64::try_from(pair_offset(word, 8)).ok()?,
                });
            }
            let reg_branch = word & 0xffff_fc1f;
            if frame_pair(word, 0xa940_0000) || reg_branch == 0xd63f_0000 {
                return Some(Ahead::Intact);
            }
            if reg_branch == 0xd65f_0000 || reg_branch == 0xd61f_0000 {
                return Some(Ahead::Leave(sp));
            }
            match word >> 26 {
                // `bl`
                0b10_0101 => return Some(Ahead::Intact),
                // `b`
                0b00_0101 => {
                    let offset = i64::from((word << 6).cast_signed() >> 4);
                    let target = (self.region.start + at as u64).wrapping_add_signed(offset);
                    at = match self.inside(target) {
                        Some(target) => target,
                        None => return Some(Ahead::Intact),
                    };
                    continue;
                }
                _ => {}
            }
            sp = sp.wrapping_add_signed(sp_change(word));
            at += 4;
        }
        None
    }
}

/// Bytes from the spill base to the return address of `x2_jit_enter`'s frame
/// (entry/x64.rs: the spill area, an alignment word, r15-r12 and rbx; rbp lies right below
/// the return address).
#[cfg(target_arch = "x86_64")]
const SPILL_TO_RETURN: u64 = crate::entry::SPILL_BYTES as u64 + 56;

/// How far below its return address `x2_jit_enter_direct` keeps the driver's return address
/// in `x2_jit_enter`'s frame: the rbx slot (entry/x64.rs).
#[cfg(target_arch = "x86_64")]
const DIRECT_RETURN_BELOW: u64 = 16;

/// The resume point of `x2_jit_enter_direct`, the return address of the frames it builds:
/// right after its `pop rax; call rel32` (entry/x64.rs).
#[cfg(target_arch = "x86_64")]
fn direct_resume() -> Option<u64> {
    let stub = crate::entry::x2_jit_enter_direct as *const () as u64;
    // SAFETY: the stub's code is mapped, longer than these two bytes.
    let head = unsafe { core::ptr::with_exposed_provenance::<[u8; 2]>(stub as usize).read() };
    (head == [0x58, 0xe8]).then_some(stub + 6)
}

/// The baseline runtime stubs compiled code enters by `call` (rsp 8 below the activation).
#[cfg(target_arch = "x86_64")]
const CALLED_STUBS: [&str; 15] = [
    "runtime run",
    "runtime run_header",
    "runtime run_canonical",
    "runtime step",
    "runtime service",
    "runtime recompile",
    "runtime enter_trace",
    "runtime sample",
    "runtime js_get_prop",
    "runtime js_set_prop",
    "runtime js_get_elem",
    "runtime js_set_elem",
    "runtime js_load_method",
    "runtime js_call",
    "runtime js_call_method",
];

/// The `call`ed stubs whose indirect jumps tail-call Rust with the return address in place
/// (the first 13 of [`CALLED_STUBS`]; the JS call stubs drop it before entering the callee).
#[cfg(target_arch = "x86_64")]
const TAIL_STUBS: &[&str] = CALLED_STUBS.split_at(13).0;

/// An x86-64 instruction as [`Frame::caller`] reads it.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy)]
enum Op {
    /// A push.
    Push,
    /// A pop into register number `reg`.
    Pop { reg: u8 },
    /// `add`/`sub rsp, imm` or `lea rsp, [rsp + disp]`: rsp's change.
    AdjustSp(i64),
    /// A call.
    Call,
    /// `ret`.
    Ret,
    /// A direct jump.
    Jmp(u64),
    /// A conditional jump.
    Jcc(u64),
    /// An indirect jump.
    JmpIndirect,
    /// `mov r11, imm`.
    MovR11(u64),
    /// Anything else.
    Other,
}

/// The instruction at the start of `code`, which runs at `pc`, and its length.
#[cfg(target_arch = "x86_64")]
fn x64_op(code: &[u8], pc: u64) -> Option<(Op, usize)> {
    let insn = isa::x64::instruction(code)?;
    let len = usize::from(insn.length);
    let target = || isa::x64::relative_target(&insn, pc);
    let (rex, rest) = match code {
        [rex @ 0x40..=0x4f, rest @ ..] => (*rex, rest),
        _ => (0, code),
    };
    let imm32 = |bytes: &[u8]| {
        bytes
            .first_chunk()
            .map(|b| i64::from(i32::from_le_bytes(*b)))
    };
    let op = match (rex, rest) {
        (_, [0x50..=0x57 | 0x68 | 0x6a, ..]) => Op::Push,
        (_, [op @ 0x58..=0x5f, ..]) => Op::Pop {
            reg: (op - 0x58) | (rex & 1) << 3,
        },
        (0x48, [0x83, 0xc4, imm, ..]) => Op::AdjustSp(i64::from(imm.cast_signed())),
        (0x48, [0x83, 0xec, imm, ..]) => Op::AdjustSp(-i64::from(imm.cast_signed())),
        (0x48, [0x81, 0xc4, imm @ ..]) => Op::AdjustSp(imm32(imm)?),
        (0x48, [0x81, 0xec, imm @ ..]) => Op::AdjustSp(-imm32(imm)?),
        (0x48, [0x8d, 0x64, 0x24, disp, ..]) => Op::AdjustSp(i64::from(disp.cast_signed())),
        (0x48, [0x8d, 0xa4, 0x24, disp @ ..]) => Op::AdjustSp(imm32(disp)?),
        (_, [0xc3 | 0xc2, ..]) => Op::Ret,
        (_, [0xe8, ..]) => Op::Call,
        (_, [0xff, modrm, ..]) => match (modrm >> 3) & 7 {
            2 => Op::Call,
            4 => Op::JmpIndirect,
            6 => Op::Push,
            _ => Op::Other,
        },
        (_, [0xe9 | 0xeb, ..]) => Op::Jmp(target()?),
        (_, [0x70..=0x7f, ..] | [0x0f, 0x80..=0x8f, ..]) => Op::Jcc(target()?),
        (0x49, [0xbb, imm @ ..]) => Op::MovR11(u64::from_le_bytes(*imm.first_chunk()?)),
        (0x41, [0xbb, imm @ ..]) => Op::MovR11(u64::from(u32::from_le_bytes(*imm.first_chunk()?))),
        (0x49, [0xc7, 0xc3, imm @ ..]) => Op::MovR11(imm32(imm)?.cast_unsigned()),
        _ => Op::Other,
    };
    Some((op, len))
}

/// Where decoding x86-64 trace code forward finds rsp ([`Frame::trace_frame`]).
#[cfg(target_arch = "x86_64")]
enum Found {
    /// The spill base.
    Spill(u64),
    /// The fast exit epilogue's `ret`: rsp at it, and rbp and rbx if they were popped on the
    /// way.
    Returned {
        slot: u64,
        fp: Option<u64>,
        rbx: Option<u64>,
    },
}

#[cfg(target_arch = "x86_64")]
impl Frame<'_> {
    /// The caller of a frame whose return address is in the stack word at `slot`, with frame
    /// pointer `fp` after the return.
    fn returning(&self, slot: u64, fp: u64) -> Option<Caller> {
        Some(Caller {
            pc: (self.read)(slot)? & ADDRESS_MASK,
            sp: slot.checked_add(8)?,
            fp,
        })
    }

    /// See [`Place::caller`].
    fn caller(&self) -> Option<Caller> {
        match &self.region.kind {
            RegionKind::Trace(trace) | RegionKind::FastExit { trace, .. } => {
                match self.trace_frame(trace)? {
                    Found::Spill(spill) => {
                        let slot = spill.checked_add(SPILL_TO_RETURN)?;
                        let caller = self.returning(slot, (self.read)(slot - 8)?)?;
                        if Some(caller.pc) != direct_resume() {
                            return Some(caller);
                        }
                        let pc = (self.read)(slot - DIRECT_RETURN_BELOW)?;
                        Some(Caller {
                            pc: pc & ADDRESS_MASK,
                            ..caller
                        })
                    }
                    Found::Returned { slot, fp, rbx } => {
                        let caller = self.returning(slot, fp.unwrap_or(self.fp))?;
                        if Some(caller.pc) != direct_resume() {
                            return Some(caller);
                        }
                        let pc = match rbx {
                            Some(pc) => pc,
                            None => (self.read)(slot.checked_sub(DIRECT_RETURN_BELOW)?)?,
                        };
                        Some(Caller {
                            pc: pc & ADDRESS_MASK,
                            ..caller
                        })
                    }
                }
            }
            RegionKind::Baseline { .. } => self.activation(self.sp),
            RegionKind::Runtime { symbols } => self.runtime(symbols),
        }
    }

    /// Decodes trace code (or a fast exit block of `trace`) forward from the pc, counting rsp's
    /// changes, to where rsp is known: an exit stub (the spill base, less the stub's pushes),
    /// another trace (the spill base) or the fast exit epilogue's `ret`.
    fn trace_frame(&self, trace: &Trace) -> Option<Found> {
        let start = trace.start.addr() as u64;
        let end = start + trace.len as u64;
        let stubs = start + trace.exit_stubs as u64;
        let common = stubs + (trace.snapshots.len() as u64 + 1) * EXIT_STUB_BYTES as u64;
        // An address in the stub block: rsp's distance below the spill base there (each stub
        // and `common` push one word), `None` inside an instruction.
        let stub = |address: u64| {
            (stubs..end).contains(&address).then(|| {
                if address < common {
                    match (address - stubs) % EXIT_STUB_BYTES as u64 {
                        0 => Some(0),
                        5 => Some(8),
                        _ => None,
                    }
                } else {
                    match address - common {
                        0 => Some(8),
                        5 => Some(16),
                        _ => None,
                    }
                }
            })
        };
        let unsink = crate::entry::unsink_handler_address() as u64;
        let code = self.region.bytes();
        let mut at = self.at;
        let mut rsp = self.sp;
        let (mut rbp, mut rbx) = (None, None);
        let mut r11 = None;
        for _ in 0..MAX_SCAN {
            let pc = self.region.start + at as u64;
            if let Some(below) = stub(pc) {
                return Some(Found::Spill(rsp.checked_add(below?)?));
            }
            let (op, len) = x64_op(code.get(at..)?, pc)?;
            match op {
                Op::Push => rsp = rsp.wrapping_sub(8),
                Op::Pop { reg } => {
                    match reg {
                        3 => rbx = Some((self.read)(rsp)?),
                        5 => rbp = Some((self.read)(rsp)?),
                        _ => {}
                    }
                    rsp = rsp.wrapping_add(8);
                }
                Op::AdjustSp(change) => rsp = rsp.wrapping_add_signed(change),
                // The unsink handler returns with `ret 16`, popping the trace id and exit.
                Op::Call if r11 == Some(unsink) => rsp = rsp.wrapping_add(16),
                Op::Ret => {
                    return Some(Found::Returned {
                        slot: rsp,
                        fp: rbp,
                        rbx,
                    });
                }
                Op::Jmp(target) | Op::Jcc(target) => {
                    if let Some(below) = stub(target) {
                        return Some(Found::Spill(rsp.checked_add(below?)?));
                    }
                    match self.inside(target) {
                        Some(target) if matches!(op, Op::Jmp(_)) => {
                            at = target;
                            continue;
                        }
                        Some(_) => {}
                        // The trace's own code from one of its fast exit blocks.
                        None if (start..end).contains(&target) => return None,
                        // A link to another trace.
                        None => return Some(Found::Spill(rsp)),
                    }
                }
                Op::JmpIndirect => return None,
                Op::MovR11(value) => r11 = Some(value),
                Op::Call | Op::Other => {}
            }
            if matches!(op, Op::Call) {
                r11 = None;
            }
            at += len;
        }
        None
    }

    /// Decodes a runtime stub forward from the pc, counting rsp's changes, to where rsp is
    /// known relative to the activation: where the activation is opened or dropped, a `ret`
    /// into compiled code, an indirect jump (into compiled code, or into Rust from a `call`ed
    /// stub), a direct jump to another stub.
    fn runtime(&self, symbols: &[(u64, &'static str)]) -> Option<Caller> {
        let activation = i64::from(crate::baseline::x64::ACTIVATION);
        let leaving = self.is_stub(RUNTIME_EXIT_CONTINUE) || self.is_stub(RUNTIME_EXIT_WORD);
        let tail = TAIL_STUBS.contains(&self.region.title.as_str());
        let code = self.region.bytes();
        let mut at = self.at;
        let mut rsp = self.sp;
        for _ in 0..MAX_SCAN {
            let pc = self.region.start + at as u64;
            let (op, len) = x64_op(code.get(at..)?, pc)?;
            match op {
                Op::Push => rsp = rsp.wrapping_sub(8),
                Op::Pop { .. } => rsp = rsp.wrapping_add(8),
                Op::AdjustSp(change) if change == activation => return self.activation(rsp),
                Op::AdjustSp(change) if change == -activation => {
                    return self.activation(rsp.wrapping_add_signed(change));
                }
                Op::AdjustSp(change) => rsp = rsp.wrapping_add_signed(change),
                // Past the activation's release: the driver's or the trampoline's caller's
                // return address is at rsp.
                Op::Ret | Op::JmpIndirect if leaving => return self.returning(rsp, self.fp),
                Op::Ret => return self.activation(rsp.wrapping_add(8)),
                Op::JmpIndirect if tail => return self.activation(rsp.wrapping_add(8)),
                Op::JmpIndirect => return self.activation(rsp),
                Op::Jmp(target) => {
                    if let Some(target) = self.inside(target) {
                        at = target;
                        continue;
                    }
                    let (_, stub) = symbols
                        .iter()
                        .filter(|&&(address, _)| address <= target)
                        .max_by_key(|&&(address, _)| address)?;
                    let called = CALLED_STUBS.contains(stub);
                    return self.activation(if called { rsp.wrapping_add(8) } else { rsp });
                }
                Op::Call | Op::Jcc(_) | Op::MovR11(_) | Op::Other => {}
            }
            at += len;
        }
        None
    }

    /// The caller of the baseline activation at `rsp`: the return address above it (direct),
    /// or above the trampoline's saved registers. Baseline code keeps rbp.
    fn activation(&self, rsp: u64) -> Option<Caller> {
        use crate::baseline::x64::{ACTIVATION, F_TABLE, SAVED};
        let trampoline = if self.is_stub(RUNTIME_DIRECT) {
            false
        } else if self.is_stub(RUNTIME_TRAMPOLINE) {
            true
        } else {
            // 0 in a trampoline activation.
            (self.read)(rsp.checked_add(F_TABLE as u64)?)? == 0
        };
        let saved = if trampoline {
            8 * SAVED.len() as u64
        } else {
            0
        };
        self.returning(rsp.checked_add(ACTIVATION as u64 + saved)?, self.fp)
    }
}
