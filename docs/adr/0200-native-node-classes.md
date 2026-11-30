# 0200 — Native Node classes: events, streams, sockets and HTTP in Rust

## Context

`node:events`, `node:stream`, `node:net` and `node:http` were TypeScript ports of Node's
`lib/` (ADR 0190): about 7,700 lines, with natives bolted on (`createEventEmitterOps`, the
HTTP head parser, socket syscalls). Three problems remained:

- **Speed.** Every request runs thousands of bytecode instructions of framework code (stream
  state machines, header formatting, `emit`). With one listener, `ee.emit()` took 42 ns;
  node takes 10 ns and bun 1.6 ns. Construct, subscribe, emit and remove took 839 ns
  against node's 108 ns.
- **ES5 inheritance.** Node's constructors are ES5 functions, and npm code still writes
  `function S() { Readable.call(this, opts) }` with `util.inherits(S, Readable)`. A TS class
  is a Python type, so `Readable.call(obj)` could not initialize `obj`.
- **Shape.** Where the TS object model forced it, the ports drifted from Node: statics such as
  `EventEmitter.once` were missing and prototype methods were non-enumerable.

`#[native]` (ADR 0201) generates sealed classes over a Rust payload. Their instances cannot be
subclassed, and their methods cannot store guest values into the payload. Node's objects need
both, and they need Node's own properties as well. Tests and npm code read and write
`_events` (a null-prototype object whose values are a function, or an array carrying
`.warned`), `_readableState.pipes` and `_writableState.corked`. EventEmitter methods also run
on receivers that were never constructed: Express mixes `EventEmitter.prototype` into a
function.

## Decision

1. **Open classes.** `#[native(js, open)]` on a struct, plus its `#[native]` impl block, makes
   a JS heap class ([`vm::binding::OpenClass`]). It is built the way a TS class body is built:
   `type(name, bases, namespace)` followed by `mark_class`.
   - `class X extends Readable` keeps inline values. `fields = [...]` names the own
     properties the initializer sets, which sizes inline storage (`__static_attributes__`).
   - Methods take the receiver as `this: This`, can be any object, and are `js_receiver`
     natives on the prototype. They are enumerable, as Node's prototype assignments make
     them. Accessors are not enumerable by default.
   - `#[constructor]` takes `this` and is the class's `__init__`. `super(...)` reaches it,
     and so do `F.call(obj, ...)`, `F.apply` and `Reflect.apply`
     (`MethodDef::js_es5_init`), which is how `util.inherits` code initializes. An
     initializer that returns an object replaces the call's result, as in
     `if (!(this instanceof Readable)) return new Readable(opts)`.
   - `extends = Base` names another open class, or `base = path` names a function that
     produces the base at install time, such as a TS class exported by a module.
   - A function without `this` becomes a static member. `#[native(alias = "on")]`,
     `#[native(hidden)]`, `#[native(enumerable)]` and `js = "[Symbol.asyncIterator]"`
     adjust keys and attributes. A `#[native(setup)]` function runs once the members exist,
     and adds data properties: statics such as `errorMonitor`, and prototype defaults such
     as `EventEmitter.prototype._events = undefined`.
2. **Node's own properties stay own properties.** `_events`, `_eventsCount`,
   `_maxListeners`, `_readableState`, `allowHalfOpen`, `res.statusCode` and the rest keep
   Node's names, order and representation. ES5 objects (dicts) and class instances (inline
   values) go through the same code path.
3. **Hot state lives in sealed records.** `ReadableState`, `WritableState`, the HTTP parser
   and the socket handle are sealed `#[native]` payloads, stored in the own property Node
   uses for them. Their Node-visible fields are accessors (Node 26's `ReadableState` already
   keeps its flags in a bit field behind prototype accessors). Rust reads and writes them
   in place.
   - Guest values that change live in `Slot` fields. `Slot::set(rt, this, value)` takes the
     owner (`this: This` on a sealed method). It checks that the slot lies inside that
     owner's payload and runs the owner's write barrier.
   - Growing state is held in a guest array referenced by a fixed `Value` field.
4. **Calls stay observable.** Natives call the overridable protocol through property lookup:
   `this.emit`, `this._read`, `stream.write`, `socket.end`. When the value found is the
   built-in native, they run its Rust body directly. Callbacks run through `call_this`.
   `process.nextTick`, microtasks and `setImmediate` go to the host queues from Rust.
   Each port follows Node v26's `lib/` function by function, so the order of events and
   callbacks matches Node's.
   - `node::get`, `set` and `call_method` go through a per-interpreter property cache
     (`node::ic`): two-way sets keyed by the key and the receiver's class version. For an
     ordinary JS class instance an entry records what the protocol finds past the
     instance's own properties (a class member or native method, an accessor or other data
     descriptor, or nothing through `Object.prototype`); prototype views, a class's
     `prototype` and native records' descriptors and methods are cached the same way.
     Class versions are never reused and every change to a namespace, a prototype view
     or a shadowing shared key assigns a new one, so these answers need no other guard;
     each hit still reads the receiver's own slot, pair or dict and checks
     `Object.prototype` for a key found nowhere. Plain objects and arrays read their own
     entries and their prototypes' data properties directly.
   - `ClientRequest` normalizes a private null-prototype options object before handing
     it to the agent. A caller's object is spread, not changed. The native canonical URL
     parser may supply that private object directly; accessors on options still run once,
     in property order.
   - Open classes declare the own properties their initializers create, symbol-keyed ones
     as `"[description]"`, so instances keep them inline instead of materializing a dict.
     A JS class can reserve up to 128 slots: a named field needs one, an anonymous
     symbol pair two. Pair positions belong to the class, but keys remain per instance.
     Python classes retain their 30-slot bound.
5. **Modules.** `node:events`, `node:stream`, `node:net` and `node:http` remain thin TS
   modules that re-export the native classes from `internal:node`. Helpers built from
   promises and async generators stay in TS over the native classes: `events.once`/`on`,
   stream async iteration, `Readable.from`, `pipeline` with generators, the web adapters
   and `stream/promises`. Their microtask order is the language's.
6. **Bytecode-level `emit`.** A call site whose callee is the built-in
   `EventEmitter.prototype.emit` gets a quickened plan:
   - An inline cache on the receiver's `_events` slot finds the handler.
   - The listener(s) are pushed as a `CONT_EMIT` frame in the caller's driver, which avoids
     a nested driver. The post-step answers `true`. Several listeners step through a
     snapshot kept in the frame's saved slots.
   - The recorder inlines the listener under guards on the receiver's `_events` entry and
     the listener's identity, as it does for `map` callbacks.
   - An `error` event without a handler, and a `kCapture` listener returning a value, take
     the native body.
   - The continuation id field is widened, since all 16 ids were taken. Rust natives that
     emit read `_events` through a cached own-slot read and call the listeners directly.
   - A JS method load site (`JS_LOAD_METHOD`) caches a native prototype method of an open
     class as it caches a JS method. To the type's load plan that method is a plain class
     attribute, not a method descriptor, but it takes `this` (`binds_receiver`). The guard
     is the receiver's class version, plus a check that it has no own dict entry of that name.
7. **JIT.** Natives that run callbacks have no `NativeSig` (ADR 0184), and each definition
   states why. Callback-free helpers (header validation, token tests) carry one.

## Consequences

- Node packages that use ES5 inheritance work: `util.inherits(F, EventEmitter)` with
  `EventEmitter.call(this)` initializes `this`, and mixins such as Express's `app` work on
  receivers that were never constructed.
- Framework code no longer runs as bytecode. A request costs native calls plus the user's
  callbacks.
- A native that reads a property can meet a user getter or a Proxy. Lookups go through the
  JS property protocol, with own-data fast paths, never around it.
- The fields of `ReadableState` and `WritableState` are accessors. `util.inspect(stream)`
  therefore prints them from the prototype, not as own properties.
- Sealed payloads can hold mutable guest values (`Slot`), which lifts ADR 0201's
  restriction.

## Evidence

- Baseline, Nov 24, arm64. `emit` with one listener, ×5M: x2 212 ms, node 50 ms, bun 8 ms.
  `new EE` + `on`/`once`/`emit`/`removeListener`, ×1M: x2 839 ms, node 108 ms, bun 52 ms.
  ES5 subclass `EventEmitter.call(this)` + `on` + `emit`, ×1M: x2 1012 ms, node 49 ms.
- Micro row `stdlib_events` (`emit` to one listener, ×600k; instructions retired), arm64,
  with the method load cached: x2 static 724M against `node --jitless` 1.01G (×1.39, from
  1.39G at ×0.73), x2 turbo 6.8M against node 153M (from 8.4M). Per emit: 39 ns in
  the interpreter (80 ns before, node `--jitless` 63 ns), 31 ns with the baseline tier on
  (82 ns before, node Ignition and Sparkplug 38 ns).
- PLB `http-server`, n=3000: x2 1.61 s, bun 1.01 s, node 5.20 s.
