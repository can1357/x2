//! The crashing thread's stack: native frames, with the guest frames each driver activation
//! runs placed where Rust entered the driver.
//!
//! **Native frames.** `super::unwind` steps from the interrupted registers to each caller: JIT
//! code by the jit crate's rule for its frames, image code by its CFI (Linux) or frame records.
//!
//! **Guest frames.** The value stack's frames (`vm::frame::PythonFrames`) split into driver
//! activations at the frames Rust pushed ([`GuestFrame::entered`]); `vm::frame::DriverFloors`
//! gives each activation's native floor, a local of the `run_nested` frame that entered its
//! driver. The activation's frames go right above the native frame whose locals hold the
//! floor: frame `i` owns the stack below its canonical frame address (its caller's stack
//! pointer after the return) down to frame `i - 1`'s.

use core::ptr::NonNull;

use compiler::CodeFlags;
use jit::crash::Snapshot;
use vm::VmThread;
use vm::frame::{DriverFloors, PythonFrames};

use super::context::Registers;
use super::images;
use super::unwind::{Regs, Unwinder};

/// The most native frames walked.
const MAX_NATIVE: usize = 512;
/// The most guest frames read.
const MAX_GUEST: usize = 2048;
/// How far above the stack pointer frame records may lie when the stack base is unknown.
const UNKNOWN_STACK_BYTES: u64 = 64 << 20;

/// One frame of the crashing thread, innermost first.
#[derive(Clone, Debug)]
pub enum Frame {
    /// Machine code: Rust or C in a loaded image, or code the JIT generated.
    Native(NativeFrame),
    /// A Python or JavaScript frame on the value stack.
    Guest(GuestFrame),
}

/// A machine-code frame.
#[derive(Clone, Debug)]
pub struct NativeFrame {
    /// The instruction of the innermost frame, the return address of the others.
    pub pc: u64,
    /// The demangled symbol, or for JIT code the title of its region.
    pub symbol: Option<String>,
    /// `pc` minus the start of the symbol (region).
    pub offset: u64,
    /// The image `pc` lies in (`None` for JIT code) and `pc`'s link-time address there.
    pub image: Option<(String, u64)>,
    /// Whether the JIT generated the code.
    pub jit: bool,
}

/// The language of a guest frame's code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Language {
    /// Python code.
    Python,
    /// JavaScript or TypeScript code (`CodeFlags::JS`).
    JavaScript,
}

/// A guest frame.
#[derive(Clone, Debug)]
pub struct GuestFrame {
    /// Its code's language.
    pub language: Language,
    /// The code object's qualified name.
    pub function: String,
    /// Its file.
    pub file: String,
    /// The source line of `pc` (0: unknown).
    pub line: u32,
    /// The instruction being executed, as a word offset in the code.
    pub pc: u32,
    /// The code object's address.
    pub code: u64,
    /// The first frame of its driver activation: Rust code pushed it.
    pub entered: bool,
}

/// A native frame as the walk finds it: its pc, and its canonical frame address, above its
/// locals and at or below its callers' (0: unknown, the walk ended there).
#[derive(Clone, Copy, Debug)]
struct Step {
    pc: u64,
    cfa: u64,
}

/// The stack of the crashing thread: native frames from `registers`, symbolized (JIT code by
/// `jit`), with the guest frames of `vm` (the crashing thread's own VM) interleaved.
/// `stack_base` bounds the walk (0: unknown).
pub fn walk(
    registers: &Registers,
    stack_base: u64,
    jit: Option<&Snapshot>,
    vm: Option<NonNull<VmThread>>,
) -> Vec<Frame> {
    let steps = native_steps(registers, stack_base, jit);
    let mut activations = vm.map_or_else(Vec::new, |vm| {
        // SAFETY: the crashing thread's own VM, stopped in this handler.
        unsafe { guest_activations(vm) }
    });
    let floors: Vec<u64> = vm.map_or_else(Vec::new, |vm| {
        // SAFETY: as above: the floors lie in frames of this thread that have not returned.
        unsafe { DriverFloors::of(vm.as_ptr()) }
            .take(MAX_GUEST)
            .map(|floor| floor as u64)
            .collect()
    });
    activations.reverse();
    let mut frames = Vec::new();
    let mut placed = 0;
    for (index, step) in steps.iter().enumerate() {
        while placed < floors.len() && floors[placed] < step.cfa {
            if let Some(activation) = activations.pop() {
                frames.extend(activation.into_iter().map(Frame::Guest));
            }
            placed += 1;
        }
        let lookup = if index == 0 {
            step.pc
        } else {
            step.pc.wrapping_sub(1)
        };
        frames.push(Frame::Native(native(step.pc, lookup, jit)));
    }
    while let Some(activation) = activations.pop() {
        frames.extend(activation.into_iter().map(Frame::Guest));
    }
    frames
}

/// The guest frames of the thread `vm` runs, innermost first, grouped by driver activation.
///
/// # Safety
/// `vm` is live and its thread is stopped (the crashing thread) or the walk is a racy
/// snapshot of a running one.
pub unsafe fn guest_activations(vm: NonNull<VmThread>) -> Vec<Vec<GuestFrame>> {
    // SAFETY: a live VM's thread; its published frames head a chain of frame headers.
    let walk = unsafe { PythonFrames::of_thread(&raw const (*vm.as_ptr()).rt.th) };
    let mut activations = vec![Vec::new()];
    for frame in walk.take(MAX_GUEST) {
        let code = frame.function.code();
        let pc = frame.offset();
        let entered = frame.entered;
        let guest = GuestFrame {
            language: if code.has_flags(CodeFlags::JS) {
                Language::JavaScript
            } else {
                Language::Python
            },
            function: vm::code::listing::text_of(code.qualname()),
            file: vm::code::listing::text_of(code.filename()),
            line: code.location(pc).line,
            pc,
            code: code.as_ptr().addr() as u64,
            entered,
        };
        let last = activations.len() - 1;
        activations[last].push(guest);
        if entered {
            activations.push(Vec::new());
        }
    }
    activations.retain(|activation| !activation.is_empty());
    activations
}

/// The native frames from `registers` (see the module docs).
fn native_steps(registers: &Registers, stack_base: u64, jit: Option<&Snapshot>) -> Vec<Step> {
    let limit = if stack_base > registers.sp {
        stack_base
    } else {
        registers.sp.saturating_add(UNKNOWN_STACK_BYTES)
    };
    let unwinder = Unwinder::new(jit, limit);
    let mut regs = Regs {
        pc: registers.pc,
        sp: registers.sp,
        fp: registers.fp(),
        lr: registers.lr(),
    };
    let mut steps = Vec::new();
    loop {
        let next = unwinder.step(&regs, steps.is_empty());
        steps.push(Step {
            pc: regs.pc,
            cfa: next.map_or(0, |next| next.sp),
        });
        match next {
            Some(next) if steps.len() < MAX_NATIVE => regs = next,
            _ => break,
        }
    }
    steps
}

/// The frame at `pc`, symbolized at `lookup` (a return address minus one, which lies in the
/// call instruction).
fn native(pc: u64, lookup: u64, jit: Option<&Snapshot>) -> NativeFrame {
    if let Some(place) = jit.and_then(|jit| jit.find(lookup)) {
        return NativeFrame {
            pc,
            symbol: Some(place.region.title.clone()),
            offset: pc.wrapping_sub(place.region.start),
            image: None,
            jit: true,
        };
    }
    match images::symbolize(lookup) {
        Some(symbol) => NativeFrame {
            pc,
            symbol: symbol.name.map(demangle),
            offset: pc.wrapping_sub(lookup - symbol.offset),
            image: Some((
                symbol.image.to_string_lossy().into_owned(),
                symbol.address.wrapping_add(pc.wrapping_sub(lookup)),
            )),
            jit: false,
        },
        None => NativeFrame {
            pc,
            symbol: None,
            offset: 0,
            image: None,
            jit: false,
        },
    }
}

/// A symbol name as people read it: Rust names demangled without their hash.
pub fn demangle(name: &[u8]) -> String {
    let name = String::from_utf8_lossy(name);
    rustc_demangle::try_demangle(&name).map_or_else(
        |_| name.clone().into_owned(),
        |demangled| format!("{demangled:#}"),
    )
}
