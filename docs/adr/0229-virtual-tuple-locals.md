# 0229 — Virtual tuple locals

## Context

A small tuple built and consumed in a function loop is allocated by the interpreter and
baseline compiler even when the tracing JIT can sink it. The tuple may also have to appear
in a frame's locals while the frame runs, after it returns, or while it is suspended.

## Decision

Scalar-replace a function fast local when each binding is a single-target assignment of an
unstarred tuple display of the same arity (one to eight), and each read is a literal
in-range subscript or the full right-hand side of fixed unpacking of that arity. Parameters,
cells, globals, nonlocals and captured names are not eligible. The compiler must prove a
binding reaches every read; otherwise it emits the ordinary tuple operations.

Keep the original slot unbound and reserve consecutive hidden fixed slots for the tuple's
components. Evaluate the tuple items left to right before updating its components. Unpacking
reads the components before storing its targets in Python's order. No new bytecode is
required: the compiler moves values between registers. The code object preserves the named
slot, first component slot and arity through disassembly and reassembly, serialization and
`code.replace`.

Frame locals reconstruct a fresh tuple when component zero is bound, including in the
popped slot copy used by tracebacks and a suspended generator's image. This deliberately does
not preserve the tuple's identity across reads through introspection. A proxy accepts a tuple
of the recorded arity and writes its items to the component slots; arbitrary write-through
is refused with `TypeError`. Components do not appear in local-name views. A debugger line
jump that initializes unbound locals fills a virtual tuple with `None` components rather than
writing `None` to the named slot.

## Evidence

On arm64, `_x2.measure` counted 352 interpreter and 226 baseline instructions per iteration
for `p = (i, i + 1); t += p[0]`, against 130 and 61 for `t += i`. The tracing JIT with
sinking enabled took 6 instructions for the tuple loop; disabling sinking raised that to 53.
