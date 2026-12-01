//! Strict `WebAssembly` binary decoder: bytes in, [`Module`] out.
//!
//! The decoder enforces the binary format only (canonical `LEB128`, section order, sizes,
//! UTF-8 names, immediates). Type and index checks belong to the validator.

use crate::types::{
    BlockType, DataMode, DataSegment, DecodeError, ElemItem, ElemMode, ElemSegment, Export,
    ExportKind, FuncType, FunctionBody, GlobalDef, GlobalType, Import, ImportKind, InitExpr,
    Limits, LocalGroup, MAGIC, MemArg, MemType, Module, NameSection, Op, PREFIX_FC, PREFIX_FD,
    SectionId, SimdImm, SimdOp, TableType, VERSION, ValType,
};

/// Maximum number of function types.
pub const MAX_TYPES: u32 = 1_000_000;
/// Maximum number of functions (imported plus defined).
pub const MAX_FUNCS: u32 = 1_000_000;
/// Maximum number of declared locals per function body.
pub const MAX_LOCALS: u32 = 50_000;
/// Maximum number of parameters per function type.
pub const MAX_PARAMS: u32 = 1_000;
/// Maximum number of results per function type.
pub const MAX_RESULTS: u32 = 1_000;
/// Maximum number of tables (imported plus defined).
pub const MAX_TABLES: u32 = 100;
/// Maximum number of memories (imported plus defined).
pub const MAX_MEMORIES: u32 = 1;
/// Maximum memory size in 64 KiB pages (4 GiB).
pub const MAX_MEMORY_PAGES: u32 = 65_536;
/// Maximum number of non-default `br_table` targets.
pub const MAX_BR_TABLE: u32 = 100_000;

type Result<T, E = DecodeError> = core::result::Result<T, E>;

/// Cursor over `data[pos..end]`; offsets in errors are absolute within the module.
#[derive(Clone, Copy)]
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, end: data.len() }
    }

    fn err<T>(&self, message: impl Into<Box<str>>) -> Result<T> {
        Err(DecodeError::new(self.pos, message))
    }

    const fn is_empty(&self) -> bool {
        self.pos >= self.end
    }

    const fn remaining(&self) -> usize {
        self.end - self.pos
    }

    fn peek_u8(&self) -> Result<u8> {
        if self.is_empty() {
            return self.err("unexpected end of input");
        }
        Ok(self.data[self.pos])
    }

    fn read_u8(&mut self) -> Result<u8> {
        let byte = self.peek_u8()?;
        self.pos += 1;
        Ok(byte)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.remaining() {
            return self.err("unexpected end of input");
        }
        let bytes = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(bytes)
    }

    /// Splits off a sub-reader of `len` bytes and advances past it.
    fn sub(&mut self, len: usize) -> Result<Self> {
        if len > self.remaining() {
            return self.err("length out of bounds");
        }
        let sub = Self { data: self.data, pos: self.pos, end: self.pos + len };
        self.pos += len;
        Ok(sub)
    }

    fn expect_end(&self, what: &str) -> Result<()> {
        if self.is_empty() { Ok(()) } else { self.err(format!("trailing bytes in {what}")) }
    }

    /// Canonical unsigned `LEB128` of at most `bits` bits.
    fn read_uleb(&mut self, bits: u32) -> Result<u64> {
        let start = self.pos;
        let max_bytes = bits.div_ceil(7);
        let mut result = 0u64;
        let mut shift = 0u32;
        for i in 0..max_bytes {
            let byte = self.read_u8()?;
            result |= u64::from(byte & 0x7F) << shift;
            if i + 1 == max_bytes {
                let remaining = bits - shift;
                if byte & 0x80 != 0 {
                    return Err(DecodeError::new(start, "integer representation too long"));
                }
                if remaining < 7 && (byte & 0x7F) >> remaining != 0 {
                    return Err(DecodeError::new(start, "integer too large"));
                }
            } else if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Ok(result)
    }

    /// Canonical signed `LEB128` of at most `bits` bits, sign-extended to `i64`.
    fn read_sleb(&mut self, bits: u32) -> Result<i64> {
        let start = self.pos;
        let max_bytes = bits.div_ceil(7);
        let mut result = 0i64;
        let mut shift = 0u32;
        for i in 0..max_bytes {
            let byte = self.read_u8()?;
            result |= i64::from(byte & 0x7F) << shift;
            let last = i + 1 == max_bytes;
            if last {
                if byte & 0x80 != 0 {
                    return Err(DecodeError::new(start, "integer representation too long"));
                }
                // Bits `remaining - 1 ..= 6` must all equal the sign bit.
                let remaining = bits - shift;
                let mask = (0x7Fu8 << (remaining - 1)) & 0x7F;
                let high = byte & mask;
                if high != 0 && high != mask {
                    return Err(DecodeError::new(start, "integer too large"));
                }
            }
            shift += 7;
            if last || byte & 0x80 == 0 {
                if shift < 64 && byte & 0x40 != 0 {
                    result |= -1i64 << shift;
                }
                return Ok(result);
            }
        }
        Ok(result)
    }

    fn read_u32(&mut self) -> Result<u32> {
        self.read_uleb(32).map(|v| v as u32)
    }

    fn read_i32(&mut self) -> Result<i32> {
        self.read_sleb(32).map(|v| v as i32)
    }

    fn read_i64(&mut self) -> Result<i64> {
        self.read_sleb(64)
    }

    fn read_s33(&mut self) -> Result<i64> {
        self.read_sleb(33)
    }

    /// Reads a vector length, bounded by `max` and by the bytes left (each item takes at
    /// least one byte), so allocations stay proportional to the input.
    fn read_len(&mut self, max: u32, what: &str) -> Result<usize> {
        let start = self.pos;
        let len = self.read_u32()?;
        if len > max {
            return Err(DecodeError::new(start, format!("too many {what}")));
        }
        if len as usize > self.remaining() {
            return Err(DecodeError::new(start, format!("{what} count exceeds input")));
        }
        Ok(len as usize)
    }

    fn read_name(&mut self) -> Result<Box<str>> {
        let len = self.read_u32()? as usize;
        let start = self.pos;
        let bytes = self.read_bytes(len)?;
        core::str::from_utf8(bytes)
            .map(Into::into)
            .map_err(|_| DecodeError::new(start, "malformed UTF-8 encoding"))
    }

    fn read_val_type(&mut self) -> Result<ValType> {
        let byte = self.read_u8()?;
        ValType::from_byte(byte)
            .ok_or_else(|| DecodeError::new(self.pos - 1, format!("invalid value type 0x{byte:02X}")))
    }

    fn read_ref_type(&mut self) -> Result<ValType> {
        let ty = self.read_val_type()?;
        if ty.is_ref() {
            Ok(ty)
        } else {
            Err(DecodeError::new(self.pos - 1, "malformed reference type"))
        }
    }

    fn read_limits(&mut self) -> Result<Limits> {
        match self.read_u8()? {
            0x00 => Ok(Limits { min: self.read_u32()?, max: None }),
            0x01 => {
                let min = self.read_u32()?;
                let max = self.read_u32()?;
                Ok(Limits { min, max: Some(max) })
            }
            flag => Err(DecodeError::new(self.pos - 1, format!("invalid limits flag 0x{flag:02X}"))),
        }
    }

    fn read_table_type(&mut self) -> Result<TableType> {
        let elem = self.read_ref_type()?;
        let limits = self.read_limits()?;
        Ok(TableType { elem, limits })
    }

    fn read_mem_type(&mut self) -> Result<MemType> {
        let start = self.pos;
        let limits = self.read_limits()?;
        if limits.min > MAX_MEMORY_PAGES || limits.max.is_some_and(|m| m > MAX_MEMORY_PAGES) {
            return Err(DecodeError::new(start, "memory size must be at most 65536 pages (4GiB)"));
        }
        Ok(MemType { limits })
    }

    fn read_global_type(&mut self) -> Result<GlobalType> {
        let val_type = self.read_val_type()?;
        let mutable = match self.read_u8()? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::new(self.pos - 1, "malformed mutability")),
        };
        Ok(GlobalType { val_type, mutable })
    }

    fn read_init_expr(&mut self) -> Result<InitExpr> {
        let start = self.pos;
        let expr = match self.read_u8()? {
            0x41 => InitExpr::I32Const(self.read_i32()?),
            0x42 => InitExpr::I64Const(self.read_i64()?),
            0x43 => InitExpr::F32Const(self.read_f32_bits()?),
            0x44 => InitExpr::F64Const(self.read_f64_bits()?),
            0xD0 => InitExpr::RefNull(self.read_ref_type()?),
            0xD2 => InitExpr::RefFunc(self.read_u32()?),
            0x23 => InitExpr::GlobalGet(self.read_u32()?),
            PREFIX_FD if self.read_u32()? == 12 => InitExpr::V128Const(self.read_v128()?),
            _ => return Err(DecodeError::new(start, "constant expression required")),
        };
        if self.read_u8()? != 0x0B {
            return Err(DecodeError::new(self.pos - 1, "constant expression required"));
        }
        Ok(expr)
    }

    fn read_f32_bits(&mut self) -> Result<u32> {
        let b = self.read_bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_v128(&mut self) -> Result<[u8; 16]> {
        let bytes = self.read_bytes(16)?;
        Ok(*bytes.as_array().expect("read_bytes returns exactly 16 bytes"))
    }

    /// Decodes the instruction after the `0xFD` prefix at `start`.
    fn read_simd(&mut self, start: usize) -> Result<SimdOp> {
        let sub = self.read_u32()?;
        let illegal = || DecodeError::new(start, format!("illegal opcode 0xFD {sub}"));
        let op = match SimdOp::immediates(sub).ok_or_else(illegal)? {
            SimdImm::None => SimdOp::from_plain_opcode(sub),
            SimdImm::MemArg => SimdOp::from_mem_opcode(sub, self.read_memarg()?),
            SimdImm::Lane => SimdOp::from_lane_opcode(sub, self.read_u8()?),
            SimdImm::MemArgLane => {
                let memarg = self.read_memarg()?;
                SimdOp::from_mem_lane_opcode(sub, memarg, self.read_u8()?)
            }
            SimdImm::Bytes16 => {
                let bytes = self.read_v128()?;
                Some(if sub == 12 { SimdOp::V128Const(bytes) } else { SimdOp::I8x16Shuffle(bytes) })
            }
        };
        op.ok_or_else(illegal)
    }

    fn read_f64_bits(&mut self) -> Result<u64> {
        let b = self.read_bytes(8)?;
        Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    /// Reserved single-byte memory index (must be zero without multi-memory).
    fn read_mem_byte(&mut self) -> Result<u32> {
        if self.read_u8()? == 0 {
            Ok(0)
        } else {
            Err(DecodeError::new(self.pos - 1, "zero byte expected"))
        }
    }

    fn read_memarg(&mut self) -> Result<MemArg> {
        let start = self.pos;
        let align = self.read_u32()?;
        if align >= 64 {
            return Err(DecodeError::new(start, "multiple memories are not supported"));
        }
        let offset = self.read_u32()?;
        Ok(MemArg { align, offset })
    }

    fn read_block_type(&mut self) -> Result<BlockType> {
        let byte = self.peek_u8()?;
        if byte == 0x40 {
            self.pos += 1;
            return Ok(BlockType::Empty);
        }
        if let Some(ty) = ValType::from_byte(byte) {
            self.pos += 1;
            return Ok(BlockType::Value(ty));
        }
        let start = self.pos;
        let idx = self.read_s33()?;
        if idx < 0 || idx > i64::from(u32::MAX) {
            return Err(DecodeError::new(start, "malformed block type"));
        }
        Ok(BlockType::TypeIdx(idx as u32))
    }

    /// Decodes one instruction (the opcode byte included).
    fn read_op(&mut self) -> Result<Op> {
        let start = self.pos;
        let byte = self.read_u8()?;
        let op = match byte {
            0x02 => Op::Block(self.read_block_type()?),
            0x03 => Op::Loop(self.read_block_type()?),
            0x04 => Op::If(self.read_block_type()?),
            0x0C => Op::Br(self.read_u32()?),
            0x0D => Op::BrIf(self.read_u32()?),
            0x0E => {
                let n = self.read_len(MAX_BR_TABLE, "br_table targets")?;
                let mut targets = Vec::with_capacity(n);
                for _ in 0..n {
                    targets.push(self.read_u32()?);
                }
                Op::BrTable { targets: targets.into_boxed_slice(), default: self.read_u32()? }
            }
            0x10 => Op::Call(self.read_u32()?),
            0x11 => {
                let type_idx = self.read_u32()?;
                let table_idx = self.read_u32()?;
                Op::CallIndirect { type_idx, table_idx }
            }
            0x1C => {
                if self.read_u32()? != 1 {
                    return Err(DecodeError::new(start, "invalid result arity"));
                }
                Op::SelectTyped(self.read_val_type()?)
            }
            0x20 => Op::LocalGet(self.read_u32()?),
            0x21 => Op::LocalSet(self.read_u32()?),
            0x22 => Op::LocalTee(self.read_u32()?),
            0x23 => Op::GlobalGet(self.read_u32()?),
            0x24 => Op::GlobalSet(self.read_u32()?),
            0x25 => Op::TableGet(self.read_u32()?),
            0x26 => Op::TableSet(self.read_u32()?),
            0x28..=0x3E => {
                let memarg = self.read_memarg()?;
                return Op::from_mem_opcode(byte, memarg)
                    .ok_or_else(|| DecodeError::new(start, format!("illegal opcode 0x{byte:02X}")));
            }
            0x3F => Op::MemorySize(self.read_mem_byte()?),
            0x40 => Op::MemoryGrow(self.read_mem_byte()?),
            0x41 => Op::I32Const(self.read_i32()?),
            0x42 => Op::I64Const(self.read_i64()?),
            0x43 => Op::F32Const(self.read_f32_bits()?),
            0x44 => Op::F64Const(self.read_f64_bits()?),
            0xD0 => Op::RefNull(self.read_ref_type()?),
            0xD2 => Op::RefFunc(self.read_u32()?),
            PREFIX_FC => {
                let sub = self.read_u32()?;
                match sub {
                    8 => {
                        let data_idx = self.read_u32()?;
                        Op::MemoryInit { data_idx, mem_idx: self.read_mem_byte()? }
                    }
                    9 => Op::DataDrop(self.read_u32()?),
                    10 => {
                        let dst = self.read_mem_byte()?;
                        Op::MemoryCopy { dst, src: self.read_mem_byte()? }
                    }
                    11 => Op::MemoryFill(self.read_mem_byte()?),
                    12 => {
                        let elem_idx = self.read_u32()?;
                        Op::TableInit { elem_idx, table_idx: self.read_u32()? }
                    }
                    13 => Op::ElemDrop(self.read_u32()?),
                    14 => {
                        let dst = self.read_u32()?;
                        Op::TableCopy { dst, src: self.read_u32()? }
                    }
                    15 => Op::TableGrow(self.read_u32()?),
                    16 => Op::TableSize(self.read_u32()?),
                    17 => Op::TableFill(self.read_u32()?),
                    _ => Op::from_prefixed_opcode(sub).ok_or_else(|| {
                        DecodeError::new(start, format!("illegal opcode 0xFC {sub}"))
                    })?,
                }
            }
            PREFIX_FD => Op::Simd(self.read_simd(start)?),
            _ => Op::from_plain_opcode(byte)
                .ok_or_else(|| DecodeError::new(start, format!("illegal opcode 0x{byte:02X}")))?,
        };
        Ok(op)
    }
}

/// Decodes a `WebAssembly` binary module.
///
/// # Errors
///
/// Returns a [`DecodeError`] (with the byte offset) for any malformed input.
pub fn decode_module(bytes: &[u8]) -> Result<Module> {
    let mut r = Reader::new(bytes);
    if r.read_bytes(4).ok() != Some(&MAGIC[..]) {
        return Err(DecodeError::new(0, "magic header not detected"));
    }
    if r.read_bytes(4).ok() != Some(&VERSION[..]) {
        return Err(DecodeError::new(4, "unknown binary version"));
    }

    let mut module = Module::default();
    let mut last_order = 0u8;
    let mut saw_code = false;
    while !r.is_empty() {
        let id_pos = r.pos;
        let id_byte = r.read_u8()?;
        let id = SectionId::from_byte(id_byte)
            .ok_or_else(|| DecodeError::new(id_pos, format!("malformed section id {id_byte}")))?;
        let size = r.read_u32()? as usize;
        let mut s = r.sub(size)?;
        if id != SectionId::Custom {
            let order = id.order();
            if order <= last_order {
                return Err(DecodeError::new(id_pos, "unexpected or duplicate section"));
            }
            last_order = order;
        }
        match id {
            SectionId::Custom => decode_custom(&mut s, &mut module)?,
            SectionId::Type => decode_types(&mut s, &mut module)?,
            SectionId::Import => decode_imports(&mut s, &mut module)?,
            SectionId::Function => {
                let n = s.read_len(MAX_FUNCS, "functions")?;
                if module.num_imported_funcs() + n > MAX_FUNCS as usize {
                    return s.err("too many functions");
                }
                module.funcs.reserve_exact(n);
                for _ in 0..n {
                    module.funcs.push(s.read_u32()?);
                }
            }
            SectionId::Table => {
                let n = s.read_len(MAX_TABLES, "tables")?;
                if module.num_imported_tables() + n > MAX_TABLES as usize {
                    return s.err("too many tables");
                }
                for _ in 0..n {
                    module.tables.push(s.read_table_type()?);
                }
            }
            SectionId::Memory => {
                let n = s.read_len(MAX_MEMORIES, "memories")?;
                if module.num_imported_memories() + n > MAX_MEMORIES as usize {
                    return s.err("multiple memories are not supported");
                }
                for _ in 0..n {
                    module.memories.push(s.read_mem_type()?);
                }
            }
            SectionId::Global => {
                let n = s.read_len(u32::MAX, "globals")?;
                module.globals.reserve_exact(n);
                for _ in 0..n {
                    let ty = s.read_global_type()?;
                    let init = s.read_init_expr()?;
                    module.globals.push(GlobalDef { ty, init });
                }
            }
            SectionId::Export => {
                let n = s.read_len(u32::MAX, "exports")?;
                module.exports.reserve_exact(n);
                for _ in 0..n {
                    let name = s.read_name()?;
                    let kind = match s.read_u8()? {
                        0 => ExportKind::Func,
                        1 => ExportKind::Table,
                        2 => ExportKind::Memory,
                        3 => ExportKind::Global,
                        _ => return Err(DecodeError::new(s.pos - 1, "malformed export kind")),
                    };
                    let index = s.read_u32()?;
                    module.exports.push(Export { name, kind, index });
                }
            }
            SectionId::Start => module.start = Some(s.read_u32()?),
            SectionId::Element => {
                let n = s.read_len(u32::MAX, "element segments")?;
                module.elements.reserve_exact(n);
                for _ in 0..n {
                    module.elements.push(decode_elem(&mut s)?);
                }
            }
            SectionId::DataCount => module.data_count = Some(s.read_u32()?),
            SectionId::Code => {
                saw_code = true;
                let n = s.read_len(MAX_FUNCS, "function bodies")?;
                if n != module.funcs.len() {
                    return Err(DecodeError::new(
                        id_pos,
                        "function and code section have inconsistent lengths",
                    ));
                }
                module.bodies.reserve_exact(n);
                for _ in 0..n {
                    let len = s.read_u32()? as usize;
                    let mut body = s.sub(len)?;
                    module.bodies.push(decode_body(&mut body)?);
                }
            }
            SectionId::Data => {
                let n = s.read_len(u32::MAX, "data segments")?;
                if module.data_count.is_some_and(|c| c as usize != n) {
                    return Err(DecodeError::new(id_pos, "data count and data section have inconsistent lengths"));
                }
                module.data.reserve_exact(n);
                for _ in 0..n {
                    module.data.push(decode_data(&mut s)?);
                }
            }
        }
        s.expect_end("section")?;
    }
    if !saw_code && !module.funcs.is_empty() {
        return Err(DecodeError::new(
            bytes.len(),
            "function and code section have inconsistent lengths",
        ));
    }
    if module.data_count.is_some_and(|c| c as usize != module.data.len()) {
        return Err(DecodeError::new(
            bytes.len(),
            "data count and data section have inconsistent lengths",
        ));
    }
    Ok(module)
}

fn decode_custom(s: &mut Reader<'_>, module: &mut Module) -> Result<()> {
    let name = s.read_name()?;
    if &*name == "name" {
        let mut payload = *s;
        // A malformed `name` section is ignored per spec; it never fails the load.
        if let Ok(names) = decode_names(&mut payload) {
            module.names = names;
        }
    }
    s.pos = s.end;
    Ok(())
}

fn decode_name_map(r: &mut Reader<'_>) -> Result<Vec<(u32, Box<str>)>> {
    let n = r.read_len(u32::MAX, "names")?;
    let mut map = Vec::with_capacity(n);
    for _ in 0..n {
        let idx = r.read_u32()?;
        map.push((idx, r.read_name()?));
    }
    Ok(map)
}

fn decode_names(r: &mut Reader<'_>) -> Result<NameSection> {
    let mut names = NameSection::default();
    let mut last_id: Option<u8> = None;
    while !r.is_empty() {
        let id = r.read_u8()?;
        if last_id.is_some_and(|last| id <= last) {
            return r.err("out-of-order name subsection");
        }
        last_id = Some(id);
        let len = r.read_u32()? as usize;
        let mut sub = r.sub(len)?;
        match id {
            0 => names.module_name = Some(sub.read_name()?),
            1 => names.func_names = decode_name_map(&mut sub)?,
            2 => {
                let n = sub.read_len(u32::MAX, "local name maps")?;
                let mut funcs = Vec::with_capacity(n);
                for _ in 0..n {
                    let func = sub.read_u32()?;
                    funcs.push((func, decode_name_map(&mut sub)?));
                }
                names.local_names = funcs;
            }
            _ => sub.pos = sub.end,
        }
        sub.expect_end("name subsection")?;
    }
    Ok(names)
}

fn decode_types(s: &mut Reader<'_>, module: &mut Module) -> Result<()> {
    let n = s.read_len(MAX_TYPES, "types")?;
    module.types.reserve_exact(n);
    for _ in 0..n {
        if s.read_u8()? != 0x60 {
            return Err(DecodeError::new(s.pos - 1, "malformed function type"));
        }
        let np = s.read_len(MAX_PARAMS, "params")?;
        let params = (0..np).map(|_| s.read_val_type()).collect::<Result<Box<[_]>>>()?;
        let nr = s.read_len(MAX_RESULTS, "results")?;
        let results = (0..nr).map(|_| s.read_val_type()).collect::<Result<Box<[_]>>>()?;
        module.types.push(FuncType { params, results });
    }
    Ok(())
}

fn decode_imports(s: &mut Reader<'_>, module: &mut Module) -> Result<()> {
    let n = s.read_len(u32::MAX, "imports")?;
    module.imports.reserve_exact(n);
    let (mut funcs, mut tables, mut mems) = (0u32, 0u32, 0u32);
    for _ in 0..n {
        let module_name = s.read_name()?;
        let name = s.read_name()?;
        let kind_pos = s.pos;
        let kind = match s.read_u8()? {
            0 => {
                funcs += 1;
                if funcs > MAX_FUNCS {
                    return s.err("too many functions");
                }
                ImportKind::Func(s.read_u32()?)
            }
            1 => {
                tables += 1;
                if tables > MAX_TABLES {
                    return s.err("too many tables");
                }
                ImportKind::Table(s.read_table_type()?)
            }
            2 => {
                mems += 1;
                if mems > MAX_MEMORIES {
                    return s.err("multiple memories are not supported");
                }
                ImportKind::Memory(s.read_mem_type()?)
            }
            3 => ImportKind::Global(s.read_global_type()?),
            _ => return Err(DecodeError::new(kind_pos, "malformed import kind")),
        };
        module.imports.push(Import { module: module_name, name, kind });
    }
    Ok(())
}

fn decode_elem(s: &mut Reader<'_>) -> Result<ElemSegment> {
    let flag_pos = s.pos;
    let flags = s.read_u32()?;
    if flags > 7 {
        return Err(DecodeError::new(flag_pos, "malformed elements segment kind"));
    }
    let passive_or_declarative = flags & 0b001 != 0;
    let explicit_table = flags & 0b010 != 0;
    let uses_exprs = flags & 0b100 != 0;

    let mode = if passive_or_declarative {
        if explicit_table { ElemMode::Declarative } else { ElemMode::Passive }
    } else {
        let table_idx = if explicit_table { s.read_u32()? } else { 0 };
        ElemMode::Active { table_idx, offset: s.read_init_expr()? }
    };
    // Flags 0 and 4 have neither an element kind nor a reference type byte.
    let has_type_byte = passive_or_declarative || explicit_table;
    let ty = if !has_type_byte {
        ValType::FuncRef
    } else if uses_exprs {
        s.read_ref_type()?
    } else {
        if s.read_u8()? != 0x00 {
            return Err(DecodeError::new(s.pos - 1, "malformed element kind"));
        }
        ValType::FuncRef
    };
    let n = s.read_len(u32::MAX, "elements")?;
    let mut items = Vec::with_capacity(n);
    for _ in 0..n {
        items.push(if uses_exprs {
            ElemItem::Expr(s.read_init_expr()?)
        } else {
            ElemItem::FuncIdx(s.read_u32()?)
        });
    }
    Ok(ElemSegment { ty, mode, items: items.into_boxed_slice() })
}

fn decode_data(s: &mut Reader<'_>) -> Result<DataSegment> {
    let flag_pos = s.pos;
    let mode = match s.read_u32()? {
        0 => DataMode::Active { mem_idx: 0, offset: s.read_init_expr()? },
        1 => DataMode::Passive,
        2 => {
            let mem_idx = s.read_u32()?;
            DataMode::Active { mem_idx, offset: s.read_init_expr()? }
        }
        _ => return Err(DecodeError::new(flag_pos, "malformed data segment kind")),
    };
    let len = s.read_u32()? as usize;
    let data = s.read_bytes(len)?.into();
    Ok(DataSegment { mode, data })
}

fn decode_body(r: &mut Reader<'_>) -> Result<FunctionBody> {
    let groups = r.read_len(MAX_LOCALS, "local groups")?;
    let mut locals = Vec::with_capacity(groups);
    let mut total = 0u64;
    for _ in 0..groups {
        let pos = r.pos;
        let count = r.read_u32()?;
        total += u64::from(count);
        if total > u64::from(MAX_LOCALS) {
            return Err(DecodeError::new(pos, "too many locals"));
        }
        locals.push(LocalGroup { count, val_type: r.read_val_type()? });
    }
    let mut ops = Vec::with_capacity(r.remaining() / 2);
    let mut depth = 1usize;
    loop {
        let op = r.read_op()?;
        match op {
            Op::Block(_) | Op::Loop(_) | Op::If(_) => depth += 1,
            Op::End => depth -= 1,
            _ => {}
        }
        ops.push(op);
        if depth == 0 {
            break;
        }
    }
    r.expect_end("function body")?;
    Ok(FunctionBody { locals: locals.into_boxed_slice(), ops: ops.into_boxed_slice() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_builder::{ModuleBuilder, encode_module, write_section};

    fn header() -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&VERSION);
        out
    }

    fn uleb(bytes: &[u8], bits: u32) -> Result<u64> {
        Reader::new(bytes).read_uleb(bits)
    }

    fn sleb(bytes: &[u8], bits: u32) -> Result<i64> {
        Reader::new(bytes).read_sleb(bits)
    }

    fn roundtrip(module: &Module) {
        let bytes = encode_module(module);
        let decoded = decode_module(&bytes).expect("decode");
        assert_eq!(&decoded, module);
    }

    #[test]
    fn leb128_canonical() {
        assert_eq!(uleb(&[0x00], 32).unwrap(), 0);
        assert_eq!(uleb(&[0xE5, 0x8E, 0x26], 32).unwrap(), 624_485);
        assert_eq!(uleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F], 32).unwrap(), u64::from(u32::MAX));
        // Padded zeros within the byte limit are allowed.
        assert_eq!(uleb(&[0x80, 0x80, 0x80, 0x80, 0x00], 32).unwrap(), 0);
        // Too long.
        assert!(uleb(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x00], 32).is_err());
        // Unused high bits set.
        assert!(uleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x1F], 32).is_err());
        assert!(uleb(&[0x80], 32).is_err());

        assert_eq!(sleb(&[0x7F], 32).unwrap(), -1);
        assert_eq!(sleb(&[0xC0, 0xBB, 0x78], 32).unwrap(), -123_456);
        assert_eq!(sleb(&[0x80, 0x80, 0x80, 0x80, 0x78], 32).unwrap(), i64::from(i32::MIN));
        assert_eq!(sleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x07], 32).unwrap(), i64::from(i32::MAX));
        assert!(sleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F], 32).is_err());
        assert!(sleb(&[0x80, 0x80, 0x80, 0x80, 0x70], 32).is_err());
        assert!(sleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F], 32).is_err());

        let mut min64 = vec![0x80; 9];
        min64.push(0x7F);
        assert_eq!(sleb(&min64, 64).unwrap(), i64::MIN);
        let mut bad64 = vec![0x80; 9];
        bad64.push(0x01);
        assert!(sleb(&bad64, 64).is_err());
        assert_eq!(sleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F], 33).unwrap(), i64::from(u32::MAX));
        assert!(sleb(&[0xFF, 0xFF, 0xFF, 0xFF, 0x2F], 33).is_err());
    }

    #[test]
    fn header_checks() {
        assert_eq!(decode_module(&header()).unwrap(), Module::default());
        assert!(decode_module(b"\0asn\x01\0\0\0").is_err());
        assert!(decode_module(b"\0asm\x02\0\0\0").is_err());
        assert!(decode_module(b"\0as").is_err());
    }

    #[test]
    fn all_sections_roundtrip() {
        let mut b = ModuleBuilder::new();
        b.import_func("env", "f", &[ValType::I32], &[ValType::I64]);
        b.import_global("env", "g", ValType::F32, false);
        let f = b.func(&[ValType::I32], &[ValType::I32], |f| {
            f.local(ValType::F64);
            f.locals(3, ValType::I64);
            f.local_get(0);
        });
        b.table(ValType::FuncRef, 1, Some(10));
        b.table(ValType::ExternRef, 0, None);
        b.memory(1, Some(2));
        b.global(ValType::I64, true, InitExpr::I64Const(-5));
        b.global(ValType::F64, false, InitExpr::F64Const(1.5f64.to_bits()));
        b.global(ValType::FuncRef, false, InitExpr::RefFunc(f));
        b.export_func("main", f);
        b.export_memory("mem", 0);
        b.export_table("tab", 1);
        b.export_global("glob", 1);
        b.start(f);
        b.active_elem(0, 0, &[f]);
        b.active_data(0, 8, b"hi");
        b.passive_data(b"xyz");
        let module = decode_module(&b.build()).unwrap();
        assert_eq!(module.types, b.module().types);
        assert_eq!(module.imports, b.module().imports);
        assert_eq!(module.funcs, b.module().funcs);
        assert_eq!(module.tables, b.module().tables);
        assert_eq!(module.memories, b.module().memories);
        assert_eq!(module.globals, b.module().globals);
        assert_eq!(module.exports, b.module().exports);
        assert_eq!(module.start, Some(f));
        assert_eq!(module.elements, b.module().elements);
        assert_eq!(module.data, b.module().data);
        assert_eq!(module.data_count, Some(2));
        assert_eq!(module.bodies.len(), 1);
        assert_eq!(
            &*module.bodies[0].locals,
            &[
                LocalGroup { count: 1, val_type: ValType::F64 },
                LocalGroup { count: 3, val_type: ValType::I64 }
            ]
        );
        assert_eq!(&*module.bodies[0].ops, &[Op::LocalGet(0), Op::End]);
        roundtrip(&module);
    }

    #[test]
    fn every_op_roundtrip() {
        let memarg = MemArg { align: 2, offset: 0x1234 };
        let mut ops: Vec<Op> = (0..=255u8)
            .filter_map(Op::from_plain_opcode)
            .filter(|op| *op != Op::End)
            .collect();
        ops.extend((0x28..=0x3Eu8).filter_map(|b| Op::from_mem_opcode(b, memarg)));
        ops.extend((0..=7u32).filter_map(Op::from_prefixed_opcode));
        ops.extend([
            Op::Block(BlockType::Empty),
            Op::Loop(BlockType::Value(ValType::I64)),
            Op::If(BlockType::TypeIdx(0)),
            Op::Else,
            Op::End,
            Op::End,
            Op::End,
            Op::Br(1),
            Op::BrIf(2),
            Op::BrTable { targets: vec![0, 1, 2].into_boxed_slice(), default: 3 },
            Op::BrTable { targets: Box::new([]), default: 0 },
            Op::Call(7),
            Op::CallIndirect { type_idx: 3, table_idx: 1 },
            Op::RefNull(ValType::ExternRef),
            Op::RefNull(ValType::FuncRef),
            Op::RefFunc(4),
            Op::SelectTyped(ValType::F64),
            Op::LocalGet(1),
            Op::LocalSet(2),
            Op::LocalTee(3),
            Op::GlobalGet(4),
            Op::GlobalSet(5),
            Op::TableGet(1),
            Op::TableSet(2),
            Op::TableInit { elem_idx: 3, table_idx: 4 },
            Op::ElemDrop(5),
            Op::TableCopy { dst: 1, src: 2 },
            Op::TableGrow(3),
            Op::TableSize(4),
            Op::TableFill(5),
            Op::MemorySize(0),
            Op::MemoryGrow(0),
            Op::MemoryInit { data_idx: 6, mem_idx: 0 },
            Op::DataDrop(7),
            Op::MemoryCopy { dst: 0, src: 0 },
            Op::MemoryFill(0),
            Op::I32Const(i32::MIN),
            Op::I32Const(-1),
            Op::I64Const(i64::MAX),
            Op::I64Const(i64::MIN),
            Op::F32Const(f32::NAN.to_bits() | 1),
            Op::F64Const((-0.0f64).to_bits()),
            Op::End,
        ]);
        let module = Module {
            types: vec![FuncType::new(&[], &[])],
            funcs: vec![0],
            bodies: vec![FunctionBody { locals: Box::new([]), ops: ops.into_boxed_slice() }],
            ..Module::default()
        };
        roundtrip(&module);
    }

    #[test]
    fn element_flags_roundtrip() {
        let off = InitExpr::I32Const(4);
        let funcs: Box<[ElemItem]> = Box::new([ElemItem::FuncIdx(0), ElemItem::FuncIdx(0)]);
        let exprs: Box<[ElemItem]> =
            Box::new([ElemItem::Expr(InitExpr::RefFunc(0)), ElemItem::Expr(InitExpr::RefNull(ValType::FuncRef))]);
        let externs: Box<[ElemItem]> = Box::new([ElemItem::Expr(InitExpr::RefNull(ValType::ExternRef))]);
        let segs = vec![
            (0u8, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Active { table_idx: 0, offset: off }, items: funcs.clone() }),
            (1, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Passive, items: funcs.clone() }),
            (2, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Active { table_idx: 1, offset: off }, items: funcs.clone() }),
            (3, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Declarative, items: funcs }),
            (4, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Active { table_idx: 0, offset: off }, items: exprs.clone() }),
            (5, ElemSegment { ty: ValType::ExternRef, mode: ElemMode::Passive, items: externs.clone() }),
            (6, ElemSegment { ty: ValType::ExternRef, mode: ElemMode::Active { table_idx: 1, offset: InitExpr::GlobalGet(0) }, items: externs }),
            (7, ElemSegment { ty: ValType::FuncRef, mode: ElemMode::Declarative, items: exprs }),
        ];
        for (flag, seg) in segs {
            let module = Module {
                types: vec![FuncType::new(&[], &[])],
                funcs: vec![0],
                bodies: vec![FunctionBody { locals: Box::new([]), ops: Box::new([Op::End]) }],
                elements: vec![seg],
                ..Module::default()
            };
            let bytes = encode_module(&module);
            // The element section's payload starts with count 1 and then the flag byte.
            let mut r = Reader::new(&bytes);
            r.pos = 8;
            loop {
                let id = r.read_u8().unwrap();
                let size = r.read_u32().unwrap() as usize;
                if id == SectionId::Element as u8 {
                    assert_eq!(bytes[r.pos + 1], flag);
                    break;
                }
                r.pos += size;
            }
            roundtrip(&module);
        }
    }

    #[test]
    fn data_flags_roundtrip() {
        let module = Module {
            memories: vec![MemType { limits: Limits { min: 1, max: None } }],
            data_count: Some(3),
            data: vec![
                DataSegment { mode: DataMode::Active { mem_idx: 0, offset: InitExpr::I32Const(1) }, data: Box::new(*b"ab") },
                DataSegment { mode: DataMode::Passive, data: Box::new([]) },
                DataSegment { mode: DataMode::Active { mem_idx: 1, offset: InitExpr::GlobalGet(0) }, data: Box::new([9]) },
            ],
            ..Module::default()
        };
        roundtrip(&module);
        // Flag 2 with explicit index 0 decodes like flag 0.
        let mut sec = vec![1, 2, 0, 0x41, 5, 0x0B, 1, 0xAA];
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Data, &sec);
        let m = decode_module(&bytes).unwrap();
        assert_eq!(m.data[0].mode, DataMode::Active { mem_idx: 0, offset: InitExpr::I32Const(5) });
        sec[1] = 3;
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Data, &sec);
        assert!(decode_module(&bytes).is_err());
    }

    #[test]
    fn name_section() {
        let mut b = ModuleBuilder::new();
        let f = b.func(&[ValType::I32], &[], |f| {
            f.local(ValType::I64);
        });
        b.module_name("modname").func_name(f, "fn_a").local_name(f, 0, "x").local_name(f, 1, "y");
        let m = decode_module(&b.build()).unwrap();
        assert_eq!(m.names.module_name.as_deref(), Some("modname"));
        assert_eq!(m.names.func_names, vec![(0, "fn_a".into())]);
        assert_eq!(m.names.local_names, vec![(0, vec![(0, "x".into()), (1, "y".into())])]);
        roundtrip(&m);
    }

    #[test]
    fn malformed_name_section_ignored() {
        let mut b = ModuleBuilder::new();
        b.custom("name", &[1, 5, 1, 0, 0xFF]);
        b.custom("other", &[1, 2, 3]);
        let m = decode_module(&b.build()).unwrap();
        assert_eq!(m.names, NameSection::default());
        // Invalid UTF-8 inside the name payload is also ignored.
        let mut b = ModuleBuilder::new();
        b.custom("name", &[0, 2, 1, 0xFF]);
        assert_eq!(decode_module(&b.build()).unwrap().names, NameSection::default());
    }

    #[test]
    fn section_order_and_duplicates() {
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Function, &[0]);
        write_section(&mut bytes, SectionId::Type, &[0]);
        assert!(decode_module(&bytes).is_err());

        let mut bytes = header();
        write_section(&mut bytes, SectionId::Type, &[0]);
        write_section(&mut bytes, SectionId::Type, &[0]);
        assert!(decode_module(&bytes).is_err());

        // DataCount sits between Element and Code.
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Element, &[0]);
        write_section(&mut bytes, SectionId::DataCount, &[0]);
        write_section(&mut bytes, SectionId::Code, &[0]);
        write_section(&mut bytes, SectionId::Data, &[0]);
        assert!(decode_module(&bytes).is_ok());
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Code, &[0]);
        write_section(&mut bytes, SectionId::DataCount, &[0]);
        assert!(decode_module(&bytes).is_err());

        // Unknown section id.
        let mut bytes = header();
        bytes.extend_from_slice(&[13, 0]);
        assert!(decode_module(&bytes).is_err());

        // Custom sections may appear anywhere, repeatedly.
        let mut b = ModuleBuilder::new();
        b.custom("a", &[]).custom("a", &[1]);
        assert!(decode_module(&b.build()).is_ok());
    }

    #[test]
    fn trailing_and_truncated() {
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Type, &[0, 0]);
        assert!(decode_module(&bytes).is_err());
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Start, &[0]);
        bytes.pop();
        assert!(decode_module(&bytes).is_err());
        // Section size larger than input.
        let mut bytes = header();
        bytes.extend_from_slice(&[1, 5, 0]);
        assert!(decode_module(&bytes).is_err());

        // Trailing bytes after the final `end` of a function body.
        let mut b = ModuleBuilder::new();
        let t = b.type_index(&[], &[]);
        b.func_raw(t, vec![0, 0x0B, 0x01]);
        assert!(decode_module(&b.build()).is_err());
        // Missing final `end`.
        let mut b = ModuleBuilder::new();
        b.func_raw(t, vec![0, 0x02, 0x40, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
    }

    #[test]
    fn function_code_mismatch() {
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Type, &[1, 0x60, 0, 0]);
        write_section(&mut bytes, SectionId::Function, &[1, 0]);
        assert!(decode_module(&bytes).is_err());
        write_section(&mut bytes, SectionId::Code, &[0]);
        assert!(decode_module(&bytes).is_err());
    }

    #[test]
    fn data_count_mismatch() {
        let mut b = ModuleBuilder::new();
        b.memory(1, None);
        b.passive_data(b"a");
        b.force_data_count(2);
        assert!(decode_module(&b.build()).is_err());
        let mut bytes = header();
        write_section(&mut bytes, SectionId::DataCount, &[1]);
        assert!(decode_module(&bytes).is_err());
    }

    #[test]
    fn invalid_utf8() {
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Import, &[1, 1, 0xC0, 1, b'f', 0, 0]);
        assert!(decode_module(&bytes).is_err());
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Export, &[1, 2, 0xE2, 0x82, 0, 0]);
        assert!(decode_module(&bytes).is_err());
        let mut bytes = header();
        write_section(&mut bytes, SectionId::Custom, &[1, 0xFF]);
        assert!(decode_module(&bytes).is_err());
    }

    #[test]
    fn malformed_immediates() {
        let mut b = ModuleBuilder::new();
        let t = b.type_index(&[], &[]);
        // memory.size with non-zero reserved byte.
        b.func_raw(t, vec![0, 0x3F, 0x01, 0x1A, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
        let mut b = ModuleBuilder::new();
        // Multi-memory flag in memarg alignment.
        b.func_raw(t, vec![0, 0x41, 0, 0x28, 0x40, 0, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
        let mut b = ModuleBuilder::new();
        // Typed select with two types.
        b.func_raw(t, vec![0, 0x1C, 2, 0x7F, 0x7F, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
        let mut b = ModuleBuilder::new();
        // Negative block type index.
        b.func_raw(t, vec![0, 0x02, 0x41, 0x0B, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
        let mut b = ModuleBuilder::new();
        // Illegal opcode.
        b.func_raw(t, vec![0, 0xFF, 0x0B]);
        assert!(decode_module(&b.build()).is_err());
        let mut b = ModuleBuilder::new();
        // Bad limits flag.
        b.memory(1, None);
        let mut bytes = b.build();
        let idx = bytes.windows(3).position(|w| w == [5, 3, 1]).unwrap();
        bytes[idx + 3] = 0x02;
        assert!(decode_module(&bytes).is_err());
    }
}
