//! Read-only tier, counter and host instruction inspection.

use objects::{Gc, bytes, int};
use vm::binding::{Fault, IntoReturn, Language, MethodDef, Object, PyResult, Rt, Value, native};
use vm::js_runtime::buffers::{ElemKind, array_buffer, typed_array};

use super::{busy, engine, installed_engine, optional};
use crate::engine::Stats;
use crate::mcode::McodeArea;

/// Whether this interpreter has a JIT engine (tracing, baseline, or both).
#[native]
fn enabled(rt: &mut Rt) -> bool {
    installed_engine(rt).is_some()
}

struct Tiers {
    jit: bool,
    baseline: bool,
}

impl<L: Language> IntoReturn<L> for Tiers {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let out = Object::<L>::new(rt)?;
        out.set(rt, "jit", self.jit)?;
        out.set(rt, "baseline", self.baseline)?;
        Ok(out.value())
    }
}

/// Report whether the tracing and baseline tiers are installed.
#[native]
fn tiers(rt: &mut Rt) -> Tiers {
    let engine = installed_engine(rt);
    Tiers {
        jit: engine.is_some_and(|engine| engine.compiler.get().is_some()),
        baseline: engine.is_some_and(|engine| engine.baseline.is_some()),
    }
}

struct StatsReport {
    counters: Stats,
    mcode_used: usize,
    mcode_limit: usize,
    traces: usize,
}

impl<L: Language> IntoReturn<L> for StatsReport {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let out = Object::<L>::new(rt)?;
        let Stats {
            loop_trips, entry_trips, starts, aborts, blacklisted, installed, entries, declined,
            exits, step_exits, hot_exits, retired, side_starts, flushes, invalidated, links_moved,
            links_cut,
        } = self.counters;
        out.set(rt, "loop_trips", loop_trips)?;
        out.set(rt, "entry_trips", entry_trips)?;
        out.set(rt, "starts", starts)?;
        out.set(rt, "aborts", aborts)?;
        out.set(rt, "blacklisted", blacklisted)?;
        out.set(rt, "installed", installed)?;
        out.set(rt, "entries", entries)?;
        out.set(rt, "declined", declined)?;
        out.set(rt, "exits", exits)?;
        out.set(rt, "step_exits", step_exits)?;
        out.set(rt, "hot_exits", hot_exits)?;
        out.set(rt, "retired", retired)?;
        out.set(rt, "side_starts", side_starts)?;
        out.set(rt, "flushes", flushes)?;
        out.set(rt, "invalidated", invalidated)?;
        out.set(rt, "links_moved", links_moved)?;
        out.set(rt, "links_cut", links_cut)?;
        out.set(rt, "mcode_used", self.mcode_used)?;
        out.set(rt, "mcode_limit", self.mcode_limit)?;
        out.set(rt, "traces", self.traces)?;
        Ok(out.value())
    }
}

/// Report JIT engine counters, trace count and machine-code usage in bytes.
#[native]
fn stats(rt: &mut Rt) -> Result<StatsReport, Fault> {
    let engine = engine(rt)?;
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    Ok(StatsReport {
        counters: state.stats,
        mcode_used: state.mcode.as_ref().map_or(0, McodeArea::used),
        mcode_limit: engine.options().maxmcode(),
        traces: state.traces.len(),
    })
}

struct Instruction {
    offset: usize,
    decoded: isa::Decoded,
}

impl<L: Language> IntoReturn<L> for Instruction {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        <(usize, usize, &str, Option<u64>) as IntoReturn<L>>::into_return(
            (self.offset, self.decoded.len, self.decoded.text.as_str(), self.decoded.target),
            rt,
        )
    }
}

fn decode(data: &[u8], address: u64) -> Vec<Instruction> {
    let mut instructions = Vec::new();
    let mut offset = 0;
    while offset < data.len() {
        let decoded = isa::decode(&data[offset..], address.wrapping_add(offset as u64));
        let len = decoded.len;
        instructions.push(Instruction { offset, decoded });
        offset += len;
    }
    instructions
}

fn address_arg(value: Value) -> Result<u64, Fault> {
    if let Some(integer) = int::small(value) {
        if let Ok(address) = u64::try_from(integer) {
            return Ok(address);
        }
    } else if value.is_float() {
        let number = value.as_f64();
        // `u64::MAX` rounds up to 2^64 as a double, so the upper bound is exclusive.
        if (0.0..u64::MAX as f64).contains(&number) && number.fract() == 0.0 {
            return Ok(number as u64);
        }
    } else if int::python_object(value).is_none() {
        return Err(Fault::type_error("address must be an integer"));
    }
    Err(Fault::value("address must be an unsigned 64-bit integer"))
}

/// Decode bytes or a Uint8Array as host instructions starting at address (default 0).
/// Each entry is (offset, length, text, target), where target is absolute or absent.
#[native]
fn disasm(rt: &mut Rt, data: Value, args: &[Value]) -> Result<Vec<Instruction>, Fault> {
    engine(rt)?;
    let address = optional(args, 0).map_or(Ok(0), address_arg)?;
    if let Some(blob) = Gc::<bytes::Bytes>::downcast(data) {
        return Ok(decode(bytes::as_bytes(&blob), address));
    }
    let array = typed_array(&data).filter(|array| array.kind() == ElemKind::U8)
        .ok_or_else(|| Fault::type_error("expected bytes or Uint8Array"))?;
    let Some((data, len)) = array.byte_span() else {
        return Err(Fault::type_error("Uint8Array is detached or out of bounds"));
    };
    if len == 0 {
        return Ok(Vec::new());
    }
    if array_buffer(&array.published_buffer()).is_some_and(|buffer| buffer.is_shared()) {
        // Use the runtime's unordered element reads, not a shared Rust reference into the
        // backing storage, since another agent may write it during disassembly.
        let bytes: Vec<_> = (0..len).map(|i| array.number_at(i).as_int() as u8).collect();
        return Ok(decode(&bytes, address));
    }
    // SAFETY: this live non-shared view stays in bounds while decode runs: it cannot resize,
    // detach or collect because we neither run guest code nor allocate through the runtime.
    Ok(decode(unsafe { core::slice::from_raw_parts(data, len) }, address))
}

pub(super) const PY: &[MethodDef] = &[enabled::PY, tiers::PY, stats::PY, disasm::PY];
pub(super) const JS: &[MethodDef] = &[enabled::JS, tiers::JS, stats::JS, disasm::JS];
