# 0220 — `node:url` and `node:path` in Rust, and a cached `process.cwd()`

## Context

`node:url` carried whatwg-url's state machine in TypeScript: a URL record of strings and
arrays, the parser run per code point through a table of state handlers, and the href
serialized again on every `href` read. `new URL(...).searchParams.get(...)` took 635 ns
(bun 209), `new URL(rel, base).href` 2.5 µs (bun 101), a `URLSearchParams` round trip 1.3 µs
(bun 334). `node:path`'s POSIX functions were Node's per-character JavaScript loops, and
`path.resolve` paid a `getcwd(2)` per call (7 µs on macOS) because `process.cwd()` was
`os.getcwd()`: `resolve`, `relative` and `normalize` together took 9 µs (bun 0.66). The plan
(`docs/roadmap/stdlib-in-rust.md`, P5 item 5) makes both modules native in the ADR 0200 style.

## Decision

1. **`internal:node/url`** holds the URL Standard in Rust: the basic URL parser with state
   overrides (the setters), the serializer, the host parser (IPv4, IPv6, opaque hosts),
   the percent-encode sets and the `application/x-www-form-urlencoded` parser and
   serializer (Node's `parseParams`). Validation errors are not reported, as Node reports
   none. Domain to ASCII is the Standard's with `beStrict` false: an ASCII domain is only
   lowercased; any other goes through UTS #46 ToASCII in ICU (`uidna_nameToASCII`, one
   process-wide `UIDNA`) with CheckBidi, CheckJoiners and nontransitional processing,
   ignoring the CheckHyphens and VerifyDnsLength errors, UseSTD3ASCIIRules off. Checked
   against WPT's `toascii.json` and `IdnaTestV2.json`: the cases that differ need code
   points newer than the ICU in use (macOS's system ICU), as Bun's do. Domain to Unicode
   decodes an `xn--` label when ToASCII of the result gives it back, else keeps it, as
   Node does.
2. **A URL is its href plus offsets.** The parser's result is a context array: the href
   (always ASCII), the offsets of scheme, username, password, host, port, path, query and
   fragment in it, flags (host, opaque path, query, fragment, port) and a slot for the
   `URLSearchParams` object. Getters slice the href, so components are materialized only
   when read; `href`, `toString` and `toJSON` return it. A setter rebuilds the record from
   the href and offsets, runs the parser with its state override and stores the new href
   and offsets in place. An input that is already canonical (a special scheme, a lowercase
   ASCII domain that is not an IPv4 address, no credentials, nothing the encode sets
   contain, no dot segments) is recognized in one scan and becomes the href itself, with
   no record; so does a path-absolute input against such a base.
3. **The classes stay TypeScript.** `URL`, `URLSearchParams` and the iterator keep Node's
   shape: prototype accessors (enumerable), `util.inspect.custom` and `Symbol.toStringTag`
   members, `URL.length` 1, subclassing, `ERR_INVALID_THIS` brand checks. Each holds its
   state in one private field: the context, or the params list `[context, name, value, …]`
   whose slot 0 is the context the params update. An open class (ADR 0200) has no payload
   to hold the parsed URL, and a sealed `#[native]` class has no JS prototype view, so
   neither gives Node's shape; a private field's cost is the engine's to cut, for every
   class at once.
4. **`internal:node/path`** holds every function of `path.posix` and `path.win32` as
   natives over UTF-16 code units (a POSIX function scans a Latin-1 string in place), so
   results match Node's to the unit, win32's `toLowerCase`/`toUpperCase` comparisons and
   negative `slice` ends included. A POSIX result equal to an argument is that argument.
   `format` (named `bound _format`, as Node's bound function is) reads the path object's
   properties in Node's order. `matchesGlob` runs `internal:fs/glob`, loaded on its first
   call as Node loads its glob module. `node:path` only arranges the two tables into
   Node's objects. `resolve`, `relative` and `toNamespacedPath` call `process.cwd()`
   (and win32 reads `process.env['=C:']`) through the process object, as Node's `path`
   does, so a replaced `process.cwd` is honoured.
5. **`node:querystring`** is `internal:node/querystring`: `escape`, `unescape`, `parse`,
   `stringify` and the bytes of `unescapeBuffer`, over UTF-16 code units. `parse` and
   `stringify` read `escape`/`unescape` from the module object at each call, as Node reads
   `QueryString.escape`, and run the built-in ones' Rust bodies directly; options are read
   as Node reads them, and a custom decoder that throws falls back to `unescape(s, true)`.
6. **Legacy `url`.** `Url` is Node's constructor with enumerable prototype methods;
   `Url.prototype.parse`, `format`, `parseHost` and `resolveObject` are natives taking
   `this`, which call `this.parseHost()`, `this.format()`, `rel.parse()` and
   `querystring.parse`/`stringify` through property lookup as Node does; `resolveObject`
   copies `this` with `Object.assign`'s semantics (symbols included) and builds its results
   with the `Url` constructor `node:url` exports. `resolve` stays TypeScript over them.
7. **`process.cwd()` is cached** per interpreter until x2 changes the process working
   directory: `os_state::change_process_cwd` (every `chdir`/`fchdir` from Python's `os`,
   `process.chdir`, any thread) bumps `os_state::process_cwd_changes()`, and the cache is
   keyed by a per-process base plus that count (so a restored heap image, ADR 0213, never
   reuses a directory from an earlier process). An interpreter with a private working
   directory (ADRs 0207, 0208) reads it from the interpreter. A child's own directory
   (`spawn`'s `cwd`) does not touch the parent's. Python's `os.getcwd()` keeps CPython's
   per-call `getcwd(2)`.
8. **Warnings as Node prints them.** `process.emitWarning` is Node's
   (`internal/process/warning.js`): argument forms and validation, `noDeprecation` and
   `throwDeprecation` read per call, and printing done by a default `warning` listener
   (`--trace-warnings`, `--trace-deprecation`, `--disable-warning`, `--redirect-warnings`,
   `--no-warnings`, `NODE_NO_WARNINGS`). `internal:options` is Node's `getOptionValue` over
   `NODE_OPTIONS` and the command line. `internal:node/warning` is Node's
   `isInsideNodeModules(frameLimit)`: among the innermost frames, the first that is not x2
   library code decides, by whether its file lies under `node_modules`. `url.parse`'s
   DEP0169 uses it, as `Buffer()`'s DEP0005 does.

## Consequences

- `node:url` loads without its 1,500 lines of parser or eager `node:buffer`/`node:querystring`
  imports; `node:path` loads without `py:os`/`py:posix`/`py:sys`.
- A C extension or addon calling `chdir(2)` directly is not seen by `process.cwd()` until
  x2 changes the directory itself; Node's cache has the same blind spot.
- `node:url` no longer imports `node:querystring` at load; the natives load it when
  `url.parse(…, true)` or `url.format` of a query object first needs it.
