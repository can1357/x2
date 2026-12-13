//! `_x2`: x2-native introspection: register-bytecode disassembly, code tables, live sets,
//! and the quickening, collector and code-cache counters (ADR 0031, ADR 0033).
//!
//! `dis` prints loaded code objects in the `x2 --dump=bc` format through
//! [`compiler::write_listing`]; with `adaptive=True` every site-bearing instruction also shows
//! the execution copy's (possibly quickened) opcode and its site's quickening state.
//! Everything is built as Rust text first, so the only values held across allocations are
//! the ones kept in rooted scratch slots. [`dis_view`] serves the stdlib `dis` module.
//! `run_js_main` runs a JS main as `x2 FILE` does, for tools (the micro benchmark worker)
//! that time compilation and execution separately.

mod assemble;
mod counters;
pub(crate) mod dis_view;
mod leaves;
mod sigs;

use std::fmt::{self, Write};

use abi::{Ins, Op, Operands, Value, Wide, rooted};
use compiler::{
    CellSource, CodeFlags, ExceptionEntry, FunctionSpec, IterSite, LiveCode, Text,
    live_sets as compute_live_sets, write_listing, write_membership,
};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Slot, Type, attribute, call, container, dict, int,
    intern, list, number, string, tuple,
};
use vm::VmThread;
use vm::code::listing::{CodeListing, text_of};
use vm::code::{Code, function_spec};
use vm::quicken::SiteKind as StatKind;

/// Follows `__func__`, then `__code__` or a generator's `gi_code`/`cr_code`/`ag_code`, to a
/// code object; `None` when `obj` leads to none.
fn resolve_code(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Code>>> {
    rooted(rt, 1, |rt, slots| {
        slots.set(0, obj);
        let func = intern::intern_static(rt, "__func__")?;
        if let Some(inner) = attribute::getattr_opt(rt, slots[0], func)? {
            slots.set(0, inner);
        }
        if let Some(code) = Gc::<Code>::downcast(slots[0]) {
            return Ok(Some(code));
        }
        for name in ["__code__", "gi_code", "cr_code", "ag_code"] {
            let key = intern::intern_static(rt, name)?;
            if let Some(code) = attribute::getattr_opt(rt, slots[0], key)?
                && let Some(code) = Gc::<Code>::downcast(code)
            {
                return Ok(Some(code));
            }
        }
        Ok(None)
    })
}

/// A code object or something carrying one, else `TypeError`.
fn require_code(rt: &mut Rt, function: &str, obj: Value) -> PyResult<Gc<Code>> {
    let code = resolve_code(rt, obj)?.ok_or_else(|| {
        let name = rt.type_name(obj);
        rt.raise(
            Exc::TypeError,
            format!("{function}() expected a code object or a function, not '{name}'"),
        )
    })?;
    vm::code::prepare_rt(rt, code)?;
    Ok(code)
}

/// The constant indices `MAKE_FUNCTION` reads as specs, by walking the canonical words.
fn spec_constants(canon: &[Ins]) -> Vec<usize> {
    let mut specs = Vec::new();
    let mut pc = 0;
    while pc < canon.len() {
        let Some((core, wide, prefix)) = Wide::split(&canon[pc..]) else { break };
        pc += prefix;
        let Some(op) = core.op() else { break };
        if op == Op::MAKE_FUNCTION
            && let Operands::Abc { .. } = op.info().operands
        {
            specs.push(wide.map_or_else(|| core.c(), Wide::c));
        }
        pc += op.words();
    }
    specs
}

/// Appends the `--dump=bc` listing of `code` and its nested code objects, depth-first.
fn write_code(rt: &mut Rt, out: &mut String, code: Gc<Code>, adaptive: bool) -> PyResult<()> {
    // SAFETY: this is a VM native, and `rt` is not used while `vm` borrows it.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm::code::prepare_tree(vm, code)?;
    if let Some(unit) = vm::code::to_unit(vm, code) {
        write_header(out, code, &unit, adaptive).expect("writing to a String cannot fail");
        return Ok(());
    }
    write_repr_code(rt, out, code, adaptive)
}

/// A code object rebuilt with arbitrary `co_consts` need not have an assembly representation.
fn write_repr_code(rt: &mut Rt, out: &mut String, code: Gc<Code>, adaptive: bool) -> PyResult<()> {
    write_code_alone(rt, out, code, adaptive)?;
    for &value in code.consts() {
        if let Some(child) = Gc::<Code>::downcast(value) {
            out.push('\n');
            write_repr_code(rt, out, child, adaptive)?;
        }
    }
    Ok(())
}

/// Appends the listing of `code` without the code objects among its constants.
fn write_code_alone(rt: &mut Rt, out: &mut String, code: Gc<Code>, adaptive: bool) -> PyResult<()> {
    vm::code::prepare_rt(rt, code)?;
    let specs = spec_constants(code.canon());
    let mut consts = Vec::with_capacity(code.consts().len());
    for (index, &value) in code.consts().iter().enumerate() {
        consts.push(if let Some(child) = Gc::<Code>::downcast(value) {
            format!("<code {}>", Text(&text_of(child.qualname())))
        } else if specs.contains(&index) && vm::code::is_function_spec(value) {
            function_spec(value).to_string()
        } else {
            let repr = objects::repr::repr(rt, value)?;
            text_of(repr)
        });
    }
    let listing = CodeListing::new(code, adaptive);
    write_repr_header(out, &listing, &consts).expect("writing to a String cannot fail");
    Ok(())
}

fn write_header(
    out: &mut String,
    code: Gc<Code>,
    unit: &compiler::CodeUnit,
    adaptive: bool,
) -> fmt::Result {
    if adaptive {
        compiler::disasm::write_block(out, unit, &CodeListing::new(code, true))?;
    } else {
        compiler::disasm::write_block(out, unit, unit)?;
    }
    let children = code.consts().iter().copied().filter_map(Gc::<Code>::downcast);
    for (child, unit) in children.zip(&unit.children) {
        out.push('\n');
        write_header(out, child, unit, adaptive)?;
    }
    Ok(())
}

fn write_repr_header(out: &mut String, listing: &CodeListing, consts: &[String]) -> fmt::Result {
    let code = &*listing.code();
    writeln!(
        out,
        "code {} name={} file={} line={}",
        Text(&text_of(code.qualname())),
        Text(&text_of(code.name())),
        Text(&text_of(code.filename())),
        code.first_line()
    )?;
    writeln!(
        out,
        "  flags={} argcount={} posonly={} kwonly={} nlocals={} framesize={}",
        CodeFlags::from_bits_retain(code.flags()),
        code.argcount(),
        code.posonly(),
        code.kwonly(),
        code.nlocals(),
        code.framesize()
    )?;
    if !code.slot_names().is_empty() {
        out.push_str("  slots: ");
        for (i, &name) in code.slot_names().iter().enumerate() {
            separator(out, i);
            write!(out, "r{i} {}", Text(&text_of(code.name_at(name))))?;
        }
        out.push('\n');
    }
    if !code.virtual_tuples().is_empty() {
        out.push_str("  virtual_tuples: ");
        for (i, tuple) in code.virtual_tuples().iter().enumerate() {
            separator(out, i);
            write!(out, "r{} r{} {}", tuple.slot, tuple.first, tuple.len)?;
        }
        out.push('\n');
    }
    write_membership(out, code.membership())?;
    if !code.cells().is_empty() {
        out.push_str("  cells: ");
        for (i, cell) in code.cells().iter().enumerate() {
            separator(out, i);
            write!(out, "U{i} {} ", Text(&listing.cells()[i]))?;
            match cell.source {
                CellSource::Slot(slot) => write!(out, "slot r{slot}")?,
                CellSource::LazySlot(slot) => write!(out, "lazy slot r{slot}")?,
                CellSource::Closure(index) => write!(out, "closure {index}")?,
                CellSource::Value(index) => write!(out, "value closure {index}")?,
            }
        }
        out.push('\n');
    }
    if !consts.is_empty() {
        out.push_str("  consts:\n");
        for (i, constant) in consts.iter().enumerate() {
            writeln!(out, "    K{i} = {constant}")?;
        }
    }
    out.push_str("  sites: attr ");
    for (i, name) in listing.attr_sites().iter().enumerate() {
        separator(out, i);
        write!(out, "{}", Text(name))?;
    }
    out.push_str("; global ");
    for (i, name) in listing.global_sites().iter().enumerate() {
        separator(out, i);
        write!(out, "{}", Text(name))?;
    }
    out.push_str("; call ");
    for i in 0..code.call_site_count() {
        separator(out, i);
        write!(out, "C{i}")?;
    }
    write!(out, "; item {}; iter ", code.item_site_count())?;
    for i in 0..code.iter_site_count() {
        separator(out, i);
        let purpose = match code.iter_site_kind(i) {
            IterSite::For => "for",
            IterSite::AsyncFor => "async-for",
            IterSite::YieldFrom => "yield-from",
        };
        write!(out, "T{i} {purpose}")?;
    }
    out.push('\n');
    out.push_str("  code:\n");
    write_listing(out, listing)?;
    if !code.exceptions().is_empty() {
        out.push_str("  exceptions:\n");
        for entry in code.exceptions() {
            writeln!(
                out,
                "    [{}, {}) -> {} exc r{}",
                entry.start, entry.end, entry.target, entry.exc_dst
            )?;
        }
    }
    if !code.loops().is_empty() {
        out.push_str("  loops: ");
        for (i, pc) in code.loops().iter().enumerate() {
            separator(out, i);
            write!(out, "{pc}")?;
        }
        out.push('\n');
    }
    Ok(())
}

fn separator(out: &mut String, index: usize) {
    if index != 0 {
        out.push_str(", ");
    }
}

/// Appends the disassembly of `obj` the way `dis.dis` walks objects: methods to their
/// function, functions and generators to their code, classes and modules to every member
/// that has code (sorted by name, each under `Disassembly of NAME:`).
fn disassemble_object(rt: &mut Rt, out: &mut String, obj: Value, adaptive: bool) -> PyResult<()> {
    if let Some(code) = resolve_code(rt, obj)? {
        return write_code(rt, out, code, adaptive);
    }
    let is_namespace =
        Gc::<Type>::downcast(obj).is_some() || Gc::<vm::module::Module>::downcast(obj).is_some();
    if !is_namespace {
        let name = rt.type_name(obj);
        return Err(rt.raise(
            Exc::TypeError,
            format!("don't know how to disassemble {name} objects"),
        ));
    }
    rooted(rt, 3, |rt, slots| {
        let key = intern::intern_static(rt, "__dict__")?;
        slots.set(0, attribute::getattr(rt, obj, key)?);
        let items = intern::intern_static(rt, "items")?;
        let method = attribute::getattr(rt, slots[0], items)?;
        slots.set(1, rt.call(method, &[])?);
        slots.set(1, container::iter(rt, slots[1])?);
        slots.set(2, list::from_slice(rt, &[])?);
        let members = Gc::<list::List>::exact(slots[2]).expect("a list");
        while let Some(item) = container::next(rt, slots[1])? {
            list::append(rt, members, item)?;
        }
        let mut order: Vec<(String, usize)> = (0..list::len(members))
            .filter_map(|i| {
                let pair = Gc::<tuple::Tuple>::downcast(list::item_at(members, i)?)?;
                Some((text_of(tuple::item(pair, 0)), i))
            })
            .collect();
        order.sort();
        for (name, index) in order {
            let Some(pair) = list::item_at(members, index).and_then(Gc::<tuple::Tuple>::downcast)
            else {
                continue;
            };
            let value = tuple::item(pair, 1);
            let has_code = Gc::<Type>::downcast(value).is_some()
                || Gc::<Code>::downcast(value).is_some()
                || resolve_code(rt, value)?.is_some();
            if has_code {
                writeln!(out, "Disassembly of {}:", Text(&name)).expect("String write");
                disassemble_object(rt, out, value, adaptive)?;
                out.push('\n');
            }
        }
        Ok(())
    })
}

/// Writes `text` to `file` (`sys.stdout` when `None`) with its `write` method.
fn emit(rt: &mut Rt, file: Value, text: &str) -> PyResult<()> {
    rooted(rt, 2, |rt, slots| {
        let file = if file.is_none() || file.is_unbound() {
            crate::sys::get(rt, "stdout")?
                .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stdout"))?
        } else {
            file
        };
        slots.set(0, file);
        slots.set(1, string::from_str(rt, text)?);
        let write = intern::intern_static(rt, "write")?;
        let method = attribute::getattr(rt, slots[0], write)?;
        rt.call(method, &[slots[1]])?;
        Ok(())
    })
}

/// `_x2.dis(x, *, file=None, adaptive=False)`.
fn dis(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("dis() takes 1 positional argument but {positional} were given"),
        ));
    }
    let [obj, file, adaptive] =
        crate::scope::bind(rt, "dis", args, names, ["x", "file", "adaptive"], 1)?;
    let adaptive = !adaptive.is_unbound() && objects::number::truthy(rt, adaptive)?;
    let mut out = String::new();
    disassemble_object(rt, &mut out, obj, adaptive)?;
    emit(rt, file, &out)?;
    Ok(Value::NONE)
}

/// Installs the view of x2 code into the pinned stdlib's freshly executed `dis` module
/// (ADR 0094, [`dis_view`]).
fn install_dis(rt: &mut Rt, this: Value, module: Value) -> PyResult<Value> {
    dis_view::install(rt, this, module)?;
    Ok(Value::NONE)
}

/// Builds a dict in `slots[0]`, `slots[1]` holding each value until it is inserted.
fn put(
    rt: &mut Rt,
    slots: &mut abi::RootSlots<'_>,
    key: &'static str,
    value: impl FnOnce(&mut Rt) -> PyResult<Value>,
) -> PyResult<()> {
    slots.set(1, value(rt)?);
    let key = intern::intern_static(rt, key)?;
    let target = Gc::<dict::Dict>::exact(slots[0]).expect("a dict");
    dict::setitem(rt, target, key, slots[1])
}

fn new_dict(
    rt: &mut Rt,
    fill: impl FnOnce(&mut Rt, &mut abi::RootSlots<'_>) -> PyResult<()>,
) -> PyResult<Value> {
    rooted(rt, 2, |rt, slots| {
        slots.set(0, dict::new(rt)?);
        fill(rt, slots)?;
        Ok(slots[0])
    })
}

fn int_value(rt: &mut Rt, value: impl TryInto<i64>) -> PyResult<Value> {
    let value = value.try_into().unwrap_or(i64::MAX);
    int::from_i64(rt, value)
}

/// A tuple (or list) of ints.
fn int_sequence(rt: &mut Rt, values: &[i64], as_list: bool) -> PyResult<Value> {
    rooted(rt, values.len(), |rt, slots| {
        for (slot, &value) in slots.cells().iter().zip(values) {
            slot.set(int::from_i64(rt, value)?);
        }
        if as_list {
            list::from_slice(rt, slots)
        } else {
            tuple::from_slice(rt, slots)
        }
    })
}

/// A tuple of strings.
fn str_tuple(rt: &mut Rt, values: &[String]) -> PyResult<Value> {
    rooted(rt, values.len(), |rt, slots| {
        for (slot, value) in slots.cells().iter().zip(values) {
            slot.set(string::from_str(rt, value)?);
        }
        tuple::from_slice(rt, slots)
    })
}

/// A list of tuples of ints.
fn rows_list(rt: &mut Rt, rows: &[Vec<i64>]) -> PyResult<Value> {
    rooted(rt, rows.len(), |rt, slots| {
        for (slot, row) in slots.cells().iter().zip(rows) {
            slot.set(int_sequence(rt, row, false)?);
        }
        list::from_slice(rt, slots)
    })
}

/// `_x2.code_info(code)`: the code object's frame shape and tables.
fn code_info(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    let code = require_code(rt, "code_info", obj)?;
    let specs = spec_constants(code.canon());
    let mut consts = Vec::with_capacity(code.consts().len());
    for (index, &value) in code.consts().iter().enumerate() {
        consts.push(if let Some(child) = Gc::<Code>::downcast(value) {
            format!("<code {}>", text_of(child.qualname()))
        } else if specs.contains(&index) && vm::code::is_function_spec(value) {
            function_spec(value).to_string()
        } else {
            let repr = objects::repr::repr(rt, value)?;
            text_of(repr)
        });
    }
    let names: Vec<String> = CodeListing::new(code, false).names().to_vec();
    let slots: Vec<String> = code
        .slot_names()
        .iter()
        .map(|&name| text_of(code.name_at(name)))
        .collect();
    let loops: Vec<i64> = code.loops().iter().map(|&pc| i64::from(pc)).collect();
    let exceptions: Vec<Vec<i64>> = code
        .exceptions()
        .iter()
        .map(|entry| {
            vec![
                i64::from(entry.start),
                i64::from(entry.end),
                i64::from(entry.target),
                i64::from(entry.exc_dst),
            ]
        })
        .collect();
    let tops: Vec<i64> = (0..code.canon().len() as u32)
        .map(|pc| code.live_top(pc) as i64)
        .collect();
    new_dict(rt, |rt, slots_| {
        put(rt, slots_, "name", |rt| {
            string::from_str(rt, &text_of(code.name()))
        })?;
        put(rt, slots_, "qualname", |rt| {
            string::from_str(rt, &text_of(code.qualname()))
        })?;
        put(rt, slots_, "argcount", |rt| int_value(rt, code.argcount()))?;
        put(rt, slots_, "posonlyargcount", |rt| {
            int_value(rt, code.posonly())
        })?;
        put(rt, slots_, "kwonlyargcount", |rt| {
            int_value(rt, code.kwonly())
        })?;
        put(rt, slots_, "nlocals", |rt| int_value(rt, code.nlocals()))?;
        put(rt, slots_, "framesize", |rt| {
            int_value(rt, code.framesize())
        })?;
        put(rt, slots_, "flags", |rt| int_value(rt, code.flags()))?;
        put(rt, slots_, "words", |rt| int_value(rt, code.canon().len()))?;
        put(rt, slots_, "slots", |rt| str_tuple(rt, &slots))?;
        put(rt, slots_, "constants", |rt| str_tuple(rt, &consts))?;
        put(rt, slots_, "names", |rt| str_tuple(rt, &names))?;
        put(rt, slots_, "loops", |rt| int_sequence(rt, &loops, false))?;
        put(rt, slots_, "exceptions", |rt| rows_list(rt, &exceptions))?;
        put(rt, slots_, "live_tops", |rt| int_sequence(rt, &tops, false))
    })
}

/// [`LiveCode`] over a loaded code object's canonical words and tables.
struct LoadedLive(Gc<Code>);

impl LiveCode for LoadedLive {
    fn words(&self) -> &[Ins] {
        self.0.canon()
    }

    fn nlocals(&self) -> u32 {
        self.0.nlocals() as u32
    }

    fn framesize(&self) -> u32 {
        self.0.framesize() as u32
    }

    fn exceptions(&self) -> &[ExceptionEntry] {
        self.0.exceptions()
    }

    fn loops(&self) -> &[u32] {
        self.0.loops()
    }

    fn function_spec(&self, index: u32) -> Option<FunctionSpec> {
        let value = *self.0.consts().get(index as usize)?;
        vm::code::is_function_spec(value).then(|| function_spec(value))
    }
}

/// `_x2.live_sets(code)`: `{"rows": {pc: (reg, ...)}, "loops": {pc: (reg, ...)}}`, the
/// registers live on entry to each instruction (codegen.md §1.3.2).
fn live_sets(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    let code = require_code(rt, "live_sets", obj)?;
    let Some(sets) = compute_live_sets(&LoadedLive(code)) else {
        return Err(rt.raise(Exc::SystemError, "code object has no valid live sets"));
    };
    let rows: Vec<(i64, Vec<i64>)> = (0..sets.len())
        .map(|i| {
            (
                i64::from(sets.pc(i)),
                sets.registers(i).map(i64::from).collect(),
            )
        })
        .collect();
    let loops: Vec<(i64, Vec<i64>)> = sets
        .loop_headers()
        .iter()
        .map(|&(pc, row)| (i64::from(pc), sets.registers(row).map(i64::from).collect()))
        .collect();
    new_dict(rt, |rt, slots| {
        put(rt, slots, "rows", |rt| pc_dict(rt, &rows))?;
        put(rt, slots, "loops", |rt| pc_dict(rt, &loops))
    })
}

/// `{pc: (reg, ...)}`.
fn pc_dict(rt: &mut Rt, rows: &[(i64, Vec<i64>)]) -> PyResult<Value> {
    rooted(rt, 3, |rt, slots| {
        slots.set(0, dict::new(rt)?);
        let target = Gc::<dict::Dict>::exact(slots[0]).expect("a dict");
        for (pc, registers) in rows {
            slots.set(1, int::from_i64(rt, *pc)?);
            slots.set(2, int_sequence(rt, registers, false)?);
            dict::setitem(rt, target, slots[1], slots[2])?;
        }
        Ok(slots[0])
    })
}

/// `_x2.cache_stats()`: `{"enabled": bool, KIND: {...}}` with per-kind counters when the
/// interpreter runs with `--cache-stats` (only `enabled` otherwise).
fn cache_stats(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    let stats = vm.cache_stats().cloned();
    let rt = &mut vm.rt;
    new_dict(rt, |rt, slots| {
        put(rt, slots, "enabled", |_| {
            Ok(if stats.is_some() {
                Value::TRUE
            } else {
                Value::FALSE
            })
        })?;
        let Some(stats) = stats else {
            return Ok(());
        };
        for kind in StatKind::ALL {
            let counters = stats.kinds[kind as usize];
            let hits = stats
                .quickened_executions(kind)
                .saturating_sub(counters.misses);
            put(rt, slots, kind.label(), |rt| {
                new_dict(rt, |rt, inner| {
                    put(rt, inner, "specialised", |rt| {
                        int_value(rt, counters.specialised)
                    })?;
                    put(rt, inner, "failed", |rt| int_value(rt, counters.failed))?;
                    put(rt, inner, "hits", |rt| int_value(rt, hits))?;
                    put(rt, inner, "misses", |rt| int_value(rt, counters.misses))?;
                    put(rt, inner, "despecialised", |rt| {
                        int_value(rt, counters.despecialised)
                    })?;
                    put(rt, inner, "disabled", |rt| int_value(rt, counters.disabled))
                })
            })?;
        }
        Ok(())
    })
}

/// `_x2.gc_stats()`: the collector's counters (the `--gc-stats` line's fields and more).
fn gc_stats(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let stats = rt.heap().stats();
    let fields: [(&'static str, u64); 16] = [
        ("collections", stats.collections),
        ("minor", stats.minor_collections),
        ("major", stats.major_collections),
        ("slices", stats.mark_slices),
        ("promoted", stats.promoted_objects),
        ("objects_allocated", stats.objects_allocated),
        ("bytes_allocated", stats.bytes_allocated),
        ("objects_collected", stats.objects_collected),
        ("bytes_collected", stats.bytes_collected),
        ("live_objects", stats.live_objects as u64),
        ("live_bytes", stats.live_bytes as u64),
        ("committed_bytes", stats.committed_bytes as u64),
        ("peak_committed_bytes", stats.peak_committed_bytes as u64),
        ("external_bytes", stats.external_bytes as u64),
        ("max_pause_us", stats.max_pause.as_micros() as u64),
        ("total_pause_us", stats.total_pause.as_micros() as u64),
    ];
    let histogram: Vec<i64> = stats
        .pause_histogram
        .iter()
        .map(|&count| count as i64)
        .collect();
    new_dict(rt, |rt, slots| {
        for (name, value) in fields {
            put(rt, slots, name, |rt| int_value(rt, value))?;
        }
        put(rt, slots, "pause_histogram", |rt| {
            int_sequence(rt, &histogram, true)
        })
    })
}

/// One type's row of [`heap_census`].
#[derive(Default)]
struct CensusRow {
    /// Objects of the type.
    count: i64,
    /// Bytes of their heap slots.
    bytes: i64,
    /// Bytes of the heap buffers they own (list items, dict tables).
    buffers: i64,
}

/// `_x2.heap_census()`: every allocated object counted by type, the code objects' own
/// memory, and where the heap's memory lies.
///
/// Returns `(types, code, usage)`: `types` maps a type name to `(objects, slot bytes, buffer
/// bytes)`; `code` gives the code objects' load blocks and cache arrays (outside the heap)
/// and the parts of the blocks that are instruction words, constants and position runs;
/// `usage` gives per size class `(slot bytes, arenas, used bytes)` and the large-object and
/// bookkeeping figures of [`gc::HeapUsage`].
fn heap_census(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let mut rows: std::collections::BTreeMap<String, CensusRow> = std::collections::BTreeMap::new();
    let mut code_figures = [0_usize; 6];
    {
        let heap = rt.heap();
        let rt = &*rt;
        heap.visit_objects(|object| {
            // SAFETY: allocated objects start with an initialised header.
            if unsafe { object.as_ref() }.ty().is_null() {
                // A buffer: counted with the object that owns it.
                return;
            }
            // SAFETY: the visitor yields allocated objects and nothing runs Python meanwhile.
            let value = unsafe { rt.box_object(object) };
            let row = rows.entry(rt.type_name(value).to_string()).or_default();
            row.count += 1;
            row.bytes += heap.allocated_size(object).unwrap_or(0) as i64;
            heap.visit_referents(object, |referent| {
                // SAFETY: referents the heap reports are allocated objects.
                if unsafe { referent.as_ref() }.ty().is_null() {
                    row.buffers += heap.allocated_size(referent).unwrap_or(0) as i64;
                }
            });
            if let Some(code) = Gc::<Code>::downcast(value) {
                code_figures[0] += 1;
                code_figures[1] += code.block_bytes();
                code_figures[2] += code.sites_bytes();
                code_figures[3] += code.instruction_bytes();
                code_figures[4] += size_of_val(code.consts());
                code_figures[5] += code.position_bytes();
            }
        });
    }
    let usage = rt.heap().usage();
    rooted(rt, 4, |rt, slots| {
        slots.set(0, dict::new(rt)?);
        for (name, row) in &rows {
            slots.set(2, string::from_str(rt, name)?);
            slots.set(
                3,
                int_sequence(rt, &[row.count, row.bytes, row.buffers], false)?,
            );
            let target = Gc::<dict::Dict>::exact(slots[0]).expect("a dict");
            dict::setitem(rt, target, slots[2], slots[3])?;
        }
        slots.set(
            1,
            new_dict(rt, |rt, inner| {
                let names = [
                    "objects",
                    "block_bytes",
                    "sites_bytes",
                    "instruction_bytes",
                    "constant_bytes",
                    "position_bytes",
                ];
                for (name, figure) in names.into_iter().zip(code_figures) {
                    put(rt, inner, name, |rt| int_value(rt, figure))?;
                }
                Ok(())
            })?,
        );
        slots.set(
            2,
            new_dict(rt, |rt, inner| {
                let classes: Vec<Vec<i64>> = (0..usage.class_arenas.len())
                    .map(|index| {
                        vec![
                            gc::SizeClass::from_index(index).bytes() as i64,
                            usage.class_arenas[index] as i64,
                            usage.class_used_bytes[index] as i64,
                        ]
                    })
                    .collect();
                put(rt, inner, "classes", |rt| rows_list(rt, &classes))?;
                for (name, figure) in [
                    ("large_objects", usage.large_objects),
                    ("large_bytes", usage.large_bytes),
                    ("large_cached_bytes", usage.large_cached_bytes),
                    ("side_bytes", usage.side_bytes),
                    ("collector_bytes", usage.collector_bytes),
                ] {
                    put(rt, inner, name, |rt| int_value(rt, figure))?;
                }
                Ok(())
            })?,
        );
        tuple::from_slice(rt, &slots[..3])
    })
}

/// `_x2.cpython_code(code)`: the CPython bytecode twin of a code object or function's code
/// (ADR 0181), for tools that read CPython bytecode (numba).
fn cpython_code(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    let code = require_code(rt, "cpython_code", obj)?;
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    Ok(vm::code::cpython_code(vm, code)?.value(&vm.rt))
}

/// `_x2.keep_compiled_sources()`: from now on `compile()`, `exec()` and `eval()` keep their
/// string or AST input, so `cpython_code` can twin the functions they define (ADR 0181).
fn keep_compiled_sources(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions receive the runtime of the running interpreter.
    vm::code::keep_sources(unsafe { VmThread::from_rt(rt) });
    Ok(Value::NONE)
}

/// `_x2.run_js_main(code, globals)`: runs a `JavaScript`/`TypeScript` main compiled by
/// `TsFileLoader.get_code` in the dict `globals` as `x2 FILE` does, event loop included
/// ([`vm::js_runtime::run_main`]), and with its hot thresholds
/// ([`vm::VmConfig::warm_up_for`], kept for the rest of the process); a nonzero exit code
/// raises `SystemExit`.
fn run_js_main(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (code, globals) = (args[0], args[1]);
    let code = Gc::<Code>::downcast(code)
        .filter(|code| code.has_flags(CodeFlags::JS))
        .ok_or_else(|| {
            let name = rt.type_name(code);
            rt.raise(
                Exc::TypeError,
                format!("run_js_main() expected JavaScript code, not '{name}'"),
            )
        })?;
    let globals = Gc::<dict::Dict>::downcast(globals).ok_or_else(|| {
        let name = rt.type_name(globals);
        rt.raise(
            Exc::TypeError,
            format!("run_js_main() globals must be a dict, not '{name}'"),
        )
    })?;
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm.warm_up_for_js();
    vm::js_runtime::run_main(vm, globals, code)?;
    Ok(Value::NONE)
}

/// `_x2.run_js_worker(channel)`: runs a `node:worker_threads` worker in this (sub)interpreter
/// ([`vm::js_runtime::run_worker`], ADR 0194); the parent's worker thread calls it through
/// `_interpreters.exec`.
fn run_js_worker(rt: &mut Rt, _: Value, channel: Value) -> PyResult<Value> {
    let id = if channel.is_int() { u64::try_from(channel.as_int()).ok() } else { None };
    let Some(id) = id else {
        return Err(rt.raise(Exc::TypeError, "run_js_worker() expects a channel id"));
    };
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    vm::js_runtime::run_worker(vm, id)?;
    Ok(Value::NONE)
}

/// Raises `_interpreters.InterpreterNotFoundError(f'unrecognized interpreter ID {id}')`.
fn raise_interpreter_not_found(vm: &mut VmThread, id: i64) -> objects::Raised {
    #[cfg(target_os = "emscripten")]
    {
        vm.rt
            .raise(Exc::RuntimeError, format_args!("unrecognized interpreter ID {id}"))
    }
    #[cfg(not(target_os = "emscripten"))]
    {
        let built = (|| -> PyResult<Value> {
            let namespace = crate::stdlib::interpreters::glue(vm)?;
            let key = intern::intern_static(&mut vm.rt, "InterpreterNotFoundError")?;
            let class = dict::lookup(&mut vm.rt, namespace, key)?.ok_or_else(|| {
                vm.rt
                    .raise(Exc::RuntimeError, "_interpreters lacks InterpreterNotFoundError")
            })?;
            let message = string::from_str(&mut vm.rt, &format!("unrecognized interpreter ID {id}"))?;
            call::call(&mut vm.rt, class, &[message], Value::NONE)
        })();
        match built {
            Ok(instance) => vm.rt.raise_value(instance),
            Err(raised) => raised,
        }
    }
}

/// `_x2.interrupt(id, /)`: raises `KeyboardInterrupt` in the thread running the outermost
/// active `_interpreters.exec`/`call` in interpreter `id` (ADR 0206).
fn interrupt(rt: &mut Rt, _: Value, id_obj: Value) -> PyResult<Value> {
    let has_index = id_obj.is_int_or_bool() || rt.type_of(id_obj).slot(Slot::Index).is_some();
    if !has_index {
        return Err(rt.raise(
            Exc::TypeError,
            format!("interpreter ID must be an int, got {}", rt.type_name(id_obj)),
        ));
    }
    let indexed = number::index(rt, id_obj)?;
    let Some(id) = int::to_i64(indexed) else {
        return Err(rt.raise(Exc::OverflowError, "int too big to convert"));
    };
    if id < 0 {
        return Err(rt.raise(
            Exc::ValueError,
            format!("interpreter ID must be a non-negative int, got {id}"),
        ));
    }
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    match vm::interpreters::interrupt(vm, id) {
        Ok(signalled) => Ok(Value::from_bool(signalled)),
        Err(vm::interpreters::InterruptError::Current) => Err(vm
            .rt
            .raise(Exc::RuntimeError, "cannot interrupt the current interpreter")),
        Err(vm::interpreters::InterruptError::NotFound) => Err(raise_interpreter_not_found(vm, id)),
    }
}

/// `_x2.private_os_state(*, cwd=None, environ=None)`: gives this subinterpreter its own
/// working directory and environment without mutating process libc state (ADR 0207).
fn private_os_state(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keyword_count = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keyword_count;
    if positional != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("private_os_state() takes no positional arguments ({positional} given)"),
        ));
    }
    let mut cwd = Value::NONE;
    let mut environ = Value::NONE;
    if let Some(keywords) = Gc::<tuple::Tuple>::downcast(names) {
        for index in 0..tuple::len(keywords) {
            let key = tuple::item(keywords, index);
            let value = args[positional + index];
            if crate::module::name_is(key, "cwd") {
                cwd = value;
            } else if crate::module::name_is(key, "environ") {
                environ = value;
            } else {
                let key = Gc::<string::Str>::downcast(key).expect("keyword str");
                return Err(rt.raise(
                    Exc::TypeError,
                    format!("private_os_state() got an unexpected keyword argument '{}'", *key),
                ));
            }
        }
    }
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::stdlib::posix::set_private_os_state(vm, cwd, environ)?;
    Ok(Value::NONE)
}

/// `_x2.code_cache_stats()`: this interpreter's code-cache counters (ADR 0033): modules
/// loaded from the cache, compiled because no valid entry existed, and entries written.
fn code_cache_stats(rt: &mut Rt, _: Value) -> PyResult<Value> {
    // SAFETY: native functions receive the runtime of the running interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    let stats = vm::source::code_cache_stats(vm);
    new_dict(&mut vm.rt, |rt, slots| {
        for (name, value) in [
            ("hits", stats.hits),
            ("misses", stats.misses),
            ("writes", stats.writes),
        ] {
            put(rt, slots, name, |rt| int_value(rt, value))?;
        }
        Ok(())
    })
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("dis", NativeFn::Keywords(dis)).with_doc(
        "dis($module, x, /, *, file=None, adaptive=False)\n--\n\nPrint the x2 register bytecode of a function, method, generator, code object,\nclass or module in the `x2 --dump=bc` format. With adaptive=True, show each\nsite's quickened form and cache state next to the canonical instruction.",
    ),
    MethodDef::method("_dis_get_instructions", NativeFn::Keywords(dis_view::get_instructions))
        .with_doc(
            "get_instructions(x, *, first_line=None, show_caches=None, adaptive=False)\n--\n\nIterator for the opcodes in methods, functions or code.",
        ),
    MethodDef::method("_dis_disassemble", NativeFn::Keywords(dis_view::disassemble)).with_doc(
        "disassemble(co, lasti=-1, *, file=None, show_caches=False, adaptive=False, show_offsets=False, show_positions=False)\n--\n\nDisassemble a code object.",
    ),
    MethodDef::method("_dis_bytecode_iter", NativeFn::OneArg(dis_view::bytecode_iter)).with_doc(
        "__iter__($self, /)\n--\n\nIterate over the bytecode operations as Instruction instances.",
    ),
    MethodDef::method("_dis_bytecode_dis", NativeFn::OneArg(dis_view::bytecode_dis)).with_doc(
        "dis($self, /)\n--\n\nReturn a formatted view of the bytecode operations.",
    ),
    MethodDef::method("_dis_findlabels", NativeFn::OneArg(dis_view::findlabels)).with_doc(
        "findlabels(code, /)\n--\n\nDetect all offsets in a byte code which are jump targets.",
    ),
    MethodDef::method(
        "_dis_parse_exception_table",
        NativeFn::OneArg(dis_view::parse_exception_table),
    )
    .with_doc("_parse_exception_table(code, /)\n--\n\nThe exception table entries of a code object."),
    MethodDef::method("_dis_find_imports", NativeFn::OneArg(dis_view::find_imports)).with_doc(
        "_find_imports(co, /)\n--\n\nFind import statements in the code.",
    ),
    MethodDef::method("_dis_find_store_names", NativeFn::OneArg(dis_view::find_store_names))
        .with_doc(
            "_find_store_names(co, /)\n--\n\nFind names of variables which are written in the code.",
        ),
    MethodDef::method("_install_dis", NativeFn::OneArg(install_dis)).with_doc(
        "_install_dis($module, dis, /)\n--\n\nInstall the view of x2 code into the stdlib dis module after it executes.",
    ),
    MethodDef::method("code_info", NativeFn::OneArg(code_info)).with_doc(
        "code_info($module, code, /)\n--\n\nReturn a dict describing an x2 code object: argument counts, frame size,\nslots, constants, names, loop headers, exception table and live tops.",
    ),
    MethodDef::method("live_sets", NativeFn::OneArg(live_sets)).with_doc(
        "live_sets($module, code, /)\n--\n\nReturn {'rows': {pc: registers}, 'loops': {pc: registers}}: the registers\nlive on entry to each instruction and loop header.",
    ),
    MethodDef::method("cache_stats", NativeFn::NoArgs(cache_stats)).with_doc(
        "cache_stats($module, /)\n--\n\nReturn the inline-cache counters (populated under --cache-stats).",
    ),
    MethodDef::method("gc_stats", NativeFn::NoArgs(gc_stats)).with_doc(
        "gc_stats($module, /)\n--\n\nReturn the garbage collector's counters.",
    ),
    MethodDef::method("heap_census", NativeFn::NoArgs(heap_census)).with_doc(
        "heap_census($module, /)\n--\n\nReturn (types, code, usage): objects and bytes by type, the code objects'\nown memory, and the heap's arenas by size class.",
    ),
    MethodDef::method("cpython_code", NativeFn::OneArg(cpython_code)).with_doc(
        "cpython_code($module, code, /)\n--\n\nReturn a twin of a code object (or a function's code) that runs the same x2\ncode and reports the CPython 3.15 bytecode, constants, names and tables CPython\ncompiles from the same source. Raises NotImplementedError when the source file is\nmissing or changed, or the function uses a construct without CPython bytecode yet.",
    ),
    MethodDef::method("keep_compiled_sources", NativeFn::NoArgs(keep_compiled_sources)).with_doc(
        "keep_compiled_sources($module, /)\n--\n\nFrom now on, keep the string or AST input of compile(), exec() and eval(), so\ncpython_code() can make CPython bytecode twins of the functions they define.",
    ),
    MethodDef::method(
        "run_js_main",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: run_js_main,
        },
    )
    .with_doc(
        "run_js_main($module, code, globals, /)\n--\n\nRun a JavaScript or TypeScript main compiled by TsFileLoader.get_code in the\ndict globals as `x2 FILE` does: the body, then the event loop until idle, with\nthe hot thresholds `x2 FILE` gives it (kept for the rest of the process). A\nnonzero exit code (an uncaught error, an unhandled rejection) raises SystemExit.",
    ),
    MethodDef::method("code_cache_stats", NativeFn::NoArgs(code_cache_stats)).with_doc(
        "code_cache_stats($module, /)\n--\n\nReturn {'hits', 'misses', 'writes'}: modules loaded from x2's code cache,\ncompiled because no valid entry existed, and entries written.",
    ),
    MethodDef::method("run_js_worker", NativeFn::OneArg(run_js_worker)).with_doc(
        "run_js_worker($module, channel, /)\n--\n\nRun the node:worker_threads worker of the given channel in this interpreter: its\nfile as the main program, event loop included. Its exit code and unhandled error go\nto the parent; only an unknown channel raises.",
    ),
    MethodDef::method("interrupt", NativeFn::OneArg(interrupt)).with_doc(
        "interrupt($module, id, /)\n--\n\nRaise KeyboardInterrupt in the thread running the outermost active\n_interpreters.exec/call in interpreter id. Return True if a running thread\nwas signalled, False if the interpreter is idle.",
    ),
    MethodDef::method("private_os_state", NativeFn::Keywords(private_os_state)).with_doc(
        "private_os_state($module, /, *, cwd=None, environ=None)\n--\n\nInstall (or reset) this subinterpreter's private working directory and\nenvironment without changing the process cwd or libc environ.\nRaises RuntimeError in the main interpreter.",
    ),
];

/// Creates `_x2`, x2's native introspection module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let name = intern::intern_static(&mut vm.rt, "_x2")?;
    let module = vm::module::new(&mut vm.rt, name)?.value(&vm.rt);
    let doc = string::from_str(
        &mut vm.rt,
        "x2-native introspection: register bytecode, code tables, live sets and counters.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for definition in METHODS
        .iter()
        .chain(sigs::METHODS)
        .chain(leaves::METHODS)
    {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    vm::binding::install_python(vm, module, assemble::EXPORTS)?;
    vm::binding::install_python(vm, module, counters::EXPORTS)?;
    let leaf_box = leaves::install(vm)?;
    crate::module::add(vm, module, "LeafBox", leaf_box)?;
    Ok(module)
}

/// Creates the `internal:x2` JavaScript namespace.
pub fn js_module(vm: &mut VmThread) -> PyResult<Value> {
    rooted(vm, 1, |vm, roots| {
        let namespace = dict::new(&mut vm.rt)?;
        roots.set(0, namespace);
        let target = Gc::<dict::Dict>::exact(namespace).expect("a dict");
        vm::binding::install_javascript(vm, target, assemble::EXPORTS)?;
        vm::binding::install_javascript(vm, target, counters::EXPORTS)?;
        Ok(namespace)
    })
}
