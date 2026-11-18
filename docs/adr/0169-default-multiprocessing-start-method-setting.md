# 0169 — The default `multiprocessing` start method can be chosen from outside the program

## Context

x2 follows CPython 3.15: on Linux `multiprocessing` starts processes with `forkserver` by
default (3.14 changed it from `fork`), on macOS with `spawn`. Programs written for the old
default break under the new one, on CPython 3.15 and on x2 alike. Two of the Programming
Language Benchmarks programs do: `fasta/5-m.py` drops its last reference to a `Lock` after
`start()`, so the semaphore's name is unlinked before a fork-server child reopens it, and
`knucleotide/3.py` has its workers read a module global that only a forked child inherits.
PLB runs them on CPython 3.13, where `fork` is the default, and never edits a program for an
implementation.

A program can call `multiprocessing.set_start_method('fork')`; whoever only runs it cannot.
CPython has no setting for that.

## Decision

- **Setting.** `-X mp_start_method=NAME` and the environment variable `X2_MP_START_METHOD=NAME`
  choose the *platform default* start method; `NAME` is `fork`, `spawn` or `forkserver`. The
  option wins over the variable; `-E` and `-I` ignore the variable as they ignore `PYTHON*`
  ones; an empty variable is unset. x2's default without the setting is CPython 3.15's.
- **Scope.** Only what `multiprocessing.context._get_platform_default_context()` returns
  changes: `multiprocessing.get_start_method()`, `get_all_start_methods()[0]`, the context
  `get_context()` and the module-level functions use, and through them
  `concurrent.futures.ProcessPoolExecutor`. `set_start_method(name)` and `get_context(name)`
  decide as before, and the "context has already been set" rule is unchanged.
- **Where.** x2 owns `multiprocessing/context.py` (ADR 0165's mechanism, extended from
  top-level names to one submodule of a package the standard library keeps): CPython 3.15.2's
  file with nothing changed and 33 lines appended, which rebind
  `_get_platform_default_context` to a function that returns the configured method's context
  and otherwise calls CPython's. It reads `sys._xoptions['mp_start_method']`, then, unless
  `sys.flags.ignore_environment`, `os.environ['X2_MP_START_METHOD']`, when the default is
  first needed (`DefaultContext._default_context` caches it, as in CPython).
- **Errors.** A value other than the three names, a bare `-X mp_start_method` included, is a
  fatal start-up error in the style of CPython's option errors
  (`Fatal Python error: config_init_mp_start_method: X2_MP_START_METHOD: invalid value;
  expected 'fork', 'spawn' or 'forkserver'`, status 1), whether or not the program uses
  `multiprocessing`. A value that becomes unusable later (the program assigns
  `os.environ['X2_MP_START_METHOD']`) raises `ValueError: X2_MP_START_METHOD: cannot find
  context for 'x'` where CPython would consult the default; a method the platform lacks raises
  that context's own `ValueError` there. The setting is never ignored: when x2's own modules
  cannot be imported (`X2_OWN_LIB=0`, no writable user cache) start-up stops with a
  `RuntimeError` that says so.
- **Children.** A forked child inherits everything. A spawned child, the fork server and the
  resource tracker are new `x2` processes: they inherit the variable through the environment,
  and receive the option in their command line, because CPython's
  `subprocess._args_from_interpreter_flags` passes every `sys._xoptions` entry (and `-E`/`-I`).
  Their default is therefore the parent's.

## Deviations from CPython 3.15

- `-X mp_start_method` and `X2_MP_START_METHOD` exist; CPython stores an unknown `-X` option
  in `sys._xoptions` and does nothing with it, and so accepts any value.
- `multiprocessing.context.__file__` names x2's library directory, and the module has three
  more private names (`_cpython_platform_default_context`, `_configured_start_method`, and the
  rebinding of `_get_platform_default_context`).

## Evidence

On the build box (Linux x86-64), `fasta/5-m.py 250000` and `knucleotide/3.py 250000_in` print
what CPython 3.13 prints (md5 `6618b1e7…`, `0d65ee5e…`) with `X2_MP_START_METHOD=fork` and
with `-X mp_start_method=fork`, and fail without, as CPython 3.15 does.
`crates/cli/tests/mp_start_method.rs` runs the binary: the default without the setting, each
value by variable and by option, the option over the variable, `-E`/`-I`, explicit
`set_start_method`/`get_context(name)`, every invalid form, a value made invalid at run time,
`X2_OWN_LIB=0`, and the default seen by a spawned and a fork-server child for the variable,
the option and `-E` with the option. `crates/vm/tests/program.rs` covers the command-line
parsing. The expected outputs were taken from CPython 3.15.2 running the same programs over a
copy of its `multiprocessing` with x2's `context.py`.

## Consequences

- An x2 entry in a benchmark or a deployment can run fork-only programs unchanged by setting
  one variable; nothing changes for anyone who does not set it.
- `fork` in a process that already has threads keeps CPython's `DeprecationWarning` and its
  risks: the setting moves the default, it does not make `fork` safer.
- One more owned source to keep in step with the pinned CPython: on a new pin, take the new
  `multiprocessing/context.py` and append the same block.

## Alternatives rejected

- **Making `fork` x2's default.** Deviates from 3.15 for every program to help the few written
  against the old default.
- **Honouring the setting in native code** (patching the module after import, or a start-up
  call to `set_start_method`). The first needs an import hook that does not exist; the second
  imports `multiprocessing` in every process and makes a program's own `set_start_method`
  raise "context has already been set".
- **Mirroring the variable into `sys._xoptions`.** Children would get it twice and `-E` would
  not clear it for them.
