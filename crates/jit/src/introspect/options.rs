//! Runtime switches for recording, optimisation and dumps.

use vm::VmThread;
use vm::binding::{
    Fault, Gc, IntoReturn, Language, MethodDef, Object, PyResult, Rt, Str, Value, native,
};
use vm::state::{JIT_DUMP_ASM, JIT_DUMP_BC, JIT_DUMP_IR, JIT_DUMP_TRACE};

use crate::engine::{Engine, Knobs};
use crate::opt::OptFlags;

use super::engine;

const MIB: usize = 1 << 20;
const KINDS: [(&str, u8); 4] = [
    ("ir", JIT_DUMP_IR),
    ("asm", JIT_DUMP_ASM),
    ("bc", JIT_DUMP_BC),
    ("trace", JIT_DUMP_TRACE),
];

/// Python option natives.
pub(super) const PY: &[MethodDef] = &[options::PY, opt::PY, dump::PY, retain::PY];
/// JavaScript option natives.
pub(super) const JS: &[MethodDef] = &[options::JS, opt::JS, dump::JS, retain::JS];

struct Report {
    hotloop: u16,
    hotexit: u32,
    maxmcode: usize,
    stress: bool,
    seed: u64,
    dump: u8,
    retain: u8,
    knobs: Knobs,
    flags: OptFlags,
}

impl Report {
    fn snapshot(engine: &Engine, rt: &Rt) -> Self {
        let options = engine.options();
        // SAFETY: a native's runtime is embedded in the calling VM thread.
        let hotloop = unsafe { VmThread::from_rt_ref(rt) }.config().jit_hotloop;
        Self {
            hotloop,
            hotexit: options.hotexit(),
            maxmcode: options.maxmcode(),
            stress: options.stress,
            seed: options.seed,
            dump: options.dump(),
            retain: options.retain(),
            knobs: options.knobs(),
            flags: options.opt(),
        }
    }

    fn switch(&mut self, switch: &str) -> Option<()> {
        if let Some((name, number)) = switch.split_once('=') {
            match name {
                "hotloop" => self.hotloop = number.parse::<u16>().ok().filter(|&n| n != 0)?,
                "hotexit" => self.hotexit = number.parse().ok()?,
                "maxmcode" => {
                    let mib = number.parse::<usize>().ok().filter(|n| (1..=128).contains(n))?;
                    self.maxmcode = mib * MIB;
                }
                "tracemax" => self.knobs.tracemax = Some(number.parse().ok()?),
                "sidemax" => self.knobs.sidemax = Some(number.parse().ok()?),
                "skiptrace" => self.knobs.skiptrace = Some(number.parse().ok()?),
                "fastmax" => self.knobs.fastmax = Some(number.parse().ok()?),
                "callgmax" => self.knobs.callgmax = Some(number.parse().ok()?),
                "short_nanos" => self.knobs.short_nanos = Some(number.parse().ok()?),
                "ir_picos" => self.knobs.ir_picos = Some(number.parse().ok()?),
                "trip_window" => self.knobs.trip_window = Some(number.parse().ok()?),
                _ => return None,
            }
            return Some(());
        }
        let (name, prefix) = if let Some(name) = switch.strip_prefix('+') {
            (name, Some(true))
        } else if let Some(name) = switch.strip_prefix('-') {
            (name, Some(false))
        } else {
            (switch, None)
        };
        if let Some(on) = prefix {
            if let Some((_, flag)) = OptFlags::NAMED.into_iter().find(|(pass, _)| *pass == name) {
                self.flags = if on { self.flags.with(flag) } else { self.flags.without(flag) };
                return Some(());
            }
            if name == "sink" {
                self.knobs.nosink = !on;
                return Some(());
            }
        }
        if prefix == Some(true) {
            return None;
        }
        let knob = match name {
            "noside" => &mut self.knobs.noside,
            "noentry" => &mut self.knobs.noentry,
            "nofast" => &mut self.knobs.nofast,
            "noframeside" => &mut self.knobs.noframeside,
            "nosunkside" => &mut self.knobs.nosunkside,
            "nonest" => &mut self.knobs.nonest,
            "noinline" => &mut self.knobs.noinline,
            "nosink" => &mut self.knobs.nosink,
            "nopair" => &mut self.knobs.nopair,
            "vec" => &mut self.knobs.vec,
            "noelide" => &mut self.knobs.noelide,
            "nostitch" => &mut self.knobs.nostitch,
            "nodirect" => &mut self.knobs.nodirect,
            "noreclink" => &mut self.knobs.noreclink,
            "nodeps" => &mut self.knobs.nodeps,
            _ => return None,
        };
        *knob = prefix.unwrap_or(true);
        Some(())
    }
}

impl<L: Language> IntoReturn<L> for Report {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let object = Object::<L>::new(rt)?;
        object.set(rt, "hotloop", u32::from(self.hotloop))?;
        object.set(rt, "hotexit", self.hotexit)?;
        object.set(rt, "maxmcode", self.maxmcode / MIB)?;
        object.set(rt, "stress", self.stress)?;
        object.set(rt, "seed", self.seed)?;
        object.set(rt, "dump", kind_list(self.dump))?;
        object.set(rt, "retain", kind_list(self.retain))?;
        let knobs = self.knobs;
        object.set(rt, "noside", knobs.noside)?;
        object.set(rt, "noentry", knobs.noentry)?;
        object.set(rt, "nofast", knobs.nofast)?;
        object.set(rt, "noframeside", knobs.noframeside)?;
        object.set(rt, "nosunkside", knobs.nosunkside)?;
        object.set(rt, "nonest", knobs.nonest)?;
        object.set(rt, "noinline", knobs.noinline)?;
        object.set(rt, "nosink", knobs.nosink)?;
        object.set(rt, "nopair", knobs.nopair)?;
        object.set(rt, "vec", knobs.vec)?;
        object.set(rt, "noelide", knobs.noelide)?;
        object.set(rt, "nostitch", knobs.nostitch)?;
        object.set(rt, "nodirect", knobs.nodirect)?;
        object.set(rt, "noreclink", knobs.noreclink)?;
        object.set(rt, "nodeps", knobs.nodeps)?;
        object.set(rt, "tracemax", knobs.tracemax)?;
        object.set(rt, "sidemax", knobs.sidemax)?;
        object.set(rt, "skiptrace", knobs.skiptrace)?;
        object.set(rt, "fastmax", knobs.fastmax)?;
        object.set(rt, "callgmax", knobs.callgmax)?;
        object.set(rt, "short_nanos", knobs.short_nanos)?;
        object.set(rt, "ir_picos", knobs.ir_picos)?;
        object.set(rt, "stress_seed", knobs.stress_seed)?;
        object.set(rt, "trip_window", knobs.trip_window)?;
        for (name, flag) in OptFlags::NAMED {
            object.set(rt, name, self.flags.contains(flag))?;
        }
        Ok(object.value())
    }
}

/// Returns the current thresholds, triage switches, and optimiser passes.
#[native]
fn options(rt: &mut Rt) -> Result<Report, Fault> {
    Ok(Report::snapshot(engine(rt)?, rt))
}

/// Applies switches together, or raises before changing any option if one is invalid.
/// `-sink` and `+sink` are aliases for `nosink` and `-nosink`.
/// Flush existing traces to re-record with new settings or resize the machine-code area.
#[native]
fn opt(rt: &mut Rt, switches: &[Value]) -> Result<Report, Fault> {
    let engine = engine(rt)?;
    let mut next = Report::snapshot(engine, rt);
    let hotloop = next.hotloop;
    for &value in switches {
        let switch = Gc::<Str>::downcast(value)
            .ok_or_else(|| Fault::value("JIT option switches must be strings"))?
            .to_string();
        next.switch(&switch)
            .ok_or_else(|| Fault::value(format!("invalid JIT option {switch:?}")))?;
    }
    let options = engine.options();
    options.set_hotexit(next.hotexit);
    options.set_maxmcode(next.maxmcode);
    options.set_knobs(next.knobs);
    options.set_opt(next.flags);
    if next.hotloop != hotloop {
        // SAFETY: a native's runtime is embedded in the calling VM thread.
        unsafe { VmThread::from_rt(rt) }.set_jit_hotloop(next.hotloop);
    }
    Ok(next)
}

fn kind_list(bits: u8) -> String {
    let mut kinds = String::new();
    for (kind, bit) in KINDS {
        if bits & bit != 0 {
            if !kinds.is_empty() {
                kinds.push(',');
            }
            kinds.push_str(kind);
        }
    }
    kinds
}

fn kind_mask(value: Value, allowed: u8) -> Result<u8, Fault> {
    let text = Gc::<Str>::downcast(value)
        .ok_or_else(|| Fault::type_error("JIT kinds must be a string"))?
        .to_string();
    if text.is_empty() {
        return Ok(0);
    }
    text.split(',').try_fold(0, |bits, kind| {
        KINDS.into_iter()
            .find(|&(name, bit)| name == kind && allowed & bit != 0)
            .map(|(_, bit)| bits | bit)
            .ok_or_else(|| Fault::value(format!("invalid JIT kind {kind:?}")))
    })
}

/// Replaces the comma-separated dump kinds (`ir`, `asm`, `bc`, `trace`).
#[native]
fn dump(rt: &mut Rt, kinds: Value) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let bits = kind_mask(kinds, JIT_DUMP_IR | JIT_DUMP_ASM | JIT_DUMP_BC | JIT_DUMP_TRACE)?;
    engine.options().set_dump(bits);
    Ok(())
}

/// Replaces the comma-separated kinds retained on new traces (`ir`, `asm`).
#[native]
fn retain(rt: &mut Rt, kinds: Value) -> Result<(), Fault> {
    let engine = engine(rt)?;
    engine.options().set_retain(kind_mask(kinds, JIT_DUMP_IR | JIT_DUMP_ASM)?);
    Ok(())
}
