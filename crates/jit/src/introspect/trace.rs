//! Guest trace handles and reports. Only the engine owns a trace's lifetime.

use std::rc::Rc;

use vm::binding::{
    Array, Fault, Gc, IntoReturn, JavaScript, Language, MethodDef, Object, PyResult, Python, Rt,
    Str, Value, class_instance, native,
};
use vm::code::Code;

use crate::engine::{Engine, SIDE_MAX_ABORTS, kind_name};
use crate::listing::{Listing, Marking, NoteKind, trace_title};
use crate::record::Link;
use crate::target::EXIT_STUB_BYTES;
use crate::trace::{Abort, ExitKind, Trace as EngineTrace};

use super::{busy, code_arg, engine, inline_ir, optional};

/// A handle to a JIT trace, valid until its machine-code generation is freed.
#[native(module = "_jit")]
pub(crate) struct Trace {
    id: u32,
    generation: u32,
}

impl Trace {
    /// A handle to the installed trace `id`.
    pub(crate) fn of(engine: &Engine, id: u32) -> Self {
        find(engine, id, |generation, _| Self { id, generation })
            .ok()
            .flatten()
            .unwrap_or(Self { id, generation: 0 })
    }

    /// The installed trace's id, independent of its current lifetime.
    pub(crate) const fn id(&self) -> u32 {
        self.id
    }

    /// Resolves this handle, checking its generation before exposing any trace metadata.
    pub(crate) fn resolve(&self, engine: &Engine) -> Result<Rc<EngineTrace>, Fault> {
        find(engine, self.id, |generation, trace| {
            (self.generation == generation).then(|| Rc::clone(trace))
        })?
        .flatten()
        .ok_or_else(|| missing(self.id))
    }

    fn current(&self, rt: &mut Rt) -> Result<Rc<EngineTrace>, Fault> {
        self.resolve(engine(rt)?)
    }
}

impl IntoReturn<Python> for Trace {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        class_instance(rt, Self::PY, self)
    }
}

impl IntoReturn<JavaScript> for Trace {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        class_instance(rt, Self::JS, self)
    }
}

#[native]
impl Trace {
    /// The trace number.
    #[getter]
    #[native(py = "id", js = "id")]
    fn trace_id(&self, rt: &mut Rt) -> Result<u32, Fault> {
        self.current(rt)?;
        Ok(self.id())
    }

    /// The trace's start kind: `loop`, `entry`, `stitch` or `side`.
    #[getter]
    fn kind(&self, rt: &mut Rt) -> Result<&'static str, Fault> {
        let trace = self.current(rt)?;
        Ok(if trace.parent.is_some() {
            "side"
        } else {
            kind_name(trace.kind)
        })
    }

    /// The code object this trace starts in.
    #[getter]
    fn code(&self, rt: &mut Rt) -> Result<Value, Fault> {
        Ok(self.current(rt)?.code.value(rt))
    }

    /// The trace's start as a word offset in `code`.
    #[getter]
    fn anchor(&self, rt: &mut Rt) -> Result<u32, Fault> {
        Ok(self.current(rt)?.anchor)
    }

    /// The parent trace number and exit of a side trace, or no parent for a root.
    #[getter]
    fn parent(&self, rt: &mut Rt) -> Result<Option<(u32, u32)>, Fault> {
        Ok(self.current(rt)?.parent.map(|parent| (parent.trace, parent.exit)))
    }

    /// The title printed by the assembly dump and the crash report.
    #[getter]
    fn title(&self, rt: &mut Rt) -> Result<String, Fault> {
        let trace = self.current(rt)?;
        Ok(trace_title(trace.id, trace.code, trace.kind, trace.anchor, trace.parent))
    }

    /// Whether the trace or its generation has been retired.
    #[getter]
    fn retired(&self, rt: &mut Rt) -> Result<bool, Fault> {
        let engine = engine(rt)?;
        let trace = self.resolve(engine)?;
        is_retired(engine, &trace)
    }

    /// Counters, tail link, addresses, entry checks and loop slots for this trace.
    fn info(&self, rt: &mut Rt) -> Result<TraceInfo, Fault> {
        let trace = self.current(rt)?;
        let link = trace
            .link
            .get()
            .copied()
            .ok_or_else(|| Fault::runtime("trace link unavailable"))?;
        let link = link_name(link, trace.self_link.get());
        Ok(TraceInfo { trace, link })
    }

    /// Snapshot and counter data for each exit in exit order.
    fn exits(&self, rt: &mut Rt) -> Result<TraceExits, Fault> {
        Ok(TraceExits(self.current(rt)?))
    }

    /// Retained IR before assembly, or before loop optimisation with `plain` set.
    fn ir(&self, rt: &mut Rt, args: &[Value]) -> Result<String, Fault> {
        let trace = self.current(rt)?;
        let plain = match optional(args, 0) {
            None => false,
            Some(value) if value.is_bool() => value.as_bool(),
            Some(_) => return Err(Fault::type_error("plain must be a boolean")),
        };
        let ir = if plain { trace.plain.get() } else { trace.ir.get() };
        let ir = ir.ok_or_else(|| Fault::runtime("trace IR was not retained"))?;
        Ok(crate::ir::dump::dump(ir))
    }

    /// A copy of the trace's body, exit stubs and trailing data.
    fn mcode(&self, rt: &mut Rt) -> Result<Box<[u8]>, Fault> {
        let trace = self.current(rt)?;
        Ok(copy_code(&trace))
    }

    /// Positions in the machine code, relative to its first byte.
    fn layout(&self, rt: &mut Rt) -> Result<TraceLayout, Fault> {
        let trace = self.current(rt)?;
        let layout = trace.layout.get().copied().unwrap_or_default();
        Ok(TraceLayout {
            entry: trace.entry.addr().saturating_sub(trace.start.addr()),
            loop_start: layout.loop_start,
            stubs: trace.exit_stubs,
            data: layout.data,
        })
    }

    /// Retained assembly notes as `(offset, kind, text)` rows.
    fn listing(&self, rt: &mut Rt) -> Result<ListingNotes, Fault> {
        let trace = self.current(rt)?;
        if trace.listing.get().is_none() {
            return Err(no_listing());
        }
        Ok(ListingNotes(trace))
    }

    /// Machine code as `(offset, length, text, target)` rows with the dump's target names.
    fn disasm(&self, rt: &mut Rt) -> Result<Disassembly, Fault> {
        let trace = self.current(rt)?;
        let code = copy_code(&trace);
        Ok(Disassembly { trace, code })
    }

    /// The annotated assembly text as printed by `--jit-dump=asm` for these bytes.
    fn render(&self, rt: &mut Rt) -> Result<String, Fault> {
        let trace = self.current(rt)?;
        let listing = trace.listing.get().ok_or_else(no_listing)?;
        let code = copy_code(&trace);
        Ok(listing.render_asm(&code, trace.start.addr() as u64))
    }

    /// Permanently retires this trace. Its data remains available until its generation is freed.
    fn flush(&self, rt: &mut Rt) -> Result<(), Fault> {
        let engine = engine(rt)?;
        let trace = self.resolve(engine)?;
        engine.check_retirement_idle()?;
        engine.abort_for_introspection(rt)?;
        if is_retired(engine, &trace)? {
            return Ok(());
        }
        if let Some(parent) = trace.parent {
            let parent_trace = resolve(engine, parent.trace)?;
            let key = (u64::from(parent.trace) << 32) | u64::from(parent.exit);
            let patched = engine
                .exit_links
                .try_borrow_mut()
                .map_err(|_| busy())?
                .contains_key(&key);
            if patched {
                // A failed restore removes the patch record without necessarily removing
                // the jump. As in dependency invalidation, flush the generation in that case.
                drop(engine.generation.try_borrow_mut().map_err(|_| busy())?);
                drop(engine.retired.try_borrow_mut().map_err(|_| busy())?);
                drop(engine.caller_hits.try_borrow_mut().map_err(|_| busy())?);
                if !engine.deps.can_flush() {
                    return Err(busy());
                }
                if !engine.unlink_side(&trace, true) {
                    engine.full_flush(&format!("side trace {} cannot be unlinked", trace.id));
                    return Ok(());
                }
            } else {
                // A generator side entered after a full restore can be linked in metadata
                // alone, with no branch patch for unlink_side to undo.
                engine.retire_unpatched_side(&parent_trace, parent.exit, trace.id);
            }
            engine.count(|stats| &mut stats.retired);
            engine.dump_trace(format_args!("retire trace {}: introspection", trace.id));
        } else {
            engine.retire(&trace, Abort("introspection"), true);
            engine.cut_entry(&trace);
        }
        Ok(())
    }

    /// Replaces a root trace with edited IR at the same anchor and returns its new handle.
    /// For experiments only: malformed IR can miscompile code or crash the interpreter.
    #[native(validate)]
    fn reinstall(&self, rt: &mut Rt, text: Gc<Str>) -> Result<Self, Fault> {
        let engine = engine(rt)?;
        self.resolve(engine)?;
        let id = inline_ir::reinstall(rt, self.id(), &text.to_string())?;
        Ok(Self::of(engine, id))
    }
}

impl Engine {
    fn retire_unpatched_side(&self, parent: &EngineTrace, exit: u32, id: u32) {
        if let Some(linked) = parent.linked.get(exit as usize).filter(|linked| linked.get() == id) {
            linked.set(0);
            if let Some(aborts) = parent.side_aborts.get(exit as usize) {
                aborts.set(SIDE_MAX_ABORTS);
            }
            parent.rearm_exit(exit, u32::MAX);
        }
    }
}

fn no_listing() -> Fault {
    Fault::runtime("trace assembly listing was not retained")
}

fn missing(id: u32) -> Fault {
    Fault::lookup(format!("trace {id} is not installed or its generation was flushed"))
}

// Trace ids are consecutive and never reused across a flush. A nonempty generation's first
// id therefore identifies it even after it moves into the engine's retired list.
fn in_generation(traces: &[Rc<EngineTrace>], id: u32) -> Option<(u32, &Rc<EngineTrace>)> {
    let generation = traces.first()?.id;
    let trace = traces.get(id.checked_sub(generation)? as usize)?;
    Some((generation, trace))
}

fn find<T>(
    engine: &Engine,
    id: u32,
    found: impl FnOnce(u32, &Rc<EngineTrace>) -> T,
) -> Result<Option<T>, Fault> {
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    if let Some((generation, trace)) = in_generation(&state.traces, id) {
        return Ok(Some(found(generation, trace)));
    }
    drop(state);
    let retired = engine.retired.try_borrow().map_err(|_| busy())?;
    Ok(retired
        .iter()
        .find_map(|old| in_generation(&old.traces, id))
        .map(|(generation, trace)| found(generation, trace)))
}

/// The live or retired-generation trace `id`, if its machine code has not been freed.
pub(crate) fn resolve(engine: &Engine, id: u32) -> Result<Rc<EngineTrace>, Fault> {
    find(engine, id, |_, trace| Rc::clone(trace))?.ok_or_else(|| missing(id))
}

fn is_retired(engine: &Engine, trace: &EngineTrace) -> Result<bool, Fault> {
    if trace.generation.retired.get() {
        return Ok(true);
    }
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    if let Some(parent) = trace.parent {
        Ok(in_generation(&state.traces, parent.trace)
            .and_then(|(_, trace)| trace.linked.get(parent.exit as usize))
            .is_none_or(|linked| linked.get() != trace.id))
    } else {
        Ok(state
            .anchors
            .get(&trace.code.at(trace.anchor).addr())
            .is_none_or(|anchor| anchor.trace != trace.id))
    }
}

fn copy_code(trace: &EngineTrace) -> Box<[u8]> {
    // SAFETY: the caller just resolved this generation under the GIL. Its committed memory
    // stays mapped until the engine is called again or the thread releases the GIL. Only the
    // owned Rust copy survives into any guest allocation or subsequent engine call.
    unsafe { core::slice::from_raw_parts(trace.start, trace.len) }.into()
}

/// The name of a trace tail. `linked` distinguishes a stop that jumps to an existing root.
pub(crate) const fn link_name(link: Link, linked: bool) -> &'static str {
    match link {
        Link::Loop => "loop",
        Link::Stop if linked => "root",
        Link::Stop => "stop",
        Link::Return | Link::DownRec { .. } | Link::DownExit { .. } => "return",
        Link::UpRec | Link::Call(_) | Link::GenCall(_) => "call",
        Link::Stitch(_) => "stitch",
        Link::JobEnd(_) => "job",
    }
}

struct TraceInfo {
    trace: Rc<EngineTrace>,
    link: &'static str,
}

impl<L: Language> IntoReturn<L> for TraceInfo {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let trace = self.trace;
        let info = Object::<L>::new(rt)?;
        info.set(rt, "entries", trace.entries.get())?;
        let fast_entries = trace.slot.as_ref().map_or(0, |slot| slot.entries.get());
        info.set(rt, "fast_entries", fast_entries)?;
        info.set(rt, "runs", trace.runs.get())?;
        info.set(rt, "timed", trace.timed.get())?;
        info.set(rt, "bytes", trace.len)?;
        info.set(rt, "address", trace.start.addr())?;
        info.set(rt, "entry", trace.entry.addr())?;
        info.set(rt, "link", self.link)?;
        info.set(rt, "floor", trace.floor.get())?;
        info.set(rt, "max_top", trace.max_top.get())?;
        info.set(rt, "max_frames", trace.max_frames.get())?;
        info.set(rt, "root", trace.root().id)?;
        info.set(rt, "self_link", trace.self_link.get())?;
        info.set(rt, "recursive", trace.recursive.get())?;
        let ints = Array::<L>::new(rt)?;
        if let Some(slots) = trace.int_slots.get() {
            for &slot in slots.iter() {
                ints.push(rt, u32::from(slot))?;
            }
        }
        info.set(rt, "int_slots", ints)?;
        let carried = Array::<L>::new(rt)?;
        if let Some(slots) = trace.carried_slots.get() {
            for slot in slots.iter() {
                carried.push(rt, (u32::from(slot.slot), slot.loaded.name(), slot.exit))?;
            }
        }
        info.set(rt, "carried_slots", carried)?;
        Ok(info.value())
    }
}

struct TraceExits(Rc<EngineTrace>);

impl<L: Language> IntoReturn<L> for TraceExits {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let trace = self.0;
        let exits = Array::<L>::new(rt)?;
        for (index, snapshot) in trace.snapshots.iter().enumerate() {
            let exit = Object::<L>::new(rt)?;
            exit.set(rt, "exit", index)?;
            exit.set(rt, "pc", snapshot.pc)?;
            let kind = match trace.exit_kind(index) {
                ExitKind::Guard => "guard",
                ExitKind::LinkPoll => "link_poll",
                ExitKind::Sync => "sync",
                ExitKind::Raise => "raise",
            };
            exit.set(rt, "kind", kind)?;
            exit.set(rt, "count", trace.exits(index))?;
            let side = trace.linked.get(index).map_or(0, |side| side.get());
            exit.set(rt, "side", side)?;
            let aborts = trace.side_aborts.get(index).map_or(0, |aborts| aborts.get());
            exit.set(rt, "aborts", u32::from(aborts))?;
            exit.set(rt, "depth", snapshot.frames.len())?;
            exit.set(rt, "sunk", snapshot.sunk.len())?;
            exit.set(rt, "stores", snapshot.stores.len())?;
            exit.set(rt, "fast", trace.fast_slot(index as u32).is_some())?;
            exits.push(rt, exit)?;
        }
        Ok(exits.value())
    }
}

struct TraceLayout {
    entry: usize,
    loop_start: Option<usize>,
    stubs: usize,
    data: Option<usize>,
}

impl<L: Language> IntoReturn<L> for TraceLayout {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let layout = Object::<L>::new(rt)?;
        layout.set(rt, "start", 0_u32)?;
        layout.set(rt, "entry", self.entry)?;
        layout.set(rt, "loop", self.loop_start)?;
        layout.set(rt, "stubs", self.stubs)?;
        layout.set(rt, "data", self.data)?;
        layout.set(rt, "stride", EXIT_STUB_BYTES)?;
        Ok(layout.value())
    }
}

struct ListingNotes(Rc<EngineTrace>);

impl<L: Language> IntoReturn<L> for ListingNotes {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let notes = Array::<L>::new(rt)?;
        // The method checked the once-initialised listing before constructing this report.
        let rows = self.0.listing.get().into_iter().flat_map(|listing| listing.marking().notes);
        for note in rows {
            let kind = match note.kind {
                NoteKind::Region => "region",
                NoteKind::Source => "source",
                NoteKind::Bytecode => "bytecode",
                NoteKind::Ir => "ir",
            };
            notes.push(rt, (note.offset, kind, note.text.as_str()))?;
        }
        Ok(notes.value())
    }
}

struct Disassembly {
    trace: Rc<EngineTrace>,
    code: Box<[u8]>,
}

impl<L: Language> IntoReturn<L> for Disassembly {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let origin = self.trace.start.addr() as u64;
        let marking = self.trace.listing.get().map_or_else(
            || Marking::for_trace(&self.trace, &[]),
            Listing::marking,
        );
        let instructions = Array::<L>::new(rt)?;
        let mut at = 0;
        while at < self.code.len() {
            let insn = marking.decode_at(&self.code, origin, at);
            let mut label = isa::Text::new();
            let target = if let Some(address) = insn.target {
                marking.write_target(&mut label, address, origin, self.code.len());
                Some(label.as_str())
            } else {
                None
            };
            let len = insn.len.max(1);
            instructions.push(rt, (at, len, insn.text.as_str(), target))?;
            at += len;
        }
        Ok(instructions.value())
    }
}

fn handles(engine: &Engine, code: Option<Gc<Code>>) -> Result<Vec<Trace>, Fault> {
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    let retired = engine.retired.try_borrow().map_err(|_| busy())?;
    Ok(retired
        .iter()
        .map(|old| old.traces.as_slice())
        .chain(core::iter::once(state.traces.as_slice()))
        .flat_map(|traces| {
            let generation = traces.first().map_or(0, |trace| trace.id);
            traces.iter().filter_map(move |trace| {
                code.is_none_or(|code| code == trace.code)
                    .then_some(Trace { id: trace.id, generation })
            })
        })
        .collect())
}

/// Returns handles to all installed traces, including still-mapped retired generations.
#[native]
fn traces(rt: &mut Rt) -> Result<Vec<Trace>, Fault> {
    handles(engine(rt)?, None)
}

/// Finds a trace by number, or raises if its generation is gone or it never existed.
#[native(validate)]
fn trace(rt: &mut Rt, id: u32) -> Result<Trace, Fault> {
    find(engine(rt)?, id, |generation, _| Trace { id, generation })?
        .ok_or_else(|| missing(id))
}

/// Returns handles to traces that start in the named function or code object.
#[native]
fn traces_of(rt: &mut Rt, function: Value) -> Result<Vec<Trace>, Fault> {
    let engine = engine(rt)?;
    handles(engine, Some(code_arg(rt, function)?))
}

/// Returns the trace installed at the word `pc` of the named code, if patched there.
#[native(validate)]
fn trace_at(rt: &mut Rt, function: Value, pc: u32) -> Result<Option<Trace>, Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    Ok(state
        .anchors
        .get(&code.at(pc).addr())
        .filter(|anchor| anchor.code == code && anchor.offset == pc)
        .and_then(|anchor| in_generation(&state.traces, anchor.trace))
        .map(|(generation, trace)| Trace { id: trace.id, generation }))
}

/// Python trace queries.
pub(super) const PY: &[MethodDef] = &[traces::PY, trace::PY, traces_of::PY, trace_at::PY];
/// JavaScript trace queries.
pub(super) const JS: &[MethodDef] = &[traces::JS, trace::JS, traces_of::JS, trace_at::JS];
