# Bytecode, code objects, caches and verification

Covers bytecode, code objects, caches and verification.

Crates that must obey this contract: `abi`, `compiler`, `vm`, `objects`, `gc`.

Supporting research: `reports/08-bytecode.md` §4; `reports/00-synthesis.md` §3.4. This contract wins wherever research disagrees.

**Format** (report 08 §4.1), LuaJIT's field order:

```text
ABC   op | A << 8 | C << 16 | B << 24        A, B, C: 8 bits
AD    op | A << 8 | D << 16                  D: 16 bits; AJ = AD with signed D (jump, in words)
X     a raw u32 payload word belonging to the previous instruction
```

- Registers are frame slots. Results go to an explicit destination. Constants are `K[i]`.
- Each opcode has a fixed number of `X` words (0 or 1). Handlers know it statically. Jumps are relative to the next instruction.
- `WIDE` (opcode 0) prefixes one instruction and supplies the high bytes of A/B/C or D. Its handler decodes both words and runs the operation's generic implementation through a slow path; normal handlers never see wide operands. A stdlib census found 6 of 97,271 code objects need it (report 08 §4.3).
- An ABC table index above 65,535 uses `WIDE32`, an ABC widening prefix plus a word
  carrying the top 16 bits of B and C. It uses the same cold handler. Register and
  window operands remain 16 bits; a frame may have up to 65,536 slots.
- AD's D operand already widens to 32 bits (including global-site, name and constant
  indices). X operands, including item and call sites, are always 32 bits.
- PC means the offset of the first word of an instruction, including any prefix.
- Serialized form is little-endian canonical words; never quickened state.

**Opcode authority.** `crates/abi/src/opcodes.rs` is the single source of truth for opcode numbers and operand modes. `reports/08-bytecode.md` §4.4 is the table it was transcribed from.

**Opcode set.** The normative table is report 08 §4.4. It is transcribed into one declarative macro in `crates/abi/src/opcodes.rs` (name, number, operand modes, X count, family) that generates the enum, the mode table, the disassembler rows and both dispatch tables.

```text
00       WIDE
01-0f    NOP MOVE CLEAR LOAD_CONST LOAD_SMALLINT LOAD_NONE LOAD_BOOL LOAD_LOCAL DELETE_LOCAL
         LOAD_CELL STORE_CELL DELETE_CELL CELL_REF MAKE_CELL MAKE_FUNCTION
10-1e    LOAD/STORE/DELETE_GLOBAL  LOAD/STORE/DELETE_NAME  LOAD/STORE/DELETE_ATTR  LOAD_METHOD
         GET/SET/DEL_ITEM  GET/SET_ITEM_K
1f-2d    POS NEG INVERT NOT BOOL  CMP_EQ NE LT LE GT GE IS IS_NOT IN NOT_IN
2e-36    BR_TRUE BR_FALSE JMP BR_CMP_VV BR_CMP_VK GET_ITER ITER_NEXT GET_AITER AITER_NEXT
37-47    YIELD GET_AWAITABLE SEND RESUME RETURN RETURN_NONE RAISE RERAISE EXC_ENTER EXC_LEAVE
         EXC_MATCH EXC_GROUP_SPLIT EXC_GROUP_MERGE WITH_ENTER WITH_EXIT ASYNC_WITH_ENTER/EXIT
48-62    BUILD_LIST TUPLE SET DICT STR SLICE  LIST_APPEND SET_ADD DICT_SET  LIST_EXTEND SET_UPDATE
         DICT_UPDATE DICT_MERGE  UNPACK UNPACK_EX FORMAT_VALUE  IMPORT_NAME/FROM/STAR
         LOAD_BUILD_CLASS ASSERT_FAIL MATCH_SEQUENCE/MAPPING/KEYS/CLASS GET_LEN COPY_RANGE
63-66    CALL CALL_KW CALL_METHOD CALL_EX            (2 words: X = call-site index)
67       ENTER                                        (added by this plan, §2.5, [frame entry contract](frames-calls.md))
70-7c    ADD SUB MUL MATMUL TRUEDIV FLOORDIV MOD POW LSHIFT RSHIFT AND XOR OR  — VV form
80-8c    same, VK   (R op K)          90-9c  same, KV (K op R)
a0-ac    same, in-place VV            b0-bc  same, in-place VK
bd       TRY_COUNT_RANGE_BIT                         (guarded comprehension count; codegen.md §2.2.8)
d0-dd    quickened forms: LOAD_ATTR_SLOT/DICT, STORE_ATTR_SLOT, LOAD_GLOBAL_CACHED,
         CALL_PY_EXACT, CALL_NATIVE, CALL_METHOD_PY_EXACT, GET_ITEM_LIST_INT/TUPLE_INT/DICT,
         ITER_NEXT_LIST/TUPLE/RANGE, LOAD_METHOD_FUNC
e0-ef    reserved for JIT entry forms         f0-f5  JS quickened forms
f6       CMP_K                            f7-f8  JS_BINOP_INT_ADD/SUB
f9-fa    IADDVK_ONE/ISUBVK_ONE            fb     CALL_METHOD_LEAF
fc       WIDE32                           (two-word prefix for full-width ABC table indices)
fd-ff    reserved for instrumentation
```

The JS compiler also uses flag-selected constant operands. `JS_BR_CMP_K` is `JS_BR_CMP`
with bit 4 of C set: B indexes the constant pool, not the frame. Bit 5 selects a constant
on the left. `JS_BINOP_KV` is `JS_BINOP_K` with the constant-left flag in its X word.
Both retain source operand order for coercion; neither requires a temporary register for
the constant. The verifier, liveness analysis and disassembler use the decoded operand roles.

A read of an unexported module-level `const` with a primitive literal initializer compiles
to that constant (so to these operand forms) when no code can observe the binding
uninitialized: every read that follows the declaration, and reads in hoisted function
declarations when the `const` is in the module's inert prefix (only function declarations,
imports, empty statements, string-literal statements and earlier such declarators precede
it) and the module exports no function declaration (`export function`, `export default
function`, a local `export { … }` list), which an import cycle could call before the body
runs. Scripts never fold, and a `const` that any function writes or passes to direct `eval`
keeps its cell for every use.

Changes to report 08 made here:

1. `ENTER` (0x67) exists; every code object starts with it.
2. `WIDE` executes through a slow path instead of re-dispatching.
3. Add template-string support for 3.14 (`BUILD_TEMPLATE`, `BUILD_INTERPOLATION` in the free 0x68-0x6f range) and whatever PEP 649 needs.
4. Caches may hold raw object pointers (the heap doesn't move); the owning `Code` traces them.

**Hot-path shapes** (the LuaJIT lessons):

- `LOAD_ATTR`, `STORE_ATTR`, `LOAD_METHOD`, `LOAD_GLOBAL` are one word. The operand is a cache-site index; the interned name lives in the site record.
- Compare-and-branch is one instruction, `BR_CMP_VV/VK A,B,C + X:J32`. `C` = comparison id (EQ, NE, LT, LE, GT, GE, IS, IS_NOT, IN, NOT_IN) with bit 7 = branch-if-false. On `BR_CMP_VK`, bit 4 selects `K[B] op R[A]`.
  - Int and float fast path must not switch on the id. Compute `ord` = 0 less, 1 equal, 2 greater, 3 unordered, then `taken = (MASK[id] >> ord) & 1 ^ sense` with `MASK` = EQ `0b0010`, NE `0b1101`, LT `0b0001`, LE `0b0011`, GT `0b0100`, GE `0b0110`.
  - Standalone `CMP_*` keeps the rich-comparison result object; only the branch form truth-tests. `CMP_K A,B,C + X:flags` uses `R[B] op K[C]`, or `K[C] op R[B]` with bit 4 set. Its flags cannot select a branch sense.
- Terminal `in`/`not in` against a list or tuple display with one to eight unstarred items
  and at least one nonconstant item uses no container builder. The compiler stages the
  needle and every item left to right, then branches on identity or on the truth of
  `item == needle` in item order. Conditions branch directly; value contexts select `True`
  or `False`. All-constant displays still use a constant operand. The code object's
  `membership` table records each such region; `dis` presents it as `BUILD_TUPLE n`,
  `CONTAINS_OP` and, in a condition, the conditional jump
  ([ADR 0230](../adr/0230-dis-presents-lowered-membership.md)).
- Arithmetic handlers carry inline fast paths for INT×INT ([integer overflow contract](value.md)) and float×float, then call the generic protocol helper. `x + 1` compiles to `ADDVK`; small literals load with `LOAD_SMALLINT`.
- `for` loops: `GET_ITER`, then `ITER_NEXT W,Riter + X:J32` at the loop bottom jumping back to the body. No `range` special-casing at compile time (`range` can be rebound); quickening specialises on the actual iterator type.
- `while` loops are rotated so the conditional branch is the back-edge.
- f-strings: format each piece, then one `BUILD_STR n`.
- `and`/`or` return an operand through value-carrying branches; never materialize a bool.

**Code object:**

```text
Code (GC object): argcount, kwonly, posonly, flags, nlocals, framesize, names, qualname, filename
  canon:  *const u32   immutable canonical words (what the verifier, disassembler, cache file and a JIT read)
  words:  *mut u32     execution copy; quickening rewrites the opcode byte in place
  kblock: KBASE points at K[0]; fixed negative slots hold
          kbase[-1] iter cache, [-2] item cache, [-3] call cache, [-4] global cache, [-5] attr cache, [-6] Code
  exception table, position table (line, end line, column, end column per instruction; PEP 657)
  slots[]: name of each fixed frame slot
  virtual_tuples[]: (named slot, first hidden component slot, arity), in named slot order
  membership[]: (start PC, end PC, jump target PC, items | not-in | condition | jump-if-true bits), ascending
  loops[]: loop-header PC of every loop, plus hot[]: u16 counters (reserved for the JIT)
```

A [virtual tuple local](../adr/0229-virtual-tuple-locals.md) keeps its name and an unbound
slot; its one to eight components occupy consecutive hidden fixed slots. The bytecode reads
and writes these components with `MOVE`. Canonical listings include the `virtual_tuples:`
section when the table is nonempty, and assembly, the code cache, `co_code` and `code.replace`
preserve it.

The `membership:` listing section lists each lowered membership test in a small display
(codegen.md §2.2.3) as `START..END ITEMS in|not_in`, a condition's followed by
`if_true TARGET` or `if_false TARGET`. Execution, the JIT, tracing, `f_lasti` and line events
never read the table; `dis` presents each region as CPython's instructions
([ADR 0230](../adr/0230-dis-presents-lowered-membership.md)). The verifier requires each
region to start with a compare-and-branch, span at least three words, end on an instruction
start, follow the previous region and jump to an instruction start, and no jump from outside
and no exception-table boundary to land inside it. Assembly, the code cache, `co_code` and
`code.replace` preserve the table.

**Inline caches**: five per-kind arrays (attr, global, call, item, iter) indexed by the operand. Each record keeps an immutable name/aux index and mutable guards. Guard rules are in `reports/00-synthesis.md` §3.4: attribute hit = type `version` + layout check; global hit = dict identity + `keys_version`, then reload the live value. Monomorphic only. A site that keeps missing reverts to the generic opcode.

**Quickening:** only the low byte of the first word changes, within a family declared in the opcode table. Guards run before any visible effect; a miss runs the canonical operation once. `--no-quicken` and `--deopt-stress` (randomly fail guards) are test modes.

**Verifier** (mandatory, runs on every code object in debug builds and on anything loaded from disk): operand ranges, jump targets on instruction starts, X words present, call windows inside the frame, `ENTER` first, exception-table ranges.
