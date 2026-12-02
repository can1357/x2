# The `objects` crate: shared API and type contract

Covers PLAN.md §2.4 (object layouts), the object side of §2.3 (heap rules G1–G4) and §2.5
(exceptions as status returns), and the Phase 2 work split (§4). It is the reference for the six
type engineers of Phase 2 and for the `vm` and `builtins` engineers after them. You should not
need to open the shared source to code against it. Where it and PLAN.md disagree, PLAN.md wins.
Python behaviour is CPython 3.14.6 (`corpus/ORACLE`): probe the oracle, don't guess.

Contents: §1 crate map · §2 runtime context · §3 error model · §4 object layout · §5 type
objects and the registry · §6 rules G1–G4 · §7 reentrancy · §8 cross-type operations · §9
per-type entry points · §10 test framework · §11 work packages · §12 gc items this crate uses.

## 1. Crate map

`crates/objects` depends on `abi` and `gc` (plus `memchr`, `num-bigint`, `ryu`,
`unicode-ident`, `unicode-normalization` for the type modules). Every module is `pub`.

| Module | Owner | Content |
|---|---|---|
| `runtime` | shared | `Rt`, `RtConfig`, `Hooks`, `Singletons`, roots, recursion guards |
| `error` | shared | `PyResult`, `Raised`, `ErrArg`, `Exc`, boundary conversions |
| `layout` | shared | `HeapObject`, `Gc<T>`, `ValueCell`, `Fields`, allocation, barrier, buffers |
| `typeobj` | shared | `Type`, `TypeFlags`, `InstanceLayout`, `MethodDef`, `NativeFn`, `type_of` |
| `registry` | shared | `BuiltinType`, `BuiltinSpec`, bootstrap |
| `names` | shared | `Name` (interned identifiers), `Slot` (special-method slots) |
| `call`, `hashing`, `compare`, `number`, `container`, `attribute`, `repr` | shared | cross-type operations (§8) |
| `weakref`, `codec_registry` | shared | weak references and the weak table; codec-registry fall-through (§14) |
| `string`, `bytes`, `intern`, `format` | WP1 strings | §11 |
| `int`, `float`, `complex`, `numeric` | WP2 numbers | §11 |
| `list`, `tuple`, `range`, `slice`, `seqiter` | WP3 sequences | §11 |
| `dict`, `set` | WP4 mappings | §11 |
| `typeops`, `mro`, `attrs`, `instance`, `descr`, `slots` | WP5 types | §11 |
| `exceptions` | WP6 exceptions | §11 |

Crate-root re-exports: `Rt RtConfig Hooks CallHook Singletons PyResult Raised ErrArg Exc to_abi
lookup_to_abi unit_to_abi Gc HeapObject ValueCell Fields object_of family_of fields_offset
release_buffer Name Slot BuiltinType BuiltinSpec BuiltinTypes Type TypeFlags InstanceLayout
TypeName MethodDef MethodKind NativeFn GetterFn SetterFn RichOp BinOp UnaryOp`.

A type module may add private submodules under its own directory (`src/string/…`). It must not
edit shared modules: ask the orchestrator.

## 2. The runtime context

`Rt` is the thread-local context: its `th` is the real ABI thread, its `RtLocal` owns
error and recursion/`repr` state, and its shared link addresses the interpreter's `RtShared`.
`RtShared` owns the heap, builtins, registries, singletons, intern table, hash key and int
conversion limit. `rt.shared()` reads those fields; `rt.shared_mut()` borrows them under the
GIL. Never keep either borrow across Python or a GIL release.

Every function that can allocate, raise or run Python code takes `rt: &mut Rt` as its first
argument. There is no global state. In `vm`, an `extern "C"` slow path gets the runtime from its
thread pointer: `let rt = unsafe { Rt::from_thread(th) };`. This follows the runtime
link set at startup. `Rt::from_thread_ref` follows the same link for a read-only operation.

| Item | Meaning |
|---|---|
| `RtShared::new(config: RtConfig, hooks: Hooks) -> Result<RtShared, HeapError>` | Makes the interpreter-wide object state, with an empty heap and no types. |
| `unsafe Rt::new(th: Thread, shared: NonNull<RtShared>, native_stack_bytes: usize) -> Rt` | Makes a local context linked to the placed shared state. |
| `Rt::bootstrap(&mut self) -> PyResult<()>` | Creates and fills every builtin type (§5.3). Call once, after the heap's root source can reach the runtime; the runtime never moves afterwards. |
| `Rt::set_traceback_type(&mut self, ty: Gc<Type>)` | The interpreter registers its ready traceback type once after bootstrap; the runtime roots it. `with_traceback` and the `__traceback__` setter accept only `None` or instances of this type (including subclasses), otherwise raise `TypeError: __traceback__ must be a traceback or None`. Before registration only `None` is accepted. Deletion raises `TypeError: __traceback__ may not be deleted`. Re-registering is a host setup error (panics). |
| `unsafe Rt::from_thread<'a>(th: *mut Thread) -> &'a mut Rt` | The linked runtime; do not use another reference to it while this one is live. |
| `rt.thread()` / `rt.thread_mut()` / `rt.thread_ptr()` | The ABI thread used by the runtime. |
| `heap(&self) -> &Heap`, `heap_mut(&mut self) -> &mut Heap`, `collect(&mut self)` | Heap access; a full collection. |
| `call(&mut self, callable, args: &[Value]) -> PyResult<Value>` | Calls through the hook. |
| `call_kw(&mut self, callable, args, kwnames: Value)` | Same, vectorcall layout: `args` = positionals then one value per keyword, `kwnames` a `tuple` of names or `Value::NONE`. |
| `check_native_stack(&mut self, context: &'static str) -> PyResult<()>` | Raises `RecursionError("Stack overflow (used N kB)" + context)` when Rust recursion nears the configured native-stack budget. Call once per level in any Rust code that recurses on object structure. |
| `repr_guard(&mut self, obj, body: impl FnOnce(&mut Rt) -> PyResult<Value>) -> PyResult<Option<Value>>` | `Ok(None)` if `repr(obj)` is already running further up, so the caller writes `[...]` / `{...}` / `...`; otherwise runs `body` (after a stack check). |
| `ty(&self, BuiltinType) -> Gc<Type>` | A builtin type object. |
| `name(&self, Name) -> Value` | An interned identifier `str` (§5.4). |
| `type_of(&self, v) -> Gc<Type>` | Python type of any value; one header load for heap values. |
| `type_name(&self, v) -> TypeName` | CPython's `tp_name` of `type(v)` as a `Display` that borrows nothing, for messages: the bare `__name__` for builtins and classes, `module.name` for static types made by `typeops::new_static_type` outside `builtins` (`collections.deque`). |
| `is_exact(&self, v, BuiltinType) -> bool` | `type(v) is <builtin>`. |
| `has_type_flags(&self, v, TypeFlags) -> bool` | e.g. `STR_SUBCLASS`: a cheap `isinstance(v, str)`. |
| `unsafe Rt::report_roots(rt: *const Rt, roots: &mut gc::Roots)` / `unsafe Rt::sweep_weak(rt: *mut Rt, &gc::Liveness)` | The embedder's `gc::RootSource` calls these (§2.2). |

```rust
pub struct RtConfig { pub heap: gc::HeapConfig, pub native_stack_bytes: usize, pub hash_seed: Option<u64> }
pub struct Hooks { pub call: CallHook }
pub type CallHook = fn(&mut Rt, Value /*callable*/, &[Value], Value /*kwnames*/) -> PyResult<Value>;
pub struct Singletons {                 // every field starts as Value::UNBOUND
    pub empty_str: Value,               // set by string::init
    pub empty_bytes: Value,             // set by bytes::init
    pub empty_tuple: Value,             // set by tuple::init
    pub latin1_chars: [Value; 256],     // one-character strs U+0000..U+00FF, string::init
    pub single_bytes: [Value; 256],     // one-byte bytes, populated on first use
    pub small_int_strs: [Value; 1014],  // decimal strs of 10..=1023, each made on first use by string::from_i64
    pub memory_error: Value,            // preallocated MemoryError instance, exceptions::init
}
```

`RtConfig::default()`: default heap, 6 MiB native stack budget, random hash key.
`hash_seed: Some(s)` gives a deterministic key (`PYTHONHASHSEED`).

### 2.1 The call hook

`vm` installs `Hooks { call }`. Its hook runs exact Python functions (`Value::is_func`) and
passes every other callable to `objects::call::call`. `objects::call::call` sends Python
functions back to the hook (`Rt::call_kw`) and handles all other callables itself, so neither
side loops. The hook enforces the recursion limit (F5). A runtime without `vm` (the tests)
installs a hook that raises for Python functions (§10.1).

### 2.2 Embedding sequence (`vm`)

The interpreter places `RtShared` and the main `ThreadState` at their permanent addresses,
links the local `Rt` to both, installs the heap's root source and calls `Rt::bootstrap()`.
It reports shared roots with `RtShared::report_roots`, local roots with
`Rt::report_local_roots` once per block and all value stacks in its own root source. Standalone
object fixtures own the same two parts without a VM, with `Rt::report_roots` for their single
block. The heap calls `Rt::sweep_weak` and `Rt::sweep_after_finalizers` through its root source.

## 3. Error model

Python exceptions are never panics. Inside this crate a fallible function returns
`PyResult<T> = Result<T, Raised>`. `Raised` is a zero-sized token meaning "an exception is
pending on `rt`". It is only created by raising, so `?` propagates exceptions and an `Err`
always has an exception behind it.

| Item | Meaning |
|---|---|
| `rt.raise(exc: Exc, arg: impl Into<ErrArg>) -> Raised` | Raise a builtin exception, lazily. |
| `rt.raise_class(class: Gc<Type>, arg) -> Raised` | Raise any exception class, lazily. |
| `rt.raise_value(instance: Value) -> Raised` | Make an existing instance pending (`raise e`). |
| `rt.raised(&self) -> Raised` | Token for an exception someone else made pending (the call hook after `vm::call` returned `ERR`). |
| `rt.is_pending()`, `rt.exception_class() -> Option<Gc<Type>>` | Inspect without building the instance. |
| `rt.pending_matches(exc) -> bool` | `isinstance(pending, exc)`. |
| `rt.catch(exc) -> bool` | Clear the pending exception if it matches and return true; otherwise leave it pending. |
| `rt.clear_exception()` | Drop it. |
| `rt.exception_value() -> Value` | Build the instance of a lazy exception in place (it stays pending). A failure while building replaces it, as in CPython. |
| `rt.take_exception() -> Value` | Build, return and clear. |
| `rt.pending_arg() -> &ErrArg` | The lazy argument, for diagnostics. |

```rust
pub enum ErrArg { Empty, Static(&'static str), Text(Box<str>), Value(Value), Args(Value /*tuple*/) }
// From impls: &'static str → Static, String → Text, fmt::Arguments → Static or Text, Value → Value
```

**Lazy raising.** `raise` stores the exception class in `rt.th.exc` and keeps the `ErrArg` on
the side. It allocates nothing, so `MemoryError` can always be raised, and it does not need the
exceptions module. Python code only ever stores instances in `th.exc`, so `th.exc` holds a class
exactly when a lazy exception is pending. `vm`'s unwinder calls `rt.exception_value()` before
an `except` clause, a traceback or `sys.exception()` sees it. Materialisation calls
`exceptions::materialize(rt, class, arg)`: `Empty` → `cls()`, `Static`/`Text` → `cls(msg)`,
`Value(v)` → `cls(v)`, `Args(t)` → `cls(*t)`.

**`Exc`** names all 69 builtin exception classes (`Exc::TypeError`, …,
`Exc::IncompleteInputError` for `_IncompleteInputError`). `Exc::ALL` lists them and
`exc.builtin() -> BuiltinType` gives the type id.

**Messages.** Use CPython's exact wording (probe the oracle). Programs that print messages
compare them byte for byte.

```rust
return Err(rt.raise(Exc::TypeError, format_args!(
    "sequence item {i}: expected str instance, {} found", rt.type_name(item))));
return Err(rt.raise(Exc::KeyError, key));                 // KeyError(key)
return Err(rt.raise(Exc::ZeroDivisionError, "division by zero"));
```

`rt.type_name(v)` and `ty.display_name()` hold no borrow of `rt`, so they work inside
`rt.raise(…)`. They print CPython's `tp_name`: module-qualified for static types created by
`typeops::new_static_type` with a `module` other than `"builtins"` (`'collections.deque'
object has no attribute 'x'`), the bare name for builtins and for classes made by
`class`/`type()`. `__name__`, `__qualname__`, `__module__` and `repr(type)` are unaffected.

**Misses are not exceptions** (PLAN §2.5). A lookup that may legitimately find nothing returns
`PyResult<Option<Value>>`, where `Ok(None)` is the internal *Missing* result and no exception
object is built. Examples: dict probes (`dict::lookup`), `attribute::getattr_opt`, and
`container::next`, which returns `Ok(None)` when an iterator is exhausted. Raise the public
exception only where Python semantics require it:

```rust
match dict::lookup(rt, d, key)? {
    Some(value) => Ok(value),
    None => Err(rt.raise(Exc::KeyError, key)),
}
// getattr(o, n, default):
Ok(attribute::getattr_opt(rt, o, n)?.unwrap_or(default))
// catching a specific exception raised by user code:
match call::call(rt, f, &[], Value::NONE) {
    Err(_) if rt.catch(Exc::StopIteration) => Ok(None),
    other => other.map(Some),
}
```

**C boundary.** `vm` slow paths are `extern "C" fn(th: *mut Thread, …) -> u64` (D3).
Conversions: `to_abi(PyResult<Value>) -> u64` (`ERR` on error);
`lookup_to_abi(PyResult<Option<Value>>) -> u64` (`MISSING` on a miss);
`unit_to_abi(PyResult<()>) -> u64` (`NONE`); `rt.from_abi(bits) -> PyResult<Value>`.

## 4. Object layout

### 4.1 Declaring a family

Every heap object is a `#[repr(C)]` struct starting with `abi::GcHeader`. Its storage family is
an `abi::ObjKind`, and one struct implements each family:

```rust
pub unsafe trait HeapObject: Sized {
    const KIND: ObjKind;
    const OWNS_EXTERNAL: bool = false;                // true → `release` is registered
    fn trace(&self, tracer: &mut gc::Tracer) {}       // report every Value / object pointer held
    fn size(&self) -> usize { size_of::<Self>() }     // content bytes incl. header, excl. fields
    unsafe fn release(&self) -> usize { 0 }           // free owned buffers; return bytes freed
}
```

The implementer guarantees (it is an `unsafe trait`):

- the struct is `#[repr(C)]` with the header first;
- **all-zero bits are a valid value**: allocation returns zeroed memory and the collector may
  trace the object before its constructor finishes. Zero bits read as the float `0.0`, which
  the tracer ignores, so zeroed `Value` fields are harmless. Use `Cell<usize>`,
  `Cell<*mut Value>`, `ValueCell`, `Option<Gc<_>>`, not `NonNull` or `Vec`;
- `trace` reports everything the object references, including out-of-line buffers. It must not
  allocate, write or run Python;
- `size` returns exactly the `size` the object was allocated with.

Families keep mutable state in `Cell`s / `ValueCell`s: a `Gc<T>` dereferences to `&T`, and
nobody holds `&mut T`.

### 4.2 Typed pointers

`Gc<T>` (`Copy`, `Eq` by identity, `Deref<Target = T>`) is a pointer to a live object of family
`T`. Like a `Value`, it stays alive while it is on the native stack (conservative scanning) or in
a traced field.

| Item | Meaning |
|---|---|
| `Gc::<T>::downcast(v) -> Option<Gc<T>>` | `v` has storage family `T`: subclass instances included. One tag compare for dedicated tags, else one header load. |
| `Gc::<T>::exact(v) -> Option<Gc<T>>` | `type(v)` is exactly the builtin with a dedicated tag (`Str`, `List`, `Dict`, `Tuple`, `BigInt`, `Function`): one compare (V2). A compile error for other families. |
| `gc.value(rt) -> Value` | Box with the right tag: the dedicated tag when the type is exactly that builtin, `Obj` otherwise. |
| `gc.ty() -> Gc<Type>`, `gc.header()`, `gc.header_ptr()`, `gc.as_ptr()` | Header access. |
| `gc.fields() -> Fields` | Trailing fields (§4.4). |
| `unsafe gc.set_ty(rt, ty)` | `__class__` assignment: layouts must match. |
| `unsafe Gc::from_header(NonNull<GcHeader>)` | Unchecked. |
| `object_of(v) -> Option<NonNull<GcHeader>>`, `family_of(v) -> Option<ObjKind>` | Untyped. |
| `unsafe rt.box_object(NonNull<GcHeader>) -> Value` | Untyped boxing with the same tag rule. |

### 4.3 Allocating and registering

| Item | Meaning |
|---|---|
| `rt.register_kind::<T>()` | Register family `T` with the collector (trace, size, release, fields handling). Once, in the module's `init`, before the first allocation of the family. |
| `rt.alloc::<T>(ty: Gc<Type>, size: usize) -> PyResult<Gc<T>>` | `size` zeroed content bytes (≥ `size_of::<T>()`, header included) plus `ty`'s fields set to `UNBOUND`. May collect. Raises `MemoryError`. Debug-asserts `ty.layout().kind == Some(T::KIND)`. |
| `unsafe rt.alloc_uninit::<T>(ty, size) -> PyResult<Gc<T>>` | `rt.alloc` without clearing the content (header and trailing `UNBOUND` fields are written). Before the next call that can allocate, collect or verify, initialise every byte `T`'s trace and size functions read; until then only native locals may refer to it. For constructors that write every field at once. `string::unfilled_allocation(rt, length, maximum)` is the exact-`str` form (terminator written; the caller writes every code unit). |
| `unsafe rt.alloc_unreleased::<T>(ty, size) -> PyResult<Gc<T>>` | `rt.alloc` for an object of a family with a release function that this object never needs (`Heap::alloc_unreleased`): the sweep frees it without calling `T::release`. Safety: until it dies, nothing gives it memory `release` would have to free. |
| `rt.heap_buffer::<E>(cap) -> PyResult<NonNull<E>>` | Garbage-collected buffer (`ObjKind::Buffer`), uninitialised, 16-byte aligned. The owner reports it with `tracer.buffer(ptr)` from its trace function (a null pointer is ignored) and runs `rt.barrier(owner)` after publishing it, with no allocation in between. No free: it dies when no owner reports it. Owners on heap buffers keep `OWNS_EXTERNAL = false`. Hold the owner, not the buffer, across allocations (G2). May collect. Used by `list`, `set`/`frozenset`, and `dict` (one buffer: the entries, then the index table). |
| `unsafe rt.resize_heap_buffer::<E>(buf, used, new_cap) -> PyResult<NonNull<E>>` | A new heap buffer holding the first `min(used, new_cap)` elements of `buf`; publish it with the barrier as above. |
| `rt.buffer_alloc::<E>(cap) -> PyResult<NonNull<E>>` | Out-of-line buffer from the system allocator, uninitialised, counted toward the collection budget. Zero bytes → dangling pointer. |
| `unsafe rt.buffer_resize::<E>(buf, old_cap, new_cap) -> PyResult<NonNull<E>>` | Realloc. The old pointer is dead afterwards. |
| `unsafe rt.buffer_free::<E>(buf, cap)` | Free while the owner lives (`list.clear()`). |
| `unsafe release_buffer::<E>(buf, cap) -> usize` | Free inside `release`; return the bytes from `release`. |

**Worked example: a list.** This shows the declaration, allocation, trace, release,
registration and a store.

```rust
use core::cell::Cell;
use core::ptr::NonNull;
use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;
use crate::{BuiltinType, Gc, HeapObject, InstanceLayout, PyResult, Rt, Type, release_buffer};

#[repr(C)]
pub struct List {
    header: GcHeader,
    len: Cell<usize>,
    cap: Cell<usize>,
    items: Cell<*mut Value>,      // null when cap == 0: all-zero is valid
}

// SAFETY: repr(C), header first, all-zero valid, traces every item, size is size_of.
unsafe impl HeapObject for List {
    const KIND: ObjKind = ObjKind::List;
    const OWNS_EXTERNAL: bool = true;
    fn trace(&self, tracer: &mut Tracer) {
        let items = self.items.get();
        if !items.is_null() {
            // SAFETY: a non-null `items` holds `len` initialised values.
            tracer.values(unsafe { core::slice::from_raw_parts(items, self.len.get()) });
        }
    }
    unsafe fn release(&self) -> usize {
        match NonNull::new(self.items.get()) {
            // SAFETY: allocated by buffer_alloc with capacity `cap`.
            Some(items) => unsafe { release_buffer(items, self.cap.get()) },
            None => 0,
        }
    }
}

pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<List>();
    rt.set_builtin_layout(BuiltinType::List, InstanceLayout { basic_size: size_of::<List>() as u32,
                                                             ..InstanceLayout::family(ObjKind::List) });
    rt.set_builtin_methods(BuiltinType::List, LIST_METHODS);
    Ok(())
}

pub fn new_empty(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<List>> {
    rt.alloc::<List>(ty, size_of::<List>())          // ty: list or a subclass
}

pub fn append(rt: &mut Rt, list: Gc<List>, item: Value) -> PyResult<()> {
    let len = list.len.get();
    if len == list.cap.get() {
        grow(rt, list, len + 1)?;                     // may raise MemoryError
    }
    // SAFETY: len < cap; `items` re-read after grow (G2).
    unsafe { list.items.get().add(len).write(item) };
    list.len.set(len + 1);
    rt.barrier(list);                                 // G3
    Ok(())
}
```

### 4.4 Fields

Instances can carry trailing `Value` fields right after the family's content, at
`fields_offset(content size) = round_up(size, 8)`:

- `__dict__` of instances of user classes;
- `__slots__` members;
- the fixed members of struct-like builtins that use the `Instance` family (`float` subclass
  storage, `complex`, `property`, `classmethod`, `staticmethod`, `super`, dict views,
  `mappingproxy`, `member_descriptor`, `callable_iterator`, …).

`type.layout().fields` gives the count and `layout().dict_field` the index of `__dict__`. The
allocator initialises fields to `UNBOUND`, and the shared trace and size functions handle them,
so a family never has to know whether it is a subclass instance. Access: `gc.fields()` /
`rt.fields(v) -> Option<Fields>`, `fields.get(i)`, `fields.set(rt, i, v)` (barriered).

### 4.5 Storing values

| Item | Use |
|---|---|
| `ValueCell` (`get`, `set(rt, owner, v)`, `set_immediate(v)`) | A `Value` field inside an object; `set` runs the barrier on `owner`. `set_immediate` is for ints, floats, `None` and specials only (no edge, no barrier). |
| `rt.barrier(owner: Gc<T>)` / `rt.barrier_object(NonNull<GcHeader>)` | Before or after a raw store into an owner's buffer (list items, dict entries). |

## 5. Type objects and the registry

### 5.1 `Type`

```rust
#[repr(C)]
pub struct Type {                                   // family ObjKind::Type; header ty = metaclass
    header: GcHeader,
    pub version: Cell<u32>,                         // 0 = invalid; re-assigned on any change
    pub flags: Cell<TypeFlags>,
    pub layout: Cell<InstanceLayout>,
    pub builtin: Cell<Option<BuiltinType>>,         // None for heap types
    pub base: Cell<Option<Gc<Type>>>,               // __base__ (solid base)
    pub name: ValueCell, pub qualname: ValueCell,   // str
    pub bases: ValueCell, pub mro: ValueCell,       // tuple of types
    pub dict: ValueCell,                            // namespace dict
    pub native_data: ValueCell,                     // hidden per-type native metadata (§14.4), UNBOUND
    pub buffer: Cell<Option<&'static BufferOps>>,   // buffer-protocol table (§14.4); BufferOps = dyn Any + Sync
    pub slots: [ValueCell; Slot::COUNT],            // special-method slot table
}
pub struct InstanceLayout { pub kind: Option<ObjKind>, pub fields: u16, pub dict_field: u16, pub basic_size: u32 }
// InstanceLayout::NO_FIELD, InstanceLayout::family(kind), layout.has_dict()
```

Methods: `ty.flags()`, `ty.has_flags(f)`, `ty.layout()`, `ty.slot(Slot) -> Option<Value>`
(`None` = no class in the MRO defines it; `Some(Value::NONE)` = set to `None`, e.g.
`__hash__ = None`), `gc_ty.set_slot(rt, Slot, v)` (`Value::MISSING` clears),
`gc_ty.display_name() -> TypeName`. `rt.alloc_type(metatype) -> PyResult<Gc<Type>>` returns an
empty type: value members `UNBOUND`, slots `MISSING`, no flags. Class creation starts there.
`rt.new_type_version() -> u32` returns a fresh tag (0 when exhausted, meaning "never cache").

**TypeFlags** (`contains`, `intersects`, `union`, `without`, `intersection`, `bits`):

| Flag | Set by | Meaning |
|---|---|---|
| `HEAP_TYPE` | typeops | created by `class` / `type(…)` |
| `BASE_TYPE` | spec / typeops | subclassable |
| `IMMUTABLE` | registry | type attributes read-only (every builtin) |
| `READY` | typeops | MRO, namespace and slots complete |
| `ABSTRACT` | typeops | non-empty `__abstractmethods__` |
| `SEQUENCE`, `MAPPING` | spec, MRO rule, `typeops::set_collection_flag` | `match` sequence / mapping patterns; a type has at most one (see below) |
| `HAS_GETATTR`, `CUSTOM_GETATTRIBUTE`, `CUSTOM_SETATTR`, `DESCRIPTOR`, `DATA_DESCRIPTOR`, `HAS_FINALIZER` | slots (WP5) | derived from the slot table whenever it changes |
| `METHOD_DESCRIPTOR` | spec | instances bind by prepending `self` (function, method/wrapper descriptor) |
| `SUPPORTS_WEAKREF` | spec, `StaticTypeSpec::flags`, inherited | instances can be weakly referenced (§14.1) |
| `INT_ FLOAT_ STR_ BYTES_ BYTEARRAY_ LIST_ TUPLE_ DICT_ SET_ FROZENSET_ BASE_EXC_ TYPE_SUBCLASS` | spec, inherited | the type is that builtin or derives from it |

`TypeFlags::INHERITED` lists the flags a class takes from its bases. The `*_SUBCLASS` flags
are copied from every base (a union); they are how shared code asks "is this a str
(subclass)?".

**Collection flags.** `SEQUENCE` and `MAPPING` (`typeops::COLLECTION_FLAGS`) are not a union:
a type without one of its own takes the flag of the *first* class in its MRO after itself
that has one (CPython's `inherit_patma_flags`), so `class X(Seq, Map)` is `SEQUENCE` only
and `class X(Map, Seq)` `MAPPING` only. `typeops` applies this rule to classes and to static
types from `typeops::new_static_type`. The native `_abc` module calls
`typeops::set_collection_flag(rt, ty: Gc<Type>, flag: TypeFlags) -> PyResult<()>` from
`_abc_register` and `_abc_init` when `collections.abc.Sequence`/`Mapping` (an ABC with
`__abc_tpflags__`) registers or creates a class: `flag` must be exactly `SEQUENCE` or
`MAPPING` (anything else raises `SystemError`). It replaces the collection flag of `ty`
and, recursively, of its existing subclasses (CPython's `set_collection_flag_recursive`),
skipping immutable types (builtins keep theirs) and stopping at a type that already has
exactly `flag`. Registering a class with `Sequence` and then `Mapping` leaves it and its
existing subclasses `MAPPING` only; classes created later inherit the current flag through
the MRO rule. It runs no Python code and does not change versions.

### 5.2 The slot table and names

`Slot` lists the special methods cached per type, in this order: `New Init Del Repr Str Bytes
Hash Bool GetAttribute GetAttr SetAttr DelAttr Get Set Delete Call Lt Le Eq Ne Gt Ge Len
GetItem SetItem DelItem Missing Iter Next Contains`, the 14 forward number
methods `Add Sub Mul MatMul TrueDiv FloorDiv Mod DivMod Pow LShift RShift And Xor Or`, the 14
reflected ones in the same order (`RAdd …`), the 13 in-place ones (`IAdd …`, no `IDivMod`), `Neg Pos
Abs Invert Complex Int Float Index Enter Exit AEnter AExit Await AIter
ANext`. `slot.dunder()` gives the spelling and
`Slot::from_dunder(&str)` the reverse lookup. Special methods only builtins call
(`__format__`, `__length_hint__`, `__reversed__`, `__round__`, `__trunc__`, `__floor__`,
`__ceil__`, `__instancecheck__`, `__subclasscheck__`) have no slot, which keeps a type object in
a 1024-byte slot: `mro::lookup_name_cached` finds them through the method cache, the same value a
slot would hold, and `call::call_special` calls one as `call::call_slot` does.

A slot holds **what an MRO lookup of the dunder finds**: the class attribute itself (function,
method descriptor, staticmethod, `None`, any object), or `MISSING`. WP5 refreshes the table
whenever a type or one of its bases changes. A full refresh walks the MRO once and collects
present dunders from exact-string namespaces in MRO order. The canonical interned dunders
carry their slot number in the high byte of `str.state` (one-based, zero for other strings);
fresh non-interned keys are matched by spelling, and general dictionaries use the regular
string-key probe. A per-slot update still looks up that slot's name, and both paths
apply the solid-base rule for an inherited builtin `__new__`. Shared code calls slots through
`call::call_method_value`, which binds like attribute access (§8).

`Name` = every `Slot` dunder (same order, `slot.name()`), plus common identifiers (`DunderName`
`__name__`, `QualName`, `Module`, `Dict`, `Class`, `Doc`, `Mro`, `Bases`, `Slots`, `SetName`,
`InitSubclass`, `ClassGetItem`, `Prepare`, `Args`, `Keys`, …, `NoneText` "None", `TrueText`,
`FalseText`, `EllipsisText`, `NotImplementedText`, `Lambda` "<lambda>", `ModuleCode`
"<module>"). `rt.name(n)` is the interned `str`.

### 5.3 Builtin types and bootstrap

`BuiltinType` enumerates every builtin type object, bases first: `Object Type Int Bool Float
Complex Str Bytes ByteArray List Tuple Dict Set FrozenSet Range Slice NoneType
NotImplementedType Ellipsis Function BuiltinFunction Method MethodDescriptor
ClassMethodDescriptor WrapperDescriptor MethodWrapper GetSetDescriptor MemberDescriptor
ClassMethod StaticMethod Property Super Cell Code Module MappingProxy ListIterator
ListReverseIterator TupleIterator StrAsciiIterator StrIterator BytesIterator ByteArrayIterator
SeqIterator ("iterator") CallableIterator RangeIterator LongRangeIterator DictKeys DictValues
DictItems DictKeyIterator DictValueIterator DictItemIterator DictReverseKeyIterator
DictReverseValueIterator DictReverseItemIterator SetIterator Generator Coroutine
AsyncGenerator`, then one per `Exc`. `id.spec() -> &BuiltinSpec { name, kind, bases, flags }`.

Storage families: `object`, `float`, `complex`, `NoneType`, `NotImplementedType`, `ellipsis`,
`member_descriptor`, `classmethod`, `staticmethod`, `property`, `super`, `mappingproxy`,
`callable_iterator` and the dict views are `Instance` family with type-declared fields. The
descriptor and builtin-function types are `NativeFunction`, `method` and `method-wrapper` are
`BoundMethod`, the sequence iterators `SeqIter`, the range iterators `RangeIter`, the dict
iterators `DictIter`, `set_iterator` `SetIter`, exceptions `Exception`. Everything else uses its
namesake family.

`Rt::bootstrap` runs in two phases:

1. **Allocate** (shared): register the `Type` family; allocate `type`, then every builtin type
   with metaclass `type`, `flags = spec.flags | IMMUTABLE | INHERITED bits of the bases`,
   `layout = InstanceLayout::family(spec.kind)`, `builtin = Some(id)`,
   `base = spec.bases[0]`. Names, MRO, namespace and slots are still empty.
2. **Fill**, in this order: `string::init`, then the interned names
   (`intern::intern_static`), `tuple::init`, `dict::init`, `list::init`, `set::init`,
   `range::init`, `slice::init`, `seqiter::init`, `bytes::init`, `int::init`, `float::init`,
   `complex::init`, `instance::init`, `descr::init`, `exceptions::init`, and finally
   `typeops::init`.

Each `init(rt: &mut Rt) -> PyResult<()>`:

- registers its families (`rt.register_kind::<T>()`) before allocating any of them;
- sets the layout of the builtin types it implements (`rt.set_builtin_layout(id, layout)`:
  fields count, dict field, `basic_size`; the family is fixed by the spec);
- records their method tables (`rt.set_builtin_methods(id, TABLE)`);
- creates its singletons (`rt.consts.*`).

An `init` that runs before `typeops::init` may only allocate directly (`rt.alloc`, its own
constructors, `string::from_str`, `tuple::from_slice`, …). The protocols in §8 need slot tables,
which do not exist yet.

`typeops::init` (WP5) then, for every builtin type:

- sets `name`/`qualname`, `bases`, `mro` (C3);
- builds the namespace `dict` with `__module__ = 'builtins'`, `__doc__`, and one entry per
  `MethodDef` (descriptors made by `descr`);
- records the class in each base's row of `Rt::subclasses` (`crate::subclasses`: a weak table outside the heap, creation order, cleared by the runtime's weak sweep, as CPython's `tp_subclasses` of weak references; a dropped class dies whatever its bases, and `__subclasses__()` stops listing it), fills the slot table, derives the protocol flags;
- assigns a version and sets `READY`.

### 5.4 Method tables

Each module declares its types' namespaces statically:

```rust
pub static LIST_METHODS: &[MethodDef] = &[
    MethodDef::method("append", NativeFn::OneArg(append_method)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem_method)),
    MethodDef::method("insert", NativeFn::Positional { min: 2, max: 2, f: insert_method }),
    MethodDef::method("sort", NativeFn::Keywords(sort_method)),
    MethodDef::new(NativeFn::Keywords(list_new)),
    MethodDef::none("__hash__"),
    MethodDef::class_method("__class_getitem__", NativeFn::OneArg(class_getitem)),
];
fn append_method(rt: &mut Rt, this: Value, item: Value) -> PyResult<Value> {
    let list = Gc::<List>::downcast(this).expect("descriptor checked the receiver");
    append(rt, list, item)?;
    Ok(Value::NONE)
}
```

```rust
pub enum NativeFn {
    NoArgs(fn(&mut Rt, Value /*self*/) -> PyResult<Value>),                       // METH_NOARGS
    OneArg(fn(&mut Rt, Value, Value) -> PyResult<Value>),                          // METH_O
    Positional { min: u16, max: u16 /*NativeFn::VARARGS = unbounded*/,
                 f: fn(&mut Rt, Value, &[Value]) -> PyResult<Value> },             // no keywords
    Keywords(fn(&mut Rt, Value, &[Value] /*pos + kw values*/, Value /*kwnames*/) -> PyResult<Value>),
}
pub enum MethodKind { Method(NativeFn), ClassMethod(NativeFn), StaticMethod(NativeFn),
                      New(NativeFn), Getter(GetterFn), GetSet(GetterFn, SetterFn), NoneValue }
pub type GetterFn = fn(&mut Rt, Value) -> PyResult<Value>;
pub type SetterFn = fn(&mut Rt, Value, Option<Value> /*None = delete*/) -> PyResult<()>;
// MethodDef::{method, class_method, static_method, new, getter, getset, none}(…).with_doc(…)
```

Rules for method bodies:

- **The receiver is already checked.** The descriptor (WP5) has checked that `self` is an
  instance of the owning type, so `Gc::<Family>::downcast(self)` cannot fail.
- **Docstrings of native types come from a generated table.** `__doc__` and
  `__text_signature__` of a native definition (zero `data`) on a static type the table
  covers (every core and stdlib type x2 defines natively), of a member of such a type, or
  of a function of a native module, are CPython 3.15.2's raw docstrings from
  `typeops/builtin_docs.rs`, keyed by the owner's `tp_name` and attribute name (the owner's
  MRO for an attribute CPython inherits), or by the bound module's `__name__` and the
  function name. The table is generated by `crates/objects/tools/builtin_docs.py`
  (`--check` reports a stale table, Gate 10) and also gives the types' own docstrings.
  `.with_doc(…)` applies only where the table has no entry: C definitions, types the table
  does not cover, x2-only methods and functions, and modules CPython lacks (`_jit`, `_x2`).
- **Arity is already checked**, with CPython's messages, for every form except `Keywords`.
- **Arguments are not converted.** Convert them yourself with §8's protocols (`number::index`,
  …) and CPython's messages.
- **Dunders are ordinary entries.** The slot table picks them up.
- **Builtin sequences' `__add__`, `__mul__`, `__iadd__`, `__imul__`** (str, bytes, bytearray,
  list, tuple) raise `TypeError` for unsupported operands, like CPython's `sq_concat` /
  `sq_repeat`. `number::binary_op` knows to call them last (§8). **Number types'** dunders
  return `NotImplemented` for unsupported operands.
- **`__eq__`/`__lt__`/… return `NotImplemented`** for foreign types.
- **`object` and `type` must define distinct `__getattribute__`, `__setattr__` and
  `__delattr__` entries.** `attribute.rs` recognises the defaults by identity of these slot
  values.

## 6. Rules G1–G4 (PLAN §2.3), do / don't

The native stack and registers are scanned conservatively, so `Value`s and `Gc<T>`s in Rust
locals are safe roots. Nothing else is.

**G1. No values in Rust heap memory the collector cannot see.**

```rust
// DON'T: the Vec's buffer is invisible to the collector; an allocation in the loop frees them.
let mut items = Vec::new();
for x in xs { items.push(string::from_str(rt, x)?); }

// DO: build inside a GC object, or use scoped root slots.
let result = abi::rooted(rt, n, |rt, slots| {
    for (index, x) in xs.enumerate() {
        slots.set(index, string::from_str(rt, x)?);
    }
    tuple::from_slice(rt, slots)
});
```

Rust-side caches or tables of objects (like the interned-string table) must live in `Rt` and
be reported by `Rt::report_roots` (strong) or swept by `Rt::sweep_weak` (weak). Ask the
orchestrator before adding one.

**G2. No pointer into a resizable buffer across anything that can allocate or run Python.**

```rust
// DON'T
let items = list.items.get();
let x = compare::eq(rt, *items.add(i), key)?;      // __eq__ may append → realloc
let y = *items.add(i + 1);                          // dangling

// DO: re-derive from the owner after every call, and re-check bounds.
let item = unsafe { *list.items.get().add(i) };     // copy the Value out first
let equal = compare::eq(rt, item, key)?;
if i + 1 >= list.len.get() { /* the list shrank */ }
let next = unsafe { *list.items.get().add(i + 1) };
```

Pointers into an object's own allocation (inline tuple items, `Fields`, `str` payload) stay
valid as long as the object is held, because objects never move.

**G3. Every store of a value into a heap object goes through the barrier.**

```rust
cell.set(rt, owner, value);                         // ValueCell
fields.set(rt, i, value);                           // Fields
unsafe { buf.add(i).write(value) }; rt.barrier(owner);   // raw buffer store
cell.set_immediate(Value::NONE);                    // immediates only
// DON'T: cell.0.set(v) / ptr::write into an object without a barrier, even on a fresh object.
```

**G4. Collection happens only inside allocation.** Any `rt.alloc`, any constructor, and
anything that may run Python (`call::*`, every §8 protocol, `rt.raise` excepted) may collect.
Between such calls nothing moves or dies that you hold in a local. Under `X2_GC_STRESS=1`
every allocation collects, so G1/G2 bugs show up immediately.

## 7. Reentrancy

Any operation on a user-defined value may run Python: `__eq__`, `__hash__`, `__index__`,
`__bool__`, `__repr__`, `__iter__`, `__len__`, descriptors. That code can mutate the container
being operated on, including clearing or resizing it, recursing into the same operation, or
raising. **Rule: after every call that can run Python, re-derive storage from the owner, and
re-validate every cached index, length and pointer. Never hold `&`/`&mut` into a buffer across
it, and never treat an exception as a miss.**

**Worked example: dict lookup with a user `__eq__`.** CPython's `lookdict` restarts the probe
when the table changed under it.

```rust
pub fn lookup(rt: &mut Rt, d: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    let hash = hashing::hash(rt, key)?;                          // may run __hash__ (and mutate d)
    'restart: loop {
        let epoch = d.mutations.get();                           // bumped by every structural change
        let mut probe = Probe::new(d, hash);
        while let Some(index) = probe.next(d) {                  // reads d's tables afresh
            let entry = d.entry(index);                          // copies {hash, key, value} out
            if entry.key == key {                                // identity: no Python runs
                return Ok(Some(entry.value));
            }
            if entry.hash != hash {
                continue;
            }
            let equal = compare::eq(rt, entry.key, key)?;        // MAY RUN PYTHON
            if d.mutations.get() != epoch {
                continue 'restart;                               // tables may be gone: start over
            }
            if equal {
                return Ok(Some(d.entry(index).value));           // re-read after the call
            }
        }
        return Ok(None);                                         // a miss: no KeyError built
    }
}
```

`entry` copies values out instead of borrowing, so the `__eq__` call holds no pointer into the
entry array. `entry.key` stays alive while `__eq__` runs because it is in a local
(conservative scanning), even if `__eq__` deletes it from the dict. An exception from `__eq__`
propagates (`?`); it never turns into "not found". The same rules apply to list `index`,
`count`, `remove`, `in`, sort with a key, and set operations.

## 8. Cross-type operations (shared)

These dispatch exact builtins straight to the per-type entry points of §9 and everything else
through the slot table and the call hook. `vm` handlers call them from their slow paths, and
every type module may call them.

| Function | Semantics |
|---|---|
| `call::call(rt, callable, args, kwnames) -> PyResult<Value>` | Any callable. Python function → hook; `NativeFunction` → `descr::call_native`; `BoundMethod` → prepend receiver; class with default `type.__call__` → `typeops::call_type`; else the type's `__call__` (native-stack checked). `'X' object is not callable`. |
| `call::call_with_self(rt, f, self_, args, kwnames)` | `f(self_, *args)` without allocating for ≤ 7 args; larger argument lists are copied into a rooted buffer. |
| `call::call_method_value(rt, method, self_, args, kwnames)` | Call a class attribute (a slot entry) on `self_`: a `METHOD_DESCRIPTOR` gets `self_` prepended, a descriptor is bound via its type's `__get__(method, self_, type(self_))`, anything else is called as is. A native method descriptor or slot wrapper whose owner `self_` derives from, called without keywords, runs its body directly (`descr::call_def`). |
| `call::call_slot(rt, Slot, self_, args) -> PyResult<Option<Value>>` | `None` if the type lacks the slot. |
| `call::call_method(rt, obj, Name, args)` | `obj.name(*args)` via full attribute lookup. |
| `hashing::hash(rt, v) -> PyResult<i64>` | Immediate int → itself; `float::hash`, `int::hash`, `string::hash`, `tuple::hash`; `list`/`dict` and `__hash__` missing or `None` → `unhashable type: 'X'`; a user result is used as-is if it fits 64 bits, reduced like an int otherwise, `TypeError` if not an int. `-1` always becomes `-2`. `hashing::MODULUS = 2**61-1`, `hashing::reserve(h)`. |
| `compare::rich_compare(rt, a, b, RichOp) -> PyResult<Value>` | Fast paths (int, float, mixed numbers via `numeric::compare`, `str`, `list`/`tuple` via `compare`, `dict ==`); else reflected-first-for-subclasses, forward, reflected; `==`/`!=` fall back to identity; orderings raise `'<' not supported between instances of 'A' and 'B'`. Depth-checked. |
| `compare::compare_bool(rt, a, b, op) -> PyResult<bool>`, `compare::eq(rt, a, b)` | As containers use it: identical operands are equal (`x in [x]`), then truthiness of the result. |
| `RichOp { Lt Le Eq Ne Gt Ge }` | `swapped`, `slot`, `symbol`, `from_cmp(abi::CmpOp)`, `holds(Ordering)`, `holds_f64`. |
| `number::binary_op(rt, BinOp, a, b)` | Exact numbers → `numeric::binary`; `str+str`, `list+list`, `tuple+tuple` → `concat`; else the number protocol (reflected first if `type(b)` is a proper subclass with a different `__rop__`; forward; reflected if types differ), then the sequence fallback (§5.4): for `*` the count operand must support `__index__` (else `can't multiply sequence by non-int of type 'X'`), is converted once (`OverflowError: cannot fit 'X' into an index-sized integer`), and the repeat method receives the exact int; `unsupported operand type(s) for +: 'A' and 'B'`. |
| `number::inplace_op(rt, BinOp, a, b)` | `__iop__`, then the binary protocol, then the in-place sequence methods; `list += list/tuple` → `list::extend`. Returns the value to store back. |
| `number::power(rt, a, b, modulus)` | `modulus = NONE` → binary `**`; else exact numbers → `numeric::pow_mod`, or `__pow__(b, m)` then `__rpow__(a, m)`. |
| `number::unary_op(rt, UnaryOp, a)` | `Neg Pos Invert Abs`; `bad operand type for unary -: 'X'`. |
| `number::truthy(rt, v) -> PyResult<bool>` | Inline for immediates and exact containers; `__bool__` (must return bool), else `__len__`, else true; `bool(NotImplemented)` raises. |
| `number::index(rt, v) -> PyResult<Value>` | `operator.index`, result an **exact** int (immediate or big). Exact ints pass through; `bool` and int subclass instances convert by value, **without** consulting an overridden `__index__` (CPython: `operator.index(I(2)) == 2` even if `I.__index__` returns 5); others call `__index__`, whose result must be an int (a subclass result is converted). |
| `number::index_isize(rt, v, overflow: Option<Exc>) -> PyResult<isize>` | `PyNumber_AsSsize_t`: out of range raises `overflow` (e.g. `IndexError`, `OverflowError`) with `cannot fit 'X' into an index-sized integer` (`X` = `type(v)`), or clamps when `None`. |
| `number::to_int(rt, v)` | `int(v)` for non-text (`PyNumber_Long`). Exact `int`/`bool`/`float` convert directly (`float::to_int`). Every other value, **int and float subclasses included**, calls its type's `__int__` first, so an override wins (`int(I(2)) == 7` for `I.__int__ = lambda s: 7`); without an override the inherited `int.__int__` / `float.__int__` runs. Then `__index__`. `__trunc__` is never consulted (3.14). An `__int__` result must be an int (subclass converted): `__int__ returned non-int (type X)`. Else `int() argument must be a string, a bytes-like object or a real number, not 'X'`. |
| `number::to_float(rt, v) -> PyResult<Value>` | `float(v)` for non-text (`PyNumber_Float`), an exact float. Exact float passes; exact int/bool converts (`OverflowError: int too large to convert to float`). Every other value, float and int subclasses included, calls `__float__` first (override wins), then `__index__`. A `__float__` result must be a float (subclass: its value): `X.__float__ returned non-float (type Y)`. Else `float() argument must be a string or a real number, not 'X'`. |
| `number::as_f64(rt, v) -> PyResult<f64>` | `PyFloat_AsDouble`, for `math` functions and `complex()`: like `to_float`, except that a float subclass instance yields its **stored** value and an overridden `__float__` is ignored. An int subclass still goes through `__float__`. Else `must be real number, not X`. |
| `number::is_exact_number(v)` | int/bool immediate, big int, float. |
| `BinOp { Add Sub Mul MatMul TrueDiv FloorDiv Mod Pow LShift RShift And Xor Or DivMod }` | `ALL` (opcode order), `slot`, `reflected_slot`, `inplace_slot`, `symbol`, `inplace_symbol`. `UnaryOp { Neg Pos Invert Abs }`. |
| `container::len(rt, v) -> PyResult<usize>`, `container::length_result(rt, v)` | `__len__` result validated (`__len__() should return >= 0`, `OverflowError`). |
| `container::length_hint(rt, obj: Value, default: isize) -> PyResult<isize>` | CPython's `PyObject_LengthHint`: valid `len` wins; a `TypeError` from `len` falls back to special-method lookup of `__length_hint__`. Lookup errors propagate; `NotImplemented`, absence, or a `TypeError` from the call returns the signed default unchanged. A result must be an int instance, fit `isize`, and be nonnegative. List iterable preallocation uses this helper with default 8. |
| `container::iter(rt, v)` | `__iter__` (result must have `__next__`), else `__getitem__` → `seqiter::new_sequence_iterator`, else `'X' object is not iterable`. Builtin iterators and generators return themselves without the slot call. |
| `container::next_builtin(rt, it) -> Option<PyResult<Option<Value>>>` | The builtin iterator families and generators without the `__next__` slot; `None` for other iterators. A generator's `StopIteration(value)` stays pending as the error. |
| `seqiter::str_next(rt: &Rt, it: Gc<SeqIter>) -> Option<Option<Value>>` | `#[inline]` step of a `str` iterator (`StrAsciiIterator`/`StrIterator`) over a Latin-1 string, yielding the shared one-character strings; `None` is a guard miss (nothing changed), `Some(None)` exhaustion. |
| `unsafe rt.ty_unchecked(BuiltinType) -> Gc<Type>` | `rt.ty` without the bootstrap check (no outlined panic) for interpreter fast paths; requires a completed `Rt::bootstrap`. |
| `unsafe objects::copy_values(source, target, count)` | Non-overlapping value copy; up to 16 values with fixed-size loads and stores. Barrier the owner afterwards. |
| `container::Items::new(rt, iterable)`, `items.next(rt) -> PyResult<Option<Value>>` | Iteration for native consumers: exact lists and tuples are read in place by index (as their iterators read them), anything else through `iter`/`next`. Rust locals only. |
| `container::next(rt, it) -> PyResult<Option<Value>>` | `Ok(None)` when exhausted; a user `StopIteration` is caught. Builtin iterator families dispatch directly; generators go through the generator-next hook (§14.3). |
| `container::getitem / setitem / delitem(rt, obj, key[, value])` | Exact list/dict (and tuple/str for get) direct; slots; on a class, `__class_getitem__`; CPython messages. |
| `container::contains(rt, container, item) -> PyResult<bool>` | `__contains__` (truthiness of result), else scan comparing `element == item` with identity first; `argument of type 'X' is not a container or iterable`. |
| `attribute::getattr(rt, obj, name)`, `attribute::getattr_opt(rt, obj, name) -> PyResult<Option<Value>>`, `attribute::setattr(rt, obj, name, v)`, `attribute::delattr(rt, obj, name)` | Default `__getattribute__`/`__setattr__`/`__delattr__` of `object` → `attrs::generic_*`; of `type` on a class → `typeops::type_*`; overrides through the slot; `__getattr__` on a miss. `getattr_opt` builds no exception on the default path. `name` must be a str. |
| `repr::repr`, `repr::to_str`, `repr::ascii`, `repr::format(rt, v, spec)` | Fast paths for builtins and the five constants; generic slot with result-type check (`__repr__ returned non-string (type X)`). |

## 9. Per-type entry points

The shared layer and the test framework call exactly these paths and signatures. `Gc<T>`
arguments are of the family named; the shared fast paths pass exact instances, but the same
functions back the types' `MethodDef`s, so they must work for subclass instances too. "Python"
means the function may run Python code and must obey §7. All return CPython's exceptions and
messages.

### WP1 strings (`string`, `bytes`, `intern`, `format`)

| Entry point | Semantics |
|---|---|
| `string::Str` | `HeapObject` for `ObjKind::Str` (PLAN §2.4 layout). `impl fmt::Display for Str` writes the code points (lone surrogates as U+FFFD). |
| `string::init(rt)`, `bytes::init(rt)` | §5.3. Registers `Str`, `Bytes`, `ByteArray`; sets `consts.empty_str`, `latin1_chars`, `empty_bytes`; `single_bytes` fills on demand. |
| `string::from_str(rt, &str) -> PyResult<Value>` | New exact `str` from UTF-8, canonical width. |
| `unsafe string::from_ascii_unchecked(rt, &[u8]) -> PyResult<Value>` | New exact ASCII `str` without scanning the bytes; the caller guarantees ASCII (`json::Text::finish`). |
| `string::json_plain(Gc<Str>) -> bool` | Every code point is printable ASCII other than `"` and `\`, so JSON encoders copy it between quotes unchanged. Computed once and remembered in two `state` bits (128, 256) that compiled code never tests; the content of a published `str` never changes. |
| `string::len(Gc<Str>) -> usize` | Code points. |
| `string::hash(&Rt, Gc<Str>) -> i64` | SipHash-1-3 with `rt.hash_key`, cached; `-1` rule. Never runs Python. |
| `string::eq(Gc<Str>, Gc<Str>) -> bool`, `string::compare(Gc<Str>, Gc<Str>) -> Ordering` | Content equality and code-point order. |
| `string::repr(rt, Gc<Str>)`, `string::ascii_escape(rt, Gc<Str>)` | `repr(s)`; `ascii`'s escaping of a repr text. |
| `string::format(rt, Gc<Str>, spec: Gc<Str>)` | `format(s, spec)`, spec non-empty. |
| `string::concat(rt, Gc<Str>, Gc<Str>)` | `a + b`; two inline width-1 strings are joined without width dispatch. |
| `string::concat_ascii(rt, Gc<Str>, &[u8], spelling_first)`, `string::concat_i64(rt, Gc<Str>, i64, digits_first)` | JS `text + spelling` (or `spelling + text`) of an ASCII spelling or an integer's digits, written into the one joined allocation. |
| `string::join_narrow(rt, [Gc<Str>; N]) -> Option<PyResult<Value>>` | `N` nonempty inline width-1 strings joined in one allocation; `None` (nothing done) for any other part. |
| `string::getitem(rt, Gc<Str>, key)` | Index (via `number::index_isize`) or `slice`; `string index out of range`, `string indices must be integers, not 'X'`. |
| `string::contains(rt, Gc<Str>, item) -> PyResult<bool>` | `'in <string>' requires string as left operand, not X`. |
| `string::iter(rt, Gc<Str>)` | A `str_ascii_iterator`/`str_iterator` built with `seqiter::new`. |
| `string::item_at(rt, Gc<Str>, index: usize) -> PyResult<Option<Value>>` | Character `index` as a one-character str, `None` past the end (used by `seqiter::iter_next`). |
| `bytes::from_bytes(rt, &[u8]) -> PyResult<Value>` | New exact `bytes`. |
| `bytes::item_at(rt, seq: Value, index: usize) -> PyResult<Option<Value>>` | Byte `index` of a bytes/bytearray as an int, `None` past the end. |
| `intern::Interned` | The weak table: `Interned::new() -> Interned` (no heap allocation), `sweep(&mut self, &gc::Liveness)`. |
| `intern::intern_static(rt, &'static str) -> PyResult<Value>`, `intern::intern(rt, Gc<Str>) -> PyResult<Value>` | Canonical exact `str` (sets the interned bit). `intern_static` caches its result by spelling address and length; those cached strings are strong roots, like CPython's static `_Py_ID`s. |

### WP2 numbers (`int`, `float`, `complex`, `numeric`)

| Entry point | Semantics |
|---|---|
| `int::init`, `float::init`, `complex::init` | Register `BigInt`. `float` and `complex` are `Instance` family: set their layouts' fields (1 and 2 float `Value`s), so subclass instances work. |
| `int::from_i64(rt, i64) -> PyResult<Value>`, `int::from_i128(rt, i128)` | Exact int, immediate when in range (V3). |
| `int::from_str_radix(rt, digits: &str, radix: u32) -> PyResult<Value>` | Optional `-`, ASCII digits only, radix 2–36. For literals and tests. |
| `int::hash(Value) -> i64` | Exact int (immediate or big), mod `2**61-1`, `-1` rule. |
| `int::repr(rt, Value)` | Decimal digits of an exact int; `int_max_str_digits` `ValueError`. |
| `int::format(rt, Value, spec: Gc<Str>)` | Exact int **or bool** (`format(True, "")` is `'True'`). |
| `int::to_exact(rt, Value) -> PyResult<Value>` | Any int instance (bool, subclass) → exact int. |
| `int::to_i64(Value) -> Option<i64>`, `int::is_negative(Value) -> bool` | On exact ints. |
| `int::to_f64(rt, Value) -> PyResult<f64>` | Exact int to the nearest float (round-half-even); `OverflowError: int too large to convert to float`. |
| `float::value_of(&Rt, Value) -> f64` | The stored value of any float instance (exact, or a subclass instance: field 0 of its `Instance` storage). |
| `float::hash(f64) -> i64` | Equal to the int hash for integral values; `inf` 314159; NaN any fixed value; `-1` rule. |
| `float::repr(rt, f64)`, `float::format(rt, f64, Gc<Str>)`, `float::to_int(rt, f64)` | Shortest round trip; format mini-language; `int(f)`. |
| `float::positive_power(a, b) -> f64` | `a ** b` for a positive finite `a` and a finite `b`, before `float.__pow__`'s range check: `halfpow::half_power` for a half-integer `b` (`halfpow::twice`) with `a` in `halfpow::base_range`, else the C library's `pow`. What `float.__pow__`, the interpreter's float fast path, `math.pow` and the JIT's `POW` helper all call (ADR 0160). |
| `halfpow::half_power(x, n) -> f64`, `halfpow::candidates(ops, x, n)`, `halfpow::exact(x, n)` | `x ** (n / 2)` correctly rounded for odd `n`, `\|n\| <= 17`: the fast path over `halfpow::Ops` (the same IEEE-754 operations for `f64` and for a recorder) returns two candidates, equal when the result is safely rounded; `exact` (integer arithmetic) decides otherwise. |
| `complex::new(rt, real: f64, imag: f64) -> PyResult<Value>` | Exact complex. |
| `numeric::binary(rt, BinOp, a, b) -> PyResult<Value>` | Both operands exact numbers; every operator including `DivMod` (a tuple) and `Pow` (may give float or complex). Never `NotImplemented`. |
| `numeric::unary(rt, UnaryOp, a)`, `numeric::pow_mod(rt, a, b, m)` | Same precondition. |
| `numeric::compare(a, b, RichOp) -> bool` | Exact numbers, exact semantics (`2**53+1 != 2.0**53`), NaN unordered. |

The constructors implement the matching rules on top of §8:

- **`int(x)` / `float(x)`.** After text parsing they defer to `number::to_int` /
  `number::to_float`. As in CPython, `int` defines `__int__`, `__float__` and `__index__`,
  and `float` defines `__int__` and `__float__`, so subclasses inherit them. `complex`
  defines neither `__int__` nor `__float__`.
- **`complex(x)` for one non-text argument.** An exact complex is returned as is. Otherwise
  the type's `__complex__` is called first (an override wins, also on int, float and complex
  subclasses); its result must be a complex (a subclass result is converted), else
  `__complex__ returned non-complex (type X)`. Without `__complex__`, the real part is
  `number::as_f64(x)`: a float subclass gives its stored value even if it overrides
  `__float__`, an int subclass's `__float__` is used, and `__index__` objects work. Anything
  else raises `complex() argument must be a string or a number, not X`.
- **`bool` cannot be subclassed**, so `bool` values only appear as `True` / `False`.

### WP3 sequences (`list`, `tuple`, `range`, `slice`, `seqiter`)

| Entry point | Semantics |
|---|---|
| `list::List`, `tuple::Tuple` | Families `List` (len, cap, items buffer) and `Tuple` (len, inline items). |
| `range::RangeIter`, `seqiter::SeqIter` | Families `RangeIter`, `SeqIter`. `SeqIter` serves list, reversed list, tuple, str, bytes, bytearray iterators and `iterator`. |
| `list::init`, `tuple::init`, `range::init`, `slice::init`, `seqiter::init` | Register `List`, `Tuple`, `Range`, `Slice`, `SeqIter`, `RangeIter`; `consts.empty_tuple`. |
| `list::from_slice(rt, &[Value])`, `tuple::from_slice(rt, &[Value]) -> PyResult<Value>` | New exact containers (copies). |
| List storage | Exact lists created at a known size ≤ 32 (slices, concatenation, `copy`, `*`, literals through `from_slice`) keep their items inline after the `List` struct; growth moves them to a heap buffer (§4.3). `sort` detaches inline items before lending its storage. |
| `set::lookup_fast(rt: &Rt, container, key) -> Option<bool>` | `#[inline]` membership for an exact `set`/`frozenset`, using the same allocation-free and Python-free key hash and equality as `dict::lookup_fast`; `None` is a guard miss. |
| `list::get_slice(rt, list, start, stop, step) -> PyResult<Value>`, `list::set_slice(rt, list, start, stop, step, value)` | `list[start:stop:step]` (and its assignment) on an exact list without building the slice object; `None` for an omitted part; same conversions and errors (`slice::unpack_parts`). |
| `set::contains_exact(rt, container, item) -> Option<PyResult<bool>>` | `item in s` for an exact `set`/`frozenset` without the slot call; `None` for anything else. Immediate numbers and exact `str` probe without Python. |
| `list::len`, `tuple::len` `(Gc<T>) -> usize` | |
| `list::getitem`, `tuple::getitem` `(rt, Gc<T>, key)` | Index or slice; `list index out of range`, `list indices must be integers or slices, not str`. |
| `list::setitem(rt, Gc<List>, key, v)`, `list::delitem(rt, Gc<List>, key)` | Including extended-slice assignment and deletion. |
| `list::contains`, `tuple::contains` `(rt, Gc<T>, item) -> PyResult<bool>` | Python (§7). |
| `list::iter`, `tuple::iter` `(rt, Gc<T>) -> PyResult<Value>` | |
| `list::repr`, `tuple::repr` | Through `rt.repr_guard` (`[...]`). |
| `list::compare`, `tuple::compare` `(rt, Gc<T>, Gc<T>, RichOp) -> PyResult<Value>` | Lexicographic: first unequal pair (by `compare::eq`), then that pair's `rich_compare` result (possibly non-bool). |
| `list::concat`, `tuple::concat` `(rt, Gc<T>, Gc<T>)` | `a + b`. |
| `list::extend(rt, Gc<List>, iterable) -> PyResult<()>` | `list.extend` / `+=`. |
| `list::timsort_by(rt, keys: Gc<List>, values: Option<Gc<List>>, order: impl list::SortLess) -> PyResult<()>`, `trait list::SortLess { fn less(&self, rt, x, y) -> PyResult<bool> }` | `list.sort`'s stable, adaptive timsort (natural runs, binary insertion, powersort merges, galloping; `n - 1` comparisons on sorted or reversed input) of private, hole-free lists by any strict order that may run user code and be inconsistent (never out of bounds; an error leaves a permutation). `values` moves with `keys`. `SortLess::CLASSIC` selects the original listsort's run, minimum-run and merge policy (V8's port) over powersort. JS `Array.prototype.sort`/`toSorted` use it, classic ([ADR 0191](../adr/0191-classified-callbacks-and-shared-timsort.md)). |
| `list::sort_numbers(list: Gc<List>, reverse: bool) -> bool` | Sorts in place, ascending or descending by numeric value, a list without JS holes whose items are all immediate ints or floats other than NaN; `false`, with the list untouched, for any other. All ints: the kernel of `list.sort` without a key (counting sort of a dense range, else an unstable sort; equal ints are indistinguishable). Items that can compare equal with different representations (a float with no fraction within the immediate-int range: `-0.0`, `0.0`, `1.0`): a stable sort, so `0` and `-0.0` keep their order. Otherwise an unstable sort by the total order, whose ties are identical bits. Runs no code, allocates nothing on the managed heap, needs no barrier (no item is a heap reference). JS `sort`/`toSorted` by `a - b` or `b - a` use it. |
| `tuple::hash(rt, Gc<Tuple>) -> PyResult<i64>` | CPython's xxHash-based tuple hash over `hashing::hash` of items. |
| `seqiter::new(rt, ty: Gc<Type>, seq: Value) -> PyResult<Value>` | A `SeqIter` of type `ty` at index 0 (also used by WP1). |
| `seqiter::iter_next(rt, Gc<SeqIter>) -> PyResult<Option<Value>>` | Dispatch on the iterator type; str/bytes iterators call `string::item_at` / `bytes::item_at`; `iterator` calls `__getitem__` and stops on `IndexError`/`StopIteration`. |
| `seqiter::new_sequence_iterator(rt, seq) -> PyResult<Value>` | `iter()` over `__getitem__`. |
| `range::iter_next(rt, Gc<RangeIter>) -> PyResult<Option<Value>>` | |
| `seqiter::list_next(iterator: Gc<SeqIter>) -> Option<Value>`, `seqiter::tuple_next(iterator: Gc<SeqIter>) -> Option<Value>` | Inline allocation-free/Python-free advancement for an already-guarded exact list_iterator/tuple_iterator. List storage and length are read live; ordinary exhaustion clears the owner and stays exhausted. |
| `range::exhausted_iter(rt) -> PyResult<Value>` | A fresh exact `range_iterator` with current 0, step 1 and nothing remaining: what a trace's virtual range iterator is materialised from (ADR 0161). |
| `range::is_small_iterator(iterator: Gc<RangeIter>) -> bool` | Inline predicate: exact range_iterator, immediate current/step/remaining, and immediate current + step when nonempty. An exhausted immediate state needs no addition check. |
| `range::try_next_small(iterator: Gc<RangeIter>) -> Option<Option<Value>>` | Inline allocation-free/Python-free advancement under that predicate: `None` means a guard miss with no mutation; `Some(None)` means exhaustion (any exact range_iterator with nothing remaining, whatever its current value); `Some(Some(value))` advances and yields the current immediate integer. |
| `range::exact_iterator(value: Value) -> Option<Gc<RangeIter>>` | The exact range_iterator behind `value`, recognised by its type alone (one load and compare; no family check, since no other family has that type). |

### WP4 mappings (`dict`, `set`)

| Entry point | Semantics |
|---|---|
| `dict::Dict`, `dict::DictIter`, `set::SetIter` | Families `Dict` (compact ordered, `keys_version`), `DictIter`, `SetIter`; plus `set::Set`/`set::FrozenSet` (two structs, families `Set` and `FrozenSet`). |
| `dict::init`, `set::init` | Register `Dict`, `DictIter`, `Set`, `FrozenSet`, `SetIter`; layouts of dict views (`Instance`, 1 field) and `mappingproxy`. |
| `set` / `frozenset` intersection | Probe the larger set with keys from the smaller set (the right operand on ties). Matching keys come from the scanned operand; the result's mutable or frozen type comes from the left operand. |
| `dict::new(rt) -> PyResult<Value>` | Empty exact dict (needed by WP5 for namespaces). |
| `dict::lookup(rt, Gc<Dict>, key) -> PyResult<Option<Value>>` | §7; `None` is a miss. |
| `dict::get_str(Gc<Dict>, key: Gc<Str>) -> Option<Value>` | Exact-str key probe that never runs Python (identity, then content); WP5's MRO lookup uses it. |
| `dict::len(Gc<Dict>) -> usize` | |
| `dict::getitem(rt, Gc<Dict>, key)` | `KeyError(key)`; on a subclass, `__missing__` first. |
| `dict::missing(rt, Gc<Dict>, key)` | The absent-key half of `dict::getitem`: a subclass's `__missing__(key)`, else `KeyError(key)`. |
| `dict::setdefault(rt, Gc<Dict>, key, default)` | `dict.setdefault`: the stored value, or `default` inserted (no `__setitem__`). |
| `dict::setitem(rt, Gc<Dict>, key, v) -> PyResult<()>`, `dict::delitem(rt, Gc<Dict>, key) -> PyResult<()>` | Unhashable key → `TypeError`. |
| `dict::contains(rt, Gc<Dict>, key) -> PyResult<bool>`, `dict::iter(rt, Gc<Dict>)`, `dict::repr(rt, Gc<Dict>)` | |
| `dict::eq(rt, Gc<Dict>, Gc<Dict>) -> PyResult<bool>` | Python (§7). |
| `dict::iter_next(rt, Gc<DictIter>)`, `set::iter_next(rt, Gc<SetIter>) -> PyResult<Option<Value>>` | `RuntimeError: dictionary changed size during iteration` etc. |

### WP5 types (`typeops`, `mro`, `attrs`, `instance`, `descr`, `slots`)

| Entry point | Semantics |
|---|---|
| `typeops::init`, `instance::init`, `descr::init` | §5.3. `instance` registers `Instance`; `descr` registers `NativeFunction`, `BoundMethod`. |
| `mro::is_subtype(sub: Gc<Type>, sup: Gc<Type>) -> bool` | Walks `sub.mro`; never runs Python. |
| `mro::lookup(ty: Gc<Type>, name: Gc<Str>) -> Option<Value>` | MRO lookup of a class attribute, no Python. |
| `attrs::generic_getattr(rt, obj, name) -> PyResult<Option<Value>>` | `object.__getattribute__`: data descriptor, instance dict / fields, non-data descriptor or class value; `Ok(None)` for a plain miss (no exception). |
| `attrs::generic_setattr(rt, obj, name, Option<Value>) -> PyResult<()>` | `object.__setattr__` / `__delattr__` (`None`), CPython messages (`… and no __dict__ for setting new attributes`). |
| `typeops::type_getattr(rt, Gc<Type>, name) -> PyResult<Option<Value>>`, `typeops::type_setattr(rt, Gc<Type>, name, Option<Value>)` | `type.__getattribute__` (metaclass descriptors first) / `type.__setattr__` (immutability, version invalidation, slot refresh). |
| `typeops::call_type(rt, Gc<Type>, args, kwnames) -> PyResult<Value>` | `type.__call__`: `type(x)`, `__new__` then `__init__`. |
| `descr::NativeFunction` | Family `NativeFunction`: holds `&'static MethodDef`, owner type, bound self, and the JavaScript own-property dict (`native_js_properties` / `set_native_js_properties`; JS `length`, `name` and expandos, never seen by Python's attribute protocol). `set_native_def` swaps the definition (compiled code guards the definition word). |
| `descr::call_native(rt, Gc<NativeFunction>, args, kwnames) -> PyResult<Value>` | Receiver check, arity check with CPython's messages, then the `NativeFn`. |
| `descr::new_native_function(rt, def: &'static MethodDef, self_: Value) -> PyResult<Value>` | A `builtin_function_or_method` (for `builtins`, tests, key functions). |
| `descr::new_tuple_member(rt, owner: Gc<Type>, name: Value, index: usize, n_in_sequence: usize, doc: Value) -> PyResult<Value>` | A read-only `member_descriptor` for a struct-sequence field of `owner` (a `tuple` subclass): reads tuple item `index` when `index < n_in_sequence`, else trailing field `index - n_in_sequence` (`None` while unset); `__doc__` is `doc`; `__set__`/`__delete__` raise `AttributeError: readonly attribute`. `__slots__` members use `descr::new_member`. |
| `descr::new_native_member(rt, owner: Gc<Type>, name: Value, index: u16, access: descr::MemberAccess, doc: Value) -> PyResult<Value>` | A `member_descriptor` for trailing field `index` of the instances of a native type (CPython's `PyMemberDef` with `Py_T_OBJECT`): reads the field, `None` while unset; `MemberAccess::ReadOnly` makes set/delete raise `AttributeError: readonly attribute`, `MemberAccess::ReadWrite` allows assignment and deletion clears the field. `doc` is its `__doc__`. Install it in the type's namespace dict right after `typeops::new_static_type`. |
| `instance::getstate(rt, object: Value) -> PyResult<Value>` | CPython's `_PyObject_GetState`: `object.__getstate__()` honouring an overriding `__getstate__`; the default is `None` without state, the instance dict, or `(dict or None, {slot: value})` for set `__slots__` members (names from `cls.__slotnames__`, else `copyreg._slotnames(cls)`). Python. |
| `typeops::allocation_size(rt: &Rt, v: Value) -> usize` | Bytes of `v`'s heap allocation (content + trailing fields), `size_of::<Value>()` for immediates: what `object.__sizeof__` returns. Types owning out-of-line buffers (`list`, `dict`, `set`, `bytearray`, …) define `__sizeof__` as this plus their buffer bytes. |
| `descr::BoundMethod` with `function(&self) -> Value`, `receiver(&self) -> Value` | Family `BoundMethod` (`method`, `method-wrapper`). |

### WP6 exceptions (`exceptions`)

| Entry point | Semantics |
|---|---|
| `exceptions::init(rt)` | Registers `Exception`; layouts and methods of every `Exc` type; `consts.memory_error`. |
| `exceptions::materialize(rt, class: Gc<Type>, arg: ErrArg) -> PyResult<Value>` | §3 lazy → instance. Never fails for `MemoryError` (returns the preallocated instance). For builtin classes it builds the instance directly; for others it calls the class. |

### 9.1 Pickling support on `object` (WP5)

`object` defines `__getstate__`, `__reduce__`, `__reduce_ex__(protocol)` and `__sizeof__`
with CPython 3.14's algorithms (`Objects/typeobject.c`):

- `__reduce_ex__(protocol)`: if the class's `__reduce__` is not `object.__reduce__`, it calls
  `obj.__reduce__()`. Otherwise protocol < 2 returns `copyreg._reduce_ex(obj, protocol)` and
  protocol >= 2 returns `(copyreg.__newobj__, (cls, *args), state, listitems, dictitems)`,
  or `(copyreg.__newobj_ex__, (cls, args, kwargs), …)` when `__getnewargs_ex__` gives
  keywords. `args` come from `__getnewargs_ex__` or `__getnewargs__` (CPython's messages for
  bad results); `listitems`/`dictitems` are `iter(obj)` / `iter(obj.items())` for `list` /
  `dict` subclasses, else `None`. `__reduce__()` is `copyreg._reduce_ex(obj, 0)`.
- **`TypeError: cannot pickle 'X' object`** (X is the type's `tp_name`, e.g.
  `itertools.count`): a type that cannot be instantiated, or, when the object has no
  `__getnewargs__`/`__getnewargs_ex__` and is not a list or dict and its `__getstate__` is
  `object`'s, a variable-size type or one whose instances keep native state: anything but an
  `Instance`-family object of `object`'s basic size whose fields are exactly its `__dict__`
  and its `__slots__` members. Native types that should pickle define `__reduce__` (or
  `__getnewargs__`); ones that must not need nothing.
- `copyreg` (and `builtins.getattr` for the `__reduce__` of method descriptors, slot
  wrappers, builtin methods, method-wrappers, bound methods and member descriptors, which
  return `(getattr, (owner_or_self, name))`, or the bare name for a module-level builtin
  function) are imported through the runtime's import hook, `rt.import_module(name)`,
  which `vm` installs with `Rt::set_import_hook`.
- `NotImplemented.__reduce__()` and `Ellipsis.__reduce__()` return `'NotImplemented'` and
  `'Ellipsis'`. `getset_descriptor`, `classmethod_descriptor`, `property`, `staticmethod`,
  `classmethod` and `super` define no `__reduce__`, as in CPython.

## 10. Test framework

### 10.1 Runtime fixture: `crates/objects/tests/support/mod.rs`

Every test crate (`tests/<name>.rs`) starts with `mod support;` (directory test targets use
`#[path = "../support/mod.rs"] mod support;`).

```rust
let mut runtime = support::Runtime::new();       // bootstrapped; Deref/DerefMut to Rt
let rt = &mut *runtime;
let s = runtime.ok(string::from_str(rt, "x"));    // unwrap a PyResult, panic with the exception
runtime.expect_err(result, Exc::TypeError);       // assert the raised class, then clear it
runtime.verify_heap();                            // heap verifier now
abi::rooted(rt, n, |rt, slots| { … });            // n rooted value slots (G1)
support::text(value) -> String;                   // a str's text
support::describe_pending(rt) -> String;          // "TypeError: message"
support::Runtime::with_native_stack(bytes);       // for threads spawned with a big stack
```

- **Hook.** The fixture's call hook runs every callable except Python functions, which raise
  `SystemError` because no interpreter exists below `vm`.
- **Hash key.** It is deterministic (`hash_seed: Some(0)`).
- **Environment.** `X2_GC_STRESS=1` collects at every allocation **and** runs the heap
  verifier when each runtime drops. `X2_GC_VERIFY=1` turns on the heap's verify mode (the verifier runs around every minor collection, marking slice and remark, so a missing write barrier shows up as an unrecorded old-to-young edge) and verifies at drop. Combine it with `X2_GC_STRESS=1` for a verified collection at every allocation. Gate 2 runs
  `cargo test -p objects` twice: plain, then with `X2_GC_STRESS=1`.

`tests/runtime.rs` holds the shared layer's own tests. Each package adds its unit tests in its
own files `tests/<package>_*.rs` (e.g. `tests/mappings_reentrancy.rs`).

### 10.2 Vector runner: `crates/objects/tests/vectors/`

`cargo test -p objects --test vectors` reads `corpus/vectors/out/*.jsonl`. If the directory is
missing it fails with "run `cargo x vectors`". For each record it:

1. builds the arguments: `int` via `int::from_i64` / `int::from_str_radix`, `float` from bits,
   `str` via `string::from_str`, `bytes` via `bytes::from_bytes`, `tuple`/`list` via
   `from_slice`, `complex` via `complex::new`;
2. runs the registered operation;
3. compares the outcome with the record:
   - a success matches on its typed value: ints by decimal text and storage (V3: in-range
     results must be immediate), floats by canonical bits, containers recursively;
   - it also matches on `repr` text;
   - a failure matches on the exception class name.

It reports the first `X2_VECTORS_SHOW` (default 5) mismatches per operation with location,
arguments and both outcomes. It fails on any mismatch, any harness error, any operation without
a registration, or an operation registered twice. Filters: `X2_VECTORS_OPS=add,str.split`,
`X2_VECTORS_FILES=int_arithmetic`. Files run in parallel on 64 MiB-stack threads.

**Registering operations.** Each area owns one file, `tests/vectors/areas/<area>.rs`.
`build.rs` discovers the files, so there is no shared list. A file exports:

```rust
use crate::registry::Registry;
use crate::helpers::{call_method, call_method_kw, call_type, call_kw};   // as needed

pub fn register(registry: &mut Registry) {
    registry.add_method("str.upper", 1, "upper");                         // args[0].upper(*args[1..])
    registry.add("int_parse", 2, |rt, a| call_type(rt, BuiltinType::Int, a));
}
```

`Registry::add(name, arity, fn(&mut Rt, &[Value]) -> PyResult<Value>)` and
`Registry::add_method(name, arity, method)` are the two registration calls. The helpers are:

- `helpers::call_method(rt, receiver, "name", args)`;
- `helpers::call_method_kw(rt, receiver, "name", args, &[("key", v)])`;
- `helpers::call_type(rt, BuiltinType, args)`;
- `helpers::call_kw(rt, callable, args, &[("key", v)])`.

`areas/core.rs` (shared, already written) registers the operator and protocol operations
through §8: `add sub mul truediv floordiv mod divmod pow pow_mod lshift rshift and or xor
percent_format eq ne lt le gt ge contains getitem invert neg abs bool hash numeric_hash_equal
repr ascii str format len`. These pass once the §9 entry points they reach are correct.

## 11. Work packages

All six work packages run in parallel. Each owns the files listed; anything else goes through the
orchestrator. Until all six have landed, the crate does not compile as a whole. To build your own
work, put throwaway stand-ins for the other packages' §9 entry points in your private checkout.
Never deliver them. Do not run anything against the shared modules' behaviour beyond what this
contract states.

Every package may assume the shared layer (§2–§8) works as specified, and that every other
package's §9 entry points exist with the stated semantics. Everyone also respects:

- **the receiver contract** (§5.4: the descriptor has checked `self`);
- **the error model** (§3: no panics for Python errors, CPython's messages, misses as `None`);
- **G1–G4 and §7**, under `X2_GC_STRESS=1`.

### WP1 strings and bytes

- **Owns:** `src/string.rs` (+ `src/string/`), `src/bytes.rs`, `src/intern.rs`,
  `src/format.rs`, `tests/vectors/areas/strings.rs`, `tests/strings_*.rs`.
- **Implements:** `str`, `bytes`, `bytearray` (layouts per PLAN §2.4: hash, length in code
  points, 1/2/4-byte canonical width, ASCII bit, interned bit); every method in the vector
  tables; `%`-formatting (`__mod__`) and `str.format`; the format-spec mini-language shared with
  WP2 through `format`; SipHash-1-3; the interned table; the str/bytes iterator item access;
  `str`/`bytes` `__eq__`/`__lt__`/…, `__hash__`, `__add__`, `__mul__` (sequence semantics),
  `__contains__`, `__getitem__`, `__len__`, `__iter__`, `__repr__`, `__str__`, `__format__`,
  `__new__`.
- **Entry points:** §9 WP1.
- **Vector operations to register:** every `str.*` and `bytes.*` operation of
  `docs/contracts/vectors.md` and `str.format`, mostly via `add_method`. `str.format` is
  `a.format(*b, **dict(c))`: unpack `b` (list) and `c` (pairs) with `container::len` /
  `getitem`, then `helpers::call_kw`.
- **Assumes:** WP2 `int::from_i64`, `number::index_isize`, `int::format`/`float::format` for
  `%d`/`%f`/`{}`; WP3 `tuple`/`list` constructors, `seqiter::new`; WP4 `dict` for `str.format`
  keyword lookup and `maketrans`; WP5 `descr` for methods.
- **Unicode data:** generate tables from the oracle's `unicodedata` (Unicode 16.0) into a
  checked-in Rust file. They cover general category (`isprintable`, `repr`), decimal, digit and
  numeric values, full case mapping, title case, case folding and special casing. Do not rely
  on `char`'s tables, whose Unicode version follows the Rust toolchain.

### WP2 numbers

- **Owns:** `src/int.rs` (+ dir), `src/float.rs`, `src/complex.rs`, `src/numeric.rs`,
  `tests/vectors/areas/numbers.rs`, `tests/numbers_*.rs`.
- **Implements:** `int` (immediate ints and `BigInt`: inline `i128` with machine-word arithmetic
  (checked ops) when operands and result fit, else `num-bigint`; canonical by V3, overflow by
  V4), `bool`, `float` (repr via `ryu` plus Python's rendering rules), `complex`; every
  number dunder including reflected ones (returning `NotImplemented`); `__index__`, `__int__`,
  `__float__`, `__round__`, `__trunc__`, `__floor__`, `__ceil__`; `bit_length`; `int(x, base)`,
  `float(str)`; numeric hashing modulo `2**61-1`; exact mixed comparison; `int_max_str_digits`.
- **Bigint storage and division:** above `i128`, up to sixteen 64-bit limbs live inline.
  Comparisons read them in place. Addition, subtraction, multiplication, squaring, floor
  division and remainder operate directly on these limbs. A result whose upper bound fits
  inline is written into the new object and trimmed to its actual length, or kept in the
  `i128` form when the value fits. Inline forms are allocated with
  `Rt::alloc_unreleased`, so the sweep never calls `BigInt::release` for them. Larger
  results own a `num-bigint` value with an external digit buffer. For inline operands, `//`
  computes quotient digits directly and rounds down when the signs differ and a remainder
  is left. For larger operands it can certify a short quotient from leading limbs. `%` can
  fold bounded products modulo a word-aligned power of two minus a word. `divmod` obtains
  both signed results from one division, and returns `x` itself (or `x + y`) when
  `|x| < |y|`, as `%` does. Wide operands run x2's kernels on limb slices (ADR 0188):
  - products of two operands of at least 32 limbs: Karatsuba, Toom-3 from 160 limbs and a
    number-theoretic transform from 1200 (4800 on x86-64), in one workspace per product;
  - squares and powers;
  - division by at least 64 limbs: schoolbook, a quotient estimated from leading limbs
    when it is much shorter than the divisor, else Burnikel–Ziegler;
  - decimal text, and decimal parsing from 1216 digits, by divide and conquer.

  Smaller and linear operations stay in `num-bigint`. Powers of word-sized bases square from
  the high exponent bit so the other multiplications stay scalar.
- **Entry points:** §9 WP2.
- **Vector operations to register:** `bit_length`, `int` (`int(a)` via `call_type`), `float`,
  `int_parse` (`int(a, b)`), `round` (`round(a)` → `call_slot(Slot::Round)` or the `round`
  logic you expose), `round_ndigits` (`round(a, b)`, `None` kept distinct from omitted).
- **Assumes:** WP1 `string::from_str`, `Display for Str`, `format` mini-language parser; WP3
  `tuple::from_slice` for `divmod` and `as_integer_ratio`; WP5 descriptors.

### WP3 sequences

For an unkeyed sort of dense immediate integers, equal values are indistinguishable:
counting occurrences preserves Python's stable-sort result in either direction. The
histogram is bounded by the input's storage; sparse inputs and failed reservations use
the in-place comparison sort.

- **Owns:** `src/list.rs`, `src/tuple.rs`, `src/range.rs`, `src/slice.rs`, `src/seqiter.rs` (+
  dirs), `tests/vectors/areas/sequences.rs`, `tests/sequences_*.rs`.
- **Implements:** `list` (with stable `sort(key=, reverse=)`), `tuple`, `range`, `slice`
  (`indices`, normalisation shared with WP1 via `slice` helpers), every sequence iterator type,
  `iterator`, `callable_iterator`, `list_reverseiterator`, `reversed()` support
  (`__reversed__`).
- **Entry points:** §9 WP3. Also export
  `slice::indices(rt, Gc<Slice>, length: Value) -> PyResult<(isize, isize, isize)>` and
  `slice::adjust(start, stop, step, len) -> usize` for WP1.
- **Vector operations to register:**
  - `slice`: `a[slice(b, c, d)]`; build the slice via `call_type(rt, BuiltinType::Slice, …)`.
  - `slice_indices`: `slice(a, b, c).indices(d)`.
  - `list_assign` and `list_delete`: copy, then `container::setitem` / `delitem`.
  - `sorted_pairs`: copy, then `list.sort(key=<itemgetter 0>, reverse=b)`, with the key made
    by `descr::new_native_function`.
- **Assumes:** WP1 `string::item_at`, `bytes::item_at`; WP2 int constructors; WP5
  `descr::new_native_function`.

### WP4 mappings

- **Owns:** `src/dict.rs`, `src/set.rs` (+ dirs), `tests/mappings_*.rs`. No vector operations
  (there are none for dict/set). `areas/` gets no file.
- **Implements:** `dict` (compact ordered, 1/2/4/8-byte indices, string-only variant,
  `keys_version` bumped on every key insert/delete, `__missing__`, views, iterators with
  size-change detection, `|`), `set`/`frozenset` (open addressing, cached frozenset hash),
  `mappingproxy`.
- **Entry points:** §9 WP4.
- **Tests:** ordering, delete/reinsert, equal numeric keys `1`/`1.0`/`True`, and §7
  reentrancy. Reentrancy needs a user `__eq__` without `vm`: make a heap class through WP5's
  class creation (`typeops`), with `__eq__`/`__hash__` set to native functions
  (`descr::new_native_function`) that mutate the dict.
- **Assumes:** WP1 `string::hash`/`eq`, WP3 tuple for `items()`, WP5 descriptors and class
  creation.

### WP5 types and attributes

- **Owns:** `src/typeops.rs`, `src/mro.rs`, `src/attrs.rs`, `src/instance.rs`, `src/descr.rs`,
  `src/slots.rs` (+ dirs), `tests/types_*.rs`.
- **Implements:**
  - `object` and `type`, including their distinct `__getattribute__`/`__setattr__`/`__delattr__`
    entries.
  - C3 MRO; class creation (`type(name, bases, ns)`, `__slots__`, layout compatibility, field
    allocation, `__init_subclass__`, `__set_name__`); `__class__` assignment rules.
  - The attribute protocol (PLAN: all instance access behind `objects::attrs`).
  - Descriptors: `method_descriptor`, `classmethod_descriptor`, `wrapper_descriptor`,
    `getset_descriptor`, `member_descriptor`, `builtin_function_or_method`, `method`,
    `method-wrapper`, `classmethod`, `staticmethod`, `property`, `super`.
  - `NoneType`, `NotImplementedType`, `ellipsis`.
  - Slot filling and invalidation: on any type mutation, re-assign versions on the type and all
    subclasses and refresh their slot tables and derived flags.
  - `typeops::init` as specified in §5.3.
- **Entry points:** §9 WP5.
- **Assumes:** WP1 `str` and interning, WP3 tuples for `__mro__`/`__bases__`, WP4 dicts for
  namespaces (`dict::new`, `dict::get_str`, `dict::setitem`), WP6 nothing beyond §3.
- **Tests:** report 03 §6 list, under stress.

### WP6 exceptions

- **Owns:** `src/exceptions.rs` (+ dir), `tests/exceptions_*.rs`.
- **Implements:**
  - the `Exception` family layout: `args`, `__traceback__`, `__cause__`, `__context__`,
    `__suppress_context__`, `__notes__`, and a dict field for subclasses;
  - every builtin exception type's `__new__`/`__init__`/`__str__`/`__repr__`;
  - the specific attributes: `StopIteration.value`, `SystemExit.code`,
    `OSError` errno/strerror/filename and errno → subclass mapping, `KeyError.__str__`,
    `UnicodeError` fields and messages, `ImportError.name`/`path`, `NameError.name`,
    `AttributeError.name`/`obj`, `SyntaxError` fields, `BaseExceptionGroup`/`ExceptionGroup`
    construction, `split`, `subgroup`, `derive`;
  - `with_traceback`, `add_note`;
  - `materialize`.
- **Entry points:** §9 WP6.
- **Assumes:** WP1, WP3 (`args` tuple), WP5.

## 12. gc items this crate uses

From the `gc` crate:

- `Heap::new(HeapConfig) -> Result<Heap, HeapError>`;
- `Heap::alloc(&mut self, ObjKind, *mut OpaqueType, size) -> Result<NonNull<GcHeader>, HeapError>`;
- `Heap::register_kind(&mut self, ObjKind, KindOps { trace, size, release })`;
- `Heap::barrier(&self, NonNull<GcHeader>)`;
- `Heap::collect(&mut self)`;
- `Heap::verify(&self) -> Result<(), VerifyError>`;
- `unsafe Heap::set_root_source(&mut self, Option<NonNull<dyn RootSource>>)`;
- `Heap::note_external_alloc` / `note_external_free(&mut self, usize)`;
- `HeapConfig { reserve_bytes, budget_bytes, stress }` with `Default`;
- the traits and types `RootSource { report, sweep_weak }`, `Roots { value, values, object,
  value_stack }`, `Liveness { is_live, is_object_live }`, `Tracer { value, values, object }`,
  `SizeFn`.

## 13. Addendum (orchestrator): WP1 is split in three, and formatting has one owner

This section overrides §9 and §11 where they differ.

**Unicode data.** The workspace crate `unicode` (tables generated from and validated against CPython 3.14.6, Unicode 16.0) is a dependency of this crate. Use it for every Unicode property: `unicode::category`, `isalpha`, `isdecimal`, `isdigit`, `isnumeric`, `isalnum`, `isspace`, `isprintable`, `islower`, `isupper`, `istitle`, `is_cased`, `is_case_ignorable`, `is_linebreak`, `is_whitespace`, `decimal`, `digit`, `numeric`, `lower`, `upper`, `title`, `casefold` (each returns a `CaseMapping` with `as_slice() -> &[u32]`), `name`, `lookup`. All take a code point as `u32`. Do not generate tables and do not use `char`'s Unicode methods.

**WP1a strings** owns `src/string.rs` (+ `src/string/`), `src/intern.rs`, `tests/vectors/areas/strings.rs`, `tests/strings_*.rs`. It implements `str` and everything in §11 WP1 that is not bytes or formatting, registers every `str.*` vector operation except `str.format`, and additionally exports for the other packages:

| Entry point | Semantics |
|---|---|
| `string::from_code_points(rt, &[u32]) -> PyResult<Value>` | New exact `str` from code points (lone surrogates allowed), canonical width. |
| `string::code_point_at(Gc<Str>, index: usize) -> u32` | Code point at `index < len`. |
| `string::code_points(Gc<Str>) -> string::CodePoints` | Iterator over the code points (`Iterator<Item = u32>`, `ExactSizeIterator`); holds the `Gc<Str>`, not a borrow. |
| `string::is_ascii(Gc<Str>) -> bool`, `string::as_ascii(Gc<Str>) -> Option<&'static [u8]>` is NOT provided | Use `code_points`; no borrowed views of string storage cross package boundaries. |

`str.__mod__`, `str.format`, `str.format_map` and `str.__format__` are methods of `str` whose bodies call the WP1c functions below.

**WP1b bytes** owns `src/bytes.rs` (+ `src/bytes/`), `tests/vectors/areas/bytes.rs`, `tests/bytes_*.rs`. It implements `bytes` and `bytearray` with every method in the vector tables, registers every `bytes.*` vector operation, and provides `bytes::init`, `bytes::from_bytes`, `bytes::item_at` (§9) plus `bytes::as_vec(seq: Value) -> Option<Vec<u8>>` (a copy of the contents of a bytes or bytearray instance, `None` for anything else). `bytes.__mod__` calls `format::percent_bytes`.

**WP1c formatting** owns `src/format.rs` (+ `src/format/`), `tests/vectors/areas/format.rs`, `tests/format_*.rs`. It is the only implementation of the format-spec mini-language, `%`-formatting and `str.format` field parsing, and registers the `str.format` vector operation and any vector operation named for `format()` or `%` in `docs/contracts/vectors.md` that the `core` area does not already register:

| Entry point | Semantics |
|---|---|
| `format::format_int(rt, value: Value, spec: Gc<Str>) -> PyResult<Value>` | `format(i, spec)` for an exact int or bool; every presentation type valid for ints, including float types (`e f g %`) and `c`, `n`. |
| `format::format_float(rt, value: f64, spec: Gc<Str>) -> PyResult<Value>` | `format(f, spec)`; empty type without precision renders like `repr`. |
| `format::format_complex(rt, real: f64, imag: f64, spec: Gc<Str>) -> PyResult<Value>` | `format(c, spec)`. |
| `format::format_str(rt, s: Gc<Str>, spec: Gc<Str>) -> PyResult<Value>` | `format(s, spec)`. |
| `format::percent_str(rt, fmt: Gc<Str>, args: Value) -> PyResult<Value>` | `fmt % args` for str, with tuple, mapping and single-value forms. Python: may call `__str__`, `__repr__`, `__index__`, `__float__`, `__getitem__`. |
| `format::percent_bytes(rt, fmt: Value, args: Value) -> PyResult<Value>` | `fmt % args` for bytes and bytearray; the result has the type of `fmt`'s family. |
| `format::str_format(rt, fmt: Gc<Str>, args: &[Value], kwargs: Value) -> PyResult<Value>` | `fmt.format(*args, **kwargs)`; `kwargs` is a dict or `Value::MISSING`. Auto and manual numbering, attribute and index lookups, conversions, nested specs. Python. |
| `format::str_format_map(rt, fmt: Gc<Str>, mapping: Value) -> PyResult<Value>` | `fmt.format_map(mapping)`. |
| `format::formatter_parser_next(rt: &mut Rt, text: Gc<Str>, cursor: &mut usize) -> PyResult<Option<Value>>` | One `_string.formatter_parser` item: `(literal_text, field_name, format_spec, conversion)`, with `None` in the last three slots for literal-only items. Returns `Ok(None)` at exhaustion. Cursor is a code-point offset (initially zero), advanced on syntax errors exactly as CPython's iterator. Unknown conversions and malformed attribute/index names are yielded, not evaluated. |
| `format::formatter_field_name_first(rt: &mut Rt, text: Gc<Str>) -> PyResult<(Value, usize)>` | `_string.formatter_field_name_split`'s first key (int for decimal digits, otherwise str) and code-point offset where the rest starts. |
| `format::formatter_field_name_next(rt: &mut Rt, text: Gc<Str>, cursor: &mut usize) -> PyResult<Option<Value>>` | One remaining `(is_attribute, key)` item, accepting the cursor returned by `formatter_field_name_first`. Attribute keys are str; index keys are int for decimal digits, otherwise str. Returns `Ok(None)` at exhaustion; error advancement matches CPython, so callers must retain the updated cursor even on failure. |
| `format::format_value(rt: &mut Rt, value: Value, spec: Value, conversion: u32) -> PyResult<Value>` | F-string field: conversion 0 = none, 1 = `str`, 2 = `repr`, 3 = `ascii`, then builtin `format` dispatch. Invalid conversion codes debug-assert. `spec` accepts a str (including subclasses) or `Value::UNBOUND` for the omitted/empty spec. A valid str-subclass `__format__` result is preserved. |
| `format::build_str(rt: &mut Rt, values: &[Value]) -> PyResult<Value>` | Concatenate already-formatted str values, including subclasses, with at most one result allocation and no intermediate text buffers. Always returns an exact str; one exact-str input may be returned unchanged, one subclass input is copied. Invalid elements raise `TypeError("sequence item N: expected str instance, T found")`, as CPython `BUILD_STRING`/`str.join`. Roots the input across allocation. |
| `format::build_js_str(rt: &mut Rt, values: &[Value]) -> PyResult<Value>` | The untagged JS template equivalent. Concatenates UTF-16 units, combining a high and low surrogate across nonempty parts even if empty parts intervene. Latin-1 templates of two to eight nonempty parts copy their rooted payloads directly into the exact-width result. |

These incremental entries are also available through `format::fields`; the public iterators
and `str.format`/`str.format_map` use the same scanners and numeric-field parsing.

For one-allocation assembly, formatting may use the crate-private storage primitives
`string::allocation(rt, ty: Gc<Type>, length: usize, maximum: u32) -> PyResult<Gc<Str>>`,
`string::maximum_for(text: Gc<Str>) -> u32`, and
`string::copy_into(target: Gc<Str>, start: usize, source: Gc<Str>)`.
The target must remain unpublished until filled; `maximum`/the target width must accommodate
all copied code points. `copy_into` does not allocate or run Python. These are not public
cross-crate APIs.

**WP2 numbers** therefore implements `int::format(rt, v, spec)` and `float::format(rt, f, spec)` (§9) as one-line calls to `format::format_int` / `format::format_float`, and exports for WP1c:

| Entry point | Semantics |
|---|---|
| `int::decimal_text(Value) -> String` | Decimal digits of an exact int (with `-`), no digit limit applied. |
| `int::radix_text(Value, radix: u32) -> String` | Lower-case digits of the absolute value in radix 2, 8 or 16, no prefix, no sign. |
| `float::repr_text(f64) -> String` | The text of `repr(f)`. |

Each of WP1a, WP1b, WP1c depends on the others only through the tables in §9 and this section.

### 13.1 Decisions made during implementation (binding on all packages)

| Entry point | Owner | Semantics |
|---|---|---|
| `slice::indices(rt, s: Gc<Slice>, length: Value) -> PyResult<(isize, isize, isize)>` | sequences | Python's `slice.indices(length)`. |
| `slice::resolve(rt, s: Gc<Slice>, len: usize) -> PyResult<(isize, isize, isize, usize)>` | sequences | For subscripting a sequence of `len` items: clamped `start`, `stop`, `step` and the number of selected items. Calls `__index__` on the slice's parts (Python); `slice step cannot be zero`. |
| `slice::adjust(start: isize, stop: isize, step: isize, len: usize) -> usize` | sequences | Pure: the number of items selected by already-clamped indices. All arguments by value. |
| `slice::unpack(rt, s: Gc<Slice>) -> PyResult<(isize, isize, isize)>` | sequences | The slice's parts as machine integers with sentinels for omitted ones, after `__index__` (Python). Call this before reading the length of a mutable sequence. |
| `slice::normalize(start: isize, stop: isize, step: isize, len: usize) -> (isize, isize, isize, usize)` | sequences | Pure: clamps unpacked parts against a freshly read `len`; returns start, stop, step and the item count. |
| `tuple::item(t: Gc<Tuple>, index: usize) -> Value` | sequences | Element `index` (`index < len`, panics otherwise). Never runs Python; needs no `rt`. Used to walk `Type.mro`. |
| `tuple::as_slice(tuple: &Gc<Tuple>) -> &[Value]` | sequences | Immutable inline elements borrowed for the lifetime of the rooted tuple handle; never allocates or runs Python. Objects do not move, so the view remains valid across allocations and collection while the handle stays rooted (§6). No analogous safe `list::as_slice` exists: another handle or a callback can resize the list's buffer while a view is borrowed. |
| `tuple::new_uninitialized(rt, len: usize) -> PyResult<Gc<Tuple>>` | sequences | Construction-private exact tuple with every element initially `None`; length zero returns the canonical empty tuple. Used by marshal to register cyclic objects before loading their children. |
| `unsafe tuple::set_initial_item(rt: &Rt, tuple: Gc<Tuple>, index: usize, value: Value)` | sequences | Bounds-checked, barriered construction store. Safety: the tuple is still private to its constructor, no Python code or hashing can observe it, and no element slice/reference is live during the write. |
| `structseq::new_type(rt, spec: &StructSeqSpec) -> PyResult<Gc<Type>>` | sequences | Creates a ready, immutable, non-subclassable tuple subtype with read-only member descriptors, visible/hidden/unnamed fields, metadata, `__repr__`, `__reduce__`, `__replace__`, and the CPython sequence-plus-dict constructor. |
| `structseq::new(rt, ty: Gc<Type>, values: &[Value]) -> PyResult<Value>` | sequences | Native factory accepting `n_in_sequence..=n_fields` rooted values in field-definition order, including unnamed positions. Missing trailing fields become `None`; configured default aliases are resolved. Works even when Python construction is disabled. |
| `structseq::StructSeqField { name: Option<&'static str>, doc: Option<&'static str>, default_from: Option<usize> }` | sequences | `named(name, doc: Option<&'static str>)` defines an attribute; `unnamed()` defines a visible tuple-only position. `.with_default_from(index)` copies an earlier field whenever this field would be `None` (the `stat_result` timestamp aliases). Hidden fields must be named. |
| `structseq::StructSeqSpec { name: &'static str, module: &'static str, doc: Option<&'static str>, fields: &'static [StructSeqField], n_in_sequence: usize, constructible: bool }` | sequences | Bare type name plus module, documentation and all fields in storage order. Only the visible prefix is indexed, sliced, iterated, compared and hashed. Set `constructible: false` for `sys.flags` and `sys.version_info`; native construction and replacement still work. All currently required CPython struct-sequence types reject subclassing. |
| `list::append(rt, l: Gc<List>, item: Value) -> PyResult<()>` | sequences | `l.append(item)`. |
| `instance::Instance` | types | Public `#[repr(C)]` `HeapObject` for `ObjKind::Instance`: header and inline-value counts (inline attribute values of ordinary classes follow, §15.1), then the type-declared `Value` fields (§4.4), which start `UNBOUND`. Allocate with `rt.alloc::<Instance>(ty, size_of::<Instance>())` or `instance::new`. |
| `instance::layout(fields: u16) -> InstanceLayout` | types | Layout of an `Instance`-family builtin with `fields` fields and no dict; every such builtin sets it. |
| `instance::new(rt, ty: Gc<Type>) -> PyResult<Value>` | types | A new instance of `ty`. |
| `descr::from_method_def(rt, owner: Gc<Type>, def: &'static MethodDef) -> PyResult<Value>` | types | The value `def` installs in `owner`'s namespace (a method descriptor that binds `self`); lets tests give heap classes native dunders. |
| `bytes::len(v: Value) -> Option<usize>` | bytes | Length of a bytes or bytearray instance without running Python; `None` otherwise. |
| `dict::next_item(d: Gc<Dict>, cursor: &mut usize) -> Option<(Value, Value)>` | mappings | CPython's `PyDict_Next`: the next live `(key, value)` in insertion order at or after `*cursor`, advancing it past the entry; skips deleted entries; never hashes, compares, allocates or runs Python. Start with `cursor = 0`. Entries appended after a mutation are observed. |
| `dict::str_entry_index(dict: Gc<Dict>, key: Gc<Str>) -> Option<u32>` | mappings | Same no-Python/no-allocation string-key probe as `get_str`, returning an entry index (or `None` on a miss or an index too large for `u32`). |
| `unsafe dict::value_at(dict: Gc<Dict>, index: u32) -> Value` | mappings | Inline live-value load for both entry layouts. Safety: `index` came from `str_entry_index` on this same dict and the recorded **nonzero** `keys_version` still matches. Every deletion invalidates the version; a deleted entry is therefore never observable under this contract. |
| `unsafe dict::value_slot(dict: Gc<Dict>, index: u32) -> *const Value` | mappings | The address of that value slot, for caches that read it after the version guard. Entry storage moves or is freed only in `rebuild` and `clear`, which both assign a new `keys_version`. Read-only. |
| `unsafe dict::set_value_at(rt: &Rt, dict: Gc<Dict>, index: u32, value: Value)` | mappings | Inline barriered existing-value replacement under the same nonzero-version/live-entry safety contract as `value_at`. Preserves `keys_version`, updating the reentrancy mutation epoch if the value changes. |
| `dict::lookup_fast(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>>` | mappings | Allocation-free/Python-free probe for immediate int/bool/float, exact boxed int, or exact str. Exact boxed ints hash and compare by integer value. Outer `None` is a guard miss for an unsupported key (e.g. bytes or tuple) or a collision requiring the canonical comparison (including boxed int vs float or user equality); `Some(None)` is a proven miss, `Some(Some(value))` a hit. Does not retain table pointers. |
| `dict::delitem_if(rt: &mut Rt, mapping: Gc<Dict>, key: Value, predicate: impl FnOnce(&Rt, Value) -> bool) -> PyResult<bool>` | mappings | Conditional direct-storage deletion, including dict subclasses. Resolves the key through the normal hash/equality protocol, then tests the current value and deletes the same resolved entry without any intervening Python call. The predicate must not allocate or run Python. Returns `false` on a missing key or a false predicate; lookup errors propagate without calling the predicate. |
| `dict::new_with_type(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<Dict>>` | mappings | Allocates an empty dict with the supplied dict-subtype type, including all instance fields declared by its layout (initially `UNBOUND`). Runs no Python and bypasses `__new__`/`__init__` overrides; suitable for native subclasses such as `defaultdict`. |
| `dict::clear(rt: &mut Rt, dict: Gc<Dict>)` | mappings | Empties mapping storage directly, bypassing subclass overrides and retaining instance fields. Existing iterators observe the mutation according to CPython's size/cursor rules. |
| `dict::update_mapping(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()>` | mappings | Mapping-only `{**source}` / `DICT_UPDATE`. Exact dicts and dict subclasses retaining builtin `dict.__iter__` use cached hashes and check source size after callbacks; other sources perform exactly one `keys` attribute lookup, call it, materialize a non-list keys result before subscriptions, then subscribe once per key (an exact list result stays live). Never falls back to pairs. Any `AttributeError` from the operation becomes `TypeError("'T' object is not a mapping")`, without retaining the discarded exception as context or cause. Other errors propagate; active handled-exception chaining remains the caller's responsibility, as for other `rt.raise` paths. |
| `set::update(rt: &mut Rt, target: Gc<set::Set>, source: Value) -> PyResult<()>` | mappings | Iterable `{*source}` / `SET_UPDATE`. Adds each element, using cached hashes for exact set/frozenset/dict sources; generic sources use their iterator. A non-iterable raises `TypeError("'T' object is not iterable")`. |
| `string::cached_hash(s: Gc<Str>) -> Option<i64>` | strings | The cached hash if it has been computed. Interning always computes it, so an interned string always has one. |
| `string::encode(rt, s: Gc<Str>, encoding: Value, errors: Value) -> PyResult<Vec<u8>>` | strings | `s.encode(encoding, errors)`; either argument may be `Value::MISSING` for the default. The only encoder; `bytes(str, encoding)` calls it. |
| `bytes::decode(rt, data: &[u8], encoding: Value, errors: Value) -> PyResult<Value>` | bytes | `data.decode(encoding, errors)` giving an exact `str`; the only decoder; `str(bytes, encoding)` calls it. |

Deferred to Phase 4 for every builtin type (do not implement, leave no hook): `__class_getitem__` on builtin containers (needs `types.GenericAlias`), the buffer protocol (`__buffer__`, `__release_buffer__`, `memoryview`), pickling support (`__reduce__`, `__reduce_ex__`, `__getnewargs__`, `__getstate__`, `__setstate__`), `__sizeof__`, and a user-extensible codec registry or custom error handlers (`codecs.register*`).

## 14. Runtime services (weak references, codec registry, imports, per-type native data)

### 14.1 Weak references (`objects::weakref`)

**Storage.** Every weak reference object (`weakref.ref`, `ProxyType`, `CallableProxyType`, and
heap subclasses of `ref`) uses the `ObjKind::WeakRef` family:

```rust
#[repr(C)]
pub struct WeakRef {
    header: GcHeader,
    target: Cell<Value>,    // the referent; NOT traced; set to None by the weak sweep
    callback: ValueCell,    // traced; None when absent; moved to the callback queue at death
    pub hash: Cell<i64>,    // CPython's wr_hash: the referent's hash once computed, -1 before
}
pub const fn weakref::layout() -> InstanceLayout   // family WeakRef, basic_size = size_of::<WeakRef>(), no fields
```

`_weakref` creates its three types with `typeops::new_static_type` and `layout: weakref::layout()`.
A Python subclass of `ref` gets trailing fields (`__dict__`, `__weakref__`, `__slots__` members)
after the struct, as for any family (§4.4). `rt.alloc` sizes them from the class.

| Item | Meaning |
|---|---|
| `weakref::allocate(rt, class: Gc<Type>, target: Value, callback: Value, kind: WeakKind) -> PyResult<Gc<WeakRef>>` | Allocate a reference of `class` (layout family `WeakRef`) to `target`, with `callback` (`None` = none), and register it. Raises `TypeError: cannot create weak reference to 'X' object` unless `supports(target)`. |
| `enum WeakKind { BasicRef, BasicProxy, Other }` | List position. `BasicRef`: exact `ref`, no callback. `BasicProxy`: exact proxy type, no callback. `Other`: everything else. For the basic kinds the caller first checked `basic()` (no duplicate) and passes `None` as callback. |
| `WeakRef::target(&self) -> Option<Value>` | The referent, or `None` once it died. One field read: the hot path of `ref()` and proxy forwarding. |
| `WeakRef::callback(&self) -> Option<Value>` | `__callback__`: the callback, or `None` (none given, or the referent died; the runtime takes it when it queues the callback). |
| `WeakRef::hash: Cell<i64>` | `__hash__` cache (`-1` = not computed). |
| `weakref::basic(rt: &Rt, target, WeakKind) -> Option<Gc<WeakRef>>` | The live basic ref / basic proxy of `target`: canonical reuse in O(1). |
| `weakref::count(rt: &Rt, target) -> usize` | `getweakrefcount`, O(1). |
| `weakref::head(rt: &Rt, target) -> Option<Gc<WeakRef>>` | `__weakref__`: the first reference in CPython's order, O(1). |
| `weakref::list(rt, target) -> PyResult<Value>` | `getweakrefs`: a new list in CPython's order (basic ref, basic proxy, others newest first). |
| `weakref::supports(rt: &Rt, value) -> bool` | Weak-reference eligibility (below). |
| `weakref::stats(rt: &Rt) -> WeakStats { referents, references, queued, probes, swept }` | Table counters. `probes` counts entries examined by the lookups; `swept` counts entries visited by weak sweeps. Both are the complexity measures the tests assert on. |
| `type WeakrefCallbackHook = fn(&mut Rt, reference: Value, callback: Value)` / `rt.set_weakref_callback(hook)` | Runs one callback. `_weakref` installs a hook that calls `callback(reference)` and reports an exception as unraisable; it returns with nothing pending. Without a hook the runtime calls the callback through `call::call` and discards an exception. |
| `rt.service_weakref_callbacks()` | Runs every queued callback, oldest queued first, including ones queued meanwhile. Re-entrant calls return at once. Clears `Thread::POLL_WEAKREF`. Call with no exception pending. |

**Table.** For each referent, keyed by address (objects never move), the runtime keeps its basic
ref, its basic proxy and the other references (oldest first, iterated newest first). This is
CPython's list order, and also the order in which callbacks of one referent run. Registration
and every lookup are O(1) or O(references to that referent), never O(all references). The
table is weak: it holds no roots. The address hash is deterministic, so the order across
referents that die in the same collection does not change between runs.

**Sweep scope.** `Liveness::kind()` (`gc::CollectionKind::{Minor, Major}`) selects it. In a minor, every object that existed when the previous collection finished is live, so the sweep visits only the referents that gained a reference since then (a young list kept by the table). A major visits every entry. Both empty the young list, because every survivor is old.

**Collector interaction**, in `Rt::sweep_weak` (the embedder's `RootSource::sweep_weak`). It
runs after marking is complete and before any object is freed. `Liveness` gives final answers
and dead objects are still readable. Steps:

1. Every registered reference that is itself unmarked is dropped from the table. Its callback
   never runs (CPython: the callback of a dead weakref is not called).
2. For every unmarked referent, each surviving reference has `target` set to `None` and its
   callback moved out of the object into the callback queue (`__callback__` reads `None`).
   Callbacks queue in table order: basic ref, basic proxy, others newest first. The entry is
   removed.
3. If anything was queued, `Thread::POLL_WEAKREF` is requested on `rt.th`.

The sweep stores only immediates into live objects (no barrier needed) and never allocates.
Registering a reference with a callback reserves its queue slot, raising `MemoryError` up front
if that fails. Queued references and their callbacks are reported by `Rt::report_roots` until
`service_weakref_callbacks` runs them. A callback receives the reference, whose target is
already `None`, never the referent, so nothing is resurrected.

**When callbacks run.** At the vm's next poll, or right after `gc.collect()`:

- **vm**: in the poll service (`th.pending_poll()` handler), when
  `bits & Thread::POLL_WEAKREF != 0`, call `rt.service_weakref_callbacks()`. It clears the bit
  itself.
- **`gc.collect()`**: call `rt.collect()`, then `rt.service_weakref_callbacks()`, so callbacks of
  objects collected by it have run when it returns. CPython runs them inside `gc.collect()`;
  refcount-immediate callbacks at `del` are a PLAN non-goal.
- **Stress mode**: every allocation collects, so the queue may grow inside any allocating call.
  Queue slots are reserved, so this is safe. Callbacks still run only at polls. Under stress the
  sweep costs O(registered references) per allocation, the same as interning.

**Eligibility** (`weakref::supports`). The value's type has `TypeFlags::SUPPORTS_WEAKREF`;
`mro::has_weakref` is the same test. The flag is inherited and set:

- on `type`, `set`, `frozenset`, `function`, `builtin_function_or_method`, `method`, `code`,
  `module`, `generator`, `coroutine` and `async_generator`: CPython 3.14's nonzero
  `__weakrefoffset__` among this runtime's builtins;
- by native static types through `StaticTypeSpec::flags`: `deque`, `itertools._tee`,
  `_thread._local`, `re.Pattern`, `memoryview`, `array.array`, …;
- by class creation when a class gains a `__weakref__` slot: every class unless its
  `__slots__` omit it, and none below a variable-size builtin (`int`, `tuple`, `bytes`).

`int`, `str`, `tuple`, `list`, `dict`, `object()` and the iterators do not have it. A static
type without its own `__new__` cannot be instantiated from Python (CPython's
DISALLOW_INSTANTIATION); native code allocates its instances directly.

**`__weakref__` getter** (`attrs::weakref_get`, WP5):
`Ok(weakref::head(rt, this).map_or(Value::NONE, |r| r.value(rt)))`.

### 14.2 Codec registry fall-through (`objects::codec_registry`)

| Item | Meaning |
|---|---|
| `type TextEncodeHook = fn(&mut Rt, text: Value /*str*/, encoding: Value /*str*/, errors: Value /*str or MISSING*/) -> PyResult<Value /*exact bytes*/>` | Encode with a registered Python codec. Returning the `bytes` object avoids a copy for `str.encode`. The hook converts a `bytearray` result, rejects other types, and raises `LookupError` itself (unknown encoding; "'rot13' is not a text encoding; use codecs.encode() to handle arbitrary codecs"). |
| `type TextDecodeHook = fn(&mut Rt, data: Value /*bytes-like object*/, encoding: Value, errors: Value) -> PyResult<Value /*str*/>` | Decode with a registered codec. It takes an object, not a slice, because Python code runs and a `bytearray` buffer may move (G2). |
| `type CodecErrorHook = fn(&mut Rt, handler: &str, exc: Value /*UnicodeEncodeError/DecodeError*/) -> PyResult<(Value /*replacement*/, usize /*resume position*/)>` | Call a registered handler. The hook validates the result (`encoding error handler must return (str/bytes, int) tuple` / `decoding error handler must return (str, int) tuple`), normalises a negative position against `len(exc.object)`, raises `IndexError: position N from error handler out of bounds`, and raises `LookupError: unknown error handler name '…'`. |
| `struct CodecHooks { encode, decode, error }` / `rt.set_codec_hooks(hooks)` | `builtins` installs all three once. |
| `rt.override_error_handler(ErrorHandler)` | `codecs.register_error` calls this when the name is a built-in handler's. |
| `enum ErrorHandler { Strict, Ignore, Replace, BackslashReplace, XmlCharRefReplace, NameReplace, SurrogateEscape, SurrogatePass }` | `from_name(&str)`, `name()`, `ALL`. |
| `enum CodecFamily { Utf8, Ascii, Latin1, Utf16, Utf32, Charmap, UnicodeEscape, RawUnicodeEscape }`, `enum Direction { Encode, Decode }` | Codec identity for routing; `utf-8-sig` is `Utf8`, `cp1252` is `Charmap`. |
| `rt.error_route(family, direction, name: &str) -> ErrorRoute { Native(ErrorHandler), Registry, Unknown }` | Call only when an error occurs. A built-in name stays `Native` unless Python re-registered it **and** CPython itself consults the registry for that codec, direction and handler (`codec_registry::handled_natively`, measured on 3.14.6). Unknown names go to `Registry` when hooks exist, else `Unknown`. |
| `rt.call_error_handler(name, exc) -> PyResult<(Value, usize)>` | The `Registry` route. |
| `type CodecLookupHook = fn(&mut Rt, encoding: Value) -> PyResult<Value>` / `rt.set_codec_lookup_hook(hook)` / `rt.lookup_codec(encoding) -> PyResult<Value>` | `codecs.lookup`: the `CodecInfo`. An unknown name raises `LookupError: unknown encoding: …`, also without a hook; exceptions a search function raises propagate unchanged. |
| `rt.encode_via_registry(text, encoding, errors) -> Option<PyResult<Value>>`, `rt.decode_via_registry(data, encoding, errors) -> Option<PyResult<Value>>` | Unknown encoding names. `None` means no hooks: keep `LookupError: unknown encoding: …`. |

Success paths never consult any of this. The fixed codecs keep precedence over the Python
registry, as in CPython.

**Call sites for the strings owner (`string/codecs.rs`):**

1. **Unknown encoding.** `encoding()` raises `LookupError` for names it does not know. Instead,
   in `encode`: `match rt.encode_via_registry(text.value(rt), encoding_value, errors_value) {
   Some(result) => return Ok(bytes::as_vec(result?).expect("the hook returns bytes")), None =>
   raise today's LookupError }`. `encode_method` may return the hook's `bytes` directly instead
   of copying.
2. **Error handlers.** Where `policy(&error_name)` is consulted at an error, compute
   `rt.error_route(family, Direction::Encode, &error_name)`. On `Native(h)`, keep the existing
   code for `h`. On `Unknown`, keep today's LookupError.
3. **The `Registry` route.** Build the `UnicodeEncodeError` with the same five arguments
   `encode_error` builds, as an instance:
   `exceptions::materialize(rt, rt.ty(BuiltinType::UnicodeEncodeError), ErrArg::Args(tuple))`.
   Then call `let (replacement, next) = rt.call_error_handler(&error_name, exc)?;`. A `bytes`
   replacement is appended raw. A `str` replacement is encoded strictly by the same codec; an
   unencodable character raises the original `UnicodeEncodeError` for the failing range
   (CPython). Continue at `next`.

**Call sites for the bytes owner (`bytes/codecs.rs`):**

1. **Unknown encoding.** In `decode_data`, where `codec()` would raise for an unknown name:
   `let object = from_bytes(rt, data)?;` (copy first: `data` may point into a `bytearray`),
   then `match rt.decode_via_registry(object, encoding_value, errors_value) { Some(r) => return
   r, None => today's LookupError }`. `decode_data` needs the original `encoding` / `errors`
   values: keep them, with `MISSING` for omitted.
2. **Error handlers.** In `Decoder::error`, route first:
   `rt.error_route(family, Direction::Decode, self.errors)`. On `Native(h)`, run the existing
   arm for `h`. On `Unknown`, the existing LookupError arm. On `Registry`, build the
   `UnicodeDecodeError` instance (encoding, a `bytes` copy of `data`, start, end, reason; via
   `exceptions::materialize`), call `rt.call_error_handler(self.errors, exc)?`, push the
   replacement's code points (a `str`, checked by the hook), and return `Ok(next)`. The
   escape decoders resume on the bytes in `exc.object` after the callback; a negative
   position is relative to the new source. A complete escape decode reports the original
   input length consumed. An incomplete escape in an incremental decode stops at its start.

### 14.3 Imports from runtime code

| Item | Meaning |
|---|---|
| `type ImportHook = fn(&mut Rt, name: Value /*interned str*/) -> PyResult<Value /*module*/>` | `import name` with an absolute dotted name. |
| `rt.set_import_hook(hook)` | `vm` installs it after bootstrap. |
| `rt.import_module(name: &'static str) -> PyResult<Value>` | Interns `name` and calls the hook. Without a hook it raises `ModuleNotFoundError: No module named '<name>'`. Used by `object.__reduce_ex__` (`copyreg`). |
| `type GeneratorNextHook = fn(&mut Rt, generator: Value) -> PyResult<Option<Value>>` | CPython's `gen_iternext`: `Ok(Some(item))` on a yield, `Ok(None)` on a return of `None` (no exception created), `Err` with `StopIteration(value)` pending on a return of another value, or the raised error. |
| `rt.set_generator_next_hook(hook)` | `vm` installs it; `container::next` calls it for `ObjKind::Generator` iterators instead of the `__next__` slot. |

### 14.3a Unraisable exceptions

| Item | Meaning |
|---|---|
| `type UnraisableHook = fn(&mut Rt, exception: Value, object: Value, message: &str)` | `sys.unraisablehook`. `exception` is an instance; `object` is `Value::NONE` when there is none; an empty `message` means no message. The vm installs it. |
| `rt.set_unraisable_hook(hook)` | Install it. |
| `rt.report_unraisable(exception, object, message: &str)` | CPython's `PyErr_FormatUnraisable`. Call with no exception pending; none is pending on return. Without a hook, or when the hook raises, the exception is discarded. |
| `rt.report_pending_unraisable(object, message: &str)` | Takes the pending exception (materialising a lazy one) and reports it. Does nothing if none is pending. This is the usual form for sites that have just failed. |

Users: `__release_buffer__` failures (`Exception ignored in __release_buffer__ of <class>`),
and weak-reference callbacks run without a callback hook (`Exception ignored while calling
weakref callback <repr>`, no object).

### 14.3b Warnings (`objects::warnings`)

| Item | Meaning |
|---|---|
| `type WarningHook = fn(&mut Rt, category: Value /*Warning subclass type*/, message: &str, stacklevel: usize) -> PyResult<()>` | Forwards to `warnings.warn`; stack level 1 is the Python frame that triggered the operation. Returns `Err` with the exception pending when the filters turn the warning into an error, `Ok` with nothing pending otherwise. `builtins` installs it. |
| `rt.set_warning_hook(hook)` | Install it. |
| `rt.warn(category: Exc, message: &str, stacklevel: usize) -> PyResult<()>`, `rt.warn_class(category: Gc<Type>, …)` | Issue a warning. Without a hook it does nothing and returns `Ok`. May run Python code (G2: re-derive buffers afterwards). Propagate with `?`. |
| `rt.set_bytes_warning(level: u8)`, `rt.bytes_warning() -> u8` | `sys.flags.bytes_warning`: 0, 1 (`-b`) or 2 (`-bb`). The runtime issues `BytesWarning` when it is nonzero; `-bb` makes them errors through the filters `builtins` installs. |

Warnings issued from this crate (CPython 3.14.6 text, stack level 1). Each helper in
`objects::warnings` checks its own condition, so the call site is one line:

| Warning | Where | Helper |
|---|---|---|
| `DeprecationWarning: Bitwise inversion '~' on bool is deprecated …` | `numeric::unary` (operator, `operator.invert`, `bool.__invert__`) | `bool_invert` |
| `DeprecationWarning: __index__ returned non-int (type X).  The ability to return an instance of a strict subclass of int is deprecated, …` (also `__int__`) | `number::index`, `number::to_int` | `int_subclass_result` |
| `DeprecationWarning: T.__float__ returned non-float (type X).  …` | `number::to_float`, `number::as_f64` | `float_subclass_result` |
| `DeprecationWarning: __complex__ returned non-complex (type X).  …` | `complex` conversion | `complex_subclass_result` |
| `DeprecationWarning: complex() argument 'real'/'imag' must be a real number, not X` | `complex(a, b)` / keyword form with a complex argument | `complex_argument` |
| `BytesWarning: str() on a bytes instance` / `… bytearray instance` | `bytes.__str__`, `bytearray.__str__` (`str()`, `%s`, `format`, f-strings) | `bytes_str` |
| `BytesWarning: Comparison between bytes and string` / `… bytes and int` / `… bytearray and string` | `==` / `!=` of bytes / bytearray (either operand order) | `bytes_comparison` |
| `DeprecationWarning: "\q" is an invalid escape sequence. Such sequences will not work in the future. ` / `"\400" is an invalid octal escape sequence. …` | `unicode_escape` decoding, first invalid escape only, after success | `invalid_escape` |

Not warnings in 3.14 (verified on the oracle): `bool(NotImplemented)` is a `TypeError`
(`number::truthy`); `int()` no longer consults `__trunc__`; `__hash__`, `__len__` and `__bool__`
results issue no deprecation; `'%d' % 1.5` is silent.

### 14.4 Per-type native data and buffer operations on `Type`

| Field | Meaning |
|---|---|
| `Type::native_data: ValueCell` | Hidden, traced, per-type metadata, `UNBOUND` until set, never inherited. One slot: store a tuple, dict or native object holding everything. Owner: the native family that created or manages the type. `structseq` stores its field names and constructor flags; `_abc` its registry and caches (CPython's `_abc_impl`); native enum-like types their tables. A user recognises its own types (metaclass, builtin identity or its own type registry) before interpreting the value. |
| `Type::buffer: Cell<Option<&'static BufferOps>>`, `pub type BufferOps = dyn Any + Sync` | Buffer-protocol operations of instances, set by `objects::buffer` on the types it implements. The table type `buffer::BufferProcs` lives in that module; it stores `Some(&PROCS)` and reads with `(ops as &dyn Any).downcast_ref::<BufferProcs>()`. |
| `Type::buffer_ops(&self) -> Option<&'static BufferOps>` | The type's own table, else the nearest solid base's. A subclass of `bytes` therefore exports the `bytes` buffer without copying the pointer at class creation. |

`BufferProcs::new(get)` registers the ordinary pinned-export provider. The optional
`with_counted_contiguous` hook serves exact static native types with a writable, contiguous
one-dimensional buffer, currently `array.array`. It describes the layout without allocating,
pinning, collecting, or running Python. The consumer roots the owner, raises its counter before
any operation that could invalidate the description, and lowers it once before unrooting.
Backing storage and the read-only shape metadata remain stable while the counter is raised.
Subclasses use the ordinary dispatch, which respects Python `__buffer__` overrides.

`pub mod structseq;` and `pub mod buffer;` are declared in `lib.rs` when those files land. They
use only the fields above.

### 14.5 Native payloads and buffers

`native::alloc<T: NativeObject>(rt, ty: Gc<Type>, value: T) -> PyResult<Value>` stores an
aligned `T` inline in the shared `ObjKind::Native` family. `native::get<T>(&Value) -> Option<&T>`
checks both the storage family and Rust payload type, borrowing the caller's rooted value.
`native::layout(fields)` supports trailing slots and dictionaries on Python subclasses.
The per-payload operations table holds the content size and alignment. The object stores only
its GC header, operations pointer and current external-byte charge; ordinarily aligned payloads
follow directly. For a more strictly aligned payload the reserved content includes alignment
slack, so the trailing fields start at the same offset for every instance of that payload type.
The unsafe `NativeObject` trait traces all payload GC edges and permits destruction of only
owned Rust/native resources: no Python, allocation, or dereferencing another GC object during
sweep. Constructor rooting includes edges stored inside Rust containers; it allocates nothing
for up to 8 edges (a per-thread tracer and a stack buffer).

A payload with `const WEAK_KEYS: bool = true` is a weak-key (ephemeron) table, such as a
JavaScript `WeakMap`. Its `trace` leaves the entries out, and the collector settles them
through `trace_live_entries` (report each value whose key is live and whose value is not yet
live) and `sweep_dead_entries` (drop each entry whose key died, before the key's slot is
freed). See [gc.md "Ephemeron tables"](gc.md#ephemeron-tables-weak-keys). Every store of an
entry runs the owner's barrier, like any other edge.

`native::sync_external<T: NativeObject>(rt: &mut Rt, owner: &Value) -> bool` re-reads the
payload's `external_bytes()`, charges growth with `Heap::note_external_alloc`, removes
shrinkage with `note_external_free`, and records the new total for eventual destruction.
It returns false for a wrong/uninitialized payload type, without raising. The query and sync
must not allocate, collect, or run Python. Authors must call it after every owned-memory
change, including partial changes on error-return paths, after releasing interior-mutability
guards and before another operation can allocate. Growth affects the next allocation's byte
budget, never collects immediately; shrinkage reduces live external bytes but does not undo
allocation pressure already recorded since the last collection.

Memoryview's reported format/shape/stride/Python-record buffer capacities are fixed before
native allocation: cast and slicing create new payloads, and release retains metadata
capacity. Its reported size therefore needs no post-allocation synchronization.

**Payload identity and layout compatibility (WP5).** Native types of equal field count share
`native::layout(n)` but may carry different payload types. `typeops`/`mro` identify a
native type's payload by the native `__new__` its most derived static type holds (its own or
inherited): `native::alloc::<T>` is called only by the `__new__` written for `T`, so a static
native type that defines its own `__new__` is its own solid base, and one that inherits
`__new__` shares its base's payload. Different payloads therefore count as different layouts,
as distinct C structs do in CPython: multiple inheritance raises `multiple bases have
instance lay-out conflict`, `__class__` and `__bases__` assignment raise `… object layout
differs from …`, and calling another payload's `__new__` for a subclass raises
`X.__new__(Y) is not safe, use Y.__new__()`. Rule for native type authors: every static
native type whose payload differs from its base's defines its own `__new__` (`MethodKind::New`),
and only types sharing the base's payload inherit it.

The common native buffer entry points are:

- `buffer::get(rt, value, BufferFlags) -> PyResult<BufferView<'_>>`: a guard exclusively
  borrowing the runtime, with a stable boxed root registration and an export lease.
  `as_slice` lends C-contiguous bytes; `as_mut_slice` lends writable C-contiguous bytes.
  Neither borrow can outlive the guard. Metadata includes format, itemsize, shape and strides.
- `buffer::to_vec(rt, value) -> PyResult<Vec<u8>>`: copies logical C-order bytes, gathering
  strides when necessary.
- `buffer::with_bytes(rt, value, body: impl FnOnce(&[u8]) -> R) -> PyResult<R>`: lends a
  contiguous span (or gathers strides) for a native callback that cannot run Python.
- `buffer::with_bytes_rt(rt, value, body: impl FnOnce(&mut Rt, &[u8]) -> PyResult<R>)`:
  Python-capable variant; mutable backing storage is snapshotted to avoid aliased Rust slices.
- `buffer::with_contiguous_export(rt, value, body)` acquires `PyBUF_SIMPLE`, pins the
  C-contiguous span for `body(&mut Rt, *const [u8])`, and releases it on success or error.
  The address is stable, not the contents. A consumer must finish any Rust borrow before
  reentering Python. `ctypes.from_buffer_copy` uses this to pin before converting the
  offset, audit the real export address/length/offset, then copy only the requested record.
- `buffer::ExportCounter::held(rt)` checks activity, collecting the young generation and
  then doing a full collection only while acquisitions remain. `unsafe held_from_frame(rt,
  from_frame)` is the same check for a body its dispatch certified as called directly from a
  bytecode call window (`NativeFn::{NoArgs,OneArg,Positional}WithFrameOrigin`): both
  collections then scan the native stack only from the innermost untraced driver floor
  (`Rt::call_window_floor`) up, so obsolete words below it do not keep views alive. The
  caller must hold nothing but its rooted receiver and arguments (and Rust data) there.
- `buffer::memoryview(rt, exporter) -> PyResult<Value>` implements `memoryview(exporter)`.
  `buffer::memoryview_with_flags(rt, exporter, flags)` creates a view from exactly one
  acquisition with the consumer's precise flags; it does not reacquire with `FULL_RO`.
  `buffer::anonymous_memoryview(rt, exporter)` retains the same hidden strong reference and
  lease while exposing `obj = None`; derived views preserve this anonymity.
- `buffer::half_to_f64(u16) -> f64`, `buffer::f64_to_half(f64) -> Option<u16>` share the
  native scalar codec's binary16 conversion (round-half-even; finite overflow is `None`).
  `buffer::unpack_native_element(rt, code: u8, data: &[u8]) -> PyResult<Value>` decodes one
  native memoryview-format element, raising `SystemError` for an unsupported code or wrong
  byte count. `_struct` retains its own packing error messages.

**Lock lifetime in a tracing runtime.** An exported bytearray or array cannot change size:
`BufferError: Existing exports of data: object cannot be re-sized` for bytearray,
`BufferError: cannot resize an array that is exporting buffers` for array. Equal-size writes remain
allowed. `memoryview.release()` and context-manager exit drop their own lease immediately;
live slices, casts and other derived views keep their own shared lease. A view with outstanding
native exports cannot be released (`BufferError: memoryview has N exported buffers`).
Native guards and operation-local export descriptors always release before returning.

Regex scanners retain one export for the scanner's lifetime. A match retains the original
subject and byte offsets, not a private snapshot. Extracting a participating group from a
buffer reacquires the source and copies the captured range. In-place writes are visible
through a readonly alias; no Rust slice of mutable storage spans a callback or GIL handoff.

Unlike CPython's reference-counted temporaries, an unreachable memoryview can keep its exporter
locked until collection. This is an accepted tracing-GC deviation: use explicit `release()` or
a context manager when prompt unlock is required. Explicit release first collects when the
underlying lease is shared or native exports exist, reclaiming unreachable derived temporaries
without invalidating reachable views; the sole-lease common case remains O(1). This collection
is entered only from the explicit Python/native operation, never from tracing or a native
payload/lease destructor, so it cannot recursively collect during sweep.

### 14.6 Declared native sequence slots and abstract sequence operations

`MethodDef::as_sequence_slot()` marks native `__add__`, `__mul__`, `__rmul__`, `__iadd__`
and `__imul__` descriptors as the wrappers for CPython's `sq_concat`, `sq_repeat` and
in-place sequence slots. `MethodDef::sequence_slot` defaults to false. This is independent of
the pattern-matching `TypeFlags::SEQUENCE` bit. Builtin and static native sequence types mark
their wrappers; subclasses inherit the descriptor and declaration. A descriptor aliased into
an unrelated class is not a sequence declaration.

`number::binary_op` skips these wrappers during the number-protocol stage, then performs the
sequence fallback with its operator-specific count conversion. A Python override of either
`__mul__` or `__rmul__` activates the inherited counterpart in the numeric stage; an override
of `__radd__` similarly activates an inherited `__add__`. Calling a dunder directly retains
the dunder's own validation and errors.

Native abstract-sequence callers use:

- `number::has_sequence_concat(ty: Gc<Type>) -> bool`;
- `number::sequence_concat(rt, a, b) -> PyResult<Value>`;
- `number::sequence_inplace_concat(rt, a, b) -> PyResult<Value>`;
- `number::sequence_repeat(rt, value, count: isize) -> PyResult<Value>`;
- `number::sequence_inplace_repeat(rt, value, count: isize) -> PyResult<Value>`.

These correspond to `PySequence_Concat`, `PySequence_InPlaceConcat`, `PySequence_Repeat`
and `PySequence_InPlaceRepeat`. A concrete declared sequence wrapper wins; otherwise numeric
fallback requires a sequence source (both operands for concat). User exceptions propagate
unchanged; a final `NotImplemented` becomes `'T' object can't be concatenated` or
`'T' object can't be repeated`. Repeat counts are already index-converted, as in the C API.

### 14.7 Python exporters (PEP 688)

Buffer acquisition also performs special MRO lookup of `__buffer__(self, flags)`. Its result
must be a `memoryview` (`TypeError: __buffer__ returned non-memoryview object`). A Python
override on a native exporter subclass wins; explicitly calling the native type's
`__buffer__` still exports its native storage. Native exporter namespaces expose
`OneArg(buffer::dunder_buffer)`, plus `OneArg(buffer::dunder_release_buffer)` where appropriate
(`bytes` has only `__buffer__`; `bytearray` and `memoryview` have both).

`memoryview(python_exporter).obj` is a private native `_buffer_wrapper`, as in CPython, not the
exporter or the returned view. It keeps both alive. Slices, casts and cloned views share one
Python release group. On the last explicit release, context-manager exit, or native guard
drop, the wrapper ends its acquisition of the returned view before calling a Python
`__release_buffer__(exporter, returned_view)` override. It does not call an inherited native
`__release_buffer__` descriptor; the returned view retains its own acquisition. An explicit
call to the native descriptor still validates that the view belongs to that exporter before
releasing it. Callback exceptions are unraisable (with `object=None`) and never replace an
already pending exception.

**Phase 7 finalizer limitation:** there is currently no GC finalizer queue for Python calls.
A memoryview that is merely collected drops its native lease but does **not** call the
Python-level `__release_buffer__` in this phase. This is intentionally deferred with
`__del__` to Phase 7, rather than running Python during sweep or introducing a buffer-specific
queue. Explicit release/with/native-scoped exports perform the callback synchronously today.

A `SIMPLE` (or `WRITABLE` without `ND`) acquisition flattens a multidimensional source into a
one-dimensional export. Consumers must inspect the acquired `BufferView` metadata, not the
source memoryview's `ndim`. The export's native itemsize and byte length still describe the
acquired span. `memoryview_with_flags` is the entry for retaining that exact acquisition
across conversion callbacks or an `iter_unpack` lifetime.

## 15. Instance attributes, attribute caches and the method cache (Phase 6/8, WP5)

Owner: types (WP5). This section is the contract the interpreter's inline caches
(`docs/contracts/caches.md`) code against. Everything here is in `crates/objects`.

### 15.1 Instance layout: per-class shared keys, inline values

**Choice: CPython-style split keys, not hidden-class shapes.** Each class owns one append-only
*shared keys* table (a dict from interned attribute name to index, in first-insertion order, so
finding a name's index is one hash probe); every instance of the class stores its attribute
values inline, value `i` belonging to shared key `i`.

Why, with numbers:

- **Guard cost.** A cache for `obj.attr` must prove "no data descriptor / no custom
  `__getattribute__` on the class" anyway, which is `Type.version` (§15.4). With split keys the
  key index is fixed for the class (keys are append-only), so the same version guard also
  proves the index: **one guard (`type(obj).version == v`) + one bounds-checked indexed load**.
  Hidden classes need a second guard on a per-object shape pointer (8 more bytes per object)
  and a transition tree per class.
- **Bytes per instance** (64-bit, 4 attributes, `__init__` sets them): CPython 3.14.6 uses
  112 bytes (tracemalloc over 10 000 instances: GC head 16, pre-header 16, object 16, inline
  values with header). x2: GC header 16 + inline header 8 (capacity, live length) + 4 values
  32 + `__dict__` field 8 = **64 bytes**, no separate dict object. Today (a real dict per
  instance) it is ≈ 250 bytes.
- **Order.** Instance `__dict__` order must equal insertion order. Instances that assign in
  the class's key order (the overwhelmingly common `__init__` pattern) stay inline; an instance
  that diverges falls back to a real dict (below), so no per-instance order bytes are needed.

**Storage.** `instance::Instance` is just the header (16 bytes); its counts live in the
header's type-local `aux` word (bits 0–7 `capacity`, 8–15 `used`, 16–23 `limit`; objects other
packages allocate keep `aux == 0`). The header is followed by `capacity` inline value slots,
then the type-declared fields (§4.4) at `fields_offset(content size)`. A 4-attribute instance
is 16 + 32 + 8 (`__dict__` field) = 56 bytes (64-byte size class), a 3-attribute one 48;
CPython 3.14 uses about 104 and 96. `capacity` is fixed at allocation; `limit` is the number of
inline slots attributes may use (`capacity`, or 0 once the instance's dict is materialised);
`used` is one more than the highest set slot. Slots below `used` hold a value or `UNBOUND`;
slots at or above `used` are uninitialised (no pre-fill at allocation) and are never read or
traced: appending at index `i >= used` writes `UNBOUND` into `[used, i)`, the value at `i`, and
sets `used = i + 1`. Objects allocated by other packages through
`rt.alloc::<Instance>(ty, size_of::<Instance>())` have capacity 0 and behave exactly as before
(`HeapObject::size` is `size_of::<Instance>() + 8 * capacity`, so fields stay addressable).

**Which instances get inline values.** Instances of classes created by `class`/`type()`
whose storage family is `Instance` and that have a `__dict__` (not `__slots__`-only, not
subclasses of `int`/`list`/… or native types). The class's inline capacity `K`
(`instance::capacity`) is decided by its first allocation (or the first trace that allocates
one) and fixed from then on: the number of distinct names in the `__static_attributes__` (the
compiler emits it, as CPython 3.13+ does) and the `__dataclass_fields__` keys of the class and
its heap-type bases, or 4 when there are none, capped at 30. Deciding at the first allocation
rather than at class creation sees what class decorators added: a `@dataclass` stores its
fields from a generated `__init__` that no class body holds, so its `__static_attributes__`
name none of them. `Type::inline_capacity()` is `None` until then; nothing reads `K` without
deciding it except inline allocation in compiled code, which follows a recorded allocation. The
shared keys list starts empty and grows up to `K` names as instances assign attributes.
`object.__new__` allocates with capacity `K`.

JavaScript classes reserve two additional slots per declared instance field whose computed
name is not statically known (a symbol needs both key and value), and per distinct
module-level key of a computed `this[key] = …` write in an instance method (`this[kType]`,
`this[ns.kState]`; at most four per class; a parameter or local key reserves nothing),
within a 64-slot total across the hierarchy. With no statically named fields the reservation is at least 20 slots.
Computed keys still take their actual insertion order; exhausting the slots materialises the
dictionary.

An ordinary JS property read can use a live inline field without a bytecode cache, including
reads from native code. This requires generic `__getattribute__`, an unchanged prototype chain
(no reparenting), and no class member of that name. A materialised instance uses normal lookup.
The interpreter remembers the last such slot for repeated reads. A hit requires the same name
identity, collection epoch, and receiver type version, and reads the current instance's live
slot, not a saved value. String wrappers do not populate the cache: a virtual index can be
present on one instance and absent on another.

**Writes** (`attrs::generic_setattr`, no data descriptor): the name's index `i` in the
shared keys (appending it when absent and fewer than `K` keys exist):
- slot `i` set: overwrite in place;
- `i >= used` and `i < limit`: append (insertion order = key order holds);
- otherwise (out-of-order insert, keys full, non-`str` name): **materialise**.

A per-class 64-bit filter (`Type::shared_key_bloom`, bit `hash % 64` of each key) rejects most
names that are not shared keys without the dict probe.

**Deletes:** clearing slot `i` in place when no later slot is set; otherwise materialise, then
delete from the dict.

**Materialisation** (the fallback to a real dict): a new exact dict receives the set inline
values in key order, is stored in the `__dict__` field, the inline slots are cleared and
`live` becomes 0. It is permanent for that instance. It happens on `obj.__dict__`/`vars(obj)`
(the returned dict is then the real, coherent storage), on divergence as above, on
`__class__` assignment (before the type pointer changes: the new class has other keys), and
when `__getstate__`/pickling/`copy` reads the state. Observable behaviour is unchanged:
`__dict__` identity is stable once taken, ordering is insertion order, `sys.getsizeof`
reports the real allocation, weak references and GC tracing cover inline slots.

**`__slots__` classes** keep their fixed member fields (`member_descriptor`, §9) and get no
inline values unless `__dict__` is among the slots.

**Shadowing invariant.** When a name is appended to a class's shared keys and an MRO lookup on
that class finds a class attribute of that name, the class's version is re-assigned (§15.4).
So a cache that recorded "the class attribute `m`, and `m` is not a shared key" stays valid
until the version changes.

### 15.2 Guards a cache checks

All guards start with `type(obj).version == record.type_version` (one load of the header's
type, one load of `version`, one compare; versions are globally unique, 0 is never recorded).

| Hit kind | Recorded at warm-up | Hit check after the version guard |
|---|---|---|
| Inline instance value | `index` | `instance::inline_value(obj, index)` is `Some(v)` (index `< live` and slot set) |
| Instance dict entry (non-inline instance, or materialised) | `keys_version` + `index` | `attrs::dict_value(rt, obj, type_version, keys_version, index)` is `Some(v)` (both guards inside); stores: `attrs::set_dict_value(rt, obj, (type_version, keys_version), index, v)` |
| `__slots__` / native member field | `field` | `instance::field(obj, field)` not `UNBOUND` |
| Method (`LOAD_METHOD`) / plain class value | `value` + `ShadowCheck` | `ShadowCheck::None`: nothing; `ShadowCheck::NoDict { field }`: `instance::field(obj, field)` is `UNBOUND` (no materialised dict; inline values cannot hold the name by the shadowing invariant) |
| Property / user data descriptor | `getter` or `descriptor`, plus `descriptor_type_version` for user descriptor classes | `type(descriptor).version == descriptor_type_version` (user classes only), then call |
| Attribute of a class (`C.x`) | `class_version` + `value` | `C` itself is the receiver: `class.version == class_version` (checks the class and, by propagation, its bases), metatype version via the type guard |
| Module attribute | not covered here: module dicts guard with `dict` `keys_version` (vm/dict) | |

### 15.3 Specialisation API (cache miss path)

```rust
// crates/objects/src/attrs.rs
pub fn probe_load(rt: &mut Rt, obj: Value, name: Value) -> PyResult<LoadPlan>;
pub fn probe_store(rt: &mut Rt, obj: Value, name: Value) -> PyResult<StorePlan>;
pub fn probe_method(rt: &mut Rt, obj: Value, name: Value) -> PyResult<MethodPlan>;
```

Each runs no Python code, allocates nothing visible, never raises for a missing attribute,
and returns plain data (no borrows). `probe_store` on an inline instance gives a name the class
has not stored yet its shared key at once (the store that follows would append it there
anyway), so the `__init__` stores of a fresh class are cacheable from their first execution. `name` is an interned `str`. The caller still performs the
real operation through the generic path on this first execution.

```rust
pub enum LoadPlan {
    InlineValue { type_version: u32, index: u32 },
    Field { type_version: u32, field: u32 },
    DictValue { type_version: u32, keys_version: u32, index: u32 },
    ClassValue { type_version: u32, value: Value, shadow: ShadowCheck },
    Method { type_version: u32, function: Value, shadow: ShadowCheck }, // obj.m → bound method
    Property { type_version: u32, getter: Value },
    Descriptor { type_version: u32, descriptor: Value, descriptor_type_version: u32 },
    TypeAttribute { type_version: u32, class_version: u32, value: Value }, // obj is a class
    Generic,                                                          // do not specialise
}
pub enum StorePlan {
    InlineValue { type_version: u32, index: u32 },   // overwrite a set slot or append (`set_inline_value`)
    Field { type_version: u32, field: u32 },
    DictValue { type_version: u32, keys_version: u32, index: u32 }, // overwrite only
    Property { type_version: u32, setter: Value },                 // setter(obj, value)
    Generic,
}
pub enum MethodPlan {
    Method { type_version: u32, function: Value, shadow: ShadowCheck }, // call function(obj, …)
    Generic,
}
pub enum ShadowCheck { None, NoDict { field: u32 } }
```

`Method.function` is a value whose type has `METHOD_DESCRIPTOR` (Python function, method
descriptor, slot wrapper). Values in plans are kept alive by the class (version-guarded).

Hit accessors (`crates/objects/src/instance.rs`, all `#[inline]`, no Python, no allocation):

```rust
pub fn inline_value(obj: Value, index: u32) -> Option<Value>;
pub fn set_inline_value(rt: &Rt, obj: Value, index: u32, value: Value) -> bool; // overwrite or append
// After a passed type-version guard proves the Instance family (unsafe, no family check):
pub unsafe fn inline_value_unchecked(obj: Value, index: u32) -> Option<Value>;
pub unsafe fn set_inline_value_unchecked(rt: &Rt, obj: Value, index: u32, value: Value) -> bool;
pub unsafe fn field_unchecked(obj: Value, field: u32) -> Value; // Instance-family types only
pub unsafe fn set_field_unchecked(rt: &Rt, obj: Value, field: u32, value: Value);
pub fn field(rt: &Rt, obj: Value, field: u32) -> Value;                        // UNBOUND if unset
pub fn set_field(rt: &Rt, obj: Value, field: u32, value: Value);
```

They are safe on any value (they return `None`/`false`/`UNBOUND` for objects without such
storage); the version guard is what makes a hit mean "this attribute".

`attrs::method_hit(rt: &Rt, obj, type_version, shadow: ShadowCheck) -> bool` is the complete
hit check of a `Method`/`ClassValue` record (version guard plus shadow check).
`typeops::uses_default_type_call(rt, ty) -> bool` tells a call cache that calling the class
`ty` is `type.__call__` (so `typeops::call_type` may be called directly).

Other entry points: `attrs::instance_dict(rt, obj)` materialises (used by `__dict__`),
`attrs::state_dict(rt, obj)` returns the state dict (materialising inline values only when
one is set), `attrs::existing_dict(rt, obj)` never materialises (an inline instance has
none), `attrs::materialize_inline(rt, obj)` before changing an object's class.

### 15.4 `Type.version`

Exists today: every type gets a fresh version when ready; `slots::type_modified` re-assigns
the versions of a type and, recursively, all its subclasses and refreshes their slot tables.
It runs on `type.__setattr__`/`__delattr__` (any name), `__bases__` assignment (whole new
hierarchy), `__abstractmethods__`, `__annotations__`, `__annotate__`, `__module__`, `__doc__`,
`__type_params__`, `sys._clear_type_descriptors`, and (new, §15.1) when a shared key shadows a
class attribute. `__class__` assignment changes no version: the object's type pointer changes,
so guards read the new class's version. Static types are immutable after creation; they get one
version. Exhaustion: `rt.new_type_version()` returns 0 after 2^32-1 versions; a type with
version 0 must never be cached. Rust code that writes a class namespace directly
(`dict::setitem` on `ty.dict`) after the class is in use must call `slots::type_modified`.
A user descriptor class's own version covers its `__get__`/`__set__`/`__delete__`.

### 15.5 Method cache for the generic path

A global, direct-mapped cache of 4096 entries keyed by `(type version, interned name)` holds
the result of the MRO lookup, including "not found". It lives in the runtime outside the heap
(`mro::MethodCache`): the names are roots (entries compare them by identity), the results
are not traced. Stale entries are never hit because versions are unique, and an entry is read
only while its type has the entry's version, when the type's unchanged MRO namespaces hold the
result; so a cached method or `__slots__` member never keeps a dead class alive through its
`__class__` cell or `__objclass__`. `mro::lookup_cached(rt, ty, name) -> Option<Value>` is the
entry point (same result as `mro::lookup`); `attrs::generic_getattr`/`generic_setattr`,
`typeops::type_getattr` and `slots::lookup_special` use it. Types with version 0 bypass it.

## 16. Continuation frames and builtin fast entries: the objects side (Phase 8, WP5)

Owner of this section: types (WP5). The interpreter side (frame kind `CONT`, PLAN §2.5 F5) is
`vm`'s and is specified in `docs/contracts/vm.md` by its owners; this section fixes what
`objects` provides so that hot calls that today re-enter the interpreter through the call hook
(`vm::call_python` → `ENTRY` frame → nested driver) can instead run as ordinary frames of the
current driver.

### 16.1 The problem, measured where it matters

`C(x, y)` with a Python `__init__` goes `call_slow` → `objects::call::call` → `typeops::call_type`
→ `object.__new__` (native) → `call_method_value(__init__)` → the call hook → a nested driver.
Every instance creation in richards/deltablue/raytrace/binary_trees pays a Rust frame chain,
an `ENTRY` frame and a nested driver loop. The same holds for Python dunders reached from Rust
protocols (`__eq__`/`__lt__` in comparisons and container scans, `__iter__`/`__next__` in `for`,
`__getitem__`, `__len__`, `__bool__`, `__hash__`).

### 16.2 Design: plan + pre/post steps, the frame in between is the interpreter's

For each such operation `objects` splits its Rust implementation into a **pre-step** (all native
work before the Python call, or "not applicable") and a **post-step** (validation of the
Python result and the rest of the operation), and exposes a plain-data **plan** saying when the
split applies. The interpreter's handler then: runs the pre-step, pushes the Python function as
a frame of kind `CONT` whose continuation id says which post-step to run, and when that frame
returns, runs the post-step and writes the operation's result to the caller's destination.
No Rust frame stays on the native stack while the Python code runs, so there is no nested
driver and no native recursion.

### 16.3 Class calls (`CONT_INIT`)

```rust
// crates/objects/src/typeops.rs
pub enum ClassCallPlan {
    /// Calling the class allocates with `object.__new__` and then runs the Python function
    /// `init` with `(instance, *args, **kwargs)`; its result must be `None`.
    PythonInit { class_version: u32, metatype_version: u32, init: Value },
    /// Calling the class allocates with `object.__new__` and runs no `__init__` (the default
    /// `object.__init__`, which accepts no arguments here).
    AllocateOnly { class_version: u32, metatype_version: u32 },
    /// Anything else: call `typeops::call_type`.
    Generic,
}
pub fn class_call_plan(rt: &Rt, ty: Gc<Type>) -> ClassCallPlan;
pub fn allocate_instance(rt: &mut Rt, ty: Gc<Type>, args: &[Value], kwnames: Value) -> PyResult<Value>;
pub fn check_init_result(rt: &mut Rt, result: Value) -> PyResult<()>;
```

- `class_call_plan` runs no Python and allocates nothing. `PythonInit` requires: the metatype
  keeps the default `type.__call__` ([`uses_default_type_call`]), the class's `__new__` slot is
  `object.__new__`, the class is not abstract and instantiation is allowed, and its `__init__`
  slot is an exact Python function (`Value::is_func`). `AllocateOnly`: same, with `__init__`
  being `object.__init__`.
- **Guards** on a hit: `class.version == class_version` (covers `__new__`/`__init__` of the
  class and its bases) and `type(class).version == metatype_version` (covers a metaclass gaining
  `__call__`). Versions are never 0 or `u32::MAX` in a plan.
- **Pre-step** `allocate_instance(rt, ty, args, kwnames)`: `object.__new__(ty, *args, **kwargs)`
  with CPython's argument rule (excess arguments are an error only when `__init__` is
  `object.__init__`), returning the new instance (with the class's inline capacity, §15.1).
  An exception class whose `__new__` only allocates (`exceptions::new_allocates`), called
  without keywords, gets that allocator's instance holding `args` instead (JS classes
  extending `Error` construct this way; `class_call_plan` itself never accepts them). For
  `PythonInit` the handler then pushes `init` as a `CONT_INIT` frame with arguments
  `(instance, *args)` (keywords through the binder) and keeps `instance` in a slot the caller
  owns until the frame returns.
- **Post-step** `check_init_result(rt, result)`: `TypeError: __init__() should return None, not
  'X'` unless `result` is `None`; the operation's value is the kept instance. An exception in
  `__init__` unwinds through the `CONT` frame like through any Python frame (the instance is
  dropped).
- Every path is behaviourally identical to `typeops::call_type`.
- **Frame layout (agreed with VmFoundation):** the `CONT_INIT` frame is pushed at
  `BASE = B + 2` (the `n` arguments move up two slots, `self` goes to the new `BASE + 0`), the
  kept instance lives in the caller's `R[B-3]`, and the push writes `None` to `R[B-4]`. The
  caller's scan covers `[base, B-2)`, so the instance stays rooted while `__init__` runs.

### 16.4 Python dunders reached from protocols

```rust
// crates/objects/src/slots.rs
pub struct PythonSlot { pub type_version: u32, pub function: Value }
pub fn python_slot(rt: &Rt, ty: Gc<Type>, slot: Slot) -> Option<PythonSlot>;
```

`Some` when `ty`'s slot holds an exact Python function (a plain `def` in the class or a base;
not a staticmethod, classmethod, property or other descriptor), so `type(obj).<dunder>(obj, …)`
is exactly "call `function` with `obj` prepended". Guard on a hit: `type(obj).version ==
type_version`. Post-steps (validation of the Python result; all native, no Python):

| Continuation | Operation | Post-step |
|---|---|---|
| `CONT_LEN` | `len(obj)` | `container::length_result(rt, result)` |
| `CONT_BOOL` | `bool(obj)`/conditions | `number::bool_result(rt, result) -> PyResult<bool>` (exactly `True`/`False`, else `TypeError: __bool__ should return bool, returned X`); a `__len__` fallback uses `container::length_result(rt, result)? != 0` |
| `CONT_HASH` | `hash(obj)` | `hashing::hash_result(rt, result) -> PyResult<i64>` |
| `CONT_NEXT` | `FOR_ITER` over a Python iterator | result is the item; `StopIteration` raised in the frame ends the loop (the unwinder maps it, as `container::next` does in Rust) |
| `CONT_MAP` / `CONT_FILTER` | `FOR_ITER` over an exact `map`/`filter` whose function is a plain Python function (the source stepped natively first) | map: the result is the item; filter: `number::truthy(rt, result)` keeps the saved item or steps again; `StopIteration` ends the loop as for `CONT_NEXT` |
| `CONT_ITER` | `GET_ITER` on a Python iterable | `container::iter_result(rt, result) -> PyResult<Value>` (`__next__` required) |
| `CONT_GETITEM` | `obj[key]` | the result as is |
| `CONT_COMPARE` / `CONT_BINARY` | `a == b`, `a + b`, `a += b`, … whose next protocol call is a Python function | `compare::compare_resume(rt, a, b, op, stage, result)`, `number::operand_resume(rt, op, form, a, b, stage, result)` (below) |

WP5 provides `python_slot`, `class_call_plan`, `allocate_instance` and `check_init_result`.

**Operator protocols as steps.** Comparisons (`do_richcompare`) and binary/in-place
operators (`binary_op1`, preceded by `__iop__`) are a short sequence of calls
`method(receiver, other)`, each ending the protocol unless it returns `NotImplemented`:

| Item | Meaning |
|---|---|
| `number::OperandStage` | `InPlace` (`a.__iop__(b)`), `Priority` (`b.__rop__(a)` first: `type(b)` a proper subclass of `type(a)` with its own reflected method), `Forward`, `ForwardAfterPriority`, `Reflected`. Plain data; a frame may keep it as a small int. |
| `number::OperandCall { method, receiver, other, stage }` | One call; `method` is a slot entry, called as `call_method_value(method, receiver, [other])` would. |
| `number::OperatorForm::{Binary, InPlace}` | Operator form. |
| `number::operand_call(rt, op: BinOp, form, a, b, after: Option<OperandStage>) -> Option<OperandCall>` | The next call after step `after` (`None`: the first). Pure. Slots are looked up when asked. |
| `number::operand_resume(rt, op, form, a, b, stage, result) -> PyResult<Value>` | After step `stage` returned `result`: `result` unless `NotImplemented`, else the remaining calls (natively), the sequence methods and `unsupported operand type(s)`. The in-place form returns the value to store. |
| `compare::compare_call(rt, a, b, op: RichOp, after) -> Option<OperandCall>` | Same for comparisons (stages `Priority`, `Forward`, `ForwardAfterPriority`, `Reflected`). |
| `compare::compare_resume(rt, a, b, op, stage, result) -> PyResult<Value>` | `result` unless `NotImplemented`, else the remaining calls, then identity for `==`/`!=` or `'<' not supported between instances of …`. |

The vm takes its own exact-builtin fast paths first (the ones `rich_compare`, `binary_op`
and `inplace_op` take: exact numbers, exact `str`/`list`/`tuple` concatenation, exact
`list += list/tuple`, the exact container comparisons), then asks for the first call. When
`method` is a plain Python function (`python_slot`'s criterion), the vm pushes it as a frame
and calls the resume function on return; otherwise it calls `rich_compare`/`binary_op`/
`inplace_op` whole. The comparison form does its own native-stack check
(`rich_compare` checks it before the protocol).

### 16.5 Builtin fast entries

Calling a `builtin_function_or_method`, method descriptor or slot wrapper from a cached call
site needs no dispatch through `objects::call::call`: the descriptor's definition, owner and
bound receiver never change after allocation.

```rust
// crates/objects/src/descr.rs
pub enum NativeEntry {
    Bound { def: &'static MethodDef, bound: Value },     // builtin function/method
    Unbound { def: &'static MethodDef, owner: Gc<Type> }, // method descriptor / slot wrapper
}
pub fn native_entry(callable: Value) -> Option<NativeEntry>;            // warm-up, pure
pub fn receiver_fits(receiver_type: Gc<Type>, owner: Gc<Type>) -> bool; // warm-up
pub fn call_def(rt: &mut Rt, def: &'static MethodDef, self_: Value, args: &[Value])
    -> Option<PyResult<Value>>;                                         // the hit
```

A site caches the callable (identity guard) and its `NativeEntry`; for `Unbound` it also records
the exact type of the warm-up receiver (accepted by `receiver_fits`) and compares
`type(args[0])` with it exactly on a hit. The hit calls `call_def(rt, def, bound, args)` or
`call_def(rt, def, args[0], &args[1..])` with no keywords: the body runs after one arity
compare, without receiver checks, keyword handling or allocation. `None` means the arguments do
not fit (nothing ran): take the generic path (`descr::call_native`), which raises CPython's
error. `__new__` builtins and class-method descriptors have no entry.
For a class with the default `type.__call__`, `typeops::call_type` is the direct entry
(`typeops::uses_default_type_call` is the guard predicate); `class_call_plan` above removes the
remaining nested driver for Python `__init__`.

### 14.5 Finalization (`objects::finalize`, Phase 7)

| Item | Meaning |
|---|---|
| `rt.register_finalizer(value: Value)` | Hands a heap object to the collector's finalizer queue once it is found dead. Idempotent; finalized at most once (PEP 442). |
| `objects::finalize::finalize(rt, object: NonNull<GcHeader>)` | The vm calls it for each object popped from `Heap::pop_finalizer` that is not one of its own families (generator, coroutine, async generator). Calls `__del__` if the class currently has one, else releases a memoryview's export. Never leaves an exception pending. |
| `objects::finalize::register_instances(rt, ty)` | Registers every existing instance of exactly `ty`, after a collection. Called by `slots::type_modified` when a class gains `__del__`. |
| `objects::finalize::class_assigned(rt, object, new)` | Registers `object` after `__class__` assignment to a class with `__del__`. |

**Who registers what.**

- `Rt::alloc` registers every object whose class has `TypeFlags::HAS_FINALIZER` (a `__del__` in the slot table). That covers every storage family: subclasses of `list`, `dict`, `int`, … with `__del__`, metaclasses with `__del__`, and native types that declare a `__del__` `MethodDef` (`_io._IOBase`, the scandir iterator). Such types do not register themselves, and their `__del__` must cope with a half-initialised object, since a constructor may fail after allocation.
- A memoryview whose export involves a Python exporter (PEP 688 `__buffer__`) registers at creation. Its finalizer runs `__release_buffer__` once the last view sharing the export is dead. Native exports (bytes, bytearray) are released when the view is swept, with no finalizer.
- The vm registers its generators, coroutines and async generators itself.

**Semantics, as CPython where observable** (probed on 3.14.6):

- `__del__` runs at most once per object.
- It may resurrect the object, which then lives on and is never finalized again.
- An exception it raises is reported through the unraisable hook, with message `Exception ignored while calling deallocator <repr(__del__)>` and object `None`.
- `__del__` set on a class after its instances exist is honoured.
- A `__del__` deleted from a class is not called.
- `__class__` assignment to a class with `__del__` is honoured.
- `gc.garbage` is never used.
- Order within one collection: referrers before referents, a cycle in registration order (gc.md (d)).

Differences that remain:

- Finalizers run at the first poll after the collection that finds the object unreachable, not at `del`.
- Objects that are still registered run at exit after a final collection (`queue_all_finalizers`).

**Weak references and resurrection.** The weak sweep runs, after minor collections too, before finalizers resurrect anything:

- Weak references to an object whose finalizer is about to run are cleared, and their callbacks are queued.
- A weak-reference object that is itself dead has its target cleared, because a finalizer may resurrect it (§14.1).

## 17. Interpreter entry points of the object model (Phase 8 wave, WP5)

Owner: types (WP5). Everything here is pure on the warm-up side (no Python, no allocation)
and behaves exactly as the generic path it shortcuts.

### 17.1 Direct class construction (`CALL_BUILTIN_TYPE`)

```rust
// crates/objects/src/typeops.rs
pub type DirectConstruct = fn(&mut Rt, Gc<Type>, &[Value]) -> PyResult<Value>;
pub fn direct_construct(rt: &Rt, ty: Gc<Type>) -> Option<DirectConstruct>;
```

`Some` when the metatype keeps `type.__call__`, `ty` is not `type`, not abstract, may be
instantiated, its `__new__` slot is a builtin `__new__` other than `object.__new__` (that case
is `class_call_plan`'s), and its `__init__` slot is a builtin method or `object.__init__`.
Heap classes qualify too (`class Signal(Exception): pass`). Guards on a hit: callee identity,
`ty.version` and `ty.ty().version` as at warm-up; positional arguments only (no keywords).
The entry returns exactly what `call_type(rt, ty, args, Value::NONE)` returns or raises; an
arity mismatch of the `__new__` body falls back to `call_type`, which raises CPython's message.

- Exceptions whose `__new__` is an ordinary builtin exception `__new__` (not `OSError`'s, not
  `BaseExceptionGroup`'s) and whose `__init__` is `BaseException.__init__` get
  `exceptions::construct_direct`: one args tuple and one allocation.
- Exact `int` with one exact-number argument (`int(2.7)`): `number::to_int`, what
  `int.__new__` does for it; exact `str` with one argument: `repr::to_str`; exact `float`
  with an immediate `int` or `float`: `number::to_float`. Anything else falls through to the
  generic runner.
- Everything else gets the generic runner: the `__new__` body with the class (without the
  call-time checks of the `__new__` builtin, which the slot table makes true), then the
  `__init__` step of `type.__call__` (`initialize`, shared with `call_type`).

### 17.2 Dunder pre- and post-steps (§16.4, continued)

| Operation | Pre-step | Post-step |
|---|---|---|
| `x in c` with a Python `__contains__` | `slots::python_slot(ty, Slot::Contains)` | `compare::contains_result(rt, result) -> PyResult<bool>` (truth value; `not in` negates) |
| `-x`, `+x`, `~x`, `abs(x)` | `python_slot(ty, op.slot())` after the exact-number path | none: the result as is |
| `obj.name` with a Python `__getattr__` | `attribute::getattribute_opt(rt, obj, name) -> PyResult<Option<Value>>`: `__getattribute__` alone, `Ok(None)` on a miss including a caught `AttributeError` | none: the fallback's result as is |
| `obj.name = v` / `del obj.name` with a Python `__setattr__`/`__delattr__` | `python_slot(ty, Slot::SetAttr / Slot::DelAttr)` | none: the result is discarded |
| `with` | `python_slot(ty, Slot::Enter / Slot::Exit)` | `__exit__`'s result through `number::truthy` |
| `if a op b:` (compare and branch) | `compare::compare_call` | `compare::compare_resume_bool(rt, a, b, op, stage, result) -> PyResult<bool>` (`compare_resume`, then `PyObject_IsTrue`, no identity shortcut) |

### 17.3 Native iterator hooks on `Type`

```rust
// crates/objects/src/typeobj.rs
pub type IterNextFn = fn(&mut Rt, Value) -> PyResult<Option<Value>>;
pub type IterNextIntoFn = fn(&mut Rt, Value, &mut abi::RootSlots<'_>) -> Option<PyResult<bool>>;
// Type fields
pub iternext: Cell<Option<IterNextFn>>,
pub iternext_into: Cell<Option<IterNextIntoFn>>,
```

The native `__next__` body of exact instances of a type: `Ok(Some(item))`, `Ok(None)` for
exhaustion with nothing pending, `Err` when the iterator raised. `iternext_into` is the same
for iterators whose items are fresh tuples (`enumerate`, `zip`): it writes the row into a
caller-rooted buffer, `None` (no effect) when the buffer is not the row width. Both are set
only by the owner of an immutable builtin type whose `__next__` is that body, are `None` in a
fresh type, are never inherited or copied to subclasses, and are not traced. A reader uses the
hook of the exact type it read it from. Setting `iternext` also declares that `__iter__` returns
the instance itself: `container::iter` returns such an object without a call.

Generators feed native consumers through [§17.6](#176-generator-sinks).

### 17.4 Method caches

A polymorphic method site keeps one `attrs::probe_method` result per receiver type and checks
each entry with `attrs::method_hit`; nothing else is needed.

`LoadPlan::NativeGetter { type_version, descriptor }`: `obj.name` finds a builtin
`getset_descriptor` (a data descriptor) of a base of `type(obj)`, such as `exc.args` or
`obj.__class__`. The hit, after the version guard, is `descr::getset_get(rt, descriptor,
obj)`: the getter with no receiver check (the guard proves it).

Member descriptors (`__slots__`)
found on a class that is not a subclass of the member's owner (`y2 = A.x` in an unrelated
`B`) are never planned (`LoadPlan::Generic`, `StorePlan::Generic`): access raises CPython's
`descriptor 'x' for 'A' objects doesn't apply to a 'B' object`.

### 17.5 Argument errors and descriptor kinds (wave, WP1–WP5)

- `Rt::arg_type_name(value)` names a bad argument's type as Argument Clinic does
  (`_PyArg_BadArgument`): the type name, but `None` for `None` itself (`__format__() argument
  must be str, not None`). Every "argument … must be X, not Y" message uses it.
- `int::bind(rt, name, names, positional_only, positional_max, required, args, kwnames)`
  checks in Clinic's order: too many arguments, too many positional arguments, a missing
  required argument (`f() missing required argument 'x' (pos 1)`), then unknown or duplicated
  keywords. The bytes binder names its function in every message (`decode() takes at most 2
  arguments (3 given)`, `f() got an unexpected keyword argument 'k'`).
- Exact `int(...)`/`str(...)` calls without keywords check the count first, as CPython's
  vectorcall does (`int expected at most 2 arguments, got 3`); subclasses and explicit
  `__new__` calls keep the Clinic wording.
- A builtin bound to an object is named after the receiver's type in errors
  (`[].__format__()` → `list.__format__() takes exactly one argument (0 given)`), as
  `meth_get__qualname__` does; descriptors called unbound keep their owner's name.
- `MethodDef::as_method_descriptor()` installs a dunder as a `method_descriptor` instead of a
  slot wrapper (CPython's `METH_COEXIST`: `list.__getitem__`, `dict.__getitem__`,
  `dict.__contains__`, `set.__contains__`, `frozenset.__contains__`), which changes the type
  of the bound object (`builtin_function_or_method`) and the arity wording. `__buffer__` and
  `__release_buffer__` are slot wrappers.

- A failed `attribute::getattr` gives a pending `AttributeError` its `name` and `obj` when
  neither is set (CPython's `set_attribute_error_context`, for "Did you mean" hints);
  `exceptions::set_attribute_error_context(rt, exception, name, obj)` does the same for
  interpreter paths that raise on their own. `getattr_opt` builds nothing.

### 17.6 Generator sinks

```rust
// crates/objects/src/container.rs (re-exported at the crate root)
pub enum SinkStep { Next, Stop, Decline }
pub trait GeneratorSink { fn accept(&mut self, rt: &mut Rt, item: Value) -> PyResult<SinkStep>; }
pub enum Consumed { Exhausted, Stopped, Declined(Value) }
pub fn consume(rt: &mut Rt, iterator: Value, sink: &mut dyn GeneratorSink)
    -> Option<PyResult<Consumed>>;
// crates/objects/src/runtime.rs
pub type GeneratorConsumeHook =
    fn(&mut Rt, Value, &mut dyn GeneratorSink) -> Option<PyResult<Consumed>>;
Rt::set_generator_consume_hook(hook)   // installed by the vm
```

A native consumer of a generator runs inside the generator's own driver activation: the vm
hands each yielded value to `accept` at the `yield`. `accept` never runs Python (no user
`__hash__`, `__eq__`, `__bool__` or calls); it may allocate and raise (the error propagates
and the generator stays suspended at that `yield`, the item consumed, as with a per-item
`next`). `Stop` ends consumption with the generator suspended; `Decline` hands the item back
unconsumed by the sink, and the caller processes it by the general protocol (which may run
Python) and calls `consume` again. `Exhausted` drops the return value, as `next` plus catching
`StopIteration` does. `None` means the iterator is not a generator the vm can run that way:
iterate with `container::next`. The observable order of Python code is the per-item order,
since sinks run none.

Consumers: `list.extend`/`list(generator)` (append), `set`/`frozenset` construction and
`set.update` (immediate numbers and exact strings whose probe needs no Python),
`dict(pairs)`/`dict.update(pairs)` (exact 2-tuples with such keys, through `dict::set_fast`),
`sum` (exact ints, bools and floats), `min`/`max` without `key` (ints with ints, floats with
floats), `any`/`all` (truth of `None`, bools, numbers, exact `str`/`list`/`tuple`/`dict`).

### 17.7 CPython 3.15 additions (PLAN-2 Phase 10)

```rust
// crates/objects/src/dict/frozen.rs (re-exported from objects::dict)
pub struct FrozenDict;                                   // ObjKind::FrozenDict, embeds a Dict
pub fn storage(value: Value) -> Option<Gc<Dict>>;        // dict, frozendict or a subclass
pub fn frozen_storage(value: Value) -> Option<Gc<Dict>>; // frozendict or a subclass only
pub fn frozen_from_dict(rt: &mut Rt, source: Gc<Dict>) -> PyResult<Value>; // exact copy
// crates/objects/src/typeobj.rs
TypeFlags::FROZENDICT_SUBCLASS   // 1 << 28, inherited
TypeFlags::LAZY_IMPORT           // 1 << 29, not inherited (set by Rt::set_lazy_import_type)
// crates/objects/src/runtime.rs
Rt::set_lazy_import_type(ty); Rt::is_lazy_import(value); runtime::is_lazy_import(value)
// crates/objects/src/typeops.rs
pub fn fully_qualified_name(rt: &mut Rt, ty: Gc<Type>) -> PyResult<String>;
pub fn bad_result(rt, receiver, dunder, kind, result) -> Raised;
// crates/objects/src/number.rs, container.rs (signature changes)
pub fn bool_result(rt: &mut Rt, receiver: Value, result: Value) -> PyResult<bool>;
pub fn iter_result(rt: &mut Rt, iterable: Value, iterator: Value) -> PyResult<Value>;
```

`frozendict` is its own storage family: `Gc::<Dict>::downcast` refuses it, so no mutating
dict API reaches it. Read-only code takes the table through `storage`/`frozen_storage`;
`dict::len`, `next_item`, `lookup`, `lookup_fast`, `get_str` and the dict views and iterators
work on it. Lookups on a frozen table name it in unhashable-key errors (`cannot use 'list' as
a frozendict key …`); construction goes through the dict insert path (`… as a dict key`).
`dict.update`, `dict(…)`, `{**m}`, `dict ==`, `dict |` and `type()`'s namespace accept a
frozendict as a mapping source; `a | b` is an exact copy of `a`'s kind (frozendict or dict).
The hash is `hash(frozenset(items))`, cached in the object.

Dunder results follow CPython 3.15: `T.__x__() must return <kind>, not <type>` with `T` the
fully qualified type of the receiver (`bad_result`), for `__bool__`, `__index__`, `__int__`,
`__float__`, `__complex__`, `__str__`, `__repr__`, `__format__`, `__bytes__`, `__iter__`,
`__length_hint__` (and `ValueError: T.__length_hint__() must return a non-negative int`)
and `__buffer__`; the strict-subclass `DeprecationWarning`s use the same prefix. The vm's
continuations must pass the receiver to `bool_result` and `iter_result`.

A class's `__dict__`/`__weakref__` descriptors are owned by `object` (repr
`<attribute '__dict__'>`, `__objclass__` `object`), and fail on a foreign object with
`AttributeError: This object has no __dict__` / `… __weakref__`. Descriptors owned by
`object` print without `of 'object' objects`.
