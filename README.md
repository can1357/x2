# x2

A Python 3.15 interpreter and a Bun-compatible JavaScript and TypeScript runtime in one Rust
binary, built on LuaJIT's ideas: NaN-boxed values, a register bytecode, a template baseline
compiler and a tracing JIT.

```console
$ x2 -c 'import sys; print(sys.version)'
3.15.2 (x2) [Rust]
$ x2 app.ts
```

x2 is experimental. It runs CPython 3.15.2's own standard library and passes all 1,382 programs
of its test corpus, each judged against CPython 3.15.2, in every recorded interpreter mode (both
bytecode drivers; normal, GC stress and verify, deoptimisation stress, no quickening). On the 20
kernels in [`bench/`](bench), the latest recorded run (Linux x86-64) measured a 6.3×
geometric-mean speedup over CPython 3.15.2 with the default tiers and 1.5× with the interpreter
alone; x2 used more peak memory than CPython on 18 of them.

## What is in it

**Python**
- CPython 3.15.2 semantics, checked against the real thing (the "oracle") for every test.
- CPython's unmodified `Lib/` as the standard library, with native Rust modules for the parts
  that matter for speed (`json`, `re`, `collections`, `itertools`, `datetime`, …).
- `venv` and `pip`.
- The CPython 3.15 C API: C extensions, Cython modules, numpy built from source, and stable-ABI
  (`abi3`) wheels built for CPython.
- OS threads under a GIL, and subinterpreters.

**JavaScript and TypeScript**
- `.js`, `.mjs` and `.ts` files run directly, with Bun's APIs and Node's built-in modules
  (`node:fs`, `node:net`, `node:http`, `node:worker_threads`, …); compatibility is measured with
  Bun 1.4.4's own test suite ([roadmap](docs/roadmap/bun-compat.md)).
- Node-API addons, `Intl` over ICU4C, and WebAssembly.

**Engine**
- Values are NaN-boxed 64-bit words; objects live on a non-moving, generational heap with
  incremental marking and conservative scanning of the native stack.
- A register bytecode with quickening and inline caches, run by a threaded interpreter.
- A baseline tier that compiles hot functions from per-instruction templates.
- A tracing JIT with arm64 and x86-64 backends: loop and side traces, inlined calls, allocation
  sinking, and introspection from scripts (`_jit`, `_x2`).

## Building

x2 is developed on macOS arm64 and Linux x86-64. You need:

- [rustup](https://rustup.rs); the pinned nightly in `rust-toolchain.toml` installs itself.
- [uv](https://docs.astral.sh/uv/) with CPython 3.15.2. The build takes its standard library from
  the version pinned in [`corpus/ORACLE`](corpus/ORACLE), and the test tools run it as the oracle.
- A C compiler. CPython's C modules for `ssl`, `readline` and `curses` are built when OpenSSL
  (`OPENSSL_DIR`), readline and ncurses are found; otherwise importing them fails.

```sh
uv python install 3.15.2
cargo build --release -p cli
target/release/x2 --version
```

`cargo x dist` assembles a relocatable installation in `target/dist/`: `bin/x2` (with `python`,
`python3` and `python3.15` links), the standard library and the C API headers.

## Using it

```sh
x2 script.py                     # as python3
x2 -m venv .venv && .venv/bin/python -m pip install requests
x2 app.ts                        # JavaScript or TypeScript
x2 --jit=off --baseline=off script.py   # the interpreter alone
x2 --jit-dump=asm script.py      # what the JIT compiled
x2 --cpu-prof script.py          # sample VM stacks into a DevTools profile
```

`x2 --help` lists every option. JIT listings, profiler hooks and the script-side introspection
API are described in [`docs/contracts/jit.md`](docs/contracts/jit.md) and
[`bench/README.md`](bench/README.md).

## Testing and benchmarks

Python corpus expectations come from CPython 3.15.2 and are never edited by hand.
`cargo x` runs the tooling:

| Command | What it does |
|---|---|
| `cargo x corpus [tier]` | program tests (`corpus/t0`…`t7`) against their blessed outputs |
| `cargo x gate N` | the acceptance gates, each with every earlier one |
| `cargo x cpython-suite` | CPython's own `Lib/test` under x2 and the oracle |
| `cargo x bun-compat` | Bun's and Node's tests per namespace |
| `cargo x capi-test` | C API test extensions against the oracle |
| `cargo x bench`, `cargo x micro` | kernels and micro benchmarks against the oracle |
| `cargo x fuzz` | differential random Python programs |
| `cargo x jitfuzz` | batched Python and TypeScript miscompile search; `--exhaustive` checks every family and loop form for native entry |
| `cargo x status` | the latest pass counts and benchmark line |

See [`corpus/README.md`](corpus/README.md) and [`bench/README.md`](bench/README.md).

## Layout

| Path | Contents |
|---|---|
| `crates/frontend` | Python tokenizer, parser and symbol table |
| `crates/compiler` | Python AST to register bytecode |
| `crates/ts` | TypeScript and JavaScript front end and bytecode compiler |
| `crates/vm` | the interpreter, the import system and the JavaScript runtime |
| `crates/objects` | the object model |
| `crates/gc` | the heap and garbage collector |
| `crates/jit` | the baseline tier and the tracing JIT |
| `crates/isa` | instruction encoding and disassembly for arm64 and x86-64 |
| `crates/builtins` | Python builtins and native standard-library modules |
| `crates/capi`, `capi/` | the CPython C API: runtime, headers, CPython's C modules, tests |
| `crates/napi` | Node-API |
| `crates/regex` | the regular expression engine for `re` and `RegExp` |
| `crates/pybi` | `#[native]`: Rust functions and classes for both languages |
| `crates/wasm`, `crates/icu`, `crates/unicode` | WebAssembly, `Intl`, Unicode data |
| `crates/cli` | the `x2` executable |
| `lib/` | x2's own Python and TypeScript library code |
| `corpus/`, `bench/` | tests, benchmarks and their tools |
| `docs/` | contracts, architecture decisions, design notes and roadmaps |

## Documentation

- [`TODO.md`](TODO.md): performance priorities, independent work items and acceptance checks.
- [`docs/contracts/`](docs/contracts): each subsystem's interfaces and invariants.
- [`docs/adr/`](docs/adr): architecture decision records.
- [`docs/design/`](docs/design) and [`docs/roadmap/`](docs/roadmap): design notes and plans.
- [`reports/`](reports): background research on LuaJIT's techniques.

## License

x2 is licensed under either of MIT or Apache-2.0, at your option. Vendored third-party code
keeps its own license: CPython's headers and C modules under `capi/` are under the Python
Software Foundation License.
