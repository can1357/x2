# 0207 — Per-subinterpreter private working directory and environment (`_x2.private_os_state`)

## Context

POSIX keeps one working directory (`chdir`/`getcwd`) and one `environ` array per OS process.
When a single `x2` process hosts multiple eval kernels as subinterpreters, independent
kernels running concurrently in different threads need their own working directory and
environment variables—for file I/O, `os` operations, `pathlib`, `import` from relative
`sys.path` entries (including `''`), and child processes—without mutating the host process's
libc cwd or `environ` and without interfering with main or sibling subinterpreters.

## Decision

1. **Public x2-only API: `_x2.private_os_state(*, cwd=None, environ=None)`.**
   - Keyword-only; callable only in a subinterpreter (raises `RuntimeError` in the main
     interpreter). Calling it again resets the interpreter's private cwd and environment.
   - `cwd`: `str`, `bytes` or `os.PathLike` resolved against the interpreter's current cwd,
     or the process cwd when omitted/`None`. *Amended by ADR 0208:* the directory is opened
     and entered by the calling thread, which checks that it is a searchable directory, and
     its path is what `getcwd` then reports.
   - `environ`: a `str -> str` mapping validated and filesystem-encoded (`surrogateescape`,
     rejecting embedded NULs and empty or `=`-containing keys), or a copy of the process
     environment (`std::env::vars_os()`) when omitted/`None`.
   - Validation completes before either slot is updated, so a failing call leaves prior state
     intact.

2. **Per-interpreter storage.** *Amended by ADR 0208:* the interpreter holds its directory
   open (`vm::os_state::PrivateCwd`) and its environment as a C-level `environ`
   (`vm::os_state::PrivateEnv`), replacing the `PRIVATE_CWD`/`PRIVATE_ENV` state keys.
   - They are per interpreter (not per thread): all threads started inside the subinterpreter
     with `threading` share the same private cwd and environment, while main and other
     subinterpreters keep their own state.
   - Interpreters that never call `_x2.private_os_state` have neither and take the
     unmodified host-process paths with no extra allocation.

3. **Path resolution and directory operations.** *Superseded by ADR 0208:* every thread
   running the interpreter has the private directory as its own OS working directory, so
   relative paths resolve there in x2's natives (paths relative to an explicit `dir_fd` stay
   relative to that fd; empty paths still raise `ENOENT`) and in C code alike. `posix::resolve_at`
   and its callers are gone. `os.getcwd`/`os.getcwdb` report the thread's directory;
   `os.chdir`/`os.fchdir` change the interpreter's private directory and the calling thread's,
   never the process's.

4. **Environment isolation.**
   - `os.environ` and `os.environb` wrap `posix.environ` as their backing `_data` dict.
     `_x2.private_os_state` updates `posix.environ` in place when `posix` is already imported
     (so `os.environ`, `os.environb` and `os.getenv` reflect the private environment
     immediately), and `posix.init` / `_create_environ` copy the private environment when
     `posix` is imported later.
   - `os.putenv`, `os.unsetenv` and Linux `posix._clearenv` change the private environment
     without calling libc `setenv`/`unsetenv`/`clearenv`. Since ADR 0208, C extensions'
     `getenv`/`setenv`/`unsetenv`/`putenv` (and Linux `secure_getenv`/`clearenv`) use it too.

5. **Import system (`crates/vm/src/import.rs`).** *Superseded by ADR 0208:* `''` and relative
   `sys.path` entries resolve through the thread's OS working directory, as in CPython; the
   `VmThread::current_dir`/`resolve_os_path` joins are gone. Non-absolute keys in
   `sys.path_importer_cache` are evicted on `_x2.private_os_state`.

6. **Child processes.** *Amended by ADR 0208:* children start in the calling thread's OS
   working directory, which is the private one, so no launcher passes it any more.
   - `_posixsubprocess.fork_exec` (backing `subprocess` and `os.popen`) defaults `env` to the
     private environment when `None`; macOS's `posix_spawn` fast path falls back to
     `fork`+`chdir`+`exec` when an explicit `cwd` is set and any executable candidate is
     relative.
   - `os.posix_spawn` / `os.posix_spawnp` default `env=None` to the private environment, and
     `posix_spawnp` searches the private `PATH`.
   - `os.system` spawns `/bin/sh -c <command>` with `posix_spawn` and the private environment
     instead of calling `libc::system` (ADR 0209 takes this path on every interruptible thread too).
   - `os.execv` / `os.execve` (where `allow_exec` permits them) exec from the calling thread,
     which is in the private directory; `execv` passes the private environment. The process
     directory is never changed around the exec.

7. **Documented gaps.** *Closed by ADR 0208* for C extensions and the C libraries they call
   (relative paths, `getcwd`) and for C extensions' environment functions; ADR 0208 lists what
   remains (direct `environ` reads, environment reads by libraries an extension loads).

## Consequences

- Concurrent subinterpreters can safely run independent workloads with isolated working
  directories and environments in one `x2` process without ever touching process-wide libc
  cwd or `environ`.
- Main-interpreter behaviour and subinterpreters that do not call `_x2.private_os_state`
  remain identical to CPython 3.15.
- *Amended by ADR 0208:* C extensions see the private directory and, through their
  environment functions, the private environment.
