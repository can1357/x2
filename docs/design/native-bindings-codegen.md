# `#[native]` codegen: calling natives without paying for the call

Study, Nov 25 (HEAD `f1a57a90`). No code changed. Two independent investigations (Claude Fable
5.2 and Gemini 4 Neon), merged here and spot-checked against the tree. Measurements:
`target/release/x2` on arm64 macOS. Authoring is in the companion study,
[native-bindings-ergonomics.md](native-bindings-ergonomics.md); its E7 (accessors declared on
fields) is the declaration C2 compiles. Contracts: ADR 0184 (typed native calls), ADR 0201
(`#[native]`), ADR 0200 (open classes), `docs/contracts/jit-ir.md`.

Goal: the engine and the bindings are one program, so a native should not be treated like a
foreign function:
- its argument and receiver checks are guards the trace hoists;
- its call disappears when the body is trivial;
- a field of a native payload is a load or store at a fixed offset.

## 1. Today

### 1.1 What the macro emits

| `#[native]` form | Entry | `NativeSig` | `TypedWindow` | Intrinsic / `TRACE_NATIVE` |
| --- | --- | --- | --- | --- |
| Free fn (`function.rs:20-41`) | boxed closure, variant by arity: `NoArgs`/`OneArg`/`JsNoArgs`/`JsOneArg`/`JsTwoArgs`/`Positional` (`bind.rs:314-322,420-431`) | no | no | no |
| Free fn, `pure`, over `f64`/`bool`/`i32`/`u32` (`scalar.rs:18-119`) | same + `extern "C" fn machine` | `PURE` | yes | only by hand (below) |
| Sealed or `subclass` method (`class.rs:229-239`) | `Method(NativeFn::..)` | no | no | no |
| Sealed or `subclass` `#[getter]`/`#[setter]` (`class.rs:241-256`) | `GetterFn`/`SetterFn` closure → `getset_descriptor` | no | no | no |
| Open JS class method (`open.rs:95-100`) | `Positional` + `with_js_receiver()` | no | no | no |
| Open JS class accessor (`open.rs:165-190`) | `Property` over a `NativeFunction` | no | no | no |

- Three `pure` natives exist in production: `is_finite` and `is_nan`
  (`vm/src/native/predicates.rs:4,10`) and `Math.imul` (`js_runtime/globals.rs:935`).
  `is_finite` and `is_nan` reach inline IR only because `.as_intrinsic(..)` is attached to them
  by hand (`builtins/src/stdlib/math.rs:1447`, `globals.rs:252-253`), with a hand-written
  lowering (`record/calls/intrinsic.rs:70,127-140`).
- Hand-written natives carry a sig in 163 places (`with_sig`). More than 100 of them go through
  `value_entry!`/`value_sig`/`callback_sig`, which wrap a boxed body as
  `extern "C" fn(th, Value…) -> Value` (`js_runtime/native_entry.rs:21-48`). **The macro path is
  worse for codegen than the hand-written path it replaces.**
- Argument checks run inside the boxed closure on every call (`bind.rs:268-283`). A `&self`
  receiver is `class_ref::<T>` → `native::get::<T>`: an object-kind check, a load of the
  `operations` pointer and a 128-bit `TypeId` compare (`objects/src/native.rs:282-294`). A
  `subclass` class first loads its holder from instance field 0 (`binding/class.rs:319-331`).

### 1.2 Where each call goes, per tier

| Callee | Interpreter | Baseline | Trace |
| --- | --- | --- | --- |
| `#[native]` fn or method | `CALL_NATIVE` / `CALL_METHOD_NATIVE`: callee check, then `slow!(native_cached)`, which publishes the frame (`ops/calls.rs:1886-1931`) | generic call; `typed_target` needs `def.sig` (`baseline/plan.rs:1004-1023`) | `call_leaf`: intrinsic → `JsLeaf` → `typed::record` (false without a sig, `record/calls/typed.rs:49`); no `def.trace` → **`CALLG`** (`record/calls.rs:3122-3136`) |
| `pure` fn | `NATIVE_TYPED_WINDOW`, no frame publish (`ops/calls.rs:650-667,1942-1960`) | inline tag checks + direct call (`baseline/arm64.rs:5457-5530`) | callee/definition/argument guards + `CALLN`; CSE, LICM and DCE apply; never constant-folded |
| Python `#[getter]` | `LOAD_ATTR_GETSET`: type version, then `slow!(getset_load)` (`ops/attrs_cached.rs:541-589`) | no template (`GETSET` appears nowhere in `crates/jit/src/baseline/`): generic step | `guard_type_version` + `CALLA getset_get`, effects `ALLOC\|RAISE\|LOAD` (`record/access.rs:1265-1284`, `helpers.rs:1399-1405`) |
| Python `#[setter]` | never quickens: `probe_generic_store` returns `StorePlan::Generic` for a getset data descriptor (`objects/src/attrs.rs:1166-1185`) | generic | **`CALLG`** (`record/access.rs:1874-1895`) |
| JS sealed getter/setter | never specialises: a native-layout receiver gets a plan only for the collections' `size` (`ops/js_cache.rs:782-793`); the site ends `disabled` | template miss on every execution | `generic::callg`; only `size` has a lowering (`record/js.rs:2409-2433`, `JsLeaf::size_getter`); the loop is blacklisted ("mostly fallback") |
| JS open-class method | `Plan::Method` only for a guest `Function` (`js_cache.rs:808-814`) | generic | `receiver_native` → `JS_RECEIVER_CALL` with `Effects::ANYTHING` (`helpers/natives.rs:132-133`): "frame-exposing helper with virtual JS locals", so the trace is cut or stitched at every call (`record/calls.rs:2188-2215`) |
| JS open-class accessor | `ordinary_getter` takes only a `Property` whose getter is a guest function (`js_runtime/class_prototype.rs:294-302`) | generic | `CALLG`, and the loop is blacklisted |

`TRACE_NATIVE` (`MethodDef::trace`) and `JsLeaf` are never reached by a `#[native]` item: both
are registered by hand per builtin.

### 1.3 The layout a field access would load from

- `Native` is `#[repr(C)] { GcHeader (16 bytes), operations: *const Operations, external: usize }`,
  32 bytes in all. The payload `T` follows directly when `align_of::<T>() <= 8`
  (`objects/src/native.rs:84-88`, `payload_at`), so field `f` sits at
  `32 + offset_of!(T, f)`; `offset_of!` needs no `#[repr(C)]` on `T`.
- Objects never move (`binding/class.rs:329`).
- `native::get_unchecked::<T>` already exists "for a compiled trace that guarded the object's
  type" (`native.rs:247-257`).
- A sealed class holds `T` inline. A `subclass` class holds a holder object in instance field 0
  (`class.rs:78,188-211`).
- JS exports reserve one trailing own-property dict slot (`pybi/src/class.rs:326`,
  `js_runtime/native_expando.rs:15-25`).
- `Slot::set` finds its owner at run time (a `payload_holder` registry lookup plus a range check)
  before the barrier (`binding/payload.rs:95-104`).
- `Slot` is `pub struct Slot(Cell<Value>)` without `#[repr(transparent)]`
  (`binding/payload.rs:75`); `Cell<T>` is transparent.
- The IR already has what a field access needs: `XLOAD`/`XSTORE` with width, raw `flt` and
  `VALUE` modes, plus `XLOAD_READONLY` (whose CSE floor is `COLLECTING`, `opt/fold.rs:576`)
  (`jit-ir.md:390-395`), and `OBAR` (`jit-ir.md:329`). The hand-written `Map.size` lowering uses
  exactly these (`record/access.rs:2996-3009`).

### 1.4 Measured

Instructions per loop iteration (`_x2.measure(fn, 20000, 100000)`, loop overhead included).
Trace runs: `--jit=on --baseline=off --jit-hotloop=50`, `opt('noentry','nofast','noside')`.
Baseline runs: `compile_baseline`. Interpreter runs: `jit.off(fn)` with `--baseline=off`.
Interpreter figures carry about 110 instructions of loop overhead, so compare them against the
empty-loop row.

| Kernel (per iteration) | trace | baseline | interp | trace path |
| --- | ---: | ---: | ---: | --- |
| **Python** empty loop | 5.5 | 45 | 115 | |
| `p.id` (`__slots__`) | 5.5 | 147 | 163 | `FLOAD`, hoisted |
| `sig_i32(i)` (hand `NativeSig`, `PURE`) | 11.0 | 105 | 414 | `CALLN` |
| `sig_i32(x)`, `x` invariant | 5.5 | 105 | 414 | `CALLN`, hoisted |
| `math.isfinite(1.5)` (`pure` + hand intrinsic) | 5.5 | 111 | 264 | folded |
| `e.args` (hand-written getset, for reference) | 63 | 209 | 267 | `CALLA getset_get` |
| `T.id` (`#[getter]` on `_jit.Trace`) | **203** | 463 | 363 | `CALLA getset_get` |
| `_jit.enabled()` (`#[native] fn(rt) -> bool`, trivial body) | **322** | 214 | 408 | `CALLG` |
| **JS** empty loop | 5.5 | 40 | 108 | |
| `plain.length` / `plain.length = i` | 5.5 / 8.5 | 84 / 82 | 169 / 189 | field load/store |
| `map.size` (hand-written leaf) | 5.5 | 552 | 495 | guards + `XLOAD`, hoisted |
| `isFinite(i)` | 5.5 | 115 | 278 | folded |
| `enabled()` (`x2:jit`, `#[native]`) | **320** | 206 | 418 | `CALLG` |
| `s.length` (`ReadableState` `#[getter]`, `Cell<f64>`) | **1767** | 1863 | 1850 | `CALLG`; site `JS_GET_PROP: disabled` |
| `!s.ended` (flag bit) | **1512** | 1597 | 1614 | `CALLG` |
| `s.length = i` / `s.sync = true` | **2392 / 1986** | 2447 / 2005 | 2436 / 2044 | `CALLG`; `JS_SET_PROP: disabled` |
| `ee.listenerCount('x')` (open class) | **1768** | 1838 | 1769 | trace cut at the call; `JS_LOAD_METHOD: disabled` |
| `if (ee.listenerCount)` (lookup only) | – | – | 1374 | |
| `ee.emit('x', i)`, one listener | 8.5 | 2400 | 2343 | hand-written inline path |

An independent run (`_x2.measure(fn, 1000, 10000)`) agrees: 213 for `t.anchor` (another
`#[getter]` on `Trace`; 302 for `t.retired`) against 8.9 for a `__slots__` read, and 335 for
`_jit.enabled()` from a trace against 200 with `--jit=off`. In wall time and trace outcome
(200k iterations after a 5k warm-up, `node:stream`/`node:events`):

| JS kernel | `--jit=off` ns/iter | `--jit=on` ns/iter | trace outcome |
| --- | ---: | ---: | --- |
| `plain.length` | 1.95 | 0.85 | inline `ILOAD` |
| `ws.length` (`WritableState`, sealed `Cell<f64>` getter) | 70.7 | 67.4 | abort: mostly fallback (blacklisted); 11,689 baseline template misses |
| `ws.objectMode` (sealed flag getter) | 54.9 | 53.6 | blacklisted |
| `ws.corked = i` (sealed `Cell<f64>` setter) | 75.2 | 79.7 | blacklisted; 3,896 template misses |
| `ee.getMaxListeners()` (open class) | 55.2 | 53.4 | frame-exposing helper: stitched on every iteration (3,974 transitions) |
| `w.writableLength` (open-class getter) | 86.5 | 78.8 | blacklisted |

What the time goes into:
- **A trivially-bodied native costs about 315 instructions from a trace**, more than from
  baseline. `CALLG` writes back the frame, steps the interpreter and reloads everything
  afterwards.
- **A JS `#[native]` field getter costs about 1750 in every tier**, against 0–5 for the same read
  on a plain object or through the hand-written `Map.size`: roughly 300×.

Listings:

```text
;; `if enabled(): t += 1` (CALLG, then everything is re-proved)
0102 > obj UNBOX 0101 #0 / 0103 ptr FLOAD 0102 hdr.type / 0104 > nil EQ 0103 K012
0105 nil CALLG K014      str x15,[x19,#40] ; 2× box+str of dirty slots ; stp x1,x19,[x20]
                         mov x0,x20 ; mov x2,x19 ; blr x2_jit_step        (≈300 insns inside)
0106 ptr FLOAD 0001 th.pc / 0107 > nil EQ ..   0108 ptr FLOAD 0001 th.base / 0109 > nil EQ ..
0110 > true SLOAD #3 / 0111 > int SLOAD #2 ... then func.globals and dict.entries re-guarded

;; `t.anchor` (#[getter]) in the loop body: 26 instructions before Rust is entered
0053 val CALLA 0006 call:getset_get / 0054 > nil ERRCHK 0053 / 0055 > int UNBOX 0053 #0
  mov x16,#..; movk ×2           ; th.pc constant
  stp x16, x19, [x20]            ; publish th.pc / th.base
  orr x2, x23, #0xfffc…          ; re-box the receiver
  mov x1, … (4 insns)            ; descriptor constant
  str xzr,[sp,#40]; stp xzr,xzr,[sp,#24]; stp xzr,xzr,[sp,#8]; mov x28,xzr … mov x21,xzr
                                 ; clear 7 callee-saved registers and 5 spill slots for the GC scan
  ldr x17, [pc,#..]; blr x17     ; getset_get → native_def → closure → class_ref (TypeId) → box

;; the typed call that exists today is already the right shape (`t += sig_i32(i)`)
0038 i64 CONV 0034 int.i64            asr  x0, x28, #17
0039 int CALLN 0038 call:234:sig_i32  ldr  x17, #408 ; blr x17 ; sbfiz x0, x0, #17, #32
0040 > int ADDOV 0039 0033            adds x27, x0, x27 ; b.vs

;; and the field read the macro should be able to produce (hand-written `t += m.size`, preheader)
0011 ptr FLOAD 0010 hdr.type   / 0012 > nil EQ 0011 K010                 exact class
0016 ptr IREF 0010 #1 / 0017 val ILOAD 0016 / 0018 > nil EQ 0017 K008   no own-property dict
0019 u32 FLOAD 0011 type.version / 0020 > nil EQ 0019 K014
0021 ptr IREF 0010 #0 / 0022 val ILOAD 0021 / 0023 > obj UNBOX 0022 #0  payload holder
0024 ptr FLOAD 0023 hdr.type   / 0025 > nil EQ 0024 K015
0026 ptr FREF 0023 hdr.type / 0027 ptr ADD 0026 K017(168) / 0028 i64 XLOAD 0027 #0x3
```

Guest-visible facts checked on the binary:
- On the sealed JS class `stream.ReadableState`:
  - `Object.defineProperty(s, 'length', {value: 7})` shadows the accessor (`s.length === 7`), and
    `delete` restores it;
  - `Object.defineProperty(proto, 'length', …)` throws `Cannot define property`;
  - `class X extends ReadableState` throws `not an acceptable base type`;
  - `Reflect.construct(ReadableState, args, WritableState)` yields a `ReadableState`.
- In Python:
  - `_jit.Trace.id = 5` raises `TypeError: cannot set 'id' attribute of immutable type`;
  - subclassing `Trace` raises;
  - the descriptor is a `getset_descriptor` with `__set__`, i.e. a data descriptor.

## 2. Proposals

Ranked by value/cost.

### C1. Plans for native class members in every tier (M, engine only)

**Problem.** In JS, every getter, setter and method *lookup* on a `#[native]` class runs the
generic property protocol forever, and the loop around it is blacklisted. The lookup of
`ee.listenerCount` alone costs 1374 instructions, and an accessor costs 1500–2400. Python setters
never quicken, and baseline has no getset template. None of this needs a macro change.

**Emitted shape.** For `t += s.length`, before C2 lands. This mirrors Python's existing
`LoadPlan::NativeGetter`; the hand-written `e.args` getset measures 63 instructions on it.

```text
> nil EQ (FLOAD s hdr.type) K_class          ; sealed: the exact type is the whole receiver check
> nil EQ (ILOAD (IREF s #dict)) K_unbound    ; JS only, pristine: no own property shadows it
val CALLA K_descriptor s  call:getset_get    ; > nil ERRCHK
```

For `ee.listenerCount('x')`: the method load the trace already records (`hdr.type` + `hdr.aux`
guards, constant method), followed by C3's typed call instead of a trace cut.

**Mechanism.**
- **Interpreter, JS.**
  - `probe_attr` plans the existing `Plan::NativeGetter` (`js_cache.rs:155`) for any
    native-layout receiver whose lookup resolves to a getset descriptor, under the conditions
    `native_getter_hit` already enforces (type version, no expando storage,
    `js_cache.rs:1550-1560`).
  - Add `Plan::NativeSetter`.
  - `Plan::Method` accepts a native `js_receiver` function (today the `Gc::<Function>::exact`
    filter at `js_cache.rs:810` excludes it).
  - `ordinary_getter` (`class_prototype.rs:294-302`) accepts a native accessor.
- **Interpreter, Python.** `StorePlan::NativeSetter { type_version, descriptor }` in
  `probe_generic_store` (`attrs.rs:1166-1185`), for a `GetSet` descriptor whose owner is a
  supertype, quickened to `STORE_ATTR_GETSET` (`ops/attrs_cached.rs`).
- **Baseline.** Templates for `LOAD_ATTR_GETSET` and `STORE_ATTR_GETSET`, and the JS
  `NativeGetter`/`NativeSetter` plans in the property templates (`baseline/{arm64,x64}.rs`): a
  type-version compare (plus the pristine check in JS), then the descriptor call.
- **Recorder.**
  - Generalise the `size`-only arm at `record/js.rs:2409-2427` to any `LoadPlan::NativeGetter`:
    `guard_pristine_native` + `guard_type_version` + `GETSET_GET`.
  - Add the store twin with a `GETSET_SET` helper, in JS and in Python (`record/access.rs:1874`).
  - Native accessors of open classes take the same path after a `Property` getter identity guard
    (`record/access.rs:1126`).

**Invariants and risks.**
- **The pristine guard is mandatory in JS:** own-property shadowing is real (§1.4). A receiver
  that has an expando dict takes the generic path.
- **Sealed JS classes** can be neither subclassed nor have their prototype entries redefined
  (§1.4), so the type guard is complete for them. Open classes need the class-version guard the
  method plan already uses.
- **Read-only properties:** a `Getter`-only descriptor never gets a store plan, so assigning to
  it still raises `AttributeError` in Python and follows the strict-mode rule in JS.
- A getter may run guest code: `CALLA` keeps `RAISE`, and effects stay as they are for Python.

**Cost.** M. No dependencies. Removes the JS cliff for every native member today, and C2/C3 build
on its guards.

### C2. Declared fields compile to a guard plus a load/store at a fixed offset (L, in slices)

**Problem.**
- 125 of 245 `#[getter]`/`#[setter]` bodies are exactly a field read, a flag test or a field
  store: `fn length(&self) -> Value { number(self.length.get()) }` and
  `fn set_length(&self, value: f64) { self.length.set(value) }` (`readable.rs:446-453`),
  `fn ended(&self) -> bool { self.has(ENDED) }` (`readable.rs:145`),
  `self.buffer.set(rt, this, value)` (`readable.rs:429`).
- Each costs a descriptor call at best (about 60 instructions, C1) and 1500–2400 today.
- The macro sees only an opaque body, so it cannot tell that these are fields.

**Declaration.** Ergonomics E7: `#[native(get, set)]` and `#[native(flags(..))]` on payload
fields. The macro writes the accessor *and* its description.

**Emitted IR and asm** (sealed JS class; `p` = payload base, `K(32+o)` =
`size_of::<Native>() + offset_of!(T, field)`). Every guard is loop-invariant for a stable
receiver and hoists, so the read reaches the 5.5 instructions per iteration of `plain.length` and
`map.size`:

```text
;; preheader
> nil EQ (FLOAD s hdr.type) K_class              ; exact sealed class
> nil EQ (ILOAD (IREF s #dict)) K_unbound        ; JS only: pristine receiver
ptr ADD (FREF s hdr.type) K(32+o - hdr.type)     ; as the Map.size lowering does

t += s.length       flt XLOAD p #0x3                          ldr  d0, [x9, #48]
if (!s.ended)       u32 XLOAD p' #0x2 ; u32 BAND x K(ENDED)    ldr  w0, [x9, #32] ; tst w0, #ENDED
                    > nil EQ y K0                               b.ne exit
s.length = i        flt CONV i int.flt ; nil XSTORE p f         scvtf d0, x1 ; str d0, [x9, #48]
s.sync = true       u32 XLOAD ; u32 BOR x K(SYNC) ; nil XSTORE  ldr ; orr ; str
s.buffer = v        nil XSTORE p v ; nil OBAR s                 OBAR dropped when v is not a heap type

;; subclass layout: the payload is in a holder behind instance field 0
> nil EQ (FLOAD r type.version) K_ver            ; pins the lookup through subclasses
val ILOAD (IREF r #0) ; > obj UNBOX #0           ; UNBOUND (an `__init__` that never ran) exits
> nil EQ (FLOAD h hdr.type) K_holder             ; or h's `operations` word, if bases share a holder type
i64 XLOAD (ADD (FREF h hdr.type) K(32+o - hdr.type)) #0x3    ; OBAR targets h for Slot stores
```

Python reads are the same without the pristine guard: a getset descriptor is a data descriptor,
so an instance dict cannot shadow it.

**Mechanism.**
- **Descriptor.** The macro attaches a `NativeField` to each generated getter/setter `MethodDef`
  (`.with_field(&FIELD)`, a new `Option<&'static NativeField>` beside `sig`):
  ```rust
  pub struct NativeField {
      /// `size_of::<Native>() + offset_of!(T, field)`.
      pub offset: u16,
      pub kind: FieldKind,   // Bool | U8 | U16 | U32 | I32 | F64 | Value | Flag { mask: u32 }
      pub write: FieldWrite, // None (no `set`, or fixed at construction) | Scalar | Barrier (Slot)
      pub holder: Holder,    // Sealed | Subclass
      pub payload: &'static Operations, // T's identity, for the holder guard
  }
  ```
  `kind` comes from the field type: `Cell<f64>` → `F64`, `Slot`/`Value`/`Gc<_>` → `Value`,
  `flags(..)` → `Flag`. The macro emits `const { assert!(align_of::<T>() <= 8) }`, and an
  over-aligned payload gets no descriptor. `Slot` becomes `#[repr(transparent)]`. The boxed
  `GetterFn`/`SetterFn`, generated from the same declaration, stay as the semantics and the slow
  path. Struct and impl are separate macro invocations, so the struct emits its own method slice,
  which `Class::install` adds beside `methods` (`binding/class.rs:225-234`).
- **Interpreter.**
  - `LoadPlan::NativeField { type_version, field }` beside `NativeGetter`
    (`objects/src/attrs.rs:806-815`), planned at `attrs.rs:1084-1091` when the descriptor's
    definition has a `NativeField`.
  - A `LOAD_ATTR_NATIVE_FIELD` handler without `generic!`/`slow!`, as `LOAD_ATTR_SLOT` is.
    Nothing it does can allocate or raise: a NaN-boxed `f64`, a `u32`, a bool and a `Value` all
    box in place.
  - A `STORE_ATTR_NATIVE_FIELD` twin for values that already match `kind`; anything else takes
    the setter.
  - In JS, `Plan::NativeField` beside `Plan::NativeGetter`, with the pristine check.
- **Baseline.** The same compare + load + box inline, about 6–10 instructions, branching to the
  slow path on a type-version miss, a non-pristine JS receiver or a store value that does not
  match `kind`.
- **Trace.**
  - In the `NativeGetter` arms (`record/access.rs:1265`, `record/js.rs:2409`), emit the guards
    and an `XLOAD` instead of `GETSET_GET`.
  - The store arm picks its conversion from `kind` and the binding policy (JS `f64`: any number,
    through `as_float`; `u32`: an in-range int guard; `bool`: an exact-bool guard). For any other
    observed value it falls back to C1's setter call; it never aborts.
  - A `write: None` field loads with `XLOAD_READONLY`, whose CSE floor is `COLLECTING`.
- **Memory alias class (store slice).** A raw `XSTORE` is in `CLOBBERS` (`opt/fold.rs:561-582`):
  one field store in a loop kills CSE of every `FLOAD`/`ILOAD`/`XLOAD`/`CALLL` after it.
  - Add `Region::NativePayload(obj)` to `opt/mem.rs` (`:706-777`). It is disjoint from
    `Loc::Field`, `Loc::Inline`, `Loc::Item` and the other regions; two payload accesses alias
    only when their objects may alias and their byte ranges overlap.
  - With it, `ws.corked = i` no longer kills `rangeit.*`, `hdr.type`, `type.version` or
    `ws.length`, and store-to-load forwarding and DSE work on payload fields.
- **Result representation.**
  - Python: `F64` → `float`; `U32`/`I32` → `int`; `Flag`/`Bool` → `bool`; `Value` as it is
    (typed and guarded like an `SLOAD`).
  - JS: `F64` is `flt` in IR. Whether the boxed paths normalise integral values to an immediate
    int, as today's hand-written getters do through `number()` (`js_runtime/mod.rs:733-741`), is
    ergonomics decision §5. Traces are unaffected either way: a JS number is the same number in
    either representation.

**Invariants and risks.**
- **Receiver proof.** Sealed: the exact `hdr.type` (no subclasses exist; checked in §1.4).
  `subclass`: guard the receiver's type version, load the holder from field 0, guard that it is
  bound and that its `operations` word is `T`'s, then load at the holder's offset.
- **"Exact type ⇒ payload `T`" becomes load-bearing.** It lets C2 and C3 skip the per-call
  `TypeId` check. `class_alloc` accepts any class with a native layout
  (`binding/class.rs:289-300`), so first assert at allocation that the class is `T`'s
  (`ClassInfo` key), or keep one `operations`-pointer compare (one load and compare, hoisted).
- **Override semantics.**
  - Python: sealed types are immutable and getset descriptors are data descriptors, so neither
    the class nor an instance dict can shadow them. A Python subclass of a `subclass` class that
    defines the name resolves to a different plan under its own type version.
  - JS: an own property shadows, hence the pristine guard, and the sealed prototype entry cannot
    be redefined.
- **GC.** Objects do not move, and the receiver reference keeps the payload alive. A `Value`
  store needs the barrier on the object that *holds* the payload: the instance when sealed, the
  holder when `subclass`. The macro knows which statically, which replaces `Slot::set`'s run-time
  owner search. Scalar stores need no barrier.
- **Deopt.** Every guard precedes the load or store and exits at the access's own pc, where the
  interpreter redoes it generically. A store happens once.
- **Rust code mutating the same `Cell`.** A native that does so is a `WRITES`/`CALLS` call, and
  raw `XLOAD`s are re-read after it. The payload region must treat any `CALLS` as clobbering every
  payload.

**Cost.** L in total, shipped in slices:
1. macro + `NativeField` (M, together with E7);
2. Python trace reads (S);
3. JS trace reads (S, on top of C1);
4. stores + barrier + `Region::NativePayload` (M);
5. interpreter and baseline plans (M).

Removes about 125 hand-written accessors (E7).

### C3. A typed signature for every `#[native]` function and method (M)

**Problem.**
- All but three natives have no typed entry, so a trace pays `CALLG` (about 315 instructions for
  `_jit.enabled()`, against 5.5–11 for a typed call) or is cut, and baseline pays the generic
  call.
- Argument checks run inside the boxed closure on every call. `class_ref` repeats a `TypeId`
  compare that the caller's type guard already proved, and scalar results are boxed by
  `IntoReturn` only for the trace to unbox them again.
- The `NativeSig` machinery already supports `thread`, every scalar kind, `Value`, `Ptr` and all
  effect classes (`objects/src/native_sig.rs`, `jit/src/helpers/typed.rs`,
  `record/calls/typed.rs`, `baseline/arm64.rs:5459`). `pybi` just never emits it.

**This is "move the type checks into the trace".** The recorder takes the typed path only for
values that need no coercion, so the conversions the boxed closure would run are identities
there and the typed entry contains none. The checks become ordinary IR guards: CSE'd, hoisted and
shared with their neighbours.

**Declaration.** The default call site is unchanged. Three optional effect words go beside
`pure`:

```rust
#[native]                 fn tier(rt: &mut Rt, function: Value) -> Result<Option<&'static str>, Fault>
#[native(reads)]          fn enabled(rt: &mut Rt) -> bool            // reads state; no alloc, raise or callback
#[native(leaf)]           fn is_ip(rt: &mut Rt, input: Value) -> PyResult<Value>   // never runs guest code
#[native(frames)]         fn tier_here(rt: &mut Rt) -> ..            // inspects frames: no sig, stays CALLG
```

**Emitted IR and asm, before → after.**

```text
enabled()              nil CALLG + 2 guards + slot/global reloads   →  bool CALLL call:enabled
                                                                        mov x0,x20 ; ldr x17,lit ; blr x17 ; and w0,w0,#1
is_ip(s)               nil CALLG …                                  →  val CALLS th s call:isIP ; > nil ERRCHK
parser.close()         nil CALLG … (sealed &self, no &mut Rt)       →  > nil EQ (FLOAD r hdr.type) K   (hoisted)
                                                                        nil CALLS p call:close         ; p = payload pointer; no th,
                                                                                                       ; no publish, no ERRCHK
ee.listenerCount('x')  trace cut                                    →  val CALLS th ee K'x' call:listenerCount ; > nil ERRCHK
```

**Mechanism.**
- **Macro** (generalising `scalar.rs`). Besides the boxed closure, emit
  `extern "C" fn typed([th,] [this,] a0, a1, …) -> R`, which calls the Rust body directly, plus a
  `static SIG`.
- **Argument kinds by Rust type:**
  - `f64` → `F64`; `i32`/`u32` → `I32`/`U32`; `bool` → `Bool`; `Value`/`This` → `Value`;
  - `&mut Rt` / `&mut VmThread` → `thread: true`;
  - new `SigArg::Str` for `Gc<Str>`: a guarded `STR` ref passed as a pointer;
  - new `SigArg::Payload` for `&self`/`&T`: `guard_type_is`, then `*const T` through
    `native::get_unchecked` (`native.rs:253`); for `subclass`, through the holder.
- **Results:**
  - A bare scalar uses the C return and `RetAbi` boxing (`ir/call.rs:37-62`).
  - `PyResult<_>`/`Result<_, Fault>` returns a `Value` with `THROWS` (`Value::ERR`,
    `helpers/typed.rs:258-263`).
  - An infallible `&Self`/`This` return lets the recorder forward the receiver ref.
- **Effects:**

  | Declaration / signature | `SigEffects` | `thread` |
  | --- | --- | --- |
  | `pure` | `PURE` | false |
  | `reads` | `READS` (`CALLL`: CSE'd and hoisted up to the next store) | as the signature says |
  | no `&mut Rt`, no `This`, infallible, result that boxes without allocating (`bool`, `i32`, `u32`, `f64`, `()`, `Value`) | `WRITES`: not commonable, no `ALLOCATES`/`THROWS`/`CALLBACKS`, so no publish, no register clearing, no `ERRCHK` | false |
  | `leaf` | `WRITES\|ALLOCATES\|THROWS` (today's `value_sig`) | true |
  | default with `&mut Rt` | `CALLBACKS\|THROWS` (today's `callback_sig`) | true |
  | `frames` | no sig: `CALLG` | – |

  The signature yields only *what cannot happen*; whether a call can be commoned is always
  declared. A function without `&mut Rt` can still read clocks, counters or thread-locals: for
  example `_x2.instructions()` and `Date.now` (`js_runtime/date.rs:383-388`) must never be CSE'd
  or hoisted. `u64`/`i64`/`usize` results can exceed the immediate range, and strings,
  `Option<&str>` and `Vec` allocate, so those results keep `ALLOCATES`.
- **Recorder.**
  - `typed::accepts`/`argument` (`typed.rs:134-218`) gain `Str` and `Payload`; the receiver arm
    at `typed.rs:101-107` already guards the type.
  - In JS, missing trailing `Value` arguments are padded with `KVAL undefined` rather than
    declining on `args.len() != sig.args.len()` (`typed.rs:54`); the count is static per site.
  - `def.js_receiver` functions (open classes) are accepted, with `this` as `args[0]`.
- **Baseline.** `typed_target`/`typed_native` get the same kinds, with tag checks for `Str` and
  `Payload`, on both backends (`baseline/arm64.rs:5484-5530`, `x64.rs`).
- **Limits.** A trailing `&[Value]` gets no sig in the first cut; it needs a spilled window.
  Arguments must fit the argument registers (`helpers/typed.rs:177-186`, `fits`); a signature
  that does not fit keeps the boxed entry.

**Invariants and risks.**
- **Boxed and typed entries agree by construction** (ADR 0184's requirement): both are generated
  from one body. Test the generator once, plus the existing `jit_typed_calls` harness per kind.
- **`Payload` relies on "exact type ⇒ payload `T`"**, the same assertion as C2.
- **Callbacks and frames.** A default `CALLBACKS` typed call is refused inside inlined frames
  (`typed.rs:58`), and heap state is re-read after it. A native that reads its caller's frame
  slots would see stale registers, hence `frames`. A wrong `reads`/`leaf` is a miscompile, exactly
  as a wrong hand-written sig is today.
- **The `native.def` guard stays.** `descr::set_native_def` swaps a function's definition without
  changing its identity (closing a `bun:ffi` library; `typed.rs:9`, `baseline/arm64.rs:5475`).
  The guard is loop-invariant and hoisted anyway.
- **Languages differ only in which values `accepts` admits** (`python_ints`, `typed.rs:67`).
  Arity errors and coercions stay in the boxed entry.

**Cost.** M: the macro is S; the two new `SigArg` kinds in the recorder and both baseline
backends are M. Independent of C1 for functions and for Python; JS methods need C1's method plan
to reach the call.

### C4. Call elision: fold, finer effects, declared intrinsics (S–M)

**Problem.**
1. A pure call with constant arguments is hoisted but still emitted: `sig_i32(42)` stays a
   `CALLN` in the preheader (9.9 instructions per iteration measured). `opt/fold.rs:161-287` has
   no rule for `CALLN`.
2. `CALLL`'s CSE floor is `last_of(buf, CLOBBERS)` (`opt/fold.rs:582`), and `CLOBBERS` contains
   every store. A Python `for i in range(n)` stores `rangeit.current`/`rangeit.remaining` on every
   iteration, which kills CSE and hoisting of every `READS` call, even one that only reads
   engine state.
3. A `WRITES` native forces the trace to re-read heap values and re-check versions after it:
   `sig_bump(i)` costs 42 instructions per iteration against 11 for the pure `sig_i32(i)`.
4. Removing the call for `isfinite`/`isnan` took an `Intrinsic` variant, two out-of-band
   registrations and a hand-written lowering, although the body is `x.is_finite()`.

**Proposals and emitted shape.**
- **(a) Fold** (S). A `kfold_calln` rule in `opt/fold.rs` applies when all of these hold:
  - `helpers::info(call).effects == PURE` and `addr != 0`;
  - no `Thread`/`Val`/`Ptr` argument;
  - every `CARG` operand is a constant (`KINT`/`KI64`/`KFLT`/`K32`/`KPRI`).

  The optimiser then calls the machine entry at compile time (0–3 scalar arguments) and emits
  the constant. Emitted: `KINT`/`KFLT`/`KPRI`, no call, and an `if f(42):` guard folds away.
- **(b) Finer effects** (S–M).
  - `Effects::LOAD_NATIVE` for a `CALLL` that reads only native payload or engine state, in the
    style of `LOAD_SET` (`ir/call.rs:94-108`). Its floor is `CALLS`/`CALLG`/payload `XSTORE`,
    not every `FSTORE`. `if _jit.enabled(): s += 1` then hoists to the preheader: 322 → about
    5.5.
  - `Effects::STORE_NATIVE` for a `&self` method without `&mut Rt` or `This`. It can only touch
    its own payload's `Cell`s, so field loads of other objects and all version guards survive the
    call.
  - `STORE_NATIVE` can be derived from the signature. `LOAD_NATIVE` has to be declared
    (`#[native(reads_native)]`): reading `this._maxListeners` on an `Instance` is not native
    state.
- **(c) Declared intrinsics** (S). `#[native(pure, intrinsic = IsFinite)]` attaches
  `.as_intrinsic(..)` to both definitions, which deletes the out-of-band registrations
  (`math.rs:1447,1451`, `globals.rs:252-253`).
- **(d) Later: `#[native(pure, inline)]` expression templates** (M, low immediate value with
  three pure natives). The macro translates a single-expression body over a closed operator
  table (`+ - * /`, comparisons, `abs`, `sqrt`, `is_nan`, `is_finite`, `&& || !`, literals,
  parameters) into a postfix `&'static [TemplateOp]` stored on the sig, which the recorder
  replays as IR. Anything outside the table is a compile error naming the operator. Emitted for
  `isFinite(x)`: `flt ABS x ; > nil LT a K(inf)`, fused with the branch. This replaces the
  hand-written lowering behind `Intrinsic::IsFinite`/`IsNan`.

**Invariants and risks.**
- **Folding** runs the body once more, at compile time. That is sound only for `PURE`, which
  already promises determinism and no panics. Canonicalise NaN as `RetAbi::F64` does.
- **`LOAD_NATIVE` on anything that reads guest objects is a miscompile.**
- **`STORE_NATIVE`** excludes methods taking `This` (they can reach a `Slot` and the barrier) and
  anything with `&mut Rt`.
- **Templates** must match Rust exactly: NaN ordering, `as` saturation, integer overflow. Keep
  integers out of the first table, and differential-test every template against its machine
  entry over an edge-value corpus.

**Cost.** (a) S; (b) `LOAD_NATIVE` S, `STORE_NATIVE` M; (c) S; (d) M. (b) pays off once C3 gives
non-`pure` natives signatures.

### C5. Interpreter: unboxed windows for natives that cannot allocate or raise (S–M)

**Problem.** The interpreter's cheap path (`TypedWindow`: no frame publish, tag checks in the
stub, `ops/calls.rs:1942-1960`) exists only for `pure` free functions. Every other native call
pays `slow!` and generic dispatch: in JS, `enabled()` costs about 310 instructions over the empty
loop, against 170 for the typed-window `isFinite(i)`.

**Proposal.** The call site is unchanged.
- The macro emits a `TypedWindow` for every free function without `&mut Rt` and with an
  infallible result (the same stub as `scalar.rs:88-119`).
- Sealed `&self` methods of that shape get a receiver form,
  `fn(this: Value, &[Value]) -> Option<Value>`: `native::get::<T>(&this)?`, then
  `Immediate::immediate` per argument.
- Quickening already has the plan slot (`NATIVE_TYPED_WINDOW`, `ops/calls.rs:650-667`); the
  method form needs a `CALL_METHOD_NATIVE` twin.

Emitted handler sequence: callee compare, indirect call of the stub, register write; no pc/base
publish.

**Invariants and risks.**
- A decline must have no effect (already the contract, `typeobj.rs:596-604`). That holds because
  every check precedes the body.
- Not for `This`-taking methods: the barrier needs the runtime.
- `tracing_active()` still forces the boxed entry (`ops/calls.rs:1948`).

**Cost.** S–M. Independent. Lower value than C1–C3, because the compiled tiers bypass it.

## 3. Order and expected effect

1. **C1.** Engine only, and it removes the 300× JS cliff for every native member. Prerequisite
   for the JS side of C2 and C3.
2. **C2 reads (Python, then JS)**, landing with ergonomics E7. Then C4(a) and C4(c), which are
   small and independent.
3. **C3:** the macro plus the `Payload`/`Str` kinds, after the "exact type ⇒ payload `T`"
   assertion.
4. **C2 stores**, with `Region::NativePayload` and the barrier; **C4(b)**.
5. **C5**, then C4(d) if more pure natives appear.

| Access | Today (trace) | After C1 | After C2 / C3 / C4 |
| --- | ---: | ---: | ---: |
| JS `s.length` (sealed field) | 1767 | about 60–200 (descriptor call) | 5.5 (hoisted guards + `XLOAD`) |
| JS `s.length = i` | 2392 | descriptor call | about 8.5 (`XSTORE`) |
| Python `T.id`-style field | 203 | – | 5.5 |
| `_jit.enabled()` | 322 | – | about 11 (`CALLL`, C3); about 5.5 hoisted (C4(b)) |
| `ee.listenerCount('x')` | 1768, trace cut | method plan | one typed `CALLS` + `ERRCHK` (C3) |

The "after" figures are targets extrapolated from the matching existing paths (`plain.length`,
`map.size`, `sig_i32`, `e.args`), not measurements.

## 4. Rejected ideas

- **Translating arbitrary Rust bodies to IR.** The macro has tokens, not types or callee bodies
  (`self.has(ENDED)` is opaque to it). An LLVM/MIR pipeline in the VM would have to learn deopt
  snapshots and GC safepoints. Declared fields (C2) and a closed expression table (C4(d)) cover
  the trivial cases without guessing.
- **Inferring purity or effects from the body.** A wrong effect is a miscompile (ADR 0184), and
  having no `&mut Rt` does not make a function commonable (`Date.now`, hardware counters). Only
  what cannot happen is derived from the signature.
- **Generating `MethodDef::trace` (`TRACE_NATIVE`) bodies.** They would still pass boxed values
  through a generic helper with a decline protocol and a guard after each call
  (`record/calls.rs:844-858`). A sig is strictly better, and it reaches baseline too.
- **Storing hot state as ordinary instance slots**, so the existing slot caches apply. Rust would
  then read boxed `Value`s and lose the packed flag word; ADR 0200 §3 chose sealed records for
  that reason.
- **Rewriting calls by name in the bytecode compiler.** ADR 0201 rules it out: globals and module
  attributes stay replaceable, and identity guards are cheap and hoisted.
- **Dropping the `native.def` guard.** `bun:ffi` swaps definitions under a stable identity; the
  guard is hoisted anyway.
- **Skipping the pristine guard in JS.** Shadowing is real (§1.4); the guard is one `ILOAD` + `EQ`
  and hoists.
- **Keeping the `TypeId` check and only skipping the call.** A hoisted type guard subsumes it;
  where the payload assertion is not in place yet, one `operations`-pointer compare is the
  fallback.
- **A new IR op per field kind as the first step.** `ADD` + `XLOAD`/`XSTORE` work today (the
  `Map.size` lowering uses them). The alias region in C2's store slice is the one addition that
  measurements are expected to require.

## 5. Side findings

- **Wrong property descriptor for native accessors.**
  `Object.getOwnPropertyDescriptor(Object.getPrototypeOf(w._writableState), 'length')` reports
  `{value: <function>, writable: true, enumerable: true, configurable: true}`: a data property
  holding the getter function, where it should report an accessor `{get, set, enumerable: false,
  configurable: true}` (checked on the binary). Whoever fixes it must keep the type-version bump
  on redefinition that C1 and C2 guard on.
- **`IntoReturn<L> for f64` vs Node getters.** It returns `Value::from_f64`, while Node getters
  normalise through `number()`; see ergonomics E7 and §5 there.
