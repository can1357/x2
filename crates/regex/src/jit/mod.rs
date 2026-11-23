//! JIT compilation architecture, shared forward label helpers, ABI definitions, and
//! disassembly for both `AArch64` and x86-64 backends.

pub mod arm64;
pub mod x64;

use core::fmt::Write as _;

use crate::dfa::DfaSnapshot;
use crate::hir::{Atom, Expr, Hir};
use crate::mcode::CodeBlock;

/// Target CPU architecture for JIT code generation.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TargetArch {
    /// 64-bit ARM (`AArch64` / `arm64`).
    Arm64,
    /// 64-bit x86 (`x86-64` / `amd64`).
    X64,
}

impl TargetArch {
    /// The architecture whose generated kernels this process can call, or `None` when no
    /// backend targets the host CPU (callers then stay on the portable interpreter and DFA).
    ///
    /// x86-64 kernels follow the System V AMD64 ABI on every OS and are entered through
    /// `extern "sysv64"` pointers ([`MatchKernelFn`], [`crate::dfa::DfaKernelFn`]), which is
    /// also correct on Windows. `AArch64` kernels follow AAPCS64 and never touch the platform
    /// register `x18`, which Darwin and Windows reserve.
    #[inline]
    pub const fn host() -> Option<Self> {
        if cfg!(target_arch = "aarch64") {
            Some(Self::Arm64)
        } else if cfg!(target_arch = "x86_64") {
            Some(Self::X64)
        } else {
            None
        }
    }
}

/// Code-unit width compiled into a backtracking JIT kernel.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum CharWidth {
    /// 1-byte units (`u8`: Latin-1, raw bytes, or ASCII-only UTF-8).
    One = 1,
    /// 2-byte units (`u16`: UCS-2 or JS non-Unicode UTF-16).
    Two = 2,
    /// 4-byte units (`u32`: Python UCS-4).
    Four = 4,
}

impl CharWidth {
    /// Maximum representable unit value for this width.
    #[inline]
    pub const fn max_val(self) -> u32 {
        match self {
            Self::One => 0xFF,
            Self::Two => 0xFFFF,
            Self::Four => 0x10_FFFF,
        }
    }

    /// Shift amount for scaling unit indices to byte offsets (`0`, `1`, or `2`).
    #[inline]
    pub const fn shift(self) -> u8 {
        match self {
            Self::One => 0,
            Self::Two => 1,
            Self::Four => 2,
        }
    }
}

/// Execution status returned by a compiled backtracking JIT function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum JitStatus {
    /// No match found in the searched range.
    NoMatch = 0,
    /// Match found; `ctx.captures[0..2*(groups+1)]` holds the matched spans.
    Matched = 1,
    /// Backtracking stack or step budget exhausted; caller should service polls (if any)
    /// and/or switch to the memoized ReDoS-safe fallback starting from `ctx.resume_pos`.
    Bail = 2,
}

/// C-ABI execution context passed to every compiled backtracking JIT kernel.
///
/// The field offsets below are hard-coded into the `AArch64` and x86-64 code generators
/// via `core::mem::offset_of!`.
#[repr(C)]
pub struct JitContext {
    /// Pointer to unit 0 of the subject buffer.
    pub subject: *const u8,
    /// Start index (in code units) of the search/match.
    pub start: usize,
    /// Exclusive end index (in code units) of the subject slice (`endpos`).
    pub end: usize,
    /// Output capture register array (`2 * (groups + 1)` elements, initialized to `UNSET`).
    pub captures: *mut usize,
    /// Backtracking stack buffer base pointer (`u64` words).
    pub stack_base: *mut u64,
    /// Backtracking stack exclusive limit pointer (`stack_base + capacity`).
    pub stack_limit: *mut u64,
    /// Remaining backtrack/loop step budget; decremented on backward/choice edges,
    /// triggering [`JitStatus::Bail`] at 0.
    pub budget: i64,
    /// Pointer to auxiliary lookup tables owned by the compiled kernel (256-bit char-class
    /// bitsets, 32 bytes each).
    pub tables: *const u64,
    /// Flags bitmask:
    /// - bit 0: `anchored` (match only at `start`; do not advance start position)
    /// - bit 1: `fullmatch` (require match end == `end`)
    /// - bit 2: `must_advance` (for Python empty-match progression: reject `start == pos && end == pos`)
    pub flags: u32,
    /// Most recently closed 1-based capture group (0 if none), for Python `Match.lastindex`.
    pub lastindex: u32,
    /// If `JitStatus::Bail` is returned, holds the current search start position so callers
    /// can resume safely without re-scanning earlier failed starts.
    pub resume_pos: usize,
}

impl JitContext {
    /// Flag bit: match only at `start` (no unanchored search loop).
    pub const FLAG_ANCHORED: u32 = 1 << 0;
    /// Flag bit: match must reach `end`.
    pub const FLAG_FULLMATCH: u32 = 1 << 1;
    /// Flag bit: reject an empty match right at initial `start`.
    pub const FLAG_MUST_ADVANCE: u32 = 1 << 2;

    /// Byte offset of `subject`.
    pub const OFF_SUBJECT: i32 = core::mem::offset_of!(Self, subject) as i32;
    /// Byte offset of `start`.
    pub const OFF_START: i32 = core::mem::offset_of!(Self, start) as i32;
    /// Byte offset of `end`.
    pub const OFF_END: i32 = core::mem::offset_of!(Self, end) as i32;
    /// Byte offset of `captures`.
    pub const OFF_CAPTURES: i32 = core::mem::offset_of!(Self, captures) as i32;
    /// Byte offset of `stack_base`.
    pub const OFF_STACK_BASE: i32 = core::mem::offset_of!(Self, stack_base) as i32;
    /// Byte offset of `stack_limit`.
    pub const OFF_STACK_LIMIT: i32 = core::mem::offset_of!(Self, stack_limit) as i32;
    /// Byte offset of `budget`.
    pub const OFF_BUDGET: i32 = core::mem::offset_of!(Self, budget) as i32;
    /// Byte offset of `tables`.
    pub const OFF_TABLES: i32 = core::mem::offset_of!(Self, tables) as i32;
    /// Byte offset of `flags`.
    pub const OFF_FLAGS: i32 = core::mem::offset_of!(Self, flags) as i32;
    /// Byte offset of `lastindex`.
    pub const OFF_LASTINDEX: i32 = core::mem::offset_of!(Self, lastindex) as i32;
    /// Byte offset of `resume_pos`.
    pub const OFF_RESUME_POS: i32 = core::mem::offset_of!(Self, resume_pos) as i32;
}

/// Entry-point function signature of every compiled backtracking JIT kernel: System V on
/// x86-64 (including Windows hosts), AAPCS64 on AArch64.
#[cfg(target_arch = "x86_64")]
pub type MatchKernelFn = unsafe extern "sysv64" fn(*mut JitContext) -> i32;
/// Entry-point function signature of every compiled backtracking JIT kernel: System V on
/// x86-64 (including Windows hosts), AAPCS64 on `AArch64`.
#[cfg(not(target_arch = "x86_64"))]
pub type MatchKernelFn = unsafe extern "C" fn(*mut JitContext) -> i32;

/// Windows commits thread stacks one guard page at a time, so a kernel that moves the stack
/// pointer a page or more without probing each page faults instead of growing the stack.
/// The backends emit no probes; larger frames stay on the interpreter there.
const WINDOWS_UNPROBED_STACK_LIMIT: usize = 4096;

/// Reason a pattern or backend could not emit JIT code (the engine falls back cleanly to
/// the memoized interpreter / DFA).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JitCompileError {
    /// Construct not handled by the JIT backend (e.g. arbitrary variable-width lookbehind or
    /// non-ASCII case folding on wide input).
    Unsupported(&'static str),
    /// Generated code exceeded internal branch/size budget.
    CodeTooLarge,
    /// Low-level instruction encoding error.
    Encode(String),
}

/// Compiled native backtracking matcher artifact (bytes + auxiliary bitset tables), before
/// mapping into executable memory.
#[derive(Clone, Debug)]
pub struct CompiledMatchArtifact {
    /// Target architecture of `code`.
    pub arch: TargetArch,
    /// Subject code-unit width.
    pub width: CharWidth,
    /// Raw machine-code bytes.
    pub code: Vec<u8>,
    /// Auxiliary 256-bit character class bitsets (`4 * u64` per table).
    pub tables: Vec<u64>,
    /// Number of capture groups (excluding group 0).
    pub captures: usize,
    /// Bytes of native stack the kernel reserves below its entry stack pointer (saved
    /// registers plus frame slots), excluding the caller-pushed return address.
    pub stack_bytes: usize,
}

/// Live executable backtracking JIT matcher mapped in RX memory.
#[derive(Debug)]
pub struct JitMatcher {
    /// Executable machine-code block.
    pub code: CodeBlock,
    /// Auxiliary 256-bit character class bitsets pinned at a stable heap address.
    pub tables: Box<[u64]>,
    /// Subject width this kernel is specialized for.
    pub width: CharWidth,
    /// Number of capture groups (excluding group 0).
    pub captures: usize,
}

impl JitMatcher {
    /// Compiles `hir` for the running host architecture and width `width`, mapping it into
    /// executable memory.
    pub fn compile_host(hir: &Hir, width: CharWidth) -> Result<Self, JitCompileError> {
        let arch = TargetArch::host().ok_or(JitCompileError::Unsupported(
            "no JIT backend for the host architecture",
        ))?;
        let artifact = compile_matcher(hir, width, arch)?;
        if cfg!(windows) && artifact.stack_bytes >= WINDOWS_UNPROBED_STACK_LIMIT {
            return Err(JitCompileError::Unsupported(
                "JIT stack frame of a page or more needs Windows stack probes",
            ));
        }
        let code = CodeBlock::new(&artifact.code)
            .map_err(|e| JitCompileError::Encode(format!("mcode allocation failed: {e}")))?;
        Ok(Self {
            code,
            tables: artifact.tables.into_boxed_slice(),
            width,
            captures: artifact.captures,
        })
    }

    /// Runs the compiled JIT kernel on `ctx`.
    ///
    /// # Safety
    /// Caller must ensure `ctx.subject`, `ctx.captures`, `ctx.stack_base..ctx.stack_limit`
    /// are valid for the duration of the call, `ctx.start <= ctx.end`, and `ctx.captures`
    /// has space for `2 * (self.captures + 1)` elements.
    #[inline]
    pub unsafe fn execute(&self, ctx: &mut JitContext) -> JitStatus {
        ctx.tables = self.tables.as_ptr();
        // SAFETY: `self.code` contains valid host machine code with `MatchKernelFn` ABI.
        let code = unsafe {
            let f: MatchKernelFn = core::mem::transmute(self.code.as_ptr());
            f(ctx as *mut JitContext)
        };
        match code {
            1 => JitStatus::Matched,
            2 => JitStatus::Bail,
            _ => JitStatus::NoMatch,
        }
    }
}

/// A compiled character-test plan shared by both `AArch64` and x86-64 backtracking JIT backends.
#[derive(Clone, Debug)]
pub enum CompiledAtom {
    /// Exact code-unit equality `ch == c`.
    Exact(u32),
    /// ASCII case-folded single letter: `(ch | 0x20) == lower` where `lower` is `b'a'..=b'z'`.
    AsciiFoldChar(u8),
    /// Match any code unit except `c` (e.g. `.` -> except `\n`, or `[^>]`).
    NotExact(u32),
    /// Match any code unit at all.
    Any,
    /// Match a small set of inclusive ranges `[(lo, hi), ...]` (at most 4 ranges), optionally inverted.
    Ranges {
        /// Sorted inclusive ranges.
        ranges: Vec<(u32, u32)>,
        /// If true, accept characters outside all ranges.
        negated: bool,
    },
    /// 256-bit bitmap lookup in `ctx.tables[table_index * 4 .. +4]` for `ch < 256`,
    /// with `above_255` specifying the result when `ch >= 256` (for width 2 or 4).
    Bitmap256 {
        /// Index of the 4-word (256-bit) bitset inside `tables`.
        table_index: usize,
        /// Result when `ch >= 256` (always false for width 1; may be true for negated classes on width 2/4).
        above_255: bool,
    },
}

/// Selects inline tests or a bitmap for one input unit; declines wide sets beyond the code budget.
pub fn lower_atom(
    atom: &Atom,
    width: CharWidth,
    tables: &mut Vec<u64>,
) -> Result<CompiledAtom, JitCompileError> {
    let domain_max = width.max_val();
    match atom {
        Atom::Any => Ok(CompiledAtom::Any),
        Atom::AnyExceptLf => Ok(CompiledAtom::NotExact(0x0A)),
        Atom::AnyExceptJsLine => Ok(CompiledAtom::Ranges {
            ranges: vec![(0x0A, 0x0A), (0x0D, 0x0D), (0x2028, 0x2029)],
            negated: true,
        }),
        Atom::Char(c) => {
            if *c > domain_max {
                // Impossible to match in this width.
                Ok(CompiledAtom::Ranges {
                    ranges: Vec::new(),
                    negated: false,
                })
            } else {
                Ok(CompiledAtom::Exact(*c))
            }
        }
        Atom::CharFold { .. } | Atom::Class { .. } => {
            let cs = if width == CharWidth::One {
                crate::analysis::charset_for_byte_mask(&atom.byte_mask())
            } else {
                atom.to_charset(domain_max)
            };
            lower_charset(&cs, width, tables)
        }
    }
}

fn lower_charset(
    cs: &crate::charset::CharSet,
    width: CharWidth,
    tables: &mut Vec<u64>,
) -> Result<CompiledAtom, JitCompileError> {
    let domain_max = width.max_val();
    if cs.is_empty() {
        return Ok(CompiledAtom::Ranges {
            ranges: Vec::new(),
            negated: false,
        });
    }
    if cs.is_full(domain_max) {
        return Ok(CompiledAtom::Any);
    }
    if let Some(c) = cs.single_char() {
        return Ok(CompiledAtom::Exact(c));
    }
    if let Some(ex) = cs.single_excluded(domain_max) {
        return Ok(CompiledAtom::NotExact(ex));
    }
    // Check ASCII letter pair `(b'A'..=b'Z', b'a'..=b'z')` -> single `or 0x20; cmp` instruction!
    if let [(a1, a2), (b1, b2)] = cs.ranges()
        && a1 == a2
        && b1 == b2
        && *a1 >= u32::from(b'A')
        && *a1 <= u32::from(b'Z')
        && *b1 == *a1 + 32
    {
        return Ok(CompiledAtom::AsciiFoldChar(*b1 as u8));
    }
    let comp = cs.complement(domain_max);
    // Prefer at most 3 inline ranges (or 3 complemented ranges) — faster than memory load!
    if cs.ranges().len() <= 3 {
        return Ok(CompiledAtom::Ranges {
            ranges: cs.ranges().to_vec(),
            negated: false,
        });
    }
    if comp.ranges().len() <= 3 {
        return Ok(CompiledAtom::Ranges {
            ranges: comp.ranges().to_vec(),
            negated: true,
        });
    }
    // 256-bit bitmap covers all 1-byte inputs, and also wide inputs when everything >= 256
    // has uniform membership (all included or all excluded).
    let mask = cs.byte_mask();
    let uniform_above_255 = match width {
        CharWidth::One => Some(false),
        CharWidth::Two | CharWidth::Four => {
            if !cs.has_non_latin1() {
                Some(false)
            } else if !comp.has_non_latin1() {
                Some(true)
            } else {
                None
            }
        }
    };
    if let Some(above_255) = uniform_above_255 {
        let table_index = intern_table(tables, mask);
        return Ok(CompiledAtom::Bitmap256 {
            table_index,
            above_255,
        });
    }
    // Larger wide Unicode classes (up to 16 ranges inline; beyond that fall back to interpreter).
    if cs.ranges().len() <= 16 {
        return Ok(CompiledAtom::Ranges {
            ranges: cs.ranges().to_vec(),
            negated: false,
        });
    }
    if comp.ranges().len() <= 16 {
        return Ok(CompiledAtom::Ranges {
            ranges: comp.ranges().to_vec(),
            negated: true,
        });
    }
    Err(JitCompileError::Unsupported(
        "wide character class exceeds inline range limit",
    ))
}

fn intern_table(tables: &mut Vec<u64>, mask: [u64; 4]) -> usize {
    if let Some(index) = tables
        .as_chunks::<4>()
        .0
        .iter()
        .position(|chunk| *chunk == mask)
    {
        return index;
    }
    let idx = tables.len() / 4;
    tables.extend_from_slice(&mask);
    idx
}

/// Checks whether `hir` is supported by the native backtracking JIT for `width`, and computes
/// metadata needed by codegen (like maximum expression size and whether backtracking is used).
pub fn check_jit_eligible(hir: &Hir, width: CharWidth) -> Result<(), JitCompileError> {
    let mut nodes = 0usize;
    check_expr(&hir.root, width, &mut nodes)
}

const MAX_JIT_AST_NODES: usize = 512;

fn check_expr(expr: &Expr, width: CharWidth, nodes: &mut usize) -> Result<(), JitCompileError> {
    *nodes += 1;
    if *nodes > MAX_JIT_AST_NODES {
        return Err(JitCompileError::CodeTooLarge);
    }
    match expr {
        Expr::Empty | Expr::Fail | Expr::Atom(_) | Expr::Literal(_) => Ok(()),
        Expr::Assert(a) => match a {
            crate::hir::Assertion::StartText
            | crate::hir::Assertion::EndText
            | crate::hir::Assertion::EndTextOrBeforeFinalNewline
            | crate::hir::Assertion::StartLineLf
            | crate::hir::Assertion::EndLineLf
            | crate::hir::Assertion::StartLineJs
            | crate::hir::Assertion::EndLineJs
            | crate::hir::Assertion::WordBoundaryAscii
            | crate::hir::Assertion::NotWordBoundaryAscii => Ok(()),
            crate::hir::Assertion::WordBoundaryUnicode
            | crate::hir::Assertion::NotWordBoundaryUnicode => {
                if matches!(width, CharWidth::One) {
                    // For Latin-1, unicode word chars above 0x7F exist (e.g. 0xAA, 0xB5, 0xC0..),
                    // handled via a 256-bit bitmap in the JIT!
                    Ok(())
                } else {
                    Err(JitCompileError::Unsupported(
                        "unicode word boundary on wide input",
                    ))
                }
            }
            crate::hir::Assertion::WordBoundaryJsExtended
            | crate::hir::Assertion::NotWordBoundaryJsExtended => Ok(()),
        },
        Expr::Concat(items) | Expr::Alt(items) => {
            for item in items {
                check_expr(item, width, nodes)?;
            }
            Ok(())
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => check_expr(body, width, nodes),
        Expr::RepeatAtom { .. } => Ok(()),
        Expr::Repeat { body, .. } => check_expr(body, width, nodes),
        Expr::Look {
            body,
            behind,
            fixed_back,
            ..
        } => {
            if *behind {
                if fixed_back.is_none() {
                    return Err(JitCompileError::Unsupported(
                        "variable-width right-to-left lookbehind",
                    ));
                }
                if contains_capture_or_backref(body) {
                    return Err(JitCompileError::Unsupported(
                        "lookbehind containing captures or backreferences",
                    ));
                }
            }
            check_expr(body, width, nodes)
        }
        Expr::BackRef { fold, .. } => {
            if matches!(
                fold,
                crate::charset::CaseFold::None | crate::charset::CaseFold::Ascii
            ) {
                Ok(())
            } else {
                Err(JitCompileError::Unsupported(
                    "unicode case-folded backreference",
                ))
            }
        }
        Expr::GroupExists { yes, no, .. } => {
            check_expr(yes, width, nodes)?;
            check_expr(no, width, nodes)
        }
    }
}

fn contains_capture_or_backref(expr: &Expr) -> bool {
    match expr {
        Expr::Capture { .. } | Expr::BackRef { .. } | Expr::GroupExists { .. } => true,
        Expr::Empty
        | Expr::Fail
        | Expr::Atom(_)
        | Expr::Literal(_)
        | Expr::Assert(_)
        | Expr::RepeatAtom { .. } => false,
        Expr::Concat(items) | Expr::Alt(items) => items.iter().any(contains_capture_or_backref),
        Expr::Repeat { body, .. } | Expr::Atomic(body) | Expr::Look { body, .. } => {
            contains_capture_or_backref(body)
        }
    }
}

fn count_frame_slots(expr: &Expr) -> usize {
    match expr {
        Expr::Empty
        | Expr::Fail
        | Expr::Atom(_)
        | Expr::Literal(_)
        | Expr::Assert(_)
        | Expr::BackRef { .. } => 0,
        Expr::Concat(items) | Expr::Alt(items) => items.iter().map(count_frame_slots).sum(),
        Expr::Capture { body, .. } => count_frame_slots(body),
        Expr::RepeatAtom { .. } => 0,
        Expr::Repeat { body, .. } => 3 + count_frame_slots(body), // count, iter_start, opt_saved_btsp
        Expr::Atomic(body) => 1 + count_frame_slots(body),        // saved_btsp
        Expr::Look { body, .. } => 2 + count_frame_slots(body),   // saved_pos, saved_btsp
        Expr::GroupExists { yes, no, .. } => count_frame_slots(yes) + count_frame_slots(no),
    }
}

fn leading_exact_char(expr: &Expr) -> Option<u32> {
    match expr {
        Expr::Atom(crate::hir::Atom::Char(c)) => Some(*c),
        Expr::Literal(v) => v.first().copied(),
        Expr::Concat(items) => {
            for item in items {
                match item {
                    Expr::Empty => {}
                    other => return leading_exact_char(other),
                }
            }
            None
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => leading_exact_char(body),
        Expr::RepeatAtom {
            atom: crate::hir::Atom::Char(c),
            min,
            ..
        } if *min > 0 => Some(*c),
        _ => None,
    }
}

/// Compiles `hir` to a backtracking JIT matcher artifact for `arch` and `width`.
pub fn compile_matcher(
    hir: &Hir,
    width: CharWidth,
    arch: TargetArch,
) -> Result<CompiledMatchArtifact, JitCompileError> {
    check_jit_eligible(hir, width)?;
    match arch {
        TargetArch::Arm64 => arm64::compile_matcher(hir, width),
        TargetArch::X64 => x64::compile_matcher(hir, width),
    }
}

/// Compiles a Lazy-DFA transition snapshot to native machine code for `arch`.
pub fn compile_dfa_kernel(
    snapshot: &DfaSnapshot,
    arch: TargetArch,
) -> Result<Vec<u8>, JitCompileError> {
    match arch {
        TargetArch::Arm64 => arm64::compile_dfa_kernel(snapshot),
        TargetArch::X64 => x64::compile_dfa_kernel(snapshot),
    }
}

/// Disassembles `code` generated for `arch` using `crates/isa`'s decoders.
pub fn disassemble(code: &[u8], arch: TargetArch) -> String {
    let mut out = String::new();
    let mut at = 0usize;
    while at < code.len() {
        let pc = at as u64;
        let insn = match arch {
            TargetArch::Arm64 => match code[at..].first_chunk::<4>() {
                Some(word) => isa::arm64::decode(u32::from_le_bytes(*word), pc),
                None => isa::Decoded::byte(code[at]),
            },
            TargetArch::X64 => isa::x64::decode(&code[at..], pc),
        };
        let _ = write!(out, "  {at:04x}  {}", insn.text);
        if let Some(target) = insn.target {
            let _ = write!(out, "  ; -> {target:#x}");
        }
        out.push('\n');
        at += insn.len.max(1);
    }
    out
}

/// Computes the 256-bit Unicode word mask for Latin-1 bytes `0..=255` (`_` or `unicode::isalnum`).
pub fn latin1_unicode_word_mask() -> [u64; 4] {
    let mut mask = [0u64; 4];
    for b in 0u32..=255 {
        if crate::charset::is_unicode_word(b) {
            mask[(b >> 6) as usize] |= 1u64 << (b & 63);
        }
    }
    mask
}
