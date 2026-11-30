# 0084 — `readline`, `_curses` and `_curses_panel` from CPython's sources; terminal input through `PyOS_Readline`

## Context

x2 had no `readline`, `_curses` or `_curses_panel`: `import readline, curses, curses.panel`
failed, the basic REPL (`PYTHON_BASIC_REPL=1`, `TERM=dumb`) had no line editing, history or
completion, `input()` on a terminal had no editing, and `site.register_readline` could not keep
`~/.python_history` for the basic REPL (`TODO.md` §5). The default REPL is `_pyrepl`, which
already worked and does its own editing.

CPython's `Modules/readline.c` (1,900 lines), `_cursesmodule.c` (5,900 lines plus 4,500 of
argument clinic) and `_curses_panel.c` (900 lines) are thin layers over readline and ncurses.
The oracle (python-build-standalone 3.15.2 for macOS) has the three as built-ins linked against
the system libraries: `/usr/lib/libedit.3.dylib` (`readline.backend == 'editline'`,
`_READLINE_LIBRARY_VERSION == 'EditLine wrapper'`), `/usr/lib/libncurses.5.4.dylib`
(`curses.ncurses_version == (6, 0, 20150808)`) and `/usr/lib/libpanel.5.4.dylib`.

## Decision

- **Route.** The three modules are CPython 3.15.2's own sources, vendored unchanged under
  `capi/modules/` (`readline.c`, `_cursesmodule.c`, `_curses_panel.c`, their `clinic/*.c.h`;
  `py_curses.h` is already in `capi/include`) and built as extension files by
  `crates/vm/build_cext.rs` (ADR 0082). A Rust port of 12,000 lines of thin wrappers would
  only risk drift from CPython's messages and behaviour; the C API already covers them.
- **Libraries.** As CPython's `configure` does by default and the oracle did: `-lreadline`
  with `readline/readline.h` (on macOS the SDK's `libreadline` is the system libedit), and
  ncursesw or ncurses plus panelw or panel found by `initscr`/`update_panels` link checks
  over the compiler's default paths (the system libraries on macOS; Homebrew's readline and
  ncurses are not searched, so the build matches the oracle). `-D_XOPEN_SOURCE_EXTENDED=1`
  on macOS selects the wide-character curses API, as `configure` does.
- **Configuration.** `build_cext.rs` runs `configure`'s own checks as compile/link probes
  (`HAVE_RL_*`, `Py_RL_STARTUP_HOOK_TAKES_ARGS`, the curses header and `HAVE_CURSES_*`
  checks, `HAVE_NCURSESW`, `HAVE_TERM_H`, `MVWDELCH_IS_EXPRESSION`, `WINDOW_HAS_FLAGS`) and
  passes the results as `-D` flags; on macOS they equal the oracle's `pyconfig.h`.
- **Internal headers.** The `pycore_*` they include are shims in `capi/modules/shim/` over the
  public API (`_PyLong_GetZero`, `_PyMem_Strdup`, `_Py_set_inheritable`, `_Py_open_noraise`,
  `_Py_SetLocaleFromEnv`, the free-threading wrappers as plain accesses,
  `_PyCapsule_SetTraverse` accepting and dropping the GC functions, since x2 does not collect
  cycles through C objects, ADR 0051).
- **C API additions.** `_PyStructSequence_NewType(desc, flags)` (honouring
  `Py_TPFLAGS_DISALLOW_INSTANTIATION`, so `type(curses.ncurses_version)()` raises CPython's
  `TypeError`), the `_PyOS_ReadlineTState` data symbol, and `PyOS_Readline` as in
  `Parser/myreadline.c`: `RuntimeError("can't re-enter readline")`, the thread state released
  around the reader and published in `_PyOS_ReadlineTState`, `PyOS_ReadlineFunctionPointer`
  only when both streams are terminals (else `PyOS_StdioReadline`), the line copied into a
  `PyMem_Malloc` buffer.
- **Terminal input.** Where CPython reads a terminal through `PyOS_Readline`, x2 does too,
  once a line editor has replaced `PyOS_StdioReadline` (the `readline` module's
  `call_readline`): `input()` with `sys.stdin`/`sys.stdout` on descriptors 0/1 and both
  terminals, with CPython's handling of the result (empty: `EOFError`; NULL: the pending
  signal handler's exception or `KeyboardInterrupt`; one trailing newline and `\r` stripped,
  decoded with the stream's encoding and errors), and the basic REPL, through
  `vm::program::LINE_EDITOR`, a hook the builtins crate installs because `vm` cannot depend
  on `capi`. Without a line editor both keep their previous native paths.
- **Locale.** `LC_CTYPE` is set from the environment when the interpreter starts (builtins
  `io::install`), as CPython's `_Py_SetLocaleFromEnv(LC_CTYPE)` does, instead of on the first
  creation of `_locale` (ADR 0035, item 7): C extensions now observe the C locale (ncurses
  writes wide characters, libedit decodes input under it).

## Consequences

- `import readline, curses, curses.panel` work; the basic REPL and `input()` edit, recall and
  complete through libedit and `rlcompleter`; `site.register_readline` reads and writes
  `~/.python_history`. `corpus/tools/pty_sessions.py` compares terminal sessions (basic REPL
  editing, seeded history, completion, multi-line input, Ctrl-C/Ctrl-D, `TERM=dumb`, `_pyrepl`
  history, `input()`, full-screen `curses` and `curses.panel` programs) byte for byte with the
  oracle; `docs/readline-curses-status.md` has the `test_readline`/`test_curses` numbers.
- Deviations: the modules are extension files, so they have `__file__` and are not in
  `sys.builtin_module_names` (ADR 0082); a host without readline or ncurses builds x2 without
  the module (`ModuleNotFoundError`, as a CPython configured without it). Concurrent `input()`
  from several threads is untested: x2 cannot start the threads `test_readline`'s
  `test_gh123321_threadsafe` needs.
- Interpreter start-up calls `setlocale(LC_CTYPE, "")` once (microseconds), also for embedded
  interpreters.

## Update (ADR 0215): `LC_CTYPE` on first need

Start-up no longer calls `setlocale(LC_CTYPE, "")`: each interpreter does it once before the
first thing that depends on the C locale (`vm::program::ensure_ctype_locale`): `_locale`, the
locale encoding, `time.strftime`, and before native code runs (`capi::init`, which every C
extension, `readline` and `curses` included, passes; `ctypes.dlopen`; Node-API addons;
`bun:ffi`). C extensions still observe the environment's locale.
