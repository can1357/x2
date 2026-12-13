# 0230 — `dis` presents lowered membership tests as CPython compiles them

## Context

The compiler lowers `x in (a, b)` and `x not in [a, b]` with one to eight unstarred items, at
least one of them nonconstant, to staged item loads and a chain of `BR_CMP` identity and
equality checks instead of building the container (codegen.md §2.2.3). The `dis` view of
[ADR 0094](0094-dis-views-x2-code-in-cpython-opnames.md) presents each x2 instruction as the
CPython instruction that performs the same operation, so the chain showed as `IS_OP`,
`COMPARE_OP ==` and conditional jumps where CPython shows `BUILD_TUPLE n` and `CONTAINS_OP`.
Tools and tests that read instruction streams (test_peepholer's list-to-tuple folding,
`compiler_peephole_folds.py`) saw an optimisation CPython does not make and missed the one it
does.

## Decision

Keep the lowered code and record each lowered test in the code object's `membership` table:
the PCs `[start, end)` from the chain's first compare-and-branch to the end of the chain (in a
condition) or of the loads of the `True`/`False` result (in a value context), the item count,
`in` or `not in`, and in a condition the sense and target of the jump CPython compiles after
`CONTAINS_OP`. The emitter computes the jump from the chain's last branch after jump
optimisation (inversion over a `JMP`, threading, exit copies): the region jumps to that branch's
target exactly when the test's result equals the branch's sense.

The table travels with the code unit like the virtual tuples of
[ADR 0229](0229-virtual-tuple-locals.md): canonical listings (`membership:` section, parsed by
`_x2.assemble`), the code cache and `marshal` (`compiler::cache` format 17), `co_code` (wire tag
`x2w\x05`, the table right after the words) and `code.replace`. The verifier rejects regions
that do not start with a compare-and-branch, span fewer than three words, end off an
instruction start, overlap, have more than eight items or jump off an instruction start, and
code whose jumps from outside a region or whose exception-table boundaries land inside one.

`dis` presents a region with three rows on its first words, after the staged loads that
precede it and that it presents as usual:

- `BUILD_TUPLE n` at the region's first offset, so jumps to the test resolve to it;
- `CONTAINS_OP 0` (`in`) or `1` (`not in`) at the next word, owning the whole region: the
  `-->` mark of `lasti` and `_remote_debugging`'s opcode of a frame stopped in an equality
  check are `CONTAINS_OP`, the instruction that runs `__eq__` in CPython;
- in a condition, `POP_JUMP_IF_TRUE`/`POP_JUMP_IF_FALSE` to the recorded target at the word
  after that.

The other instructions of the region do not appear. `get_instructions`, `Bytecode`,
`disassemble`, labels and `findlabels` (which reads the table from `co_code`) agree; each row
reports the `co_positions()` entry of its word.

Execution, the baseline compiler, the JIT, tracing, `f_lasti`, line events, `co_lines()`,
`co_positions()` and `co_linetable` keep describing the real instructions: one position per
word, `offset // 2` indexing `co_positions()` as on CPython.

## Evidence

CPython 3.15.2 compiles every such test to the item loads, `BUILD_TUPLE n` (a list display
becomes a tuple, `optimize_lists_and_sets`), `CONTAINS_OP` and in a condition one conditional
jump. `crates/cli/tests/data/dis_membership_regions.py` prints the same output under x2 and
CPython 3.15.2 for tuple and list displays, `in` and `not in`, condition and value contexts,
one, eight and nine items, mixed constant items, comprehensions, `while`, `assert`, nested
functions, lambdas, chained comparisons, and copies through `code.replace`, `types.CodeType`
and `marshal`.

## Consequences

- `compiler_peephole_folds.py`'s `x in [a, b]` shows `BUILD_TUPLE 2` and `CONTAINS_OP 0`.
- The rows carry the comparison's positions, not the display's span CPython gives
  `BUILD_TUPLE`.
- A condition's jump sense follows x2's layout (a rotated `while` jumps back to the body on
  true; CPython 3.15 jumps out on false), as for every other branch of the view.
- Displays that CPython's AST optimiser folds to a constant but x2's bounded literal folding
  (codegen.md §2.2.1) does not, such as `x in [__debug__, 1]`, show the staged loads and
  `BUILD_TUPLE`, as they did before the lowering.
- Editing a listing's instructions without updating its `membership:` section fails
  verification or misplaces the presented rows; the section is part of the listing.

## Alternatives rejected

- Recognising the chain by its shape in `dis_view`: user code such as `x is a or x == a`
  compiles to a similar chain, which CPython does not present as `CONTAINS_OP`.
- A hidden bytes constant with a code flag, as branch hints are recorded: it would show in
  `co_consts`, which CPython code does not have, and `code.replace(co_consts=...)` would drop it.
- Undoing the lowering: the chain avoids allocating the container on every test.
