# 0208 — Private OS state for C code: per-thread working directory, rebound environment imports

## Context

ADR 0207 gave a subinterpreter its own working directory and environment
(`_x2.private_os_state`) inside x2's own natives only: `posix::resolve_at` prefixed relative
paths with the interpreter's directory, the import system joined paths with
`VmThread::resolve_os_path`, child-process launchers passed the directory explicitly, and the
environment was a `dict` that `posix` consulted. C extensions and the libraries they call saw
the process's: `fopen("rel")`, `getcwd`, `getenv`, a relative path given to a library with the
GIL released. `os.execv` changed the whole process's directory around the exec and back on
failure, which every other thread saw meanwhile.

## Decision

1. **Every thread running an interpreter with a private directory has it as its own OS
   working directory** (`vm::os_state`).
   - Linux: `unshare(CLONE_FS)` (allowed in a multithreaded process; it gives the calling
     thread its own copy of the working directory, root and umask), then `fchdir`.
     macOS: `pthread_fchdir_np(fd)`; `pthread_fchdir_np(-1)` returns to the process
     directory. libsystem_pthread exports it but the SDK headers do not declare it, so x2
     declares it.
   - Invariant: whenever a thread runs code of interpreter I (holding I's GIL, or with it
     released inside code it called), its OS working directory is I's private directory, or
     the process's when I has none. The process directory never changes for it.
   - `VmThread::activate_thread`, which runs after every GIL take, keeps the invariant
     (`os_state::activate`): it covers `interpreters::enter` and the caller's re-take when it
     returns (the restore on leave), threads started inside I, `PyGILState_Ensure` and
     `PyEval_RestoreThread`, and every re-take after `allow_threads`. The interpreter holds
     its directory open (`PrivateCwd`: descriptor, path, generation); every install takes a
     new process-wide generation, never reused. A thread-local records the generation the
     thread is in; a mismatch costs one `fchdir`/`pthread_fchdir_np`, a match one compare.
   - A new thread starts in the process directory on macOS, but on Linux it shares the
     directory state of the thread that creates it. A thread x2 starts (`threads::spawn`)
     from a thread with its own state therefore takes its own copy before its first GIL take
     (`os_state::start_thread`), so its starter's later moves do not move it.
   - `os.chdir`/`os.fchdir` in such an interpreter open the directory (`O_SEARCH` on macOS,
     `O_PATH` on Linux, so a directory without read permission works as for `chdir`) or
     duplicate the descriptor, enter it on the calling thread (which checks search permission
     and kind), read its path with `getcwd` and install it under a new generation; the
     interpreter's other threads move at their next GIL take. A failure raises the `OSError`
     CPython raises and changes nothing. `_x2.private_os_state(cwd=...)` installs the same
     way; with `cwd=None` it opens the process directory (on macOS by leaving the thread's
     own directory for the open and going back).
   - `os.getcwd` is CPython's `getcwd` again: the thread's directory is the interpreter's.
   - Linux only: a thread that left the process's directory state never rejoins it. x2 keeps
     the process directory open for such threads (taken when the first thread leaves) and
     `os.chdir`/`os.fchdir` in an interpreter without a private directory run through
     `os_state::change_process_cwd`, which records the change: threads that left adopt it at
     their next GIL take, and when the change came from such a thread, the threads still
     sharing the process state adopt it too. macOS needs none of this.
   - If a thread cannot enter its interpreter's directory at a GIL take (its permissions
     changed since), it stays in the process directory.

2. **`resolve_at` and the other path joins are removed.** Every caller of `resolve_at`,
   `resolve_path_cstring`, `VmThread::current_dir` and `VmThread::resolve_os_path` ran on a
   thread of the interpreter (holding its GIL or inside `allow_threads` on it), which (1) now
   covers; keeping them would be a second mechanism for the same job. Child processes need no
   explicit directory either: `fork` and `posix_spawn` start the child in the calling thread's
   directory (Linux copies the thread's filesystem state; on macOS both were checked), so
   `_posixsubprocess.fork_exec` and `os.posix_spawn*` no longer default `cwd` to the private
   directory. They still pass the private environment, and `posix_spawnp` still searches the
   private `PATH`. The one x2 component that does path work on threads that do not run the
   interpreter, the JavaScript runtime's libuv filesystem pool, never consulted the private
   directory (ADR 0207 covers Python's `os` and imports) and keeps resolving against the
   process directory.

3. **The private environment is the interpreter's C-level `environ`** (`os_state::PrivateEnv`
   in the interpreter, replacing ADR 0207's `dict` state key): `NAME=VALUE\0` entries in
   insertion order behind a mutex, readable without the GIL. `posix.environ` is built from it,
   `os.putenv`/`os.unsetenv`/`posix._clearenv` change it, child processes and `posix_spawnp`'s
   `PATH` read it. `activate` also points a thread-local at the interpreter's environment.
   - After every extension `dlopen` (`dynload::create_dynamic`, before the hook and the
     ADR 0205 snapshot), `image::rebind_environment` points the image's import slots for
     `getenv`, `setenv`, `unsetenv`, `putenv` (and on Linux `secure_getenv`, `clearenv`) to
     x2's wrappers. Slots are found by value, equal to `dlsym(RTLD_DEFAULT, name)`
     (`RTLD_NOW` bound them): on Mach-O the sections of type `S_NON_LAZY_SYMBOL_POINTERS`
     (`__got`) and `S_LAZY_SYMBOL_POINTERS` (`__la_symbol_ptr`), on ELF `.got` and `.got.plt`.
     Slots on pages the loader made read-only (`SG_READ_ONLY`/`__DATA_CONST`, the whole pages
     of `PT_GNU_RELRO`) are written through a temporary `mprotect`.
   - The wrappers use the private environment of the interpreter the calling thread last
     took the GIL of, else call the C library. `getenv`'s string stays valid until that
     variable changes in that interpreter. `setenv`/`unsetenv`/`putenv`/`clearenv` in an
     isolate change only its environment; as in CPython, `os.environ` does not see C-level
     changes, child processes do. `putenv` keeps a copy (later writes to the caller's string
     do not change the variable); without `=` it removes the variable on Linux, as glibc does,
     and fails with `EINVAL` elsewhere. `secure_getenv` returns null in a secure-execution
     process (`AT_SECURE`).
   - Not covered: direct reads of `environ` (`extern char **environ`, `_NSGetEnviron`), and
     environment reads by the libraries an extension loads (`libsqlite3`, `libssl`), by
     libraries loaded through `ctypes`, by threads C code creates (they run no interpreter),
     and by static constructors (they run inside `dlopen`). An extension loaded with
     `RTLD_LAZY` (`sys.setdlopenflags`) by a loader that binds lazily (ELF without `-z now`,
     Mach-O without chained fixups) keeps its unbound lazy slots and calls the C library.

4. **`os.execv`/`os.execve` no longer change the process's directory.** The calling thread is
   in the interpreter's directory (1), and the new image keeps the calling thread's directory
   on both systems, so both run plain `execv`/`execve`; `os.execv` in an interpreter with a
   private environment runs `execve` with it. A failing exec raises exactly as before (the
   `errno` of the call) and leaves nothing to restore. macOS keeping a per-thread directory
   across `execve` was checked with a two-thread program: a thread that called
   `pthread_fchdir_np` on `/usr` and then `execve`d `/bin/sh -c pwd` printed `/usr`. So
   `posix_spawn` with `POSIX_SPAWN_SETEXEC` and `posix_spawn_file_actions_addchdir_np` would
   only repeat what the thread already provides, with a second error path.

## Consequences

- The main interpreter and interpreters that never call `_x2.private_os_state` behave as
  before: each GIL take adds a thread-local compare (and on Linux one atomic load), an
  extension's environment calls a thread-local check before the C library, and on Linux
  `os.chdir` takes a mutex.
- C extensions and C libraries resolve relative paths in a subinterpreter's directory with or
  without the GIL (`fopen`, `open`, `sqlite3.connect('rel.db')`), and see its environment
  through the rebound functions.
- Linux: an OS thread that ever ran an interpreter with a private directory keeps its own
  filesystem state: `os.umask` on it changes only its own mask, and a `chdir` by C code on it
  moves only that thread (until its interpreter's next directory change). A `chdir` by C code
  on a thread still sharing the process state is not seen by the threads that left it.
  macOS: a `chdir` by C code changes the process directory, which threads with their own
  directory do not see.
- Linux: a thread C code starts from a thread running such an interpreter shares that
  thread's directory state and follows its moves; if `PyGILState_Ensure` then adopts it into
  an interpreter without a private directory, it stays in the directory it shares.
- `os.system` (`posix/process.rs`) still passes the private directory and environment
  explicitly; the directory is redundant there now.
- A process `fork`ed from such an interpreter (legacy `allow_fork`) starts in its directory.
- C code comparing the address of `getenv` (and the others) with `dlsym(RTLD_DEFAULT, …)` sees
  a difference.

## Evidence

- `capi/tests/run_t_os_state.py` (x2-only): two isolates with different private state run
  concurrently on two threads; their C functions write and read a relative file with `fopen`,
  call `getcwd`, `getenv`/`setenv`/`unsetenv`/`putenv`, and read a relative file with the GIL
  released, each seeing only its own; threads started in an isolate see it too; children
  inherit what C code set; `sqlite3.connect('rel.db')` creates the file in the private
  directory; main's `getcwd`/`getenv` from C stay the process's throughout.
- `crates/cli/tests/x2_os_state.rs`: `os.execv('/bin/sh', ['sh', '-c', 'pwd; echo $X'])` in a
  legacy subinterpreter with private state prints the private directory and `X`; a failing
  `os.execv` raises `FileNotFoundError` and main's `os.getcwd()` is unchanged.
- `crates/builtins/tests/stdlib_x2_os_state.rs` (ADR 0207's scenarios) passes on the new
  mechanism.
