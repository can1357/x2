//! Final layout: jump offsets, `EXTENDED_ARG`, inline caches, the line and exception tables
//! and the local-variable layout: a port of `Python/assemble.c`.

use super::flowgraph::is_terminator;
use super::linetable::Writer;
use super::opcode::{Opcode, flag};
use super::seq::{HandlerInfo, Instr, Loc, Sequence, UnitMetadata};
use super::{CodeObject, Const, flags, kind};

/// `END_SEND_OFFSET`: code units from the `SEND` to the `END_SEND` of a `yield from` loop.
const END_SEND_OFFSET: i32 = 6;

/// `CONTINUATION_BIT` of the exception table's varints.
const CONTINUATION_BIT: u8 = 64;

/// `instr_size`: code units of an instruction, `EXTENDED_ARG`s and caches included.
fn instr_size(instr: &Instr) -> i32 {
    let (opcode, oparg) = (instr.opcode, instr.oparg);
    debug_assert!(!opcode.is_pseudo());
    debug_assert!(opcode.has(flag::ARG) || oparg == 0);
    let extended_args =
        i32::from(0xFF_FFFF < oparg) + i32::from(0xFFFF < oparg) + i32::from(0xFF < oparg);
    extended_args + 1 + i32::from(opcode.caches())
}

/// `IS_BACKWARDS_JUMP_OPCODE`.
const fn is_backwards_jump(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::JUMP_BACKWARD | Opcode::JUMP_BACKWARD_NO_INTERRUPT
    )
}

/// `resolve_unconditional_jumps`: the `JUMP` pseudo-instructions take their direction.
fn resolve_unconditional_jumps(instrs: &mut [Instr]) {
    for (i, instr) in instrs.iter_mut().enumerate() {
        let is_forward = instr.oparg > i as i32;
        match instr.opcode {
            Opcode::JUMP => {
                instr.opcode = if is_forward {
                    Opcode::JUMP_FORWARD
                } else {
                    Opcode::JUMP_BACKWARD
                };
            }
            Opcode::JUMP_NO_INTERRUPT => {
                instr.opcode = if is_forward {
                    Opcode::JUMP_FORWARD
                } else {
                    Opcode::JUMP_BACKWARD_NO_INTERRUPT
                };
            }
            op => debug_assert!(!(op.has(flag::JUMP) && op.is_pseudo())),
        }
    }
}

/// `resolve_jump_offsets`: replaces jump targets (instruction indices) by relative offsets in
/// code units, repeating until no jump needs a different number of `EXTENDED_ARG`s.
fn resolve_jump_offsets(instrs: &mut [Instr]) {
    for instr in instrs.iter_mut() {
        if instr.opcode.has(flag::JUMP) {
            instr.target = instr.oparg;
        }
    }
    loop {
        let mut totsize = 0;
        for instr in instrs.iter_mut() {
            instr.offset = totsize;
            totsize += instr_size(instr);
        }
        let mut extended_arg_recompile = false;
        // Jump offsets are relative to the instruction after the jump.
        let mut offset = 0;
        for i in 0..instrs.len() {
            let isize = instr_size(&instrs[i]);
            offset += isize;
            if instrs[i].opcode.has(flag::JUMP) {
                let target_offset = instrs[instrs[i].target as usize].offset;
                let instr = &mut instrs[i];
                instr.oparg = if instr.opcode == Opcode::END_ASYNC_FOR {
                    // sys.monitoring needs to find the matching END_SEND, but the target is
                    // the SEND.
                    offset - target_offset - END_SEND_OFFSET
                } else if target_offset < offset {
                    debug_assert!(is_backwards_jump(instr.opcode));
                    offset - target_offset
                } else {
                    debug_assert!(!is_backwards_jump(instr.opcode));
                    target_offset - offset
                };
                if instr_size(instr) != isize {
                    extended_arg_recompile = true;
                }
            }
        }
        if !extended_arg_recompile {
            return;
        }
    }
}

/// `write_instr`: the code units of one instruction, with zeroed inline caches.
fn write_instr(code: &mut Vec<u8>, instr: &Instr, ilen: i32) {
    let (opcode, oparg) = (instr.opcode, instr.oparg);
    debug_assert!(!opcode.is_pseudo());
    let caches = i32::from(opcode.caches());
    let units = ilen - caches;
    debug_assert!((1..=4).contains(&units));
    for shift in (1..units).rev() {
        code.push(Opcode::EXTENDED_ARG.0 as u8);
        code.push((oparg >> (8 * shift)) as u8);
    }
    code.push(opcode.0 as u8);
    code.push(oparg as u8);
    for _ in 0..caches {
        code.extend_from_slice(&[Opcode::CACHE.0 as u8, 0]);
    }
}

/// `assemble_emit_exception_table_item`: a 6-bit-group varint, most significant group
/// first, the first byte carrying `msb`.
fn assemble_emit_exception_table_item(table: &mut Vec<u8>, value: i32, mut msb: u8) {
    debug_assert!(msb | 128 == 128 && (0..1 << 30).contains(&value));
    for shift in [24, 18, 12, 6] {
        if value >= 1 << shift {
            table.push(((value >> shift) & 0x3f) as u8 | CONTINUATION_BIT | msb);
            msb = 0;
        }
    }
    table.push((value & 0x3f) as u8 | msb);
}

/// `assemble_emit_exception_table_entry`.
fn assemble_emit_exception_table_entry(
    table: &mut Vec<u8>,
    start: i32,
    end: i32,
    handler_offset: i32,
    handler: &HandlerInfo,
) {
    debug_assert!(end > start);
    let size = end - start;
    let mut depth = handler.startdepth - 1;
    if handler.preserve_lasti {
        depth -= 1;
    }
    debug_assert!(depth >= 0);
    let depth_lasti = (depth << 1) | i32::from(handler.preserve_lasti);
    assemble_emit_exception_table_item(table, start, 1 << 7);
    assemble_emit_exception_table_item(table, size, 0);
    assemble_emit_exception_table_item(table, handler_offset, 0);
    assemble_emit_exception_table_item(table, depth_lasti, 0);
}

/// `assemble_exception_table`: one entry per run of instructions with the same handler.
fn assemble_exception_table(instrs: &[Instr]) -> Vec<u8> {
    let mut table = Vec::new();
    let mut ioffset = 0;
    let mut handler = HandlerInfo {
        label: -1,
        startdepth: -1,
        preserve_lasti: false,
    };
    let mut start = -1;
    for instr in instrs {
        if instr.handler.label != handler.label {
            if handler.label >= 0 {
                let handler_offset = instrs[handler.label as usize].offset;
                assemble_emit_exception_table_entry(
                    &mut table,
                    start,
                    ioffset,
                    handler_offset,
                    &handler,
                );
            }
            start = ioffset;
            handler = instr.handler;
        }
        ioffset += instr_size(instr);
    }
    if handler.label >= 0 {
        let handler_offset = instrs[handler.label as usize].offset;
        assemble_emit_exception_table_entry(&mut table, start, ioffset, handler_offset, &handler);
    }
    table
}

/// `assemble_location_info`: resolves `NEXT_LOCATION`s and writes the location table.
fn assemble_location_info(instrs: &mut [Instr], firstlineno: i32) -> Vec<u8> {
    for i in (0..instrs.len()).rev() {
        if instrs[i].loc == Loc::NEXT {
            instrs[i].loc = if is_terminator(instrs[i].opcode) {
                Loc::NONE
            } else {
                debug_assert!(i < instrs.len() - 1);
                instrs.get(i + 1).map_or(Loc::NONE, |next| next.loc)
            };
        }
    }
    let mut writer = Writer::new(firstlineno);
    let mut loc = Loc::NONE;
    let mut size = 0;
    for instr in instrs.iter() {
        if loc != instr.loc {
            writer.emit_location(loc, size);
            loc = instr.loc;
            size = 0;
        }
        size += instr_size(instr);
    }
    writer.emit_location(loc, size);
    writer.finish()
}

/// `assemble_emit`: the bytecode, the location table and the exception table.
fn assemble_emit(instrs: &mut [Instr], firstlineno: i32) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut code = Vec::new();
    for instr in instrs.iter() {
        write_instr(&mut code, instr, instr_size(instr));
    }
    let linetable = assemble_location_info(instrs, firstlineno);
    let exceptiontable = assemble_exception_table(instrs);
    (code, linetable, exceptiontable)
}

/// `compute_localsplus_info`: the names and kinds of the fast locals, cells and free
/// variables.
fn compute_localsplus_info(
    metadata: &UnitMetadata,
    nlocalsplus: usize,
    code_flags: u32,
) -> Vec<(Box<str>, u8)> {
    let mut localsplus: Vec<(Box<str>, u8)> = vec![(Box::from(""), 0); nlocalsplus];
    let mut set = |offset: usize, name: &str, kind: u8| {
        debug_assert!(offset < nlocalsplus);
        if let Some(slot) = localsplus.get_mut(offset) {
            *slot = (name.into(), kind);
        }
    };
    // The argument kinds; arguments fill the first part of the list.
    let argvarkinds: [(Option<u32>, u8); 6] = [
        (Some(metadata.posonlyargcount), kind::ARG_POS),
        (Some(metadata.argcount), kind::ARG_POS | kind::ARG_KW),
        (Some(metadata.kwonlyargcount), kind::ARG_KW),
        (
            Some(u32::from(code_flags & flags::VARARGS != 0)),
            kind::ARG_VAR | kind::ARG_POS,
        ),
        (
            Some(u32::from(code_flags & flags::VARKEYWORDS != 0)),
            kind::ARG_VAR | kind::ARG_KW,
        ),
        // The remaining local variables.
        (None, 0),
    ];
    let varnames = metadata.varnames.names();
    let mut pos = 0;
    let mut max = 0;
    for (count, argkind) in argvarkinds {
        max = count.map_or(usize::MAX, |count| max + count as usize);
        while pos < max && pos < varnames.len() {
            let name = &varnames[pos];
            let mut kind = kind::LOCAL | argkind;
            if metadata.fasthidden.contains_key(name) {
                kind |= kind::HIDDEN;
            }
            if metadata.cellvars.get(name).is_some() {
                kind |= kind::CELL;
            }
            set(pos, name, kind);
            pos += 1;
        }
    }
    let nlocals = varnames.len();
    // This counter mirrors the fix done in fix_cell_offsets().
    let mut numdropped = 0;
    for (index, name) in metadata.cellvars.names().iter().enumerate() {
        if metadata.varnames.get(name).is_some() {
            // Skip cells that are already covered by locals.
            numdropped += 1;
            continue;
        }
        set(index + nlocals - numdropped, name, kind::CELL);
    }
    // `u_freevars` values start after the cell variables.
    let ncellvars = metadata.cellvars.len();
    for (index, name) in metadata.freevars.names().iter().enumerate() {
        set(ncellvars + index + nlocals - numdropped, name, kind::FREE);
    }
    localsplus
}

/// `CO_ITERABLE_COROUTINE` (`Include/cpython/code.h`).
const CO_ITERABLE_COROUTINE: u32 = 0x100;
/// `GET_ITER_YIELD_FROM_NO_CHECK` (`pycore_opcode_utils.h`).
const GET_ITER_YIELD_FROM_NO_CHECK: u8 = 2;
/// `GET_ITER_YIELD_FROM_CORO_CHECK` (`pycore_opcode_utils.h`).
const GET_ITER_YIELD_FROM_CORO_CHECK: u8 = 3;

/// `fixup_getiter` (`Python/specialize.c`): the compiler cannot know whether
/// `types.coroutine()` will be applied, so a `yield from` `GET_ITER` learns at code object
/// creation whether to check for coroutines.
const fn fixup_getiter(arg: &mut u8, code_flags: u32) {
    if *arg != 0 {
        *arg = if code_flags & (flags::COROUTINE | CO_ITERABLE_COROUTINE) != 0 {
            GET_ITER_YIELD_FROM_NO_CHECK
        } else {
            GET_ITER_YIELD_FROM_CORO_CHECK
        };
    }
}

/// `_PyCode_Quicken` (`Python/specialize.c`, run by `init_code` when `_PyCode_New` builds
/// the code object) as far as `co_code` shows it: the cache counters it sets are zeroed in
/// `co_code`, the `GET_ITER` arguments it fixes are not.
fn quicken(code: &mut [u8], code_flags: u32) {
    let size = code.len() / 2;
    // The last code unit cannot have a cache, so it is not checked.
    let mut i = 0;
    while i + 1 < size {
        let opcode = Opcode(u16::from(code[2 * i]));
        if opcode == Opcode::GET_ITER {
            fixup_getiter(&mut code[2 * i + 1], code_flags);
        }
        i += 1 + usize::from(opcode.caches());
    }
}

/// `_PyAssemble_MakeCodeObject`, with the parts of `_PyCode_New` that change what the
/// code object reports (`_PyCode_Quicken`, and a stack size of 0 becoming 1).
pub(super) fn make_code_object(
    metadata: &UnitMetadata,
    consts: Vec<Const>,
    stackdepth: u32,
    mut instrs: Sequence,
    nlocalsplus: u32,
    code_flags: u32,
    filename: &str,
) -> CodeObject {
    instrs.apply_label_map();
    resolve_unconditional_jumps(&mut instrs.instrs);
    resolve_jump_offsets(&mut instrs.instrs);
    let (mut code, linetable, exceptiontable) =
        assemble_emit(&mut instrs.instrs, metadata.firstlineno);
    quicken(&mut code, code_flags);
    // `makecode`.
    let localsplus = compute_localsplus_info(metadata, nlocalsplus as usize, code_flags);
    let qualname = if metadata.qualname.is_empty() {
        &metadata.name
    } else {
        &metadata.qualname
    };
    CodeObject {
        argcount: metadata.posonlyargcount + metadata.argcount,
        posonlyargcount: metadata.posonlyargcount,
        kwonlyargcount: metadata.kwonlyargcount,
        // `_PyCode_New` never lets the stack size be zero (`types.CodeType.replace(
        // co_stacksize=0)` reports 1 as well).
        stacksize: stackdepth.max(1),
        flags: code_flags,
        code,
        consts,
        names: metadata.names.names().to_vec(),
        localsplus,
        filename: filename.into(),
        name: metadata.name.clone(),
        qualname: qualname.clone(),
        firstlineno: u32::try_from(metadata.firstlineno).unwrap_or(0),
        linetable,
        exceptiontable,
    }
}
