//! The crash report's text sections and the crash part of the JIT record.
//!
//! Every section writes to stderr through [`Out`] (raw `write(2)`, flushed per line, so a
//! fault inside a section keeps what it printed) and reads the crash as [`super::first`] and
//! the earlier sections left it. A section finds what it needs missing (no VM, no JIT, a stack
//! that faulted) and says so instead of failing.

use core::ffi::c_int;
use core::fmt::{self, Write as _};
use core::ptr::NonNull;

use compiler::write_instruction;
use jit::crash::{Place, RegionKind, Snapshot};
use objects::Gc;
use vm::code::Code;
use vm::code::listing::{CodeListing, text_of};
use vm::frame::PythonFrames;

use super::context::{GPR_NAMES, Registers};
use super::stack::{self, Frame, GuestFrame, Language, NativeFrame};
use super::{Crash, PANIC, images, memory, proto, settings};

/// Instructions shown before the pc.
const CODE_BEFORE: usize = 12;
/// Instructions shown from the pc on.
const CODE_AFTER: usize = 8;
/// Bytecode instructions shown on each side of the pc.
const BYTECODE_AROUND: usize = 6;
/// Lines of stack printed before the rest is summarised.
const STACK_LINES: usize = 400;
/// Identical consecutive frames printed before the rest of the run is summarised.
const REPEATS: usize = 3;
/// How far from the stack pointer a memory fault counts as a stack overflow.
const OVERFLOW_DISTANCE: u64 = 64 << 10;
/// Where `crash.proto` lives in the checkout this binary was built from.
const PROTO_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/crash");

/// Text styles on a color terminal.
#[derive(Clone, Copy)]
enum Style {
    /// The crash line.
    Alert,
    /// Section titles.
    Title,
    /// Guest frames.
    Guest,
    /// Addresses and other detail.
    Dim,
}

/// Report text on its way to stderr.
pub struct Out {
    fd: c_int,
    buf: [u8; 4096],
    len: usize,
    color: bool,
}

impl Out {
    /// Output to stderr, colored when [`super::install`] found a terminal.
    pub fn stderr() -> Self {
        Self {
            fd: 2,
            buf: [0; 4096],
            len: 0,
            color: super::SETTINGS.get().is_some_and(|settings| settings.color),
        }
    }

    /// Writes what is buffered.
    pub fn flush(&mut self) {
        let _ = write_all(self.fd, &self.buf[..self.len]);
        self.len = 0;
    }

    /// Writes `text` in `style`.
    fn paint(&mut self, style: Style, text: fmt::Arguments<'_>) {
        if !self.color {
            let _ = self.write_fmt(text);
            return;
        }
        let code = match style {
            Style::Alert => "\x1b[1;31m",
            Style::Title => "\x1b[1m",
            Style::Guest => "\x1b[36m",
            Style::Dim => "\x1b[2m",
        };
        let _ = self.write_str(code);
        let _ = self.write_fmt(text);
        let _ = self.write_str("\x1b[0m");
    }
}

impl fmt::Write for Out {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        for &byte in text.as_bytes() {
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = byte;
            self.len += 1;
            if byte == b'\n' {
                self.flush();
            }
        }
        Ok(())
    }
}

/// Writes all of `bytes` to `fd`, retrying interrupted writes; the errno of a failure.
pub fn write_all(fd: c_int, mut bytes: &[u8]) -> Result<(), c_int> {
    while !bytes.is_empty() {
        // SAFETY: the span is readable; `write` is async-signal-safe.
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
            continue;
        }
        let errno = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if written < 0 && errno == libc::EINTR {
            continue;
        }
        return Err(errno);
    }
    Ok(())
}

/// Notes a file that could not be written.
pub fn file_failed(out: &mut Out, what: &str, path: &str, errno: c_int) {
    let _ = writeln!(
        out,
        "  could not write the {what} {path}: {}",
        std::io::Error::from_raw_os_error(errno)
    );
}

/// The name and meaning of `si_code` `code` for `signal`.
fn code_name(signal: c_int, code: c_int) -> Option<(&'static str, &'static str)> {
    let table: &[(&str, &str)] = match signal {
        libc::SIGSEGV => &[
            ("SEGV_MAPERR", "address not mapped"),
            ("SEGV_ACCERR", "invalid permissions"),
        ],
        libc::SIGBUS => &[
            ("BUS_ADRALN", "invalid address alignment"),
            ("BUS_ADRERR", "nonexistent physical address"),
            ("BUS_OBJERR", "object-specific hardware error"),
        ],
        #[cfg(target_os = "linux")]
        libc::SIGILL => &[
            ("ILL_ILLOPC", "illegal opcode"),
            ("ILL_ILLOPN", "illegal operand"),
            ("ILL_ILLADR", "illegal addressing mode"),
            ("ILL_ILLTRP", "illegal trap"),
            ("ILL_PRVOPC", "privileged opcode"),
            ("ILL_PRVREG", "privileged register"),
            ("ILL_COPROC", "coprocessor error"),
            ("ILL_BADSTK", "internal stack error"),
        ],
        #[cfg(target_os = "macos")]
        libc::SIGILL => &[
            ("ILL_ILLOPC", "illegal opcode"),
            ("ILL_ILLTRP", "illegal trap"),
            ("ILL_PRVOPC", "privileged opcode"),
            ("ILL_ILLOPN", "illegal operand"),
            ("ILL_ILLADR", "illegal addressing mode"),
            ("ILL_PRVREG", "privileged register"),
            ("ILL_COPROC", "coprocessor error"),
            ("ILL_BADSTK", "internal stack error"),
        ],
        #[cfg(target_os = "linux")]
        libc::SIGFPE => &[
            ("FPE_INTDIV", "integer divide by zero"),
            ("FPE_INTOVF", "integer overflow"),
            ("FPE_FLTDIV", "floating-point divide by zero"),
            ("FPE_FLTOVF", "floating-point overflow"),
            ("FPE_FLTUND", "floating-point underflow"),
            ("FPE_FLTRES", "floating-point inexact result"),
            ("FPE_FLTINV", "invalid floating-point operation"),
            ("FPE_FLTSUB", "subscript out of range"),
        ],
        #[cfg(target_os = "macos")]
        libc::SIGFPE => &[
            ("FPE_FLTDIV", "floating-point divide by zero"),
            ("FPE_FLTOVF", "floating-point overflow"),
            ("FPE_FLTUND", "floating-point underflow"),
            ("FPE_FLTRES", "floating-point inexact result"),
            ("FPE_FLTINV", "invalid floating-point operation"),
            ("FPE_FLTSUB", "subscript out of range"),
            ("FPE_INTDIV", "integer divide by zero"),
            ("FPE_INTOVF", "integer overflow"),
        ],
        libc::SIGTRAP => &[("TRAP_BRKPT", "breakpoint"), ("TRAP_TRACE", "trace trap")],
        _ => &[],
    };
    usize::try_from(code)
        .ok()
        .and_then(|code| code.checked_sub(1))
        .and_then(|index| table.get(index))
        .copied()
}

/// What the handler concludes beyond the signal: a Rust panic, a stack overflow, `abort()`.
fn reason(crash: &Crash) -> Option<String> {
    let fault = &crash.fault;
    if fault.signal == libc::SIGABRT {
        return Some(PANIC.get().map_or_else(
            || "abort() was called".to_owned(),
            |panic| format!("Rust {}", panic.replace('\n', " ")),
        ));
    }
    let memory_fault = fault.signal == libc::SIGSEGV || fault.signal == libc::SIGBUS;
    (memory_fault && fault.address.abs_diff(crash.registers.sp) < OVERFLOW_DISTANCE)
        .then(|| "stack overflow (the fault address is next to the stack pointer)".to_owned())
}

/// The calling thread's name, if it has one.
fn thread_name() -> Option<String> {
    let mut name = [0 as libc::c_char; 64];
    // SAFETY: the buffer holds `name.len()` bytes; the thread is the calling one.
    let status =
        unsafe { libc::pthread_getname_np(libc::pthread_self(), name.as_mut_ptr(), name.len()) };
    if status != 0 {
        return None;
    }
    // SAFETY: on success the buffer holds a NUL-terminated name.
    let name = unsafe { core::ffi::CStr::from_ptr(name.as_ptr()) };
    (!name.is_empty()).then(|| name.to_string_lossy().into_owned())
}

/// The symbol at `pc` as one phrase: `name + 0x14`, a JIT region, or `???`.
fn describe(pc: u64, jit: Option<&Snapshot>) -> String {
    let frame = match jit.and_then(|jit| jit.find(pc)) {
        Some(place) => NativeFrame {
            pc,
            symbol: Some(place.region.title.clone()),
            offset: place.offset,
            image: None,
            jit: true,
        },
        None => match images::symbolize(pc) {
            Some(symbol) => NativeFrame {
                pc,
                symbol: symbol.name.map(stack::demangle),
                offset: symbol.offset,
                image: Some((symbol.image.to_string_lossy().into_owned(), symbol.address)),
                jit: false,
            },
            None => return "???".to_owned(),
        },
    };
    let mut text = String::new();
    write_symbol(&mut text, &frame);
    text
}

/// `name + 0x14` for a native frame (`[jit] title + 0x..` for JIT code).
fn write_symbol(out: &mut impl fmt::Write, frame: &NativeFrame) {
    let _ = match (&frame.symbol, frame.jit, &frame.image) {
        (Some(symbol), true, _) => write!(out, "[jit] {symbol} + {:#x}", frame.offset),
        (Some(symbol), false, _) => write!(out, "{} + {:#x}", shorten(symbol), frame.offset),
        // Without a symbol the offset is from the image's start.
        (None, _, Some((image, _))) => write!(
            out,
            "{} + {:#x}",
            image.rsplit('/').next().unwrap_or(image),
            frame.offset
        ),
        (None, _, None) => out.write_str("???"),
    };
}

/// `text` cut to a terminal-friendly length.
fn shorten(text: &str) -> &str {
    const MAX: usize = 160;
    if text.len() <= MAX {
        return text;
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The section: the signal, where, the process.
pub fn header(crash: &mut Crash, out: &mut Out) {
    let fault = crash.fault;
    let _ = writeln!(out);
    let code = code_name(fault.signal, fault.code);
    let what = code.map_or_else(String::new, |(name, meaning)| {
        format!(" ({name}: {meaning})")
    });
    let address = if matches!(fault.signal, libc::SIGSEGV | libc::SIGBUS) {
        format!(" accessing {:#x}", fault.address)
    } else {
        String::new()
    };
    out.paint(
        Style::Alert,
        format_args!("x2 crashed: {}{what}{address}", crash.name),
    );
    let _ = writeln!(out);
    let pc = crash.registers.pc;
    match images::symbolize(pc) {
        Some(_) => {
            let _ = writeln!(out, "  pc {pc:#x} in {}", describe(pc, None));
        }
        None => {
            let _ = writeln!(
                out,
                "  pc {pc:#x} lies in no loaded image: JIT code, or a jump to a bad address"
            );
        }
    }
    if let Some(reason) = reason(crash) {
        let _ = writeln!(out, "  reason: {reason}");
    }
    let name = thread_name().map_or_else(String::new, |name| format!(" \"{name}\""));
    let _ = writeln!(
        out,
        "  thread {}{name} · pid {} · x2 {} ({}-{})",
        fault.thread,
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        std::env::consts::OS,
    );
    let _ = writeln!(out, "  command: {}", settings().argv.join(" "));
    if crash.vm.is_null() {
        let _ = writeln!(out, "  no interpreter was running");
    } else if !crash.own_vm {
        let _ = writeln!(
            out,
            "  the crashing thread runs no Python or JavaScript (main interpreter shown)"
        );
    }
}

/// The section: the intertwined stack (and the main thread's guest frames when the crashing
/// thread runs none).
pub fn stack(crash: &mut Crash, out: &mut Out) {
    let vm = NonNull::new(crash.vm).filter(|_| crash.own_vm);
    crash.frames = stack::walk(&crash.registers, crash.stack_base, crash.jit.as_ref(), vm);
    let _ = writeln!(out);
    out.paint(
        Style::Title,
        format_args!("Stack (most recent call first):"),
    );
    let _ = writeln!(out);
    let main_image = main_image();
    let mut printed = 0;
    let mut index = 0;
    let mut previous: Option<String> = None;
    let mut repeats = 0;
    for frame in &crash.frames {
        let key = frame_key(frame);
        if previous.as_ref() == Some(&key) {
            repeats += 1;
            if repeats >= REPEATS {
                if let Frame::Native(_) = frame {
                    index += 1;
                }
                continue;
            }
        } else {
            if repeats >= REPEATS {
                let _ = writeln!(
                    out,
                    "       ... the same frame {} more times",
                    repeats - REPEATS + 1
                );
            }
            repeats = 0;
            previous = Some(key);
        }
        if printed == STACK_LINES {
            let _ = writeln!(out, "       ... (the JIT record lists every frame)");
        }
        printed += 1;
        if printed > STACK_LINES {
            continue;
        }
        match frame {
            Frame::Native(native) => {
                print_native(
                    out,
                    index,
                    native,
                    main_image.as_deref(),
                    crash.jit.as_ref(),
                );
                index += 1;
            }
            Frame::Guest(guest) => print_guest(out, guest),
        }
    }
    if repeats >= REPEATS {
        let _ = writeln!(
            out,
            "       ... the same frame {} more times",
            repeats - REPEATS + 1
        );
    }
    if !crash.own_vm
        && let Some(vm) = NonNull::new(crash.vm)
    {
        let _ = writeln!(out);
        out.paint(
            Style::Title,
            format_args!("Main thread's guest frames (read while it runs):"),
        );
        let _ = writeln!(out);
        // SAFETY: the main VM `attach` recorded, read as a racy snapshot.
        for guest in unsafe { stack::guest_activations(vm) }
            .into_iter()
            .flatten()
            .take(64)
        {
            print_guest(out, &guest);
        }
    }
}

/// What makes two consecutive frames the same for the repeat summary.
fn frame_key(frame: &Frame) -> String {
    match frame {
        Frame::Native(native) => format!("n{:x}", native.pc),
        Frame::Guest(guest) => format!("g{}:{}:{}", guest.file, guest.line, guest.function),
    }
}

/// The path of the main executable, as the image list names it.
fn main_image() -> Option<String> {
    let mut first = None;
    images::for_each(|image| {
        if first.is_none() {
            first = Some(image.path.to_string_lossy().into_owned());
        }
    });
    first
}

/// One native frame line, with the next exit of a trace.
fn print_native(
    out: &mut Out,
    index: usize,
    frame: &NativeFrame,
    main_image: Option<&str>,
    jit: Option<&Snapshot>,
) {
    let _ = write!(out, "  #{index:<3} ");
    out.paint(Style::Dim, format_args!("{:#018x}", frame.pc));
    let _ = out.write_str("  ");
    write_symbol(out, frame);
    if let Some((image, _)) = &frame.image
        && frame.symbol.is_some()
        && main_image != Some(image.as_str())
    {
        let name = image.rsplit('/').next().unwrap_or(image);
        out.paint(Style::Dim, format_args!("  [{name}]"));
    }
    let _ = writeln!(out);
    let lookup = if index == 0 { frame.pc } else { frame.pc - 1 };
    if frame.jit
        && let Some(place) = jit.and_then(|jit| jit.find(lookup))
        && let Some(line) = jit_position(&place)
    {
        out.paint(Style::Dim, format_args!("         {line}"));
        let _ = writeln!(out);
    }
}

/// Where JIT code at `place` stands in the bytecode: the exit a trace takes next, the word a
/// baseline function runs.
fn jit_position(place: &Place<'_>) -> Option<String> {
    match &place.region.kind {
        RegionKind::Trace(trace) => {
            let exit = place.next_exit()?;
            let (code, pc) = exit_code(trace, exit)?;
            let inlined = trace.snapshots.get(exit as usize)?.frames.len();
            let depth = if inlined == 0 {
                String::new()
            } else {
                format!(", {inlined} inlined frame(s) deep")
            };
            Some(format!(
                "next exit {exit} resumes {} at pc {pc} ({}:{}){depth}",
                text_of(code.qualname()),
                text_of(code.filename()),
                code.location(pc).line
            ))
        }
        RegionKind::Baseline { code, .. } => {
            let word = place.word()?;
            Some(format!(
                "baseline code of pc {word} ({}:{})",
                text_of(code.filename()),
                code.location(word).line
            ))
        }
        _ => None,
    }
}

/// The code and pc exit `exit` of `trace` resumes in (its innermost frame).
fn exit_code(trace: &jit::trace::Trace, exit: u32) -> Option<(Gc<Code>, u32)> {
    let (code, _) = jit::crash::resume(trace, exit as usize)?;
    Some((code, trace.snapshots.get(exit as usize)?.pc))
}

/// One guest frame line and its source line.
fn print_guest(out: &mut Out, frame: &GuestFrame) {
    let language = match frame.language {
        Language::Python => "py",
        Language::JavaScript => "js",
    };
    out.paint(
        Style::Guest,
        format_args!(
            "       {language}  {} ({}:{})",
            frame.function, frame.file, frame.line
        ),
    );
    let _ = writeln!(out);
    if let Some(source) = source_line(&frame.file, frame.line) {
        let _ = writeln!(out, "             {}", shorten(source.trim()));
    }
}

/// Line `line` (1-based) of the file at `path`, read without allocating its whole text.
fn source_line(path: &str, line: u32) -> Option<String> {
    const MAX_BYTES: usize = 32 << 20;
    if line == 0 {
        return None;
    }
    let path = std::ffi::CString::new(path).ok()?;
    // SAFETY: a NUL-terminated path.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut chunk = [0_u8; 8192];
    let mut current = 1;
    let mut text = Vec::new();
    let mut total = 0;
    'read: while total < MAX_BYTES {
        // SAFETY: the buffer holds `chunk.len()` bytes.
        let read = unsafe { libc::read(fd, chunk.as_mut_ptr().cast(), chunk.len()) };
        let Ok(read) = usize::try_from(read) else {
            break;
        };
        if read == 0 {
            break;
        }
        total += read;
        for &byte in &chunk[..read] {
            if byte == b'\n' {
                if current == line {
                    break 'read;
                }
                current += 1;
            } else if current == line && text.len() < 512 {
                text.push(byte);
            }
        }
    }
    // SAFETY: the descriptor opened above.
    unsafe { libc::close(fd) };
    (current == line && !text.is_empty()).then(|| String::from_utf8_lossy(&text).into_owned())
}

/// The section: the registers.
pub fn registers(crash: &mut Crash, out: &mut Out) {
    let registers = crash.registers;
    let _ = writeln!(out);
    out.paint(
        Style::Title,
        format_args!("Registers ({}):", std::env::consts::ARCH),
    );
    let _ = writeln!(out);
    for (row, chunk) in registers.gpr.chunks(4).enumerate() {
        let _ = out.write_str(" ");
        for (column, value) in chunk.iter().enumerate() {
            let name = GPR_NAMES[row * 4 + column];
            let _ = write!(out, " {name:>4} {value:#018x}");
        }
        let _ = writeln!(out);
    }
    let (pc, flags) = if cfg!(target_arch = "aarch64") {
        ("pc", "cpsr")
    } else {
        ("rip", "rflags")
    };
    if cfg!(target_arch = "aarch64") {
        let _ = write!(out, "    sp {:#018x}", registers.sp);
    }
    let _ = writeln!(
        out,
        " {pc:>5} {:#018x} {flags:>6} {:#010x}",
        registers.pc, registers.flags
    );
    if let Some(lr) = registers.lr() {
        let _ = writeln!(out, "    lr → {}", describe(lr, crash.jit.as_ref()));
    }
}

/// The section: the machine code around the pc (around the call at the return address when
/// the pc cannot be read).
pub fn code(crash: &mut Crash, out: &mut Out) {
    let pc = crash.registers.pc;
    let jit = crash.jit.as_ref();
    let _ = writeln!(out);
    let (at, title) = if memory::readable(pc, 4) {
        (pc, format!("Machine code at pc ({}):", describe(pc, jit)))
    } else {
        let _ = writeln!(
            out,
            "pc {pc:#x} cannot be read: the program jumped to an unmapped address"
        );
        let mut caller = crash.frames.iter().filter_map(|frame| match frame {
            Frame::Native(native) => Some(native.pc),
            Frame::Guest(_) => None,
        });
        let Some(ret) = caller.nth(1) else {
            return;
        };
        let call = ret - if cfg!(target_arch = "aarch64") { 4 } else { 1 };
        (
            call,
            format!("Machine code at the caller ({}):", describe(ret, jit)),
        )
    };
    out.paint(Style::Title, format_args!("{title}"));
    let _ = writeln!(out);
    match jit.and_then(|jit| jit.find(at)) {
        Some(place) => jit_code(out, &place, at),
        None => image_code(out, at, jit),
    }
}

/// The annotated listing of a JIT region around `pc`.
fn jit_code(out: &mut Out, place: &Place<'_>, pc: u64) {
    let lines = place.region.lines();
    let Some(at) = lines
        .iter()
        .rposition(|line| line.address.is_some_and(|address| address <= pc))
    else {
        return;
    };
    let instructions_before = |end: usize, count: usize| {
        let mut seen = 0;
        let mut start = end;
        while start > 0 && seen < count {
            start -= 1;
            seen += usize::from(lines[start].address.is_some());
        }
        start
    };
    let start = instructions_before(at, CODE_BEFORE);
    let mut shown = 0;
    for line in &lines[start..] {
        if line.address.is_some() {
            if shown > CODE_BEFORE + CODE_AFTER {
                break;
            }
            shown += 1;
        }
        let mark = if line.address == Some(pc) { "=>" } else { "  " };
        let _ = writeln!(out, "  {mark} {}", line.text);
    }
}

/// Disassembles image code around `pc` (from its symbol's start on x86-64, where instructions
/// have no fixed length), naming call targets.
fn image_code(out: &mut Out, pc: u64, jit: Option<&Snapshot>) {
    let width: u64 = if cfg!(target_arch = "aarch64") { 4 } else { 1 };
    let start = images::symbolize(pc)
        .filter(|symbol| symbol.name.is_some())
        .map(|symbol| pc - symbol.offset)
        .filter(|&start| pc - start <= 4096)
        .unwrap_or(pc);
    let from = if cfg!(target_arch = "aarch64") {
        start.max(pc.saturating_sub(CODE_BEFORE as u64 * 4))
    } else {
        start
    };
    let mut bytes = vec![0; (pc - from) as usize + CODE_AFTER * 16];
    let len = memory::read(from, &mut bytes);
    let mut lines: Vec<(u64, String)> = Vec::new();
    let mut offset = 0;
    while offset < len {
        let address = from + offset as u64;
        let decoded = isa::decode(&bytes[offset..len], address);
        let mut text = format!("{address:#x}  {}", decoded.text.as_str());
        if let Some(target) = decoded.target
            && let Some(name) = target_name(target, jit)
        {
            let _ = write!(text, "    ; {name}");
        }
        lines.push((address, text));
        offset += decoded.len.max(width as usize);
        if address > pc && lines.iter().filter(|(at, _)| *at > pc).count() >= CODE_AFTER {
            break;
        }
    }
    let at = lines
        .iter()
        .rposition(|&(address, _)| address <= pc)
        .unwrap_or(0);
    for (address, text) in &lines[at.saturating_sub(CODE_BEFORE)..] {
        let mark = if *address == pc { "=>" } else { "  " };
        let _ = writeln!(out, "  {mark} {text}");
    }
}

/// The name of a branch target outside the code shown: a symbol or a JIT region.
fn target_name(target: u64, jit: Option<&Snapshot>) -> Option<String> {
    if let Some(place) = jit.and_then(|jit| jit.find(target)) {
        return Some(format!("[jit] {}", place.region.title));
    }
    let symbol = images::symbolize(target)?;
    let name = stack::demangle(symbol.name?);
    Some(if symbol.offset == 0 {
        shorten(&name).to_owned()
    } else {
        format!("{} + {:#x}", shorten(&name), symbol.offset)
    })
}

/// The section: the bytecode around the instruction the innermost guest frame runs (in JIT
/// code: the instruction baseline code runs, the one a trace's next exit resumes at).
pub fn bytecode(crash: &mut Crash, out: &mut Out) {
    let Some((code, pc, why)) = jit_bytecode(crash).or_else(|| {
        innermost_guest(crash).map(|(code, pc)| (code, pc, "the innermost guest frame runs"))
    }) else {
        return;
    };
    let _ = writeln!(out);
    out.paint(
        Style::Title,
        format_args!(
            "Bytecode of {} ({}:{}) where {why} (pc {pc}):",
            text_of(code.qualname()),
            text_of(code.filename()),
            code.first_line()
        ),
    );
    let _ = writeln!(out);
    let listing = CodeListing::new(code, true);
    let words = code.canon();
    let positions = code.positions();
    let mut positions = positions.iter().peekable();
    let mut line = 0;
    let mut lines: Vec<(usize, usize, String)> = Vec::new();
    let mut at = 0;
    while at < words.len() {
        while let Some(position) = positions.peek()
            && position.pc as usize <= at
        {
            line = position.location.line;
            positions.next();
        }
        let mut text = String::new();
        let Ok(next) = write_instruction(&mut text, &listing, at, line) else {
            break;
        };
        text.truncate(text.trim_end().len());
        lines.push((at, next, text));
        at = next;
    }
    let Some(index) = lines
        .iter()
        .position(|&(start, end, _)| (start..end).contains(&(pc as usize)))
    else {
        return;
    };
    if let Some(source) = source_line(&text_of(code.filename()), code.location(pc).line) {
        let _ = writeln!(
            out,
            "     {}:  {}",
            code.location(pc).line,
            shorten(source.trim())
        );
    }
    for (number, (_, _, text)) in lines.iter().enumerate() {
        if number + BYTECODE_AROUND < index || number > index + BYTECODE_AROUND {
            continue;
        }
        let mark = if number == index { "=>" } else { "  " };
        let _ = writeln!(out, "  {mark}{text}");
    }
}

/// The bytecode the innermost JIT code on the stack stands for, when JIT code runs above the
/// innermost guest frame: the word a baseline function runs, where a trace's next exit
/// resumes.
fn jit_bytecode(crash: &Crash) -> Option<(Gc<Code>, u32, &'static str)> {
    let jit = crash.jit.as_ref()?;
    let mut natives = 0;
    for frame in &crash.frames {
        let native = match frame {
            Frame::Guest(_) => return None,
            Frame::Native(native) => native,
        };
        natives += 1;
        if !native.jit {
            continue;
        }
        let lookup = if natives == 1 {
            native.pc
        } else {
            native.pc - 1
        };
        let place = jit.find(lookup)?;
        return match &place.region.kind {
            RegionKind::Baseline { code, .. } => Some((*code, place.word()?, "baseline code runs")),
            RegionKind::Trace(trace) => {
                let (code, pc) = exit_code(trace, place.next_exit()?)?;
                Some((code, pc, "the trace's next exit resumes"))
            }
            _ => None,
        };
    }
    None
}

/// The code and word the innermost guest frame of the crashing thread runs.
fn innermost_guest(crash: &Crash) -> Option<(Gc<Code>, u32)> {
    let vm = NonNull::new(crash.vm).filter(|_| crash.own_vm)?;
    // SAFETY: the crashing thread's own VM, stopped in the handler.
    let frame = unsafe { PythonFrames::of_thread(&raw const (*vm.as_ptr()).rt.th) }.next()?;
    Some((frame.function.code(), frame.offset()))
}

/// The section: where the files are and how to read them.
pub fn footer(crash: &mut Crash, out: &mut Out) {
    let _ = writeln!(out);
    out.paint(Style::Title, format_args!("Saved:"));
    let _ = writeln!(out);
    for (what, path) in &crash.files {
        let _ = writeln!(out, "  {what:<11} {path}");
        let hint = if *what == "minidump" {
            format!("minidump-stackwalk --use-local-debuginfo {path}")
        } else {
            format!("protoc --decode=x2.crash.Crash -I {PROTO_DIR} crash.proto < {path}")
        };
        out.paint(Style::Dim, format_args!("              {hint}"));
        let _ = writeln!(out);
    }
    if crash.files.is_empty() {
        let _ = writeln!(out, "  nothing");
    }
    let _ = writeln!(out);
}

/// Writes the crash's own fields of the record: `Process` (1), `Fault` (2), `Frame`s (3).
pub fn encode_crash(crash: &Crash, w: &mut proto::Writer) {
    w.message(1, |w| {
        w.uint(1, u64::from(std::process::id()));
        w.string(2, env!("CARGO_PKG_VERSION"));
        w.string(3, std::env::consts::ARCH);
        w.string(4, std::env::consts::OS);
        for arg in &settings().argv {
            w.string(5, arg);
        }
    });
    w.message(2, |w| {
        let fault = &crash.fault;
        w.string(1, crash.name);
        w.sint(2, i64::from(fault.signal));
        w.sint(3, i64::from(fault.code));
        if let Some((name, _)) = code_name(fault.signal, fault.code) {
            w.string(4, name);
        }
        w.uint(5, fault.address);
        w.uint(6, crash.registers.pc);
        w.uint(7, fault.thread);
        w.string(8, &thread_name().unwrap_or_default());
        w.string(9, &reason(crash).unwrap_or_default());
        encode_registers(&crash.registers, w);
    });
    for frame in &crash.frames {
        w.message(3, |w| match frame {
            Frame::Native(native) => w.message(1, |w| {
                w.uint(1, native.pc);
                w.string(2, native.symbol.as_deref().unwrap_or_default());
                w.uint(3, native.offset);
                if let Some((image, address)) = &native.image {
                    w.string(4, image);
                    w.uint(5, *address);
                }
                w.flag(6, native.jit);
            }),
            Frame::Guest(guest) => w.message(2, |w| {
                w.string(
                    1,
                    match guest.language {
                        Language::Python => "python",
                        Language::JavaScript => "javascript",
                    },
                );
                w.string(2, &guest.function);
                w.string(3, &guest.file);
                w.uint(4, u64::from(guest.line));
                w.uint(5, u64::from(guest.pc));
                w.uint(6, guest.code);
                w.flag(7, guest.entered);
            }),
        });
    }
}

/// The `Fault.registers` entries.
fn encode_registers(registers: &Registers, w: &mut proto::Writer) {
    let mut register = |name: &str, value: u64| {
        w.message(10, |w| {
            w.string(1, name);
            w.uint(2, value);
        });
    };
    for (name, &value) in GPR_NAMES.iter().zip(&registers.gpr) {
        register(name, value);
    }
    if cfg!(target_arch = "aarch64") {
        register("sp", registers.sp);
        register("pc", registers.pc);
        register("cpsr", registers.flags);
    } else {
        register("rip", registers.pc);
        register("rflags", registers.flags);
    }
}
