# 06 — Calls, frames, control flow, exceptions, and resumables

## 1. TL;DR

Ranked by expected payoff for the proposed Python interpreter; wins below are design expectations, not measured Python speedups.

1. **Contiguous ordinary frames, arguments already in their final slots** → no per-call frame allocation or argument-container allocation, no native recursion → moderate compiler/GC work; explicit frame ABI required.
2. **Exact-positional call specialization plus versioned function guards** → bypass the general Python argument binder → moderate cache invalidation work; keep the complete binder as the authoritative fallback.
3. **Internal `Yield / Done / Error` and `Found / Missing / Error` protocols** → avoid constructing/unwinding a Python exception for builtin iterator exhaustion and sanctioned missing-value APIs → moderate semantic discipline; explicit Python raises remain real exceptions.
4. **Bytecode exception tables plus VM-local error routing** → no dynamic `try` push/pop and no system unwinder for Python exceptions → substantial compiler/traceback/finally work, but essential when exceptions are normal control flow.
5. **Guarded iterator-next-and-branch handlers** → remove iterator function calls and a second dispatch for list/tuple/range/dict iteration → moderate mutation, overflow, and deoptimization work.
6. **Method lookup producing `(callable, receiver-or-NoSelf)`** → eliminate temporary bound-method allocation for immediate calls → moderate descriptor/version-guard complexity; never apply the shortcut to arbitrary descriptor results.
7. **Comparison/truth-and-branch and operand-preserving boolean handlers** → eliminate temporary booleans and extra dispatches → moderate resumable rich-comparison/truthiness continuations; Python truth is not a tag test.
8. **Builtin fast entries with one-way cold fallback** → short exact-type paths without a generic native-call bridge → moderate handwritten-code maintenance; begin with a small measured set.
9. **Heap-owned generator/coroutine frames, not one independently growable Lua stack per generator** → preserve suspended locals without copying at every yield or reserving a whole thread stack → substantial storage-boundary handling, but matches Python's suspension granularity.
10. **Keep backedge/call-site metadata, omit interpreter-only hotcount instructions** → preserve future JIT/profiling hooks without paying for LuaJIT's tracing scaffolding now → low complexity; observability and interrupt polls remain mandatory.

The strongest negative recommendation: **do not implement Python exceptions by copying LuaJIT's platform unwinder, and do not copy Lua's general tail-call elimination into Python.**

## 2. How LuaJIT does it

### 2.1 Evidence conventions and the actual frame layout

All local citations are relative to `LuaJIT-2.1/src/`; this analysis used the supplied 2.1 tree and its built Apple arm64 executable.
LuaJIT-specific statements in this section cite implementation evidence; performance explanations are causal analysis, not cycle measurements.

LuaJIT has two related stacks: a contiguous `TValue` stack for language frames and an ABI-native C-frame chain for entering the VM and calling C.
`lua_State` contains `base`, `top`, `maxstack`, `stack`, `openupval`, `cframe`, and `stacksize` (`lj_obj.h:691-708`).
The language stack is not a chain of heap-allocated function-frame objects.
`GCproto` stores `numparams` and `framesize` as adjacent `uint8_t` fields (`lj_obj.h:372-375`).
`curr_topL(L)` computes `L->base + curr_proto(L)->framesize` (`lj_obj.h:720-722`).

`LJ_FR2` is enabled when `LJ_GC64` is enabled (`lj_arch.h:596-608`).
The two-slot frame diagram is literal, not an inferred convention (`lj_frame.h:35-50`):

```text
ordinary GC64 frame, TValue = 8 bytes

       BASE-2              BASE-1             BASE       BASE+1 ...
   +----------------+---------------------+----------+---------------
   | tagged function| return PC OR delta  | local 0  | local 1 ...
   |                | plus frame type    |          |
   +----------------+---------------------+----------+---------------
                     ^ frame argument to frame_*()  ^ BASE

continuation call
       BASE-4       BASE-3       BASE-2       BASE-1        BASE
   +-------------+-----------+-------------+-------------+-------
   | continuation| saved PC  | function    | delta/type  | args...
   +-------------+-----------+-------------+-------------+-------
```

The ordinary frame overhead is therefore 16 bytes in this configuration; the continuation's extra saved pair is another 16 bytes (`lj_frame.h:35-50`).
The non-FR2 layout combines a 32-bit function reference and a 32-bit PC/link in one slot (`lj_frame.h:53-72`).
Do not read that older compact layout as a usable layout for arbitrary native 64-bit references.

Frame type encodings are unusually economical (`lj_frame.h:14-30`):

```text
FRAME_LUA     000    aligned bytecode PC; bit 2 is not a separate type bit
FRAME_C       001    byte delta | type
FRAME_CONT    010    byte delta | type
FRAME_VARG    011    byte delta | type
FRAME_LUAP    100    Lua PC form; distinguished by typep when needed
FRAME_CP      101    protected C entry
FRAME_PCALL   110    fast pcall frame
FRAME_PCALLH  111    fast pcall while hook active
```

A Lua PC is 4-byte aligned, so its low **two** bits identify the Lua form; bit 2 may naturally be set in a real PC.
Other links are 8-byte-aligned deltas and can spend three low bits on the full marker.
This distinction is why `frame_type` masks 3, `frame_typep` masks 7, and `frame_sized` clears 7 (`lj_frame.h:28-30,75-85`).
It would be wrong to interpret every link using only a three-bit enum.
For a Lua link, the caller frame is reconstructed from the preceding call instruction's A operand:
`frame_prevl(f) = f - (1 + LJ_FR2 + bc_a(frame_pc(f)[-1]))`.
Other frames subtract the stored byte delta (`lj_frame.h:108-111`).
This saves an explicit previous-frame pointer on every ordinary Lua call, trading it for a call-instruction read when walking/returning.

Native C-frame offsets are a separate architecture ABI, not these value-stack headers.
For arm64, `CFRAME_SIZE` is 208 and the saved PC, L, MULTRES, ERRF, and NRES offsets are explicitly enumerated (`lj_frame.h:194-202`).
The C-frame pointer also carries resume/unwind flags (`lj_frame.h:275-277,292-294`).
These C frames are not created once per Lua-to-Lua call; VM entry and C calling are visibly separate from `BC_CALL` (`vm_arm64.dasc:516-587,3517-3527,4111-4144`).

### 2.2 Calls are stack rebases plus header dispatch

On x64, `CALL`/`CALLM` locate the tagged callable at the caller's A slot, check that it is a function, rebase to `old_BASE + A*8 + 16`, and enter `ins_call` (`vm_x64.dasc:4219-4228`).
The function is now precisely at `new_BASE-16`, and arguments are already at the new base.
There is no argument tuple and no allocation on this ordinary path.
`CALLM` first adds the dynamic `MULTRES` count from the preceding expression (`vm_x64.dasc:4219-4223`).

The x64 call macros are short (`vm_x64.dasc:239-254`):

```asm
; ins_call, with BASE already changed
mov [BASE-8], PC           ; caller return address
mov PC, LFUNC:RB->pc
mov RAd, [PC]             ; first instruction is function header
movzx OP, RAL
movzx RAd, RAH
add PC, 4
jmp aword [DISPATCH+OP*8]
```

The callee's first instruction selects the entry strategy, so fixed Lua functions, vararg Lua functions, C functions, and builtin fast functions share the same call mechanism (`vm_x64.dasc:240-254,4788-4917,1192-1205`).
The important saving is avoiding a native call/return and maintaining hot VM registers across the language call.
The dependency chain still includes callable → entry PC → header → handler; specialization can reduce guards but cannot wish away this chain.

The arm64 version decodes a header and branches through the same dispatch table (`vm_arm64.dasc:257-272`):

```asm
str PC, [BASE, FRAME_PC]   ; ins_call
ldr PC, LFUNC:CARG3->pc
ldr INSw, [PC], #4
add TMP1, GL, INS, uxtb #3
 decode_RA RA, INS
ldr TMP0, [TMP1, #GG_G2DISP]
 add RA, BASE, RA, lsl #3
br_auth TMP0
```

Here `RA` is precomputed as the prospective end of the frame, and `RC` is arguments in **bytes**, not x64's `nargs+1` (`vm_arm64.dasc:257-272,3510-3527,4052-4059`).
`FRAME_FUNC` is -16 and `FRAME_PC` is -8 (`vm_arm64.dasc:205-206`).
The authenticated branch macro belongs to the architecture backend; the convention must not be transcribed as a raw Rust function call.

Fixed-argument entry checks the computed frame end against `maxstack`, then fills missing parameters with nil (`vm_x64.dasc:4812-4836`; `vm_arm64.dasc:4044-4065`).
Lua silently accepts excess positional arguments here; Python cannot borrow that semantic shortcut.
`FUNCF` performs `hotcall` when JIT support is present; `IFUNCF` is the ordinary interpreter body (`vm_x64.dasc:4800-4814`; `vm_arm64.dasc:4032-4046`).
The hotcount is JIT-oriented work, not a necessary property of fast calling.

Vararg entry creates a second frame after the incoming argument region, saves `FRAME_VARG | delta`, copies fixed arguments into it, and clears their old slots to help GC (`vm_x64.dasc:4845-4887`; `vm_arm64.dasc:4074-4109`).
The original incoming region retains the variable arguments.
`VARG` copies a requested count, fills nil, or copies all extras and updates `MULTRES`; copying all may grow the stack (`vm_x64.dasc:4403-4468`).
This is an elegant Lua multiple-result protocol, not a substitute for Python `*args` tuple semantics.

### 2.3 Stack checks are amortized per frame, with a deliberate emergency margin

`lj_state.c:42-60` explains why metamethod setup may write above `maxstack` before the callee header checks capacity.
The extra physical slots prevent relocation while C helpers are holding `TValue *` arguments.
The required margin is five slots plus two more for FR2 (`lj_state.c:49-55`).
This is a tightly proved internal contract, not permission for unchecked arbitrary writes.

Growth approximately doubles a stack up to a configured cap (`lj_state.c:110-122`).
Reallocation fixes `base`, `top`, the JIT base if relevant, and every open-upvalue slot pointer (`lj_state.c:64-89`).
New slots are initialized to nil (`lj_state.c:79-81`).
Overflow reserves error-handling room and has a second-overflow escape path (`lj_state.c:123-151`).
Thus stack growth is cold but not just `realloc`: every embedded pointer contract matters.

The arm64 growstack slow path publishes base/top and PC, calls `lj_state_growstack`, reloads the function/base/argument count, and retries the header (`vm_arm64.dasc:493-510`).
The x64 version has distinct fixed/vararg preparation and the same retry pattern (`vm_x64.dasc:543-569`).
Consequently the common entry needs one capacity comparison, while rare growth pays publication and reconstruction.

### 2.4 Returns and tail calls exploit Lua's caller instruction

`RET`/`RETM` use a result count plus one; `RETM` adds the dynamic preceding-result count (`vm_x64.dasc:4472-4486`).
`RET1` directly copies one value into the callee function slot; `RET0` avoids the general result-copy loop (`vm_x64.dasc:4489-4517`).
Return uses the saved caller PC to read the expected-result count and A operand, moves results down, reconstructs caller BASE, reloads constants, and dispatches (`vm_x64.dasc:4489-4525`).
Missing requested results are filled with nil (`vm_x64.dasc:4527-4536`).
The analogous arm64 paths are `vm_arm64.dasc:3755-3852`.
Most Python returns need exactly one value; this entire dynamic result-count machinery is avoidable.

`CALLT` keeps the current return link, moves the new callable and arguments down over the old frame, and calls without growing language depth (`vm_x64.dasc:4235-4289`; `vm_arm64.dasc:3535-3584`).
`CALLMT` adds preceding multiple results before doing this (`vm_x64.dasc:4230-4234`; `vm_arm64.dasc:3529-3534`).
Vararg tail calls first remove the extra vararg link, and fast-function tail calls may have to reconstruct KBASE (`vm_x64.dasc:4268-4289`).
The benefit is bounded stack depth; the price is argument movement plus losing a language frame.
Python traceback/frame observability makes general adoption a poor default.

### 2.5 Continuation frames turn nested language work into ordinary calls

`mmcall` prepares a continuation, metamethod callable, and two operands above the caller's fixed frame; assembly later supplies the saved PC and frame delta (`lj_meta.c:110-136`).
The comments show destinations for three continuation classes: copy a result, test-and-branch, or ignore (`lj_meta.c:115-125`).
Equality and ordering helpers choose `lj_cont_condt`/`lj_cont_condf` and return the prepared call base (`lj_meta.c:404-427,459-496`).
They do not synchronously re-enter a fresh C interpreter for the metamethod body.

On return, continuation dispatch restores caller base, PC, and constant base, ensures one valid result slot, and jumps to the continuation (`vm_x64.dasc:690-708`; `vm_arm64.dasc:619-638`).
`cont_ra` copies to the destination encoded by the original instruction; `cont_nop` resumes; conditional continuations examine the result and branch (`vm_x64.dasc:790-797,868-871,939-956`; `vm_arm64.dasc:807-832`).
This is a reusable architecture for Python descriptor calls, `__bool__`, reflected comparisons, and `__exit__`.
Python needs more continuation states, but the underlying win survives: one interpreter loop, explicit resumable VM state, no recursive native interpreter activation.

### 2.6 Numeric and generic loops specialize the protocol, not merely arithmetic

Numeric loops reserve four consecutive slots: internal index, stop, step, and visible loop variable (`vm_x64.dasc:4551-4554`; `vm_arm64.dasc:3855-3858`).
`FORI` validates/initializes; `FORL`/`IFORL` increments and branches, with separate positive/negative step tests (`vm_x64.dasc:4556-4647`; `vm_arm64.dasc:3860-3927`).
The integer path checks overflow on increment; the floating path handles direction and comparison separately (`vm_x64.dasc:4590,4648-4705`; `vm_arm64.dasc:3888-3890,3919-3955`).
The visible induction variable is distinct from internal loop state, so assigning the former does not replace the control counter.

Generic `ITERC` arranges `(state, control)` arguments and calls the iterator like a regular two-argument function (`vm_x64.dasc:4291-4304`; `vm_arm64.dasc:3586-3598`).
`ITERL` stops on nil, otherwise saves the first result as the next control variable and branches (`vm_x64.dasc:4707-4732`; `vm_arm64.dasc:3957-3984`).
Python cannot stop on a value sentinel: `None` is a valid yielded value.

`ISNEXT` checks exact fast-function ID `next`, a table state, and nil control; on success it initializes an internal index and jumps to `ITERN` (`vm_x64.dasc:4370-4384`; `vm_arm64.dasc:3653-3678`).
`ITERN` walks table array storage and then hash nodes directly, skipping holes and producing key/value pairs (`vm_x64.dasc:4306-4368`; `vm_arm64.dasc:3600-3651`).
It reads the adjacent `ITERL` target itself and skips that dispatch.
This eliminates a general function call and fuses iterator success with the loop branch.
If the entry guards fail, `ISNEXT` rewrites itself to `JMP` and `ITERN` to `ITERC`, including a JIT-patched corner case (`vm_x64.dasc:4385-4400`; `vm_arm64.dasc:3680-3696`).
Borrow guarded specialization, not Lua's traversal order or its exact one-way patching policy.

`LOOP` is explicitly not a jump: it exists to detect hot loops and expose scope/extent to the trace recorder (`vm_x64.dasc:4734-4742`; `vm_arm64.dasc:3986-3994`).
`ILOOP` merely dispatches; `JLOOP` enters machine code; `JMP` directly adjusts PC (`vm_x64.dasc:4744-4790`; `vm_arm64.dasc:3996-4028`).
Retain a future backedge hook, but an interpreter-first Python VM need not execute a dedicated no-op solely to support a tracing JIT that does not yet exist.

### 2.7 Comparisons consume the following jump; truth tests may preserve a value

Relational handlers consume the next `JMP`'s displacement directly and dispatch from the chosen target, rather than materializing a boolean and executing a second opcode (`vm_x64.dasc:2977-3047`; `vm_arm64.dasc:2407-2468`).
Integer-integer, mixed numeric, floating, and metamethod paths are distinct.
The x64 comments explicitly call out unordered floating comparisons and NaN semantics (`vm_x64.dasc:3020-3023`).
Do not replace negated floating comparisons with naively inverted ordered condition codes.

Equality has value/value, string-constant, number-constant, and primitive-tag forms (`vm_x64.dasc:3035-3241`; `vm_arm64.dasc:2462-2635`).
Interned string equality can be a tagged-pointer comparison; table/userdata equality may call a metamethod (`vm_x64.dasc:3140-3167,3180-3192`).
Python string equality cannot assume every equal Unicode string is interned.

`IST`/`ISF` test Lua truth, while `ISTC`/`ISFC` also copy the chosen operand (`vm_x64.dasc:3245-3265`; `vm_arm64.dasc:2639-2670`).
This implements value-preserving short-circuit expressions without manufacturing boolean values.
Lua's tag ordering makes the truth test one threshold comparison; arm64 uses conditional selection of PC (and destination register) (`vm_arm64.dasc:2639-2670`).
The operand-preserving structure transfers; the trivial truth predicate does not.

### 2.8 Fast functions avoid the generic C bridge on the successful case

Function headers carry an `ffid`; Lua functions are 0, ordinary C functions 1, fast functions greater than 1 (`lj_obj.h:455-479`; `lj_ff.h:9-17`).
`.ffunc_1` and `.ffunc_2` check minimum arity then branch directly to a cold fallback on failure (`vm_x64.dasc:1192-1205`).
For example `type` reads a tag, chooses a type-name upvalue, writes the result into the return slot, and jumps to a shared return path (`vm_x64.dasc:1258-1276`).
Successful simple builtins need not publish all VM state or call an ABI C function.

`LJLIB_ASM` declares C fallback bodies; `type` reuses the argument check from `assert`, while `next`'s fallback validates/errors (`lib_base.c:44-86`; `lj_lib.h:82-83`).
The shared fallback publishes base/top/PC, ensures native helper stack space, invokes the C body, and reloads BASE (`vm_x64.dasc:2190-2211`).
The result protocol is `nresults+1`, 0 for retry, or -1 for a tail call (`lj_lib.h:27-31`; `vm_x64.dasc:2211-2225`).
`lj_lib.h:13-24` explicitly requires that retry make progress or the VM loops forever.
Python should normally use a one-way generic fallback rather than an implicit retry protocol, particularly when user hooks may have side effects.

### 2.9 Error routing: cheap protection is not cheap throwing

`lj_err.c:21-82` documents internal versus external unwinding.
Its statement that handler setup is zero-cost refers to unwinder registration, not to a `pcall(f, ...)` having the same execution cost as calling `f`.
`pcall` itself checks stack space, creates a `FRAME_PCALL` link, copies/rearranges the call window, remembers hook activity, and dispatches (`vm_x64.dasc:1523-1542`).
Successful return recognizes the protected marker and prepends true (`vm_x64.dasc:397-409`).

The language-frame walker recognizes Lua, C, protected C, continuation, vararg, and fast protected frames (`lj_err.c:109-190`).
Cleanup closes open upvalues, moves the error value, and relimits overflowed stacks (`lj_err.c:97-106`).
The external DWARF personality has search and cleanup phases and transfers control to VM landing pads (`lj_err.c:437-495`).
Windows SEH integration is separate (`lj_err.c:251-283`).
Internal unwinding instead chooses the matching VM unwind entry directly (`lj_err.c:768-795`).
External throwing initializes a thread-local unwind exception and calls `_Unwind_RaiseException` (`lj_err.c:746-761`).
LuaJIT explicitly warns that external mode needs unwind information throughout the intervening C call chain (`lj_err.c:30-39,53-70`).
The generated host VM references `_lj_err_unwind_dwarf` in its `__eh_frame` (`lj_vm.S:2186-2199`).

This architecture is valuable for crossing C/C++ frames, but there is no reason to make frequent Python `StopIteration` cross the Rust/native stack at all.
Absence of a CPython C-API compatibility requirement removes much of the motivation for that choice.

### 2.10 Coroutines have distinct value stacks, not preserved native stacks

A new Lua thread allocates its own stack and initializes base/top (`lj_state.c:173-187,362-378`).
Its `cframe` starts null and its status starts `LUA_OK` (`lj_state.c:362-378`).
The default initial capacity is `LJ_STACK_START = 2*LJ_STACK_MIN`, plus the extra margin, rather than an exact per-function allocation (`lj_state.c:35-40,173-187`).
`lua_resume` accepts only an inactive, initial-or-yielded state and enters `lj_vm_resume` (`lj_api.c:1229-1239`).
Resume creates a C entry frame; initial resume behaves like a call, while resumed yield behaves like a return delivering supplied values (`vm_x64.dasc:575-615`; `vm_arm64.dasc:516-555`).
`lua_yield` moves yielded results, clears `cframe`, sets `LUA_YIELD`, and returns -1 on its regular supported path (`lj_api.c:1188-1203`).
Hooks have a special pseudo-continuation and unwind path; yielding across unsupported C boundaries errors (`lj_api.c:1204-1225`).
Thus suspended language state lives in the coroutine's value stack; ordinary native activations are not saved wholesale.

### 2.11 Observed bytecode and interpreter-only measurements

Command run in `src/`:

```sh
./luajit -bl -e 'local function fixed(a,b) return a+b end; local function calls(a,...) local x=fixed(a,2); return fixed(x,... ) end; local function multi(f,g) return f(1,g()) end; local function loops(t,n) local s=0; for i=1,n do s=s+i end; for k,v in pairs(t) do s=s+v end; for i,v in ipairs(t) do s=s+v end; while s<n do s=s+1 end; return s end; local function branches(a,b,c) if a<b then return a==b end; return a and b or c end; return fixed,calls,multi,loops,branches'
```

Selected actual sequences, compacted with semicolons between instructions; instruction numbers retained:
```text
calls(a,...):
0001 UGET 1 0; 0002 MOV 3 0; 0003 KSHORT 4 2; 0004 CALL 1 2 3
0005 UGET 2 0; 0006 MOV 4 1; 0007 VARG 5 0 1; 0008 CALLMT 2 1
multi(f,g):
0001 MOV 2 0; 0002 KSHORT 4 1; 0003 MOV 5 1; 0004 CALL 5 0 1; 0005 CALLMT 2 1
numeric loop:
0005 FORI 3=>0008; 0006 ADDVV 2 2 6; 0007 FORL 3=>0006
pairs(t):
0010 CALL 3 4 2; 0011 ISNEXT 6=>0013; 0012 ADDVV 2 2 7
0013 ITERN 6 3 3; 0014 ITERL 6=>0012
ipairs(t):
0017 CALL 3 4 2; 0018 JMP 6=>0020; 0019 ADDVV 2 2 7
0020 ITERC 6 3 3; 0021 ITERL 6=>0019
while s<n:
0022 ISGE 2 1; 0023 JMP 3=>0027; 0024 LOOP 3=>0027
0025 ADDVN 2 2 0; 0026 JMP 3=>0022
a and b or c:
0009 ISF 0; 0010 JMP 3=>0013; 0011 ISTC 3 1; 0012 JMP 3=>0014
0013 MOV 3 2; 0014 RET1 3 2
```

In this emitted example `ipairs` takes `ITERC`, not the table-traversal `ITERN` path.
Printed comparison+JMP pairs are two words but the comparison handler consumes the JMP target without a second dispatch.
No timing claim follows merely from printed opcode counts.

A separate actual run measured interpreter behavior, not JIT throughput:

```sh
./luajit - <<'LUA'
jit.off()
local N=200000
local function ok(x) return x+1 end
local function bad() error('x',0) end
local cases={
 {'call',function() local s=0; for i=1,N do s=s+ok(i) end; return s end},
 {'pcall-ok',function() local s=0; for i=1,N do local good,x=pcall(ok,i); s=s+x end; return s end},
 {'pcall-error',function() local s=0; for i=1,N do local good,x=pcall(bad); if not good then s=s+1 end end; return s end},
 {'resume-yield',function() local co=coroutine.create(function() for i=1,N do coroutine.yield(i) end end); local s=0; for i=1,N do local good,x=coroutine.resume(co); s=s+x end; return s end}}
for _,c in ipairs(cases) do local t={}; local checksum; for r=1,5 do collectgarbage(); local a=os.clock(); checksum=c[2](); t[r]=(os.clock()-a)*1e9/N end; table.sort(t); print(c[1],string.format('min %.2f median %.2f ns/op',t[1],t[3]),checksum) end
print(jit.version, jit.arch, jit.os, 'JIT enabled:',jit.status())
LUA
```

| Case, 200,000 operations/sample | Minimum ns/op | Median of 5 ns/op | Checksum |
|---|---:|---:|---:|
| direct Lua call plus loop/sum | 5.47 | 5.51 | 20000300000 |
| successful `pcall` plus loop/sum | 8.34 | 8.34 | 20000300000 |
| `error('x',0)` caught by `pcall` | 15249.68 | 15377.88 | 200000 |
| coroutine resume/yield plus sum | 16.62 | 16.88 | 20000100000 |

Reported executable: `LuaJIT 2.1.1794386141 arm64 OSX`; `jit.status()` began with false.
These are CPU-time averages including loop bodies, builtin/global lookup differences, and distinct result handling, not isolated instruction latencies.
No harness subtraction, affinity control, hardware-counter collection, or confidence interval was performed.
The throw/catch result is nevertheless strong evidence against assuming that successful protected-call cost predicts throw cost on this supplied build.
It is **not** a measured cost for Python exceptions or for a hypothetical VM-local unwind engine.

## 3. Python semantic gaps

### 3.1 Calls and binding

Python binding includes positional-only, positional-or-keyword, keyword-only, defaults, `*args`, `**kwargs`, duplicate arguments, and expansion ordering/errors.
The authoritative semantics are [Python 3.12 calls](https://docs.python.org/3.12/reference/expressions.html#calls).
A fixed Lua header's nil fill and ignored extras are invalid substitutes.
General binding must distinguish missing from explicit `None`, and defaults are shared values, not re-evaluated expressions.
Keyword binding must reject a positional-only parameter passed by name unless that name is being collected independently into `**kwargs` under the language's rules.
Expansion may execute Python code and fail after prior expressions have already run; fallback must never re-evaluate them.

CPython supplies direct precedent, not just analogy: [CPython 3.11 `CALL_PY_EXACT_ARGS`](https://github.com/python/cpython/blob/3.11/Python/ceval.c#L4811-L4843) guards function version and exact argument count, pushes an interpreter frame, and switches directly to it.
The [3.12 definition](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L2759-L2785) also explicitly guards available stack capacity before unchecked frame push.
Both still copy arguments into `localsplus`; our outgoing-window aliasing proposal goes further and depends on a compiler contract.
[`CALL_PY_WITH_DEFAULTS`](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L2787-L2826) has a separate defaults path.
Specialization eligibility must already exclude unsatisfied keyword-only arguments and preserve varargs/varkw requirements; an argument-count equality test alone is insufficient.

### 3.2 Methods, recursion, and observable frames

Method access can run descriptors, custom `__getattribute__`, or `__getattr__`, and can return any callable or non-callable object.
Only a guarded standard binding case can produce a raw function and implicit receiver without constructing a bound-method object.
`m = obj.method` must still produce the normal observable result when it escapes.
See [descriptor invocation](https://docs.python.org/3.12/reference/datamodel.html#invoking-descriptors).
CPython's [method attribute specializations](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L2561-L2607) cache descriptors with type/key guards and leave a callable/receiver pair.
Its [CALL window convention](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L2653-L2676) explicitly represents method+self versus ordinary callable.

Tracebacks, tracing/profiling, `sys._getframe`-style APIs if supported, and recursive-depth policy make frames observable.
General tail-call elimination would delete observable Python frames; this report recommends no `CALL_TAIL` in the public initial opcode set.
The standard-library frame API is documented at [`sys._getframe`](https://docs.python.org/3.12/library/sys.html#sys._getframe).
Even if that implementation-specific API is omitted, exception tracebacks still need language call frames.
Python recursion depth must be enforced separately from native stack growth.

### 3.3 Iteration and numeric loops

Python `for` evaluates its iterable once, obtains an iterator, repeatedly calls the iteration protocol, and catches exhaustion; see [the for statement](https://docs.python.org/3.12/reference/compound_stmts.html#the-for-statement).
Builtin `range` is an ordinary globally resolved callable and may be rebound.
Do not compile syntactic `range(...)` into arithmetic without a runtime identity/type guard.
An exact range iterator is a safer specialization boundary; CPython implements that boundary in [`FOR_ITER_RANGE`](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L2415-L2433).
Python integers are unbounded; `range` is stop-exclusive; Lua's numeric loop is not the same abstraction.

List iterators must follow the list's current logical length as mutation occurs, rather than hoisting the original bound or retaining a possibly reallocated element pointer.
Dict iteration must preserve insertion order and detect invalidating mutation according to the chosen Python-compatible contract.
See [mutable sequence iterator behavior](https://docs.python.org/3.12/library/stdtypes.html#common-sequence-operations) and [dictionary view iteration](https://docs.python.org/3.12/library/stdtypes.html#dictionary-view-objects).
Lua table hash-node traversal cannot supply either ordering or Python's mutation behavior.

### 3.4 Truth and comparisons

Python false values include zero numerics and empty containers; user truth can call `__bool__` or `__len__`, validate a result type, and raise.
See [truth value testing](https://docs.python.org/3.12/library/stdtypes.html#truth-value-testing) and [`object.__bool__`](https://docs.python.org/3.12/reference/datamodel.html#object.__bool__).
`and`/`or` return operands, so copying the tested value must survive a nested truth-method call or exception.

Rich comparison can return a non-bool, invoke reflected methods with subclass priority, or return `NotImplemented`.
See [rich comparison methods](https://docs.python.org/3.12/reference/datamodel.html#object.__lt__).
`a == b` may therefore require an arbitrary Python value, whereas `if a == b` additionally truth-tests that value.
Never replace general `x == x` with true: floats can be NaN and user comparisons can be arbitrary.
`is`/`is not` are a separate identity operation.
A chained comparison must evaluate each middle expression once and stop before evaluating the next expression when false; see [comparisons](https://docs.python.org/3.12/reference/expressions.html#comparisons).
Lua's compare+JMP pair is already dispatch-fused; our single logical branch instruction simplifies verification, source origin and future JIT metadata, rather than claiming a dispatch reduction relative to that LuaJIT pair.
Mixed bigint/float comparison requires the number subsystem's exact helper, not a lossy integer-to-double conversion.

### 3.5 Exceptions and suspension

`StopIteration`, `KeyError`, and `AttributeError` can be common, but Python exceptions have identity, payload, chaining, active-handler state, and inspectable tracebacks.
Skipping their objects indiscriminately changes semantics, especially under tracing.
For example, `except KeyError as e` or `sys.exception()` must observe a proper exception.
Only a VM-private protocol result, consumed before crossing an observable Python exception boundary, may avoid materialization.
CPython 3.11's [exception handling notes](https://github.com/python/cpython/blob/3.12/Objects/exception_handling_notes.txt) eliminate dynamic block-stack setup with PC-indexed tables, not the semantic exception object.

`finally` must run for return, exception, break, continue, and generator close; its own control transfer can override the pending one.
`with` must save the exit method and can suppress an exception by truth-testing its result.
See [try/finally](https://docs.python.org/3.12/reference/compound_stmts.html#the-finally-clause) and [with](https://docs.python.org/3.12/reference/compound_stmts.html#the-with-statement).
Python 3.12 also includes `except*`/exception groups; table routing must permit compiler-generated group splitting and residual re-raise without a new native unwinding scheme.

Generators have `send`, `throw`, `close`, return values, and `yield from`; coroutines add await delegation and distinct reuse rules.
See [generator methods](https://docs.python.org/3.12/reference/expressions.html#generator-iterator-methods) and [coroutine objects](https://docs.python.org/3.12/reference/datamodel.html#coroutine-objects).
An explicit `StopIteration` escaping a generator is converted to `RuntimeError`, unlike normal generator return ([PEP 479](https://peps.python.org/pep-0479/)).
Python generator suspension does not suspend an arbitrary synchronous caller stack: the generator activation is the ownership unit.
That leaves more room than Lua's coroutine model to heap-allocate only the actual resumable frame.

## 4. Proposed design for our Rust interpreter

**All Rust and assembly below are uncompiled ABI/algorithm sketches, not claims of a built interpreter.**
Use stable-language `#[repr(C)]`, integer offsets, and explicit state machines; no recommendation here depends on nightly Rust tail calls or unwinding through Rust.

### 4.1 Owned frame ABI: BASE-2 callable, BASE-1 raw frame metadata

`BASE` addresses local/argument slot zero. Ordinary locals, cells, and temporaries use the selected 8-byte or 16-byte `Value` representation.
Header metadata is **not a Value**, even when it occupies an addressable slot-sized cell.
A frame walker scans only the callable plus compiler-declared live value slots; it must never interpret header bits as tags.

```rust
#[repr(C)]
struct LinkPrefix {                 // exactly 16 bytes
    caller_base: u32,                // absolute slot index in SAME storage
    resume_pc: u32,                  // caller's next bytecode word index
    return_dst: u32,                 // caller-relative value slot
    flags: u16,                     // frame kind, boundary, call-word length
    continuation: u16,              // ReturnValue, TruthBranch, Compare, etc.
}
#[repr(C)]
struct FrameTail8 { frame_slots: u32, aux: u32 }
#[repr(C)]
struct FrameTail16 { frame_slots: u32, aux: u32, reserved: u64 }

// Value8/Value16 are the value-representation slice's chosen concrete types.
#[repr(C)]
struct FrameHeader8 { link: LinkPrefix, callable: Value8, tail: FrameTail8 }
#[repr(C)]
struct FrameHeader16 { link: LinkPrefix, callable: Value16, tail: FrameTail16 }
```

```text
Value8:   [ link word 0 ][ link word 1 ][ callable ][tail8] | locals...
             BASE-4        BASE-3        BASE-2    BASE-1 | BASE
          <----------------- 32 bytes ----------------->

Value16:  [      LinkPrefix16          ][ callable16 ][tail16] | locals...
                    BASE-3                 BASE-2     BASE-1  | BASE
          <--------------------- 48 bytes ------------------>
```

Thus the two invariant accesses are callable at `BASE-2` and frame size/aux at `BASE-1` under **both** value widths.
The prefix is accessed by fixed byte offsets, not assumed to occupy the same number of slots.
Compared with LuaJIT GC64's 16-byte header, our extra explicit return destination, caller index, state flags, and frame size cost 16 bytes with Value8 or 32 bytes with Value16.
This buys independent call encoding, relocation-safe walking, and nontrivial Python continuation/boundary support.
At 8 local slots the total header+locals footprint is 96 versus 176 bytes; these are arithmetic footprints, not measured cache misses.

Reserve flag bits 0..2 for call-site length in bytecode words (1..7; zero reserved), then kind/boundary/escaped-frame/aux-present bits.
`resume_pc - call_words(flags)` identifies the suspended caller's raising call instruction without reverse-decoding variable-width CALL extensions.
Here call_words includes the WIDE prefix and every extension word; bytecode origins and exception-region PCs must name the same full logical instruction start.
Return normally uses `resume_pc` directly; it does not decode the caller instruction's argument/result fields.
`frame_slots` is callee locals+temporary capacity, excluding header; `aux` is `u32::MAX` unless a lazily allocated `FrameAux` or storage-boundary record is needed.
`caller_base = u32::MAX` marks the outer VM entry. Refuse frame/storage sizes that overflow these encodings with a Python-level resource error.
Frame kind/aux tag determines how to interpret `aux`; never overload it without that tag.

A thread owns a growable ordinary-frame storage buffer and an explicit active cursor `{owner, base, pc}`.
`owner` is the thread buffer or a rooted resumable-frame handle; hot ordinary-frame execution caches a derived BASE pointer.
A call pushes a logical frame by updating this cursor, not by recursive Rust evaluation.
The selected frame header is laid out in raw slot storage with sufficient alignment; initialize header fields before publishing a frame to GC.
Use integer indices across all possible allocation/GC/growth operations; materialize raw pointers only inside a no-relocation region.
`Vec<Value>` must not falsely claim raw metadata lanes are initialized Values: use a dedicated raw `SlotStorage` allocation and a verified frame scanner.

### 4.2 Outgoing windows and the call opcode family

Contract with bytecode design: instructions start `OP|A|C|B`, with WIDE/extensions as specified there; specialized calls preserve the same operands and cache words.
Every outgoing argument window is disposable after call entry and has enough preceding space for the whole frame header.
Compiler locals that remain live cannot overlap it. This is stronger than merely reserving callable plus one link slot.
Frame metadata writes must not overwrite unconsumed argument expressions or a live caller register.

| Opcode family | Operands and action |
|---|---|
| `CALL` / `CALL_PY_EXACT` | A=caller destination, B=argbase, C=npos, X=call-cache ID; callable at B-2 |
| `CALL_PY_DEFAULTS` | Same format; guarded contiguous positional defaults path |
| `CALL_KW` / specialized KW shape | A,B as above; C=total supplied values; X=site/cache ID whose immutable descriptor carries the keyword-name tuple constant index; trailing values are keywords |
| `CALL_EX` | A=destination, B=call/header anchor, C=source base containing packed tuple and dict-or-private-absent at C,C+1; X=cache |
| `CALL_METHOD` / exact method forms | A,B as CALL; B holds receiver-or-NoSelf, B+1... explicit args; C counts explicit args; callable at B-2 |
| `CALL_BUILTIN` / exact builtin ID | Same ordinary window; identity/signature guards; no privileged resolution by source name |
| `RETURN` / `RETURN_NONE` | One Python result; route via header destination/continuation, never MULTRES |
| `YIELD_VALUE`, `RESUME`, `SEND` | Explicit resumable transitions, not ordinary multi-result calls |

`CALL_METHOD` includes the receiver as argument zero when present; for NoSelf it compacts explicit args down by one before ordinary entry.
The optimization's main saving is avoiding a bound-method allocation, not promising zero stores in every unbound case.
NoSelf is private and never confused with Python `None`; it cannot escape into user locals or argument binding.

Exact positional entry: guard exact Python function kind, function/signature version, no unsatisfied keyword-only parameters, and accepted npos.
The simplest eligible specialization excludes varargs/varkw entirely; separate versions can construct required empty tuple/dict objects without pretending they are absent.
For exact arity, existing argument slots become locals directly; initialize other *live* locals to Unbound before they can be scanned or read.
For positional defaults, fill only missing trailing parameters from the current guarded defaults object.
A function version must change when code/defaults/kwdefaults/signature-relevant state changes.
Check frame end once, growing before creating cached slot pointers; check logical recursion limit separately.

The cold binder consumes already-evaluated rooted values, never reevaluates expressions.
It maps positional arguments, resolves interned keyword IDs, detects duplicates, fills defaults, validates positional-only/keyword-only rules, builds `*args` tuple and fresh `**kwargs` dict when required, and emits accurate TypeErrors.
For stable keyword shapes, cache a versioned keyword-ID→parameter-index plan; cache only the mapping, not a false assumption that defaults cannot change.
`CALL_EX` preserves language expansion ordering and duplicate-key checks before entering this binder.
All binder failure paths retain the original callsite for traceback attribution and discard only initialized temporary roots.

Sketch of exact entry on arm64, assuming width-dependent offsets and prevalidated index arithmetic:

```asm
; illustrative only: Value16 callable needs payload/tag handling, omitted here
; never use this sketch as an 8-byte-only ABI specification
ldr  xcallee, [xwindow, #CALLABLE_PAYLOAD_OFF]
ldr  wtmp, [xcallee, #FUNCTION_VERSION_OFF]
cmp  wtmp, wcache_version
b.ne call_generic
; signature + nargs eligibility guards precede frame publication
add  xend, xargbase, xframe_bytes
cmp  xend, xstack_limit
b.hi grow_and_reload
; write prefix, callable and tail; publish initialized root coverage
mov  xbase, xargbase
b    dispatch_callee_entry
```

With Value8, moving one argument is ordinarily one 8-byte load/store pair; Value16 requires both payload and tag, often one paired load/store on arm64 but twice the data traffic.
Do not quote paired instructions as halving memory bandwidth or guaranteeing a speedup.
Argument-window aliasing avoids **both** widths' extra copy; generic binding and method compaction still move real bytes.

### 4.3 Builtin entries and explicit continuations

Start with identity-guarded exact-type `len`, `type`, and a few iterator/string/container operations selected by profiles.
An asm fast entry may directly inspect an exact builtin's size/type field and write one result.
A tracing-GC pointer result needs rooting but no refcount increment/decrement; allocation or user callbacks force a published-state slow path.
Builtin `len` on a user object routes through `__len__` and validates the result; it is not a field load.
Fallback is one-way to a complete Rust implementation with explicit `Ok(Value) / Error` result, not LuaJIT's implicit retry-until-types-change convention.
Calls that invoke Python code return an explicit VM action, not a nested Rust interpreter call.

Use small continuation IDs instead of raw code pointers in language frame headers.
Continuation payloads are stored in rooted scratch slots plus a tagged `FrameAux` arena record only when needed.
Examples: StoreResult, TruthBranch, RichCompareTryReflected, RichCompareTruth, DescriptorResult, WithExitTruth, IteratorNext, AwaitSend.
Preserve original operator/callsite/operands and already-executed-method status so resumption cannot repeat side effects.
A comparison may first receive NotImplemented, then invoke the reflected method, then truth-test the non-bool result; these are distinct transitions.
Continuation dispatch can be a compact switch/table chosen by the dispatch owner, with backend-valid indirect branch landing pads.

### 4.4 Branching, range loops, and iterator protocols

Offer value-producing comparison plus `BR_CMP_VV/VK`, identity-branch, truth-branch, and operand-preserving truth-branch families.
The bytecode slice's concrete `BR_CMP_VV/VK` uses A=lhs register, B=rhs register/constant, C=comparison ID plus a sense bit, followed by a signed displacement from full next_pc.
The sense bit negates the final truth result; it does not rewrite `!=` as inverted `==`, or `>=` as inverted `<`, for general Python objects.
Exact primitive fast paths branch directly; slow rich comparisons and truth methods use the same explicit continuation engine.
`TRUTH_COPY_BRANCH dst,src,target,polarity` preserves src in a rooted slot until truth completes and copies the original operand, not the bool returned by `__bool__`.
For chained comparisons, keep the middle operand live, evaluate the next one only on success, and distinguish condition-context from value-context result semantics.
Float NaN and bigint/float boundaries must use the numeric slice's tested comparison rules.
Use actual fused branch operands rather than requiring a standalone JMP dispatch; bytecode encoding may still place an extension word after the operation.

Generic next returns a tagged outcome, not a magic Python Value:

```rust
enum NextOutcome<V> { Yield(V), Done, Error }
enum LookupOutcome<V> { Found(V), Missing, Error }
```

These are semantic sketches; the fast asm ABI may use status registers plus a rooted result slot instead of a large Rust enum.
The bytecode slice's `ITER_NEXT` (A=destination, B=iterator, C=cache, X=end displacement) consumes Done internally, branches on Yield, and routes Error through normal VM exception handling.
Its exact list/dict/range forms are guarded specializations, not separate source-syntax numeric-for semantics.
For user `__next__`, a real raised StopIteration (including subclasses) becomes Done only at this protocol boundary; preserve instrumentation and traceback behavior before consumption.
Explicit `next(it)` without default must materialize/propagate exhaustion, while `next(it, default)` may consume it.

Specialized exact list/tuple next reads iterator index and current owner storage, checks the proper bound, returns the element, advances, and branches in one handler.
Never cache a list backing-array pointer across arbitrary Python execution.
Dict next walks the ordered entry structure through a tables-slice API and validates mutation state; it does not inspect Lua-style hash buckets.
Its guard cannot be a generic dict version that increments on every existing-value assignment if that would reject otherwise legal iteration.
A structural epoch plus required size/key checks should be specified and tested with the dict owner.

Exact range-next holds hidden current, step, and remaining count, separate from the user induction-variable slot.
Prefer remaining-count termination to repeatedly comparing a changing value against stop.
A small-int fast state is entered only after checked construction of count and arithmetic bounds; range values/counts that do not fit go to the bigint iterator state.
When the last small result is emitted, do not overflow computing an unused following value.
On required promotion, preserve the next not-yet-yielded mathematical value and remaining count; no repeated item or skipped value.
The yielded Python value still needs its normal representation; Value8 payload limits and Value16 full-i64 immediates change where promotion begins.
The compiler may elide the iterator object only if it cannot escape or be observed through supported frame inspection; otherwise specialize the real iterator object.

### 4.5 Exception mechanism: tables plus an explicit VM error edge

Use immutable per-code exception regions, not a runtime protected-frame record for every lexical try.
Initial readable representation, before considering compression:

```rust
#[repr(C)]
struct ExceptionRegion {             // 24 bytes, metadata not GC-scanned
    start_pc: u32, end_pc: u32,       // half-open bytecode WORD indices
    handler_pc: u32,
    cleanup_map: u32,                // root/liveness map for handler entry
    payload_base: u32,               // reserved handler slots
    kind: u16, flags: u16,           // except/finally/with/except-star
}
```

Compiler resolves nested regions into non-overlapping innermost-handler spans; handler bodies have their own enclosing cleanup entries.
This makes lookup a binary search for start≤fault_pc followed by end containment; no ambiguous nested-range binary search.
A cold `raise_vm` edge stores the pending exception in a rooted thread field and consults the current code's table.
On a match, clear dead roots according to cleanup_map, install payload/previous-handled-exception slots, set PC=handler, and resume the dispatch loop.
On no match, record traceback state, close any necessary frame resources, pop the logical frame, reconstruct caller fault PC from resume_pc/call_words, and repeat.
Cross-storage boundary records route exceptions back to the owning suspended frame or resume caller rather than subtracting indices in the wrong buffer.
Runtime helpers use explicit result/status returns; never longjmp through live Rust destructors, and never use Rust panic as Python raise.
A helper which calls back into Python requests a VM action and resumes through a continuation; no hidden foreign stack needs unwinding.

The nonthrowing cost of lexical protection is table/code footprint, not a per-entry block push/pop.
Potentially failing helpers still test a result/status; direct exact primitive operations need not poll a global exception flag after every instruction.
PC normally remains cached in the VM; publish the precise fault PC before allocating/calling an error-capable helper.
Attribute/lookup helpers distinguish Missing from Error so `getattr(obj,name,default)` and `hasattr` can consume sanctioned absence without building an exception when semantics/observation allow it.
Do not swallow arbitrary non-AttributeError failures or skip a user `__getattr__`/descriptor.
An explicit `d[key]` miss still produces KeyError; a private Missing result cannot bypass observable `__missing__` on subclasses.
`dict.get` on an exact dict is an appropriate Missing consumer.

For every actual Python raise, construct or reuse the actual raised exception as language semantics require, including its args, cause/context, and suppression flag.
Store traceback entries as compact `(code, fault_pc, frame-handle)` records; materialize public traceback/frame objects lazily without losing locals.
On-demand frame handles refer to `(owner, base, activation_generation)` while live; before such a frame's storage is reused, promote its retained locals to owned GC storage and update the handle.
This makes exception-heavy unwinding with inspectable tracebacks allocate/copy: do not advertise exception objects/tracebacks as free.
An observer that requests traceback/frame state must see complete values at the right instruction, not a later recycled activation.
Keep exception formatting and stringification lazy; those may themselves execute Python.

Implement a tagged pending-transfer record in reserved rooted frame scratch: Normal, Return(value), Break(target), Continue(target), Raise(exception).
Compiler routes all exits across finally/with through this record; cleanup completion resumes the transfer, while a new return/raise from cleanup replaces it.
Entering `with` saves the bound exit action before enter; exceptional exit passes the proper exception triple and truth-tests the return for suppression.
Maintain a handled-exception chain separately from the pending exception, and preserve it across yield/await, nested except, and bare raise.
`except*` compilation invokes exception-group splitting/merging helpers and reroutes unmatched residual groups through the same table engine.
No permanent pcall-style stack frames are needed for these lexical constructs.

### 4.6 Generator/coroutine ownership without copying at each yield

Allocate an owned resumable activation when a generator/coroutine function is called, after argument binding; do not execute its body until the appropriate resume.
The object contains header, code/function roots, exact local/scratch capacity, suspended PC, handled-exception state, delegation state, and execution state.
The frame uses the same BASE/header contract in its own storage, with no eagerly allocated general-purpose coroutine stack.
Recommended states: Created, Running, Suspended, Completed, Closed; reject reentrant resume while Running.
A shared ownership design can serve generator, coroutine, and async-generator kinds, but their protocol validations remain distinct.

Ordinary synchronous calls *from* a heap resumable allocate their child frames on the thread's ordinary frame buffer.
The child's boundary flag and aux record identify the heap caller; do not encode that caller as a fake same-buffer u32 base.
Ordinary frames above that child use normal same-buffer links.
When the synchronous child returns, switch back to the rooted heap frame; a generator cannot execute its own yield while an ordinary synchronous descendant remains active.
Generator-to-generator delegation and await use explicit resume records, not nested Rust evaluation.

```rust
#[repr(C)]
struct ResumeLink<V> {               // illustrative control-arena record
    caller_owner: u64,              // rooted handle ID, not untracked pointer
    caller_base: u32,
    caller_pc: u32,
    result_dst: u32,
    mode: u16, flags: u16,           // send/next/throw/await/close
    prior_handled_exception: V,
}
```

The raw fields occupy 24 bytes; record size is 32 bytes with Value8 or 40 bytes with Value16 when 8-byte aligned.
The owner handle and exception value are explicit GC roots; the record is released/reused when the transition completes, not leaked per yield.
If the representation owner imposes 16-byte alignment on Value16, this record rounds up; do not hardcode the 40-byte figure without that ABI decision.
On yield, store PC and rooted state, change state to Suspended, restore the resume caller cursor, and deliver the yielded value.
`send(v)` writes into the suspended yield-expression result slot; `throw` injects a real exception at the suspended expression's fault/handler location.
`close` injects GeneratorExit with the required close semantics; yielding during close is an error.
Resumption has a separate `ResumeOutcome<V> { Yield(V), Return(V), Error }`; unlike plain `NextOutcome::Done`, it retains a generator's return payload for delegation.
Normal generator return routes `Return(return_value)` to the delegate/resume consumer; explicit public protocol calls materialize StopIteration as necessary.
An escaping explicitly raised StopIteration takes the PEP 479 conversion path, not normal Return.

`yield from` forwards send/throw/close and consumes the delegate's StopIteration.value correctly; no nil sentinel and no discarded return payload.
`await` uses an await-iterator/delegation continuation, with coroutine re-await/reuse checks and asynchronous-generator stop distinctions.
Cancellation is ordinary exception injection at a suspension boundary, so finally/with cleanup uses the existing transfer engine.
The task/event-loop layer remains outside this slice; it receives the yielded awaitable/protocol result, not a saved native stack.

A suspended resumable owns exactly one frame-sized allocation plus protocol state; no minimum Lua-style independently growable stack is reserved for every object.
The callable is rooted at BASE-2 even for this heap frame; while inactive its link describes a suspended activation, and a later resume installs the current boundary record rather than retaining a stale prior caller.
A live heap frame may need owned storage growth only if bytecode design permits dynamically sized scratch; prefer fixed compiler-known capacity to avoid that case.
Closures use GC cell objects, not pointers into either moving thread storage or resumable local storage.
This is essential for slot relocation and frame promotion safety.

## 5. Cross-subsystem contracts

- **Value representation:** BASE slot width is 8 or 16; the two callable/tail accesses stay at BASE-2/-1, with total headers 32/48 bytes. Tag-aware scans exclude raw header metadata. Unbound, NoSelf, and private protocol statuses are not Python None. Small-int comparisons/overflow delegate to numeric rules.
- **GC/allocator:** storage growth and helpers may relocate storage; cached BASE/slot pointers must be reloaded after safepoints. Callers publish active cursor, precise PC, live slots, pending exception, continuation scratch, resume owners, and escaped frame handles. Heap resumable/frame-object writes use the GC slice's barriers; ordinary root-stack writes follow its root-rescan or marking barrier protocol.
- **GC root walking:** frame headers contain live callable roots, not arbitrary collectible PC/link words. Walk contiguous frames with same-storage caller indices and explicit boundary records; trace inactive generator locals from code/PC liveness maps. A full reserved frame is not automatically all initialized roots.
- **Dispatch:** retain BASE, PC, code/constants, stack limit, and VM state in the backend's selected registers. Python-to-Python calls and resumptions switch VM state directly. Error/continuation edges converge without Rust recursion. Backend supplies ABI-correct helper spill/reload and authenticated/BTI-compatible indirect entry where needed.
- **Bytecode/compiler:** A/B/C call conventions and extension lengths as in §4.2; reserve full outgoing headers, disposable windows, maximum local/scratch size, precise throwing PCs, and cleanup/liveness maps. Single-value returns only. Call-length flags recover caller fault PC even with WIDE/cache words. Register allocator must keep caller values live across child windows and continuation execution.
- **Compiler:** emit exception spans, pending-transfer cleanup code, chained-comparison ordering, and generator suspension/resume metadata. No syntactic builtin assumption without a runtime guard. `LOOP` hotcounts are optional; interrupts, pending signals, and debugger hooks must have defined polls at calls/backedges/other bounded intervals.
- **Tables/attributes:** lookup-for-call returns guarded callable+receiver or a full generic descriptor result. Provide exact ordered-dict iteration primitives with the right mutation contract, and tri-state lookups that do not erase user callbacks or error classes. Version guards cover relevant class/MRO/descriptors/instance shadowing.
- **Strings/interning:** keyword names and special method names have stable interned IDs; general Python strings still compare by content. Interning cannot by itself validate keyword binding or attribute cache dependencies.
- **Observability:** lazily materialized frames/tracebacks have stable activation identity and retain live locals before reuse. Monitoring can disable a specialization or request equivalent events. Define recursion limit and traceback fidelity independently of the native stack.
- **Future JIT:** retain code-entry/backedge IDs, exact guards, explicit continuation/deopt states, and frame maps. Do not reserve Lua's MULTRES or trace-slot predictions where Python has no equivalent. A JIT must reconstruct the same logical frames, exceptions, and heap resumable owners.

## 6. Risks & validation plan

This is a design/report deliverable; no Rust interpreter was built and no Rust sketches were compiled.
Only the two LuaJIT command invocations in §2.11 were execution experiments; source reads are the remaining evidence.
No throwaway files or LuaJIT source changes were needed.

| Hypothesis / risk | Specific validation before adoption |
|---|---|
| Window aliasing saves meaningful call work | Compare copied versus aliased 0/1/2/8/32-positional calls, with matched headers and dispatch; report ns/call, instructions, bytes moved, allocations, and 8/16-byte Value results. |
| Exact-call caches avoid binder cost without stale defaults | Monomorphic/polymorphic functions; mutate defaults, kwdefaults and code between calls; exercise positional-only, kw-only, empty/nonempty varargs/varkw, duplicate/missing/unexpected arguments. Compare cold binder and warmed specialization. |
| Method pairs remove allocation safely | Benchmark list-like builtin method, normal Python method, escaped bound method, instance shadowing, data/nondata descriptor, custom getattribute, class/MRO mutation. Count bound-method allocations, not just runtime. |
| Header footprint outweighs explicit metadata savings | Compare 32/48-byte proposed header against compact-PC-derived prototype on tiny recursive calls and broad call trees. Measure L1D misses and return dependency latency; do not compare different semantics. |
| Stack growth has no dangling pointers | Force growth at each call/helper/binder boundary under stress GC; retain cells, exceptions, frame handles, pending finally transfers, and resumed generators. Check upper-limit and error-during-overflow paths. |
| Explicit error routing beats system unwinding for frequent exceptions | `try: pass`, successful/failing exact dict lookup, AttributeError via descriptor/getattr, StopIteration at exhaustion, actual explicit raise+catch at depths 1/8/64; separate object creation, traceback capture, table search and frame cleanup. |
| Traceback laziness does not retain or lose the wrong locals | Save exception+traceback after unwind and after slot reuse; read locals, re-raise same instance, form cause/context cycles, run GC, inspect under tracing. Test frames materialized before and during exceptions. |
| Private exhaustion does not change Python observations | `next` with/without default, StopIteration subclasses and payloads, user __next__ raising other exceptions, generator explicit StopIteration, custom tracing and sys.exception inside catch. |
| Fused loops preserve mutation and overflow | Empty/one-item/negative-step ranges, i64 endpoints/count overflow, huge bigint ranges with early break; append/shrink/replace lists during iteration; ordered dict delete/reinsert/replace-value and same-size key mutation. |
| Comparison fusion preserves side-effect order | Count calls to each reflected method and __bool__/__len__; return NotImplemented/non-bool/negative length; raise midway; use NaN, bool/int, bigint/float boundaries; chained comparison with mutating middle expression. |
| finally/with works across every transfer | Nested return/break/continue/raise, exception in cleanup, exit suppression/non-bool exit result, missing enter/exit, generator close/throw while suspended in try/with, except* residual groups. |
| Heap resumables beat per-generator stacks | Construct and suspend 10^3–10^6 tiny generators; report bytes/object, resident memory, GC traversal time, create/resume/yield/close costs. Compare fresh, long-lived, and deep synchronous descendants without retaining thread stacks per object. |
| Boundary records do not leak native recursion | Deep generator delegation, nested await/send/throw chains, generator→ordinary-call→generator transitions and failures. Track native stack high water, control-arena reuse, and frame-owner restoration. |
| Fast builtins justify handwritten asm | Compare ordinary Rust helper versus in-handler exact type path for each candidate, both Value widths and target architectures. Include wrong-type/user-hook cold cases and I-cache pressure from the whole selected fast set. |

Use interpreter-only configurations first; a tracing JIT would otherwise hide the very dispatch/frame costs being evaluated.
Publish hardware/OS/toolchain, command, warmup, sample distribution, enabled hooks/GC settings, and checksums for every future result.
Keep throw-heavy benchmarks separate from success-heavy ones: this report's measured pcall/error gap demonstrates why the distinction matters.
