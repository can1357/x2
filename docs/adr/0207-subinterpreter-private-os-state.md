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
     validated as an existing searchable directory (`stat` + `S_ISDIR` + `access(X_OK)`), and
     canonicalized (`realpath`, lexical fallback), or the process cwd (`libc::getcwd`) when
     omitted/`None`.
   - `environ`: a `str -> str` mapping validated and filesystem-encoded (`surrogateescape`,
     rejecting embedded NULs and empty or `=`-containing keys), or a copy of the process
     environment (`std::env::vars_os()`) when omitted/`None`.
   - Validation completes before either slot is updated, so a failing call leaves prior state
     intact.

2. **Per-interpreter storage via `StateKey` (ADR 0008).**
   - `PRIVATE_CWD` (`bytes` object holding absolute path bytes) and `PRIVATE_ENV` (`dict` of
     `bytes -> bytes`) live in `VmThread`'s per-interpreter state (`crates/vm/src/state.rs`).
     Because they are per-interpreter (not per-thread), all threads started inside the
     subinterpreter with `threading` share the same private cwd and environment under the
     interpreter's GIL, while main and other subinterpreters keep their own state.
   - Interpreters that never call `_x2.private_os_state` leave both keys unbound and take the
     unmodified host-process paths with no extra allocation.

3. **Path resolution and directory operations.**
   - `posix::resolve_at(rt, raw, dir_fd)` prefixes non-empty relative paths with `PRIVATE_CWD`
     only when `dir_fd == AT_FDCWD`. Paths relative to an explicit `dir_fd` stay relative to
     that fd; empty paths stay empty so the kernel still reports `ENOENT`; audit hooks and
     `OSError.filename` keep the caller's original `Value`.
   - Applied across `posix/fd.rs` (`open_path`, backing `open`, `io.open`, `FileIO` and
     `os.open`), `posix/filesystem.rs` (`mkdir`, `rmdir`, `unlink`, `remove`, `rename`,
     `replace`, `access`, `chmod`, `lchmod`, `readlink`, `symlink`—destination only, keeping
     the symlink target literal—`link`, `utime`), `posix/directories.rs` (`listdir`, `scandir`
     defaulting to `'.'` while preserving the user's prefix for `DirEntry.path`),
     `posix/records.rs` (`stat`, `lstat`), `posix/metadata.rs` (`chown`, `lchown`, `chflags`,
     `lchflags`, `chroot`, `mkfifo`, `mknod`, `statvfs`, `pathconf`), `posix/descriptors.rs`
     (`truncate`, `execv`, `execve`), and `posix/linux.rs` (`*xattr`).
   - `os.getcwd`/`os.getcwdb` read `PRIVATE_CWD`. `os.chdir` validates, canonicalizes and
     updates `PRIVATE_CWD` without calling `libc::chdir`. `os.fchdir` (and `os.chdir(fd)`)
     validates `fstat` (`S_ISDIR`) and resolves the descriptor's path via `F_GETPATH` on macOS
     or `/proc/self/fd/<fd>` on Linux without calling `libc::fchdir`.

4. **Environment isolation.**
   - `os.environ` and `os.environb` wrap `posix.environ` as their backing `_data` dict.
     `_x2.private_os_state` updates `posix.environ` in place when `posix` is already imported
     (so `os.environ`, `os.environb` and `os.getenv` reflect the private environment
     immediately), and `posix.init` / `_create_environ` copy `PRIVATE_ENV` when `posix` is
     imported later.
   - `os.putenv`, `os.unsetenv` and Linux `posix._clearenv` mutate `PRIVATE_ENV` without
     calling libc `setenv`/`unsetenv`/`clearenv`.

5. **Import system (`crates/vm/src/import.rs`).**
   - `VmThread::current_dir()` and `VmThread::resolve_os_path()` back `path_importer`
     (including `''` on `sys.path`), `FileFinder` (`finder_absolute_path`, `refresh_listing`,
     `_fill_cache`, candidate checks, `iter_modules`, `_find_children`, `file_spec`,
     `ts_file_spec`), `zip_path_hook`, `file_path_hook`, `cached_path`, `SourceFileLoader`
     (`get_source`, `get_code`, `get_data`) and `relax_case`. Non-absolute keys in
     `sys.path_importer_cache` are evicted on `_x2.private_os_state`.

6. **Child processes.**
   - `_posixsubprocess.fork_exec` (backing `subprocess` and `os.popen`) defaults `cwd` to
     `PRIVATE_CWD` (resolving relative explicit `cwd` against it) and `env` to `PRIVATE_ENV`
     when `None`; macOS's `posix_spawn` fast path falls back to `fork`+`chdir`+`exec` when
     `cwd` is set and any executable candidate is relative.
   - `os.posix_spawn` / `os.posix_spawnp` default `env=None` to `PRIVATE_ENV`, prepend
     `posix_spawn_file_actions_addchdir_np(PRIVATE_CWD)` before user `file_actions` so both
     relative `POSIX_SPAWN_OPEN` actions and the child use `PRIVATE_CWD`, and resolve relative
     executables and `posix_spawnp` `PATH` lookups against `PRIVATE_CWD`/`PRIVATE_ENV`.
   - `os.system` spawns `/bin/sh -c <command>` with `posix_spawn` in `PRIVATE_CWD` with
     `PRIVATE_ENV` instead of calling `libc::system` (ADR 0209 made this path `posix_spawn` on
     every platform and also takes it on interruptible threads).
   - `os.execv` / `os.execve` (where `allow_exec` permits them) resolve the executable path
     against `PRIVATE_CWD`, pass `PRIVATE_ENV` for `execv`, and switch to `PRIVATE_CWD` only
     around an executable target (restoring on failure).

7. **Documented gaps.**
   - C extensions and x2's C-implemented stdlib modules (`capi/modules`, e.g., `_sqlite3`
     opening relative database paths) call libc directly and still see the process cwd and
     C `getenv`.

## Consequences

- Concurrent subinterpreters can safely run independent workloads with isolated working
  directories and environments in one `x2` process without ever touching process-wide libc
  cwd or `environ`.
- Main-interpreter behaviour and subinterpreters that do not call `_x2.private_os_state`
  remain identical to CPython 3.15.
- C extensions and C-implemented stdlib modules remain bound to process-level OS state until
  explicitly passed absolute paths or environment values from Python.
