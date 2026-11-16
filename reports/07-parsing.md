# 07 — Lexer and compiler front end: source → register bytecode

## 1. TL;DR

Ranked by expected payoff for an interpreter-first Python implementation. Wins below are design hypotheses unless explicitly measured in §2.9.

1. **ExpDesc-style delayed materialization, after scope analysis** → eliminate temporary loads/MOVs and choose result destinations directly → medium complexity; preserve Python evaluation order and re-entrancy boundaries.
2. **Permanent local/cell prefix + stack-disciplined temporary registers** → cheap allocation, small frames, no general register allocator → low–medium complexity; calls, suspension and exception edges need explicit live ranges.
3. **Compact arena AST + whole-block symbol analysis + one lowering walk** → retain most of LuaJIT's contiguous-memory advantages without miscompiling Python scope rules → medium complexity; recommended over a token pre-scan.
4. **ASCII byte classes, source-span tokens, reused decoding buffers** → low-allocation lexer and predictable tight loops → low complexity initially; Unicode and f-string mode stacks are mandatory slow paths, not optional semantics.
5. **Destination-aware short-circuit branches** → `and`/`or` return an existing operand without constructing bools or avoidable MOVs → medium complexity; Python truth testing can call user code and raise.
6. **Local peepholes guarded by branch/exception/source boundaries** → remove redundant MOVs, combine initialization and thread trivial jumps → low complexity if restricted to proven-safe cases.
7. **Typed constant deduplication + bounded exact folding** → fewer dispatches and a compact constant pool → medium complexity; avoid Python equality/hash callbacks, signed-zero loss and compile-time resource attacks.
8. **Immutable packed code objects and a versioned cache format** → fewer allocations and cheap repeated imports → medium complexity; validate serialized bytecode and keep mutable specialization state separate.
9. **Block IDs and O(1)-append fixup lists instead of LuaJIT's narrow intrusive chains** → retain cheap forward branches without quadratic list concatenation or premature displacement limits → low complexity.

Recommendation: **decode → mode-aware lexer → arena AST → future/scope analysis → bounded literal folding → destination-aware register lowering with thin blocks → checked assembly**. Do not copy LuaJIT's irrevocable source-to-bytecode single pass. No parser-specific assembly or nightly Rust feature is required.

## 2. How LuaJIT does it

All local citations below are relative to `LuaJIT-2.1/src`. This checkout identifies itself as `LuaJIT 2.1.1794386141`; it contains grammar extensions such as `const`, `continue`, safe navigation and extra operators (`lj_lex.h:15-25`, `lj_parse.c:34-54,3037-3078`). The observations describe this actual checkout, not a promise that every historical LuaJIT 2.1 revision has those extensions.

### 2.1 Lexer: small streaming state, table classes, one reusable buffer

`LexState` has current/end source pointers, one current character, current/lookahead token values, one `SBuf`, a reader callback, line counters, variable and bytecode build stacks (`lj_lex.h:58-96`). It does not retain a token vector or syntax tree: `lj_lex_next` scans on demand or consumes the one saved lookahead (`lj_lex.c:552-575`).

The core character step is:

```c
return (ls->c = ls->p < ls->pe ?
        (LexChar)(uint8_t)*ls->p++ : lex_more(ls));
```

`lex_more` is explicitly noinline and invokes the reader only when the current chunk runs out (`lj_lex.c:47-66`). Thus the common path is pointer comparison, byte load and pointer advance; chunk refill machinery stays off that path. Reader-provided memory is borrowed, not copied wholesale by the text lexer (`lj_lex.c:47-60`). A string reader supplies the entire remaining string once, whereas the file reader fills a fixed buffer (`lj_load.c:86-98,136-158`).

`lj_char_bits` is a 257-byte constant table: one EOF entry plus all 256 byte values. Eight bits classify control/space/punctuation/digit/hex/upper/lower/identifier, and the macro indexes `(lj_char_bits+1)[c]` (`lj_char.h:11-38`). Its input invariant is **-1 or 0..255, never signed char** (`lj_char.h:23-24`). This replaces locale-sensitive libc classification with one indexed load and mask; the table occupies roughly five 64-byte cache lines including alignment effects. That cache-line estimate is a layout calculation, not a measurement.

High bytes are all identifier bytes; the source explicitly says this is a permissive byte-level definition, not Unicode classification (`lj_char.c:10-17,24-42`). Identifier scanning accumulates bytes into the reused `SBuf`, interns/anchors the string, and checks `s->reserved` (`lj_lex.c:346-364`). It is scalar, **not SIMD**, in this implementation.

The relevant actual string-header fields are:

```c
typedef struct GCstr {
  GCHeader;
  uint8_t reserved;
  uint8_t hashalg;
  StrID sid;              /* uint32_t */
  StrHash hash;           /* uint32_t */
  MSize len;
} GCstr;                 /* bytes immediately follow */
```

`lj_obj.h:301-317` defines this layout. `lj_lex_init` interns each hard keyword once, fixes it against collection and stores token-number-plus-one in `reserved` (`lj_lex.c:602-611`). Consequently keyword classification after interning is a byte load, not another string hash or a linear keyword comparison. This does **not** make identifier interning free: token bytes still pass through `lj_parse_keepstr` and the string/constant tables (`lj_parse.c:258-269`).

`lex_scan` resets the token buffer instead of allocating one buffer per token (`lj_lex.c:346-349`); `lex_save` appends to that same buffer (`lj_lex.c:69-78`). Long comments reset the buffer at newlines rather than accumulating the entire comment (`lj_lex.c:155-190`). The lexer cleanup frees its buffer and both build stacks once (`lj_lex.c:541-549`). These choices amortize capacity growth and improve spatial locality, rather than proving zero allocation.

### 2.2 Numeric and string literals

`lex_number` scans a candidate numeric spelling, selects decimal exponent `e` versus hexadecimal `p`, strips underscores while copying, appends NUL, then calls `lj_strscan_scan` with dual-number and optional FFI flags (`lj_lex.c:95-139`). Malformed candidate validation is concentrated in the converter rather than duplicated in every character branch. Returned integers get the integer tag; ordinary numbers already have their final representation; FFI literals allocate and anchor cdata (`lj_lex.c:114-138`).

This is lexical scanning **plus** literal conversion, not Python's arbitrary-precision integer parser. Reusing the number scanner can reduce duplicated conversion logic, but copying the checkout's underscore stripping would accept spellings Python must reject unless grammar validation is added.

Quoted strings decode into the shared buffer; cases cover basic escapes, two-digit hex, Unicode-brace escapes, whitespace-skipping `\z`, escaped newlines, decimal bytes and errors (`lj_lex.c:192-288`). Its Unicode-brace escape rejects surrogates and code points ≥0x110000 and emits UTF-8 bytes (`lj_lex.c:225-251`). Long strings normalize newlines and can skip the first newline (`lj_lex.c:155-190`). At token completion, `lj_parse_keepstr` interns and anchors the final bytes (`lj_lex.c:284-288`; `lj_parse.c:258-269`).

### 2.3 Recursive descent without an AST

`lj_parse` creates stack-local `FuncState` and `FuncScope`, initializes the lexer, emits a function-header placeholder and calls `parse_chunk`; completion immediately produces a `GCproto` (`lj_parse.c:3098-3136`). `parse_chunk` loops statements and resets temporary registers after each statement (`lj_parse.c:3083-3095`). No AST construction intervenes in these paths.

Expressions use precedence climbing inside recursive descent: a small table carries separate left/right precedences, so power/concatenation can be right-associative; `expr_binop` parses a left expression, handles its pre-RHS obligations, recursively parses the RHS and emits/folds the operation (`lj_parse.c:2313-2377`). The descriptor passed through these routines is a compact, stack-resident partial result, not a heap syntax node.

Actual descriptor layout (`lj_parse.c:34-69`):

```c
typedef struct ExpDesc {
  union {
    struct { uint32_t info, aux; } s;
    TValue nval;
    GCstr *sval;
  } u;
  ExpKind k;
  BCPos t, f;
} ExpDesc;
```

The union means `info` is sometimes a slot, sometimes an instruction PC, sometimes a constant or upvalue index. `VKNIL/VKFALSE/VKTRUE/VKSTR/VKNUM` are unmaterialized constants; `VLOCAL` is a local slot; `VUPVAL/VGLOBAL/VINDEXED` defer loads; `VRELOCABLE` points to an emitted instruction whose destination is still patchable; `VNONRELOC` is a fixed result slot; `VCALL` records a call/result base; `VJMP` carries a conditional branch (`lj_parse.c:34-54`). `t` and `f` carry unresolved control-flow alternatives (`lj_parse.c:57-74,96-101`).

The important three-stage interface:

* `expr_discharge` converts deferred variable/index loads to a result-producing instruction with destination zero, marks it `VRELOCABLE`, converts calls to their fixed result base and locals to fixed registers (`lj_parse.c:469-499`).
* `expr_toreg_nobranch` writes constants directly into the chosen destination; patches a `VRELOCABLE` instruction's A field; emits `MOV` only if a fixed-register value is elsewhere (`lj_parse.c:538-585`).
* `expr_toanyreg` reuses an existing register with no branches; it only claims a temporary when necessary (`lj_parse.c:624-636`). `expr_toreg` additionally resolves condition paths and materializes booleans only when their paths do not already carry values (`lj_parse.c:590-612`).

Why fast: delayed destination choice avoids `operation → temporary → local` MOV sequences and their dispatch/load/store traffic. Constants can select immediate/specialized instructions without first occupying registers. In particular, signed-16-bit integer constants select `KSHORT`, while other numeric constants use the pool (`lj_parse.c:543-558`). Cost: emission is stateful and descriptors are only valid under strict register/branch invariants.

### 2.4 Register allocation is a watermark, not graph coloring

`FuncState` stores `freereg`, `nactvar`, `framesize`, bytecode cursor/limits, pending jumps and two constant counts; maps relate locals and upvalues to variable records (`lj_parse.c:141-163`). Active locals form the preserved prefix. Temporary allocation increments `freereg`; freeing a temporary decrements it and asserts LIFO order; the high-water mark becomes `framesize` (`lj_parse.c:395-429`).

```c
static void bcreg_reserve(FuncState *fs, BCReg n) {
  bcreg_bump(fs, n);
  fs->freereg += n;
}
/* bcreg_free: if reg >= nactvar, --freereg and assert reg == freereg. */
```

Most allocation is therefore integer arithmetic rather than per-value metadata and interference analysis. `parse_chunk` verifies `framesize >= freereg >= nactvar` then restores `freereg = nactvar` at each statement end (`lj_parse.c:3088-3093`). Scope entry requires the same clean boundary; scope exit removes locals, resets the watermark and emits upvalue closing if necessary (`lj_parse.c:1412-1444`). The small frame limit is deliberate here, not a constraint Python should inherit (`lj_parse.c:395-405`).

### 2.5 Jump lists and value-producing conditions

`NO_JMP` is all-one `BCPos` (`lj_bc.h:31`). A pending jump's relative-offset field doubles as a link to the next pending jump: `jmp_next` decodes it, and `jmp_append` patches the last link to the second list (`lj_parse.c:282-291,348-361`). No separate allocation is needed per fixup. A final patch checks the displacement width (`lj_parse.c:337-345`). Appending scans to the tail, so repeated long-list concatenation can be quadratic; this is a source-derived worst-case analysis, not a measured slowdown.

`jmp_tohere` marks a target boundary and defers patching to the next emitted instruction; `bcemit_INS` discharges this pending list before appending (`lj_parse.c:377-383,440-457`). `jmp_patchval` distinguishes branches whose preceding test can carry a value from those needing a default value path (`lj_parse.c:304-328,364-374`). `and` and `or` splice the appropriate true/false lists instead of eagerly manufacturing booleans (`lj_parse.c:934-939,957-979`).

A real ARM64 handler fragment demonstrates why this matters (`vm_arm64.dasc:2639-2663`; excerpt is DynASM source, not new code):

```asm
ldr TMP0, [BASE, RC, lsl #3]
mov_false TMP1
cmp TMP0, TMP1
; ISTC generation:
csel RA, RA, RC, lo
csel PC, RB, PC, lo
str TMP0, [BASE, RA, lsl #3]
```

The tagged ordering lets truth testing use one comparison against false; the handler selects the next PC and a copy destination using condition flags. On a non-taking path it can select the source as the destination, leaving it unchanged. It consumes the following jump's displacement in the same handler (`vm_arm64.dasc:2640-2658`). This is a payoff from coordinating compiler and opcode design; **Python cannot implement general truth testing with this comparison**.

Comparison conditions can be inverted by XORing the opcode with one (`lj_parse.c:737-742`), and `not` followed by a condition becomes the opposite test rather than an intermediate boolean (`lj_parse.c:749-754`). General ordering emission swaps certain operands and uses the paired comparison instruction (`lj_parse.c:910-927`). Those transformations depend on Lua's operation semantics, not merely instruction encoding.

There is limited jump folding: a new jump may reuse a preceding `UCLO`'s displacement rather than emit another instruction (`lj_parse.c:721-733`); goto closing can redirect linked jumps to the new closing instruction (`lj_parse.c:1319-1334`). This is not evidence of a whole-CFG general jump-threading pass. Do not equate linked fixup chaining with arbitrary semantic jump threading.

### 2.6 Folding, pools and local peepholes

`foldarith` requires two numeric constants with no outstanding jumps, invokes `lj_vm_foldarith`, declines NaN and negative-zero results and selects an integer representation when exact (`lj_parse.c:804-824`). The helper is **C**, despite its `lj_vm_` name: it switches over arithmetic operations and calls `pow` for power (`lj_vmmath.c:55-73`). It intentionally prevents fused multiply-add in the modulo helper to preserve the selected evaluation (`lj_vmmath.c:43-53`). There is no parser assembly fast path hiding here.

Constants are deduplicated through one per-function `GCtab` mapping literal keys to pool indices. Numeric and GC constants have separate counters and pools (`lj_parse.c:219-255`). Strings may be anchored in the same table before receiving an emitted pool slot (`lj_parse.c:258-269`). This reuses the runtime hash-table machinery instead of inventing a compiler-only map. The table is rooted on the Lua stack (`lj_parse.c:1753-1775`).

`bcemit_nil` merges adjacent or overlapping nil initialization ranges, or upgrades a single `KPRI nil` to `KNIL`, only when the preceding instruction is not across the last target boundary (`lj_parse.c:502-535`). This reduces dispatch count and instruction bytes while preserving branch entries.

There is **no dedicated general MOV-to-RETURN peephole in the observed return path**. The better-supported claim is destination avoidance: `parse_return` emits `RET1(expr_toanyreg(...))`, so a local can be returned in place; a call may be rewritten into a tail-call instruction (`lj_parse.c:2672-2719`). The `identity` disassembly below confirms the first behavior. Python should keep return-from-any-register but not silently copy Lua tail-call elimination, which changes Python frames/tracebacks.

`fs_finish` calculates one allocation containing `GCproto`, bytecode, GC references, aligned numeric constants, upvalue data and debug data, then fixes up those arrays (`lj_parse.c:1703-1750`). This reduces independently allocated metadata pieces and pointer chasing. Its GC reference widths and numeric pool scheme are contracts with LuaJIT's object representation, not inherently a front-end requirement.

### 2.7 Locals, closures and labels

Variables are held in a growable `VarInfo` stack with `name/startpc/endpc/slot/info/prev`; a 32-entry chain-anchor array lives in `LexState` (`lj_lex.h:43-55,93-96`). The hash uses immutable string IDs, and equality is interned-pointer equality (`lj_parse.c:1132-1139,1215-1222`). Activating/removing variables pushes/pops hash-chain entries and records bytecode extents (`lj_parse.c:1179-1209`).

`var_lookup` finds an active local or constructs an upvalue path through parent functions; intermediate functions get forwarding upvalues even if they do not directly use the name. Existing upvalues are reused. A local capture calls `fscope_uvmark`, which marks the owning block for closing (`lj_parse.c:1215-1268,1461-1468`). Missing active locals become globals immediately (`lj_parse.c:1266-1268`). Lua's lexical declaration order makes that immediate decision viable; Python's function-wide binding rule does not.

Gotos and labels share the variable stack rather than separate per-node objects (`lj_parse.c:1283-1306`). Forward resolution compares names, rejects entering a deeper local-variable lifetime, and patches to the label; backward resolution and outward propagation happen at scope exit (`lj_parse.c:1337-1396`). Escaping captured locals turns a jump into `UCLO` (`lj_parse.c:1319-1334`). `break` and `continue` use distinguished synthetic names in this machinery (`lj_parse.c:126-127,1434-1457`). Python has no source `goto`; borrow internal labels and fixups, not the grammar or Lua's upvalue-close protocol.

### 2.8 Load and dump, briefly

The protected loader sets up the lexer, checks requested text/binary mode and chooses `lj_bcread` versus `lj_parse`, then creates the function (`lj_load.c:28-59`). Cleanup runs after the protected call (`lj_load.c:62-75`). The lexer refuses bytecode hidden behind a BOM/shebang header for the stated security reason (`lj_lex.c:515-535`).

The documented format is `ESC L J version flags [name]`, length-prefixed prototypes and a zero footer; counts use ULEB128, instructions are 32-bit words and upvalue references 16-bit words (`lj_bcdump.h:14-29`). Flags describe byte order, stripping, FFI, FR2 and bit-op use; format version is 2 (`lj_bcdump.h:32-52`). Children are serialized before parents (`lj_bcwrite.c:321-336`). The writer omits the entry instruction and unpatches runtime JIT-modified loop instructions (`lj_bcwrite.c:292-318`). The reader reconstructs entry instructions and handles endian swapping (`lj_bcread.c:283-311`).

Header flags/version and prototype record lengths are checked (`lj_bcread.c:394-419,423-461`). This observation is **not** a claim of a complete hostile-bytecode verifier. Our disk cache should store stable logical instructions, never pointers or live specialization state, and must verify counts, operands, register ranges, handlers and branch targets before executing unsafe handlers.

### 2.9 Actual bytecode and parse throughput

Commands below ran from `LuaJIT-2.1/src`. Addresses are actual process-specific output, not stable identifiers.

```sh
./luajit -bl -e 'local function f(a,b,c) local x,y,z; x=1+2*3; return a and b or c,x end; return f'
```

```text
-- BYTECODE -- 0x0100e38968:1-1
0001    KNIL     3   5
0002    KSHORT   3   7
0003    ISF          0
0004    JMP      6 => 0007
0005    ISTC     6   1
0006    JMP      6 => 0008
0007 => MOV      6   2
0008 => MOV      7   3
0009    RET      6   3

-- BYTECODE -- 0x0100e38af0:0-1
0001    FNEW     0   0      ; 0x0100e38968:1
0002    UCLO     0 => 0003
0003 => RET1     0   2
```

This demonstrates a nil range, folding to 7, value-carrying short circuit, and the residual moves needed for a contiguous two-result return. It does not establish dead-store elimination: the initialization of `x` remains.

```sh
./luajit -bl -e 'local x=1; return function(a) if a<3 then return x+a end; return x end'
```

```text
-- BYTECODE -- 0x0100798708:1-1
0001    KSHORT   1   3
0002    ISGE     0   1
0003    JMP      1 => 0007
0004    UGET     1   0      ; x
0005    ADDVV    1   1   0
0006    RET1     1   2
0007 => UGET     1   0      ; x
0008    RET1     1   2

-- BYTECODE -- 0x0100798880:0-1
0001    KSHORT   0   1
0002    FNEW     1   0      ; 0x0100798708:1
0003    UCLO     0 => 0004
0004 => RET1     1   2
```

```sh
./luajit -bl -e 'local function identity(a) return a end; local function jump(n) local x=0; ::again:: x=x+1; if x<n then goto again end; return x end; return identity,jump'
```

```text
-- BYTECODE -- 0x0108eb0be8:1-1
0001    RET1     0   2

-- BYTECODE -- 0x0108eb1108:1-1
0001    KSHORT   1   0
0002 => ADDVN    1   1   0  ; 1
0003    ISGE     1   0
0004    JMP      2 => 0006
0005    JMP      2 => 0002
0006 => RET1     1   2

-- BYTECODE -- 0x0108eb11b0:0-1
0001    FNEW     0   0      ; 0x0108eb0be8:1
0002    FNEW     1   1      ; 0x0108eb1108:1
0003    MOV      2   0
0004    MOV      3   1
0005    UCLO     0 => 0006
0006 => RET      2   3
```

The goto example retains two jumps: do not infer a general CFG jump optimizer from LuaJIT's compact parser.

**Measured compiler throughput:** Apple M4 Max (`sysctl -n machdep.cpu.brand_string`), LuaJIT reporting OSX/arm64. Generated input: 4,000 identical `do ... local function ... end ... end` blocks, **96,000 lines / 1,664,000 bytes**. Each block contains this shape:

```lua
do
local function f(a, b)
local x = a + b * 3
-- Actual input repeats the next statement 16 times, without this comment.
x = x + a * 2 - b
if x < b then x = a and b or x end
for j = 1, 4 do x = x + j end
return x
end
end
```

Generation used Python's `parts += ['x = x + a * 2 - b\n'] * 16` inside `for i in range(4000)`, plus the eight surrounding source lines shown above. Input reading and generation were outside timing. Executed command: `./luajit /tmp/parsing-scratch/bench.lua`, with this harness:

```lua
jit.off()
local h=assert(io.open('/tmp/parsing-scratch/input.lua','rb'))
local s=h:read('*a'); h:close()
local _,lines=s:gsub('\n','')
print(jit.version, jit.os, jit.arch, 'bytes', #s, 'lines', lines)
for i=1,7 do
  collectgarbage('collect')
  local t=os.clock()
  local f=assert(loadstring(s, '=parse-throughput'))
  local elapsed=os.clock()-t
  print(string.format('run=%d seconds=%.6f MiB_s=%.3f lines_s=%.0f',
    i, elapsed, #s/elapsed/1048576, lines/elapsed))
end
```

```text
LuaJIT 2.1.1794386141 OSX arm64 bytes 1664000 lines 96000
run=1 seconds=0.022499 MiB_s=70.533 lines_s=4266856
run=2 seconds=0.021238 MiB_s=74.721 lines_s=4520200
run=3 seconds=0.017436 MiB_s=91.014 lines_s=5505850
run=4 seconds=0.015922 MiB_s=99.668 lines_s=6029393
run=5 seconds=0.016064 MiB_s=98.787 lines_s=5976096
run=6 seconds=0.016206 MiB_s=97.921 lines_s=5923732
run=7 seconds=0.015711 MiB_s=101.007 lines_s=6110369
```

Seven-run median: **0.016206 CPU seconds, 97.921 MiB/s, 5,923,732 lines/s**. This measures lexing + parsing + bytecode/prototype construction + allocations and any GC inside `loadstring`, not just tokenization. No compiled function was executed; `jit.off()` also prevents harness tracing. Each timed function is discarded after its iteration. Repeated identifiers/literals favor interning and warm caches, and the tiny repetitive lines favor lines/s. These are not Python predictions or independent-process cold-start numbers. Reproduction scripts/input were temporary and removed after recording the result.

## 3. Python semantic gaps

### 3.1 Scope knowledge cannot be committed at first sight

Python decides function locality from **every binding anywhere in the block**, including parameters, assignments, assignment expressions, imports, `for`, `with`, exception targets, `del` and match captures. Reads before assignment can raise `UnboundLocalError`; `global`/`nonlocal` alter classification and have compile-time legality rules. Source: [Python 3.12 execution model, binding/resolution](https://docs.python.org/3.12/reference/executionmodel.html#naming-and-binding).

```python
x = 10
def f():
    print(x)      # local x, not global x; must raise UnboundLocalError
    x = 20
```

LuaJIT's immediate missing-local → `VGLOBAL` rule (`lj_parse.c:1266-1268`) is therefore incorrect here. A literally irreversible one-pass emitter is insufficient. One could emit symbolic references and classify/backpatch them later, but that **is** deferred whole-block analysis, not the Lua model unchanged.

Nested functions need bottom-up free-name propagation followed by parent capture/cell decisions. A method generally skips the class namespace when resolving lexical free names; the class body itself uses its executable namespace, and `__class__`/zero-argument `super` require a class cell. Python 3.12 annotation scopes/type parameters add another explicit scope kind. Sources: [execution model](https://docs.python.org/3.12/reference/executionmodel.html#resolution-of-names), [data model: creating the class object](https://docs.python.org/3.12/reference/datamodel.html#creating-the-class-object).

Comprehensions have isolated iteration variables, but “scope” need not mean “new function/frame.” CPython 3.12 inlines list/set/dict comprehensions with save/clear/restore of clashing locals, including exceptional exits; generator expressions remain generators. Source: [PEP 709](https://peps.python.org/pep-0709/). Preserve the semantic scope in analysis even when codegen inlines it.

Walrus bindings in comprehensions target the containing non-comprehension scope, subject to restrictions such as iteration-variable collisions and class-scope cases. They cannot be found reliably by scanning only ordinary assignment statements. Source: [PEP 572, scope of the target](https://peps.python.org/pep-0572/#scope-of-the-target).

### 3.2 Python lexing is stateful Unicode syntax

A byte table can accelerate ASCII only. Python accepts normalized Unicode identifiers under XID rules, requires source decoding (default UTF-8, encoding cookies supported), and distinguishes identifier starts from continuations. It does not accept arbitrary high bytes as identifier text. Source: [lexical analysis](https://docs.python.org/3.12/reference/lexical_analysis.html#identifiers).

Indentation needs a stack and pending INDENT/DEDENT tokens, plus logical-line handling, blank/comment suppression, bracket nesting and explicit continuations. Tab expansion uses columns divisible by eight; inconsistent tab/space indentation raises `TabError`. A generic whitespace-skip loop loses semantics. Source: [indentation and line joining](https://docs.python.org/3.12/reference/lexical_analysis.html#indentation).

PEP 701 f-strings need nested lexer modes, expression tokens and format-specifier nesting. The new tokens are `FSTRING_START/MIDDLE/END`; same-quote reuse, comments and backslashes in expression parts are permitted by the new grammar. Debug `=` requires the exact original expression spelling and whitespace, not reconstructed tokens. Source: [PEP 701](https://peps.python.org/pep-0701/#handling-of-f-string-debug-expressions).

Python `str` can contain lone surrogates from escapes, unlike LuaJIT's Unicode-brace escape rule. Bytes literals and Unicode literals also have different escape/character rules. Do not make “valid scalar UTF-8” the only compiler literal representation. Source: [string and bytes literals](https://docs.python.org/3.12/reference/lexical_analysis.html#string-and-bytes-literals).

### 3.3 Delayed loads are not delayed evaluation

Python evaluates operands left to right, and attribute/item operations can call arbitrary Python. `a.attr + rhs()` must fetch `a.attr` before `rhs()`. Even a fast local must be snapshotted in `x + (x := 2)`. `f(a(), *b(), k=c(), **d())` needs ordered expression evaluation and ordered unpacking/error behavior, not a late pack of descriptors. Source: [evaluation order](https://docs.python.org/3.12/reference/expressions.html#evaluation-order), [calls](https://docs.python.org/3.12/reference/expressions.html#calls).

`and`/`or` return operands, but truth testing invokes `__bool__`/`__len__` and can raise or re-enter the VM. Rich comparisons can return arbitrary objects. `a < b < c` evaluates `b` once, truth-tests the first comparison, and returns the appropriate comparison result object; it is not a chain of primitive bool tests. Sources: [boolean operations](https://docs.python.org/3.12/reference/expressions.html#boolean-operations), [comparisons](https://docs.python.org/3.12/reference/expressions.html#comparisons).

Never rewrite Python `not (a < b)` as `a >= b`, swap rich-comparison operands as an algebraic optimization, or implement `!=` by negating `==`. Methods, reflected dispatch, `NotImplemented`, NaNs and non-bool results break those rewrites. CPython's optimizer explicitly warns against several such comparison inversions: [ast_opt.c](https://github.com/python/cpython/blob/v3.12.0/Python/ast_opt.c#L52-L69). Invert the **truth-test branch**, not the rich comparison operation.

### 3.4 Whole-function flags and structured cleanup

A `yield` anywhere in the relevant function syntax makes it a generator, including unreachable syntax; nested functions must not contaminate the parent's classification. `async def`, `await`, `yield from` and async generators constrain legality and calling conventions before executable instructions are finalized. Source: [yield expressions](https://docs.python.org/3.12/reference/expressions.html#yield-expressions), [coroutine function definitions](https://docs.python.org/3.12/reference/compound_stmts.html#coroutine-function-definition).

Decorators evaluate when the definition executes; evaluation and reverse application order must be retained along with default/annotation evaluation and class construction protocols. Source: [function definitions](https://docs.python.org/3.12/reference/compound_stmts.html#function-definitions), [class definitions](https://docs.python.org/3.12/reference/compound_stmts.html#class-definitions).

Match patterns bind function locals, require equal binding sets across OR alternatives, and can perform user-visible attribute/equality/mapping/sequence operations. Guards run only after successful binding. Failed-pattern bindings have specified implementation latitude, not permission to reorder guards or invoke arbitrary equality/hash during compilation. Source: [PEP 634](https://peps.python.org/pep-0634/).

`try/finally`, `with`, exception handlers, `break`, `continue` and `return` require cleanup on both normal and exceptional exits. `with` looks up special methods and must protect target assignment after a successful enter; exit may suppress the exception. Lua's close-upvalues-on-block-exit model is not enough. Source: [try](https://docs.python.org/3.12/reference/compound_stmts.html#the-try-statement), [with](https://docs.python.org/3.12/reference/compound_stmts.html#the-with-statement).

### 3.5 Constant folding and extra Python opportunities

Only exact compiler-owned literal types are eligible; user arithmetic must not execute while compiling. Integer arithmetic is arbitrary precision, bool and int remain distinct constant kinds, signed zero must survive, and folding an exception must leave a runtime operation rather than raise it prematurely.

CPython 3.12 uses operation-specific guardrails: `MAX_INT_SIZE=128` bits, `MAX_COLLECTION_SIZE=256`, `MAX_STR_SIZE=4096`, `MAX_TOTAL_ITEMS=1024`; these guard multiplication/power/shifts and nested collection complexity rather than imposing a universal 128-bit literal limit. `make_const` clears failed-fold errors except KeyboardInterrupt. Source: [Python/ast_opt.c](https://github.com/python/cpython/blob/v3.12.0/Python/ast_opt.c#L9-L28), [safe folding helpers](https://github.com/python/cpython/blob/v3.12.0/Python/ast_opt.c#L136-L246).

Python offers extra room through immutable tuple/bytes/str constants and compiler-private pattern/keyword-name descriptors. Immutable constant deduplication is a design option, not permission to share mutable defaults or mutable list/set/dict literals between evaluations. Preserve observable construction and identity requirements; do not fold calls to shadowable builtins.

## 4. Proposed design for our Rust interpreter

All Rust and pseudocode in this section are **uncompiled design sketches**. They use ordinary stable Rust facilities (`#[repr(C)]`, integer IDs, checked arithmetic); no recommendation depends on an unverified nightly feature. Dispatch and value representation remain their owners' decisions.

### 4.1 Choose an arena AST, not two parsers

| Pipeline | Strength | Cost / failure mode | Decision |
|---|---|---|---|
| Per-function token pre-scan, then direct ExpDesc emission | Can avoid AST memory for simple syntax | Must understand nested scope boundaries, walrus/match/annotation scopes, declarations and generator flags; repeats syntax work and diagnostics; recursive rescans can multiply work | Reject as default |
| Compact arena AST + scope analysis + one ExpDesc lowering walk | One grammar implementation; stable IDs/spans; whole-block decisions before slot assignment | Temporary O(source) storage and several linear traversals | **Recommend** |
| CPython-style AST → symbol table → instruction sequence → optimized CFG → assembly | Robust arbitrary control flow, mature optimization surface | More intermediate representation and analyses than needed for first register interpreter | Borrow scope/CFG discipline, keep IR thin |

The CPython stages above are documented in the implementation header of [Python 3.12 compile.c](https://github.com/python/cpython/blob/v3.12.0/Python/compile.c#L1-L21), which names `flowgraph.c` for CFG optimization and `assembler.c` for assembly. It is not a single AST-to-stack-bytecode pass.

Recommended concrete phases:

1. Decode source once into retained source text with original-location mapping; fast-path UTF-8/ASCII, support the specified encoding-cookie behavior.
2. Lexer emits compact spans and IDs on demand; parser allocates arena nodes and side-vector child lists. Keep line starts for diagnostics; no copied source string per node.
3. Collect future directives and validate grammar contexts; collect definitions/uses/declarations and generator/coroutine flags per semantic scope.
4. Resolve symbols top-down/bottom-up as appropriate; compute local/cell/free/global/name-namespace bindings and stable slot/cell indices before codegen. Validate declarations and pattern binding sets.
5. Fold exact literal operations under work/output budgets. Scope collection precedes dead-code simplification so `if False: x=1` still makes `x` local and dead `yield` still marks a generator.
6. Walk AST once to lower into register instructions and thin blocks; ExpDesc handles expression destinations, not unresolved scope decisions.
7. Resolve labels, check register/operand limits, make handler/source tables, compact immutable code arrays and publish the code object. Free temporary arenas in bulk.

Example compact temporary layouts:

```rust
#[repr(C)]
struct AstNode {                 // 32 bytes, no runtime Value payload
    kind: u16, flags: u16,
    lo: u32, hi: u32,           // source byte range
    a: u32, b: u32, c: u32,    // node IDs / list ranges by node kind
    aux: u32, scope: u32,
}
#[repr(C)]
struct Binding {                 // 16 bytes
    symbol: u32, slot: u32,
    flags: u16, kind: u8, pad: u8,
    owner_scope: u32,
}
#[repr(C)]
struct LexToken {                // 16 bytes
    lo: u32, hi: u32, payload: u32,
    kind: u16, flags: u16,
}
```

Use checked `u32` indexing and an explicit too-large-input diagnostic rather than truncating lengths. Arena IDs survive `Vec` reallocation; raw references into growable vectors do not. Variable-length node lists live in contiguous `Vec<u32>` side storage. Large literal payloads live once in a compiler literal arena.

### 4.2 Lexer algorithm and optional vectorization

Use `[u8; 256]` ASCII classes with distinct START/CONT/DIGIT/SPACE bits; EOF is a bounds condition, never a negative unchecked index. For unescaped ASCII identifiers, retain `lo..hi` and hash/intern the source span directly; allocate decoded text only for normalization or escapes. Keyword lookup belongs to interned **symbols**, not every runtime Unicode string header.

Maintain `at_logical_bol`, bracket stack, continuation state, indentation pairs and a pending-dedent counter. Track ordinary tab columns and an alternate tab-width interpretation to detect ambiguity, rather than silently treating tabs as spaces. Skip indentation changes inside bracket continuations and blank/comment-only lines. Flush DEDENTs before EOF. Every fast skip loop must stop for newline, NUL, non-ASCII or a mode-dependent delimiter.

Use an explicit `Vec<LexMode>` for normal/f-string text/replacement expression/format spec contexts. Each context records delimiter kind/width, raw-prefix flags, entry bracket depth and the raw debug-expression start. `:`/`}` terminate replacement expressions only at their mode's base depth; nested strings and dictionaries remain regular expression syntax. Preserve exact debug-expression spans. Validate numeric underscores before stripping; use exact bigint conversion without a floating-point round trip.

Optional second-stage optimization: aarch64 NEON / x86-64 SIMD scan 16 or more bytes at a time for the first exceptional byte in long ASCII names, comments or string bodies. Identifier chunks must satisfy full ASCII start/continue rules, not merely “no delimiter.” String masks depend on quote/backslash/newline/non-ASCII and, in f-string text, braces. SIMD only locates runs; scalar state transitions retain semantics.

Use bounded in-allocation loads (`remaining >= width`) and a scalar tail; do not read across a page because there is a nearby NUL or because `Vec` has capacity. No SIMD or assembly was implemented or benchmarked in this report. Start scalar and retain vectorization only if lexer profiling justifies the platform code.

### 4.3 Python ExpDesc equivalent

Use IDs, not raw GC pointers or a `Value`, in the compiler descriptor so its size does not depend on the chosen runtime value width:

```rust
#[repr(u8)]
enum ExprKind {
    Constant, FastLocal, Cell, Free, Global, Name,
    AttributePlace, SubscriptPlace,
    RelocResult, FixedResult, BranchValue, CallResult,
}
#[repr(C)]
struct ExprDesc {                // 24 bytes with this field order
    kind: ExprKind, flags: u8, pad: u16,
    info: u32, aux: u32,
    true_edges: u32, false_edges: u32,
    span: u32,
}
```

`Constant` indexes a typed literal pool. `FastLocal/Cell/Free/Global/Name` carry the already resolved binding, not an undecided identifier. `AttributePlace/SubscriptPlace` are **lvalue places** whose receiver/key registers have already been evaluated; a load expression must be discharged at its Python evaluation point. `RelocResult` refers to an emitted operation whose destination can still be patched; `FixedResult` is a slot. Calls have one Python result, so no Lua multires machinery is needed. `BranchValue` edges carry actual Python objects, including non-bool comparison results.

Three interfaces:

```text
discharge_at_eval_point(e):
    perform any required LOAD_FAST_CHECK / LOAD_CELL / LOAD_GLOBAL /
    LOAD_NAME / GET_ATTR / GET_ITEM now, in source evaluation order;
    return Constant, FixedResult or RelocResult

into_reg(e, dst):
    patch a still-private RelocResult destination, or emit literal load;
    emit MOVE only if needed; resolve value-carrying edges into dst

any_reg(e):
    reuse a stable existing slot if safe; otherwise reserve temp + into_reg
```

Destination relocation is legal only before later instructions/handler metadata have committed use of the old destination, and only if source/destination aliasing is permitted by the opcode's error path. Prefer emitting a known assignment destination directly when legal, rather than unrestricted retroactive rewriting.

Critical algorithm for a binary expression: **evaluate and freeze the left value before compiling the RHS**. Constants can remain constants. A local slot can be borrowed only if intervening evaluation cannot overwrite/rebind it; otherwise snapshot it into a temporary. This handles `x + (x := 2)`, closure writes and any exposed mutable-frame API. Do not conflate “free physical temp” with “safe to reread source name.” Initially use the conservative snapshot rule and optimize only proven cases.

For assignment to an existing local, compute into a temporary unless the operation is guaranteed not to clobber its destination on error: `x = may_raise()` must leave old `x` intact when caught. Similarly `x += y` is not just `x = x + y`: preserve in-place protocol and augmented attribute/item single evaluation. Runtime handlers must publish results only on success to enable safe destination selection.

Example logical lowering for `r = a and b`:

```text
v = eval(a)                      # check unbound/lookup now
BRANCH_FALSE_VALUE r, v, join    # truth callback; copy v only on taken edge
eval_into(b, r)
join:
```

If `r` aliases a visible source binding and truth testing can re-enter and observe it, no speculative overwrite before truth succeeds. `BRANCH_FALSE_VALUE` keeps the source rooted across callbacks and has an exception successor. In a condition-only context, omit the copy/result slot, but retain exactly the required truth calls.

A chained comparison keeps the middle operand alive once, computes the rich-comparison object, and uses the same value-carrying branch for intermediate failure. The last comparison result is returned uncoerced in expression context. Never encode `VJMP` as “known primitive bool” merely because the source operator is a comparison.

### 4.4 Register allocator and structured lowering

Assign fixed slots to all fast locals and explicit cell handles from the completed scope table; parameters get deterministic initial slots. Use a distinct internal `Unbound` sentinel, not `None`. Captured bindings use cells with their own unbound state; closures share cells, not the movable register address of an outer frame. The local namespace/cell design remains a contract with slice 06.

`temp_base = fixed_slots`; `freereg` starts there. `reserve(n)` uses checked addition, updates `max_slots`; temps are released LIFO or by restoring a saved watermark. Every branch merge restores a known watermark; branch-produced values get an explicit common destination. Preserve any hidden iterator/context-manager/pending-return/exception slots below a nested region's current temporary floor. Do not blindly reset to the function-local prefix inside such regions.

Calls reserve the call ABI's contiguous argument window when needed. Evaluate/pack arguments incrementally in source order; save earlier arguments across calls/unpacking and let frame/ABI ownership decide whether a dedicated argument vector is cheaper for huge calls. The bytecode format needs a wide-register escape or wide form: do not reject ordinary Python functions because Lua uses an 8-bit frame size.

Generators/coroutines keep live slots across suspension; exception successors preserve exactly the slots required by cleanup/handlers. A compiler-produced root/live map or initialized-slot bitmap must describe these states. Dropping a watermark does not make stale pointers cease to be GC roots if the collector still scans the whole frame; either clear released reference slots or use precise live maps.

Thin block representation can be instruction vectors plus `BlockId`, not SSA:

```rust
#[repr(C)]
struct BuildInst {               // 24 bytes; temporary, not wire encoding
    op: u16, flags: u16,
    dst: u32, x: u32, y: u32,
    span: u32, handler: u32,
}
#[repr(C)]
struct Fixup { inst: u32, next: u32 } // full-width IDs
#[repr(C)]
struct EdgeList { head: u32, tail: u32 }
```

Head/tail lists append in O(1). Keep label IDs unresolved until final encoding; a branch displacement must not constrain the fixup chain. Thread only unconditional empty blocks whose handler state and source-observation constraints agree. Compare-and-branch fusion must retain original rich comparison dispatch and the truth callback boundary.

Lower loops, match and cleanup into this structured block layer. For match, retain the subject once, use compiler-owned pattern descriptors and candidate capture slots, then make required bindings visible before guards; preserve protocol exception rules rather than swallowing every exception as mismatch.

For `finally`/`with`, emit explicit region metadata and normal-cleanup blocks. Maintain a cleanup stack during lowering; route every return/break/continue through required cleanups with a rooted pending result/reason. A cleanup may override pending control flow by raising/returning. Exception paths enter handler blocks with explicit saved exception state. `except as name` cleanup must delete its binding. Multi-item `with` nests regions; enter failure must not invoke that manager's exit, while target-binding failure after enter must. Coordinate actual opcodes with slice 06 rather than inventing incompatible unwinding here.

### 4.5 Constant pool and code object publication

Use typed keys: distinguish `Bool(true)` from `Int(1)`, `None`, exact bigint limbs/sign, IEEE float **bits** including -0.0, Unicode code-point contents, bytes, and recursively typed immutable tuples. Do not use Python-level `==` or `__hash__` in the compiler map. Names have a separate symbol table; avoid treating all string literals as identifiers. Keep floats with different bit patterns distinct unless a proven semantics-preserving canonicalization permits otherwise.

Initially use CPython-like operation-specific folding limits above plus a per-module work/output budget. Bounds apply before expensive bigint multiplication/power or repetition allocation. Limits restrict optional folding, never valid runtime arithmetic or literal parsing; expose a separate configurable resource policy for hostile source if required. On overflow of a fold budget, leave the expression intact. Preserve runtime division-by-zero and other errors, original span attribution and signed zero.

Build code with owned vectors, then publish immutable bytecode/constants/symbol/cell/handler/source-map arrays in a small number of allocations. A packed blob with aligned offset tables is an option, not a requirement to recreate LuaJIT's negative constant indexing. Mutable inline caches, counters and future JIT state belong in separate arrays with stable sites.

With 8-byte Values, 64 frame slots occupy 512 bytes; with 16-byte Values, 1,024 bytes. A pool of 1,000 materialized Values costs 8,000 versus 16,000 bytes, excluding object payloads. Each eliminated MOVE avoids one logical Value read and write: 16 versus 32 bytes of payload traffic before cache effects. Those are size/traffic calculations, not measured cycles. The proposed 24-byte ExprDesc, 32-byte AST node, symbol IDs and bytecode operands are unchanged under either representation.

Do not serialize raw `#[repr(C)]` objects, pointers, enum padding or compiler arena IDs as executable cache data. Use an explicitly endian-defined, versioned schema with source hash, language/Unicode/compiler flags and opcode/value ABI identifier. Deserialize through checked lengths and typed constant construction, then verify every control-flow and register invariant. A value-width change either invalidates materialized-code caches or reconstructs them from a representation-neutral cache.

### 4.6 Unsafe invariants

* Growable arenas use indices; no raw pointer or borrowed Rust reference survives a reserve/growth call.
* Every runtime heap literal temporarily owned by the compiler is traced/rooted until published in a rooted code object; a Rust `Vec<*mut Object>` is not automatically a GC root.
* Moving-GC implementations must update compiler root handles; pinned/nonmoving assumptions must be explicit, not inherited from LuaJIT's raw pointers.
* Partially initialized code objects are not executable or scanned as if their arrays were complete. Publish only after checked assembly and full initialization, using the GC owner's construction protocol.
* Register IDs, list lengths, source offsets, instruction counts and serialization sizes use checked arithmetic; no wraparound reaches unchecked indexing/assembly.
* An opcode destination is not a GC root containing a half-written 16-byte Value at a safepoint. Stores and safepoints must obey the selected Value/GC publication protocol; no concurrent scanning assumption is implied.
* A callback/safepoint cannot use compiler pointers into a frame that the callback may relocate; runtime slot references use the frame owner's stable handle/index protocol.

## 5. Cross-subsystem contracts

| Owner | Front end needs | Front end supplies / imposes |
|---|---|---|
| 01 Values/numbers | Distinct unbound/bool/int/None states; exact literal parsers and bounded fold helpers; signed-zero-preserving float construction | Typed pool keys; no Python equality callbacks; representation-neutral compiler IDs; 8/16-byte runtime slots both supported |
| 02 Strings/buffers | Identifier NFKC/XID services, symbol interning, source decoding and Unicode literal representation permitting surrogate escapes | Source-span fast path; separate identifier/string-literal roles; exact f-string debug spelling; reusable decode buffer |
| 03 Dicts/attributes | Binding operations for global/name namespaces and descriptor/item protocols; pattern operations with precise exception behavior | Resolved symbol IDs/cache-site IDs; no hoisting attribute/global loads over calls without proof; class namespace is not a lexical fast-local map |
| 04 GC/allocator | Compiler-root handles; construction/publication protocol; precise live-slot or clearing policy | All compiler-owned heap literals rooted; cells/cleanup values live at safepoints; no unbarriered mutation of published code constants |
| 05 Dispatch | Alias/error guarantees for result destinations; callback-safe truth branches; specialization-site layout | Destination-aware ops, optional test-and-copy fusion, immutable logical opcode stream, source/safepoint records |
| 06 Calls/control | Argument-window ABI, cell layout, handler-entry/suspension state, pending-control-flow protocol, frame introspection rules | Max frame slots, binding/cell/free maps, generator flags, cleanup/handler tables, continuation live maps; no source goto or implicit tail-call elimination |
| 08 Bytecode | Wide slot/constant/branch encodings; stable symbolic assembly rules; verifier and source-map contracts | Full-width build IDs, final checked operands, register high-water mark, explicit targets/handler associations; no narrow displacement used as fixup-list storage |

Future JIT: preserve stable block/loop/call-site IDs and separate optional hot counters, not LuaJIT's entire trace-oriented opcode taxonomy. Expression lowering should not reorder Python callbacks to make prettier traces. Keeping cell/free metadata and clean operand/result destinations aids a later baseline or tracing JIT without making the first interpreter depend on one. This is a proposal, not a claim about another runtime.

## 6. Risks & validation plan

No Rust interpreter was built, and no proposed layout, SIMD path or lowering was compiled. Only the LuaJIT bytecode/throughput experiments in §2.9 and machine identification were executed. Future checks below are the integrator's validation plan, not reported results.

| Risk / hypothesis | Specific experiment | Required observations |
|---|---|---|
| Arena pipeline loses Lua-like compile speed | Compile generated Python modules at 1/10/100 MiB plus real packages; time decode/lex/AST/scope/fold/lower/assemble separately | CPU ms/MiB, peak RSS, allocations/source byte; compare token-prepass prototype only on the same full semantics |
| Span lexer removes copying | Identifier-heavy code with repeated versus unique ASCII names; escaped/non-ASCII names separately | Bytes copied, intern probes, tokens/s; distinguish source scanning from interning |
| SIMD helps long runs only | 1–8, 16–64 and 1 KiB identifiers/string/comment runs on aarch64/x86-64; force every special byte at vector boundary | Cycles/byte and end-to-end compile time; no page overreads under sanitizers/guard pages |
| INDENT/f-string state machine bugs | Mixed tabs/spaces, implicit joins, CRLF, encoding cookies, nested same-quote f-strings, debug `=`, nested formats and comments | Differential acceptance/values/error locations against selected Python 3.12+ version; fuzz mode transitions |
| Scope preclassification misses bindings | Read-before-assignment for import/del/except/match/walrus; nonlocal forwarding; class cells; annotation scopes; comprehension collisions | Binding kinds, errors, cells and final values match the specified language version |
| Dead syntax changes flags | `if False: yield`; unreachable assignment; nested generator inside ordinary function | Generator calling behavior and UnboundLocalError remain correct after folding/dead-block removal |
| Delayed materialization changes order | `x+(x:=2)`; descriptors/items logging calls; truth methods mutating cells; rich comparisons returning custom objects | Identical event logs, exact callback counts, correct old/new values and exceptions |
| Destination patching clobbers on error | `x=1; try: x=raising_op(); except: observe(x)` and in-place/attribute/subscript variants | Previous binding retained unless language operation already changed it; no half-published Value |
| ExpDesc removes MOVs | Arithmetic chains, chained assignment, condition expressions, immediate returns; compare direct versus always-temp emitter | Static/dynamic instruction counts, moves, frame slots, time; run with both 8/16-byte Value builds |
| LIFO allocation retains excess roots | Deep calls, nested `with`, wide argument lists, comprehensions and exceptions at each operand | Frame high-water marks, live-root count, weakref/finalizer behavior consistent with GC contract, no stale roots after region exit |
| Jump list construction is quadratic | Generate 10³/10⁴/10⁵-term boolean chains and many match alternatives | Linear build work with head/tail fixups; no register/branch truncation; controlled recursion limits |
| Cleanup lowering is incomplete | Return/break/continue/raise through nested finally/with; exit suppression/replacement; target assignment failure; generator close during cleanup; except* cases | Exact event order and propagated exception/control result; rooted pending values survive forced collection |
| Folding consumes unbounded resources | Huge integer powers/shifts, repeated tuples/strings, deeply nested tuple constants, `1/0`, negative zero | Compile resource bounds, skipped expensive folds, same runtime failures and bit-preserved floats |
| Constant keys merge distinct values | bool/int, float/int, +/-0, nested typed tuples and surrogate-containing strings | Correct constant kinds/contents; no callback during compile; mutable literals fresh per evaluation |
| Cache reader trusts invalid bytecode | Truncate/overflow counts, invalid tags/registers/targets/handlers, wrong ABI/version, corrupt nested constants | Structured rejection before execution/allocation overflow; verified cache path never reaches unsafe code with invalid operands |

Acceptance for the front-end architecture should combine **semantic differential tests**, **static bytecode inspection**, **compile-time profiles** and **runtime instruction counts**. The measured LuaJIT baseline demonstrates what a deliberately small scalar streaming compiler can achieve on a friendly workload; it does not establish that an AST is too slow, that SIMD is necessary, or that Python can match the same throughput.
