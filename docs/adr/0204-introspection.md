# 0204 — Script-side JIT, bytecode and counter introspection

## Context

The CLI could print trace events, IR, assembly and bytecode, but a script could only reach
`bun:jsc`'s tier controls and counters and `_x2`'s bytecode inspection. Changing a recorder
or optimiser experiment meant rebuilding or launching another process. The same data is
already available inside the process. See [the design](../design/introspection.md) and
[the JIT contract](../contracts/jit.md#109-script-side-introspection-adr-0204).

## Decision

- Register `_jit` in Python and expose the same `#[native]` bodies in JavaScript through
  `internal:jit` and `x2:jit`. The `jit` crate owns their registration: `builtins` does not
  depend on `jit`. `_x2` adds bytecode and counter natives, also exposed through
  `internal:x2` and `x2:code`. The VM's internal namespace registry builds each namespace
  once per interpreter.
- Use the binding layer for errors and data conversion. Record keys are snake_case in Python
  and camelCase in JavaScript; string values do not change. Python tuples are JS arrays and
  `None` is JS `null`. Optional arguments are positional; omission, `None`, `null` and
  `undefined` select defaults. Faults map to Python `RuntimeError`, `LookupError`,
  `ValueError`, `TypeError` and JavaScript `Error`, `Error`, `RangeError`, `TypeError`,
  respectively. Existing guest exceptions propagate as-is.
- Refine the design's no-engine rule: the modules are registered even without an engine;
  `enabled()` and `tiers()` still answer, while other JIT calls raise `no JIT engine`.
  The `traces` statistic counts the current generation and `retired` is the engine's
  statistic, not a count of handles. `dump` and `retain` option reports use ordered kind
  strings, unset numeric knobs are null values, and `maxmcode` uses the CLI's 1–128 MiB
  range. The optimiser flags are `fold`, `cse`, `abc`, `fwd` and `dse`; `-sink` and `+sink`
  set and clear `nosink`, rather than introducing a separate flag.
- A `Trace` is a generation-qualified id, not a reference to native code. Resolve it afresh
  and fail at lookup once its generation has been freed. Snapshots copy native bytes out of
  engine state before guest allocation. Runtime switches apply to subsequent recordings,
  and retention requests apply at installation rather than recovering old data. The
  `layout()` report names its exit-stub stride `stride`. Before a
  flush, `off`, reinstall, capture or baseline compile/drop changes state during a recording,
  abort that recording with reason `introspection`.
- While enabled, the bounded queue receives every line through `Engine::dump_trace` whether
  or not it is printed. In addition to the seven structured kinds, unclassified lines are
  `note` records; records include the original text without `[jit] `. Overflow produces a
  single `dropped` record with a count. Start and install records use `trace_kind` for the
  trace's kind, distinct from the event's `kind`. Default hooks subscribe only to the seven
  structured kinds. The producing thread delivers callbacks from the VM poll, never from the engine or
  while recording. Queue data and callbacks are GC roots as needed.
- Use the existing IR text format for capture and root reinstall. Check structure and object
  constants before assembling against the original roots. Read bytecode listings back into
  verified code units; patches preserve instruction width and load a fresh code object.
  Read hardware and OS counters through PAL: task scope on macOS and Windows, thread scope
  on Linux, with explicit Windows thread cycle and time counters. Report a stable union of
  [counter keys](../contracts/builtins.md#bytecode-assembly-and-counters-adr-0204), leaving
  unavailable readings as `None`/`null`; `available` lists the keys with readings, using
  the enclosing record's key spelling. Keep `measure` for retired instructions, and use
  `measure_by`/`measureBy` to select a different counter without changing the interpretation
  of positional arguments. Both reject unavailable counters and call the body once
  unmeasured to absorb start-up and compilation before differencing two measured calls.

## Consequences

Scripts can inspect both tiers, change recording options and run IR or bytecode experiments
without rebuilding. Reports, event queues and retained listings are not inputs to JIT
heuristics. Retention consumes memory, event capture has bounded storage, and hooks can
run guest code and raise at a poll. Neither IR checks nor bytecode verification establish
semantic correctness: edited code can miscompile or crash (ADR 0203 supplies diagnostics).
Counter scopes differ between hosts, so raw counts are not interchangeable. Side-trace
reinstall, typed native code injection and object layout probes are outside this decision.

## Evidence

LuaJIT's `jit.util`, `jit.opt.start` and `jit.attach` supply the script-side model. x2's IR
already has a text reader and writer, the CLI already emits annotated native listings, and
bytecode verification and loading already operate on code units. The design specifies CLI
cross-checks for JIT reports, IR and bytecode round trips, and comparisons with the existing
instruction-count tool.
