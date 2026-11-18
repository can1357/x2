# Use annotations to select numeric fast paths

Start with the ARM64 baseline compiler, not AOT. Let a parameter annotation nominate a fast path; let the actual argument admit the call to it. No new Python syntax or type enforcement.

```python
def lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t
```

Today the [baseline arithmetic emitter](../../crates/jit/src/baseline/arm64.rs) (`Compiler::arith`) loads both operands, tests their tags, selects integer or floating-point arithmetic and stores the result for each operator. For `lerp`, the opportunity is to check three arguments **once**, then subtract, multiply and add in FP registers. The return annotation isn't needed: the result follows from the guarded operands. The [tracing recorder](../../crates/jit/src/record/arith.rs) already specializes from actual values; feeding it the same types after recording isn't the first target.

## Implementation order

1. **Carry a hint, not a Python object.** The [annotation compiler](../../crates/compiler/src/definition/annotate.rs) already sees the parameter AST before it emits `__annotate__`. On the *function body's* `CodeUnit`, record which positional parameter slots are spelled `float`; leave other forms alone. Preserve this optional metadata in the [code cache](../../crates/compiler/src/cache.rs) (bump its format), the [VM code loader](../../crates/vm/src/code.rs) and the [reverse conversion](../../crates/vm/src/code/unit.rs). Never evaluate an annotation, resolve an alias, or read the annotations dictionary to optimize a call. If `float` was shadowed, the hint may be unhelpful but is still safe.
2. **Consume it in one place.** When the existing baseline tier decides to compile an eligible function, emit a guarded alternative for a straight-line return expression over hinted parameters, float constants and `+`, `-`, `*`. Start at the ordinary bound-argument entry. On a tag miss, branch to the unchanged baseline body *before doing any work*. Keep the ordinary bytecode-to-PC map: an interpreter resume must not jump into the middle of code that assumes the entry guards ran. Reuse the existing return path and float representation; keep Python's operation order (no fused multiply-add). Skip calls, branches, exception handlers and resumable functions in this first pass. Don't turn the baseline on by default or compile cold code just because it is annotated.
3. **Decide from one workload.** Drive `lerp` from a Python loop; run the same annotated source with hint use off/on, first with the baseline tier alone and then with tracing enabled. Check the generated loop/callee: are the repeated tag tests and intermediate frame stores actually gone? Check a float subclass with an overridden operator takes the ordinary path. Report whole-workload time, not just native instruction counts. If the win disappears with tracing, describe it as a baseline-tier win; don't claim a warmed-JIT gain. Before growing the feature, also try selecting the same fast path from observed arguments on unannotated code.

If that pays, extend the same machinery to immediate `int` expressions with overflow fallback, then to straight-line regions of larger functions. Don't add typed container storage, a second backend, or a Python type checker to deliver the first case.

## Measured (2026-11-18, w37-linux, x86-64, instructions retired)

`lerp` above called 2,000,000 times from a Python loop (`target/scratch/Baseline4/ann/`),
against the same program with the body reduced to `return a` (`noarith`) and with the call
removed (`nocall`):

| program | interpreter | baseline tier | tracing JIT | JIT + tier |
|---|---|---|---|---|
| lerp | 901 M | 644 M | 162 M | 162 M |
| noarith | 689 M | 506 M | 162 M | 162 M |
| nocall | 348 M | 302 M | 162 M | 161 M |

- Under the baseline tier the three arithmetic templates cost 138 M, 69 instructions per call
  (tag tests, the int/float selection and a frame store per operator). A guarded float path
  removes at most that: an upper bound of 21 % of the tier's instructions for this program,
  less the three entry guards and the result's store.
- Under the tracing JIT (the default from 2026-11-18) the trace already specialises the
  arithmetic and inlines the call: `lerp`, `noarith` and `nocall` run the same 162 M. The
  hint would give nothing there.

Decision: not implemented. The case it serves (float-heavy straight-line functions with the
JIT off) is narrow, the gain is bounded by the figure above, and the default configuration
already gets the whole effect from the trace.
