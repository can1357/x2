//! `#[native]` classes end to end: one Rust `EventEmitter` exported as a Python class and as a
//! JavaScript class, driven only by guest scripts. It and `Counter` are subclassable, so the
//! scripts also extend them; `Ticket` is sealed and refuses.
//!
//! The emitter keeps its listeners in a guest dict of guest lists, so the payload's single GC
//! edge is fixed at construction and registration runs the containers' own barriers; the
//! method bodies are the same Rust for both languages. Each script constructs emitters,
//! chains `on`, emits with arguments, and checks per-instance state, the accessor pair, the
//! static, each language's coercion and arity rules, a listener's exception propagating,
//! listeners re-entering the emitter, and listeners surviving collections.
//!
//! Budget: 3 Match interpreters with builtins and the JS runtime. Each script runs once
//! normally and once with GC stress; start-up and the runtime's installation are never
//! stressed.

mod support;

use std::cell::Cell;
use std::path::Path;

use objects::dict::Dict;
use objects::list::List;
use objects::{Exc, attribute, dict, intern, list};
use vm::binding::{Class, Gc, PyResult, Rt, Str, Value, native};
use vm::{VmThread, call, function, import, js_runtime, module};

/// Counts up from where its constructor says: the argument must come from `super(...)`.
#[native(module = "events", subclass)]
struct Counter {
    count: Cell<u32>,
}

#[native]
impl Counter {
    #[constructor]
    const fn new(start: u32) -> Self {
        Self {
            count: Cell::new(start),
        }
    }

    fn bump(&self) -> u32 {
        let next = self.count.get() + 1;
        self.count.set(next);
        next
    }

    #[getter]
    const fn count(&self) -> u32 {
        self.count.get()
    }
}

/// A sealed class: the payload is inside the instance and nothing extends the class.
#[native(module = "events")]
struct Ticket {
    number: u32,
}

#[native]
impl Ticket {
    #[constructor]
    const fn new(number: u32) -> Self {
        Self { number }
    }

    #[getter]
    const fn number(&self) -> u32 {
        self.number
    }

    const fn next(&self) -> Self {
        Self {
            number: self.number + 1,
        }
    }
}

/// Events with listeners, after Node's `EventEmitter`.
#[native(module = "events", subclass)]
struct EventEmitter {
    /// Event name to the list of its listeners, in registration order: a guest dict of guest
    /// lists, created by the constructor and never replaced.
    listeners: Value,
    /// Advisory limit, as Node's: Rust state without a GC edge.
    max_listeners: Cell<u32>,
}

#[native]
impl EventEmitter {
    #[constructor]
    fn new(rt: &mut Rt) -> PyResult<Self> {
        Ok(Self {
            listeners: dict::new(rt)?,
            max_listeners: Cell::new(Self::default_max_listeners()),
        })
    }

    /// Appends `listener` to `event`'s listeners; the emitter, for chaining.
    fn on(&self, rt: &mut Rt, event: Gc<Str>, listener: Value) -> PyResult<&Self> {
        if let Some(registered) = self.registered(rt, event)? {
            list::append(rt, registered, listener)?;
        } else {
            let key = event.value(rt);
            let registered = list::from_slice(rt, &[listener])?;
            dict::setitem(rt, self.table(), key, registered)?;
        }
        Ok(self)
    }

    /// Calls `event`'s listeners in registration order with `args`; whether it has any. A
    /// listener's exception ends the emit and propagates.
    fn emit(&self, rt: &mut Rt, event: Gc<Str>, args: &[Value]) -> PyResult<bool> {
        let Some(registered) = self.registered(rt, event)? else {
            return Ok(false);
        };
        // A list only grows, so its length now bounds what this emit calls: a listener
        // registered meanwhile waits for the next emit, and nothing is copied.
        for index in 0..list::len(registered) {
            if let Some(listener) = list::item_at(registered, index) {
                rt.call(listener, args)?;
            }
        }
        Ok(true)
    }

    /// The number of `event`'s listeners. The name is checked, not converted.
    #[native(validate)]
    fn listener_count(&self, rt: &mut Rt, event: Gc<Str>) -> PyResult<u32> {
        let count = self.registered(rt, event)?.map_or(0, list::len);
        u32::try_from(count).map_err(|_| rt.raise(Exc::OverflowError, "too many listeners"))
    }

    #[getter]
    const fn max_listeners(&self) -> u32 {
        self.max_listeners.get()
    }

    #[setter]
    fn set_max_listeners(&self, limit: u32) {
        self.max_listeners.set(limit);
    }

    const fn default_max_listeners() -> u32 {
        10
    }

    /// An emitter whose limit is `limit`.
    fn with_max_listeners(rt: &mut Rt, limit: u32) -> PyResult<Self> {
        Ok(Self {
            listeners: dict::new(rt)?,
            max_listeners: Cell::new(limit),
        })
    }

    /// A new emitter with this one's limit and no listeners.
    fn fork(&self, rt: &mut Rt) -> PyResult<Self> {
        Self::with_max_listeners(rt, self.max_listeners.get())
    }

    /// Whether `other` has as many `event` listeners as this emitter.
    fn mirrors(&self, rt: &mut Rt, other: &Self, event: Gc<Str>) -> PyResult<bool> {
        let own = self.registered(rt, event)?.map_or(0, list::len);
        Ok(own == other.registered(rt, event)?.map_or(0, list::len))
    }
}

impl EventEmitter {
    fn table(&self) -> Gc<Dict> {
        Gc::<Dict>::exact(self.listeners).expect("the constructor stores a dict")
    }

    /// `event`'s listeners, once it has any.
    fn registered(&self, rt: &mut Rt, event: Gc<Str>) -> PyResult<Option<Gc<List>>> {
        let key = event.value(rt);
        let registered = dict::lookup(rt, self.table(), key)?;
        Ok(registered.map(|list| Gc::<List>::exact(list).expect("an event maps to a list")))
    }
}

const PYTHON: &str = r#"
import gc
from events import Counter, EventEmitter, Ticket


def raises(kind, call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except kind:
        return
    raise AssertionError(f"{call!r} with {args!r} {kwargs!r}: no {kind.__name__}")


# A class: called to construct, with ordinary method descriptors and the Python names.
assert isinstance(EventEmitter, type)
assert EventEmitter.__name__ == "EventEmitter" and EventEmitter.__module__ == "events"
assert "listeners" in EventEmitter.__doc__
emitter = EventEmitter()
assert type(emitter) is EventEmitter and isinstance(emitter, EventEmitter)
assert not hasattr(emitter, "listenerCount") and not hasattr(emitter, "maxListeners")

# Chained registration, emit's arguments and result.
ticks = []
chained = emitter.on("tick", lambda *args: ticks.append(args)).on("tick", lambda *args: ticks.append(len(args)))
assert chained is emitter
assert emitter.emit("tick", 1, "two") is True and ticks == [(1, "two"), 2]
assert emitter.emit("tick") is True and ticks[2:] == [(), 0]
assert emitter.emit("tock") is False
assert emitter.listener_count("tick") == 2 and emitter.listener_count("tock") == 0
marker = object()
received = []
assert EventEmitter.on(emitter, "identity", received.append) is emitter
emitter.emit("identity", marker)
assert received == [marker] and received[0] is marker

# Each instance has its own payload.
other = EventEmitter()
assert other is not emitter
assert other.listener_count("tick") == 0 and other.emit("tick") is False
others = []
other.on("tick", others.append)
assert other.emit("tick", "only other") is True
assert others == ["only other"] and len(ticks) == 4
assert emitter.listener_count("tick") == 2 and other.listener_count("tick") == 1

# The accessor pair and the static.
assert EventEmitter.default_max_listeners() == 10
assert emitter.max_listeners == 10
emitter.max_listeners = 3
assert emitter.max_listeners == 3 and other.max_listeners == 10


class Index:
    def __index__(self):
        return 4


# A function returning Self is a factory on the class, or makes an instance of its receiver's
# class; a `&Self` parameter borrows another emitter.
limited = EventEmitter.with_max_listeners(2)
assert type(limited) is EventEmitter and limited.max_listeners == 2
forked = limited.fork()
assert type(forked) is EventEmitter and forked is not limited and forked.max_listeners == 2
assert emitter.mirrors(other, "tock") is True and emitter.mirrors(other, "tick") is False
raises(TypeError, emitter.mirrors, object(), "tick")
assert EventEmitter.on.__text_signature__ == "($self, event, listener, /)"
assert EventEmitter.emit.__text_signature__ == "($self, event, /, *args)"
assert EventEmitter.on.__doc__.startswith("Appends `listener`")

emitter.max_listeners = Index()
assert emitter.max_listeners == 4
raises(TypeError, setattr, emitter, "max_listeners", 2.5)
raises(OverflowError, setattr, emitter, "max_listeners", -1)
raises(OverflowError, setattr, emitter, "max_listeners", 1 << 32)
assert emitter.max_listeners == 4

# Arity is exact and positional; an event name is a str, never converted.
raises(TypeError, EventEmitter, 1)
raises(TypeError, emitter.on, "tick")
raises(TypeError, emitter.on, "tick", print, print)
raises(TypeError, emitter.on, event="tick", listener=print)
raises(TypeError, emitter.emit)
raises(TypeError, emitter.listener_count)
raises(TypeError, emitter.listener_count, "tick", "tock")
raises(TypeError, EventEmitter.default_max_listeners, 1)
raises(TypeError, emitter.on, 7, print)
raises(TypeError, emitter.emit, b"tick")
raises(TypeError, emitter.listener_count, 7)
raises(TypeError, EventEmitter.emit, object(), "tick")


class Name(str):
    pass


assert emitter.listener_count(Name("tick")) == 2
assert emitter.emit(Name("tock")) is False

# A listener re-enters emit on the same emitter.
nested = EventEmitter()
order = []


def outer(depth):
    order.append(f"outer:{depth}")
    if depth < 3:
        assert nested.emit("nest", depth + 1) is True


nested.on("nest", outer).on("nest", lambda depth: order.append(f"late:{depth}"))
assert nested.emit("nest", 1) is True
assert order == ["outer:1", "outer:2", "outer:3", "late:3", "late:2", "late:1"]

# A listener registers on the emitter that is calling it: the newcomer waits for the next emit.
growing = EventEmitter()
added = []
growing.on("grow", lambda: growing.on("grow", lambda: added.append(growing.listener_count("grow"))))
assert growing.emit("grow") is True and added == []
assert growing.listener_count("grow") == 2
assert growing.emit("grow") is True and added == [3]

# A listener's exception ends the emit and reaches the caller as raised.
failing = EventEmitter()
boom = ValueError("boom")
after = []


def fail():
    raise boom


failing.on("fail", fail).on("fail", lambda: after.append("unreachable"))
try:
    failing.emit("fail")
except ValueError as error:
    assert error is boom
else:
    raise AssertionError("the listener's exception did not propagate")
assert after == []
assert failing.on("recover", lambda: after.append("recovered")).emit("recover") is True
assert after == ["recovered"]


# A subclass is an ordinary Python class over the emitter: its own attributes, overrides that
# call up, and the Rust constructor reached through super().__init__().
class Chat(EventEmitter):
    def __init__(self, room):
        super().__init__()
        self.room = room
        self.log = []

    def emit(self, event, *args):
        self.log.append(event)
        return super().emit(event, self.room, *args)


chat = Chat("lobby")
assert isinstance(chat, EventEmitter) and type(chat) is Chat and chat.room == "lobby"
heard = []
assert chat.on("say", lambda room, text: heard.append((room, text))) is chat
assert chat.emit("say", "hi") is True and heard == [("lobby", "hi")] and chat.log == ["say"]
assert chat.listener_count("say") == 1 and chat.max_listeners == 10
chat.max_listeners = 2
assert chat.max_listeners == 2 and chat.fork().max_listeners == 2
assert type(chat.fork()) is EventEmitter
assert emitter.mirrors(chat, "tock") is True and chat.mirrors(emitter, "say") is False


# The Rust constructor gets super().__init__()'s arguments, not the subclass's.
class Stepper(Counter):
    def __init__(self, label, start):
        super().__init__(start)
        self.label = label


stepper = Stepper("s", 40)
assert stepper.bump() == 41 and stepper.count == 41 and stepper.label == "s"
assert Counter(1).bump() == 2 and Counter.__bases__ == (object,)
raises(TypeError, Counter)
raises(TypeError, Stepper, "s")


# Without the base's __init__ there is no state to borrow, and it is attached only once.
class Lazy(Counter):
    def __init__(self):
        pass


raises(TypeError, Lazy().bump)
raises(TypeError, stepper.__init__, "again", 1)
assert stepper.bump() == 42

# A sealed class keeps its payload inside the instance and takes no subclass.
ticket = Ticket(7)
assert ticket.number == 7 and ticket.next().number == 8 and type(ticket.next()) is Ticket
raises(TypeError, type, "Fake", (Ticket,), {})

# Listeners reachable only through the payload survive collections, state included.
def subscribe(target, label):
    calls = []
    target.on("gc", lambda value: calls.append(value))
    target.on("report", lambda sink: sink.append(f"{label}:{calls}"))


kept = EventEmitter()
subscribe(kept, "first")
subscribe(kept, "second")
gc.collect()
churn = [[index, f"garbage {index}"] for index in range(200)]
del churn
gc.collect()
assert kept.emit("gc", 41) is True and kept.emit("gc", 42) is True
report = []
kept.emit("report", report)
assert report == ["first:[41, 42]", "second:[41, 42]"]


assert chat.emit("say", "later") is True and heard[-1] == ("lobby", "later")
assert stepper.bump() == 43

# An emitter held only by its own listener is garbage like any other cycle.
def orphan():
    cyclic = EventEmitter()
    cyclic.on("self", lambda: cyclic.listener_count("self"))


orphan()
gc.collect()
"#;

const JAVASCRIPT: &str = r#"
function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}
function throwsTypeError(body, label) {
    try {
        body();
    } catch (error) {
        assert(error instanceof TypeError, label + ": a TypeError, got " + error);
        return;
    }
    throw new Error("assertion failed: " + label + ": nothing thrown");
}

// A class: constructed with `new`, with the JS names.
const emitter = new EventEmitter();
assert(emitter instanceof EventEmitter, "instanceof");
assert(emitter.listener_count === undefined && emitter.max_listeners === undefined, "no Rust names");

// Chained registration, emit's arguments and result.
const ticks = [];
const chained = emitter
    .on("tick", (...args) => { ticks.push(args.join("+")); })
    .on("tick", (...args) => { ticks.push(args.length); });
assert(chained === emitter, "on returns its receiver");
assert(emitter.emit("tick", 1, "two") === true && ticks.join() === "1+two,2", "emit with arguments: " + ticks);
assert(emitter.emit("tick") === true && ticks.slice(2).join() === ",0", "emit without arguments: " + ticks);
assert(emitter.emit("tock") === false, "emit without listeners");
assert(emitter.listenerCount("tick") === 2 && emitter.listenerCount("tock") === 0, "listenerCount");
const marker = {};
let received;
emitter.on("identity", (value) => { received = value; });
emitter.emit("identity", marker);
assert(received === marker, "arguments keep their identity");

// Each instance has its own payload.
const other = new EventEmitter();
assert(other !== emitter, "distinct instances");
assert(other.listenerCount("tick") === 0 && other.emit("tick") === false, "a new emitter has no listeners");
const others = [];
other.on("tick", (value) => { others.push(value); });
assert(other.emit("tick", "only other") === true, "the other emitter emits");
assert(others.join() === "only other" && ticks.length === 4, "listeners stay with their emitter");
assert(emitter.listenerCount("tick") === 2 && other.listenerCount("tick") === 1, "counts per emitter");

// The accessor pair and the static.
assert(EventEmitter.defaultMaxListeners() === 10, "static");
assert(emitter.maxListeners === 10, "getter");
emitter.maxListeners = 3;
assert(emitter.maxListeners === 3 && other.maxListeners === 10, "setter, per instance");
emitter.maxListeners = "5";
assert(emitter.maxListeners === 5, "ToUint32 on a string");
emitter.maxListeners = 2.9;
assert(emitter.maxListeners === 2, "ToUint32 truncates");

// A function returning Self is a factory on the class, or makes an instance of its receiver's
// class; a `&Self` parameter borrows another emitter.
const limited = EventEmitter.withMaxListeners(2);
assert(limited instanceof EventEmitter && limited.maxListeners === 2, "factory");
const forked = limited.fork();
assert(forked instanceof EventEmitter && forked !== limited && forked.maxListeners === 2, "a method returning Self");
assert(emitter.mirrors(other, "tock") === true && emitter.mirrors(other, "tick") === false, "a payload parameter");
throwsTypeError(() => emitter.mirrors({}, "tick"), "not an emitter");
assert(emitter.on.length === 2 && emitter.emit.length === 1, "length counts the fixed parameters");

// An event name is converted with ToString; a missing argument is undefined and extra ones
// are dropped.
let conversions = 0;
const named = { toString() { conversions++; return "tick"; } };
assert(emitter.emit(named) === true && conversions === 1 && ticks.length === 6, "ToString on an object");
let sevens = 0;
emitter.on(7, () => { sevens++; });
assert(emitter.emit("7") === true && emitter.emit(7.0) === true && sevens === 2, "ToString on a number");
let missing = 0;
emitter.on(undefined, () => { missing++; });
assert(emitter.emit() === true && emitter.emit("undefined") === true && missing === 2, "a missing event name");
assert(emitter.listenerCount("tick", "extra") === 2, "extra arguments are dropped");

// `validate` checks listenerCount's argument and runs no conversion.
throwsTypeError(() => emitter.listenerCount(7), "a number is not a string");
throwsTypeError(() => emitter.listenerCount(), "undefined is not a string");
throwsTypeError(() => emitter.listenerCount(named), "an object is not a string");
assert(conversions === 1, "validation calls no toString");

// A listener re-enters emit on the same emitter.
const nested = new EventEmitter();
const order = [];
nested
    .on("nest", (depth) => {
        order.push("outer:" + depth);
        if (depth < 3) assert(nested.emit("nest", depth + 1) === true, "nested emit");
    })
    .on("nest", (depth) => { order.push("late:" + depth); });
assert(nested.emit("nest", 1) === true, "outer emit");
assert(order.join() === "outer:1,outer:2,outer:3,late:3,late:2,late:1", "nested order: " + order);

// A listener registers on the emitter that is calling it: the newcomer waits for the next emit.
const growing = new EventEmitter();
const added = [];
growing.on("grow", () => {
    growing.on("grow", () => { added.push(growing.listenerCount("grow")); });
});
assert(growing.emit("grow") === true && added.length === 0, "not called by the emit that added it");
assert(growing.listenerCount("grow") === 2, "registered during the emit");
assert(growing.emit("grow") === true && added.join() === "3", "called by the next emit: " + added);

// A listener's exception ends the emit and reaches the caller as thrown.
const failing = new EventEmitter();
const boom = new RangeError("boom");
const after = [];
failing.on("fail", () => { throw boom; }).on("fail", () => { after.push("unreachable"); });
let caught;
try {
    failing.emit("fail");
} catch (error) {
    caught = error;
}
assert(caught === boom, "the thrown value reaches emit's caller: " + caught);
assert(after.length === 0, "later listeners are skipped");
assert(failing.on("recover", () => { after.push("recovered"); }).emit("recover") === true, "usable afterwards");
assert(after.join() === "recovered", "recovered: " + after);

// A subclass is an ordinary JS class over the emitter: own properties, overrides that call
// up, and the Rust constructor reached through super().
class Chat extends EventEmitter {
    constructor(room) {
        super();
        this.room = room;
        this.log = [];
    }
    emit(event, ...args) {
        this.log.push(event);
        return super.emit(event, this.room, ...args);
    }
}
const chat = new Chat("lobby");
assert(chat instanceof Chat && chat instanceof EventEmitter && chat.room === "lobby", "a subclass instance");
const heard = [];
assert(chat.on("say", (room, text) => { heard.push(room + ":" + text); }) === chat, "inherited on");
assert(chat.emit("say", "hi") === true && heard.join() === "lobby:hi" && chat.log.join() === "say", "overridden emit: " + heard);
assert(chat.listenerCount("say") === 1 && chat.maxListeners === 10, "inherited members");
chat.maxListeners = 2;
assert(chat.maxListeners === 2 && chat.fork().maxListeners === 2, "inherited accessors");
assert(chat.fork() instanceof EventEmitter && !(chat.fork() instanceof Chat), "Self is the class itself");
assert(emitter.mirrors(chat, "tock") === true && chat.mirrors(emitter, "say") === false, "a subclass instance as a payload argument");

// The Rust constructor gets super()'s arguments, not the subclass's; an implicit
// constructor passes its own up.
class Stepper extends Counter {
    constructor(label, start) {
        super(start);
        this.label = label;
    }
}
class Plain extends Counter {}
const stepper = new Stepper("s", 40);
assert(stepper.bump() === 41 && stepper.count === 41 && stepper.label === "s", "super(start)");
assert(new Counter(1).bump() === 2 && new Plain(5).bump() === 6, "direct and implicit construction");

// A sealed class keeps its payload inside the instance and takes no subclass.
const ticket = new Ticket(7);
assert(ticket.number === 7 && ticket.next().number === 8, "a sealed class");
let extended = true;
try {
    class Fake extends Ticket {}
    new Fake(1);
} catch (error) {
    extended = false;
}
assert(!extended, "a sealed class takes no subclass");

// Listeners reachable only through the payload survive collections, state included.
function subscribe(target, label) {
    const calls = [];
    target.on("gc", (value) => { calls.push(value); });
    target.on("report", (sink) => { sink.push(label + ":" + calls.join("+")); });
}
const kept = new EventEmitter();
subscribe(kept, "first");
subscribe(kept, "second");
gc();
let churn = [];
for (let index = 0; index < 200; index++) churn.push({ index, text: "garbage " + index });
churn = null;
gc();
assert(kept.emit("gc", 41) === true && kept.emit("gc", 42) === true, "listeners survive collections");
const report = [];
kept.emit("report", report);
assert(report.join("|") === "first:41+42|second:41+42", "closures kept their state: " + report);

assert(chat.emit("say", "later") === true && heard[heard.length - 1] === "lobby:later", "a subclass instance survives collections");
assert(stepper.bump() === 42, "a subclass instance keeps its payload");

// An emitter held only by its own listener is garbage like any other cycle.
(function orphan() {
    const cyclic = new EventEmitter();
    cyclic.on("self", () => cyclic.listenerCount("self"));
})();
gc();
"#;

/// Installs builtins and every class, and binds them as an embedder would: Python imports
/// them from a module `events`; JavaScript has them as globals, with `gc` (Python's
/// `gc.collect`, as Node's `--expose-gc`). Returns `EventEmitter`'s Python and JS classes.
fn embed(vm: &mut VmThread) -> PyResult<(Value, Value)> {
    builtins::install(vm)?;
    // Loading the JS script must not leave a code cache entry behind.
    let key = intern::intern_static(&mut vm.rt, "dont_write_bytecode")?;
    let sys = vm.sys_module();
    attribute::setattr(&mut vm.rt, sys, key, Value::TRUE)?;

    let module_name = intern::intern_static(&mut vm.rt, "events")?;
    let events = module::new(&mut vm.rt, module_name)?;
    let modules = Gc::<Dict>::downcast(vm.modules()).expect("sys.modules is a dict");
    let module = events.value(&vm.rt);
    dict::setitem(&mut vm.rt, modules, module_name, module)?;
    let globals = js_runtime::builtins_dict(vm)?;
    let globals = Gc::<Dict>::exact(globals).expect("the JS globals are a dict");

    let classes: [(&'static str, &'static Class, &'static Class); 3] = [
        ("Counter", Counter::PY, Counter::JS),
        ("Ticket", Ticket::PY, Ticket::JS),
        ("EventEmitter", EventEmitter::PY, EventEmitter::JS),
    ];
    let (mut python, mut javascript) = (Value::NONE, Value::NONE);
    for (name, python_class, javascript_class) in classes {
        let name = intern::intern_static(&mut vm.rt, name)?;
        python = python_class.install(vm)?;
        dict::setitem(&mut vm.rt, module::namespace(events), name, python)?;
        javascript = javascript_class.install(vm)?;
        dict::setitem(&mut vm.rt, globals, name, javascript)?;
    }
    let gc_name = intern::intern_static(&mut vm.rt, "gc")?;
    let gc_module = import::import_module(vm, gc_name)?;
    let collect = intern::intern_static(&mut vm.rt, "collect")?;
    let collect = attribute::getattr(&mut vm.rt, gc_module, collect)?;
    dict::setitem(&mut vm.rt, globals, gc_name, collect)?;
    Ok((python, javascript))
}

/// Runs `test` in a fresh interpreter prepared by [`embed`].
fn with_guest(test: impl FnOnce(&mut VmThread, Value, Value) + Send + 'static) {
    support::deep(move || {
        let mut interpreter = support::start(support::deep_config());
        let vm = interpreter.main_context_mut();
        let (python, javascript) =
            embed(vm).unwrap_or_else(|_| panic!("embedding: {}", support::describe_pending(vm)));
        test(vm, python, javascript);
    });
}

/// Runs `body` with the collector in `stress` mode, then checks the heap.
fn stressed<T>(
    vm: &mut VmThread,
    stress: gc::Stress,
    body: impl FnOnce(&mut VmThread) -> PyResult<T>,
) -> PyResult<T> {
    vm.rt.heap_mut().set_stress(stress);
    let result = body(vm);
    vm.rt.heap_mut().set_stress(gc::Stress::Off);
    vm.rt.heap().verify().expect("a consistent heap");
    result
}

/// Runs [`PYTHON`] as `__main__`.
fn run_python(vm: &mut VmThread, stress: gc::Stress) {
    let unit = support::compile(vm, PYTHON, "<native_class>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    stressed(vm, stress, |vm| {
        call::run_with_locals(vm, function, globals)
    })
    .unwrap_or_else(|_| panic!("Python guest: {}", support::describe_pending(vm)));
}

/// Runs [`JAVASCRIPT`] as the ES module `name`, from a file of that name in Cargo's test
/// scratch directory.
fn run_javascript(vm: &mut VmThread, name: &str, stress: gc::Stress) {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.mjs"));
    std::fs::write(&path, JAVASCRIPT).expect("guest script");
    stressed(vm, stress, |vm| import::load_ts_module(vm, &path, name))
        .unwrap_or_else(|_| panic!("JavaScript guest: {}", support::describe_pending(vm)));
}

#[test]
fn python_guest_drives_the_emitter() {
    with_guest(|vm, _, _| {
        run_python(vm, gc::Stress::Off);
        run_python(vm, gc::Stress::On);
    });
}

#[test]
fn javascript_guest_drives_the_emitter() {
    with_guest(|vm, _, _| {
        run_javascript(vm, "native_class_emitter", gc::Stress::Off);
        run_javascript(vm, "native_class_emitter_stressed", gc::Stress::On);
    });
}

#[test]
fn each_language_gets_its_own_class_once_per_interpreter() {
    with_guest(|vm, python, javascript| {
        assert_ne!(python, javascript, "one class per language");
        assert_eq!(EventEmitter::PY.install(vm).ok(), Some(python));
        assert_eq!(EventEmitter::JS.install(vm).ok(), Some(javascript));
    });
}
