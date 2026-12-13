//! Annotated machine-code listings of traces and baseline functions (`--jit-dump=asm`,
//! `--jit-dump=bc`, `--jit-perf`).
//!
//! A [`Listing`] holds notes keyed by code offset: where a region starts (fast exit blocks,
//! the trace body, the tail, the exit stubs), the Python source line and bytecode instruction
//! the code resumes at (each snapshot of a trace; each instruction of baseline code), and the
//! IR instruction whose code starts there. It is built where the code is assembled, before the
//! code has its final address, and published once the code is committed ([`publish`]):
//! disassembled with the notes interleaved to stdout (V8's `--print-code` shape), and to the
//! profiler hooks ([`crate::perf`]), which get the notes alone as a listing file whose line
//! numbers the code's addresses map to.
//!
//! ```text
//! === trace 1 loop at main pc 11 (bench/str_concat.py:1): 5072 bytes at 0x10a4c0000
//! -- body
//! ;; bench/str_concat.py:6  a = words[i % 4]
//! ;;    14     6  BINARY_OP_SUBSCR r4, r1, r5 +2
//! ;; exit 52: pc 14
//! ;; 0183 > int MOD 0182 K004 @x12
//!   00000a2c  asr x16, x12, #17
//!   00000a5c  b.ls #2228                         ; exit 52
//! ```

use core::fmt::Write as _;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;

use objects::Gc;
use objects::string::Str;
use vm::code::Code;
use vm::code::listing::CodeListing;
use vm::jit_api::AnchorKind;
use vm::state::{JIT_DUMP_ASM, JIT_DUMP_BC};

use crate::asm::Marks;
use crate::ir::{IrBuf, IrOp, RID_SINK, RID_SUNK, dump};
use crate::trace::{ExitSnapshot, ParentExit};

use crate::target::EXIT_STUB_BYTES;

/// What a note says, which decides how a listing file attributes code to it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NoteKind {
    /// A region of the code starts (`-- body`, `-- exit stubs`).
    Region,
    /// The Python source line the following code belongs to.
    Source,
    /// A bytecode instruction, or a trace's exit (snapshot) and the pc it resumes at.
    Bytecode,
    /// The IR instruction whose code follows.
    Ir,
}

/// One annotation of a listing.
#[derive(Clone, Debug)]
pub struct Note {
    /// Offset of the code it annotates, from the code's first byte.
    pub offset: usize,
    /// Its kind.
    pub kind: NoteKind,
    /// One line of text.
    pub text: String,
}

/// The exit stubs of a trace, which name the branches that reach them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Stubs {
    /// Offset of stub 0.
    pub offset: usize,
    /// Stubs (the exits plus the step exit).
    pub count: usize,
}

/// What a disassembly marks in the code it lists: the notes, the branch targets it names
/// (exit stubs, the loop start, runtime stubs) and the data at the code's end. A
/// [`Listing`]'s, or one made without it (a crash report's view of a trace installed without
/// a listing, or of the baseline runtime).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Marking<'a> {
    /// Notes in offset order.
    pub notes: &'a [Note],
    /// A trace's exit stubs.
    pub stubs: Option<Stubs>,
    /// Offset of a trace's loop start.
    pub loop_start: Option<usize>,
    /// Absolute addresses named in branch annotations (the baseline runtime stubs).
    pub symbols: &'a [(u64, &'static str)],
    /// Offset of trailing data printed as 64-bit words; `usize::MAX` without.
    pub data: usize,
}

/// An annotated listing of one piece of machine code (see the module docs).
#[derive(Debug)]
pub struct Listing {
    /// What the code is (`trace 3 loop at main pc 11 (file.py:5)`): the dump's title and the
    /// profiler's symbol name.
    pub title: String,
    /// The code object the code starts in.
    pub code: Gc<Code>,
    /// Notes in offset order (stable: several may share an offset).
    notes: Vec<Note>,
    /// A trace's exit stubs.
    stubs: Option<Stubs>,
    /// Offset of a trace's loop start.
    loop_start: Option<usize>,
    /// Absolute addresses named in branch annotations (the baseline runtime stubs).
    symbols: Vec<(u64, &'static str)>,
    /// Offset of trailing data (a constant pool or far exit-handler literal), printed as
    /// 64-bit words; `usize::MAX` without.
    data: usize,
}

/// Where the parts of an assembled trace lie in its assembly buffer.
#[derive(Clone, Copy, Debug)]
pub struct TraceLayout {
    /// Buffer offset of the trace's first byte (including any cold paths before the entry).
    pub start: usize,
    /// Buffer offset of the entry.
    pub entry: usize,
    /// Buffer offset of exit stub 0.
    pub stubs: usize,
    /// Buffer offset of the loop's first instruction.
    pub loop_start: Option<usize>,
    /// Buffer offset of the data after the exit stubs ([`crate::asm::Assembled::data`]).
    pub data: Option<usize>,
}

impl Listing {
    /// The listing of an assembled trace: `ir` after assembly (registers in its `prev`
    /// fields), its `marks` and `layout`, its runtime `snapshots`, and the code object `code`
    /// its root frame runs.
    pub fn trace(
        title: String,
        code: Gc<Code>,
        ir: &IrBuf,
        marks: &Marks,
        layout: TraceLayout,
        snapshots: &[ExitSnapshot],
    ) -> Self {
        let at = |pos: usize| pos.saturating_sub(layout.start);
        let region = |offset, text: &str| Note {
            offset,
            kind: NoteKind::Region,
            text: format!("-- {text}"),
        };
        let mut notes = Vec::new();
        if let Some(cold) = marks.alloc_cold {
            notes.push(region(at(cold), "cold paths"));
        }
        notes.push(region(at(layout.entry), "body"));
        // An instruction's code starts at its mark; one without code sits right before the
        // next instruction that has some (the marks run from the last instruction down).
        let refs: Vec<_> = ir
            .inst_refs()
            .filter(|&r| ir.op(r) != IrOp::RENAME)
            .collect();
        let marked: HashMap<_, _> = marks.ins.iter().map(|&(r, pos)| (r, at(pos))).collect();
        let mut offsets = vec![at(marks.tail); refs.len()];
        let mut next = at(marks.tail);
        for (index, r) in refs.iter().enumerate().rev() {
            next = marked.get(r).copied().unwrap_or(next);
            offsets[index] = next;
        }
        // Code before the first instruction's is the head: constants loaded up front and a
        // side trace's parent exit state.
        if offsets
            .iter()
            .min()
            .is_some_and(|&first| first > at(layout.entry))
        {
            notes.push(Note {
                offset: at(layout.entry),
                kind: NoteKind::Ir,
                text: "head".to_owned(),
            });
        }
        let mut sources = Sources::new(true);
        let exit_notes = |notes: &mut Vec<Note>,
                          sources: &mut Sources,
                          offset: usize,
                          exit: usize,
                          pc: u32| {
            // The innermost frame's code; a resume inside generator bodies has none here.
            let resume = snapshots.get(exit).and_then(|snapshot| {
                if !snapshot.generators.is_empty() {
                    return None;
                }
                snapshot.frames.last().map_or(Some(code), |frame| frame.function.code())
            });
            match resume {
                Some(resume) => sources.annotate(notes, offset, resume, pc),
                None => sources.forget(),
            }
            notes.push(Note {
                offset,
                kind: NoteKind::Bytecode,
                text: format!("exit {exit}: pc {pc}"),
            });
        };
        let mut snaps = ir.snaps().iter().enumerate().peekable();
        for (&r, &offset) in refs.iter().zip(&offsets) {
            while let Some((exit, snap)) = snaps.next_if(|(_, snap)| snap.ins <= r) {
                exit_notes(&mut notes, &mut sources, offset, exit, snap.pc);
            }
            let mut text = String::new();
            dump::dump_ins(&mut text, ir, r);
            notes.push(Note {
                offset,
                kind: NoteKind::Ir,
                text: ir_text(text.trim_end()),
            });
            if let Some((anchor, status)) = marks.vector
                && anchor == r
            {
                let note = match status {
                    crate::opt::vector::VectorStatus::Emitted {
                        mode,
                        scalar_strip,
                        op_count,
                        threshold,
                    } => format!(
                        "vector: {} strip={scalar_strip} ops={op_count} threshold={threshold}",
                        mode.label()
                    ),
                    crate::opt::vector::VectorStatus::SlpEmitted {
                        packets,
                        outputs,
                        ops,
                    } => format!(
                        "vector: slp4 packets={packets} outputs={outputs} ops={ops}"
                    ),
                    crate::opt::vector::VectorStatus::Rejected(reason) => {
                        format!("vector: rejected ({})", reason.name())
                    }
                };
                notes.push(Note {
                    offset,
                    kind: NoteKind::Ir,
                    text: note,
                });
            }
        }
        // A snapshot after the last instruction holds the state at the trace's end, where the
        // tail exits or loops; its notes precede the tail's, which keeps the tail's code.
        for (exit, snap) in snaps {
            exit_notes(&mut notes, &mut sources, at(marks.tail), exit, snap.pc);
        }
        notes.push(region(at(marks.tail), "tail and exit handler call"));
        notes.push(region(at(layout.stubs), "exit stubs"));
        notes.sort_by_key(|note| note.offset);
        Self {
            title,
            code,
            notes,
            stubs: Some(Stubs {
                offset: at(layout.stubs),
                count: snapshots.len() + 1,
            }),
            loop_start: layout.loop_start.map(at),
            symbols: Vec::new(),
            data: layout.data.map_or(usize::MAX, at),
        }
    }

    /// A separately published restore block, named by the trace and exit it belongs to.
    pub(crate) fn fast_exit(trace: &crate::trace::Trace, exitno: u32) -> Self {
        Self {
            title: fast_exit_title(trace, exitno),
            code: trace.code,
            notes: vec![Note { offset: 0, kind: NoteKind::Region, text: format!("-- fast exit {exitno}") }],
            stubs: None,
            loop_start: None,
            symbols: Vec::new(),
            data: usize::MAX,
        }
    }

    /// The listing of a baseline function: `map` gives the code offset of each execution-copy
    /// word (0: none); `symbols` names the runtime stubs its branches reach.
    pub fn baseline(code: Gc<Code>, map: &[u32], symbols: Vec<(u64, &'static str)>) -> Self {
        Self::baseline_with(code, map, symbols, true)
    }

    /// [`Self::baseline`], its source notes with the source line's text when `read_sources`
    /// (its file is read), else only `file:line` (a crash handler reads no files).
    pub(crate) fn baseline_with(
        code: Gc<Code>,
        map: &[u32],
        symbols: Vec<(u64, &'static str)>,
        read_sources: bool,
    ) -> Self {
        let mut notes = vec![Note {
            offset: 0,
            kind: NoteKind::Region,
            text: "-- prologue".to_owned(),
        }];
        let mut sources = Sources::new(read_sources);
        let canon = code.canon();
        let mut pc = 0;
        while let Some(len) = crate::baseline::instruction_len(canon, pc) {
            if let Some(&offset) = map.get(pc)
                && offset != 0
            {
                sources.annotate(&mut notes, offset as usize, code, pc as u32);
            }
            pc += len;
        }
        notes.sort_by_key(|note| note.offset);
        Self {
            title: format!("baseline {}", code_title(code)),
            code,
            notes,
            stubs: None,
            loop_start: None,
            symbols,
            data: usize::MAX,
        }
    }

    /// This listing with the bytes from offset `data` on printed as data (`.quad` words).
    #[must_use]
    pub const fn with_data(mut self, data: usize) -> Self {
        self.data = data;
        self
    }

    /// The disassembly of `code` (the listed bytes, executing at `origin`) with the notes
    /// interleaved.
    pub fn render_asm(&self, code: &[u8], origin: u64) -> String {
        let mut out = String::new();
        self.render_lines(code, origin, &mut |_, line| {
            out.push_str(line);
            out.push('\n');
        });
        out
    }

    /// [`Self::render_asm`] line by line: `line` gets each line's text (no newline) and the
    /// address of the code it lists (`None` for the title and the notes).
    pub(crate) fn render_lines(
        &self,
        code: &[u8],
        origin: u64,
        line: &mut dyn FnMut(Option<u64>, &str),
    ) {
        self.marking().render(&self.title, code, origin, line);
    }

    /// What the disassembly marks.
    pub(crate) fn marking(&self) -> Marking<'_> {
        Marking {
            notes: &self.notes,
            stubs: self.stubs,
            loop_start: self.loop_start,
            symbols: &self.symbols,
            data: self.data,
        }
    }

    /// The notes alone as a listing file (the title, then one note per line), and the line
    /// (1-based) the code from each noted offset on belongs to: the last note at that offset,
    /// the one closest to the code (its IR instruction, else its bytecode, else its region).
    pub fn render_notes(&self) -> (String, Vec<(usize, u32)>) {
        let mut text = format!("{}\n", self.title);
        let mut lines: Vec<(usize, u32)> = Vec::new();
        for (index, note) in self.notes.iter().enumerate() {
            let _ = writeln!(text, "{}{}", prefix(note.kind), note.text);
            let line = u32::try_from(index + 2).unwrap_or(u32::MAX);
            match lines.last_mut() {
                Some(last) if last.0 == note.offset => last.1 = line,
                _ => lines.push((note.offset, line)),
            }
        }
        (text, lines)
    }
}

impl<'a> Marking<'a> {
    /// The labels and data boundaries of a trace installed without a listing.
    pub(crate) fn for_trace(trace: &crate::trace::Trace, notes: &'a [Note]) -> Self {
        let layout = trace.layout.get().copied().unwrap_or_default();
        Self {
            notes,
            stubs: Some(Stubs {
                offset: trace.exit_stubs,
                count: trace.snapshots.len() + 1,
            }),
            loop_start: layout.loop_start,
            symbols: &[],
            data: layout.data.unwrap_or(usize::MAX),
        }
    }

    /// Decodes the instruction or data at an in-bounds offset of `code`.
    pub(crate) fn decode_at(&self, code: &[u8], origin: u64, at: usize) -> isa::Decoded {
        let data = |len, word: core::fmt::Arguments<'_>| {
            let mut text = isa::Text::new();
            let _ = text.write_fmt(word);
            isa::Decoded { len, text, target: None }
        };
        if at >= self.data {
            let len = (code.len() - at).min(8);
            let mut bytes = [0; 8];
            bytes[..len].copy_from_slice(&code[at..at + len]);
            return data(len, format_args!(".quad {:#018x}", u64::from_le_bytes(bytes)));
        }
        // The A64 common stub embeds the trace id and exit count immediately before
        // stub 0. Small ids are valid UDF instructions; bytes alone cannot identify data.
        #[cfg(target_arch = "aarch64")]
        if self.stubs.is_some_and(|stubs| matches!(stubs.offset.checked_sub(at), Some(4 | 8)))
            && let Some(word) = code[at..].first_chunk::<4>()
        {
            return data(4, format_args!(".word {:#010x}", u32::from_le_bytes(*word)));
        }
        isa::decode(
            &code[at..code.len().min(self.data)],
            origin.wrapping_add(at as u64),
        )
    }

    /// Lists `code` (executing at `origin`) titled `title`, line by line: `line` gets each
    /// line's text (no newline) and the address of the code it lists (`None` for the title and
    /// the notes).
    pub(crate) fn render(
        &self,
        title: &str,
        code: &[u8],
        origin: u64,
        line: &mut dyn FnMut(Option<u64>, &str),
    ) {
        let mut text = String::new();
        let _ = write!(text, "=== {title}: {} bytes at {origin:#x}", code.len());
        line(None, &text);
        let mut notes = self.notes.iter().peekable();
        let mut at = 0;
        while at < code.len() {
            while let Some(note) = notes.next_if(|note| note.offset <= at) {
                text.clear();
                let _ = write!(text, "{}{}", prefix(note.kind), note.text);
                line(None, &text);
            }
            let in_data = at >= self.data;
            if in_data {
                // Notes appear before the data pool, not between its words.
                notes = [].iter().peekable();
            }
            let address = origin.wrapping_add(at as u64);
            let insn = self.decode_at(code, origin, at);
            text.clear();
            let _ = write!(text, "  {at:08x}  {}", insn.text);
            if !in_data && (insn.target.is_some() || self.stub_at(at).is_some()) {
                let pad = 50_usize.saturating_sub(text.len()).max(1);
                let _ = write!(text, "{:pad$}; ", "");
                if let Some(target) = insn.target {
                    self.write_target(&mut text, target, origin, code.len());
                } else if let Some(exit) = self.stub_at(at) {
                    let _ = write!(text, "stub of exit {exit}");
                }
            }
            line(Some(address), &text);
            at += insn.len.max(1);
        }
    }

    /// The name of a branch target: a runtime stub, the loop, an exit stub, another offset of
    /// the code, or an address outside it.
    pub(crate) fn write_target(
        &self,
        out: &mut impl core::fmt::Write,
        target: u64,
        origin: u64,
        len: usize,
    ) {
        if let Some(&(_, name)) = self.symbols.iter().find(|&&(addr, _)| addr == target) {
            let _ = out.write_str(name);
        } else if let Some(offset) = target
            .checked_sub(origin)
            .and_then(|offset| usize::try_from(offset).ok())
            .filter(|&offset| offset < len)
        {
            if self.loop_start == Some(offset) {
                let _ = out.write_str("-> loop");
            } else if let Some(exit) = self.stub_at(offset) {
                let _ = write!(out, "exit {exit}");
            } else {
                let _ = write!(out, "-> {offset:08x}");
            }
        } else {
            let _ = write!(out, "-> {target:#x}");
        }
    }

    /// The exit whose stub starts at `offset`.
    pub(crate) fn stub_at(&self, offset: usize) -> Option<usize> {
        let stubs = self.stubs?;
        let index = offset.checked_sub(stubs.offset)?;
        (index.is_multiple_of(EXIT_STUB_BYTES) && index / EXIT_STUB_BYTES < stubs.count)
            .then_some(index / EXIT_STUB_BYTES)
    }
}

/// The line prefix of a note of `kind`.
const fn prefix(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::Region => "",
        NoteKind::Source | NoteKind::Bytecode | NoteKind::Ir => ";; ",
    }
}

/// The IR line `text` with typed native calls by name alone (`call:131:atan2` → `call:atan2`)
/// and host register names for the `@reg/slot` allocation (`@12/5` → `@x12 [sp+40]`).
fn ir_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    for (index, word) in text.split(' ').enumerate() {
        if index != 0 {
            out.push(' ');
        }
        if let Some(mut call) = word.strip_prefix("call:") {
            if let Some((_, name)) = call.split_once(':') {
                call = name;
            }
            let _ = write!(out, "call:{call}");
        } else if let Some((reg, slot)) = word.strip_prefix('@').and_then(|rs| rs.split_once('/'))
            && let (Ok(reg), Ok(slot)) = (reg.parse::<u8>(), slot.parse::<u8>())
        {
            out.push('@');
            match reg {
                0..64 => out.push_str(&reg_name(reg)),
                RID_SINK => out.push_str("sink"),
                RID_SUNK => out.push_str("sunk"),
                _ => out.push('-'),
            }
            if slot != 0 {
                let _ = write!(out, " [sp+{}]", 8 * usize::from(slot));
            }
        } else {
            out.push_str(word);
        }
    }
    out
}

/// The host name of register `reg` in the contract numbering (0-31 GPRs, 32-63 FPRs).
fn reg_name(reg: u8) -> String {
    cfg_select! {
        target_arch = "aarch64" => {
            if reg < 32 {
                format!("x{reg}")
            } else {
                format!("d{}", reg - 32)
            }
        }
        _ => {
            const GPR: [&str; 16] = [
                "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11",
                "r12", "r13", "r14", "r15",
            ];
            GPR.get(usize::from(reg)).map_or_else(
                || format!("xmm{}", reg.saturating_sub(32)),
                |&name| name.to_owned(),
            )
        }
    }
}

/// `qualname (file:line)` of `code`, for titles and profiler symbols.
pub fn code_title(code: Gc<Code>) -> String {
    format!(
        "{} ({}:{})",
        text(code.qualname()),
        text(code.filename()),
        code.first_line()
    )
}

/// The title of trace `id` in listings, profiler symbols and crash reports.
///
/// `trace 3 loop at main (a.py:1) pc 11` for a root anchored at word `anchor` of `code`,
/// `trace 5 side of 3/2 at main (a.py:1) pc 20` for a side trace of exit 2 of trace 3
/// starting at word `anchor`.
pub fn trace_title(
    id: u32,
    code: Gc<Code>,
    kind: AnchorKind,
    anchor: u32,
    parent: Option<ParentExit>,
) -> String {
    let at = code_title(code);
    match parent {
        Some(parent) => format!(
            "trace {id} side of {}/{} at {at} pc {anchor}",
            parent.trace, parent.exit
        ),
        None => format!(
            "trace {id} {} at {at} pc {anchor}",
            crate::engine::kind_name(kind)
        ),
    }
}

/// The title of the fast exit block of exit `exitno` of `trace`.
pub(crate) fn fast_exit_title(trace: &crate::trace::Trace, exitno: u32) -> String {
    format!(
        "trace {} fast exit {exitno} at {} pc {}",
        trace.id,
        code_title(trace.code),
        trace.anchor
    )
}

/// A str value's text, `?` for anything else.
pub(crate) fn text(value: abi::Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(|| "?".to_owned(), |text| text.to_string())
}

/// Bytecode and source text for notes: the listings of the code objects seen, their source
/// files' lines, and the last line annotated (a source note is added when it changes).
struct Sources {
    /// Whether source notes carry the line's text (read from its file).
    read_files: bool,
    /// Bytecode listings by code object address.
    listings: HashMap<usize, CodeListing>,
    /// Source lines by file name (`None`: unreadable).
    files: HashMap<String, Option<Vec<String>>>,
    /// The code object and line of the last source note.
    last: Option<(usize, u32)>,
}

impl Sources {
    /// No code seen yet; source files are read when `read_files`.
    fn new(read_files: bool) -> Self {
        Self {
            read_files,
            listings: HashMap::new(),
            files: HashMap::new(),
            last: None,
        }
    }

    /// Adds the notes for resuming at word `pc` of `code` at `offset`: its source line when it
    /// differs from the last one annotated, then its bytecode instruction.
    fn annotate(&mut self, notes: &mut Vec<Note>, offset: usize, code: Gc<Code>, pc: u32) {
        let line = code.location(pc).line;
        let key = code.as_ptr().addr();
        if line != 0 && self.last != Some((key, line)) {
            self.last = Some((key, line));
            let file = text(code.filename());
            let read_files = self.read_files;
            let source = self
                .files
                .entry(file.clone())
                .or_insert_with(|| {
                    read_files
                        .then(|| std::fs::read_to_string(&file).ok())
                        .flatten()
                        .map(|text| text.lines().map(str::to_owned).collect())
                })
                .as_ref()
                .and_then(|lines| lines.get(line as usize - 1))
                .map_or("", |text| text.trim());
            let text = if source.is_empty() {
                format!("{file}:{line}")
            } else {
                format!("{file}:{line}  {source}")
            };
            notes.push(Note {
                offset,
                kind: NoteKind::Source,
                text,
            });
        }
        let listing = self
            .listings
            .entry(key)
            .or_insert_with(|| CodeListing::new(code, false));
        let start = pc as usize;
        let mut text = String::new();
        // A resume pc is an instruction's first word; anything else (no opcode) is skipped.
        if code.canon().get(start).and_then(|word| word.op()).is_some()
            && compiler::write_instruction(&mut text, listing, start, line).is_ok()
        {
            notes.push(Note {
                offset,
                kind: NoteKind::Bytecode,
                text: text.trim().to_owned(),
            });
        }
    }

    /// Forgets the last source line: the next resume point gets its source note again.
    const fn forget(&mut self) {
        self.last = None;
    }
}

/// Publishes the listing of machine code `code` (its bytes, at their final address).
///
/// It goes to stdout
/// under `--jit-dump=asm`, after the code object's bytecode under `--jit-dump=bc` the first
/// time any code of it is published, and to the profiler hooks.
pub fn publish(listing: &Listing, code: &[u8], dump: u8) {
    let mut text = String::new();
    if dump & JIT_DUMP_BC != 0 && first_publish(listing.code) {
        let mut bytecode = String::new();
        let bytecode_listing = CodeListing::new(listing.code, false);
        if compiler::write_listing(&mut bytecode, &bytecode_listing).is_ok() {
            let _ = write!(
                text,
                "=== bytecode of {}\n{bytecode}",
                code_title(listing.code)
            );
        }
    }
    if dump & JIT_DUMP_ASM != 0 {
        text.push_str(&listing.render_asm(code, code.as_ptr().addr() as u64));
    }
    if !text.is_empty() {
        write_stdout(&text);
    }
    crate::perf::code_loaded(listing, code);
}

/// Writes `--jit-dump` text to stdout; a write error (a closed pipe) is ignored, so dumping
/// never changes what the program does.
pub fn write_stdout(text: &str) {
    let _ = std::io::stdout().lock().write_all(text.as_bytes());
}

/// True the first time `code`'s bytecode is published (`--jit-dump=bc`). Keyed by address: a
/// code object allocated where a dead one was is not printed again.
fn first_publish(code: Gc<Code>) -> bool {
    thread_local! {
        static SEEN: core::cell::RefCell<HashSet<usize>> = core::cell::RefCell::default();
    }
    SEEN.with_borrow_mut(|seen| seen.insert(code.as_ptr().addr()))
}
