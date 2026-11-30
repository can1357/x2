# 0228 — Native methods in precompiled classes

## Context

ADR 0217 builds a ported module's classes with `#[native(py, open)]` (ADR 0218) and places
the members that stay Python into them from a holder class of the members file. That suits a
class whose members are mostly Rust. The network classes of `http.client`, `http.server` and
`socketserver` are the opposite: a few methods run on every request (`putheader`,
`parse_request`, `send_response`, `_handle_request_noblock`, ...) and dozens more are rare
paths (tunnels, chunked reads, directory listings, forking). As open classes they would need a
holder entry and a placing declaration for every Python member, their `super()` calls
rewritten (precompiled members carry no `__classcell__`), and their class attributes,
`__static_attributes__` and namespace order restated in Rust. Their subclasses that stay
Python (`SimpleHTTPRequestHandler`) and functions whose defaults name them (`_make_server`)
must also exist after the Rust class, inside one members unit.

## Decision

1. **The class is the members file's.** The members file keeps the upstream class statement,
   so the class's namespace order, class attributes, docstring, `__firstlineno__`,
   `__static_attributes__`, `__classcell__` and the subclasses and defaults that follow it are
   the source's by construction.
2. **Natives replace methods in place.** After the members ran, the port calls
   `stdlib::port::methods::install(vm, class, &[(name, def)], &STATE)`: each named function of
   the class's own namespace is replaced, through `type.__setattr__` (so the type's caches and
   slots update and the namespace keeps its order), by a `method_descriptor` over the
   method's `#[native(py, open)]` definition (`objects::descr::new_open_method`, named after
   the class with `set_method_owner`). The definitions come from an impl block that is never
   built as a class; it only supplies `Type::PY_<METHOD>` definitions with the upstream
   signature text and docstring. An impl block named `name = ""` supplies module functions
   instead, bound with `descr::new_native_function` under their bare names.
3. **The source stays behind each native.** The replaced Python functions are kept per
   interpreter under the port's `StateKey`. A native decides before any effect whether its
   input is one it handles in Rust (an exact `bytes` body, a plain request line); for any
   other it calls the kept function (`methods::call_original`), which is then exactly the
   source. Module functions keep the members' function the same way.
4. **Calls between natives skip the binder only when unshadowed.** A native calls another
   method of the port through `protocol::method`; when `Found::is` reports the port's own
   definition it runs the Rust body directly (`port::ops::invoke`), otherwise it calls what
   was found, so overrides, instance attributes and replaced methods run as with the source.
   Module globals are read at call time (`port::ops::global`: a `lazy import` placeholder is
   resolved as a global load resolves it, a missing name is the builtin).
5. **`except` clauses.** A native that catches an exception runs its handler with the
   exception as `sys.exception()` (`port::ops::with_handled`), and an exception it raises
   there gets that exception as `__context__` (`port::ops::raise_in_handler`).

## Consequences

- Replaced methods are `method_descriptor`s: no `__code__`, `__globals__` or `__defaults__`,
  and `inspect.signature` of the unbound method shows the receiver positional-only, as ADR
  0218 accepts for open classes. Everything else about the class is its source's.
- A native's work that is mostly attribute traffic and calls into Python members is no
  cheaper than the same Python compiled by the JIT: a call from Python into a native costs
  some 35 ns more than a traced call, and each instance attribute a native reads or writes
  goes through the attribute protocol's generic path. A method is replaced only where the
  native measured faster than its compiled source: `parse_headers` (3.8 µs against 14.3 for
  six headers), the connection's request path, `BaseHTTPRequestHandler`'s per-request
  methods. `HTTPResponse`'s and `socketserver`'s natives measured slower or equal and were
  left out; they are candidates again once natives' attribute loads and calls get cheaper.
- Tests compare each port with its source (`tests/stdlib_http_port.rs`, `-X
  native_stdlib=off`).
