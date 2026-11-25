//! Structured copies of engine trace and baseline compile diagnostics, delivered at polls.
//! Recorder diagnostics printed directly to stderr are outside this stream.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use abi::{Op, Thread, rooted};
use gc::Roots;
use vm::binding::{
    Array, Fault, Gc, JavaScript, Language, MethodDef, Object, PyResult, Python, Rt, Str, Value,
    native,
};
use vm::{VmThread, code::Code, gil::current_thread_state};

use crate::record::Link;

const CAPACITY: usize = 4096;
const DEFAULT_KINDS: u16 = (1 << 7) - 1;
const KINDS: [&str; 9] = ["start", "abort", "install", "exit", "retire", "flush", "baseline", "note", "dropped"];

/// Structured fields supplied by each diagnostic site, independently of its stderr text.
pub(crate) enum Event {
    Start { code: Gc<Code>, pc: u32, trace_kind: &'static str, parent: Option<(u32, u32)> },
    Abort { code: Gc<Code>, pc: u32, reason: &'static str, penalty: u32, blacklisted: bool },
    Install { trace: u32, trace_kind: &'static str, code: Gc<Code>, pc: u32, exits: usize, bytes: usize, link: Option<&'static str> },
    Exit { trace: u32, exit: u32, count: u32, side_started: bool },
    Retire { trace: u32, reason: &'static str, permanent: bool },
    Flush { reason: String, traces: usize },
    Baseline { code: Gc<Code>, words: usize, bytes: usize, cost: usize, saving: usize, generic: Vec<(usize, Op)> },
    Note,
    Dropped(u64),
}

impl Event {
    fn kind(&self) -> usize {
        match self {
            Self::Start { .. } => 0,
            Self::Abort { .. } => 1,
            Self::Install { .. } => 2,
            Self::Exit { .. } => 3,
            Self::Retire { .. } => 4,
            Self::Flush { .. } => 5,
            Self::Baseline { .. } => 6,
            Self::Note => 7,
            Self::Dropped(_) => 8,
        }
    }

    fn code(&self) -> Option<Gc<Code>> {
        match *self {
            Self::Start { code, .. } | Self::Abort { code, .. } | Self::Install { code, .. }
            | Self::Baseline { code, .. } => Some(code),
            _ => None,
        }
    }
}

struct Record {
    sequence: u64,
    producer: u64,
    text: String,
    event: Event,
}

impl Record {
    fn report<L: Language>(&self, rt: &mut Rt) -> PyResult<Object<L>> {
        let obj = Object::<L>::new(rt)?;
        obj.set(rt, "kind", KINDS[self.event.kind()])?;
        if let Event::Dropped(count) = self.event {
            obj.set(rt, "count", count)?;
            return Ok(obj);
        }
        obj.set(rt, "text", self.text.as_str())?;
        if let Some(code) = self.event.code() {
            let value = code.value(rt);
            obj.set(rt, "code", value)?;
        }
        match &self.event {
            Event::Start { pc, trace_kind, parent, .. } => {
                obj.set(rt, "pc", *pc)?;
                obj.set(rt, "trace_kind", *trace_kind)?;
                obj.set(rt, "parent", *parent)?;
            }
            Event::Abort { pc, reason, penalty, blacklisted, .. } => {
                obj.set(rt, "pc", *pc)?;
                obj.set(rt, "reason", *reason)?;
                obj.set(rt, "penalty", *penalty)?;
                obj.set(rt, "blacklisted", *blacklisted)?;
            }
            Event::Install { trace, trace_kind, pc, exits, bytes, link, .. } => {
                obj.set(rt, "trace", *trace)?;
                obj.set(rt, "trace_kind", *trace_kind)?;
                obj.set(rt, "pc", *pc)?;
                obj.set(rt, "exits", *exits)?;
                obj.set(rt, "bytes", *bytes)?;
                obj.set(rt, "link", *link)?;
            }
            Event::Exit { trace, exit, count, side_started } => {
                obj.set(rt, "trace", *trace)?;
                obj.set(rt, "exit", *exit)?;
                obj.set(rt, "count", *count)?;
                obj.set(rt, "side_started", *side_started)?;
            }
            Event::Retire { trace, reason, permanent } => {
                obj.set(rt, "trace", *trace)?;
                obj.set(rt, "reason", *reason)?;
                obj.set(rt, "permanent", *permanent)?;
            }
            Event::Flush { reason, traces } => {
                obj.set(rt, "reason", reason.as_str())?;
                obj.set(rt, "traces", *traces)?;
            }
            Event::Baseline { words, bytes, cost, saving, generic, .. } => {
                obj.set(rt, "words", *words)?;
                obj.set(rt, "bytes", *bytes)?;
                obj.set(rt, "cost", *cost)?;
                obj.set(rt, "saving", *saving)?;
                obj.set(rt, "generic", generic.iter().map(|&(pc, op)| (pc, format!("{op:?}"))).collect::<Vec<_>>())?;
            }
            Event::Note | Event::Dropped(_) => {}
        }
        Ok(obj)
    }
}

#[derive(Clone, Copy)]
struct Hook {
    callback: Value,
    kinds: u16,
    js: bool,
}

#[derive(Default)]
struct Pending {
    records: VecDeque<Record>,
    next: u64,
    dropped: u64,
}

impl Pending {
    fn take(&mut self, producer: Option<u64>) -> VecDeque<Record> {
        let mut records = VecDeque::new();
        if let Some(producer) = producer {
            self.records.retain_mut(|record| {
                if record.producer != producer {
                    return true;
                }
                records.push_back(core::mem::replace(record, Record {
                    sequence: 0, producer, text: String::new(), event: Event::Note,
                }));
                false
            });
        } else {
            records = core::mem::take(&mut self.records);
        }
        if (producer.is_none() || !records.is_empty()) && self.dropped != 0 {
            records.push_front(Record {
                sequence: 0, producer: producer.unwrap_or_default(), text: String::new(),
                event: Event::Dropped(core::mem::take(&mut self.dropped)),
            });
        }
        records
    }
}

/// An interpreter's bounded diagnostics queue and subscriptions, serialized by the GIL.
#[derive(Default)]
pub(crate) struct Queue {
    active: Cell<bool>,
    collecting: Cell<bool>,
    pending: RefCell<Pending>,
    hooks: RefCell<Vec<Hook>>,
    servicing: RefCell<Vec<u64>>,
}

impl Queue {
    /// Whether there is an event consumer. The idle engine only reads this flag.
    pub(crate) fn active(&self) -> bool {
        self.active.get()
    }

    /// Queues the diagnostic and requests service on the producing thread, if attached.
    pub(crate) fn push(&self, text: String, event: Event) -> u64 {
        let current = current_thread_state();
        // SAFETY: a non-null TLS pointer belongs to the live running attachment.
        let current = unsafe { current.as_ref() };
        let producer = current.map_or(0, vm::threads::ThreadState::serial);
        let mut pending = self.pending.borrow_mut();
        if pending.records.len() == CAPACITY {
            pending.records.pop_front();
            pending.dropped = pending.dropped.saturating_add(1);
        }
        let sequence = pending.next;
        pending.next = sequence.wrapping_add(1);
        pending.records.push_back(Record { sequence, producer, text, event });
        if let Some(current) = current {
            // SAFETY: the attachment owns the ABI thread block for its lifetime.
            unsafe { &*current.thread() }.request_poll(Thread::POLL_INTROSPECT);
        }
        sequence
    }

    /// Marks a hot exit whose side recording actually started, without reordering its record.
    pub(crate) fn side_started(&self, sequence: Option<u64>) {
        if let Some(sequence) = sequence
            && let Some(record) = self.pending.borrow_mut().records.iter_mut().rev().find(|r| r.sequence == sequence)
            && let Event::Exit { side_started, .. } = &mut record.event
        {
            *side_started = true;
        }
    }

    /// Completes an install event with the compiler's final link type.
    pub(crate) fn installed_link(&self, id: u32, value: Link, linked: bool) {
        if self.active()
            && let Some(link) = self.pending.borrow_mut().records.iter_mut().rev().find_map(|r| {
                if let Event::Install { trace, link, .. } = &mut r.event && *trace == id {
                    return Some(link);
                }
                None
            })
        {
            *link = Some(super::trace::link_name(value, linked));
        }
    }

    /// Reports queued code objects and callbacks, including during explicit collections.
    pub(crate) fn report_roots(&self, roots: &mut Roots<'_>) {
        for code in self.pending.borrow().records.iter().filter_map(|record| record.event.code()) {
            roots.object(code.as_ptr());
        }
        for hook in &*self.hooks.borrow() {
            roots.value(hook.callback);
        }
        roots.label(|_| "a JIT event's code object or callback".to_owned());
    }

    /// Delivers the producing thread's queued records with no queue borrow held during guest calls.
    pub(crate) fn service(&self, vm: &mut VmThread) -> PyResult<()> {
        let producer = vm.thread_serial();
        if self.servicing.borrow().contains(&producer) || self.hooks.borrow().is_empty() {
            return Ok(());
        }
        let records = self.pending.borrow_mut().take(Some(producer));
        if records.is_empty() {
            return Ok(());
        }
        let hooks = self.hooks.borrow().clone();
        self.servicing.borrow_mut().push(producer);
        let _delivery = Delivery { queue: self, producer, thread: vm.thread_ptr() };
        let arg_slot = records.len() + hooks.len();
        rooted(vm, arg_slot + 1, |vm, slots| {
            for (index, record) in records.iter().enumerate() {
                if let Some(code) = record.event.code() {
                    slots.set(index, code.value(&vm.rt));
                }
            }
            for (index, hook) in hooks.iter().enumerate() {
                slots.set(index + records.len(), hook.callback);
            }
            for record in &records {
                for hook in &hooks {
                    if hook.kinds & (1 << record.event.kind()) == 0 {
                        continue;
                    }
                    let arg = if hook.js {
                        record.report::<JavaScript>(&mut vm.rt)?.value()
                    } else {
                        record.report::<Python>(&mut vm.rt)?.value()
                    };
                    slots.set(arg_slot, arg);
                    vm.rt.call(hook.callback, &[arg])?;
                }
            }
            Ok(())
        })
    }
}

struct Delivery<'a> {
    queue: &'a Queue,
    producer: u64,
    thread: *const Thread,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        self.queue.servicing.borrow_mut().retain(|&thread| thread != self.producer);
        if !self.queue.hooks.borrow().is_empty()
            && self.queue.pending.borrow().records.iter().any(|record| record.producer == self.producer)
        {
            // SAFETY: the scope cannot outlive the VM thread servicing this delivery.
            unsafe { &*self.thread }.request_poll(Thread::POLL_INTROSPECT);
        }
    }
}

fn drain<L: Language>(rt: &mut Rt) -> Result<Value, Fault> {
    let queue = &super::engine(rt)?.events;
    queue.collecting.set(true);
    queue.active.set(true);
    let records = queue.pending.try_borrow_mut().map_err(|_| super::busy())?.take(None);
    // SAFETY: a native receives the Rt of its live VM thread.
    let vm = unsafe { VmThread::from_rt(rt) };
    rooted(vm, records.len(), |vm, slots| {
        for (index, record) in records.iter().enumerate() {
            if let Some(code) = record.event.code() {
                slots.set(index, code.value(&vm.rt));
            }
        }
        let result = Array::<L>::new(&mut vm.rt)?;
        for record in &records {
            let object = record.report::<L>(&mut vm.rt)?;
            result.push(&mut vm.rt, object)?;
        }
        Ok(result.value())
    })
}

fn subscribe(rt: &mut Rt, callback: Value, args: &[Value], js: bool) -> Result<(), Fault> {
    let queue = &super::engine(rt)?.events;
    if !vm::js_runtime::is_callable(rt, callback) {
        return Err(Fault::type_error("callback must be callable"));
    }
    let kinds = if let Some(value) = super::optional(args, 0) {
        let text = Gc::<Str>::downcast(value).ok_or_else(|| Fault::type_error("kinds must be a string"))?.to_string();
        let mut kinds = 0;
        for name in text.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            let index = KINDS.iter().position(|&kind| kind == name)
                .ok_or_else(|| Fault::value(format!("unknown JIT event kind: {name}")))?;
            kinds |= 1 << index;
        }
        kinds
    } else {
        DEFAULT_KINDS
    };
    let mut hooks = queue.hooks.try_borrow_mut().map_err(|_| super::busy())?;
    let hook = Hook { callback, kinds, js };
    if let Some(existing) = hooks.iter_mut().find(|existing| existing.callback == callback) {
        *existing = hook;
    } else {
        hooks.push(hook);
    }
    queue.active.set(true);
    rt.thread().request_poll(Thread::POLL_INTROSPECT);
    Ok(())
}

/// Drains pending JIT events in order.
#[native(py = "events")]
fn events_py(rt: &mut Rt) -> Result<Value, Fault> {
    drain::<Python>(rt)
}

/// Drains pending JIT events in order.
#[native(js = "events")]
fn events_js(rt: &mut Rt) -> Result<Value, Fault> {
    drain::<JavaScript>(rt)
}

/// Delivers selected JIT events to a Python callback between instructions.
#[native(py = "attach")]
fn attach_py(rt: &mut Rt, callback: Value, kinds: &[Value]) -> Result<(), Fault> {
    subscribe(rt, callback, kinds, false)
}

/// Delivers selected JIT events to a JavaScript callback between instructions.
#[native(js = "attach")]
fn attach_js(rt: &mut Rt, callback: Value, kinds: &[Value]) -> Result<(), Fault> {
    subscribe(rt, callback, kinds, true)
}

/// Stops delivering JIT events to a callback.
#[native]
fn detach(rt: &mut Rt, callback: Value) -> Result<(), Fault> {
    let queue = &super::engine(rt)?.events;
    let mut hooks = queue.hooks.try_borrow_mut().map_err(|_| super::busy())?;
    hooks.retain(|hook| hook.callback != callback);
    queue.active.set(queue.collecting.get() || !hooks.is_empty());
    Ok(())
}

/// Python event natives.
pub(super) const PY: &[MethodDef] = &[events_py::PY, attach_py::PY, detach::PY];
/// JavaScript event natives.
pub(super) const JS: &[MethodDef] = &[events_js::JS, attach_js::JS, detach::JS];
