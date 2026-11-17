# 0029 — Interactive mode, `site` at start-up, and `getpath`

## Context

CPython 3.14 imports `site` at start-up (unless `-S`), computes `sys.executable`,
`sys.prefix` and friends with its `getpath` (honouring `pyvenv.cfg`), and enters interactive
mode on a terminal or after `-i`. x2 did none of these: no `site-packages`, no `.pth` files,
no virtual environments, no `exit`/`quit`/`help`/`copyright` builtins, no REPL. x2 has no
installation of its own: the standard library is the pinned oracle's `Lib/` (ADR 0014).

## Decision

- **Prefixes.** `sys.base_prefix`/`base_exec_prefix` are the installation that owns the
  standard library: two levels above `Lib` (`default_stdlib_path()`, `X2_STDLIB`), the
  oracle's prefix. `sys.prefix`/`exec_prefix` are the same, except in a virtual environment.
  `program::locate` mirrors `getpath`: `sys.executable` is `argv[0]` made absolute (or found on
  `PATH`), symlinks kept; a `pyvenv.cfg` with a `home` key next to the executable or one
  level up makes its directory `sys.prefix`, and the executable's `realpath` becomes
  `sys._base_executable`. `site` then does the rest (venv `site-packages`,
  `include-system-site-packages`, user site, `.pth` files) unchanged.
  Trade-off: the oracle's `site-packages` is on x2's path, so pure-Python packages installed
  for the oracle import under x2 (packages with C extensions fail as they would without the
  extension). An x2-only prefix would need its own `site-packages` and tooling; `pip` and
  `venv` already target the oracle's layout.
- **`sys.path`** is built as `getpath` builds it (`PYTHONPATH` entries made absolute,
  `lib/python314.zip`, the standard library, `lib-dynload`), `site` is imported, and only then
  is the target's entry (`''` for `-c`/stdin) inserted at the front, as CPython does.
- **`site` is imported at start-up** unless `-S`. Measured on the release binary (50 runs,
  this machine): a script doing nothing takes 9.2 ms, the same script importing `site` 18.4 ms;
  `site` costs about 9 ms, under the 15 ms threshold, so it is imported eagerly rather than
  computed natively and imported lazily. The modules CPython freezes (`site`, `os`, `stat`,
  `posixpath`, `_collections_abc`, `_sitebuiltins`, `codecs`, `io`, `abc`, `runpy`, …) load
  from the standard library before `sys.path` is searched, so a `site.py` next to a script
  does not replace them (CPython: `FrozenImporter` comes first).
- **Interactive mode** follows `pymain_run_python`: banner on stderr (`Python 3.14.6 (x2)
  [Rust] on darwin` and the `Type "help", ...` line; `-q` suppresses it), `PYTHONSTARTUP`,
  `sys.__interactivehook__` (after `__main__` exists: CPython creates it at start-up, and
  `rlcompleter`, which the hook and `_pyrepl` import, does `import __main__`), then the
  stdlib's `_pyrepl` on a terminal unless `PYTHON_BASIC_REPL`; `_pyrepl` itself falls back
  to `sys._baserepl()` when it cannot run (no `termios`, …). The basic loop is native
  (`program::base_repl`): codeop's completeness rule over the native parser
  (`source::input_state`), `single`-mode compilation, `linecache` registration,
  `sys.excepthook` for errors, `sys.last_exc`. `compile()` honours
  `PyCF_DONT_IMPLY_DEDENT` and `PyCF_ALLOW_INCOMPLETE_INPUT`, so `codeop` and
  `code.InteractiveConsole` work unchanged.

## Evidence

Probed on 3.14.6: prompts and banner on stderr, values on stdout; `-i` with piped stdin
prompts; `-i` prints a script's `SystemExit` as a traceback and exits 0 after the REPL;
`PYTHONSTARTUP` only without a target; end of input prints a newline and runs pending lines;
`compile(..., 'single', 0x4200)` results for 60 inputs (the classifier agrees except for
`1 2` without a newline, which `codeop` never decides on).

## Consequences

- Deviations: `__spec__.origin` of the frozen-precedence modules is their file (CPython:
  `frozen`); when `_pyrepl.main` cannot be imported the basic loop runs (CPython exits with
  `Could not import _pyrepl.main`); the basic loop reads through `sys.stdin.readline()`, so a
  statement's `input()` reads the next piped line consistently (CPython's C loop buffers
  separately); a failing `site` import prints the error and exits 1 without CPython's
  thread dump.
- Every command-line run pays the `site` import (about 9 ms); corpus modes that slow every
  allocation (`--gc-stress`) pay it at their speed. Embedded interpreters (`program::run`
  without `configure`) import nothing.
- No JIT impact.

## Alternatives rejected

- Native `site` emulation with a lazy import only for `.pth` files: the import costs less than
  the threshold, and `site` behaviour (venv, user site, `.pth`, builtins) is large.
- A REPL written in Python and shipped with x2: the stdlib already has `_pyrepl` and `code`;
  the native fallback only has to be CPython's basic loop.
