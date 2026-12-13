//! A subinterpreter's private working directory and environment as the OS and C code see
//! them (ADRs 0207, 0208).
//!
//! An interpreter with a private working directory holds it open ([`PrivateCwd`]). Every OS
//! thread that runs such an interpreter has it as its own per-thread working directory
//! (`unshare(CLONE_FS)` + `fchdir` on Linux, `pthread_fchdir_np` on macOS): relative paths
//! resolve against it in x2's natives, in C extensions and the libraries they call, with or
//! without the GIL, and child processes inherit it. The process working directory does not
//! change. [`activate`] keeps this after every GIL take (`VmThread::activate_thread`), which
//! covers entering and leaving an interpreter, threads started in it, `PyGILState_Ensure`
//! and every take after a release. Each change of an interpreter's directory gets a new
//! generation; its other threads move to it at their next GIL take.
//!
//! An interpreter with a private environment holds it as a [`PrivateEnv`]: the interpreter's
//! C-level environment. x2's natives read it (`os.environ` when `posix` initializes, child
//! processes, `PATH` searches), and so do C extensions: `capi` points their import slots for
//! the C library's environment functions to the wrappers of [`c_functions`], which use the
//! private environment of the interpreter the calling thread last took the GIL of.

use core::cell::{Cell, RefCell};
use core::ffi::{CStr, c_char, c_int};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

/// A generation no directory has: the next [`activate`] changes the thread's directory.
const UNSYNCED: u64 = u64::MAX;

/// Generations of private directories (and on Linux of the process directory x2 changed),
/// never reused, so a thread never mistakes a freed interpreter's directory for a new one.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Generation of the directory this OS thread is in; 0 for the process directory it
    /// started in.
    static SYNCED: Cell<u64> = const { Cell::new(0) };
    /// The private environment of the interpreter this OS thread last took the GIL of.
    static ENV: RefCell<Option<Arc<PrivateEnv>>> = const { RefCell::new(None) };
}

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// Counts the changes x2 made to the process working directory ([`change_process_cwd`]), so
/// a cached process directory (node's `process.cwd()`) knows when to read it again.
static PROCESS_CWD_CHANGES: AtomicU64 = AtomicU64::new(0);

/// How many times x2 has changed the process working directory: a cache of the directory
/// (`process.cwd()`, `path.resolve`) stays valid while this number does. A child process's
/// own directory (`spawn`'s `cwd`) and an interpreter's private one do not count; a C
/// extension calling `chdir` itself is not seen, as Node's cache does not see a native
/// addon's.
pub fn process_cwd_changes() -> u64 {
    PROCESS_CWD_CHANGES.load(Ordering::Acquire)
}

/// A directory held open to serve as a working directory.
#[derive(Debug)]
pub struct Directory(OwnedFd);

impl Directory {
    /// Opens directory `path`, relative to the calling thread's working directory.
    ///
    /// # Errors
    /// `open`'s error, `ENOTDIR` included.
    pub fn open(path: &CStr) -> io::Result<Self> {
        // Opened for search only where the system can, so a directory without read
        // permission works as it does for `chdir`.
        #[cfg(target_os = "linux")]
        let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
        #[cfg(target_os = "macos")]
        let flags = libc::O_SEARCH | libc::O_CLOEXEC;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // SAFETY: `path` is NUL-terminated.
        let fd = unsafe { libc::open(path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `open` returned a descriptor nothing else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// A duplicate of descriptor `fd` (`os.fchdir`); whether it is a directory is checked
    /// when a thread enters it.
    ///
    /// # Errors
    /// `fcntl`'s error (`EBADF`).
    pub fn duplicate(fd: RawFd) -> io::Result<Self> {
        // SAFETY: `fcntl` validates the descriptor.
        let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fcntl` returned a descriptor nothing else owns.
        Ok(Self(unsafe { OwnedFd::from_raw_fd(copy) }))
    }

    /// The process working directory, from any thread.
    ///
    /// # Errors
    /// `open`'s error.
    pub fn process() -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        if UNSHARED.with(Cell::get) {
            let process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(dir) = process.as_ref() {
                return Self::duplicate(dir.0.as_raw_fd());
            }
        }
        #[cfg(target_os = "macos")]
        if SYNCED.with(Cell::get) != 0 {
            let own = Self::open(c".")?;
            // SAFETY: -1 returns the calling thread to the process directory.
            unsafe { pthread_fchdir_np(-1) };
            let process = Self::open(c".");
            // SAFETY: `own` is an open directory descriptor.
            unsafe { pthread_fchdir_np(own.0.as_raw_fd()) };
            return process;
        }
        Self::open(c".")
    }
}

/// An interpreter's private working directory.
#[derive(Debug)]
pub(crate) struct PrivateCwd {
    /// Its path, as `getcwd` reported it when the interpreter entered it (`os.getcwd`).
    pub(crate) path: Box<[u8]>,
    dir: Directory,
    generation: u64,
}

/// Makes `dir` the calling thread's directory and the one `slot` holds, under a new
/// generation the interpreter's other threads move to at their next GIL take. On failure
/// `slot` is unchanged and the thread is back in it.
///
/// # Errors
/// `EACCES` or `ENOTDIR` from entering `dir`; on Linux, `unshare`'s error; `getcwd`'s error.
pub(crate) fn install(slot: &mut Option<PrivateCwd>, dir: Directory) -> io::Result<()> {
    match enter(&dir).and_then(|()| getcwd()) {
        Ok(path) => {
            let generation = next_generation();
            *slot = Some(PrivateCwd {
                path: path.into_boxed_slice(),
                dir,
                generation,
            });
            SYNCED.with(|synced| synced.set(generation));
            Ok(())
        }
        Err(error) => {
            SYNCED.with(|synced| synced.set(UNSYNCED));
            sync_cwd(slot.as_ref());
            Err(error)
        }
    }
}

/// Brings the calling thread's working directory and C environment to those of the
/// interpreter whose GIL it just took.
#[inline]
pub(crate) fn activate(cwd: Option<&PrivateCwd>, env: Option<&Arc<PrivateEnv>>) {
    sync_cwd(cwd);
    let _ = ENV.try_with(|slot| {
        let same = match (&*slot.borrow(), env) {
            (Some(held), Some(env)) => Arc::ptr_eq(held, env),
            (held, env) => held.is_none() && env.is_none(),
        };
        if !same {
            *slot.borrow_mut() = env.cloned();
        }
    });
}

#[inline]
fn sync_cwd(cwd: Option<&PrivateCwd>) {
    let wanted = cwd.map_or_else(process_generation, |cwd| cwd.generation);
    if SYNCED.try_with(Cell::get).is_ok_and(|synced| synced != wanted) {
        change(cwd, wanted);
    }
}

/// Moves the calling thread to `cwd` (the process directory for `None`). A directory it
/// cannot enter (its permissions changed since) leaves it in the process directory.
#[cold]
fn change(cwd: Option<&PrivateCwd>, wanted: u64) {
    let _ = match cwd {
        Some(cwd) => enter(&cwd.dir),
        None => leave(),
    };
    SYNCED.with(|synced| synced.set(wanted));
}

/// Whether a thread x2 starts begins in its starter's own directory state rather than the
/// process's ([`inherited`], [`start_thread`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Inherited {
    /// The starter had left the process's directory state.
    #[cfg(target_os = "linux")]
    unshared: bool,
}

/// What a thread the calling thread starts inherits: on Linux a new thread shares the
/// directory state of the thread that created it, which is the creator's own after
/// `unshare`. On macOS a new thread starts in the process directory.
pub(crate) fn inherited() -> Inherited {
    Inherited {
        #[cfg(target_os = "linux")]
        unshared: UNSHARED.with(Cell::get),
    }
}

/// Runs first on a thread x2 started, before it takes a GIL: a thread that shares its
/// starter's own directory state takes a copy, so the starter's moves no longer move it, and
/// moves to its interpreter's directory at its first GIL take.
pub(crate) fn start_thread(inherited: Inherited) {
    #[cfg(target_os = "linux")]
    if inherited.unshared {
        // SAFETY: gives the calling thread its own copy of the filesystem state it shares.
        if unsafe { libc::unshare(libc::CLONE_FS) } == 0 {
            UNSHARED.with(|unshared| unshared.set(true));
        }
        SYNCED.with(|synced| synced.set(UNSYNCED));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = inherited;
}

/// Runs `chdir`, x2's change of the process working directory (`os.chdir` in an interpreter
/// without a private one).
///
/// On Linux it records the change for threads that left the process's directory state: they
/// adopt it at their next GIL take, and so do the threads still sharing that state when the
/// change came from one that left it. Elsewhere the process directory stays shared and
/// `chdir` runs alone.
pub fn change_process_cwd(chdir: impl FnOnce() -> c_int) -> c_int {
    #[cfg(target_os = "linux")]
    {
        let mut process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
        let result = chdir();
        // Counted before the call returns, so no reader that sees its effect can keep
        // using an older directory.
        PROCESS_CWD_CHANGES.fetch_add(1, Ordering::AcqRel);
        if result == 0
            && let Some(current) = process.as_mut()
        {
            if let Ok(dir) = Directory::open(c".") {
                *current = dir;
            }
            let generation = next_generation();
            PROCESS_GENERATION.store(generation, Ordering::Release);
            if UNSHARED.with(Cell::get) {
                SHARED_GENERATION.store(generation, Ordering::Release);
            }
            SYNCED.with(|synced| synced.set(process_generation()));
        }
        result
    }
    #[cfg(not(target_os = "linux"))]
    {
        let result = chdir();
        PROCESS_CWD_CHANGES.fetch_add(1, Ordering::AcqRel);
        result
    }
}

/// The calling thread's working directory (`getcwd`).
fn getcwd() -> io::Result<Vec<u8>> {
    let mut buffer = vec![0_u8; 1024];
    loop {
        // SAFETY: the buffer is writable for its whole length.
        let result = unsafe { libc::getcwd(buffer.as_mut_ptr().cast(), buffer.len()) };
        if !result.is_null() {
            let length = buffer.iter().position(|&byte| byte == 0).unwrap_or(buffer.len());
            buffer.truncate(length);
            return Ok(buffer);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ERANGE) {
            return Err(error);
        }
        buffer.resize(buffer.len() * 2, 0);
    }
}

fn check(result: c_int) -> io::Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// Sets the calling thread's own working directory to `fd`; -1 returns it to the
    /// process's. Exported by `libsystem_pthread`; the SDK headers do not declare it.
    fn pthread_fchdir_np(fd: c_int) -> c_int;
}

/// Makes `dir` the calling thread's own working directory; on failure the thread is in the
/// process directory.
#[cfg(target_os = "macos")]
fn enter(dir: &Directory) -> io::Result<()> {
    // SAFETY: `dir` holds an open descriptor.
    let entered = check(unsafe { pthread_fchdir_np(dir.0.as_raw_fd()) });
    if entered.is_err() {
        let _ = leave();
    }
    entered
}

#[cfg(target_os = "macos")]
fn leave() -> io::Result<()> {
    // SAFETY: -1 returns the calling thread to the process directory.
    check(unsafe { pthread_fchdir_np(-1) })
}

#[cfg(target_os = "macos")]
const fn process_generation() -> u64 {
    0
}

/// The process directory, for threads that left the process's directory state; taken when
/// the first thread leaves it. Also serializes x2's changes of the process directory with
/// the threads moving back to it.
#[cfg(target_os = "linux")]
static PROCESS: Mutex<Option<Directory>> = Mutex::new(None);

/// Generation of [`PROCESS`] for threads that left the process's directory state.
#[cfg(target_os = "linux")]
static PROCESS_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Generation of the process directory for threads that still share the process's directory
/// state: it moves only when a thread that left it changes the process directory.
#[cfg(target_os = "linux")]
static SHARED_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
thread_local! {
    /// This thread left the process's directory state (`unshare(CLONE_FS)`); it never rejoins.
    static UNSHARED: Cell<bool> = const { Cell::new(false) };
}

/// Makes `dir` the calling thread's own working directory; on failure the thread is in the
/// process directory.
#[cfg(target_os = "linux")]
fn enter(dir: &Directory) -> io::Result<()> {
    if !UNSHARED.with(Cell::get) {
        {
            let mut process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
            if process.is_none() {
                // This thread still shares the process directory.
                *process = Some(Directory::open(c".")?);
                PROCESS_GENERATION.store(next_generation(), Ordering::Release);
            }
        }
        // SAFETY: gives the calling thread its own copy of the working directory, root and
        // umask; allowed in a multithreaded process.
        check(unsafe { libc::unshare(libc::CLONE_FS) })?;
        UNSHARED.with(|unshared| unshared.set(true));
    }
    // SAFETY: `dir` holds an open descriptor; the thread's directory state is its own.
    let entered = check(unsafe { libc::fchdir(dir.0.as_raw_fd()) });
    if entered.is_err() {
        let _ = leave();
    }
    entered
}

#[cfg(target_os = "linux")]
fn leave() -> io::Result<()> {
    let process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    match process.as_ref() {
        // SAFETY: an open directory descriptor; a thread still sharing the process's state
        // moves the process directory to where x2 last put it.
        Some(dir) => check(unsafe { libc::fchdir(dir.0.as_raw_fd()) }),
        None => Ok(()),
    }
}

#[cfg(target_os = "linux")]
fn process_generation() -> u64 {
    if UNSHARED.try_with(Cell::get).unwrap_or(false) {
        PROCESS_GENERATION.load(Ordering::Acquire)
    } else {
        SHARED_GENERATION.load(Ordering::Acquire)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn enter(_: &Directory) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn leave() -> io::Result<()> {
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const fn process_generation() -> u64 {
    0
}

/// An interpreter's private environment: its C-level `environ`, one `NAME=VALUE\0` entry per
/// variable in insertion order. A value [`getenv`] returned stays valid until its variable
/// changes.
#[derive(Debug, Default)]
pub struct PrivateEnv {
    entries: Mutex<Vec<Box<[u8]>>>,
}

impl PrivateEnv {
    /// An environment of `variables` (names without `=`, neither part with a NUL).
    pub fn new(variables: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) -> Self {
        let env = Self::default();
        for (name, value) in variables {
            env.set(&name, &value);
        }
        env
    }

    /// A copy of the process environment.
    pub fn from_process() -> Self {
        use std::os::unix::ffi::OsStrExt;
        Self::new(
            std::env::vars_os()
                .map(|(name, value)| (name.as_bytes().to_vec(), value.as_bytes().to_vec())),
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Box<[u8]>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value of `name`.
    pub fn get(&self, name: &[u8]) -> Option<Vec<u8>> {
        let entries = self.lock();
        let entry = entries.iter().find(|entry| name_of(entry) == name)?;
        Some(value_of(entry).to_vec())
    }

    /// Sets `name` to `value`.
    pub fn set(&self, name: &[u8], value: &[u8]) {
        let mut entries = self.lock();
        set_entry(&mut entries, name, value, true);
    }

    /// Removes `name`.
    pub fn remove(&self, name: &[u8]) {
        self.lock().retain(|entry| name_of(entry) != name);
    }

    /// Removes every variable.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// Replaces every variable with those of `other`.
    pub fn replace(&self, other: Self) {
        let replacement = other
            .entries
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        *self.lock() = replacement;
    }

    /// The variables as `(name, value)` pairs.
    pub fn variables(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.lock()
            .iter()
            .map(|entry| (name_of(entry).to_vec(), value_of(entry).to_vec()))
            .collect()
    }

    /// The variables as `NAME=VALUE` strings, for a child process.
    pub fn entries(&self) -> Vec<CString> {
        self.lock()
            .iter()
            .map(|entry| {
                CStr::from_bytes_with_nul(entry)
                    .expect("one NUL, at the end")
                    .to_owned()
            })
            .collect()
    }

    /// The value of `name` as a C string, valid until `name` changes.
    fn c_value(&self, name: &[u8]) -> *mut c_char {
        let entries = self.lock();
        entries
            .iter()
            .find(|entry| name_of(entry) == name)
            .map_or(core::ptr::null_mut(), |entry| {
                entry[name_of(entry).len() + 1..].as_ptr().cast_mut().cast()
            })
    }
}

/// The name of entry `NAME=VALUE\0`.
fn name_of(entry: &[u8]) -> &[u8] {
    let end = entry.iter().position(|&byte| byte == b'=').unwrap_or(0);
    &entry[..end]
}

/// The value of entry `NAME=VALUE\0`, without its NUL.
fn value_of(entry: &[u8]) -> &[u8] {
    &entry[name_of(entry).len() + 1..entry.len() - 1]
}

fn set_entry(entries: &mut Vec<Box<[u8]>>, name: &[u8], value: &[u8], overwrite: bool) {
    let mut entry = Vec::with_capacity(name.len() + value.len() + 2);
    entry.extend_from_slice(name);
    entry.push(b'=');
    entry.extend_from_slice(value);
    entry.push(0);
    match entries.iter_mut().find(|existing| name_of(existing) == name) {
        Some(existing) if overwrite => *existing = entry.into_boxed_slice(),
        Some(_) => {}
        None => entries.push(entry.into_boxed_slice()),
    }
}

/// The C library's environment functions that C extensions' import slots are pointed away
/// from, each with x2's replacement.
pub fn c_functions() -> Vec<(&'static CStr, usize)> {
    let common = [
        (c"getenv", (getenv as *const ()).addr()),
        (c"setenv", (setenv as *const ()).addr()),
        (c"unsetenv", (unsetenv as *const ()).addr()),
        (c"putenv", (putenv as *const ()).addr()),
    ];
    #[cfg(target_os = "linux")]
    let linux = [
        (c"secure_getenv", (secure_getenv as *const ()).addr()),
        (c"clearenv", (clearenv as *const ()).addr()),
    ];
    #[cfg(not(target_os = "linux"))]
    let linux = [];
    common.into_iter().chain(linux).collect()
}

/// The private environment of the interpreter the calling thread runs, if it has one.
fn current_env() -> Option<Arc<PrivateEnv>> {
    ENV.try_with(|slot| slot.borrow().clone()).ok().flatten()
}

/// A valid variable name for `setenv`/`unsetenv`: non-null, non-empty, without `=`.
///
/// # Safety
/// `name` is null or NUL-terminated.
unsafe fn valid_name<'a>(name: *const c_char) -> Option<&'a [u8]> {
    if name.is_null() {
        return None;
    }
    // SAFETY: caller contract.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    (!name.is_empty() && !name.contains(&b'=')).then_some(name)
}

fn set_errno(code: c_int) {
    #[cfg(target_vendor = "apple")]
    // SAFETY: `__error` returns this thread's errno slot.
    unsafe {
        *libc::__error() = code;
    };
    #[cfg(not(target_vendor = "apple"))]
    // SAFETY: `__errno_location` returns this thread's errno slot.
    unsafe {
        *libc::__errno_location() = code;
    };
}

/// `getenv` for C extensions.
unsafe extern "C" fn getenv(name: *const c_char) -> *mut c_char {
    match current_env() {
        // SAFETY: C passes a NUL-terminated name.
        Some(env) if !name.is_null() => env.c_value(unsafe { CStr::from_ptr(name) }.to_bytes()),
        Some(_) => core::ptr::null_mut(),
        // SAFETY: forwarded C call.
        None => unsafe { libc::getenv(name) },
    }
}

/// `setenv` for C extensions.
unsafe extern "C" fn setenv(name: *const c_char, value: *const c_char, overwrite: c_int) -> c_int {
    let Some(env) = current_env() else {
        // SAFETY: forwarded C call.
        return unsafe { libc::setenv(name, value, overwrite) };
    };
    // SAFETY: C passes a null or NUL-terminated name.
    let (Some(name), false) = (unsafe { valid_name(name) }, value.is_null()) else {
        set_errno(libc::EINVAL);
        return -1;
    };
    // SAFETY: C passes a NUL-terminated value.
    let value = unsafe { CStr::from_ptr(value) }.to_bytes();
    set_entry(&mut env.lock(), name, value, overwrite != 0);
    0
}

/// `unsetenv` for C extensions.
unsafe extern "C" fn unsetenv(name: *const c_char) -> c_int {
    let Some(env) = current_env() else {
        // SAFETY: forwarded C call.
        return unsafe { libc::unsetenv(name) };
    };
    // SAFETY: C passes a null or NUL-terminated name.
    let Some(name) = (unsafe { valid_name(name) }) else {
        set_errno(libc::EINVAL);
        return -1;
    };
    env.remove(name);
    0
}

/// `putenv` for C extensions: the private environment keeps a copy of `string`, so later
/// writes to `string` do not change it. Without `=`, glibc's `putenv` removes the variable
/// and the others fail with `EINVAL`.
unsafe extern "C" fn putenv(string: *mut c_char) -> c_int {
    let Some(env) = current_env() else {
        // SAFETY: forwarded C call.
        return unsafe { libc::putenv(string) };
    };
    if string.is_null() {
        set_errno(libc::EINVAL);
        return -1;
    }
    // SAFETY: C passes a NUL-terminated string.
    let text = unsafe { CStr::from_ptr(string) }.to_bytes();
    match text.iter().position(|&byte| byte == b'=') {
        Some(0) => {
            set_errno(libc::EINVAL);
            -1
        }
        Some(split) => {
            env.set(&text[..split], &text[split + 1..]);
            0
        }
        None if cfg!(target_os = "linux") && !text.is_empty() => {
            env.remove(text);
            0
        }
        None => {
            set_errno(libc::EINVAL);
            -1
        }
    }
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    /// The C library's `secure_getenv` (glibc 2.17, musl), which the `libc` crate does not
    /// declare.
    #[link_name = "secure_getenv"]
    fn libc_secure_getenv(name: *const c_char) -> *mut c_char;
}

/// `secure_getenv` for C extensions.
#[cfg(target_os = "linux")]
unsafe extern "C" fn secure_getenv(name: *const c_char) -> *mut c_char {
    if current_env().is_none() {
        // SAFETY: forwarded C call.
        return unsafe { libc_secure_getenv(name) };
    }
    // SAFETY: reads the auxiliary vector.
    if unsafe { libc::getauxval(libc::AT_SECURE) } != 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: forwarded C call.
    unsafe { getenv(name) }
}

/// `clearenv` for C extensions.
#[cfg(target_os = "linux")]
unsafe extern "C" fn clearenv() -> c_int {
    match current_env() {
        Some(env) => {
            env.clear();
            0
        }
        // SAFETY: forwarded C call.
        None => unsafe { libc::clearenv() },
    }
}
