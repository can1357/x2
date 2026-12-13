# 0094 — `dis` presents x2 code in CPython's instruction vocabulary

## Context

ADR 0011 keeps CPython bytecode off x2 code objects; ADR 0081 made `dis.dis` print the
`_x2.dis` register listing and left `dis.get_instructions`, `dis.Bytecode` iteration,
`dis.findlabels` and the private scanners `dis._find_imports`/`dis._find_store_names` raising
`NotImplementedError` through `code._varname_from_oparg`. The middle sweep of CPython 3.15.2's
test suite showed what that costs: `pdb` sets function-name breakpoints with
`dis.get_instructions` (the line after `RESUME`, 21 failures in test_pdb), `modulefinder` finds
imports with `dis._find_imports` (16 of 18 tests), `inspect.getclosurevars` reads
`LOAD_GLOBAL`/`LOAD_ATTR` instructions (9 tests), and test_lazy_import, test_patma and
test_positional_only_arg read instruction streams or `dis.dis` text. Third-party code does the
same: cloudpickle's `_walk_global_ops` compares `instr.opcode` with `opcode.opmap['LOAD_GLOBAL']`
and friends to find the globals a pickled function needs.

Two facts constrain the design:

- `opcode` and `dis` are CPython's unmodified `Lib` files. `opcode.opmap` comes from the stdlib's
  `_opcode_metadata.py`, and `dis.py` reads about thirty CPython opnames out of it when it is
  imported (`opmap['CONVERT_VALUE']`, `opmap['LOAD_FAST_BORROW_LOAD_FAST_BORROW']`, ...). An
  `opcode.opmap` describing x2's opcodes would stop `dis` from importing.
- A second opcode numbering in one process misleads silently: an `Instruction` whose `opcode` is
  an x2 number compared with `opcode.opmap` numbers matches the wrong operations (cloudpickle
  would collect the operands of `ASSERT_FAIL`, x2's 0x5c, as globals).

x2's bytecode is register-based and private; producing CPython's stack bytecode
byte for byte is a non-goal.

## Decision

`dis` describes x2 code objects as a **view**: one `dis.Instruction` per x2 instruction (two
where one x2 instruction performs two CPython operations), named with the CPython 3.15
opname that performs the same operation, so `opname`, `opcode` (`dis.opmap[opname]`),
`dis.hasjump`/`hasconst`/`hasname`/`haslocal`/`hasfree`, `opcode.opmap` and
`Instruction.baseopname` all agree. `opcode` keeps describing CPython 3.15.2 (ADR 0011).

**Units.** An x2 code word is one code unit of two bytes: an instruction's `offset` is
`2 * pc`, as `f_lasti`, `tb_lasti` and `sys.monitoring` offsets already are. `co_lines()` now
reports its ranges in the same unit (it used four bytes per word before, so `pdb`'s
`lasti2lineno` and `bdb`'s monitoring line lookup compared offsets in different units).
`co_positions()` stays one entry per word, so `offset // 2` indexes it as on CPython.

**Instructions.** For each instruction of the canonical words:

- `offset` and `start_offset` are the offset of the instruction's first word (its `WIDE`
  prefix when it has one: jumps target that word). An x2 instruction that performs two
  CPython operations places the second at the offset of
  its X word (`BR_CMP_VV` → `COMPARE_OP` + `POP_JUMP_IF_FALSE`/`TRUE`; `FORMAT_VALUE` with a
  conversion → `CONVERT_VALUE` + `FORMAT_SIMPLE`/`FORMAT_WITH_SPEC`).
- `arg` is encoded as CPython encodes it, and `argval`/`argrepr` come from `dis`'s own
  `ArgResolver` given `co_consts`, `co_names`, `code._varname_from_oparg` and the labels:
  constants by index into `co_consts`, names by index into `co_names` with CPython's flag bits
  (`LOAD_GLOBAL` `<< 1`; `LOAD_ATTR` `<< 1 | method`; `LOAD_SUPER_ATTR` `<< 2 | two_args << 1 |
  method`; `IMPORT_NAME` `<< 2 | lazy | eager << 1`, printed `foo + lazy`), locals and cells by
  CPython's fast-locals-plus index, comparisons as `cmp << 5 | mask`, binary operators by
  `_nb_ops` index, jumps by the relative displacement whose `ArgResolver`/`jump_target` decoding
  (cache entries included) yields the target's offset. Stack positions, which registers do
  not have (`COPY`, `LIST_APPEND`, `MAP_ADD`, ...), are 1; `GET_ITER` is 3 for `yield from`
  and 0 otherwise, as CPython 3.15 emits it.
- `positions` is the word's `co_positions()` entry; `starts_line`/`line_number` follow
  `findlinestarts` (shifted by `first_line`); `label` numbers jump targets and exception-table
  boundaries in offset order, as `_make_labels_map` does; `cache_info` is `None`.
- The prologue keeps CPython's order: `ENTER`, the `MAKE_CELL`s after it and a resumable code
  object's `RESUME START` are presented as the `MAKE_CELL`s, then `RETURN_GENERATOR` for
  generators and coroutines, then `RESUME 0`, over the same offsets. The instruction after
  `RESUME` is the first one of the body, which is what `pdb.find_first_executable_line` needs.

The mapping (x2 canonical opcode → CPython opname; quickened forms never appear because the
view reads the canonical words):

| x2 | CPython |
|---|---|
| `NOP`, `LOAD_CONST`, `GET_ITER`, `GET_AITER`, `GET_AWAITABLE`, `SEND`, `MAKE_CELL`, `MAKE_FUNCTION`, `LOAD_BUILD_CLASS`, `LOAD_LOCALS`, `GET_LEN`, `MATCH_SEQUENCE`, `MATCH_MAPPING`, `MATCH_KEYS`, `MATCH_CLASS`, `BUILD_LIST`/`TUPLE`/`SET`/`SLICE`, `BUILD_TEMPLATE`, `BUILD_INTERPOLATION`, `LIST_APPEND`, `SET_ADD`, `LIST_EXTEND`, `SET_UPDATE`, `DICT_UPDATE`, `DICT_MERGE`, `UNPACK_EX`, `IMPORT_NAME`, `IMPORT_FROM`, `CALL`, `CALL_KW`, `RERAISE`, the name and global ops, `LOAD_FROM_DICT_OR_GLOBALS`, `LOAD_FROM_DICT_OR_DEREF` | same name |
| `MOVE` | `STORE_FAST` into a named local, else `LOAD_FAST` from one, else `COPY 1` |
| `CLEAR` | `DELETE_FAST` of a named local, else `POP_TOP` |
| `LOAD_LOCAL`, `DELETE_LOCAL`, `CELL_REF` | `LOAD_FAST_CHECK`, `DELETE_FAST`, `LOAD_FAST` |
| `LOAD_CELL`, `STORE_CELL`, `DELETE_CELL` | `LOAD_DEREF`, `STORE_DEREF`, `DELETE_DEREF` |
| `LOAD_SMALLINT`, `LOAD_NONE`, `LOAD_BOOL`, `LOAD_COMMON_CONST` | `LOAD_SMALL_INT`, `LOAD_COMMON_CONSTANT` |
| `LOAD_METHOD`, `LOAD_SUPER_METHOD` | `LOAD_ATTR`, `LOAD_SUPER_ATTR` with the method bit |
| arithmetic `*VV`/`*VK`/`*KV`, in-place `I*`, `GET_ITEM`, `GET_ITEM_K` | `BINARY_OP` |
| `SET_ITEM`, `SET_ITEM_K`, `DEL_ITEM` | `STORE_SUBSCR`, `DELETE_SUBSCR` |
| `POS`, `NEG`, `INVERT`, `NOT`, `BOOL` | `CALL_INTRINSIC_1 INTRINSIC_UNARY_POSITIVE`, `UNARY_NEGATIVE`, `UNARY_INVERT`, `UNARY_NOT`, `TO_BOOL` |
| `CMP_EQ` … `CMP_GE`, `CMP_IS`/`CMP_IS_NOT`, `CMP_IN`/`CMP_NOT_IN` | `COMPARE_OP`, `IS_OP`, `CONTAINS_OP` |
| `BR_TRUE`, `BR_FALSE`, `JMP` | `POP_JUMP_IF_TRUE`, `POP_JUMP_IF_FALSE`, `JUMP_FORWARD`/`JUMP_BACKWARD` |
| `BR_CMP_VV`, `BR_CMP_VK` | the comparison, then the conditional jump; `is None`/`is not None` against the constant `None` is one `POP_JUMP_IF_NONE`/`NOT_NONE` |
| a lowered membership region (codegen.md §2.2.3) | `BUILD_TUPLE n`, `CONTAINS_OP`, and in a condition the conditional jump, over the region's first words ([ADR 0230](0230-dis-presents-lowered-membership.md)) |
| `ITER_NEXT`, `AITER_NEXT` | `FOR_ITER`, `GET_ANEXT` |
| `YIELD`, `RETURN`, `RETURN_NONE` | `YIELD_VALUE` (arg 1 when delegating), `RETURN_VALUE` |
| `RAISE`, `ASSERT_FAIL` | `RAISE_VARARGS` |
| `EXC_ENTER`, `EXC_LEAVE`, `EXC_MATCH`, `EXC_GROUP_SPLIT`, `EXC_GROUP_MERGE` | `PUSH_EXC_INFO`, `POP_EXCEPT`, `CHECK_EXC_MATCH`, `CHECK_EG_MATCH`, `CALL_INTRINSIC_2 INTRINSIC_PREP_RERAISE_STAR` |
| `WITH_ENTER`, `WITH_EXIT`, `ASYNC_WITH_ENTER`, `ASYNC_WITH_EXIT` | `LOAD_SPECIAL` `__enter__`, `__exit__`, `__aenter__`, `__aexit__` |
| `BUILD_DICT`, `BUILD_STR`, `DICT_SET`, `UNPACK` | `BUILD_MAP`, `BUILD_STRING`, `MAP_ADD`, `UNPACK_SEQUENCE` |
| `FORMAT_VALUE` | `CONVERT_VALUE` (with a conversion), then `FORMAT_SIMPLE`/`FORMAT_WITH_SPEC` |
| `IMPORT_STAR` | `CALL_INTRINSIC_1 INTRINSIC_IMPORT_STAR` |
| `CALL_METHOD`, `CALL_EX` | `CALL`, `CALL_FUNCTION_EX` |
| `COPY_RANGE` | `COPY` |
| `ENTER`, generator `RESUME` | `RESUME 0` / `RETURN_GENERATOR` (prologue above) |
| `TRY_COUNT_RANGE_BIT` | `NOP` |

**Entry points.** After the stdlib's `dis.py` executes, `_x2._install_dis` (the loader hook of
ADR 0081) replaces `dis.get_instructions`, `dis.disassemble` (and its alias `dis.disco`),
`dis.Bytecode.__iter__`, `dis.Bytecode.dis`, `dis.findlabels`, `dis._parse_exception_table`,
`dis._find_imports` and `dis._find_store_names` with natives. Each serves code objects x2
compiled and passes anything else (stand-ins built from foreign bytecode, raw CPython bytes) to
the function it replaced:

- `disassemble`/`Bytecode.dis` print the view with `dis`'s own `Formatter`: line numbers,
  labels, `show_offsets`, `show_positions`, the `-->` mark of `lasti`/`current_offset` (on the
  x2 instruction containing it) and the `ExceptionTable:` section. `dis.dis`, `distb`,
  `disco`, `_disassemble_recursive` and `python -m dis` are CPython's code over it. `adaptive`
  and `show_caches` are accepted and change nothing: x2's quickened forms have no CPython
  names (`_x2.dis(x, adaptive=True)` still lists them).
- `findlabels(code.co_code)` decodes the canonical words out of the opaque bytes (ADR 0011) and
  returns the jump targets' offsets.
- `_parse_exception_table(code)` returns x2's handler table as `_ExceptionTableEntry(start,
  end, target, depth=0, lasti=False)` in offsets.
- `_find_imports(code)` yields `(name, level, fromlist)` for each `IMPORT_NAME` whose fromlist
  register was just loaded with a constant (`None` or a tuple), as CPython requires constant
  operands; `_find_store_names(code)` yields the target of every `STORE_NAME`/`STORE_GLOBAL`.
  `modulefinder` works unchanged.
- `code._varname_from_oparg(i)` returns entry `i` of CPython's fast-locals-plus order
  (`co_varnames`, then the cell variables that are not parameters, then `co_freevars`) for
  compiled code; stand-ins keep ADR 0011's `NotImplementedError`.

`_x2.dis` and `x2 --dump=bc` keep printing the exact register listing.

## Evidence

CPython 3.15.2's `pdb.find_first_executable_line`, `inspect.getclosurevars`,
`modulefinder.ModuleFinder.scan_opcodes` and cloudpickle's `_walk_global_ops` consume only
opnames, opcodes compared with `opcode.opmap`, `argval`, `positions` and line starts, and
`_find_imports`/`_find_store_names` results; none decodes offsets beyond comparing them with
`f_lasti`/`tb_lasti`/monitoring offsets, which share the view's unit.

## Consequences

- Pass on x2-w24: test_pdb's function-name breakpoints (`test_find_function_*`,
  `test_pdb_function_break`, `test_pdb_breakpoint_on_annotated_function_def`, the
  zipapp/zipimport examples), test_inspect's `TestGetClosureVars`, test_lazy_import's
  `test_lazy_import_dis`/`test_normal_import_dis`, test_patma's `test_jump_threading`.
  `modulefinder`'s scan is right (`scan_opcodes` yields CPython's events), but test_modulefinder
  still fails on the import system: the native path hooks hand out loaders that are not
  instances of `importlib.machinery.SourceFileLoader`, which `modulefinder._find_module`
  checks, and no finder loads a sourceless `.pyc` (with both bypassed, 17 of 18 pass).
  test_positional_only_arg's `test_annotations_constant_fold` shows x2's real code: the
  compiler does not fold `not (a is b)` into `a is not b`.
- Stay different by design: test_dis (it replaces `co_linetable` with CPython bytes at import
  and compares exact CPython listings), test_peepholer and the bytecode tests of test_compile
  and test_code (they assert the shape of CPython's optimiser output: `LOAD_FAST_BORROW`
  pairs, `NOT_TAKEN`, superinstructions, stack layout), and every comparison of `dis` text
  with CPython's.
- `Instruction.cache_offset`/`end_offset` count CPython's cache entries for the opname, which
  x2 instructions do not have; `jump_target` is exact.
- The view drops register operands: `ADDVV r2, r0, r1` is `BINARY_OP 0 (+)` without the loads
  and the store CPython would show around it.
- Supersedes ADR 0081's listing decision (`dis.dis` prints the view, not the register
  listing) and the `_varname_from_oparg`, `co_lines()` unit and `modulefinder` statements of
  ADR 0011.

## Alternatives rejected

- x2 opnames and opcode numbers in `Instruction`s with an x2 `opcode.opmap`: `dis.py` cannot
  import with an x2 `opmap`, and two numberings in one process mislead `opcode.opmap` users
  silently (ADR 0081's reason for not synthesising `Instruction`s, which this view answers by
  using one numbering).
- x2 opnames with opcode numbers outside CPython's range: consumers comparing with
  `opcode.opmap` would find nothing instead of the wrong thing, and `dis.opname`,
  `baseopname` and `Instruction.make` would fail on every instruction.
- Translating x2 bytecode into CPython stack bytecode as `co_code` (ADR 0011).
- Patching only `_get_instructions_bytes`: it receives bytes, not the code object, and the
  opaque bytes do not carry the name and site tables.
