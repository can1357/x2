# 02 — Strings and string buffers

## 1. TL;DR

Ranked by expected payoff for an interpreter-first Python implementation; proposed wins are hypotheses unless accompanied by measurements below.

1. **Exact-size, N-ary string construction** → remove intermediate objects and repeated prefix copies in f-strings, `join`, and formatting → small opcode/compiler addition, careful evaluation-order rules.
2. **Intern identifiers and attribute/global names, not arbitrary text** → pointer equality in name lookup, shared name storage → weak canonicalization table and GC/rooting contract.
3. **Compact flat strings with inline payload and cached keyed hashes** → one allocation, locality, one full hash pass per object → variable-size allocation and strict initialization/publication invariants.
4. **Use Latin-1/UCS-2/UCS-4 widths initially** → direct code-point indexing and simple Unicode loops without an index-cache allocation → occasional widening and larger mostly-ASCII strings containing one high code point.
5. **Separate reusable scratch storage from reentrant builders** → amortize allocation without corrupting outer formatting during callbacks → scoped leases and explicit root handling.
6. **Write built-in numeric/text formatting directly into the destination** → eliminate temporary decimal strings and generic formatter machinery → dedicated Python-compatible formatting implementation.
7. **Fast exact-type string primitives with ASCII branches** → avoid generic method machinery and accelerate common byte-like workloads → Unicode/subclass fallbacks; measure Rust-generated code before writing asm.
8. **Do not copy LuaJIT's universal interning or sparse-only hash strategy** → avoid global churn and adversarial equal-sample strings → full keyed hashing, lazily cached, plus a separately secured name interner.
9. **Treat loop-carried `s += x` as a distinct problem** → avoid promising that N-ary construction fixes quadratic loops → safe default is ordinary immutable concatenation; optimize only compiler-proven unescaped accumulators, not guessed GC uniqueness.

## 2. How LuaJIT does it

### Evidence conventions and measured environment

All local citations below are relative to `LuaJIT-2.1/src/` in the supplied checkout.
The inspected build reports `LuaJIT 2.1.1794386141`, `arm64`, `OSX`.
Experiments ran from that directory; Lua experiments explicitly execute `jit.off()`.
They measure the interpreter and native helpers, not trace-compiled throughput.
No LuaJIT source was changed. Disposable experiment files were under `/tmp/strings-scratch/` and removed after recording results.

### 2.1 A string is a small header followed immediately by bytes

The actual definition is (`lj_obj.h:302-318`):

```c
typedef uint32_t StrHash;
typedef uint32_t StrID;
typedef struct GCstr {
  GCHeader;             /* GCRef nextgc; uint8_t marked, gct */
  uint8_t reserved;     /* Lexer keyword code. */
  uint8_t hashalg;      /* Primary/secondary hash. */
  StrID sid;
  StrHash hash;
  MSize len;
} GCstr;
#define strdata(s) ((const char *)((s)+1))
```

`MSize` is 32 bits; `GCRef` is 64 bits in GC64 mode (`lj_obj.h:19-24,54-64`).
A throwaway C program included the actual headers and printed `sizeof`, `_Alignof`, and `offsetof`:

```text
GC64=1 GCstr=24 align=8
nextgc=0 marked=8 gct=9 reserved=10 hashalg=11 sid=12 hash=16 len=20
SBuf=32 SBufExt=72 tmpbuf=200 StrInternState=32
```

Command: `cc -std=c11 -I$SRC /tmp/strings-scratch/layout.c -o /tmp/strings-scratch/layout && /tmp/strings-scratch/layout`, with `$SRC` equal to the supplied absolute `src` path.
The program contained only those header includes and layout-printing expressions; these are host-build measurements, not universal ABI sizes.

Payload addressing costs one fixed displacement, with no separate allocation or data-pointer load (`lj_obj.h:315-318`).
The cached length and hash sit in the same small header; a short payload will often share its first cache line with them [INFERENCE from the measured layout; placement within a cache line is allocator-dependent].
`sid` is a distinct interned identity, not another spelling of the content hash (`lj_obj.h:303,310-312`; assignment and randomization at `lj_str.c:285-296`).

Allocation size is `sizeof(GCstr) + ((len+4)&~3)` (`lj_str.h:29-31`).
The allocator zeros the final aligned four-byte word **before** copying the logical bytes (`lj_str.c:299-301`).
Consequently every string is NUL terminated, and aligned four-byte reads starting before its logical end stay inside initialized allocated storage.
The empty string is a dedicated object embedded in global state, with its terminator immediately following it (`lj_obj.h:639-640`; return path `lj_str.c:351-355`).

### 2.2 Universal interning moves equality work to creation

`lj_str_new` computes a hash, chooses a bucket, walks a chain, compares hash and length, and finally uses `memcmp` to establish a match (`lj_str.c:314-345`).
A match returns the existing object, resurrecting it if necessary by flipping its GC white bits (`lj_str.c:332-336`).
A miss allocates, copies the bytes, and links the new string into the global interning table (`lj_str.c:275-311`).
The constructor is also used by substrings, formatting results, buffer extraction, and deserialization (`vm_arm64.dasc:1625-1631,1669-1673`; `lib_string.c:657-666`; `lib_buffer.c:175-176`; `lj_serialize.c:343-347`).

Thus **equality of already-interned strings** can use identity; **creating or reobtaining an equal string is not free**.
It may perform a full `memcmp`, and a new string still needs allocation plus a full copy (`lj_str.c:299-301,330-341`).
Hash retrieval is a header load, but initial hashing/rehashing has its own cost (`lj_obj.h:311`; `lj_str.c:320,325,242-246`).
This distinction matters for Python: a benchmark of repeated dictionary lookup is not a benchmark of string construction.

The interning state has table anchors, mask, population, ID generation state, secondary-hash state, and a 64-bit seed (`lj_obj.h:618-630`).
String-table links reuse `nextgc`; bucket-head low bits encode secondary-hash status when enabled (`lj_str.c:171-207,304-307`).
Resizing is refused during string sweeping and at the configured maximum; otherwise it allocates and clears a replacement table, rechains entries, then frees the old table (`lj_str.c:129-138,164-214`).
Growth allows approximately 100% load and doubles the bucket count via `(mask<<1)+1` (`lj_str.c:308-309`).
The minimum table has 256 buckets (`lj_def.h:79`; initialization `lj_str.c:364-369`).
This is separate chaining, not an open-addressed immutable-string arena (`lj_str.c:328-341,304-307`).

Why it is fast: small creation-time hash work plus pointer-only subsequent comparisons trades global table traffic for cheap repeated use.
Why it can be expensive: misses touch an unrelated table/bucket chain before allocating, and all transient text contributes to table/GC work [INFERENCE from `lj_str.c:314-346`].

### 2.3 Keyed sparse hashing, then dense hashing under collision pressure

The primary `hash_sparse` is explicitly constant-time and uses 32-bit add/rotate/xor operations (`lj_str.c:75-96`).
For length at least four it samples four words: the beginning, end, near the middle, and near the quarter point (`lj_str.c:80-86`).
For one to three bytes it samples individual bytes (`lj_str.c:87-91`).
Length and the low seed word enter the initial hash; the per-universe seed comes from the PRNG (`lj_str.c:79,366-368`).
Four sampled words avoid a dependency chain proportional to a megabyte string's length, but allocation/copying or an equal-content `memcmp` is still linear (`lj_str.c:299-301,333-334`).

Default `LUAJIT_SECURITY_STRHASH=1` enables sparse plus dense hashing; setting it to zero selects sparse-only.
PRNG initialization defaults to secure OS seeding, and string-ID reseeding is separately configurable (`lj_arch.h:748-760`).
The dense hash uses both seed halves and visits the payload in 12-byte groups, incorporating the trailing group as well (`lj_str.c:98-122`).
It is a keyed ARX hash, **not SipHash** (`lj_str.c:75-122`).
Do not infer cryptographic security or a formal worst-case bound from the word “keyed.”

`LJ_STR_MAXCOLL` is 32 (`lj_str.c:126`).
During lookup the counter increments once per visited entry, and again when matching hash/length fails `memcmp`; it is a work counter, not always the chain length (`lj_str.c:330-340`).
If that counter exceeds 32 on a primary chain, LuaJIT marks the primary bucket and rehashes/rechains its contents using the dense hash (`lj_str.c:342-344,219-259`).
Future construction notices the marker before walking the appropriate dense-hash bucket (`lj_str.c:322-328`).
During resizing, primary bucket populations are recomputed, buckets above the threshold remain secondary, and existing strings may switch either direction between primary and secondary hashes (`lj_str.c:140-163,171-201`).
Rechaining during string sweeping also performs the required live/dead processing (`lj_str.c:224-241`).
This is tightly coupled to GC, not a reusable standalone hash-map tweak.

A read-only FFI experiment constructed 256 distinct 256-byte strings, changing only bytes 16 and 17 (zero-based), leaving every sparse sample unchanged:

```lua
jit.off()
local ffi = require('ffi')
ffi.cdef[[typedef struct {
  uint64_t next; uint8_t marked,gct,reserved,hashalg;
  uint32_t sid,hash,len;
} GCstrView;]]
local function view(s)
  return ffi.cast('const GCstrView *', ffi.cast('const uint8_t *', s)-24)
end
local keep = {}
for i=1,256 do
  keep[i] = string.rep('a',16) .. string.char(i%256,math.floor(i/256))
            .. string.rep('a',238)
  if i==1 or i==16 or i==17 or i==18 or i==256 then
    local dense=0
    for j=1,i do if view(keep[j]).hashalg==1 then dense=dense+1 end end
    print(i,dense,view(keep[1]).len)
  end
end
```

Command: `./luajit /tmp/strings-scratch/hash-flood.lua`.
Observed `(retained, dense, length)` was `(1,0,256)`, `(16,0,256)`, `(17,17,256)`, `(18,18,256)`, `(256,256,256)`.
A final set of the 256 cached hashes contained 256 distinct values.
This demonstrates the mitigation in this build; it does not constitute an attack-resistance proof or measure its worst-case latency.
The FFI inspection depended on the independently measured 24-byte GC64 header and did not mutate LuaJIT objects.

### 2.4 Comparison and searching: exploit contiguous bytes

`lj_str_cmp` compares aligned 32-bit words, advancing four bytes per iteration (`lj_str.c:18-38`).
On little-endian machines it byte-swaps unequal words to recover byte-lexicographic ordering.
For the final partial word it shifts away bytes outside the shorter string before deciding; equal prefixes are ordered by length (`lj_str.c:26-38`).
The padding described above makes its up-to-three-byte overread legal within the allocation (`lj_str.c:23-25,299-301`; `lj_str.h:31`).
This reduces branch/loop-control frequency versus a scalar byte comparator, but is not evidence that hand-written word loops beat a platform `memcmp` on current CPUs.

`lj_str_find` handles empty needles explicitly, then uses `memchr` on the first needle byte and `memcmp` on the remainder (`lj_str.c:42-60`).
It benefits from optimized libc search/copy primitives without maintaining a large search automaton.
It can revisit long equal prefixes at many candidate positions: its structure does not guarantee linear worst-case search time [INFERENCE from `lj_str.c:49-56`].
`string.find` selects it for explicit plain searches or patterns without Lua pattern characters (`lib_string.c:482-489`; pattern-character detection `lj_str.c:63-71`).
For Python, the reusable lesson is contiguous data plus specialized search, not Lua's pattern syntax.

### 2.5 The buffer fast path is a bounds check and a pointer bump

The common buffer layout is (`lj_obj.h:160-163`; meanings at `lj_buf.h:15-20`):

```c
typedef struct SBuf { char *w, *e, *b; MRef L; } SBuf;
/* write pointer, allocation end, allocation base, owning lua_State */
```

`lj_buf_more` compares requested bytes with `e-w`, calling an out-of-line slow path only when needed (`lj_buf.h:109-114`).
Appending copies to the returned pointer and advances `w` (`lj_buf.c:134-140,166-174`).
Single-byte append has an explicit likely-fast `w<e` branch (`lj_buf.c:153-163`).
Keeping slow growth out of line limits hot-path instruction footprint [INFERENCE from these definitions].

Growth starts at 32 bytes, doubles until sufficient, and preserves pointer offsets after reallocation (`lj_def.h:80`; `lj_buf.c:19-48`).
Length/size limit checks precede growth (`lj_buf.c:51-85`).
Shrinking halves large temporary allocations and discards their contents rather than preserving live builder data (`lj_buf.c:90-100`).
`global_State.tmpbuf` is shared by all Lua threads in one universe; obtaining it for a new operation resets its write pointer (`lj_obj.h:632,647`; `lj_buf.h:87-93`).
`lj_buf_tostr` and `lj_buf_str` call `lj_str_new`: finishing is an intern lookup, and on a miss an additional allocation/copy, **not ownership transfer** (`lj_buf.c:275-278`; `lj_buf.h:193-196`; `lj_str.c:275-301`).

### 2.6 `CAT` batches adjacent operands, not successive loop iterations

`lj_meta_cat` first honors `__concat` when the top pair is not string/number/buffer-compatible, using continuation machinery (`lj_meta.c:313-343`).
For a compatible run it scans lengths backward, reserves enough temporary capacity, writes forward once, and interns the combined result (`lj_meta.c:345-380`).
Numbers contribute a conservative formatting bound during sizing; the write pass emits actual integer or floating output (`lj_meta.c:353-358,373-376`).
Thus “one pass” means one payload-writing pass after a sizing scan; a new interned result still incurs the copy out of `tmpbuf` (`lj_meta.c:359-379`; `lj_str.c:299-301`).

The arm64 handler passes the top source slot and the count-minus-one to C, then handles either completion or a metamethod call (`vm_arm64.dasc:2879-2897`):

```asm
sub CARG3, RC, RB
add CARG2, BASE, RC, lsl #3
mov CARG1, L
str PC, SAVE_PC
bl extern lj_meta_cat
ldrb RBw, [PC, #-4+OFS_RB]
ldr BASE, L->base
cbnz CRET1, ->vmeta_binop
ldr TMP0, [BASE, RB, lsl #3]
str TMP0, [BASE, RA, lsl #3]
```

The x64 handler similarly saves base/PC, calls the helper, tests its return, and copies the finished result (`vm_x64.dasc:3498-3518`).
This is not a hand-assembled copying loop; the win comes primarily from batching and allocation policy.

Measured `./luajit -bl -e 'local a,b,c,d,e,f,g,h="a","b","c","d","e","f","g","h"; local s=a..b..c..d..e..f..g..h; local t=((((((a..b)..c)..d)..e)..f)..g)..h'` emitted one `CAT 8 8 15` for the first expression and seven binary `CAT` instructions for the parenthesized expression.
This confirms the granularity available to the helper; it is not a claim that arbitrary expressions are safely reassociable in Python.

### 2.7 Formatting: compact parsed descriptors, not an interpreter plan cache

`SFormat` is a 32-bit descriptor; type occupies four low bits, flags/subtypes occupy other low bits, width and precision use eight bits each (`lj_strfmt.h:11,22-50`).
`FormatState` stores current/end pointers plus the current literal span (`lj_strfmt.h:14-20`).
The parser scans literal spans, handles `%%`, collects flags, parses at most two width digits and two precision digits, and maps conversion characters through a small lookup table (`lj_strfmt.c:26-102`).
Plain `%d` has a direct integer-writing shortcut (`lj_strfmt.c:386-392`); integer digit emission is specialized code rather than a general libc formatter (`lj_strfmt.c:105-153`).

**There is no persistent parsed-format cache in this interpreter path.**
Each `lj_strfmt_putarg` initializes a fresh parser and scans the format; `string.format` obtains/reset `tmpbuf` on each attempt (`lj_strfmt.c:368-375`; `lib_string.c:657-665`).
The relevant amortization is instead in the JIT recorder: it guards the format-string identity, parses during recording, and emits specialized buffer/conversion IR with constant descriptors (`lj_ffrecord.c:1067-1086,1100-1103,1132-1137,1154-1159`).
Do not attribute that JIT specialization to an interpreter-side cache.

Reentrancy is visible in the code: `%s` may call `__tostring`; the callback can overwrite the shared global buffer.
LuaJIT replaces the argument with the conversion result and requests a retry when using that global buffer (`lj_strfmt.c:429-440`; retry loop `lib_string.c:657-665`).
An independently owned string.buffer formatter uses a different retry mode (`lib_buffer.c:152-158`).
Python should avoid needing to replay output after callbacks at all.

### 2.8 `string.buffer`: owned mutable storage with COW/borrow modes

`SBufExt` adds an owner/borrow union, read pointer, string/metatable serialization dictionaries, and recursion depth (`lj_buf.h:23-33`).
Three low bits in the state reference distinguish extended, copy-on-write, and borrowed modes (`lj_buf.h:41-62`).
A COW buffer can point at an immutable string and retain its GC owner; the first growth allocates and copies, clears the owner reference, and becomes writable (`lib_buffer.c:88-113`; `lj_buf.c:26-32`).
The write barrier on the retained owner is explicit (`lib_buffer.c:108-110`).
A borrowed buffer updates the original buffer's pointers after growth (`lj_buf.c:43-47`).

Consumed prefix space may be compacted with `memmove`; when slack is below one eighth of capacity the code grows instead to avoid excessive compaction (`lj_buf.c:62-78`).
`get` interns/copies requested output ranges, advances `r`, and resets an exhausted ordinary buffer (`lib_buffer.c:161-180`).
FFI `reserve`/`commit` exposes spare output space followed by a bounds-checked write-pointer advance (`lib_buffer.c:202-224`).
This is a useful low-level builder API shape, but raw borrowed pointers must not survive a reallocation.

Serialization writes into this same buffer substrate.
Short string lengths are folded into the tag, with a compact variable-size integer encoding for larger values (`lj_serialize.c:27-58,73-95,343-347`).
An explicitly supplied string dictionary is prepared once and reused for dictionary references; it is not automatic compression of every repeated string (`lj_serialize.c:126-145,236-264,362-370`).
The string-key dictionary path compares canonical string pointers (`lj_serialize.c:243-247`).
A nearby “30% faster” comment is the source author's claim, **not a measurement reproduced here** (`lj_serialize.c:241`).
Standalone encode borrows the global temporary buffer, while standalone decode uses a COW view of the input string (`lj_serialize.c:484-506`).
Python can reuse the buffer ownership discipline without adopting Lua's serialization format or universal interning of decoded data.

### 2.9 Fast library entries and the lexer reuse the same representation

arm64 `string.byte` handles its one-argument case with tag/arity checks and a direct byte load; the NUL terminator permits the load even for the empty string, with length deciding the result count (`vm_arm64.dasc:1596-1609`).
`string.char` can point the string constructor at the low byte already stored in an integer stack slot (`vm_arm64.dasc:1611-1631`).
`string.sub` normalizes bounds with conditional instructions and calls the constructor on the selected byte span (`vm_arm64.dasc:1638-1673`).
Reverse/lower/upper fast entries reset the shared buffer and call specialized buffer helpers (`vm_arm64.dasc:1677-1704`).
The lower/upper loops implement ASCII case changes only (`lj_buf.c:190-214`); byte reversal is likewise not Unicode reversal (`lj_buf.c:178-188`).

`lj_char_bits` is a 257-byte ASCII classifier with an entry for EOF; bytes 128–255 count as identifier bytes, not validated Unicode identifier characters (`lj_char.c:10-14,24-42`; `lj_char.h:24-37`).
The macro indexes `bits+1`, accepts only `-1` or `0..255`, and explicitly forbids signed-char inputs (`lj_char.h:24-25`).
This replaces locale-sensitive libc classification with a tiny deterministic lookup.

During lexer initialization LuaJIT interns and fixes reserved words, recording token code plus one in `GCstr.reserved` (`lj_lex.c:601-609`).
Scanning an identifier interns/retains it and tests that byte to distinguish keywords from names (`lj_lex.c:350-364`).
One canonicalization serves both name construction and keyword detection: no second keyword hash or string comparison is needed.

### 2.10 Interpreter measurements and what they actually establish

Command: `./luajit /tmp/strings-scratch/strings.lua`.
The harness used `os.clock()`, five trials per case, median elapsed time, and a full collection immediately before each trial.
GC remained enabled during timing. All outputs contributed to a printed sink (`282677120`).
The key harness and workloads were:

```lua
jit.off()
local buffer=require('string.buffer')
local sink=0
local function bench(name,n,fn)
  local times={}
  for trial=1,5 do
    collectgarbage('collect')
    local t=os.clock(); sink=sink+fn(n); times[trial]=os.clock()-t
  end
  table.sort(times)
  print(name,n,times[3],times[3]*1e9/n)
end
for _,len in ipairs({32,1024,65536}) do
  local original=string.rep('a',len)..'!'
  local retained=string.sub(original,1,len)
  local n=math.max(2000,math.floor(134217728/len))
  bench('reintern_sub_'..len,n,function(n)
    local count=0
    for i=1,n do
      local s=string.sub(original,1,len)
      if s==retained then count=count+1 end
    end
    return count
  end)
end
local chunk=string.rep('x',16)
local a,b,c,d,e,f,g,h=chunk,chunk,chunk,chunk,chunk,chunk,chunk,chunk
bench('eight_operand_CAT',200000,function(n)
  local z=0
  for i=1,n do local s=a..b..c..d..e..f..g..h; z=z+#s end
  return z
end)
bench('eight_left_assoc',200000,function(n)
  local z=0
  for i=1,n do local s=((((((a..b)..c)..d)..e)..f)..g)..h; z=z+#s end
  return z
end)
for _,n in ipairs({1000,4000,16000}) do
  bench('loop_concat_16B',n,function(n)
    local s=''; for i=1,n do s=s..chunk end; return #s
  end)
  bench('table_concat_16B',n,function(n)
    local t={}; for i=1,n do t[i]=chunk end; return #table.concat(t)
  end)
  local buf=buffer.new()
  bench('buffer_put_16B',n,function(n)
    buf:reset(); for i=1,n do buf:put(chunk) end; return #buf:get()
  end)
end
print('sink',sink)
```

| Workload | Iterations/fragments | Median seconds | ns per operation/fragment |
|---|---:|---:|---:|
| Re-intern equal 32-byte substring | 4,194,304 | 0.040878 | 9.7 |
| Re-intern equal 1,024-byte substring | 131,072 | 0.004597 | 35.1 |
| Re-intern equal 65,536-byte substring | 2,048 | 0.002538 | 1,239.3 |
| Eight-operand CAT, 128-byte result | 200,000 | 0.008144 | 40.7 |
| Seven left-associated binary CATs | 200,000 | 0.022798 | 114.0 |
| `s=s..chunk`, 16-byte chunk | 1,000 | 0.000455 | 455.0 |
| Same | 4,000 | 0.004928 | 1,232.0 |
| Same | 16,000 | 0.138194 | 8,637.1 |
| Build table then `table.concat` | 1,000 / 4,000 / 16,000 | 0.000008 / 0.000028 / 0.000110 | 8.0 / 7.0 / 6.9 |
| Reuse buffer, `put`, then `get` | 1,000 / 4,000 / 16,000 | 0.000014 / 0.000053 / 0.000213 | 14.0 / 13.3 / 13.3 |

The N-ary expression was approximately 2.8× faster than its binary-parenthesized counterpart in this workload.
The loop-concat timings show the rapidly increasing prefix-copy/GC cost; the last result is 256,000 bytes, not an enormous final string.
Re-interning the same long content is visibly length-dependent despite the constant-time sparse hash.
These are end-to-end Lua measurements, not isolated hash timings, Rust predictions, or claims about cold unique-string allocation.
The join/buffer small cases are near timer resolution; use their scaling and not the last decimal as evidence.
Repeated equal final outputs can hit the intern table; table construction is included, buffer allocation is outside its timed trial, and buffer capacity is reused.
No unique-string throughput, hardware counters, RSS, or Python speedups were measured.

## 3. Python semantic gaps

### 3.1 Arbitrary immutable text is not necessarily a symbol

Python names, user documents, decoded network data, and enormous transient strings must not all traverse one canonicalization table.
Intern only names and deliberately selected constants; ordinary string equality still needs content comparison.
The Python data model describes strings as code-point sequences and permits immutable values to share identity; it does not require universal interning ([data model](https://docs.python.org/3/reference/datamodel.html#the-standard-type-hierarchy)).
CPython's exact interning implementation is not assumed by this design.

Pointer equality is valid for canonical exact-name objects, not a replacement for general Python `==` dispatch.
A `str` subclass may define special behavior; exact-type fast paths must preserve reflected/subclass operator rules ([special method lookup](https://docs.python.org/3/reference/datamodel.html#special-method-lookup)).
Likewise, Python `+` is not Lua's coercing, right-associated concatenation operator.
Do not batch arbitrary `a+b+c` across user methods or defer a TypeError that should precede evaluation of a later expression.

### 3.2 Representation: PEP 393 versus UTF-8 with indexing metadata

[PEP 393](https://peps.python.org/pep-0393/#specification) specifies one-, two-, or four-byte code-unit storage selected by the largest code point, with compact inline forms.
The one-byte form is Latin-1, not just ASCII; the two-byte form represents BMP code points directly, not UTF-16 surrogate pairs.
Python strings can contain lone surrogate code points; Rust `char` and `String` cannot represent the entire Python `str` domain ([Unicode HOWTO](https://docs.python.org/3/howto/unicode.html#unicode-literals-in-python-source-code); PEP 393's maximum-code-point representation).
Use integer code points and explicit encode/decode policies.

PyPy actually adopted UTF-8 internally ([release announcement](https://pypy.org/posts/2019/03/pypy-v71-released-now-uses-utf-8-451324088028792912.html)).
Its Unicode object stores `_utf8`, `_length`, and lazily allocated `_index_storage`; ASCII indexing bypasses that structure ([primary source](https://github.com/pypy/pypy/blob/main/pypy/objspace/std/unicodeobject.py#L53-L72), [cache/indexing](https://github.com/pypy/pypy/blob/main/pypy/objspace/std/unicodeobject.py#L952-L1023)).
The cache groups 64 code points into a machine-word base offset plus sixteen one-byte offsets; subsequent lookup uses that information and at most two forward code-point steps, or a backward step ([rutf8.py](https://github.com/pypy/pypy/blob/main/rpython/rlib/rutf8.py#L501-L565)).
This is a concrete bounded-scan design, not “store one offset for every character.”
On a 64-bit target the element fields occupy about 24 bytes per 64 code points, excluding array overhead [INFERENCE from those fields and natural alignment].
The first indexed access that builds it still has a full-string preprocessing/allocation cost.

| Workload/property | Width-selected flat representation | UTF-8 plus index cache |
|---|---|---|
| ASCII | 1 byte/code point; direct index | Same payload density; no cache required |
| Latin-1 accents | 1 byte/code point | Often 2 bytes/code point |
| CJK BMP text | 2 bytes/code point | Often 3 bytes/code point |
| Mostly ASCII plus one emoji | Entire string widens to 4 bytes/code point | Mostly 1-byte payload, plus optional index |
| Random indexing | One scaled load after kind dispatch | Cache lookup plus small decode/scan; first-use build |
| Sequential Unicode algorithms | Width-specialized loops | Decode loop; byte-preserving operations can avoid decoding |
| UTF-8 I/O | Encoding pass unless cached externally | Often direct payload use; surrogate handling still explicit |

These size comparisons are arithmetic, not benchmarked throughput claims.
Recommendation: width-selected flat strings first. UTF-8 remains a plausible alternate backend if measured workloads favor mixed mostly-ASCII documents over indexing; it is not a transparent zero-cost substitution.

### 3.3 Unicode breaks byte-level ordering, case conversion, and classification

Python length/indexing count code points, and string ordering is code-point lexicographic ordering ([standard types](https://docs.python.org/3/library/stdtypes.html#text-sequence-type-str)).
A bytewise `memcmp` orders canonical Latin-1 correctly but not little-endian two-/four-byte code points; compare numeric units for those kinds.
Unicode case mapping can change output length and width, for example `'ß'.upper()` yielding `'SS'`; use Unicode data and a builder, with an ASCII-only branch ([str.upper](https://docs.python.org/3/library/stdtypes.html#str.upper)).
`bytes` keeps the byte-oriented opportunity without pretending to be text.

Source identifiers require Unicode identifier rules and NFKC normalization; runtime attribute-name strings are not source identifiers ([lexical identifiers](https://docs.python.org/3/reference/lexical_analysis.html#identifiers)).
Only the tokenizer applies that normalization.
Soft keywords such as `match`, `case`, and `type` are contextual, so a globally stored keyword code must not force them to be keywords everywhere ([soft keywords](https://docs.python.org/3/reference/lexical_analysis.html#soft-keywords)).

### 3.4 Hash randomization and long-string cost

Python documents per-process salted `str`/`bytes` hashes; [PEP 456](https://peps.python.org/pep-0456/) explains why CPython adopted SipHash against collision attacks ([hash documentation](https://docs.python.org/3/reference/datamodel.html#object.__hash__)).
The language does not fix one SipHash round count or require matching CPython hash numbers.
For this interpreter, randomized full-content hashing is a security requirement, not an optional optimization knob in production.
A sparse keyed hash still ignores mutable adversarial regions and can force expensive secondary transitions, as the experiment above shows.
A secure full hash of a previously unhashed long string is O(bytes); caching changes repeated use, not its first-use cost.

### 3.5 Repeated `s += x` is not solved by a BUILD_STRING opcode

CPython 3.12 has a specialized Unicode-add path tied to the immediately following local store.
It checks exact string types and the target local, drops the stack reference, then calls `PyUnicode_Append` ([bytecodes.c:345-372](https://github.com/python/cpython/blob/3.12/Python/bytecodes.c#L345-L372)).
Mutation eligibility additionally requires reference count one, no cached hash, no interning, and exact built-in type ([unicodeobject.c:1794-1811](https://github.com/python/cpython/blob/3.12/Objects/unicodeobject.c#L1794-L1811)).
Append also checks compatible widths and otherwise allocates/copies ([unicodeobject.c:11075-11145](https://github.com/python/cpython/blob/3.12/Objects/unicodeobject.c#L11075-L11145)).
Its goal is to avoid quadratic behavior when possible, not a language guarantee that every `+=` loop is amortized linear.

A tracing GC supplies reachability, not a cheap exact alias count.
A local assignment, a last-GC mark count, or “not interned and unhashed” cannot establish uniqueness.
An alias stored in a list, closure, suspended frame, or debugger-visible local must keep its old content.
Do not mutate an ordinary published string based on a heuristic, and do not add global refcount traffic solely to recover this optimization.

## 4. Proposed design for our Rust interpreter

All Rust/asm in this section is **uncompiled design sketch**, not implemented code or a claim of verified code generation.
The sketches use ordinary stable Rust layout, allocation, and pointer operations.

### 4.1 Flat, canonical-width str and bytes objects

Use one allocation for header plus payload; no `Vec`/`String` field inside an immutable string.
The illustrative common GC header below is a **contract placeholder**, not a competing collector design.
Substitute slice 04's final header; sizes below assume `H = 16` on 64-bit targets.

```rust
use core::cell::Cell;

#[repr(C)]
struct GcHeader {
    allocation_bytes: usize,  // Includes tail padding/spare adopted capacity.
    type_id: u32,
    gc_bits: Cell<u32>,       // Actual meaning owned by collector.
}

#[repr(C)]
struct PyStr {
    gc: GcHeader,
    hash: Cell<i64>,          // -1 = unknown; map computed -1 to -2.
    len: usize,              // Code-point count, not byte count.
    state: Cell<u32>,        // kind 1/2/4, ASCII, interned; other bits reserved.
    keyword: u16,            // Hard-keyword metadata for canonical names only.
    _pad: u16,
    data: [u8; 0],           // Actual allocation has len * kind bytes here.
}

#[repr(C)]
struct PyBytes {
    gc: GcHeader,
    hash: Cell<i64>,
    len: usize,              // Byte count.
    data: [u8; 0],
}
```

At `H=16`, proposed header offsets are hash 16, length 24, str state 32, keyword 36, payload 40; bytes payload starts at 32.
These follow the proposed fields' C layout; they were not compiler-measured.
`allocation_bytes` is necessary if an oversized private writer allocation is adopted without a final shrink/copy; it can instead live in allocator metadata.
Do not derive the deallocation layout solely from logical string length in that design.

Invariant: exact strings always use the smallest of kinds 1, 2, 4 that can hold every code point; ASCII is a subset of kind 1.
A nonempty kind-2 object contains some code point above 255; kind 4 contains some code point above 65535.
A constructor computes maximum code point while decoding or emitting, rather than rescanning later if it already has that information.
Code points are integers in `0..=0x10ffff`, including surrogate values, not Rust `char`.
Byte count is checked `len * kind`; allocation size is checked `align_up(header_bytes + byte_count + 4, 8)`.
Initialize at least the four tail bytes and all allocator padding that an optimized reader might inspect; put a zero code unit after the logical payload.

Default equality for exact strings: same pointer → true; different length/kind → false; two known unequal hashes → false; otherwise bounded payload equality.
Do **not** compute a missing hash merely to compare two strings once.
Canonical width makes equal content share the same representation, so comparison needs no cross-width transcode.
Lexicographic ordering compares units by kind; for mixed kinds, widen loaded units in registers, not whole strings.
Use bounded Rust slice equality/platform routines first; only adopt a padded word comparator after a measured win.
Unsafe reads must remain within initialized allocated storage; alignment, provenance, and final-tail masking are explicit requirements.

**Small-string policy:** inline tail storage is already a one-allocation compact representation.
Provide an empty singleton and optionally a bounded Latin-1 one-character cache; no unbounded general string cache.
Do not add immediate-tagged small strings initially: it creates a second equality/hash/indexing representation, complicates interning and both candidate Value layouts.
If tiny-string allocation dominates later, evaluate a ≤7-byte immediate ASCII encoding separately; do not silently make it the baseline.

### 4.2 Intern names, with a weak table and strong users

Intern compiler-generated identifier names, lexical variable/global names, attribute operands, and class namespace/shape keys.
Constants are retained by their code objects; deduplicate within a code object or compilation unit without interning arbitrary large literal text globally.
Do not auto-intern results of slicing, decoding, concatenation, I/O, general formatting, or general deserialization.
Explicit `sys.intern` can canonicalize any exact string; its semantic effect is not exposed as a public flag.

Use a process/interpreter-local weak canonical table keyed by the same full keyed content hash plus length/kind and content verification.
Prefer a compact open-addressed table of hash/control information and object references over a GC-linked collision list.
Name-bearing code objects, dict keys, and shapes keep canonical names strongly alive; the table itself must not make every transient name immortal.
Interning must resolve an entry safely against the collector's weak-entry protocol before returning it; do not copy Lua's flip-white resurrection without its collector invariants.
With a moving collector, either rewrite weak entries and all strong name references or use stable handles; raw pointer-key caches require stable identity/address guarantees.

For canonical exact-name keys pointer equality is sufficient after hash probing.
A general dict remains able to compare noncanonical strings and arbitrary Python keys semantically.
Runtime `getattr`/`setattr` and dynamic global/class-name paths must canonicalize names before entering pointer-only name caches.
They must not NFKC-normalize arbitrary runtime strings or reject long names to bound the interner.
A huge hostile name costs full hashing/comparison, but weak retention prevents permanent global accumulation after its users die.
A per-site last-name pointer cache can avoid repeated canonicalization of the same live input; any such cache must be rooted/weak-aware and clearable.

Store only hard-keyword metadata in `keyword`; immortal language keywords can be initialized once.
Parser context handles soft keywords. Keep the ASCII classifier fast path, then Unicode identifier/NFKC logic owned by the front end.
No GC-visible mutable links are needed inside `PyStr`; name-table ownership is separate from string payload.

### 4.3 Hash policy

Choose a vetted full-content **SipHash-2-4**, producing 64 bits, with a 128-bit random secret initialized once per interpreter security domain.
This deliberately favors a conservative specified keyed primitive over LuaJIT's adaptive sparse/dense scheme; its actual cost must be measured.
Do not rely on Rust `DefaultHasher` promising a stable named algorithm or key policy.
Do not use an unkeyed fast hash for attacker-controlled names merely because names are usually short.

Hash the canonical payload representation; every equal exact string has identical width and bytes.
Use the same deterministic within-process conversion from 64-bit result to signed Python hash; remap -1 to -2 so the header sentinel is unambiguous.
The empty result can be fixed to zero; hash values need not match CPython or remain stable across interpreter runs.
Do not persist cached hashes in serialized data or reuse them under another interpreter secret.
Bytes hash all bytes; future readonly byte memoryviews must agree with bytes hashing where Python requires it.

Ordinary construction leaves `hash=-1`; computing it on first `hash`/dict/set/name-intern use reads the payload once and caches the result.
Known-to-be-name construction may feed the full hash while producing canonical payload to avoid a separate pass, but do not hash every non-key document eagerly.
Wide-string hashing processes stored units, including surrogate code points, without trying to create UTF-8 first.
Use a fixed in-process byte-order policy; persisted hash compatibility is deliberately not promised.
If threads can execute the same object concurrently, replace `Cell` cache accesses with the agreed atomic/synchronized scheme; do not introduce a data race for a “benign” cache.

### 4.4 Two builder modes, one semantic contract

**Known fragments (`BUILD_STRING`, exact-string `join`):** take rooted exact-string references, sum lengths with overflow checks, determine maximum kind, allocate final `PyStr` once, and copy/widen directly into its payload.
No shared scratch buffer and no final buffer-to-string copy.
For `join`, first consume the iterable and validate elements in specified order, retaining its elements; iteration is reentrant and may fail.
The sizing/copy phase over already validated exact strings invokes no Python code.
Check separator contributions with checked multiply/add, preserve empty/singleton shortcuts where permitted, and report type errors at the correct element.

For f-strings, execute expressions, conversions, and `__format__` in source order, retaining each completed string result as a root.
Then `BUILD_STRING count` combines those already produced strings.
Do not evaluate all expressions first and run all conversions afterward; side effects would move.
No arbitrary `+` chain is rewritten to this opcode without proving exact-string types and preserving when evaluation/errors happen.

```rust
// Typed roots are object references, not tagged Values.
#[repr(C)]
struct StrParts {
    inline: [*mut PyStr; 8],
    spill: *mut *mut PyStr, // Null until needed; backing storage owned by builder.
    count: usize,
    spill_capacity: usize,
    codepoints: usize,
    max_kind: u8,
    _pad: [u8; 7],
}
// finish: validate totals -> allocate -> fill -> initialize header/tail -> publish.
```

The collector must see the occupied typed roots, including any spill, across callbacks and allocation; a raw Rust stack pointer array alone is not a root-registration mechanism.
Store fields can instead use an ordinary registered root-vector API; this layout specifies cost, not a new root convention.
Eight typed pointers consume 64 bytes under **both** 8-byte and 16-byte Value designs.
If bytecode leaves the same fragments in generic value slots, eight consume 64 or 128 bytes respectively; copying them to a second roots array is avoidable while the source slots stay live.

**Unknown output length (formatting, Unicode transformations):** use a private owner of a raw variable-size allocation with room for the eventual header before its payload.

```rust
#[repr(C)]
struct StrWriter {
    allocation: *mut u8,  // Header-prefix reservation, not a published PyStr yet.
    len: usize,          // Initialized code points.
    capacity: usize,     // Code-point capacity at current kind.
    kind: u8,            // 1, 2, or 4.
    _pad: [u8; 7],
}
```

Reserve with checked growth `max(required, max(32, 2*capacity))`, subject to allocation limits.
Append a code point by checking capacity and width; widen only when the actual new maximum demands it.
When widening and growing together, allocate once at the final required width/capacity and convert existing units once.
Never hand out a slice across reserve/widen. Appending an aliased view of the writer requires offset-based reconstruction or an explicit temporary; no overlapping `copy_nonoverlapping`.
At finish, initialize the canonical immutable header/hash sentinel and tail, record the allocation's actual size, and transfer ownership into the GC without copying the payload.
Oversized allocations are charged by capacity; do not shrink/copy every result just to make logical length equal physical size.
The raw block is owned and freed on exception until publication; the collector must not interpret uninitialized header bits as a live object.
If allocation fails while widening, preserve the old owner until error cleanup, with no partially published object.

Built-in integer/float formatting writes directly into this writer or an exact pre-sized destination; it must still implement Python's big integers, rounding, locale/spec rules and limits, not Lua's 32-bit `%d` or G14 semantics.
A small stack digit scratch is fine when it avoids allocating a temporary string.
User `__format__`, `__str__`, or `__repr__` returns a rooted string, which is then appended; the active writer remains independently owned across the callback.
Errors drop the private writer. No callback retry/replay is needed.

### 4.5 Reuse policy and compiled format plans

Provide per-thread scratch leases only for helpers whose entire lifetime is non-reentrant and does not span a yield/callback.
A lease marks storage busy; nested acquisition obtains separate owned storage instead of resetting the outer buffer.
Lease capacity can be reused with a retention ceiling so one huge conversion does not permanently pin huge scratch memory.
Private writers can donate suitable ordinary allocations back to the pool on abort; successfully published string storage cannot remain writable in that pool.
Do not expose mutable string.buffer-style raw pointers as stable Python object pointers.

For literal format strings, compile structural format instructions into the code object's constant metadata, retaining literal spans and parsed descriptors.
For f-strings, the compiler already knows the structure; nested/dynamic specifications still execute in source order.
For repeated runtime `.format`/percent-format strings, add a **bounded, weak-aware** identity-keyed parsed-plan cache only after parse cost is measured; unknown strings continue to parse normally.
A plan caches syntax, not user-method results or dynamic field resolution.
Keep Python percent-format and brace-format grammars distinct; Lua's eight-bit width/precision descriptor is insufficient.
A plan may own a GC reference to the format string and span offsets, but cannot retain unrooted raw pointers into a movable object.
Future JIT hooks can specialize to plan identity just as interpreter fast paths can, without making a JIT necessary for parser amortization.

### 4.6 Loop-carried concatenation: explicit safe boundary

Baseline `s += x` produces an ordinary immutable result each iteration, using direct two-string allocation/copy and empty-string shortcuts.
It does not use the global interner and does not perform a hash pass unless the result becomes a key.
This is correct but can remain quadratic; document `join`/a public builder as the predictable linear construction path.

A later compiler optimization may keep an accumulator private only inside a proven nonescaping region with no observer/callback/yield and exact built-in append semantics.
At every observable materialization point it must freeze to a normal string; aliases must always retain their old snapshots.
A guard failure or exception must reconstruct all live Python-visible state, not expose a mutable accumulator in locals.
In Python, debugging/frame inspection, closures, tracing hooks, and callbacks sharply limit those regions.
If this proof is not available, use the baseline; do not pretend that GC reachability or local-slot ownership supplies CPython's refcount test.
Ropes are not the baseline: they complicate hashing, indexing, flattening, and retention merely to hide one workload's repeated copies.

### 4.7 Dispatch sketch and unsafe boundary

`BUILD_STRING dst, first, count` operates only after conversions have produced exact str results.
A Rust helper returns a rooted result or the normal exception indication, never an interior pointer.
Sketch for aarch64 slot addressing:

```asm
// xBase is the VM slots base; source/count are decoded operands.
// 8-byte Value:  add xParts, xBase, xFirst, lsl #3
// 16-byte Value: add xParts, xBase, xFirst, lsl #4
// Save PC/base using the call/frame subsystem's ordinary safepoint protocol.
// Call build_string_slots(thread, xParts, count); it decodes exact-str tags.
// Store result using the ordinary Value representation; no bespoke GC convention.
```

With 16-byte Values, each source's payload and tag may require two loads instead of an 8-byte tagged load; the bytes copied into output are unchanged.
Typed pointer-root vectors and string headers do not double with Value width.
No assembly string primitive is required initially. Inspect generated AArch64/x64 code for hot exact-type checks and reserve branches before hand-specializing.

## 5. Cross-subsystem contracts

- **Value representation (01):** exact `str`/`bytes` references and subclass distinction are required. Header/payload ownership is independent of 8- versus 16-byte Values. Generic BUILD_STRING source traffic doubles from `8N` to `16N` bytes; typed string references remain `8N` on both targets. Do not reserve immediate-string tags without a separate decision.
- **Tables/attributes (03):** canonical names permit pointer comparison, but general dict equality must retain semantic fallbacks. Cache/store canonical attribute/global keys; canonicalize dynamic names without source normalization. Hash is cached full keyed content hash, not LuaJIT's mutable primary/secondary hash or `sid`.
- **GC/allocator (04):** agree on actual common header and variable-size allocation metadata. Immutable str/bytes payloads contain no references; interner entries and format plans do. Weak interning is not a strong global root. Raw unpublished writer allocations are accounted and cleaned on failure; adopted capacity determines free/scan extent. Moving GC must update all names, plans, roots and borrowed references, or provide pinning/stable handles.
- **Dispatch (05):** BUILD_STRING calls the ordinary allocation/safepoint path and restores base/PC after potential relocation. Do not preserve raw payload pointers across allocating callbacks. Primitive exact-type guards can be specialized later without changing the object representation.
- **Calls/exceptions/coroutines (06):** format callbacks can reenter, throw, inspect frames, and suspend where language constructs allow it. A private writer/root list survives or unwinds correctly; shared scratch never spans such execution. No hidden mutation of published strings based on frame-local heuristics.
- **Lexer/compiler (07):** source identifier normalization precedes canonicalization; hard keyword metadata is immutable and contextual keywords remain parser decisions. F-string evaluation/conversion order must be preserved. Known literal formatting syntax can be compiled into plans rather than reparsed per execution.
- **Bytecode (08):** provide an N-ary exact-string construction operation plus ordinary binary add semantics; define operand count, empty result, overflow/error paths and roots. Source slots remain live until construction finishes. No reassociation of arbitrary Python addition. Plans are code-object constants rooted like other constants.
- **Runtime APIs:** immutable text/bytes and mutable bytearray/buffer ownership stay distinct. Serializers return bytes and intern names only when schema/name semantics explicitly call for it. Unicode database/version and codecs are shared runtime services, not duplicated ASCII tables presented as complete Unicode handling.

## 6. Risks & validation plan

No Rust interpreter exists, so none of the proposed design's wins has been measured.
The Lua timings establish batching and loop-copy behavior in the supplied implementation, not a target performance forecast.
Validate each design choice with allocation counts, total copied/hashed bytes, cycles, branch misses, peak live capacity and GC pauses, not only elapsed time.

| Claim/risk | Specific experiment | Success/failure signal |
|---|---|---|
| Inline storage improves locality | Construct/hash/compare 0, 1, 7, 15, 31, 63, 127-byte texts versus header+separate buffer | Fewer allocations/cache misses without excessive size-class waste |
| Canonical-name interning pays | Repeated attribute/global lookup over fixed 8/32/128-byte names, plus 1M transient unique names | Lookup gains; transient table size returns after collection; no callback semantic changes |
| Cached hashes amortize long keys | First hash then 1M repeated lookups of 32B, 1KiB, 1MiB strings | One full payload hash per object; repeated lookup independent of key length except content collisions |
| Full hash resists equal-sample flooding | Reuse the 256-byte crafted family at increasing cardinalities, plus common-prefix adversarial keys | Probe/latency distribution remains controlled; no sparse-hash transition spikes |
| SipHash cost is acceptable | Isolate 0–32B name hashes and streaming 4KiB–16MiB first hashes on both architectures | Explicit cycles/byte and short-key cycles; compare vetted secure candidates only if necessary |
| Width-selected storage is worthwhile | Latin-1, CJK, emoji-only, 99.9%-ASCII-plus-one-emoji corpora; sequential and random indexing | Report payload+header+cache bytes and index/conversion throughput; compare a UTF-8-cache prototype before changing backend |
| BUILD_STRING removes avoidable copies | 2/8/64/1024 fragments, mixed widths, total 128B/4KiB/1MiB | One final payload allocation/write pass after sizing, versus binary baseline; zero scratch-to-final copy |
| Unknown-length writer is amortized | Emit one code point at a time, with late transitions 1→2→4 and exceptions during growth | Bounded geometric realloc/copy volume; old block freed exactly once on failure |
| Reentrancy is safe | `__format__` recursively formats and allocates, raises at every argument, and forces GC | Outer output intact, roots valid, no repeated callback side effects |
| No unsafe uniqueness assumption | Keep previous `s` in list/closure/generator frame while executing `s += x` | Every alias retains old content; default implementation may be quadratic but never mutates snapshots |
| Search does not become quadratic | Long `aaaa…ab` needles against repeated-prefix haystacks; random short needles | Choose a linear-worst-case long-needle algorithm if simple memchr/memcmp loses; retain short fast path |
| Word/vector comparison is actually faster | Equal/prefix/mismatch-position cases at each alignment and 0–256B, then large strings | Compare bounded Rust/libc and padded scalar versions; keep simplest winner per workload |
| Tail reads and allocation layouts are sound | Miri where applicable, ASan/guard-page tests, fuzz every length around 4/8/16 and width boundaries | No uninitialized/OOB/provenance failures; allocation/free layouts match adopted capacity |
| Unicode semantics remain Python-compatible | Surrogates, embedded NUL, width boundaries, expanding case maps, subclass operators, normalized identifiers and raw runtime attribute names | Differential semantic results; no Rust UTF-8 assumptions leaking into str |
| Plan caches do not retain documents | Feed many one-shot huge format strings and a few hot small literals | Bounded memory, weak-entry cleanup, constant-plan speedup without caching user results |
| Value-width tradeoff is honest | Repeat construction/name lookup with 8- and 16-byte slots, identical string objects | Attribute any difference to slot/tag traffic, not imaginary payload-size changes |

For long-needle search, a Two-Way-style algorithm is a proposed option, not a claim that LuaJIT uses it.
For all microbenchmarks, include cold unique results as well as repeated equal results, GC-enabled steady state and isolated helper runs, and randomized process seeds.
Record compiler flags, allocator, CPU/power state and complete commands; use longer repeated batches than the microsecond-level join cases above.
Only add hand-written asm, a second string representation, a format-plan cache, or loop accumulator specialization after its specific experiment justifies the semantic/maintenance cost.
