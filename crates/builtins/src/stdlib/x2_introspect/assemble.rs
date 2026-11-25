//! Bytecode assembly and adaptive state for `_x2` and `x2:code`.

use abi::{FUNC_SLOT, SiteKind, Value, Wide};
use compiler::disasm::{listing_line, parse, parse_instruction_at};
use compiler::{CodeFlags, CodeUnit, VerifyError};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, MethodDef, Name, PyResult, Rt, int};
use vm::VmThread;
use vm::binding::{Fault, FromArg, IntoReturn, JavaScript, Language, Object, Python, native};
use vm::code::{self, Code};
use vm::function::{self, Function};
use vm::js_runtime::{self, CollectionCursor};
use vm::module::{self, Module};
use vm::quicken::{DISABLED, SPECIALISED};

/// The Python bytecode introspection definitions.
pub(super) const PY: &[MethodDef] = &[assemble::PY, patch::PY, function_of::PY, site_state::PY];
/// The JavaScript bytecode introspection definitions.
pub(super) const JS: &[MethodDef] = &[assemble::JS, patch::JS, function_of::JS, site_state::JS];

/// Assemble a `--dump=bc` listing into a new code object.
#[native]
fn assemble(rt: &mut Rt, text: Gc<Str>) -> Result<Value, Fault> {
    let text = text.to_string();
    let unit = parse(&text).map_err(|error| Fault::value(error.to_string()))?;
    compiler::verify(&unit).map_err(|error| {
        let line = listing_line(&text, &error.qualname, error.pc);
        Fault::value(format!("line {line}: {error}"))
    })?;
    // SAFETY: the native's runtime is embedded in its running VM.
    let vm = unsafe { VmThread::from_rt(rt) };
    let code = code::load_owned(vm, unit)?;
    Ok(code.value(&vm.rt))
}

/// The caller's edit container, retaining its language's key and container conventions.
struct Edits {
    value: Value,
    js: bool,
}

impl FromArg<Python> for Edits {
    fn from_arg(_: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(Self { value, js: false })
    }
}

impl FromArg<JavaScript> for Edits {
    fn from_arg(_: &mut Rt, value: Value) -> PyResult<Self> {
        Ok(Self { value, js: true })
    }
}

struct Edit {
    pc: u32,
    line: usize,
    text: String,
}

impl Edits {
    fn read(self, rt: &mut Rt) -> Result<Vec<Edit>, Fault> {
        let mut edits = Vec::new();
        let mut add = |key, value| -> Result<(), Fault> {
            let line = edits.len() + 1;
            let pc = edit_pc(key, self.js).ok_or_else(|| {
                Fault::value(format!("line {line}: expected a non-negative word offset"))
            })?;
            let text = Gc::<Str>::downcast(value).ok_or_else(|| {
                Fault::type_error(format!("line {line}: expected instruction text at pc {pc}"))
            })?;
            edits.push(Edit {
                pc,
                line,
                text: text.to_string(),
            });
            Ok(())
        };
        if self.js && js_runtime::is_map(rt, self.value) {
            let mut cursor = CollectionCursor::default();
            while let Some((key, value)) =
                js_runtime::next_collection_entry(rt, self.value, &mut cursor)?
            {
                add(key, value)?;
            }
        } else {
            let storage = if self.js {
                js_runtime::exact_js_dict(rt, self.value)
            } else {
                Gc::<Dict>::downcast(self.value)
            }
            .ok_or_else(|| Fault::type_error(if self.js {
                "expected a plain object or Map of edits"
            } else {
                "expected a dict of edits"
            }))?;
            let mut cursor = 0;
            while let Some((key, value)) = dict::next_item(storage, &mut cursor) {
                add(key, value)?;
            }
        }
        edits.sort_unstable_by_key(|edit| (edit.pc, edit.line));
        if let Some(duplicate) = edits.windows(2).find(|pair| pair[0].pc == pair[1].pc) {
            let Edit { line, pc, .. } = &duplicate[1];
            return Err(Fault::value(format!("line {line}: duplicate edit at pc {pc}")));
        }
        Ok(edits)
    }
}

fn edit_pc(key: Value, js: bool) -> Option<u32> {
    if let Some(number) = int::to_i64(key).filter(|_| !js || key.is_int()) {
        return u32::try_from(number).ok();
    }
    if js {
        if key.is_float() {
            let number = key.as_f64();
            let pc = number as u32;
            return (f64::from(pc) == number).then_some(pc);
        }
        return Gc::<Str>::downcast(key)?.to_string().parse().ok();
    }
    None
}

fn replacement_fault(error: VerifyError, edits: &[Edit]) -> Fault {
    if let Some(pc) = error.pc
        && let Ok(i) = edits.binary_search_by_key(&pc, |edit| edit.pc)
    {
        return Fault::value(format!("line {}: {error}", edits[i].line));
    }
    let line = if edits.is_empty() { "1" } else { "1 (edits)" };
    Fault::value(format!("line {line}: {error}"))
}

/// Replace individual instructions without changing their word lengths. Returns a new
/// cold code object and rebinds `__code__` when passed a function.
/// A malformed edit can miscompile or crash the interpreter even if it passes verification.
#[native]
fn patch(rt: &mut Rt, code_or_fn: Value, edits: Edits) -> Result<Value, Fault> {
    let function = Gc::<Function>::exact(code_or_fn);
    let original = as_code(code_or_fn)?;
    let edits = edits.read(rt)?;
    // SAFETY: the native's runtime is embedded in its running VM.
    let vm = unsafe { VmThread::from_rt(rt) };
    code::prepare_tree(vm, original)?;
    let mut unit = code::to_unit(vm, original)
        .ok_or_else(|| Fault::value("code has constants that cannot be represented in a unit"))?;
    apply(&mut unit, &edits)?;
    compiler::verify(&unit).map_err(|error| replacement_fault(error, &edits))?;
    let code = code::load_owned(vm, unit)?;
    if let Some(function) = function {
        function::set_code(vm, function, code)?;
    }
    Ok(code.value(&vm.rt))
}

fn apply(unit: &mut CodeUnit, edits: &[Edit]) -> Result<(), Fault> {
    let mut pc = 0;
    for Edit { pc: at, line, text } in edits {
        let start = *at as usize;
        let not_start = || {
            Fault::value(format!("line {line}: pc {start} is not an instruction start"))
        };
        let words = |pc| {
            let (core, _, prefix) = Wide::split(unit.code.get(pc..)?)?;
            let op = core.op()?;
            let len = prefix + op.words();
            (pc + len <= unit.code.len()).then_some(len)
        };
        while pc < start {
            pc += words(pc).ok_or_else(not_start)?;
        }
        if pc != start {
            return Err(not_start());
        }
        let len = words(start).ok_or_else(not_start)?;
        let replacement = parse_instruction_at(unit, *at, text)
            .map_err(|error| Fault::value(format!("line {line}, pc {start}: {}", error.message)))?;
        if replacement.len() != len {
            return Err(Fault::value(format!(
                "line {line}: replacement at pc {start} has a different word length"
            )));
        }
        let canonical = Wide::split(&replacement)
            .and_then(|(core, _, _)| core.op())
            .is_some_and(|op| !op.is_quickened());
        if !canonical {
            return Err(Fault::value(format!(
                "line {line}: replacement at pc {start} must use a canonical opcode"
            )));
        }
        pc = start + len;
        unit.code[start..pc].copy_from_slice(&replacement);
    }
    Ok(())
}

fn as_code(value: Value) -> Result<Gc<Code>, Fault> {
    Gc::<Code>::downcast(value)
        .or_else(|| Gc::<Function>::exact(value).map(|function| function.shown_code()))
        .ok_or_else(|| Fault::type_error("expected a code object or function"))
}

/// Make a function from code without free variables, using the caller's globals by default.
#[native]
fn function_of(rt: &mut Rt, code: Value, args: &[Value]) -> Result<Value, Fault> {
    let code =
        Gc::<Code>::downcast(code).ok_or_else(|| Fault::type_error("expected a code object"))?;
    if args.len() > 1 {
        return Err(Fault::type_error("function_of takes at most two arguments"));
    }
    code::prepare_rt(rt, code)?;
    if code.free_count() != 0 {
        return Err(Fault::value("function_of requires code without free variables"));
    }
    // SAFETY: the published frame (including the sentinel) has a function slot.
    let caller = unsafe { vm::frame::header(rt.thread().base, FUNC_SLOT) };
    let caller = Gc::<Function>::exact(caller);
    let globals = args
        .first()
        .copied()
        .filter(|value| !value.is_none() && !value.is_undefined())
        .or_else(|| caller.map(|caller| caller.globals()))
        .ok_or_else(|| Fault::runtime("no caller globals"))?;
    let table = Gc::<Dict>::downcast(globals)
        .ok_or_else(|| Fault::type_error("globals must be a dict or plain object"))?;
    let js = CodeFlags::from_bits_retain(code.flags()).contains(CodeFlags::JS);
    let key = rt.name(Name::Builtins);
    let builtins = if js {
        None
    } else {
        dict::lookup(rt, table, key)?
    };
    // SAFETY: the native's runtime is embedded in its running VM.
    let vm = unsafe { VmThread::from_rt(rt) };
    let builtins = if js {
        js_runtime::builtins_dict(vm)?
    } else if let Some(value) = builtins {
        Gc::<Module>::downcast(value)
            .map_or(value, |module| module::namespace(module).value(&vm.rt))
    } else {
        caller.map_or_else(|| vm.builtins(), |caller| caller.builtins())
    };
    let function = function::new(vm, code, globals, builtins)?;
    Ok(function.value(&vm.rt))
}

struct SiteReport {
    pc: u32,
    kind: &'static str,
    state: &'static str,
    warming: Option<u32>,
    misses: u32,
    respecs: u32,
    opcode: &'static str,
}

impl<L: Language> IntoReturn<L> for SiteReport {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        let report = Object::<L>::new(rt)?;
        report.set(rt, "pc", self.pc)?;
        report.set(rt, "kind", self.kind)?;
        report.set(rt, "state", self.state)?;
        report.set(rt, "warming", self.warming)?;
        report.set(rt, "misses", self.misses)?;
        report.set(rt, "respecs", self.respecs)?;
        report.set(rt, "opcode", self.opcode)?;
        Ok(report.value())
    }
}

/// Return one adaptive-cache record for each site, in increasing word-offset order.
#[native]
fn site_state(rt: &mut Rt, code: Value) -> Result<Vec<SiteReport>, Fault> {
    let code = as_code(code)?;
    code::prepare_rt(rt, code)?;
    Ok(code.instruction_sites().map(|(pc, kind, state, op)| {
        let (label, warming) = match state.counter {
            SPECIALISED => ("specialised", None),
            DISABLED => ("disabled", None),
            counter => ("warming", Some(u32::from(counter))),
        };
        SiteReport {
            pc,
            kind: match kind {
                Some(SiteKind::Attr) => "attr",
                Some(SiteKind::Global) => "global",
                Some(SiteKind::Call) => "call",
                Some(SiteKind::Item) => "item",
                Some(SiteKind::Iter) => "iter",
                None => "binary",
            },
            state: label,
            warming,
            misses: u32::from(state.misses),
            respecs: u32::from(state.respecs),
            opcode: op.name(),
        }
    }).collect())
}
