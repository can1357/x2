//! `_x2`: x2-native introspection: register-bytecode disassembly, code tables, live sets,
//! and the quickening, collector and code-cache counters (ADR 0031, ADR 0033).
//!
//! `dis` prints loaded code objects in the `x2 --dump=bc` format through
//! [`compiler::write_listing`]; with `adaptive=True` every site-bearing instruction also shows
//! the execution copy's (possibly quickened) opcode and its site's quickening state.
//! Everything is built as Rust text first, so the only values held across allocations are
//! the ones kept in rooted scratch slots.

use std::fmt::{self, Write};

use abi::{Ins, Op, Operands, Role, RootRange, SiteKind, Value, Wide};
use compiler::{
    CellSource, CodeFlags, ExceptionEntry, FunctionSpec, IterSite, Listing, LiveCode,
    PositionEntry, Text, live_sets as compute_live_sets, write_listing,
};
use objects::string::Str;
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, container, dict, int, intern,
    list, string, tuple,
};
use vm::VmThread;
use vm::code::{Code, SiteState, function_spec};
use vm::quicken::{DISABLED, SPECIALISED, SiteKind as StatKind};

/// Runs `body` with `len` scratch slots (initially `None`) the collector treats as roots.
fn rooted<R>(
    rt: &mut Rt,
    len: usize,
    body: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    let mut slots = vec![Value::NONE; len];
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: `slots` is neither moved nor resized while `range` is linked; `range` stays on
    // this frame and is unlinked below on every path.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = body(rt, &mut slots);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

/// The text of a `str` value (`""` for anything else).
fn text_of(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// Follows `__func__`, then `__code__` or a generator's `gi_code`/`cr_code`/`ag_code`, to a
/// code object; `None` when `obj` leads to none.
fn resolve_code(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Code>>> {
    rooted(rt, 1, |rt, slots| {
        slots[0] = obj;
        let func = intern::intern_static(rt, "__func__")?;
        if let Some(inner) = attribute::getattr_opt(rt, slots[0], func)? {
            slots[0] = inner;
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
    resolve_code(rt, obj)?.ok_or_else(|| {
        let name = rt.type_name(obj);
        rt.raise(
            Exc::TypeError,
            format!("{function}() expected a code object or a function, not '{name}'"),
        )
    })
}

/// A loaded code object prepared for [`write_listing`]: its symbolic names as text.
struct Loaded {
    code: Gc<Code>,
    names: Vec<String>,
    attr: Vec<String>,
    global: Vec<String>,
    cells: Vec<String>,
    adaptive: bool,
}

impl Loaded {
    fn new(code: Gc<Code>, adaptive: bool) -> Self {
        let names = Gc::<tuple::Tuple>::downcast(code.names()).map_or_else(Vec::new, |names| {
            (0..tuple::len(names))
                .map(|i| text_of(tuple::item(names, i)))
                .collect()
        });
        Self {
            names,
            attr: (0..code.attr_site_count())
                .map(|site| text_of(code.attr_name(site)))
                .collect(),
            global: (0..code.global_site_count())
                .map(|site| text_of(code.global_name(site)))
                .collect(),
            cells: code
                .cells()
                .iter()
                .map(|cell| text_of(code.name_at(cell.name)))
                .collect(),
            code,
            adaptive,
        }
    }

    /// The quickening state of site `index` of `kind` (cold for code that has not run).
    fn state(&self, kind: SiteKind, index: usize) -> Option<SiteState> {
        self.code.site_state(kind, index)
    }
}

impl Listing for Loaded {
    fn words(&self) -> &[Ins] {
        self.code.canon()
    }

    fn positions(&self) -> &[PositionEntry] {
        self.code.positions()
    }

    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result {
        let missing = String::new();
        match role {
            Role::Name => write!(f, "N'{}'", Text(self.names.get(index).unwrap_or(&missing))),
            Role::Cell => write!(
                f,
                "U{index} {}",
                Text(self.cells.get(index).unwrap_or(&missing))
            ),
            Role::Site(SiteKind::Attr) => {
                write!(f, "@{}", Text(self.attr.get(index).unwrap_or(&missing)))
            }
            Role::Site(SiteKind::Global) => {
                write!(f, "@{}", Text(self.global.get(index).unwrap_or(&missing)))
            }
            _ => Ok(()),
        }
    }

    /// With `adaptive`, `  | EXEC_OPNAME state` after every site-bearing instruction: the
    /// execution copy's opcode (the quickened form, or the canonical one) and the site's
    /// state (`specialised`, `disabled`, or `warming N` executions before the next attempt),
    /// with its miss and respecialisation counts.
    fn annotate(
        &self,
        out: &mut String,
        pc: usize,
        site: Option<(SiteKind, usize)>,
    ) -> fmt::Result {
        let (true, Some((kind, index))) = (self.adaptive, site) else {
            return Ok(());
        };
        let canon = self.code.canon();
        let core = pc + usize::from(canon[pc].op() == Some(Op::WIDE));
        let name = self.code.execution_op(core as u32).map_or("?", Op::name);
        write!(out, "  | {name}")?;
        if let Some(state) = self.state(kind, index) {
            match state.counter {
                SPECIALISED => out.push_str(" specialised"),
                DISABLED => out.push_str(" disabled"),
                counter => write!(out, " warming {counter}")?,
            }
            write!(out, " misses={} respecs={}", state.misses, state.respecs)?;
        }
        Ok(())
    }
}

/// The constant indices `MAKE_FUNCTION` reads as specs, by walking the canonical words.
fn spec_constants(canon: &[Ins]) -> Vec<usize> {
    let mut specs = Vec::new();
    let mut pc = 0;
    while pc < canon.len() {
        let prefix = (canon[pc].op() == Some(Op::WIDE)).then(|| canon[pc]);
        pc += usize::from(prefix.is_some());
        let core = canon[pc];
        let Some(op) = core.op() else { break };
        if op == Op::MAKE_FUNCTION
            && let Operands::Abc { .. } = op.info().operands
        {
            specs.push(prefix.map_or_else(|| core.c(), |prefix| Wide::new(prefix, core).c()));
        }
        pc += op.words();
    }
    specs
}

/// Appends the `--dump=bc` listing of `code` and its nested code objects, depth-first.
fn write_code(rt: &mut Rt, out: &mut String, code: Gc<Code>, adaptive: bool) -> PyResult<()> {
    write_code_alone(rt, out, code, adaptive)?;
    for &value in code.consts() {
        if let Some(child) = Gc::<Code>::downcast(value) {
            out.push('\n');
            write_code(rt, out, child, adaptive)?;
        }
    }
    Ok(())
}

/// Appends the listing of `code` without the code objects among its constants.
fn write_code_alone(
    rt: &mut Rt,
    out: &mut String,
    code: Gc<Code>,
    adaptive: bool,
) -> PyResult<()> {
    let specs = spec_constants(code.canon());
    let mut consts = Vec::with_capacity(code.consts().len());
    for (index, &value) in code.consts().iter().enumerate() {
        consts.push(if let Some(child) = Gc::<Code>::downcast(value) {
            format!("<code {}>", Text(&text_of(child.qualname())))
        } else if specs.contains(&index) && value.is_int() {
            function_spec(value).to_string()
        } else {
            let repr = objects::repr::repr(rt, value)?;
            text_of(repr)
        });
    }
    let listing = Loaded::new(code, adaptive);
    write_header(out, &listing, &consts).expect("writing to a String cannot fail");
    Ok(())
}

fn write_header(out: &mut String, listing: &Loaded, consts: &[String]) -> fmt::Result {
    let code = &*listing.code;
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
    if !code.cells().is_empty() {
        out.push_str("  cells: ");
        for (i, cell) in code.cells().iter().enumerate() {
            separator(out, i);
            write!(out, "U{i} {} ", Text(&listing.cells[i]))?;
            match cell.source {
                CellSource::Slot(slot) => write!(out, "slot r{slot}")?,
                CellSource::Closure(index) => write!(out, "closure {index}")?,
            }
        }
        out.push('\n');
    }
    if !consts.is_empty() {
        out.push_str("  consts:\n");
        for (i, constant) in consts.iter().enumerate() {
            writeln!(out, "    K{i} = {}", Text(constant))?;
        }
    }
    out.push_str("  sites: attr ");
    for (i, name) in listing.attr.iter().enumerate() {
        separator(out, i);
        write!(out, "{}", Text(name))?;
    }
    out.push_str("; global ");
    for (i, name) in listing.global.iter().enumerate() {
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
        slots[0] = attribute::getattr(rt, obj, key)?;
        let items = intern::intern_static(rt, "items")?;
        let method = attribute::getattr(rt, slots[0], items)?;
        slots[1] = rt.call(method, &[])?;
        slots[1] = container::iter(rt, slots[1])?;
        slots[2] = list::from_slice(rt, &[])?;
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
        slots[0] = if file.is_none() || file.is_unbound() {
            crate::sys::get(rt, "stdout")?
                .ok_or_else(|| rt.raise(Exc::RuntimeError, "lost sys.stdout"))?
        } else {
            file
        };
        slots[1] = string::from_str(rt, text)?;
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

/// The stdlib's `dis.disassemble(co, lasti=-1, *, file=None, show_caches=False,
/// adaptive=False, show_offsets=False, show_positions=False)` for x2 code: prints the listing
/// of `co` alone (`dis` itself recurses into nested code objects).
fn stdlib_disassemble(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("disassemble() takes from 1 to 2 positional arguments but {positional} were given"),
        ));
    }
    let [co, _lasti, file, _show_caches, adaptive, _show_offsets, _show_positions] =
        crate::scope::bind(
            rt,
            "disassemble",
            args,
            names,
            [
                "co",
                "lasti",
                "file",
                "show_caches",
                "adaptive",
                "show_offsets",
                "show_positions",
            ],
            1,
        )?;
    let code = require_code(rt, "disassemble", co)?;
    let adaptive = !adaptive.is_unbound() && objects::number::truthy(rt, adaptive)?;
    let mut out = String::new();
    write_code_alone(rt, &mut out, code, adaptive)?;
    emit(rt, file, &out)?;
    Ok(Value::NONE)
}

/// The stdlib's `dis.Bytecode.dis(self)` for x2 code: the listing of `self.codeobj` alone.
fn stdlib_bytecode_dis(rt: &mut Rt, _: Value, bytecode: Value) -> PyResult<Value> {
    let key = intern::intern_static(rt, "codeobj")?;
    let co = attribute::getattr(rt, bytecode, key)?;
    let code = require_code(rt, "dis", co)?;
    let key = intern::intern_static(rt, "adaptive")?;
    let adaptive = attribute::getattr(rt, bytecode, key)?;
    let adaptive = objects::number::truthy(rt, adaptive)?;
    let mut out = String::new();
    write_code_alone(rt, &mut out, code, adaptive)?;
    string::from_str(rt, &out)
}

/// Installs the x2 listing into the pinned stdlib's freshly executed `dis` module
/// (ADR 0081): `dis.disassemble` and `dis.Bytecode.dis` print or return `_x2` listings.
fn install_dis(rt: &mut Rt, this: Value, module: Value) -> PyResult<Value> {
    rooted(rt, 3, |rt, slots| {
        let key = intern::intern_static(rt, "_stdlib_disassemble")?;
        slots[0] = attribute::getattr(rt, this, key)?;
        let key = intern::intern_static(rt, "disassemble")?;
        attribute::setattr(rt, module, key, slots[0])?;
        // SAFETY: native functions receive the current interpreter's runtime.
        let vm = unsafe { VmThread::from_rt(rt) };
        let name = intern::intern_static(&mut vm.rt, "functools")?;
        slots[1] = vm::import::import_name(
            vm,
            name,
            Value::NONE,
            Value::NONE,
            Value::NONE,
            Value::int(0).expect("zero"),
        )?;
        let rt = &mut vm.rt;
        let key = intern::intern_static(rt, "partialmethod")?;
        slots[1] = attribute::getattr(rt, slots[1], key)?;
        let key = intern::intern_static(rt, "_stdlib_bytecode_dis")?;
        slots[0] = attribute::getattr(rt, this, key)?;
        slots[0] = rt.call(slots[1], &[slots[0]])?;
        let key = intern::intern_static(rt, "Bytecode")?;
        slots[2] = attribute::getattr(rt, module, key)?;
        let key = intern::intern_static(rt, "dis")?;
        attribute::setattr(rt, slots[2], key, slots[0])?;
        Ok(Value::NONE)
    })
}

/// Builds a dict in `slots[0]`, `slots[1]` holding each value until it is inserted.
fn put(
    rt: &mut Rt,
    slots: &mut [Value],
    key: &'static str,
    value: impl FnOnce(&mut Rt) -> PyResult<Value>,
) -> PyResult<()> {
    slots[1] = value(rt)?;
    let key = intern::intern_static(rt, key)?;
    let target = Gc::<dict::Dict>::exact(slots[0]).expect("a dict");
    dict::setitem(rt, target, key, slots[1])
}

fn new_dict(
    rt: &mut Rt,
    fill: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<()>,
) -> PyResult<Value> {
    rooted(rt, 2, |rt, slots| {
        slots[0] = dict::new(rt)?;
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
        for (slot, &value) in slots.iter_mut().zip(values) {
            *slot = int::from_i64(rt, value)?;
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
        for (slot, value) in slots.iter_mut().zip(values) {
            *slot = string::from_str(rt, value)?;
        }
        tuple::from_slice(rt, slots)
    })
}

/// A list of tuples of ints.
fn rows_list(rt: &mut Rt, rows: &[Vec<i64>]) -> PyResult<Value> {
    rooted(rt, rows.len(), |rt, slots| {
        for (slot, row) in slots.iter_mut().zip(rows) {
            *slot = int_sequence(rt, row, false)?;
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
        } else if specs.contains(&index) && value.is_int() {
            function_spec(value).to_string()
        } else {
            let repr = objects::repr::repr(rt, value)?;
            text_of(repr)
        });
    }
    let names: Vec<String> = Loaded::new(code, false).names;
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
        value.is_int().then(|| function_spec(value))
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
        slots[0] = dict::new(rt)?;
        let target = Gc::<dict::Dict>::exact(slots[0]).expect("a dict");
        for (pc, registers) in rows {
            slots[1] = int::from_i64(rt, *pc)?;
            slots[2] = int_sequence(rt, registers, false)?;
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
    let stats = *rt.heap().stats();
    let fields: [(&'static str, u64); 14] = [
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
        ("peak_committed_bytes", stats.peak_committed_bytes as u64),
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
    MethodDef::method("_stdlib_disassemble", NativeFn::Keywords(stdlib_disassemble)).with_doc(
        "disassemble(co, lasti=-1, *, file=None, show_caches=False, adaptive=False, show_offsets=False, show_positions=False)\n--\n\nDisassemble a code object.",
    ),
    MethodDef::method("_stdlib_bytecode_dis", NativeFn::OneArg(stdlib_bytecode_dis)).with_doc(
        "dis($self, /)\n--\n\nReturn a formatted view of the bytecode operations.",
    ),
    MethodDef::method("_install_dis", NativeFn::OneArg(install_dis)).with_doc(
        "_install_dis($module, dis, /)\n--\n\nInstall x2 listings into the stdlib dis module after it executes.",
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
    MethodDef::method("code_cache_stats", NativeFn::NoArgs(code_cache_stats)).with_doc(
        "code_cache_stats($module, /)\n--\n\nReturn {'hits', 'misses', 'writes'}: modules loaded from x2's code cache,\ncompiled because no valid entry existed, and entries written.",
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
    for definition in METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}
