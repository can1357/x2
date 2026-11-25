//! `--steps=N`: native instruction tracing without a debugger.
//!
//! Once the program has run `--steps-after` seconds (default 1), a tracer thread single-steps
//! the main thread through its next `N` instructions, describes each one, writes
//! `Steps.PID.json` into the working directory, names it on stderr (`x2: wrote
//! Steps.PID.json`) and ends the process, cutting the program short. A program
//! that ends before the warm-up writes nothing. `corpus/tools/profile.py --what=steps` reads the
//! file and finds the loop iteration the instructions repeat with.
//!
//! The file holds `pid`, `after` (the warm-up in seconds), `stop` (why stepping ended before
//! `N` instructions, `""` when it did not), `pcs` (the address of each instruction in the order
//! the thread ran them) and `code`, which describes each address once, keyed by it in decimal:
//! `text` (its disassembly) and, in a loaded image, `image` (its path), `address` (its
//! link-time address, as `nm` prints it) and, when `dladdr` finds one, `symbol` (the nearest
//! symbol at or below it, mangled) with the `offset` from it. JIT code lies in no image;
//! `--jit-perf` describes it.
//!
//! macOS on arm64: the tracer receives the thread's breakpoint exceptions on a Mach port of its
//! own and before each step sets the single-step bit in the thread's debug state, which the
//! kernel clears at each step: the thread waits at each instruction until the tracer replies,
//! about 10 µs a step.

use std::ffi::CStr;
use std::fmt::{self, NumBuffer, Write as _};
use std::io::{self, Write as _};
use std::path::PathBuf;
use std::time::Duration;
use std::{env, fs::File, mem, process, thread};

#[cfg(target_os = "macos")]
mod mach;
#[cfg(target_os = "macos")]
use mach as platform;
#[cfg(target_os = "linux")]
mod trap;
#[cfg(target_os = "linux")]
use trap as platform;

/// How long the stepped thread may run no instruction (it waits in the kernel, or has ended)
/// before the tracer gives up on it.
const QUIET: Duration = Duration::from_secs(2);

/// The warm-up without `--steps-after`.
const AFTER: Duration = Duration::from_secs(1);

/// Why stepping ended before its count.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// A system call failed: its name and result.
    Call(&'static str, i64),
    /// The thread ran no instruction for [`QUIET`].
    Quiet,
    /// A repeated PC may be an actual instruction that branches to itself.
    #[cfg(target_os = "macos")]
    Ambiguous(u64),
    /// The thread raised a breakpoint that did not come from single-stepping.
    #[cfg(target_os = "macos")]
    UnexpectedTrap,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Call(call, result) => write!(f, "{call} failed ({result})"),
            Self::Quiet => write!(
                f,
                "the thread ran no instruction for {} s: it waits in the kernel or has ended",
                QUIET.as_secs()
            ),
            #[cfg(target_os = "macos")]
            Self::Ambiguous(pc) => write!(
                f,
                "cannot distinguish a self-branch from a duplicate trap at {pc:#x}"
            ),
            #[cfg(target_os = "macos")]
            Self::UnexpectedTrap => f.write_str("the stepped thread hit an unrelated breakpoint"),
        }
    }
}

/// `Ok` when a Mach call's `result` is 0, else the [`Stop`] naming it.
#[cfg(target_os = "macos")]
const fn call(name: &'static str, result: i64) -> Result<(), Stop> {
    if result == 0 {
        Ok(())
    } else {
        Err(Stop::Call(name, result))
    }
}

/// Starts the tracer for the calling thread, which runs the program: `--steps=count` and
/// `--steps-after=after`.
pub(super) fn start(count: u32, after: Option<Duration>) -> io::Result<()> {
    let name = format!("Steps.{}.json", process::id());
    let path = env::current_dir()?.join(&name);
    let target = platform::current();
    let after = after.unwrap_or(AFTER);
    thread::Builder::new()
        .name("x2 steps".to_owned())
        .spawn(move || trace(target, count as usize, after, path, name))?;
    Ok(())
}

/// The tracer thread: waits `after`, steps `target` through `count` instructions, writes the
/// file and ends the process.
fn trace(
    target: platform::Thread,
    count: usize,
    after: Duration,
    path: PathBuf,
    name: String,
) -> ! {
    let mut pcs = Vec::new();
    if let Err(error) = pcs.try_reserve_exact(count) {
        eprintln!("x2: cannot reserve --steps buffer: {error}");
        // SAFETY: the diagnostic run cannot continue.
        unsafe { libc::_exit(1) };
    }
    thread::sleep(after);
    // Nothing allocates while the target is stopped: it may hold the allocator's lock.
    let stop = platform::step(target, &mut pcs, count).err();
    let status = match File::create_new(&path)
        .and_then(|mut file| file.write_all(report(&pcs, after, stop).as_bytes()))
    {
        Ok(()) => {
            eprintln!("x2: wrote {name}");
            i32::from(stop.is_some())
        }
        Err(error) => {
            eprintln!("x2: cannot write {name}: {error}");
            1
        }
    };
    // SAFETY: the trace is already written. This opt-in diagnostic terminates the target
    // without running its exit handlers, which would race the running program.
    unsafe { libc::_exit(status) }
}

/// The JSON file the module documentation describes.
fn report(pcs: &[u64], after: Duration, stop: Option<Stop>) -> String {
    let mut digits = NumBuffer::new();
    let mut out = String::from("{\"pid\": ");
    out.push_str(process::id().format_into(&mut NumBuffer::new()));
    let _ = write!(out, ", \"after\": {}, \"stop\": ", after.as_secs_f64());
    string(&mut out, &stop.map_or_default(|stop| stop.to_string()));
    out.push_str(", \"pcs\": [");
    for (index, pc) in pcs.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(pc.format_into(&mut digits));
    }
    out.push_str("], \"code\": {");
    let mut unique = pcs.to_vec();
    unique.sort_unstable();
    unique.dedup();
    for (index, &pc) in unique.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('"');
        out.push_str(pc.format_into(&mut digits));
        out.push_str("\": {\"text\": ");
        let mut bytes = [0; 15];
        let len = read_instruction(pc, &mut bytes);
        if len == 0 {
            string(&mut out, "");
        } else {
            string(&mut out, isa::decode(&bytes[..len], pc).text.as_str());
        }
        if let Some(image) = image(pc) {
            out.push_str(", \"image\": ");
            string(&mut out, &image.path);
            out.push_str(", \"address\": ");
            out.push_str(image.address.format_into(&mut digits));
            if let Some((symbol, offset)) = image.symbol {
                out.push_str(", \"symbol\": ");
                string(&mut out, &symbol);
                out.push_str(", \"offset\": ");
                out.push_str(offset.format_into(&mut digits));
            }
        }
        out.push('}');
    }
    out.push_str("}}\n");
    out
}

/// Appends `text` as a JSON string.
fn string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// The disassembly of the instruction at `pc`, which the stepped thread ran.
fn read_instruction(pc: u64, bytes: &mut [u8; 15]) -> usize {
    #[cfg(target_os = "macos")]
    {
        let word = bytes.first_chunk_mut::<4>().expect("instruction buffer");
        usize::from(mach::read_word(pc, word)) * word.len()
    }
    #[cfg(target_os = "linux")]
    {
        let local = libc::iovec {
            iov_base: bytes.as_mut_ptr().cast(),
            iov_len: bytes.len(),
        };
        let remote = libc::iovec {
            iov_base: pc as *mut libc::c_void,
            iov_len: bytes.len(),
        };
        // SAFETY: Both iovecs are live, the local buffer is writable, and the kernel checks
        // the remote mapping. JIT pages may have been unmapped since capture.
        let len = unsafe {
            libc::process_vm_readv(libc::getpid(), &raw const local, 1, &raw const remote, 1, 0)
        };
        usize::try_from(len).unwrap_or_default()
    }
}

/// The loaded image an address lies in, as `dladdr` describes it.
struct Image {
    /// Its path.
    path: String,
    /// The address's link-time address in it.
    address: u64,
    /// The nearest symbol at or below the address (mangled), and the address's offset from it.
    symbol: Option<(String, u64)>,
}

/// The image `pc` lies in; none for JIT code.
fn image(pc: u64) -> Option<Image> {
    // SAFETY: `Dl_info` is plain data; `dladdr` fills it before it is read.
    let mut info: libc::Dl_info = unsafe { mem::zeroed() };
    // SAFETY: `dladdr` only looks the address up and fills `info`.
    let found = unsafe { libc::dladdr(pc as *const libc::c_void, &raw mut info) };
    if found == 0 || info.dli_fname.is_null() {
        return None;
    }
    // SAFETY: `dladdr` returned the image's path as a C string that lives as long as the image.
    let path = unsafe { CStr::from_ptr(info.dli_fname) }
        .to_string_lossy()
        .into_owned();
    let symbol = (!info.dli_sname.is_null()).then(|| {
        // SAFETY: as for the path.
        let name = unsafe { CStr::from_ptr(info.dli_sname) }
            .to_string_lossy()
            .into_owned();
        (name, pc - info.dli_saddr.addr() as u64)
    });
    let address = pc.wrapping_sub(platform::slide(pc, &info));
    Some(Image {
        path,
        address,
        symbol,
    })
}
