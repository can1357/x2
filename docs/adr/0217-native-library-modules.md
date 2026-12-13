# 0217 — Native library modules: ports of the pinned standard library's Python modules

## Context

x2's standard library is CPython 3.15.2's `Lib/` plus the modules x2 owns in `lib/` (ADR 0165).
Importing it is the largest library cost of the PLB programs: 166 Python modules, 100,118 lines,
40.6 ms across the suite's import sets (docs/roadmap/stdlib-in-rust.md, "What the measurements
say"). A native module (`_heapq`, `_json`, `select`) imports in 15–40 µs. The user's direction is
to port most of the Python half of the library to Rust directly, the way ADR 0200 ported Node's
classes, keeping the module's surface (docs/roadmap/stdlib-in-rust.md, "What a port is",
"Rules").

A port must not look like a built-in module. Code reads `os.__file__`, `inspect.getsource`
reads the upstream file, `pkgutil` and `importlib.resources` follow `__spec__` and `__path__`,
`python -m http.server` runs the source as `__main__`, and submodules that stay Python import
from a package whose `__path__` is the library directory. A built-in module (`_imp`'s
`BuiltinImporter`, `sys.builtin_module_names`) has none of that.

Some members must stay Python: generator and coroutine functions, functions whose identity as
Python functions is API (a decorator's wrapper), and members a port leaves in Python on
purpose. Executing a Python file for them at import would cost what the port saves.

## Decision

1. **A port is a source module whose body is Rust.** `vm::import::LibraryPort` holds the
   module's dotted name, its upstream docstring, its implementation imports and `exec`, which
   fills the module object. `vm::import::register_port` enters it in the interpreter's table;
   the builtins crate registers its ports with its native modules (`stdlib::register`). Nothing
   else of the import system changes: the path finder finds the upstream file, its spec
   (`origin`, `cached`, `has_location`, the source loader class), `__file__`, `__path__` of a
   package and the module in `sys.modules` during initialisation are what loading the source
   gives. The source loader's `exec_module` runs the port instead of compiling the file when
   the module's name has a port, the file is the pinned library's (or x2's own one for it), and
   the switch allows it. A port is not in `sys.builtin_module_names`.
2. **`exec` runs on the given module object.** It receives a `vm::import::PortModule`: the
   module, its `__dict__`, and the file name compiled code of the module gets (`<frozen NAME>`
   for the modules CPython freezes). Before it runs, `__builtins__` is set when missing and
   `__doc__` to the upstream docstring (not under `-OO`). `importlib.reload` reaches the same
   `exec_module` and runs the port again on the same object, as reloading source does: names
   the port does not set survive, the ones it sets are rebuilt. A fresh module from the same
   spec (`module_from_spec` + `exec_module`) gets the port too. `get_code` still compiles the
   file, so `runpy` (`python -m`, `run_module`, `run_path`), and a spec for the same file under
   another module name, execute the upstream source.
3. **Implementation imports are attributes on demand.** A port does not import what its source
   imported only for its own use. Each such attribute is listed in `LibraryPort::imports`; when
   the list is not empty the module gets a native `__getattr__`, which imports the module (or,
   for `module:name`, takes `name` from it, as `from module import name as attribute` does) and
   binds the attribute on its first read, and a native `__dir__`, which lists the namespace
   without the two hooks plus the imports not bound yet. Other missing names raise the
   `AttributeError` of a module without `__getattr__` (`name` and `obj` set, the
   circular-import wording while initialising). `vars(module)` shows the two hooks and lacks
   the unread imports.
   A port built on a native module the source imports with a pure-Python fallback lists it in
   `LibraryPort::natives`; while `sys.modules` blocks that module (maps it to `None`, as
   `test.support.import_helper.import_fresh_module(..., blocked=[...])` does) the source runs
   instead, so the module gets the source's fallback definitions.
4. **The switch.** `-X native_stdlib=on|off|NAME,...` (or `X2_NATIVE_STDLIB`; the option wins,
   `-E`/`-I` ignore the variable, other values are fatal at start-up) is applied per
   interpreter by `program::configure` (`vm::import::set_native_stdlib`): `off` runs every
   module from source, a list of names those modules. Independently, a process started with
   `X2_STDLIB` set, or whose library directory is not the pin or an installation copy carrying
   the build's bootstrap digest (ADR 0176), runs no port: the ports replace exactly the pinned
   files. That decision is made once per process.
5. **Precompiled members.** A port's Python members live in
   `crates/builtins/src/stdlib/<dir>/members.py`, derived from the upstream source: a
   `# port: <module>` header line, then only `def`, `async def` and `class` statements (with
   decorators), `type` statements, `name = lambda ...` and `name.attribute = lambda ...`
   assignments (`logging.currentframe`, `TypedDict.__mro_entries__`),
   `import`/`from ... import` statements (lazy ones keep their placeholders'
   declaring frame), and `if` statements whose branches hold only those (upstream's conditional
   definitions, condition and indentation kept; the condition runs against the port's globals
   when the members are made); `# line N` lines place the following text at line `N`,
   forward only, so the code carries the upstream file's line numbers. The build script
   prepares each file
   (`stdlib/port/prepare.rs`, shared with the build), compiles it at the default optimisation
   level, verifies it and embeds the image beside the compiled text as a `Members` static named
   after the directory in capitals. `port::members::instantiate(vm, module, &STATIC)` loads the
   image with every code object named after the module's file, and runs the unit with the
   module's dict as globals and locals: decorators, defaults and class bodies run against the
   port's globals in the order the port calls it, and each function's `__globals__` is the
   module's dict. Under `-O`/`-OO` the text is compiled at that level instead. Tracebacks and
   `inspect.getsource` show the upstream lines wherever the member's text is unchanged.
6. **Classes** are P1.2's `#[native(py, open)]` classes, created by the port in upstream order
   (`X::PY.create(vm)`); a class member that stays Python is a precompiled member whose value
   the class declaration places (`#[native(attr)]`). Precompiled members are module-level, so
   they carry no `__classcell__`: a Python method placed into a Rust class uses
   `super(Class, self)` or the whole class stays a member.

## Consequences

- Visible changes, accepted by the plan: a ported function is a `builtin_function_or_method`;
  library frames of ported code leave tracebacks and tracing; an implementation import is
  absent from `sys.modules` until read and appears in `vars()` only then.
- An empty port costs the import system's find and module creation plus one dict store, about
  as much as finding a source module without executing it. On HEAD, `find_spec` of a library
  module takes 6–14 µs (first lookups of a directory included) and creating the module about
  1.5 µs, against 30–40 µs to import an empty source module.
- A members file is a second copy of upstream text; its review is the port's, and the surface
  gate (`cargo x stdlib-surface`) and `-X native_stdlib=off` runs of each corpus case compare
  the two.
- Tests: `crates/builtins/tests/port_kit.rs` (a test port of `colorsys` against its source,
  `reload`, `runpy`, the switch, `X2_STDLIB`, implementation imports, members files),
  `crates/vm/tests/program.rs` (`native_stdlib_chooses_the_ports_that_run`).
