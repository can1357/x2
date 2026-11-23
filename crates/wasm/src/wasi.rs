//! Minimal WASI preview1 (`wasi_snapshot_preview1`) host imports.
//!
//! [`WasiCtx`] carries the guest's command-line arguments, environment and the sinks behind
//! file descriptors 1 (stdout) and 2 (stderr); [`wasi_imports`] turns it into the eleven
//! host functions a standard `wasm32-wasip1` binary (`println!`, `std::env::args`,
//! `std::time`, `HashMap` seeding, `std::process::exit`) needs. Guest pointers that fall
//! outside linear memory make the call return [`EFAULT`] rather than trapping, as the
//! specification prescribes; `proc_exit` unwinds with [`HostTrap::ProcExit`].

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Instant, SystemTime};

use crate::runtime::memory::LinearMemory;
use crate::runtime::vmctx::{HostCallback, HostCaller, HostTrap, WasmVal};
use crate::types::{FuncType, Trap, TrapCode, ValType};

/// The import module name every WASI preview1 function lives under.
pub const WASI_MODULE: &str = "wasi_snapshot_preview1";

/// `errno::success`: no error.
pub const ESUCCESS: i32 = 0;
/// `errno::badf`: bad file descriptor.
pub const EBADF: i32 = 8;
/// `errno::fault`: a guest pointer lies outside linear memory.
pub const EFAULT: i32 = 21;
/// `errno::inval`: invalid argument.
pub const EINVAL: i32 = 28;
/// `errno::io`: the host sink failed.
pub const EIO: i32 = 29;
/// `errno::nosys`: function not supported.
pub const ENOSYS: i32 = 52;
/// `errno::spipe`: the descriptor does not support seeking.
pub const ESPIPE: i32 = 70;

/// `clockid::realtime`: wall-clock time since the Unix epoch.
const CLOCK_REALTIME: i32 = 0;
/// `clockid::monotonic`: a clock that never goes backwards.
const CLOCK_MONOTONIC: i32 = 1;

/// `filetype::character_device`, reported for the standard streams.
const FILETYPE_CHARACTER_DEVICE: u8 = 2;
/// `rights::fd_read`.
const RIGHTS_FD_READ: u64 = 1 << 1;
/// `rights::fd_write`.
const RIGHTS_FD_WRITE: u64 = 1 << 6;
/// `rights::poll_fd_readwrite`.
const RIGHTS_POLL_FD_READWRITE: u64 = 1 << 27;
/// Size of the `fdstat` struct: `fs_filetype: u8` at 0, `fs_flags: u16` at 2,
/// `fs_rights_base: u64` at 8, `fs_rights_inheriting: u64` at 16.
const FDSTAT_SIZE: usize = 24;
/// Size of a `ciovec` (`buf: u32`, `buf_len: u32`).
const IOVEC_SIZE: usize = 8;

/// A shared, growable byte buffer usable as a [`WasiCtx`] output sink, so the bytes a guest
/// writes stay readable through another clone of the inner `Rc`.
#[derive(Clone, Debug, Default)]
pub struct SharedBuf(pub Rc<RefCell<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Configuration of a WASI guest: its arguments, environment and standard output sinks.
#[derive(Clone)]
pub struct WasiCtx {
    /// Command-line arguments, program name first by convention.
    pub args: Vec<String>,
    /// Environment variables as `(key, value)` pairs, exposed to the guest as `KEY=VALUE`.
    pub env: Vec<(String, String)>,
    /// Sink behind file descriptor 1.
    pub stdout: Rc<RefCell<Box<dyn Write>>>,
    /// Sink behind file descriptor 2.
    pub stderr: Rc<RefCell<Box<dyn Write>>>,
}

impl Default for WasiCtx {
    fn default() -> Self {
        Self::new()
    }
}

impl WasiCtx {
    /// No arguments, an empty environment, and the process's real stdout and stderr.
    pub fn new() -> Self {
        Self {
            args: Vec::new(),
            env: Vec::new(),
            stdout: Rc::new(RefCell::new(Box::new(io::stdout()))),
            stderr: Rc::new(RefCell::new(Box::new(io::stderr()))),
        }
    }

    /// Like [`WasiCtx::new`], but the environment is the host process's (variables whose
    /// name or value is not valid Unicode are skipped).
    pub fn inherit() -> Self {
        let env = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect();
        Self::new().with_env(env)
    }

    /// A context whose stdout and stderr are captured into the returned buffers.
    pub fn captured() -> (Self, Rc<RefCell<Vec<u8>>>, Rc<RefCell<Vec<u8>>>) {
        let stdout = SharedBuf::default();
        let stderr = SharedBuf::default();
        let (out, err) = (Rc::clone(&stdout.0), Rc::clone(&stderr.0));
        let ctx = Self::new()
            .with_stdout(Box::new(stdout))
            .with_stderr(Box::new(stderr));
        (ctx, out, err)
    }

    /// Replaces the command-line arguments.
    pub fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    /// Replaces the environment.
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }

    /// Replaces the sink behind file descriptor 1.
    pub fn with_stdout(mut self, sink: Box<dyn Write>) -> Self {
        self.stdout = Rc::new(RefCell::new(sink));
        self
    }

    /// Replaces the sink behind file descriptor 2.
    pub fn with_stderr(mut self, sink: Box<dyn Write>) -> Self {
        self.stderr = Rc::new(RefCell::new(sink));
        self
    }
}

/// The eleven `wasi_snapshot_preview1` host functions bound to `ctx`, as
/// `(module, name, signature, callback)`. The callbacks share `ctx`'s sinks, so output
/// written through them reaches whatever [`WasiCtx::stdout`] and [`WasiCtx::stderr`] hold.
pub fn wasi_imports(ctx: &WasiCtx) -> Vec<(&'static str, &'static str, FuncType, HostCallback)> {
    use ValType::{I32, I64};

    let state = Rc::new(WasiState::new(ctx));
    let errno_sig = |params: &[ValType]| FuncType::new(params, &[I32]);
    let entry = |name: &'static str, sig: FuncType, callback: HostCallback| {
        (WASI_MODULE, name, sig, callback)
    };

    vec![
        entry(
            "args_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |s, caller, a| {
                let (argv, buf) = (ptr_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(write_string_table(memory(caller)?, argv, buf, &s.args)))
            }),
        ),
        entry(
            "args_sizes_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |s, caller, a| {
                let (count, size) = (ptr_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(write_table_sizes(memory(caller)?, count, size, &s.args)))
            }),
        ),
        entry(
            "environ_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |s, caller, a| {
                let (environ, buf) = (ptr_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(write_string_table(memory(caller)?, environ, buf, &s.environ)))
            }),
        ),
        entry(
            "environ_sizes_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |s, caller, a| {
                let (count, size) = (ptr_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(write_table_sizes(memory(caller)?, count, size, &s.environ)))
            }),
        ),
        entry(
            "clock_time_get",
            errno_sig(&[I32, I64, I32]),
            errno_callback(&state, |_, caller, a| {
                let (clock_id, time) = (i32_arg(a, 0)?, ptr_arg(a, 2)?);
                Ok(errno(clock_time_get(memory(caller)?, clock_id, time)))
            }),
        ),
        entry(
            "fd_close",
            errno_sig(&[I32]),
            errno_callback(&state, |_, _, a| Ok(fd_close(i32_arg(a, 0)?))),
        ),
        entry(
            "fd_fdstat_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |_, caller, a| {
                let (fd, stat) = (i32_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(fd_fdstat_get(memory(caller)?, fd, stat)))
            }),
        ),
        entry(
            "fd_seek",
            errno_sig(&[I32, I64, I32, I32]),
            errno_callback(&state, |_, _, a| Ok(fd_seek(i32_arg(a, 0)?))),
        ),
        entry(
            "fd_write",
            errno_sig(&[I32, I32, I32, I32]),
            errno_callback(&state, |s, caller, a| {
                let (fd, iovs) = (i32_arg(a, 0)?, ptr_arg(a, 1)?);
                let (iovs_len, nwritten) = (i32_arg(a, 2)? as u32, ptr_arg(a, 3)?);
                Ok(errno(s.fd_write(memory(caller)?, fd, iovs, iovs_len, nwritten)))
            }),
        ),
        entry("proc_exit", FuncType::new(&[I32], &[]), {
            let state = Rc::clone(&state);
            let callback: HostCallback = Box::new(
                move |_: &mut HostCaller<'_>, args: &[WasmVal], _: &mut [WasmVal]| {
                    Err(state.proc_exit(i32_arg(args, 0)?))
                },
            );
            callback
        }),
        entry(
            "random_get",
            errno_sig(&[I32, I32]),
            errno_callback(&state, |_, caller, a| {
                let (buf, len) = (ptr_arg(a, 0)?, ptr_arg(a, 1)?);
                Ok(errno(random_get(memory(caller)?, buf, len)))
            }),
        ),
    ]
}

/// The per-instance state the callbacks share: the arguments and environment pre-encoded as
/// NUL-terminated byte strings, and the output sinks.
struct WasiState {
    /// Each argument followed by `\0`.
    args: Box<[Box<[u8]>]>,
    /// Each `KEY=VALUE` followed by `\0`.
    environ: Box<[Box<[u8]>]>,
    /// Sink behind file descriptor 1.
    stdout: Rc<RefCell<Box<dyn Write>>>,
    /// Sink behind file descriptor 2.
    stderr: Rc<RefCell<Box<dyn Write>>>,
}

impl WasiState {
    fn new(ctx: &WasiCtx) -> Self {
        let nul_terminated = |parts: &[&str]| -> Box<[u8]> {
            let mut bytes = Vec::with_capacity(parts.iter().map(|p| p.len()).sum::<usize>() + 1);
            for part in parts {
                bytes.extend_from_slice(part.as_bytes());
            }
            bytes.push(0);
            bytes.into_boxed_slice()
        };
        Self {
            args: ctx.args.iter().map(|arg| nul_terminated(&[arg.as_str()])).collect(),
            environ: ctx
                .env
                .iter()
                .map(|(key, value)| nul_terminated(&[key.as_str(), "=", value.as_str()]))
                .collect(),
            stdout: Rc::clone(&ctx.stdout),
            stderr: Rc::clone(&ctx.stderr),
        }
    }

    /// `fd_write`: gathers the `iovs_len` `ciovec`s at `iovs` into the sink behind `fd`
    /// and stores the byte count at `nwritten`. Every iovec is bounds-checked before any
    /// byte reaches the sink.
    fn fd_write(
        &self,
        mem: &mut LinearMemory,
        fd: i32,
        iovs: usize,
        iovs_len: u32,
        nwritten: usize,
    ) -> Result<(), i32> {
        let sink = match fd {
            1 => &self.stdout,
            2 => &self.stderr,
            _ => return Err(EBADF),
        };
        let table_len = (iovs_len as usize).checked_mul(IOVEC_SIZE).ok_or(EINVAL)?;
        let (table, _) = mem
            .read(iovs, table_len)
            .map_err(fault)?
            .as_chunks::<IOVEC_SIZE>();
        mem.read(nwritten, 4).map_err(fault)?;
        let mut total = 0u32;
        for iov in table {
            let (buf, len) = parse_iovec(iov);
            mem.read(buf, len as usize).map_err(fault)?;
            total = total.checked_add(len).ok_or(EINVAL)?;
        }
        {
            let mut sink = sink.try_borrow_mut().map_err(|_| EIO)?;
            for iov in table {
                let (buf, len) = parse_iovec(iov);
                let bytes = mem.read(buf, len as usize).map_err(fault)?;
                sink.write_all(bytes).map_err(|_| EIO)?;
            }
            sink.flush().map_err(|_| EIO)?;
        }
        mem.write_u32(nwritten, total).map_err(fault)
    }

    /// `proc_exit`: flushes both sinks and returns the unwinding request carrying `code`.
    fn proc_exit(&self, code: i32) -> HostTrap {
        for sink in [&self.stdout, &self.stderr] {
            if let Ok(mut sink) = sink.try_borrow_mut() {
                // The guest is exiting; a failed flush has nowhere left to be reported.
                let _ = sink.flush();
            }
        }
        HostTrap::ProcExit(code as u32)
    }
}

/// Wraps an errno-returning host function body into a [`HostCallback`] that stores the
/// errno as the single `i32` result.
fn errno_callback<F>(state: &Rc<WasiState>, body: F) -> HostCallback
where
    F: Fn(&WasiState, &mut HostCaller<'_>, &[WasmVal]) -> Result<i32, HostTrap> + 'static,
{
    let state = Rc::clone(state);
    Box::new(
        move |caller: &mut HostCaller<'_>, args: &[WasmVal], results: &mut [WasmVal]| {
            let code = body(&state, caller, args)?;
            let slot = results.first_mut().ok_or_else(signature_mismatch)?;
            *slot = WasmVal::I32(code);
            Ok(())
        },
    )
}

/// The calling instance's memory 0; WASI functions that touch guest memory trap without one.
fn memory<'c>(caller: &'c mut HostCaller<'_>) -> Result<&'c mut LinearMemory, HostTrap> {
    caller.memory_mut().ok_or_else(|| {
        HostTrap::Trap(Trap::with_message(
            TrapCode::HostError,
            0,
            "WASI function called by a module without a linear memory",
        ))
    })
}

/// The `i32` argument at `idx`.
fn i32_arg(args: &[WasmVal], idx: usize) -> Result<i32, HostTrap> {
    match args.get(idx) {
        Some(WasmVal::I32(v)) => Ok(*v),
        _ => Err(signature_mismatch()),
    }
}

/// The `i32` argument at `idx`, reinterpreted as an unsigned guest address.
fn ptr_arg(args: &[WasmVal], idx: usize) -> Result<usize, HostTrap> {
    Ok(i32_arg(args, idx)? as u32 as usize)
}

/// The runtime handed a callback values that do not match its declared signature.
fn signature_mismatch() -> HostTrap {
    HostTrap::Trap(Trap::with_message(
        TrapCode::HostError,
        0,
        "WASI host function called with a mismatched signature",
    ))
}

/// Collapses an internal result into the errno the guest sees.
fn errno(result: Result<(), i32>) -> i32 {
    result.err().unwrap_or(ESUCCESS)
}

/// Maps an out-of-bounds guest memory access to `errno::fault`.
fn fault(_trap: Trap) -> i32 {
    EFAULT
}

/// Decodes a `ciovec` into `(buf, buf_len)`.
const fn parse_iovec(iov: &[u8; IOVEC_SIZE]) -> (usize, u32) {
    let [p0, p1, p2, p3, l0, l1, l2, l3] = *iov;
    (
        u32::from_le_bytes([p0, p1, p2, p3]) as usize,
        u32::from_le_bytes([l0, l1, l2, l3]),
    )
}

/// `args_sizes_get` / `environ_sizes_get`: stores the entry count at `count` and the total
/// byte size of the NUL-terminated strings at `size`.
fn write_table_sizes(
    mem: &mut LinearMemory,
    count: usize,
    size: usize,
    table: &[Box<[u8]>],
) -> Result<(), i32> {
    let bytes: usize = table.iter().map(|s| s.len()).sum();
    mem.write_u32(count, table.len() as u32).map_err(fault)?;
    mem.write_u32(size, bytes as u32).map_err(fault)
}

/// `args_get` / `environ_get`: copies the NUL-terminated strings back to back from `buf`
/// and stores each one's address in the `u32` array at `ptrs`.
fn write_string_table(
    mem: &mut LinearMemory,
    ptrs: usize,
    buf: usize,
    table: &[Box<[u8]>],
) -> Result<(), i32> {
    let mut offset = buf;
    for (i, string) in table.iter().enumerate() {
        mem.write(offset, string).map_err(fault)?;
        // The write succeeded, so `offset` lies inside a memory of at most 4 GiB.
        mem.write_u32(ptrs + i * 4, offset as u32).map_err(fault)?;
        offset += string.len();
    }
    Ok(())
}

/// The process-wide origin of `clockid::monotonic`, fixed on first use.
static MONOTONIC_ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);

/// `clock_time_get`: stores the current time of `clock_id` in nanoseconds at `time`.
fn clock_time_get(mem: &mut LinearMemory, clock_id: i32, time: usize) -> Result<(), i32> {
    let nanos = match clock_id {
        CLOCK_REALTIME => SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64),
        CLOCK_MONOTONIC => MONOTONIC_ORIGIN.elapsed().as_nanos() as u64,
        _ => return Err(EINVAL),
    };
    mem.write_u64(time, nanos).map_err(fault)
}

/// `fd_close`: the standard streams stay open; any other descriptor is unknown.
const fn fd_close(fd: i32) -> i32 {
    match fd {
        0..=2 => ESUCCESS,
        _ => EBADF,
    }
}

/// `fd_fdstat_get`: describes the standard streams as non-seekable character devices.
fn fd_fdstat_get(mem: &mut LinearMemory, fd: i32, stat: usize) -> Result<(), i32> {
    let rights = match fd {
        0 => RIGHTS_FD_READ,
        1 | 2 => RIGHTS_FD_WRITE,
        _ => return Err(EBADF),
    } | RIGHTS_POLL_FD_READWRITE;
    let mut bytes = [0u8; FDSTAT_SIZE];
    bytes[0] = FILETYPE_CHARACTER_DEVICE;
    bytes[8..16].copy_from_slice(&rights.to_le_bytes());
    mem.write(stat, &bytes).map_err(fault)
}

/// `fd_seek`: the standard streams are pipes as far as the guest is concerned.
const fn fd_seek(fd: i32) -> i32 {
    match fd {
        0..=2 => ESPIPE,
        _ => EBADF,
    }
}

/// `random_get`: fills `len` bytes at `buf` with random data.
fn random_get(mem: &mut LinearMemory, buf: usize, len: usize) -> Result<(), i32> {
    let end = buf.checked_add(len).ok_or(EFAULT)?;
    let dst = mem.as_mut_slice().get_mut(buf..end).ok_or(EFAULT)?;
    fill_random(dst);
    Ok(())
}

/// Fills `dst` from the operating system's entropy source, falling back to a generator
/// seeded from the standard library's per-process random hash keys.
fn fill_random(dst: &mut [u8]) {
    if !os_entropy(dst) {
        fallback_random(dst);
    }
}

/// Fills `dst` with `getentropy`; `false` if the system call failed.
#[cfg(any(target_vendor = "apple", all(target_os = "linux", target_env = "gnu")))]
fn os_entropy(dst: &mut [u8]) -> bool {
    // `getentropy` serves at most 256 bytes per call.
    dst.chunks_mut(256).all(|chunk| {
        // SAFETY: `chunk` is a live, exclusively borrowed buffer of exactly `chunk.len()`
        // writable bytes, and `chunk.len() <= 256` as `getentropy` requires.
        unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) == 0 }
    })
}

/// No `getentropy` on this target; always defers to the fallback generator.
#[cfg(not(any(target_vendor = "apple", all(target_os = "linux", target_env = "gnu"))))]
const fn os_entropy(_dst: &mut [u8]) -> bool {
    false
}

/// `SplitMix64` seeded from a fresh `RandomState`, whose keys the standard library draws
/// from the operating system.
fn fallback_random(dst: &mut [u8]) {
    use std::hash::{BuildHasher, RandomState};

    let mut state = RandomState::new().hash_one((dst.as_ptr() as usize, dst.len()));
    for chunk in dst.chunks_mut(8) {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        chunk.copy_from_slice(&z.to_le_bytes()[..chunk.len()]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_memory() -> LinearMemory {
        LinearMemory::new(1, None).unwrap()
    }

    fn state_with(ctx: &WasiCtx) -> WasiState {
        WasiState::new(ctx)
    }

    fn read_u64(mem: &LinearMemory, offset: usize) -> u64 {
        u64::from_le_bytes(mem.read(offset, 8).unwrap().try_into().unwrap())
    }

    fn write_iovec(mem: &mut LinearMemory, at: usize, buf: u32, len: u32) {
        mem.write_u32(at, buf).unwrap();
        mem.write_u32(at + 4, len).unwrap();
    }

    /// The `i`-th NUL-terminated string of a pointer table written by `*_get`.
    fn table_string(mem: &LinearMemory, ptrs: usize, i: usize) -> Vec<u8> {
        let start = mem.read_u32(ptrs + i * 4).unwrap() as usize;
        let tail = &mem.as_slice()[start..];
        tail[..tail.iter().position(|&b| b == 0).unwrap()].to_vec()
    }

    #[test]
    fn imports_cover_preview1_core_with_signatures() {
        use ValType::{I32, I64};

        let (ctx, _, _) = WasiCtx::captured();
        let imports = wasi_imports(&ctx);
        let sigs: Vec<(&str, FuncType)> = imports
            .iter()
            .map(|(module, name, sig, _)| {
                assert_eq!(*module, WASI_MODULE);
                (*name, sig.clone())
            })
            .collect();
        let errno = |params: &[ValType]| FuncType::new(params, &[I32]);
        assert_eq!(
            sigs,
            vec![
                ("args_get", errno(&[I32, I32])),
                ("args_sizes_get", errno(&[I32, I32])),
                ("environ_get", errno(&[I32, I32])),
                ("environ_sizes_get", errno(&[I32, I32])),
                ("clock_time_get", errno(&[I32, I64, I32])),
                ("fd_close", errno(&[I32])),
                ("fd_fdstat_get", errno(&[I32, I32])),
                ("fd_seek", errno(&[I32, I64, I32, I32])),
                ("fd_write", errno(&[I32, I32, I32, I32])),
                ("proc_exit", FuncType::new(&[I32], &[])),
                ("random_get", errno(&[I32, I32])),
            ]
        );
    }

    #[test]
    fn fd_write_gathers_iovecs_into_stdout_and_stderr() {
        let (ctx, out, err) = WasiCtx::captured();
        let state = state_with(&ctx);
        let mut mem = new_memory();
        mem.write(100, b"hello ").unwrap();
        mem.write(200, b"from wasi\n").unwrap();
        write_iovec(&mut mem, 16, 100, 6);
        write_iovec(&mut mem, 24, 200, 10);

        assert_eq!(state.fd_write(&mut mem, 1, 16, 2, 8), Ok(()));
        assert_eq!(mem.read_u32(8).unwrap(), 16);
        assert_eq!(out.borrow().as_slice(), b"hello from wasi\n");

        assert_eq!(state.fd_write(&mut mem, 2, 24, 1, 8), Ok(()));
        assert_eq!(mem.read_u32(8).unwrap(), 10);
        assert_eq!(err.borrow().as_slice(), b"from wasi\n");
        assert_eq!(out.borrow().len(), 16);
    }

    fn call(
        callback: &HostCallback,
        mem: Option<&mut LinearMemory>,
        args: &[WasmVal],
    ) -> Result<i32, HostTrap> {
        let mut caller = HostCaller::new(mem, std::ptr::null_mut());
        let mut results = [WasmVal::I32(-1)];
        callback(&mut caller, args, &mut results)?;
        match results {
            [WasmVal::I32(code)] => Ok(code),
            other => panic!("unexpected results {other:?}"),
        }
    }

    fn import<'a>(
        imports: &'a [(&str, &str, FuncType, HostCallback)],
        name: &str,
    ) -> &'a HostCallback {
        &imports.iter().find(|entry| entry.1 == name).unwrap().3
    }

    #[test]
    fn callbacks_run_against_the_caller_memory() {
        use WasmVal::{I32, I64};

        let (ctx, out, _) = WasiCtx::captured();
        let ctx = ctx.with_args(vec!["prog".into(), "arg".into()]);
        let imports = wasi_imports(&ctx);
        let mut mem = new_memory();
        mem.write(100, b"hi\n").unwrap();
        write_iovec(&mut mem, 16, 100, 3);

        let fd_write = import(&imports, "fd_write");
        let args = [I32(1), I32(16), I32(1), I32(8)];
        assert_eq!(call(fd_write, Some(&mut mem), &args), Ok(ESUCCESS));
        assert_eq!(out.borrow().as_slice(), b"hi\n");
        assert_eq!(mem.read_u32(8).unwrap(), 3);
        let args = [I32(9), I32(16), I32(1), I32(8)];
        assert_eq!(call(fd_write, Some(&mut mem), &args), Ok(EBADF));

        let sizes = import(&imports, "args_sizes_get");
        assert_eq!(call(sizes, Some(&mut mem), &[I32(0), I32(4)]), Ok(ESUCCESS));
        assert_eq!((mem.read_u32(0).unwrap(), mem.read_u32(4).unwrap()), (2, 9));
        assert_eq!(call(sizes, Some(&mut mem), &[I32(-4), I32(4)]), Ok(EFAULT));

        let seek = import(&imports, "fd_seek");
        assert_eq!(call(seek, None, &[I32(1), I64(0), I32(0), I32(0)]), Ok(ESPIPE));
        assert_eq!(call(import(&imports, "fd_close"), None, &[I32(1)]), Ok(ESUCCESS));

        let clock = import(&imports, "clock_time_get");
        let args = [I32(1), I64(1), I32(24)];
        assert_eq!(call(clock, Some(&mut mem), &args), Ok(ESUCCESS));

        // Memory-touching functions trap when the caller has no memory.
        assert!(matches!(
            call(clock, None, &args),
            Err(HostTrap::Trap(Trap { code: TrapCode::HostError, .. }))
        ));
        // Wrongly typed arguments are reported, not misread.
        assert!(matches!(
            call(seek, None, &[I64(1)]),
            Err(HostTrap::Trap(Trap { code: TrapCode::HostError, .. }))
        ));
    }

    #[test]
    fn proc_exit_callback_unwinds() {
        let (ctx, _, _) = WasiCtx::captured();
        let imports = wasi_imports(&ctx);
        let proc_exit = import(&imports, "proc_exit");
        let mut caller = HostCaller::new(None, std::ptr::null_mut());
        let result = proc_exit(&mut caller, &[WasmVal::I32(42)], &mut []);
        assert!(matches!(result, Err(HostTrap::ProcExit(42))));
    }

    #[test]
    fn fd_write_rejects_bad_fds_and_out_of_bounds_iovecs() {
        let (ctx, out, _) = WasiCtx::captured();
        let state = state_with(&ctx);
        let mut mem = new_memory();
        mem.write(100, b"ok").unwrap();
        write_iovec(&mut mem, 16, 100, 2);
        write_iovec(&mut mem, 24, 65_530, 100);

        assert_eq!(state.fd_write(&mut mem, 3, 16, 1, 8), Err(EBADF));
        assert_eq!(state.fd_write(&mut mem, -1, 16, 1, 8), Err(EBADF));
        // The second iovec runs past the end of memory: nothing may be written.
        assert_eq!(state.fd_write(&mut mem, 1, 16, 2, 8), Err(EFAULT));
        assert_eq!(state.fd_write(&mut mem, 1, 65_532, 2, 8), Err(EFAULT));
        assert_eq!(state.fd_write(&mut mem, 1, 16, 1, 65_534), Err(EFAULT));
        assert!(out.borrow().is_empty());
        assert_eq!(errno(state.fd_write(&mut mem, 1, 16, 0, 8)), ESUCCESS);
        assert_eq!(mem.read_u32(8).unwrap(), 0);
    }

    #[test]
    fn proc_exit_requests_unwinding_with_the_exit_code() {
        let (ctx, _, _) = WasiCtx::captured();
        let state = state_with(&ctx);
        assert!(matches!(state.proc_exit(42), HostTrap::ProcExit(42)));
        assert!(matches!(state.proc_exit(-1), HostTrap::ProcExit(u32::MAX)));
    }

    #[test]
    fn args_sizes_and_strings() {
        let args = vec!["prog.wasm".into(), "a1".into(), "ünï".into()];
        let ctx = WasiCtx::new().with_args(args);
        let state = state_with(&ctx);
        let mut mem = new_memory();

        assert_eq!(write_table_sizes(&mut mem, 0, 4, &state.args), Ok(()));
        assert_eq!(mem.read_u32(0).unwrap(), 3);
        assert_eq!(mem.read_u32(4).unwrap(), 10 + 3 + 6);

        assert_eq!(write_string_table(&mut mem, 64, 1024, &state.args), Ok(()));
        assert_eq!(mem.read_u32(64).unwrap(), 1024);
        assert_eq!(table_string(&mem, 64, 0), b"prog.wasm");
        assert_eq!(table_string(&mem, 64, 1), b"a1");
        assert_eq!(table_string(&mem, 64, 2), "ünï".as_bytes());
        assert_eq!(mem.read(1024, 19).unwrap(), "prog.wasm\0a1\0ünï\0".as_bytes());

        assert_eq!(write_table_sizes(&mut mem, 65_534, 0, &state.args), Err(EFAULT));
        assert_eq!(write_string_table(&mut mem, 64, 65_530, &state.args), Err(EFAULT));
    }

    #[test]
    fn environ_sizes_and_strings() {
        let ctx = WasiCtx::new().with_env(vec![
            ("HOME".into(), "/root".into()),
            ("EMPTY".into(), String::new()),
        ]);
        let state = state_with(&ctx);
        let mut mem = new_memory();

        assert_eq!(write_table_sizes(&mut mem, 0, 4, &state.environ), Ok(()));
        assert_eq!(mem.read_u32(0).unwrap(), 2);
        assert_eq!(mem.read_u32(4).unwrap(), 11 + 7);

        assert_eq!(write_string_table(&mut mem, 32, 512, &state.environ), Ok(()));
        assert_eq!(table_string(&mem, 32, 0), b"HOME=/root");
        assert_eq!(table_string(&mem, 32, 1), b"EMPTY=");
        assert_eq!(mem.read_u32(36).unwrap(), 512 + 11);
    }

    #[test]
    fn empty_args_and_environ() {
        let state = state_with(&WasiCtx::new());
        let mut mem = new_memory();
        mem.write_u32(0, 7).unwrap();
        mem.write_u32(4, 7).unwrap();
        assert_eq!(write_table_sizes(&mut mem, 0, 4, &state.args), Ok(()));
        assert_eq!((mem.read_u32(0).unwrap(), mem.read_u32(4).unwrap()), (0, 0));
        assert_eq!(write_string_table(&mut mem, 0, 8, &state.environ), Ok(()));
    }

    #[test]
    fn clock_time_get_realtime_and_monotonic() {
        let mut mem = new_memory();
        let before = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        assert_eq!(clock_time_get(&mut mem, CLOCK_REALTIME, 8), Ok(()));
        let realtime = read_u64(&mem, 8);
        assert!(realtime >= before);
        assert!(realtime - before < 60_000_000_000);

        assert_eq!(clock_time_get(&mut mem, CLOCK_MONOTONIC, 16), Ok(()));
        let first = read_u64(&mem, 16);
        assert_eq!(clock_time_get(&mut mem, CLOCK_MONOTONIC, 16), Ok(()));
        assert!(read_u64(&mem, 16) >= first);

        assert_eq!(clock_time_get(&mut mem, 2, 16), Err(EINVAL));
        assert_eq!(clock_time_get(&mut mem, -1, 16), Err(EINVAL));
        assert_eq!(clock_time_get(&mut mem, CLOCK_REALTIME, 65_532), Err(EFAULT));
    }

    #[test]
    fn fd_fdstat_get_describes_standard_streams() {
        let mut mem = new_memory();
        mem.write(40, &[0xAA; FDSTAT_SIZE]).unwrap();
        assert_eq!(fd_fdstat_get(&mut mem, 1, 40), Ok(()));
        let stat = mem.read(40, FDSTAT_SIZE).unwrap();
        assert_eq!(stat[0], FILETYPE_CHARACTER_DEVICE);
        assert_eq!(&stat[1..8], &[0; 7]);
        let rights = read_u64(&mem, 48);
        assert_eq!(rights, RIGHTS_FD_WRITE | RIGHTS_POLL_FD_READWRITE);
        assert_eq!(read_u64(&mem, 56), 0);

        assert_eq!(fd_fdstat_get(&mut mem, 0, 40), Ok(()));
        assert_eq!(read_u64(&mem, 48) & RIGHTS_FD_READ, RIGHTS_FD_READ);
        assert_eq!(fd_fdstat_get(&mut mem, 3, 40), Err(EBADF));
        assert_eq!(fd_fdstat_get(&mut mem, 2, 65_520), Err(EFAULT));
    }

    #[test]
    fn fd_close_and_fd_seek_on_standard_streams() {
        assert_eq!(fd_close(0), ESUCCESS);
        assert_eq!(fd_close(2), ESUCCESS);
        assert_eq!(fd_close(3), EBADF);
        assert_eq!(fd_close(-1), EBADF);
        assert_eq!(fd_seek(1), ESPIPE);
        assert_eq!(fd_seek(7), EBADF);
        assert_eq!(fd_seek(-5), EBADF);
    }

    #[test]
    fn random_get_fills_the_requested_range_only() {
        let mut mem = new_memory();
        assert_eq!(random_get(&mut mem, 1000, 600), Ok(()));
        let filled = mem.read(1000, 600).unwrap();
        // 600 random bytes being all zero has probability 2^-4800.
        assert!(filled.iter().any(|&b| b != 0));
        assert!(mem.read(990, 10).unwrap().iter().all(|&b| b == 0));
        assert!(mem.read(1600, 10).unwrap().iter().all(|&b| b == 0));

        assert_eq!(random_get(&mut mem, 65_536, 0), Ok(()));
        assert_eq!(random_get(&mut mem, 65_530, 7), Err(EFAULT));
    }

    #[test]
    fn fallback_random_covers_odd_lengths() {
        let mut buf = [0u8; 37];
        fallback_random(&mut buf);
        assert!(buf.iter().any(|&b| b != 0));
        let mut other = [0u8; 37];
        fallback_random(&mut other);
        assert_ne!(buf, other);
    }

    #[test]
    fn inherit_and_builders() {
        let ctx = WasiCtx::inherit().with_args(vec!["x".into()]);
        assert_eq!(ctx.args, ["x"]);
        if let Ok(path) = std::env::var("PATH") {
            assert!(ctx.env.iter().any(|(k, v)| k == "PATH" && *v == path));
        }
        let ctx = WasiCtx::default();
        assert!(ctx.args.is_empty() && ctx.env.is_empty());
    }
}
