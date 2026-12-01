//! An in-tree `WebAssembly` binary encoder for tests, so no external toolchain is needed.
//!
//! [`ModuleBuilder`] assembles a module section by section and hands out indices as items
//! are added; [`FuncBuilder`] encodes a function body from [`Op`]s (or raw bytes, for
//! malformed-binary tests). [`encode_module`] re-encodes a decoded [`Module`] for round trips,
//! and the `write_*` / `encode_*` helpers expose the primitive encodings.
//!
//! ```
//! use wasm::test_builder::ModuleBuilder;
//! use wasm::types::{Op, ValType::I32};
//!
//! let mut m = ModuleBuilder::new();
//! let add = m.func(&[I32, I32], &[I32], |f| {
//!     f.local_get(0).local_get(1).op(Op::I32Add);
//! });
//! m.export_func("add", add);
//! let bytes = m.build();
//! assert_eq!(&bytes[..4], b"\0asm");
//! ```

use crate::types::*;

// ─────────────────────────────────────────────────────────────────────────────
// Primitive encodings
// ─────────────────────────────────────────────────────────────────────────────

/// Appends `value` as an unsigned LEB128 (canonical, shortest form).
pub fn write_u64(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Appends `value` as an unsigned LEB128 (`u32` immediates, counts and indices).
pub fn write_u32(out: &mut Vec<u8>, value: u32) {
    write_u64(out, value.into());
}

/// Appends `value` as a signed LEB128 (canonical, shortest form).
pub fn write_i64(out: &mut Vec<u8>, mut value: i64) {
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        let sign_clear = byte & 0x40 == 0;
        if (value == 0 && sign_clear) || (value == -1 && !sign_clear) {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Appends `value` as a signed LEB128 (`i32.const` immediates).
pub fn write_i32(out: &mut Vec<u8>, value: i32) {
    write_i64(out, value.into());
}

/// Appends a length-prefixed byte vector.
pub fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_len(out, bytes.len());
    out.extend_from_slice(bytes);
}

/// Appends a length-prefixed UTF-8 name.
pub fn write_name(out: &mut Vec<u8>, name: &str) {
    write_bytes(out, name.as_bytes());
}

/// Appends a vector length (panics above `u32::MAX`, which no test module reaches).
fn write_len(out: &mut Vec<u8>, len: usize) {
    write_u32(out, u32::try_from(len).expect("vector length exceeds u32"));
}

/// Appends a section: identifier byte, `u32` byte size, contents.
pub fn write_section(out: &mut Vec<u8>, id: SectionId, contents: &[u8]) {
    out.push(id as u8);
    write_bytes(out, contents);
}

/// Appends a custom section named `name`.
pub fn write_custom_section(out: &mut Vec<u8>, name: &str, payload: &[u8]) {
    let mut contents = Vec::with_capacity(name.len() + payload.len() + 5);
    write_name(&mut contents, name);
    contents.extend_from_slice(payload);
    write_section(out, SectionId::Custom, &contents);
}

/// Appends a block type: `0x40`, a value type byte, or a type index as `s33`.
pub fn encode_block_type(out: &mut Vec<u8>, bt: BlockType) {
    match bt {
        BlockType::Empty => out.push(0x40),
        BlockType::Value(ty) => out.push(ty.to_byte()),
        BlockType::TypeIdx(idx) => write_i64(out, idx.into()),
    }
}

/// Appends limits (`0x00 min` or `0x01 min max`).
pub fn encode_limits(out: &mut Vec<u8>, limits: Limits) {
    match limits.max {
        None => {
            out.push(0x00);
            write_u32(out, limits.min);
        }
        Some(max) => {
            out.push(0x01);
            write_u32(out, limits.min);
            write_u32(out, max);
        }
    }
}

/// Appends a table type (reference type byte, limits).
pub fn encode_table_type(out: &mut Vec<u8>, ty: TableType) {
    out.push(ty.elem.to_byte());
    encode_limits(out, ty.limits);
}

/// Appends a global type (value type byte, mutability byte).
pub fn encode_global_type(out: &mut Vec<u8>, ty: GlobalType) {
    out.push(ty.val_type.to_byte());
    out.push(u8::from(ty.mutable));
}

/// Appends a function type (`0x60`, parameter vector, result vector).
pub fn encode_func_type(out: &mut Vec<u8>, ty: &FuncType) {
    out.push(0x60);
    write_len(out, ty.params.len());
    out.extend(ty.params.iter().map(|t| t.to_byte()));
    write_len(out, ty.results.len());
    out.extend(ty.results.iter().map(|t| t.to_byte()));
}

/// Appends a constant expression, including its terminating `end`.
pub fn encode_init_expr(out: &mut Vec<u8>, expr: InitExpr) {
    encode_op(out, &expr.to_op());
    out.push(0x0B);
}

/// Appends one instruction with its immediates.
pub fn encode_op(out: &mut Vec<u8>, op: &Op) {
    if let Some(byte) = op.plain_opcode() {
        out.push(byte);
        return;
    }
    if let Some((byte, memarg)) = op.mem_opcode() {
        out.push(byte);
        write_u32(out, memarg.align);
        write_u32(out, memarg.offset);
        return;
    }
    if let Some(sub) = op.prefixed_opcode() {
        out.push(PREFIX_FC);
        write_u32(out, sub);
        return;
    }
    let prefixed = |out: &mut Vec<u8>, sub: u32, imms: &[u32]| {
        out.push(PREFIX_FC);
        write_u32(out, sub);
        for &imm in imms {
            write_u32(out, imm);
        }
    };
    let indexed = |out: &mut Vec<u8>, byte: u8, idx: u32| {
        out.push(byte);
        write_u32(out, idx);
    };
    match op {
        Op::Block(bt) => {
            out.push(0x02);
            encode_block_type(out, *bt);
        }
        Op::Loop(bt) => {
            out.push(0x03);
            encode_block_type(out, *bt);
        }
        Op::If(bt) => {
            out.push(0x04);
            encode_block_type(out, *bt);
        }
        Op::Br(l) => indexed(out, 0x0C, *l),
        Op::BrIf(l) => indexed(out, 0x0D, *l),
        Op::BrTable { targets, default } => {
            out.push(0x0E);
            write_len(out, targets.len());
            for &target in targets {
                write_u32(out, target);
            }
            write_u32(out, *default);
        }
        Op::Call(f) => indexed(out, 0x10, *f),
        Op::CallIndirect {
            type_idx,
            table_idx,
        } => {
            out.push(0x11);
            write_u32(out, *type_idx);
            write_u32(out, *table_idx);
        }
        Op::RefNull(ty) => {
            out.push(0xD0);
            out.push(ty.to_byte());
        }
        Op::RefFunc(f) => indexed(out, 0xD2, *f),
        Op::SelectTyped(ty) => {
            out.push(0x1C);
            write_u32(out, 1);
            out.push(ty.to_byte());
        }
        Op::LocalGet(x) => indexed(out, 0x20, *x),
        Op::LocalSet(x) => indexed(out, 0x21, *x),
        Op::LocalTee(x) => indexed(out, 0x22, *x),
        Op::GlobalGet(x) => indexed(out, 0x23, *x),
        Op::GlobalSet(x) => indexed(out, 0x24, *x),
        Op::TableGet(x) => indexed(out, 0x25, *x),
        Op::TableSet(x) => indexed(out, 0x26, *x),
        Op::MemorySize(m) => indexed(out, 0x3F, *m),
        Op::MemoryGrow(m) => indexed(out, 0x40, *m),
        Op::I32Const(v) => {
            out.push(0x41);
            write_i32(out, *v);
        }
        Op::I64Const(v) => {
            out.push(0x42);
            write_i64(out, *v);
        }
        Op::F32Const(bits) => {
            out.push(0x43);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Op::F64Const(bits) => {
            out.push(0x44);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Op::MemoryInit { data_idx, mem_idx } => prefixed(out, 8, &[*data_idx, *mem_idx]),
        Op::DataDrop(x) => prefixed(out, 9, &[*x]),
        Op::MemoryCopy { dst, src } => prefixed(out, 10, &[*dst, *src]),
        Op::MemoryFill(m) => prefixed(out, 11, &[*m]),
        Op::TableInit {
            elem_idx,
            table_idx,
        } => prefixed(out, 12, &[*elem_idx, *table_idx]),
        Op::ElemDrop(x) => prefixed(out, 13, &[*x]),
        Op::TableCopy { dst, src } => prefixed(out, 14, &[*dst, *src]),
        Op::TableGrow(t) => prefixed(out, 15, &[*t]),
        Op::TableSize(t) => prefixed(out, 16, &[*t]),
        Op::TableFill(t) => prefixed(out, 17, &[*t]),
        Op::Simd(simd) => encode_simd(out, simd),
        _ => unreachable!("{op:?} is covered by the opcode tables"),
    }
}

/// Appends a SIMD instruction: the `0xFD` prefix, its sub-opcode, then its immediates.
pub fn encode_simd(out: &mut Vec<u8>, op: &SimdOp) {
    out.push(PREFIX_FD);
    write_u32(out, op.opcode());
    match op {
        SimdOp::V128Const(bytes) | SimdOp::I8x16Shuffle(bytes) => out.extend_from_slice(bytes),
        _ => {
            if let Some(memarg) = op.memarg() {
                write_u32(out, memarg.align);
                write_u32(out, memarg.offset);
            }
            out.extend(op.lane());
        }
    }
}

/// Appends a function body's contents (local declarations, then every instruction as
/// stored, so `body.ops` must end with [`Op::End`]), without the size prefix.
pub fn encode_body(out: &mut Vec<u8>, body: &FunctionBody) {
    write_len(out, body.locals.len());
    for group in &body.locals {
        write_u32(out, group.count);
        out.push(group.val_type.to_byte());
    }
    for op in &body.ops {
        encode_op(out, op);
    }
}

/// Encodes a decoded module back into a binary: every non-empty section in canonical order,
/// the `DataCount` section exactly when [`Module::data_count`] is set, and the `name`
/// section when it has any entries.
pub fn encode_module(module: &Module) -> Vec<u8> {
    let bodies: Vec<Vec<u8>> = module
        .bodies
        .iter()
        .map(|body| {
            let mut out = Vec::new();
            encode_body(&mut out, body);
            out
        })
        .collect();
    write_module(module, &bodies, module.data_count, &[])
}

/// Whether `op` requires the `DataCount` section.
const fn needs_data_count(op: &Op) -> bool {
    matches!(op, Op::MemoryInit { .. } | Op::DataDrop(_))
}

/// Writes the binary for `module` with pre-encoded `bodies` (contents without size prefix),
/// an optional `DataCount` value, and trailing custom sections.
fn write_module(
    module: &Module,
    bodies: &[Vec<u8>],
    data_count: Option<u32>,
    customs: &[(Box<str>, Vec<u8>)],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&VERSION);
    let mut sec = Vec::new();

    if !module.types.is_empty() {
        write_len(&mut sec, module.types.len());
        for ty in &module.types {
            encode_func_type(&mut sec, ty);
        }
        flush(&mut out, SectionId::Type, &mut sec);
    }

    if !module.imports.is_empty() {
        write_len(&mut sec, module.imports.len());
        for import in &module.imports {
            write_name(&mut sec, &import.module);
            write_name(&mut sec, &import.name);
            match import.kind {
                ImportKind::Func(ty) => {
                    sec.push(0x00);
                    write_u32(&mut sec, ty);
                }
                ImportKind::Table(ty) => {
                    sec.push(0x01);
                    encode_table_type(&mut sec, ty);
                }
                ImportKind::Memory(ty) => {
                    sec.push(0x02);
                    encode_limits(&mut sec, ty.limits);
                }
                ImportKind::Global(ty) => {
                    sec.push(0x03);
                    encode_global_type(&mut sec, ty);
                }
            }
        }
        flush(&mut out, SectionId::Import, &mut sec);
    }

    if !module.funcs.is_empty() {
        write_len(&mut sec, module.funcs.len());
        for &ty in &module.funcs {
            write_u32(&mut sec, ty);
        }
        flush(&mut out, SectionId::Function, &mut sec);
    }

    if !module.tables.is_empty() {
        write_len(&mut sec, module.tables.len());
        for &ty in &module.tables {
            encode_table_type(&mut sec, ty);
        }
        flush(&mut out, SectionId::Table, &mut sec);
    }

    if !module.memories.is_empty() {
        write_len(&mut sec, module.memories.len());
        for ty in &module.memories {
            encode_limits(&mut sec, ty.limits);
        }
        flush(&mut out, SectionId::Memory, &mut sec);
    }

    if !module.globals.is_empty() {
        write_len(&mut sec, module.globals.len());
        for global in &module.globals {
            encode_global_type(&mut sec, global.ty);
            encode_init_expr(&mut sec, global.init);
        }
        flush(&mut out, SectionId::Global, &mut sec);
    }

    if !module.exports.is_empty() {
        write_len(&mut sec, module.exports.len());
        for export in &module.exports {
            write_name(&mut sec, &export.name);
            sec.push(match export.kind {
                ExportKind::Func => 0x00,
                ExportKind::Table => 0x01,
                ExportKind::Memory => 0x02,
                ExportKind::Global => 0x03,
            });
            write_u32(&mut sec, export.index);
        }
        flush(&mut out, SectionId::Export, &mut sec);
    }

    if let Some(start) = module.start {
        write_u32(&mut sec, start);
        flush(&mut out, SectionId::Start, &mut sec);
    }

    if !module.elements.is_empty() {
        write_len(&mut sec, module.elements.len());
        for segment in &module.elements {
            encode_elem_segment(&mut sec, segment);
        }
        flush(&mut out, SectionId::Element, &mut sec);
    }

    if let Some(count) = data_count {
        write_u32(&mut sec, count);
        flush(&mut out, SectionId::DataCount, &mut sec);
    }

    if !bodies.is_empty() {
        write_len(&mut sec, bodies.len());
        for body in bodies {
            write_bytes(&mut sec, body);
        }
        flush(&mut out, SectionId::Code, &mut sec);
    }

    if !module.data.is_empty() {
        write_len(&mut sec, module.data.len());
        for segment in &module.data {
            match segment.mode {
                DataMode::Passive => sec.push(0x01),
                DataMode::Active { mem_idx: 0, offset } => {
                    sec.push(0x00);
                    encode_init_expr(&mut sec, offset);
                }
                DataMode::Active { mem_idx, offset } => {
                    sec.push(0x02);
                    write_u32(&mut sec, mem_idx);
                    encode_init_expr(&mut sec, offset);
                }
            }
            write_bytes(&mut sec, &segment.data);
        }
        flush(&mut out, SectionId::Data, &mut sec);
    }

    let names = &module.names;
    let has_names = names.module_name.is_some()
        || !names.func_names.is_empty()
        || !names.local_names.is_empty();
    if has_names {
        let mut sub = Vec::new();
        if let Some(name) = &names.module_name {
            write_name(&mut sub, name);
            flush_name_subsection(&mut sec, 0, &mut sub);
        }
        if !names.func_names.is_empty() {
            write_name_map(&mut sub, &names.func_names);
            flush_name_subsection(&mut sec, 1, &mut sub);
        }
        if !names.local_names.is_empty() {
            write_len(&mut sub, names.local_names.len());
            for (func, locals) in &names.local_names {
                write_u32(&mut sub, *func);
                write_name_map(&mut sub, locals);
            }
            flush_name_subsection(&mut sec, 2, &mut sub);
        }
        write_custom_section(&mut out, "name", &sec);
        sec.clear();
    }

    for (name, payload) in customs {
        write_custom_section(&mut out, name, payload);
    }
    out
}

/// Writes `sec` as section `id` and clears it for the next section.
fn flush(out: &mut Vec<u8>, id: SectionId, sec: &mut Vec<u8>) {
    write_section(out, id, sec);
    sec.clear();
}

/// Writes `sub` as `name` subsection `id` into `sec` and clears it.
fn flush_name_subsection(sec: &mut Vec<u8>, id: u8, sub: &mut Vec<u8>) {
    sec.push(id);
    write_bytes(sec, sub);
    sub.clear();
}

/// Writes a `name`-section name map (`vec((idx, name))`).
fn write_name_map(out: &mut Vec<u8>, map: &[(u32, Box<str>)]) {
    write_len(out, map.len());
    for (idx, name) in map {
        write_u32(out, *idx);
        write_name(out, name);
    }
}

/// Appends an element segment using the most compact of the eight encodings: function
/// indices (flags 0..=3) when every item is a function index of a `funcref` segment,
/// expressions (flags 4..=7) otherwise.
pub fn encode_elem_segment(out: &mut Vec<u8>, segment: &ElemSegment) {
    let func_indices = segment.ty == ValType::FuncRef
        && segment
            .items
            .iter()
            .all(|item| matches!(item, ElemItem::FuncIdx(_)));
    if func_indices {
        match segment.mode {
            ElemMode::Active {
                table_idx: 0,
                offset,
            } => {
                out.push(0x00);
                encode_init_expr(out, offset);
            }
            ElemMode::Passive => out.extend_from_slice(&[0x01, 0x00]),
            ElemMode::Active { table_idx, offset } => {
                out.push(0x02);
                write_u32(out, table_idx);
                encode_init_expr(out, offset);
                out.push(0x00);
            }
            ElemMode::Declarative => out.extend_from_slice(&[0x03, 0x00]),
        }
        write_len(out, segment.items.len());
        for item in &segment.items {
            if let ElemItem::FuncIdx(f) = item {
                write_u32(out, *f);
            }
        }
    } else {
        let ty = segment.ty.to_byte();
        match segment.mode {
            ElemMode::Active {
                table_idx: 0,
                offset,
            } if segment.ty == ValType::FuncRef => {
                out.push(0x04);
                encode_init_expr(out, offset);
            }
            ElemMode::Passive => out.extend_from_slice(&[0x05, ty]),
            ElemMode::Active { table_idx, offset } => {
                out.push(0x06);
                write_u32(out, table_idx);
                encode_init_expr(out, offset);
                out.push(ty);
            }
            ElemMode::Declarative => out.extend_from_slice(&[0x07, ty]),
        }
        write_len(out, segment.items.len());
        for item in &segment.items {
            let expr = match *item {
                ElemItem::FuncIdx(f) => InitExpr::RefFunc(f),
                ElemItem::Expr(expr) => expr,
            };
            encode_init_expr(out, expr);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Builders
// ─────────────────────────────────────────────────────────────────────────────

/// Whether and how [`ModuleBuilder`] writes the `DataCount` section.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum DataCountMode {
    /// Written (with the real segment count) when a body built with [`FuncBuilder`] uses
    /// `memory.init` or `data.drop`, or any passive data segment exists.
    #[default]
    Auto,
    /// Never written.
    Omit,
    /// Always written with this value (which may disagree with the data section, for
    /// malformed-module tests).
    Value(u32),
}

/// Builds a module binary section by section.
///
/// Adding methods return the new item's index in its index space; configuration methods
/// return `&mut Self` for chaining. Imports of a kind must be added before definitions of
/// that kind (imports come first in every index space); violating this panics.
#[derive(Clone, Debug, Default)]
pub struct ModuleBuilder {
    /// Everything but the code section (`module.bodies` stays empty).
    module: Module,
    /// Encoded body contents (without size prefix), one per `module.funcs` entry.
    bodies: Vec<Vec<u8>>,
    /// `DataCount` policy.
    data_count: DataCountMode,
    /// Whether a [`FuncBuilder`] body used `memory.init` or `data.drop`.
    uses_data_count: bool,
    /// Extra custom sections written after the `name` section.
    customs: Vec<(Box<str>, Vec<u8>)>,
}

impl ModuleBuilder {
    /// An empty module.
    pub fn new() -> Self {
        Self::default()
    }

    // ── Types ────────────────────────────────────────────────────────────────

    /// The index of signature `(params) -> (results)`, reusing an equal existing entry.
    pub fn type_index(&mut self, params: &[ValType], results: &[ValType]) -> u32 {
        match self
            .module
            .types
            .iter()
            .position(|ty| *ty.params == *params && *ty.results == *results)
        {
            Some(idx) => idx as u32,
            None => self.push_type(params, results),
        }
    }

    /// Appends signature `(params) -> (results)` even if an equal one exists (for tests of
    /// structural type equivalence) and returns its index.
    pub fn push_type(&mut self, params: &[ValType], results: &[ValType]) -> u32 {
        self.module.types.push(FuncType::new(params, results));
        (self.module.types.len() - 1) as u32
    }

    // ── Imports ──────────────────────────────────────────────────────────────

    /// Imports a function with the given signature; returns its function index.
    pub fn import_func(
        &mut self,
        module: &str,
        name: &str,
        params: &[ValType],
        results: &[ValType],
    ) -> u32 {
        let ty = self.type_index(params, results);
        self.import_func_type(module, name, ty)
    }

    /// Imports a function with signature `type_idx`; returns its function index.
    pub fn import_func_type(&mut self, module: &str, name: &str, type_idx: u32) -> u32 {
        assert!(
            self.module.funcs.is_empty(),
            "import functions before defining any"
        );
        self.push_import(module, name, ImportKind::Func(type_idx));
        self.module.num_imported_funcs() as u32 - 1
    }

    /// Imports a table; returns its table index.
    pub fn import_table(
        &mut self,
        module: &str,
        name: &str,
        elem: ValType,
        min: u32,
        max: Option<u32>,
    ) -> u32 {
        assert!(
            self.module.tables.is_empty(),
            "import tables before defining any"
        );
        let ty = TableType {
            elem,
            limits: Limits { min, max },
        };
        self.push_import(module, name, ImportKind::Table(ty));
        self.module.num_imported_tables() as u32 - 1
    }

    /// Imports a memory (sizes in pages); returns its memory index.
    pub fn import_memory(&mut self, module: &str, name: &str, min: u32, max: Option<u32>) -> u32 {
        assert!(
            self.module.memories.is_empty(),
            "import memories before defining any"
        );
        let ty = MemType {
            limits: Limits { min, max },
        };
        self.push_import(module, name, ImportKind::Memory(ty));
        self.module.num_imported_memories() as u32 - 1
    }

    /// Imports a global; returns its global index.
    pub fn import_global(
        &mut self,
        module: &str,
        name: &str,
        val_type: ValType,
        mutable: bool,
    ) -> u32 {
        assert!(
            self.module.globals.is_empty(),
            "import globals before defining any"
        );
        let ty = GlobalType { val_type, mutable };
        self.push_import(module, name, ImportKind::Global(ty));
        self.module.num_imported_globals() as u32 - 1
    }

    /// Appends an import entry.
    fn push_import(&mut self, module: &str, name: &str, kind: ImportKind) {
        self.module.imports.push(Import {
            module: module.into(),
            name: name.into(),
            kind,
        });
    }

    // ── Functions ────────────────────────────────────────────────────────────

    /// The function index the next defined function will get (for forward and mutually
    /// recursive calls).
    pub fn next_func_index(&self) -> u32 {
        self.module.num_funcs() as u32
    }

    /// Defines a function with signature `(params) -> (results)` whose body `build` emits
    /// (the final `end` is appended automatically); returns its function index.
    pub fn func(
        &mut self,
        params: &[ValType],
        results: &[ValType],
        build: impl FnOnce(&mut FuncBuilder),
    ) -> u32 {
        let ty = self.type_index(params, results);
        self.func_with_type(ty, build)
    }

    /// Defines a function with signature `type_idx` whose body `build` emits (the final `end`
    /// is appended automatically); returns its function index.
    pub fn func_with_type(&mut self, type_idx: u32, build: impl FnOnce(&mut FuncBuilder)) -> u32 {
        let num_params = self
            .module
            .types
            .get(type_idx as usize)
            .map_or(0, |ty| ty.params.len() as u32);
        let mut f = FuncBuilder::new(num_params);
        build(&mut f);
        self.uses_data_count |= f.uses_data_count;
        self.func_raw(type_idx, f.finish())
    }

    /// Defines a function with signature `type_idx` and verbatim body contents (local
    /// declarations followed by the expression and its `end`), for malformed-body tests;
    /// returns its function index.
    pub fn func_raw(&mut self, type_idx: u32, body: Vec<u8>) -> u32 {
        let idx = self.next_func_index();
        self.module.funcs.push(type_idx);
        self.bodies.push(body);
        idx
    }

    // ── Tables, memories, globals ────────────────────────────────────────────

    /// Defines a table; returns its table index.
    pub fn table(&mut self, elem: ValType, min: u32, max: Option<u32>) -> u32 {
        self.module.tables.push(TableType {
            elem,
            limits: Limits { min, max },
        });
        self.module.num_tables() as u32 - 1
    }

    /// Defines a memory (sizes in pages); returns its memory index.
    pub fn memory(&mut self, min: u32, max: Option<u32>) -> u32 {
        self.module.memories.push(MemType {
            limits: Limits { min, max },
        });
        self.module.num_memories() as u32 - 1
    }

    /// Defines a global; returns its global index.
    pub fn global(&mut self, val_type: ValType, mutable: bool, init: InitExpr) -> u32 {
        self.module.globals.push(GlobalDef {
            ty: GlobalType { val_type, mutable },
            init,
        });
        self.module.num_globals() as u32 - 1
    }

    // ── Exports and start ────────────────────────────────────────────────────

    /// Exports item `index` of the `kind` index space as `name`.
    pub fn export(&mut self, name: &str, kind: ExportKind, index: u32) -> &mut Self {
        self.module.exports.push(Export {
            name: name.into(),
            kind,
            index,
        });
        self
    }

    /// Exports function `index` as `name`.
    pub fn export_func(&mut self, name: &str, index: u32) -> &mut Self {
        self.export(name, ExportKind::Func, index)
    }

    /// Exports table `index` as `name`.
    pub fn export_table(&mut self, name: &str, index: u32) -> &mut Self {
        self.export(name, ExportKind::Table, index)
    }

    /// Exports memory `index` as `name`.
    pub fn export_memory(&mut self, name: &str, index: u32) -> &mut Self {
        self.export(name, ExportKind::Memory, index)
    }

    /// Exports global `index` as `name`.
    pub fn export_global(&mut self, name: &str, index: u32) -> &mut Self {
        self.export(name, ExportKind::Global, index)
    }

    /// Sets the start function.
    pub const fn start(&mut self, func_idx: u32) -> &mut Self {
        self.module.start = Some(func_idx);
        self
    }

    // ── Element and data segments ────────────────────────────────────────────

    /// Adds an element segment; returns its element index.
    pub fn elem(&mut self, segment: ElemSegment) -> u32 {
        self.module.elements.push(segment);
        (self.module.elements.len() - 1) as u32
    }

    /// Adds an active `funcref` segment writing `funcs` into `table_idx` at `offset`.
    pub fn active_elem(&mut self, table_idx: u32, offset: i32, funcs: &[u32]) -> u32 {
        self.elem(ElemSegment {
            ty: ValType::FuncRef,
            mode: ElemMode::Active {
                table_idx,
                offset: InitExpr::I32Const(offset),
            },
            items: funcs.iter().map(|&f| ElemItem::FuncIdx(f)).collect(),
        })
    }

    /// Adds a passive `funcref` segment of `funcs` (for `table.init`).
    pub fn passive_elem(&mut self, funcs: &[u32]) -> u32 {
        self.elem(ElemSegment {
            ty: ValType::FuncRef,
            mode: ElemMode::Passive,
            items: funcs.iter().map(|&f| ElemItem::FuncIdx(f)).collect(),
        })
    }

    /// Adds a declarative segment declaring `funcs` for `ref.func`.
    pub fn declare_funcs(&mut self, funcs: &[u32]) -> u32 {
        self.elem(ElemSegment {
            ty: ValType::FuncRef,
            mode: ElemMode::Declarative,
            items: funcs.iter().map(|&f| ElemItem::FuncIdx(f)).collect(),
        })
    }

    /// Adds a data segment; returns its data index.
    pub fn data(&mut self, segment: DataSegment) -> u32 {
        self.module.data.push(segment);
        (self.module.data.len() - 1) as u32
    }

    /// Adds an active segment writing `bytes` into memory `mem_idx` at `offset`.
    pub fn active_data(&mut self, mem_idx: u32, offset: i32, bytes: &[u8]) -> u32 {
        self.data(DataSegment {
            mode: DataMode::Active {
                mem_idx,
                offset: InitExpr::I32Const(offset),
            },
            data: bytes.into(),
        })
    }

    /// Adds a passive segment of `bytes` (for `memory.init`).
    pub fn passive_data(&mut self, bytes: &[u8]) -> u32 {
        self.data(DataSegment {
            mode: DataMode::Passive,
            data: bytes.into(),
        })
    }

    /// Never writes the `DataCount` section (to test that `memory.init`/`data.drop` require
    /// it).
    pub const fn omit_data_count(&mut self) -> &mut Self {
        self.data_count = DataCountMode::Omit;
        self
    }

    /// Always writes the `DataCount` section with `count`, even if it disagrees with the
    /// data section.
    pub const fn force_data_count(&mut self, count: u32) -> &mut Self {
        self.data_count = DataCountMode::Value(count);
        self
    }

    // ── Names and custom sections ────────────────────────────────────────────

    /// Sets the module name (`name` subsection 0).
    pub fn module_name(&mut self, name: &str) -> &mut Self {
        self.module.names.module_name = Some(name.into());
        self
    }

    /// Names function `func_idx` (`name` subsection 1), replacing an earlier name.
    pub fn func_name(&mut self, func_idx: u32, name: &str) -> &mut Self {
        set_name(&mut self.module.names.func_names, func_idx, name);
        self
    }

    /// Names local `local_idx` of function `func_idx` (`name` subsection 2), replacing an
    /// earlier name.
    pub fn local_name(&mut self, func_idx: u32, local_idx: u32, name: &str) -> &mut Self {
        let funcs = &mut self.module.names.local_names;
        let pos = match funcs.binary_search_by_key(&func_idx, |(idx, _)| *idx) {
            Ok(pos) => pos,
            Err(pos) => {
                funcs.insert(pos, (func_idx, Vec::new()));
                pos
            }
        };
        set_name(&mut funcs[pos].1, local_idx, name);
        self
    }

    /// Appends a custom section after all others.
    pub fn custom(&mut self, name: &str, payload: &[u8]) -> &mut Self {
        self.customs.push((name.into(), payload.to_vec()));
        self
    }

    // ── Output ───────────────────────────────────────────────────────────────

    /// The module as built so far, without function bodies (`bodies` is empty because
    /// bodies are kept encoded).
    pub const fn module(&self) -> &Module {
        &self.module
    }

    /// Encodes the binary.
    pub fn build(&self) -> Vec<u8> {
        let data_count = match self.data_count {
            DataCountMode::Auto => {
                let passive = self
                    .module
                    .data
                    .iter()
                    .any(|d| d.mode == DataMode::Passive);
                (self.uses_data_count || passive).then_some(self.module.data.len() as u32)
            }
            DataCountMode::Omit => None,
            DataCountMode::Value(count) => Some(count),
        };
        write_module(&self.module, &self.bodies, data_count, &self.customs)
    }
}

/// Inserts or replaces `(idx, name)` in a name map kept sorted by index.
fn set_name(map: &mut Vec<(u32, Box<str>)>, idx: u32, name: &str) {
    match map.binary_search_by_key(&idx, |(i, _)| *i) {
        Ok(pos) => map[pos].1 = name.into(),
        Err(pos) => map.insert(pos, (idx, name.into())),
    }
}

/// Encodes one function body. Instructions are appended in order; the body's final `end` is
/// added by [`ModuleBuilder`], so only nested blocks need explicit [`FuncBuilder::end`].
#[derive(Clone, Debug)]
pub struct FuncBuilder {
    /// Number of parameters (local indices start after them).
    num_params: u32,
    /// Declared locals, as compressed runs.
    locals: Vec<LocalGroup>,
    /// Encoded instructions so far.
    code: Vec<u8>,
    /// Whether `memory.init` or `data.drop` was emitted.
    uses_data_count: bool,
}

impl FuncBuilder {
    /// A builder for a function with `num_params` parameters.
    pub const fn new(num_params: u32) -> Self {
        Self {
            num_params,
            locals: Vec::new(),
            code: Vec::new(),
            uses_data_count: false,
        }
    }

    /// Declares one local of type `ty`; returns its local index.
    pub fn local(&mut self, ty: ValType) -> u32 {
        self.locals(1, ty)
    }

    /// Declares `count` locals of type `ty`; returns the index of the first.
    pub fn locals(&mut self, count: u32, ty: ValType) -> u32 {
        let first = self.num_params + self.locals.iter().map(|g| g.count).sum::<u32>();
        match self.locals.last_mut() {
            Some(last) if last.val_type == ty => last.count += count,
            _ => self.locals.push(LocalGroup {
                count,
                val_type: ty,
            }),
        }
        first
    }

    /// Appends one instruction.
    pub fn op(&mut self, op: Op) -> &mut Self {
        self.uses_data_count |= needs_data_count(&op);
        encode_op(&mut self.code, &op);
        self
    }

    /// Appends instructions in order.
    pub fn ops(&mut self, ops: impl IntoIterator<Item = Op>) -> &mut Self {
        for op in ops {
            self.op(op);
        }
        self
    }

    /// Appends raw bytes to the instruction stream (for malformed-body tests).
    pub fn raw(&mut self, bytes: &[u8]) -> &mut Self {
        self.code.extend_from_slice(bytes);
        self
    }

    /// `i32.const v`.
    pub fn i32_const(&mut self, v: i32) -> &mut Self {
        self.op(Op::I32Const(v))
    }

    /// `i64.const v`.
    pub fn i64_const(&mut self, v: i64) -> &mut Self {
        self.op(Op::I64Const(v))
    }

    /// `f32.const v` (bit pattern preserved, NaN payloads included).
    pub fn f32_const(&mut self, v: f32) -> &mut Self {
        self.op(Op::F32Const(v.to_bits()))
    }

    /// `f64.const v` (bit pattern preserved, NaN payloads included).
    pub fn f64_const(&mut self, v: f64) -> &mut Self {
        self.op(Op::F64Const(v.to_bits()))
    }

    /// `local.get x`.
    pub fn local_get(&mut self, x: u32) -> &mut Self {
        self.op(Op::LocalGet(x))
    }

    /// `local.set x`.
    pub fn local_set(&mut self, x: u32) -> &mut Self {
        self.op(Op::LocalSet(x))
    }

    /// `local.tee x`.
    pub fn local_tee(&mut self, x: u32) -> &mut Self {
        self.op(Op::LocalTee(x))
    }

    /// `global.get x`.
    pub fn global_get(&mut self, x: u32) -> &mut Self {
        self.op(Op::GlobalGet(x))
    }

    /// `global.set x`.
    pub fn global_set(&mut self, x: u32) -> &mut Self {
        self.op(Op::GlobalSet(x))
    }

    /// `call f`.
    pub fn call(&mut self, f: u32) -> &mut Self {
        self.op(Op::Call(f))
    }

    /// `block bt`.
    pub fn block(&mut self, bt: BlockType) -> &mut Self {
        self.op(Op::Block(bt))
    }

    /// `loop bt`.
    pub fn loop_(&mut self, bt: BlockType) -> &mut Self {
        self.op(Op::Loop(bt))
    }

    /// `if bt`.
    pub fn if_(&mut self, bt: BlockType) -> &mut Self {
        self.op(Op::If(bt))
    }

    /// `else`.
    pub fn else_(&mut self) -> &mut Self {
        self.op(Op::Else)
    }

    /// `end` of a nested block, loop or if.
    pub fn end(&mut self) -> &mut Self {
        self.op(Op::End)
    }

    /// `br l`.
    pub fn br(&mut self, l: u32) -> &mut Self {
        self.op(Op::Br(l))
    }

    /// `br_if l`.
    pub fn br_if(&mut self, l: u32) -> &mut Self {
        self.op(Op::BrIf(l))
    }

    /// The body contents: local declarations, instructions, and the final `end`.
    pub fn finish(mut self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.code.len() + 2 + 6 * self.locals.len());
        write_len(&mut out, self.locals.len());
        for group in &self.locals {
            write_u32(&mut out, group.count);
            out.push(group.val_type.to_byte());
        }
        self.code.push(0x0B);
        out.append(&mut self.code);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ValType::{F64, FuncRef, I32, I64};

    fn uleb(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_u64(&mut out, value);
        out
    }

    fn sleb(value: i64) -> Vec<u8> {
        let mut out = Vec::new();
        write_i64(&mut out, value);
        out
    }

    fn op_bytes(op: &Op) -> Vec<u8> {
        let mut out = Vec::new();
        encode_op(&mut out, op);
        out
    }

    #[test]
    fn leb128_is_canonical() {
        assert_eq!(uleb(0), [0x00]);
        assert_eq!(uleb(127), [0x7F]);
        assert_eq!(uleb(128), [0x80, 0x01]);
        assert_eq!(uleb(624_485), [0xE5, 0x8E, 0x26]);
        assert_eq!(uleb(u32::MAX.into()), [0xFF, 0xFF, 0xFF, 0xFF, 0x0F]);
        assert_eq!(sleb(0), [0x00]);
        assert_eq!(sleb(-1), [0x7F]);
        assert_eq!(sleb(63), [0x3F]);
        assert_eq!(sleb(64), [0xC0, 0x00]);
        assert_eq!(sleb(-64), [0x40]);
        assert_eq!(sleb(-65), [0xBF, 0x7F]);
        assert_eq!(sleb(-123_456), [0xC0, 0xBB, 0x78]);
        assert_eq!(sleb(i64::MIN).len(), 10);
    }

    #[test]
    fn empty_module_is_header_only() {
        assert_eq!(
            ModuleBuilder::new().build(),
            [0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00]
        );
    }

    #[test]
    fn add_module_matches_reference_encoding() {
        // (module (func (export "add") (param i32 i32) (result i32)
        //   local.get 0 local.get 1 i32.add))
        let mut m = ModuleBuilder::new();
        let add = m.func(&[I32, I32], &[I32], |f| {
            f.local_get(0).local_get(1).op(Op::I32Add);
        });
        m.export_func("add", add);
        let expected: &[u8] = &[
            0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00, // header
            0x01, 0x07, 0x01, 0x60, 0x02, 0x7F, 0x7F, 0x01, 0x7F, // type
            0x03, 0x02, 0x01, 0x00, // function
            0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00, // export
            0x0A, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6A, 0x0B, // code
        ];
        assert_eq!(m.build(), expected);
    }

    #[test]
    fn immediates_encode_per_spec() {
        assert_eq!(op_bytes(&Op::Block(BlockType::Empty)), [0x02, 0x40]);
        assert_eq!(op_bytes(&Op::Loop(BlockType::Value(I64))), [0x03, 0x7E]);
        assert_eq!(op_bytes(&Op::If(BlockType::TypeIdx(64))), [0x04, 0xC0, 0x00]);
        assert_eq!(
            op_bytes(&Op::BrTable {
                targets: [0, 1].into(),
                default: 2
            }),
            [0x0E, 0x02, 0x00, 0x01, 0x02]
        );
        assert_eq!(
            op_bytes(&Op::CallIndirect {
                type_idx: 3,
                table_idx: 0
            }),
            [0x11, 0x03, 0x00]
        );
        assert_eq!(op_bytes(&Op::SelectTyped(F64)), [0x1C, 0x01, 0x7C]);
        assert_eq!(op_bytes(&Op::RefNull(FuncRef)), [0xD0, 0x70]);
        assert_eq!(
            op_bytes(&Op::I32Load(MemArg {
                align: 2,
                offset: 128
            })),
            [0x28, 0x02, 0x80, 0x01]
        );
        assert_eq!(op_bytes(&Op::I32Const(-1)), [0x41, 0x7F]);
        assert_eq!(
            op_bytes(&Op::F32Const(1.0f32.to_bits())),
            [0x43, 0x00, 0x00, 0x80, 0x3F]
        );
        assert_eq!(op_bytes(&Op::I64TruncSatF64U), [0xFC, 0x07]);
        assert_eq!(
            op_bytes(&Op::MemoryInit {
                data_idx: 1,
                mem_idx: 0
            }),
            [0xFC, 0x08, 0x01, 0x00]
        );
        assert_eq!(
            op_bytes(&Op::TableCopy { dst: 1, src: 2 }),
            [0xFC, 0x0E, 0x01, 0x02]
        );
        assert_eq!(op_bytes(&Op::TableFill(0)), [0xFC, 0x11, 0x00]);
        assert_eq!(op_bytes(&Op::MemorySize(0)), [0x3F, 0x00]);
    }

    #[test]
    fn locals_are_grouped_and_indexed_after_params() {
        let mut f = FuncBuilder::new(2);
        assert_eq!(f.local(I32), 2);
        assert_eq!(f.locals(3, I32), 3);
        assert_eq!(f.local(F64), 6);
        assert_eq!(f.finish(), [0x02, 0x04, 0x7F, 0x01, 0x7C, 0x0B]);
    }

    #[test]
    fn data_count_written_for_bulk_memory() {
        let mut m = ModuleBuilder::new();
        m.memory(1, None);
        let seg = m.passive_data(b"hi");
        m.func(&[], &[], |f| {
            f.i32_const(0)
                .i32_const(0)
                .i32_const(2)
                .op(Op::MemoryInit {
                    data_idx: seg,
                    mem_idx: 0,
                })
                .op(Op::DataDrop(seg));
        });
        let bytes = m.build();
        let data_count = [SectionId::DataCount as u8, 0x01, 0x01];
        assert!(bytes.windows(3).any(|w| w == data_count));
        m.omit_data_count();
        assert!(!m.build().windows(3).any(|w| w == data_count));
    }

    #[test]
    fn imports_precede_definitions() {
        let mut m = ModuleBuilder::new();
        let fd_write = m.import_func(
            "wasi_snapshot_preview1",
            "fd_write",
            &[I32, I32, I32, I32],
            &[I32],
        );
        let g = m.import_global("env", "g", I64, false);
        assert_eq!(fd_write, 0);
        assert_eq!(g, 0);
        assert_eq!(m.next_func_index(), 1);
        assert_eq!(m.func(&[], &[], |_| {}), 1);
        assert_eq!(m.global(I32, true, InitExpr::I32Const(0)), 1);
        assert_eq!(m.memory(1, Some(2)), 0);
    }

    #[test]
    fn elem_segments_pick_compact_flags() {
        let encode = |segment: &ElemSegment| {
            let mut out = Vec::new();
            encode_elem_segment(&mut out, segment);
            out
        };
        let active = ElemSegment {
            ty: FuncRef,
            mode: ElemMode::Active {
                table_idx: 0,
                offset: InitExpr::I32Const(1),
            },
            items: [ElemItem::FuncIdx(5)].into(),
        };
        assert_eq!(encode(&active), [0x00, 0x41, 0x01, 0x0B, 0x01, 0x05]);
        let declared = ElemSegment {
            mode: ElemMode::Declarative,
            ..active
        };
        assert_eq!(encode(&declared), [0x03, 0x00, 0x01, 0x05]);
        let exprs = ElemSegment {
            ty: ValType::ExternRef,
            mode: ElemMode::Passive,
            items: [ElemItem::Expr(InitExpr::RefNull(ValType::ExternRef))].into(),
        };
        assert_eq!(encode(&exprs), [0x05, 0x6F, 0x01, 0xD0, 0x6F, 0x0B]);
    }

    #[test]
    fn name_section_is_last_and_sorted() {
        let mut m = ModuleBuilder::new();
        let f = m.func(&[I32], &[], |_| {});
        m.func_name(f, "f").module_name("m").local_name(f, 0, "x");
        let bytes = m.build();
        let mut tail = Vec::new();
        write_name(&mut tail, "name");
        tail.extend_from_slice(&[0x00, 0x02, 0x01, b'm']);
        tail.extend_from_slice(&[0x01, 0x04, 0x01, 0x00, 0x01, b'f']);
        tail.extend_from_slice(&[0x02, 0x06, 0x01, 0x00, 0x01, 0x00, 0x01, b'x']);
        assert!(bytes.ends_with(&tail));
    }

    #[test]
    fn encode_module_round_trips_builder_output() {
        let mut m = ModuleBuilder::new();
        m.func(&[I32], &[I32], |f| {
            f.local_get(0).i32_const(1).op(Op::I32Add);
        });
        let mut module = m.module().clone();
        module.bodies.push(FunctionBody {
            locals: Box::new([]),
            ops: [Op::LocalGet(0), Op::I32Const(1), Op::I32Add, Op::End].into(),
        });
        assert_eq!(encode_module(&module), m.build());
    }
}
