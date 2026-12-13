//! Bytecode assembly and adaptive state for `_x2` and `x2:code`.

use abi::{FUNC_SLOT, SiteKind, Value, Wide};
use compiler::disasm::{listing_line, parse, parse_instruction_at};
use compiler::{CodeFlags, CodeUnit, VerifyError};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, Name, Rt, int};
use vm::VmThread;
use vm::binding::{Export, Fault, IntoReturn, Language, exports, native};
use vm::code::{self, Code};
use vm::function::{self, Function};
use vm::js_runtime::{self, CollectionCursor};
use vm::module::{self, Module};
use vm::quicken::{DISABLED, SPECIALISED};

/// Bytecode introspection definitions exported to both languages.
pub(super) static EXPORTS: &[Export] = exports![assemble, patch, function_of, site_state];

/// Assemble a `--dump=bc` listing into a new code object.
#[native]
fn assemble(vm: &mut VmThread, text: Gc<Str>) -> Result<Gc<Code>, Fault> {
    let text = text.to_string();
    let unit = parse(&text).map_err(|error| Fault::value(error.to_string()))?;
    compiler::verify(&unit).map_err(|error| {
        let line = listing_line(&text, &error.qualname, error.pc);
        Fault::value(format!("line {line}: {error}"))
    })?;
    Ok(code::load_owned(vm, unit)?)
}

struct Edit {
    pc: u32,
    line: usize,
    text: String,
}

fn read_edits(rt: &mut Rt, value: Value, js: bool) -> Result<Vec<Edit>, Fault> {
    let mut edits = Vec::new();
    let mut add = |key, value| -> Result<(), Fault> {
        let line = edits.len() + 1;
        let pc = edit_pc(key, js).ok_or_else(|| {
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
    if js && js_runtime::is_map(rt, value) {
        let mut cursor = CollectionCursor::default();
        while let Some((key, value)) =
            js_runtime::next_collection_entry(rt, value, &mut cursor)?
        {
            add(key, value)?;
        }
    } else {
        let storage = if js {
            js_runtime::exact_js_dict(rt, value)
        } else {
            Gc::<Dict>::downcast(value)
        }
        .ok_or_else(|| Fault::type_error(if js {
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
fn patch<L: Language>(vm: &mut VmThread, code_or_fn: Value, edits: Value) -> Result<Gc<Code>, Fault> {
    let function = Gc::<Function>::exact(code_or_fn);
    let original = as_code(code_or_fn)?;
    let edits = read_edits(&mut vm.rt, edits, L::JS)?;
    code::prepare_tree(vm, original)?;
    let mut unit = code::to_unit(vm, original)
        .ok_or_else(|| Fault::value("code has constants that cannot be represented in a unit"))?;
    apply(&mut unit, &edits)?;
    compiler::verify(&unit).map_err(|error| replacement_fault(error, &edits))?;
    let code = code::load_owned(vm, unit)?;
    if let Some(function) = function {
        function::set_code(vm, function, code)?;
    }
    Ok(code)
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
#[native(frames)]
fn function_of(vm: &mut VmThread, code: Value, args: &[Value]) -> Result<Gc<Function>, Fault> {
    let code =
        Gc::<Code>::downcast(code).ok_or_else(|| Fault::type_error("expected a code object"))?;
    if args.len() > 1 {
        return Err(Fault::type_error("function_of takes at most two arguments"));
    }
    code::prepare_rt(&mut vm.rt, code)?;
    if code.free_count() != 0 {
        return Err(Fault::value("function_of requires code without free variables"));
    }
    // SAFETY: the published frame (including the sentinel) has a function slot.
    let caller = unsafe { vm::frame::header(vm.rt.thread().base, FUNC_SLOT) };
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
    let key = vm.rt.name(Name::Builtins);
    let builtins = if js {
        None
    } else {
        dict::lookup(&mut vm.rt, table, key)?
    };
    let builtins = if js {
        js_runtime::builtins_dict(vm)?
    } else if let Some(value) = builtins {
        Gc::<Module>::downcast(value)
            .map_or(value, |module| module::namespace(module).value(&vm.rt))
    } else {
        caller.map_or_else(|| vm.builtins(), |caller| caller.builtins())
    };
    Ok(function::new(vm, code, globals, builtins)?)
}

#[derive(IntoReturn)]
struct SiteReport {
    pc: u32,
    kind: &'static str,
    state: &'static str,
    warming: Option<u32>,
    misses: u32,
    respecs: u32,
    opcode: &'static str,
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
