# `#[native]` authoring ergonomics

Study, Nov 25 (HEAD `f1a57a90`). No code changed. Two independent investigations (Claude Fable
5.2 and Gemini 4 Neon), merged here and spot-checked against the tree. Counts are `rg` over
`crates/`. Codegen is in the companion study,
[native-bindings-codegen.md](native-bindings-codegen.md); E7 here is the declaration its C2
compiles. Contracts: ADR 0201 (`#[native]`), ADR 0200 (open classes), ADR 0184 (typed calls),
the `crates/vm/src/binding.rs` module docs.

Goal: a binding author writes the Rust item once. Registration, installation, language
differences, optional arguments and trivial accessors cost nothing extra. This is the base for
the `TODO_SHORT_TERM.md` item "make the whole JavaScript stdlib native" (189 TypeScript modules):
every per-item cost below gets multiplied by thousands of natives.

## 1. Today

### 1.1 How a binding reaches a guest

- `#[native]` dispatches on the item (`crates/pybi/src/lib.rs:36-49`):
  - `fn` → the fn unchanged plus `mod <name> { pub const PY: MethodDef; pub const JS: MethodDef; }`,
    one const per selected language (`function.rs:24-46,60-69`). The entry closure reads the call
    window, converts each argument with `FromArg<L>`/`ValidateArg<L>`, calls the body and converts
    the result with `IntoReturn<L>` (`bind.rs:264-290,350,391-394`).
  - `struct` → `NativeObject` derived field by field (`PayloadField`) plus `ClassInfo`
    (`class.rs:16-44`, `payload.rs:8-53`).
  - `impl` → `Type::PY` / `Type::JS`, each a `&'static Class` (`class.rs:312-351`), or a
    `&'static OpenClass` for `#[native(js, open)]` (`open.rs:107-230`).
- Parameters (`bind.rs:119-231`): optional `&self`, optional `this: This`, an optional leading
  `&mut Rt` (the only `&mut`), fixed positionals (`FromArg`, or `&T` for another native's
  payload) and an optional trailing `&[Value]`. Generics are rejected (`bind.rs:120-130`).
  `FromArg` exists only for `Value`, `f64`, `bool`, `i32`, `u32` and `Gc<Str>`
  (`binding.rs:247-430`).
- Results: `IntoReturn<L>` covers scalars (including `i64`/`u64`/`usize`), strings, `Option`,
  `Vec`, tuples, `Object<L>`, `Array<L>`, `Bytes<L>`, `PyResult<T>` and `Result<T, Fault>`
  (`binding.rs:432-479`, `returns.rs:218-367`). Inside an impl block, `Self` and `&Self` returns
  are recognised only inside `PyResult`: `fallible` matches the identifier `PyResult`
  (`bind.rs:78-113`).
- Classes: `Class::install(vm)` creates the type once per interpreter, keyed by the `static`'s
  address, and returns it. Binding it to a namespace is left to the caller
  (`binding/class.rs:173-223`). `class_instance` raises `SystemError` if the class is not
  installed yet (`class.rs:241-252`).
- Registration is explicit by design. ADR 0201: "the existing tables keep ownership of names,
  order and metadata". Each file lists every function once in a `PY` array and again in a `JS`
  array.

### 1.2 Touch points

| Task | Steps today | Reference |
| --- | --- | --- |
| (a) One function in an existing two-language module | 1. the fn; 2. `name::PY` in the file's `PY` array; 3. `name::JS` in its `JS` array; 4. the TS re-export; 5. the contract table. Often also: `unsafe { VmThread::from_rt(rt) }`; a `_py`/`_js` twin or a marker type when behaviour depends on the language; `&[Value]` + `optional(args, i)` for an optional argument | `x2_introspect/counters.rs:12-16,84-87`, `lib/ts/x2/code.ts`, `assemble.rs:31-32,38-53`, `jit/src/introspect/events.rs:349-371`, `control.rs:35-50` |
| (b) One class, both languages | 1. struct; 2. impl; 3–4. per language: intern the name, `T::PY.install(vm)?`, `dict::setitem`; 5. two hand-written `IntoReturn` impls to return it from a free function; 6. `T::JS.install(vm_of(rt))?` before every `class_alloc` from Rust; 7. TS types | `jit/src/introspect/trace.rs:20-64`, `introspect/mod.rs:90-92,105-107`, `builtins/tests/native_class.rs:630-642` |
| (c) One module, both languages | 1. both arrays in every file; 2. an array of arrays, twice; 3. `python_module`: 21 lines of root, intern, `module::new`, doc, loop and class installs; 4. `javascript_module`: 14 lines; 5. `register` and its caller; 6. the TS shim and the specifier alias | `introspect/mod.rs:68-116`, `jit/src/engine.rs:1003`, `builtins/src/stdlib.rs:217-218`, `js_runtime/resolve.rs:297` |

Four different helpers put definitions into a namespace:
- `js_runtime::add_natives` (`js_runtime/mod.rs:860-867`);
- `node::export_functions` (`node/mod.rs:134-143`);
- `module::native` called in a loop (`x2_introspect.rs:898-905`);
- an open-coded loop (`introspect/mod.rs:85-89`).

On top of that, a `node:` module needs a `StateKey` and a match arm (`node/mod.rs:35-62`) plus a
JS-only `static FUNCTIONS` list.

### 1.3 Census

| What | Count |
| --- | --- |
| Files with a mirrored `PY`/`JS` `&[MethodDef]` pair | 10 (45 entries per language). In all 10 the two lists name the same functions, apart from the `_py`/`_js` twins (`events.rs:384-386`) |
| JS-only `FUNCTIONS` tables under `node/` | 3, with 57 entries (`stream/mod.rs:557-593`, `net.rs:4084-4097`, `http/mod.rs:655-666`) |
| Fixed parameters of `#[native]` fns (189 fns) | 196 `Value`, 8 `Gc<Str>`, 5 `i32`/`u32`, 1 custom type; 17 `&[Value]` tails |
| Result types of those fns | 139 `PyResult<_>`, 37 `Result<_, Fault>` |
| `.install(vm_of(rt))` | 48, of which 14 are directly followed by `class_alloc`/`class_instance` |
| `unsafe { VmThread::from_rt[_ref](rt) }` in files with `#[native]` items | 12, plus 2 in helpers of the same modules. Inside `vm`, the safe wrapper `vm_of` hides it: 97 uses under `node/` |
| Hand-written `IntoReturn` impls | 17: 15 report structs and 2 for `Trace` |
| Hand-parsed `optional(args, i)` | 15, 7 of them inside `#[native]` fns |
| `#[getter]` / `#[setter]` on sealed classes | 98 / 71. Of these, 75 / 57 are only a field read, a `Cell` get/set, a `Slot` get/set, or a flag test/assign |
| One-line flag accessors in the stream state classes | 40 getters and 39 setters (`stream/{readable,writable}.rs`) |
| `#[native(js = "..")]` that equals the default camelCase | 40 of 104 |

Two findings dominate:
- **The arrays** are pure duplication.
- **The parameter row:** the typed conversions exist, but 93% of fixed parameters are `Value` and
  get converted by hand in the body. That also keeps the codegen study's typed signatures (C3)
  and any generated `.d.ts`/`.pyi` from seeing the types.

## 2. Proposals

Ranked by value/cost. Every item keeps `name::PY` / `name::JS`: hand-written tables
(`builtins/src/stdlib/math.rs:1447`, `js_runtime/globals.rs:252-253`) and single-language tests
(`vm/tests/native_bindings.rs:24`, `jit/tests/typed_calls.rs:114`) still take single definitions.

### E1. One export per item, one list per file (S)

**Problem.** Every function is named three times: the definition, the `PY` array and the `JS`
array. In all 10 files the JS list can be derived from the PY list. The parent module repeats
the pair (`introspect/mod.rs:68-73`; `x2_introspect.rs:898-903,915-916`).

```rust
// before (crates/jit/src/introspect/control.rs:198-199)
pub(super) const PY: &[MethodDef] = &[on::PY, off::PY, no_inline::PY, trip::PY, trip_loop::PY, flush::PY];
pub(super) const JS: &[MethodDef] = &[on::JS, off::JS, no_inline::JS, trip::JS, trip_loop::JS, flush::JS];

// after
pub(super) static EXPORTS: &[Export] = exports![on, off, no_inline, trip, trip_loop, flush];
```

Classes go in the same list (`exports![trace, traces_of, Trace]`), so a single list carries the
namespace order. A single-language item sits in the same list; its other half is `None`.

**Mechanism.**
- `vm::binding::Export`:
  ```rust
  pub enum Export {
      /// `MethodDef` is `Copy` (objects/src/typeobj.rs:668); held by value inside a `static` list.
      Function { py: Option<MethodDef>, js: Option<MethodDef> },
      Class { py: Option<&'static Class>, js: Option<&'static Class> },
      Open(&'static OpenClass),
      Group(&'static [Export]),
  }
  ```
- The fn macro (`function.rs:60-69`) also emits `pub const EXPORT: Export` in the generated
  module, and the impl macro emits the associated `T::EXPORT`. `exports![a, m::b, T]` is a
  `macro_rules!` that expands to `&[a::EXPORT, m::b::EXPORT, T::EXPORT]`; the path form is the
  same for functions and types.
- Two installers replace the four helpers in §1.2:
  - `binding::install_python(vm, module, &[Export])`;
  - `binding::install_javascript(vm, dict, &[Export])`.

  The JS-only `node` `FUNCTIONS` tables become `EXPORTS` lists.

**Invariants and risks.**
- **The lists must be `static`, not `const`.** Code compares definition addresses (`is_native`,
  `net.rs:1096`; `node/mod.rs:327-349`) and the typed paths guard the callee's definition (ADR
  0201), so a `const` that gets promoted twice breaks identity. Installing from the list and
  comparing against the list must refer to the same `static`.
- **Class identity** stays the `static CLASS` behind `T::PY`/`T::JS` (`TypeKey`,
  `binding/class.rs:115`; `open.rs:88`).
- **Order:** list order is namespace order (`dir()`, JS key order), as today.

**Cost.** S. No dependencies. Removes 20 consts and 90 mirrored entries. The 57 JS-only entries
stay, one list per module.

### E2. Classes that install and convert themselves (S)

**Problem.**
- Allocating a native record from Rust takes two steps with a detour through the VM, 14 times
  under `node/`: net.rs:899-900, :2906-2917, :2999-3002; http/mod.rs:854-856; http/parser.rs:356-357;
  stream/destroy.rs:117-118, :323-324; stream/eos.rs:146-148; stream/legacy.rs:159-160;
  stream/readable.rs:681-682, :1800-1801; stream/writable.rs:675-676, :1217-1218;
  events.rs:873-880. Skipping the first step is a run-time `SystemError`.
- Returning an instance from a free function, `Vec<T>` or `Option<T>` needs two hand-written
  impls (`trace.rs:54-64`). `Self` returns inside the impl block already work
  (`bind.rs:366-371`).
- Constructors, factories and chaining methods cannot return `Result<Self, Fault>` or
  `Result<&Self, Fault>` (`bind.rs:78-92`). JS-only code then raises Python-typed exceptions
  through `PyResult` + `rt.raise(Exc::..)`.

```rust
// before (stream/writable.rs:673-677)
let data = WritableState::build(rt, options, stream, is_duplex)?;
let class = WritableState::JS.install(vm_of(rt))?;
class_alloc(rt, class, data)

// after
let data = WritableState::build(rt, options, stream, is_duplex)?;
WritableState::JS.alloc(rt, data)

// before (trace.rs:54-64): impl IntoReturn<Python> for Trace {..}  impl IntoReturn<JavaScript> for Trace {..}
// after: nothing; `fn trace_at(rt: &mut Rt, ..) -> Result<Option<Trace>, Fault>` just works

// after: constructors and chaining methods report language-neutral faults
#[constructor]
fn new(limit: u32) -> Result<Self, Fault> { .. }
fn on(&self, rt: &mut Rt, event: Gc<Str>, listener: Value) -> Result<&Self, Fault> { .. }
```

**Mechanism.**
- `class_instance` (`binding/class.rs:242-263`) installs the class on a miss, on a `#[cold]` path;
  `install` is already idempotent (`class.rs:179-182`). Add
  `Class::alloc(&'static self, rt, data)`.
- The impl macro (`class.rs:344-351`) emits `IntoReturn<Python>` / `IntoReturn<JavaScript>`, one
  per exported language, through `class_instance`.
- `fallible` (`bind.rs:78-92`) becomes `enum Fallible { No, PyResult, Fault }`; the entry maps a
  `Fault` through `L::raise`.
- Optional `#[native(setup)]` on a sealed class, for statics added after install
  (`http/parser.rs:327-340`), as open classes already have (`open.rs:119-125`).

**Invariants and risks.**
- Lazy install allocates while `data` lives in a native local. The stack-scan rule covers that
  (`class.rs:37-40`); `writable.rs:674-676` is in the same situation today.
- `class_instance` still makes an instance of the class itself, never of a guest subclass
  (`class.rs:237-238`).
- The generated impls conflict with the two in `trace.rs`: delete those in the same change.

**Cost.** S. No dependencies.

### E3. Bodies generic over the calling language (S)

**Problem.** A body cannot ask which language called it, so authors work around that:
- twin functions: `events_py`/`events_js`, `attach_py`/`attach_js` (`events.rs:349-371`);
- a parameter type whose two `FromArg` impls only record the language (`assemble.rs:38-53`);
- two `IntoReturn` impls that pass a `bool` to one helper, plus a private copy of the key
  camel-casing (`counters.rs:31-80`, a copy of `returns.rs:188-219`).

Reports are already written once as `impl<L: Language> IntoReturn<L>` (13 impls, e.g.
`read.rs:22,48,98`). Only the entry point cannot use that form.

```rust
// before: 4 functions (events.rs:349-371)
#[native(py = "events")] fn events_py(rt: &mut Rt) -> Result<Value, Fault> { drain::<Python>(rt) }
#[native(js = "events")] fn events_js(rt: &mut Rt) -> Result<Value, Fault> { drain::<JavaScript>(rt) }
#[native(py = "attach")] fn attach_py(rt: &mut Rt, callback: Value, kinds: &[Value]) -> Result<(), Fault> { subscribe(rt, callback, kinds, false) }
#[native(js = "attach")] fn attach_js(rt: &mut Rt, callback: Value, kinds: &[Value]) -> Result<(), Fault> { subscribe(rt, callback, kinds, true) }

// after: 2 functions
#[native] fn events<L: Language>(rt: &mut Rt) -> Result<Value, Fault> { drain::<L>(rt) }
#[native] fn attach<L: Language>(rt: &mut Rt, callback: Value, kinds: &[Value]) -> Result<(), Fault> { subscribe(rt, callback, kinds, L::JS) }
```

**Mechanism.**
- `bind.rs:120-130` accepts exactly one type parameter bounded by `Language`, and the entries call
  `super::name::<Python>(..)` / `<Ty>::name::<JavaScript>(..)` (`bind.rs:350-355`).
- The sealed `Language` trait (`returns.rs:59`) gains `const JS: bool` and exposes its key
  casing.
- `pure` stays non-generic: one machine entry serves both languages (`scalar.rs`).

**Invariants and risks.** None for GC or semantics: each language already gets its own
monomorphic entry. Both exports share the one doc comment.

**Cost.** S. No dependencies.

### E4. `vm: &mut VmThread` as the context parameter (S)

**Problem.** Bodies outside `vm` reach the VM through `unsafe` with a restated safety comment:
- `assemble.rs:32,145,236`;
- `control.rs:91,123,154`;
- `events.rs:304`;
- `baseline.rs:107,260`;
- `options.rs:43,187`.

```rust
// before (assemble.rs:22-35)
#[native]
fn assemble(rt: &mut Rt, text: Gc<Str>) -> Result<Value, Fault> {
    // ...
    // SAFETY: the native's runtime is embedded in its running VM.
    let vm = unsafe { VmThread::from_rt(rt) };
    let code = code::load_owned(vm, unit)?;
    Ok(code.value(&vm.rt))
}

// after (with E6's `Gc<T>` result)
#[native]
fn assemble(vm: &mut VmThread, text: Gc<Str>) -> Result<Gc<Code>, Fault> {
    // ...
    Ok(code::load_owned(vm, unit)?)
}
```

**Mechanism.** `bind.rs:192-200` accepts a leading `&mut VmThread` in place of `&mut Rt`, on
functions, methods, constructors and accessors. The generated entry does the one audited
`from_rt` (the same justification as `class.rs:84-88`). It scopes that borrow so it ends before
`IntoReturn` takes `rt` again.

**Invariants and risks.**
- `from_rt` requires that only the returned reference is used while it lives
  (`state.rs:1004-1008`). A native therefore takes `&mut Rt` or `&mut VmThread`, never both, and
  the body uses `&mut vm.rt`.
- A public safe `vm_of(&mut Rt)` is not an option: an `Rt` exists without a `VmThread` in the
  objects tests (`objects/tests/support/mod.rs:118`).
- Helpers below the entry that take `rt` still need their own access. This removes only the
  entry-level cases.

**Cost.** S. No dependencies.

### E5. A module descriptor instead of hand-written install glue (M; needs E1, E2)

**Problem.** A two-language module is about 50 lines of glue, which every module repeats with
small variations (`introspect/mod.rs:68-116`, `x2_introspect.rs:888-920`), plus one caller per
language (`stdlib.rs:217-218`).

```rust
// after, for a module spread over files: replaces introspect/mod.rs:68-116
native_module! {
    /// Inspect and control x2's JIT and baseline tiers.
    pub(crate) static JIT = { py: "_jit", js: "internal:jit" };
    exports: [baseline::EXPORTS, control::EXPORTS, events::EXPORTS, inline_ir::EXPORTS,
              options::EXPORTS, read::EXPORTS, trace::EXPORTS],
}
// engine.rs:1003 becomes `introspect::JIT.register(vm);`

// after, for a module that fits one inline `mod`: no list at all
/// Demo natives.
#[native(py = "_demo", js = "internal:demo")]
mod demo {
    #[native] fn add(a: i32, b: i32) -> i32 { a + b }
    #[native(module = "_demo")] struct Thing { n: u32 }
    #[native] impl Thing { #[constructor] fn new(n: u32) -> Self { Self { n } } }
    fn helper() {}                      // not exported: no attribute
}
// demo::MODULE.register(vm);
```

**Mechanism.**
- Runtime: `binding::Module { py, js, doc, exports: &[Export], setup }` with
  `register(&'static self, vm)`. `vm::native::NativeModule` already exists (`vm/src/native.rs:27`),
  hence the name. The import registries store a bare `fn(&mut VmThread) -> PyResult<Value>`
  (`vm/src/native.rs:14`, `js_runtime/mod.rs:361`), so `native_module!` generates the two init
  fns, which call `MODULE.build_python(vm)` / `MODULE.build_javascript(vm)`. Those two bodies
  are `introspect/mod.rs:75-110` written once, `abi::rooted` included.
- Inline form: an `Item::Mod` arm in `lib.rs:38-47`. It runs before the inner attributes expand,
  so it only collects the names of items that carry `#[native]` (with their `cfg`s) and appends
  `EXPORTS` and `MODULE`. Module-level `py`/`js`/`validate` defaults apply to the members, which
  removes the `#[native(js)]` on every member of a JS-only module.
- An out-of-line `mod foo;` cannot take the attribute: proc-macro input containing non-inline
  modules is unstable (rustc E0658; not compiled here).

**Invariants and risks.**
- Multi-phase vs single-phase init (`import.rs:119-138`) stays selectable; the default stays
  multi-phase.
- Extra setup (constants, state keys: `net.rs:4103-4125`, http `STATUS_CODES`) goes through
  `setup: fn(&mut VmThread, namespace) -> PyResult<()>`.
- The `node:` modules depend on load order (`node/mod.rs:33-34`). They keep their `export`
  functions and adopt E1/E2 first.

**Cost.** M. Depends on E1 and E2.

### E6. Argument plumbing: optional, wide, heap-typed and custom parameters (M)

**Problem.** 196 of 210 fixed parameters are `Value` converted by hand, for four reasons:
1. **No optional parameter.** Bodies take `&[Value]` and index it with `optional(args, i)`
   (`introspect/mod.rs:63-66`; used at `control.rs:38,100`, `inline_ir.rs:117-118`, `read.rs:141`,
   `trace.rs:140`, `assemble.rs:207-215`, `counters.rs:89-115`). The Python signature then says
   `*args`, silently accepts extra arguments, and `__text_signature__` shows no defaults.
2. **Only `i32`/`u32`.** `IntoReturn` covers `i64`/`u64`/`usize` (`returns.rs:310`) but `FromArg`
   does not (`binding.rs:368-369`), so offsets and counts are parsed by hand: `control.rs:75-87`,
   `counters.rs:89-101`, `read.rs:120-141` (a 15-line `address_arg` for one `u64`).
3. **Only `Gc<Str>`.** Other heap types are downcast by hand with hand-written messages
   (`assemble.rs:209`, `events.rs:326`, `options.rs:207`, `inline_ir.rs:145`).
4. **A custom parameter type needs language plumbing.** `FromArg<L>` returns `PyResult`, and the
   only way to raise a `Fault` from it is the hidden `Language::raise` (`returns.rs:65-66`). As a
   result there is one custom parameter type in the tree, while `code_arg(rt, value)?` appears 13
   times in bodies (`control.rs:17,25,37,56,66,102`, …).

```rust
// before (control.rs:33-50)
#[native]
fn no_inline(rt: &mut Rt, function: Value, args: &[Value]) -> Result<(), Fault> {
    engine(rt)?;
    let code = code_arg(rt, function)?;
    match optional(args, 0) {
        None => code.add_jit_policy(JitPolicy::NO_INLINE),
        Some(flag) if flag.is_bool() => { /* add or remove */ }
        Some(_) => return Err(Fault::type_error("flag must be a boolean")),
    }
    Ok(())
}

// after
#[native(validate)]
fn no_inline(rt: &mut Rt, code: CodeArg, flag: Option<bool>) -> Result<(), Fault> {
    engine(rt)?;
    if flag.unwrap_or(true) { code.add_jit_policy(JitPolicy::NO_INLINE) } else { code.remove_jit_policy(JitPolicy::NO_INLINE) }
    Ok(())
}

#[native(validate)]
fn disasm(rt: &mut Rt, data: Value, address: Option<u64>) -> Result<Vec<Instruction>, Fault> { .. }

// once, in introspect/mod.rs, replacing the 13 `code_arg` calls:
impl Arg for CodeArg {
    fn from_value(rt: &mut Rt, value: Value) -> Result<Self, Fault> { code_arg(rt, value).map(Self) }
}
```

**Mechanism.**
- **Trailing `Option<T>`** (`bind.rs:171-223`):
  - Python arity becomes `Positional { min: <first optional>, max: <count> }` (`bind.rs:419-431`),
    with the text signature `(code, flag=None, /)` (`bind.rs:253-262`).
  - JS `length` becomes the required count.
  - What counts as absent: in Python, a missing argument or `None`. In JS, a missing argument or
    `undefined`, which is the ES default-parameter rule; `null` is a value. `Nullable<T>` also
    treats `null` as absent.

  Today's `optional()` treats `None`/`null` and `undefined` alike, so introspection natives that
  rely on `null` move to `Nullable<T>`. Node code must never treat `null` as absent
  (`push(null)` is end of stream).
- **Integers:** `i64`, `u64`, `usize`, `u8`, `u16` through `integer_binding!` (`binding.rs:308-369`);
  the JS side checks integrality as `Immediate<JavaScript>` does (`binding.rs:320-332`).
- **`Gc<T>`:** a marker trait implemented per heap type, with `const EXPECTED: &str` (`Code`,
  `Function`, `Dict`, `List`, …), over `Gc::<T>::downcast` (`objects/src/layout.rs:150`). It is
  per type because a blanket impl over `HeapObject` would overlap the `Gc<Str>` impls
  (`binding.rs:399-430`). The same marker gives `IntoReturn<L> for Gc<T>`, which replaces
  `Ok(code.value(&vm.rt))` (`assemble.rs:34,155`).
- **`trait Arg`:** `trait Arg { fn from_value(&mut Rt, Value) -> Result<Self, Fault> }`, with
  blanket `FromArg<L>` / `ValidateArg<L>` impls for `T: Arg`. Coherence with the concrete impls
  holds because `Arg` is local to `vm` and no existing parameter type implements it (needs a
  compile check).
- The direct `NoArgs`/`OneArg` variants (`bind.rs:314-322`) stay for signatures without optional
  parameters; hot natives depend on them.

**Invariants and risks.**
- **Guest-visible:** Python starts rejecting surplus arguments that `*args` accepted, and
  `__text_signature__` changes. JS is unchanged: extras are ignored and a missing argument is
  `undefined`.
- `Option<bool>` under `coerce` runs a truth test and accepts anything. Use `validate` where the
  body rejects non-booleans today (`control.rs:47`).
- **Error order:** conversions run before the body. `no_inline(bad_fn, "x")` raises the argument
  `TypeError` before the "no JIT engine" error; check tests that assert the order.
- Under `validate`, "never runs guest code" (`binding.rs:71-74`) becomes the `Arg` implementer's
  promise, as it already is for `ValidateArg`.

**Cost.** M, as four independent S pieces; `Option<T>` first. No dependencies. It is the
prerequisite for generating `.d.ts`/`.pyi` from signatures (`TODO_SHORT_TERM.md`): with 93%
`Value`, the generated types would be `any`.

### E7. Accessors declared on fields (M; prerequisite of codegen C2)

**Problem.** A class whose guest surface mirrors its fields is written three times: the field,
the getter and the setter. `WritableState` and `ReadableState` have 51 + 46 getters and 35 + 35
setters. 40 getters and 39 setters are one-line flag reads and writes
(`stream/writable.rs:128-346`, `stream/readable.rs:133-345`), and `HttpParser` is four `Slot`
pairs (`http/parser.rs:180-237`).

```rust
// before, 20 times in writable.rs (first at :128-137)
/// Whether chunks are arbitrary values counted one each.
#[getter]
fn object_mode(&self) -> bool { self.has(OBJECT_MODE) }
#[setter]
fn set_object_mode(&self, value: bool) { self.assign(OBJECT_MODE, value); }

// before (writable.rs:462-471)
#[getter]
fn onwrite(&self) -> Value { self.onwrite.get() }
#[setter]
fn set_onwrite(&self, this: This, rt: &mut Rt, value: Value) { self.onwrite.set(rt, this, value); }

// after (struct at writable.rs:90-106)
#[native(module = "stream", name = "WritableState")]
pub(crate) struct WritableState {
    #[native(flags(
        /// Whether chunks are arbitrary values counted one each.
        object_mode = OBJECT_MODE,
        final_called = FINAL_CALLED,
        // ...
    ))]
    bits: Cell<u32>,
    #[native(get, set)] length: Cell<f64>,
    #[native(get, set)] corked: Cell<f64>,
    #[native(get, set)] onwrite: Slot,
    #[native(get)] errored: Slot,          // its setter keeps logic (:354-357) and stays hand-written
    // ...
}
```

Accessors with logic (`writable`, `default_encoding`, `writecb`: `writable.rs:359-403`) stay as
`#[getter]`/`#[setter]` functions. Syntax: `#[native(get)]`, `#[native(get, set)]`,
`#[native(flags(name = MASK, …))]`, with `py = ".."` / `js = ".."` renames. The field's doc
comment becomes the property's doc. This keeps one attribute namespace rather than adding
`#[get_set]`/`#[bits]`.

**Generated bodies by field type.**
- `T`: a copy read.
- `Cell<T>`: `get()`, and `set()` after `FromArg`/`ValidateArg` under the class's policy.
- `Slot`: `get()`, and `set(rt, This::new(this), value)`, which runs the owner's write barrier
  (`payload.rs:95-104`).
- `flags`: a mask test, and set/clear on the `Cell<u32>`.
- `set` on a field that is not a `Cell` or `Slot` is a compile error.

**Mechanism.**
- The struct macro (`class.rs:16-44`) parses and strips the field attributes and emits
  `ClassInfo::FIELDS_PY` / `FIELDS_JS` (`binding/class.rs:65-75`), with JS names through `camel`
  (`options.rs:224`).
- The impl macro cannot see the struct, so `Class::install` (`class.rs:179-223`) joins the two
  tables. `StaticTypeSpec.methods` is a single slice (`class.rs:225-234`): it either takes a
  second slice or the tables are concatenated in a `const`.
- The struct does not know which languages its impl exports to (`#[native(js)]` sits on the
  impl), so both tables are emitted and the unused one is dead data.
- Every generated definition also carries the field descriptor (offset, kind, write class) that
  codegen C2 compiles to a guarded load or store. That descriptor exists only because the field
  is declared; the macro cannot recover it from an opaque getter body such as `self.has(ENDED)`.

**Invariants and risks.**
- A generated `Slot` setter must name the payload's own instance, as the hand-written ones do;
  `Slot::set` panics otherwise (`payload.rs:91-101`). For `subclass` classes the payload sits
  behind the holder, which `Slot::set` already resolves (`payload.rs:98`).
- A `Cell<f64>` setter under `coerce` runs `ToNumber`/`__float__` and can re-enter. No borrow is
  held, so the reentrancy rule (`class.rs:42-47`) holds.
- Deleting the property keeps raising (`undeletable`, `bind.rs:466-468`).
- **JS number representation.** Hand-written getters return `number(self.x.get())`
  (`node/mod.rs:461`): an immediate int when the value is integral (`js_runtime/mod.rs:733-741`).
  `IntoReturn<L> for f64` is `Value::from_f64` (`binding.rs:439-443`). A generated JS getter for
  `f64` must normalise the same way, or migrating changes the representation downstream code and
  traces see. Decision in §5.

**Cost.** M. No dependencies. Removes about 130 hand-written accessors.

### E8. `#[derive(IntoReturn)]` for report structs (S)

**Problem.** 15 of the 17 hand-written `IntoReturn` impls are plain data structs serialized field
by field: `assemble.rs:259`, `counters.rs:70-79`, `baseline.rs:34`, `inline_ir.rs:93`,
`options.rs:119`, `read.rs:22,48,98`, `trace.rs:338,377,414,429,452`. Each field name is written
twice.

```rust
// before (x2_introspect/assemble.rs:249-272)
struct SiteReport { pc: u32, kind: &'static str, state: &'static str, warming: Option<u32>, misses: u32, respecs: u32, opcode: &'static str }

impl<L: Language> IntoReturn<L> for SiteReport {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let report = Object::<L>::new(rt)?;
        report.set(rt, "pc", self.pc)?;
        report.set(rt, "kind", self.kind)?;
        // ... five more
        Ok(report.value())
    }
}

// after
#[derive(IntoReturn)]
struct SiteReport { pc: u32, kind: &'static str, state: &'static str, warming: Option<u32>, misses: u32, respecs: u32, opcode: &'static str }
```

**Mechanism.** A `#[proc_macro_derive(IntoReturn, attributes(native))]` in `pybi`, re-exported
from `vm::binding`. It emits `impl<L: Language> IntoReturn<L>` with `Object::<L>::new` and one
`set` per field. Snake-case keys become camelCase for JS, as `Object::set` already does.
`#[native(rename = "loop")]` covers Rust keywords (`trace.rs:419`) and `#[native(flatten)]`
covers embedded structs (`read.rs:42-75`).

**Invariants and risks.**
- The builder lives in a native local, found by the stack scan, which is the existing rule
  ("keep builders in native locals", `binding.rs` module docs).
- Same caveat as today: a `Vec<Record>` holding raw `Value`s needs them rooted separately
  (`returns.rs:344-345`).

**Cost.** S. No dependencies.

### E9. Reject renames that restate the default (S)

40 of 104 `#[native(js = "..")]` spell out the camelCase the macro would generate anyway:
`createServer` (`http/mod.rs:620-621`), `validateHeaderName` (`:585`), `errorOrDestroy`
(`stream/destroy.rs:256`), `addAbortSignal` (`stream/eos.rs:412`). They read as if the name were
special and hide the 64 that really are (`_implicitHeader`, `setMaxIdleHTTPParsers`). In
`Options::names` (`options.rs:190-223`), a rename equal to the default becomes a compile error
whose message gives the fix; the same goes for `py`. The 40 edits land in the same change.

## 3. Order

1. E1, E2, E3, E4: all S and independent. Land them in one sweep over the 10 two-language files
   and `node/`.
2. E6: `Option<T>` and the wide integers first; `Gc<T>` and `Arg` next.
3. E7, together with codegen C2: one field descriptor serves both.
4. E5 once E1 and E2 exist; E8 and E9 at any time.

## 4. Rejected ideas

- **`linkme` / `inventory` collection.**
  - `linkme`'s platform table lists no wasm target, while 41 source files carry
    `cfg(target_os = "emscripten")`.
  - Link order would decide namespace order, which guests can observe, against ADR 0201's
    "tables keep ownership of names, order and metadata".
  - Neither crate is an approved dependency (ADR 0201 approved three host-only crates).
  - Collection would leak test-only `#[native]` items across integration tests.
  - E1 + E5 remove everything a registry would, except one list per file module.
- **`#[native] mod control;` / `#![native]` on file modules.** Unstable as proc-macro input,
  which is why E5 has two forms.
- **A function-like `natives! { …whole file… }`.** It would collect without a list, but rustfmt
  does not format the bodies of brace-delimited macros, so every native file would lose
  formatting.
- **Exporting every fn of a `#[native] mod` implicitly**, as impl blocks do. Native files are
  mostly helpers (`control.rs`: 6 natives, 7 helpers), so an opt-out per helper costs more than
  the opt-in attribute.
- **`#[native] impl Namespace {}` on a unit struct as the collector.** It works with the existing
  member parser, but turns module functions into associated functions (`Self::` calls, extra
  indentation) and blurs class and module.
- **A `build.rs` scanner.** A second Rust parser beside `syn`, blind to `cfg` and macros.
- **Removing `name::PY` / `name::JS`.** They remain the primitive for hand-written tables and
  single-language tests.
- **Merging `Fault` and `PyResult`.** They already compose (`From<Raised>`, `returns.rs:51-56`).
  The 139 `PyResult` natives are mostly Node code that throws Node-specific error objects
  (`net.rs:890-891`), which `Fault` cannot express.
- **`&str` parameters instead of `Gc<Str>`.** VM strings hold lone surrogates and are stored as
  Latin-1, UCS-2 or UCS-4, so `&str` means a copy or a rejection. `bind.rs:215-219` rejects
  `&str` on purpose.
- **`&mut self` methods.** Guest code reached from a method can re-enter the same instance, which
  makes aliased `&mut self` undefined behaviour (`class.rs:42-51`).
- **Typed field structs for open classes** (to absorb the 159 `Key` statics in `net.rs`). Those go
  through property lookup on purpose, so user overrides run (ADR 0200; `node/mod.rs:311-322`). A
  local `keys!` macro in `node/mod.rs` can trim the statics without coupling `pybi` to `node`.

## 5. Open decisions

- **`Option<T>` and `null` (E6).** Recommended: the ES rule (only a missing argument or
  `undefined` is absent) plus `Nullable<T>`. The alternative keeps today's `optional()` behaviour,
  which treats `null` as absent, for every `Option<T>`.
- **JS `f64` results (E7).** Recommended: `IntoReturn<JavaScript> for f64` normalises through
  `number_value` for every native, so field getters and hand-written getters agree. The
  alternative normalises only in generated field getters.
- **Whether the inline `#[native] mod` form (E5) earns its place**, given that most native
  modules are file modules.
