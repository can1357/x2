# Frames, calls and exceptions

Covers frames, calls and exceptions.

Crates that must obey this contract: `abi`, `compiler`, `vm`, `objects`, `gc`, `builtins`.

Supporting research: `reports/06-calls-control.md` §3–4; `reports/04-gc-memory.md` §4. This contract wins wherever research disagrees.

One value stack per thread: a single reserved virtual region (64 MiB, guard page) that **never moves**. `BASE` pointers stay valid for the life of a frame.

```text
BASE-4  caller_base   raw *mut Value
BASE-3  ret           raw *const u32 into the caller's code, low 2 bits = kind
                      0 PY  1 ENTRY (return to Rust)  2 GEN  3 CONT (reserved)
BASE-2  func          Value: the function being run
BASE-1  info          raw: ret_dst u16 | flags u16 | nargs u32 (below 2^31)
BASE+0… parameters, other locals, then temporaries; `Code.framesize` slots
```

- **F1** Every word on the stack is a valid `Value` bit pattern for the scanner. Raw header words keep bit 63 clear, so they read as floats. The GC scans `[stack_start, top)` linearly, where `top = th.base + code(th.base[-2]).framesize`, then fills `[top, high_water)` with `None` so stale slots can never dangle (LuaJIT `gc_traverse_thread` does the same).
- **F2** Calls are zero-copy. The compiler evaluates the callee into slot `B-2` and the arguments into `B…B+n-1`, leaving `B-4, B-3, B-1` free. The call handler writes the three raw words and sets `BASE += B`. At a call, no live caller temporary sits at or above `B-4`.
- **F3** `ENTER` is the first instruction of every code object. It checks stack space, sets non-parameter locals to Unbound, and is the hook point for tracing and (later) hot counters. Call handlers only bind arguments and write the header.
- **F4** `RETURN` writes the result to `caller_base[ret_dst]`, restores `BASE = caller_base`, `PC = ret`, `KBASE = func(caller_base[-2]).kbase`.
- **F5** Python→Python calls never recurse on the native stack. Rust helpers that must call Python (dunder fallbacks, `sorted(key=…)`) call `vm::call`, which pushes an ENTRY frame above `top` and runs a nested driver. The recursion and native-stack caps raise `RecursionError` for an incoming Python frame and `RangeError` for an incoming JavaScript frame. Kind `CONT` is reserved so hot dunders (`__init__`, `__eq__`, `__iter__`/`__next__`) can become continuation frames.
- **F6** `LOAD_METHOD A` writes the function to `R[A]` and the receiver or `NoSelf` to `R[A+2]`. `CALL_METHOD` with a receiver calls with `n+1` arguments; with `NoSelf` it builds the header one slot higher (`BASE = B+1`) instead of moving arguments. When the site has keyword names, they name only the trailing explicit arguments; the staged receiver is always positional.
- **F7** Argument binding: `fast_arity` match takes the exact-positional path (`receiver_arity` when the call's receiver leads the values, which also admits `JavaScript` code whose slot 0 is `this`). Everything else (keywords, defaults, `*args`, `**kwargs`, keyword-only, positional-only) goes to one binder in Rust, which is the only implementation of Python's binding rules.
- **F8** Generators and coroutines own a saved slot array. Resume copies it onto the stack above `top` as a GEN frame; yield copies it back. Generator code keeps its generator object in local slot 0. This is deliberately simple; revisit only if profiles show the copy.

## Local views

A [virtual tuple local](../adr/0229-virtual-tuple-locals.md) has a public name but stores its
components in hidden fixed slots. These slots are scanned, copied into generator images and
kept in popped frame snapshots like other fixed locals. `frame.f_locals` and frame snapshots
(`locals()`, `vars()` without an argument, and argument-less `dir()` for the names) omit the
component names. The named local is unbound until component zero is bound; reading a bound
local materializes a fresh tuple. Writing through `frame.f_locals` is allowed only with a
tuple of the recorded arity, whose items replace the components. Other values raise
`TypeError`.

Exceptions (report 06 §4.5):

- Python exceptions are never Rust panics or native unwinding. Helpers return `Value::ERR` with the exception in `th.exc`; handlers return `Ctl::Raise`.
- Each `Code` has a sorted table of `{start, end, target, exc_dst, …}` (24 bytes per entry) keyed by instruction-start PC. Entering `try` costs nothing.
- The unwinder looks up the faulting PC, jumps to the handler or pops the frame and repeats with `ret - call_length`.
- Tracebacks are `(code, pc)` pairs, materialized lazily.
- Internal `Missing` and iterator-exhausted results let `dict.get`, `getattr(o, n, d)`, `hasattr` and `for` loops over builtin iterators finish without creating an exception object.
