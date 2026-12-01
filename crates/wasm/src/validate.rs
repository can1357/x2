//! The single-pass `WebAssembly` validator (the specification's validation-algorithm
//! appendix), covering the 1.0 MVP plus sign extension, non-trapping float-to-int,
//! multi-value, bulk memory and basic reference types.
//!
//! [`validate_module`] first checks module-level structure (limits, signatures, constant
//! expressions, exports, the start function, element and data segments), then type-checks
//! every function body with an operand stack of possibly-unknown types and a control-frame
//! stack, so code after `unreachable`, `br`, `br_table` and `return` is stack-polymorphic.
//! While doing so it records what the backends need to lay out frames before emitting any
//! code: the maximum operand-stack height, the type of every local, and whether the function
//! makes calls.

use core::fmt;

use crate::types::ValType::{F32, F64, FuncRef, I32, I64, V128};
use crate::types::{
    BlockType, DataMode, ElemItem, ElemMode, ExportKind, FuncType, FunctionBody, GlobalType,
    ImportKind, InitExpr, Limits, MemArg, MemType, Module, Op, SimdOp, TableType, ValType,
    ValidateError, ValidatedFunc, ValidatedModule,
};

/// Largest memory size, in 64 KiB pages (4 GiB).
const MAX_MEMORY_PAGES: u32 = 65_536;

/// Most locals one function body may declare (parameters excluded), matching the decoder.
const MAX_DECLARED_LOCALS: u64 = 50_000;

/// Validates `module` against the specification and summarises each defined function.
///
/// # Errors
///
/// Returns a [`ValidateError`] for the first rule the module breaks; errors inside a
/// function body carry the function index (imports included) and the offending instruction
/// index.
pub fn validate_module(module: &Module) -> Result<ValidatedModule, ValidateError> {
    let mut ctx = ModuleCtx::new(module)?;
    ctx.check_globals()?;
    ctx.check_exports()?;
    ctx.check_start()?;
    ctx.check_elements()?;
    ctx.check_data()?;
    if module.bodies.len() != module.funcs.len() {
        return Err(ValidateError::new(format!(
            "function and code section have inconsistent lengths: {} functions, {} bodies",
            module.funcs.len(),
            module.bodies.len()
        )));
    }

    let num_imported = module.num_imported_funcs();
    let funcs = {
        let mut validator = FuncValidator::new(&ctx);
        module
            .bodies
            .iter()
            .enumerate()
            .map(|(i, body)| validator.validate((num_imported + i) as u32, body))
            .collect::<Result<Box<[_]>, _>>()?
    };
    Ok(ValidatedModule {
        funcs,
        declared_funcs: ctx.declared.into_boxed_slice(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Module-level checks
// ─────────────────────────────────────────────────────────────────────────────

/// Index spaces resolved once (so body checks never rescan the import list), plus the
/// `ref.func` declarations collected while validating the module-level sections.
struct ModuleCtx<'m> {
    /// The module being validated.
    module: &'m Module,
    /// Signature of every function, imports first.
    func_types: Vec<&'m FuncType>,
    /// Type of every table, imports first.
    tables: Vec<TableType>,
    /// Type of every global, imports first.
    globals: Vec<GlobalType>,
    /// Number of imported globals (the only globals constant expressions may read).
    num_imported_globals: usize,
    /// Size of the memory index space (0 or 1).
    num_memories: usize,
    /// Per function index: whether `ref.func` may name it inside function bodies.
    declared: Vec<bool>,
}

impl<'m> ModuleCtx<'m> {
    /// Resolves the index spaces, checking type indices, table and memory types along the way.
    fn new(module: &'m Module) -> Result<Self, ValidateError> {
        let mut func_types = Vec::with_capacity(module.imports.len() + module.funcs.len());
        let mut tables = Vec::new();
        let mut globals = Vec::new();
        let mut num_memories = 0usize;
        for import in &module.imports {
            match import.kind {
                ImportKind::Func(type_idx) => func_types.push(lookup_type(module, type_idx)?),
                ImportKind::Table(ty) => {
                    check_table_type(ty)?;
                    tables.push(ty);
                }
                ImportKind::Memory(ty) => {
                    check_mem_type(ty)?;
                    num_memories += 1;
                }
                ImportKind::Global(ty) => globals.push(ty),
            }
        }
        let num_imported_globals = globals.len();
        for &type_idx in &module.funcs {
            func_types.push(lookup_type(module, type_idx)?);
        }
        for &ty in &module.tables {
            check_table_type(ty)?;
            tables.push(ty);
        }
        for &ty in &module.memories {
            check_mem_type(ty)?;
            num_memories += 1;
        }
        if num_memories > 1 {
            return Err(ValidateError::new(format!(
                "multiple memories: {num_memories} declared, at most 1 allowed"
            )));
        }
        globals.extend(module.globals.iter().map(|g| g.ty));
        let declared = vec![false; func_types.len()];
        Ok(Self {
            module,
            func_types,
            tables,
            globals,
            num_imported_globals,
            num_memories,
            declared,
        })
    }

    /// Marks `func` as declared for `ref.func`.
    fn declare(&mut self, func: u32) -> Result<(), ValidateError> {
        match self.declared.get_mut(func as usize) {
            Some(declared) => {
                *declared = true;
                Ok(())
            }
            None => Err(ValidateError::new(format!("unknown function {func}"))),
        }
    }

    /// Checks a constant expression and returns its type; `ref.func` declares its function.
    fn const_expr(&mut self, expr: InitExpr) -> Result<ValType, ValidateError> {
        Ok(match expr {
            InitExpr::I32Const(_) => I32,
            InitExpr::I64Const(_) => I64,
            InitExpr::F32Const(_) => F32,
            InitExpr::F64Const(_) => F64,
            InitExpr::V128Const(_) => V128,
            InitExpr::RefNull(ty) => {
                if !ty.is_ref() {
                    return Err(ValidateError::new(format!("malformed reference type {ty}")));
                }
                ty
            }
            InitExpr::RefFunc(func) => {
                self.declare(func)?;
                FuncRef
            }
            InitExpr::GlobalGet(idx) => {
                let i = idx as usize;
                if i >= self.globals.len() {
                    return Err(ValidateError::new(format!("unknown global {idx}")));
                }
                let ty = self.globals[i];
                if i >= self.num_imported_globals || ty.mutable {
                    return Err(ValidateError::new(format!(
                        "constant expression required: global.get {idx} must read an immutable \
                         imported global"
                    )));
                }
                ty.val_type
            }
        })
    }

    /// Checks the active-segment offset `expr` is an `i32` constant expression.
    fn offset_expr(&mut self, expr: InitExpr, what: &str, idx: usize) -> Result<(), ValidateError> {
        let ty = self.const_expr(expr)?;
        if ty == I32 {
            Ok(())
        } else {
            Err(ValidateError::new(format!(
                "type mismatch: {what} {idx} offset must be i32, found {ty}"
            )))
        }
    }

    /// Checks every defined global's initialiser against its type.
    fn check_globals(&mut self) -> Result<(), ValidateError> {
        let module = self.module;
        for (i, global) in module.globals.iter().enumerate() {
            let ty = self.const_expr(global.init)?;
            let expected = global.ty.val_type;
            if ty != expected {
                let idx = self.num_imported_globals + i;
                return Err(ValidateError::new(format!(
                    "type mismatch: global {idx} initializer has type {ty}, expected {expected}"
                )));
            }
        }
        Ok(())
    }

    /// Checks export names are unique and indices exist; exported functions are declared.
    fn check_exports(&mut self) -> Result<(), ValidateError> {
        let module = self.module;
        for export in &module.exports {
            let idx = export.index;
            let len = match export.kind {
                ExportKind::Func => {
                    self.declare(idx)?;
                    continue;
                }
                ExportKind::Table => self.tables.len(),
                ExportKind::Memory => self.num_memories,
                ExportKind::Global => self.globals.len(),
            };
            if idx as usize >= len {
                let kind = export.kind.name();
                return Err(ValidateError::new(format!("unknown {kind} {idx}")));
            }
        }
        let mut names: Vec<&str> = module.exports.iter().map(|e| &*e.name).collect();
        names.sort_unstable();
        if let Some(pair) = names.windows(2).find(|pair| pair[0] == pair[1]) {
            let name = pair[0];
            return Err(ValidateError::new(format!("duplicate export name {name:?}")));
        }
        Ok(())
    }

    /// Checks the start function exists and has type `[] -> []`.
    fn check_start(&self) -> Result<(), ValidateError> {
        let Some(start) = self.module.start else {
            return Ok(());
        };
        let Some(ty) = self.func_types.get(start as usize) else {
            return Err(ValidateError::new(format!("unknown function {start}")));
        };
        if ty.params.is_empty() && ty.results.is_empty() {
            Ok(())
        } else {
            Err(ValidateError::new(format!(
                "start function {start} must have type () -> (), found {ty}"
            )))
        }
    }

    /// Checks element segments: table, offset and item types; items declare their functions.
    fn check_elements(&mut self) -> Result<(), ValidateError> {
        let module = self.module;
        for (i, segment) in module.elements.iter().enumerate() {
            let seg_ty = segment.ty;
            if !seg_ty.is_ref() {
                return Err(ValidateError::new(format!("malformed reference type {seg_ty}")));
            }
            if let ElemMode::Active { table_idx, offset } = segment.mode {
                let Some(table) = self.tables.get(table_idx as usize) else {
                    return Err(ValidateError::new(format!("unknown table {table_idx}")));
                };
                let table_ty = table.elem;
                if table_ty != seg_ty {
                    return Err(ValidateError::new(format!(
                        "type mismatch: elem segment {i} of {seg_ty} for table {table_idx} of \
                         {table_ty}"
                    )));
                }
                self.offset_expr(offset, "elem segment", i)?;
            }
            for item in &segment.items {
                let ty = match *item {
                    ElemItem::FuncIdx(func) => {
                        self.declare(func)?;
                        FuncRef
                    }
                    ElemItem::Expr(expr) => self.const_expr(expr)?,
                };
                if ty != seg_ty {
                    return Err(ValidateError::new(format!(
                        "type mismatch: elem segment {i} of {seg_ty} holds a {ty} item"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Checks data segments and the `DataCount` section.
    fn check_data(&mut self) -> Result<(), ValidateError> {
        let module = self.module;
        if let Some(count) = module.data_count
            && count as usize != module.data.len()
        {
            return Err(ValidateError::new(format!(
                "data count and data section have inconsistent lengths: {count} declared, {} \
                 segments",
                module.data.len()
            )));
        }
        for (i, segment) in module.data.iter().enumerate() {
            if let DataMode::Active { mem_idx, offset } = segment.mode {
                if mem_idx as usize >= self.num_memories {
                    return Err(ValidateError::new(format!("unknown memory {mem_idx}")));
                }
                self.offset_expr(offset, "data segment", i)?;
            }
        }
        Ok(())
    }
}

/// The signature at `type_idx`.
fn lookup_type(module: &Module, type_idx: u32) -> Result<&FuncType, ValidateError> {
    module
        .types
        .get(type_idx as usize)
        .ok_or_else(|| ValidateError::new(format!("unknown type {type_idx}")))
}

/// Checks `min <= max`.
fn check_limits(limits: Limits) -> Result<(), ValidateError> {
    if let Some(max) = limits.max
        && max < limits.min
    {
        return Err(ValidateError::new(format!(
            "size minimum must not be greater than maximum: min {}, max {max}",
            limits.min
        )));
    }
    Ok(())
}

/// Checks a table holds references and has consistent limits.
fn check_table_type(ty: TableType) -> Result<(), ValidateError> {
    if !ty.elem.is_ref() {
        return Err(ValidateError::new(format!(
            "malformed reference type {}",
            ty.elem
        )));
    }
    check_limits(ty.limits)
}

/// Checks a memory's limits are consistent and within 4 GiB.
fn check_mem_type(ty: MemType) -> Result<(), ValidateError> {
    check_limits(ty.limits)?;
    let Limits { min, max } = ty.limits;
    if min > MAX_MEMORY_PAGES || max.is_some_and(|max| max > MAX_MEMORY_PAGES) {
        return Err(ValidateError::new(
            "memory size must be at most 65536 pages (4GiB)",
        ));
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Function bodies
// ─────────────────────────────────────────────────────────────────────────────

/// A body-check failure message; [`FuncValidator::validate`] adds the location.
type Check<T = ()> = Result<T, Box<str>>;

/// An operand-stack slot: a known type, or any type (popped from a polymorphic stack).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Operand {
    /// A value of this type.
    Known(ValType),
    /// A value of unknown type, only produced by unreachable code.
    Unknown,
}

impl Operand {
    /// Whether this may be a number type (untyped `select`).
    const fn is_num(self) -> bool {
        match self {
            Self::Known(ty) => ty.is_num(),
            Self::Unknown => true,
        }
    }

    /// Whether this may be a reference type (`ref.is_null`).
    const fn is_ref(self) -> bool {
        match self {
            Self::Known(ty) => ty.is_ref(),
            Self::Unknown => true,
        }
    }
}

impl fmt::Display for Operand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(ty) => write!(f, "{ty}"),
            Self::Unknown => f.write_str("unknown"),
        }
    }
}

/// The construct that opened a control frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameKind {
    /// The function body's implicit block.
    Func,
    /// `block`.
    Block,
    /// `loop`: branches target its start.
    Loop,
    /// `if` (before any `else`).
    If,
    /// The `else` arm of an `if`.
    Else,
}

/// One entry of the control stack.
#[derive(Clone, Copy, Debug)]
struct CtrlFrame<'m> {
    /// What opened the frame.
    kind: FrameKind,
    /// Parameter types (on the stack at entry).
    start_types: &'m [ValType],
    /// Result types (on the stack at `end`).
    end_types: &'m [ValType],
    /// Operand-stack height below the frame's parameters.
    height: usize,
    /// Whether the rest of the frame is unreachable (the stack is polymorphic).
    unreachable: bool,
}

impl<'m> CtrlFrame<'m> {
    /// Types a branch to this frame must supply: the parameters for `loop`, else the results.
    const fn label_types(&self) -> &'m [ValType] {
        match self.kind {
            FrameKind::Loop => self.start_types,
            _ => self.end_types,
        }
    }
}

/// A function-body type checker; its stacks are reused across the bodies of one module.
struct FuncValidator<'c, 'm> {
    /// Module-level index spaces.
    ctx: &'c ModuleCtx<'m>,
    /// Operand stack.
    vals: Vec<Operand>,
    /// Control stack.
    ctrls: Vec<CtrlFrame<'m>>,
    /// Scratch buffer for `br_table` (operands popped then pushed back per target).
    scratch: Vec<Operand>,
    /// Highest `vals.len()` seen in the current body.
    max_depth: usize,
    /// Whether the body must be assumed to make a call for frame-elision purposes.
    has_calls: bool,
    /// Whether a `v128` operand was pushed.
    uses_v128: bool,
}

/// `type mismatch: expected <expected>, found <actual>`.
fn mismatch(expected: impl fmt::Display, actual: impl fmt::Display) -> Box<str> {
    format!("type mismatch: expected {expected}, found {actual}").into()
}

/// Parameters followed by the declared locals of a function.
fn local_types(ty: &FuncType, body: &FunctionBody) -> Check<Box<[ValType]>> {
    let declared: u64 = body.locals.iter().map(|g| u64::from(g.count)).sum();
    if declared > MAX_DECLARED_LOCALS {
        return Err(format!(
            "too many locals: {declared} declared, at most {MAX_DECLARED_LOCALS} allowed"
        )
        .into());
    }
    let mut types = Vec::with_capacity(ty.params.len() + declared as usize);
    types.extend_from_slice(&ty.params);
    for group in &body.locals {
        types.extend(core::iter::repeat_n(group.val_type, group.count as usize));
    }
    Ok(types.into_boxed_slice())
}

/// The type of local `idx`.
fn local(locals: &[ValType], idx: u32) -> Check<ValType> {
    locals
        .get(idx as usize)
        .copied()
        .ok_or_else(|| format!("unknown local {idx}").into())
}

impl<'c, 'm> FuncValidator<'c, 'm> {
    /// A validator for the bodies of `ctx`'s module.
    const fn new(ctx: &'c ModuleCtx<'m>) -> Self {
        Self {
            ctx,
            vals: Vec::new(),
            ctrls: Vec::new(),
            scratch: Vec::new(),
            max_depth: 0,
            has_calls: false,
            uses_v128: false,
        }
    }

    /// Type-checks the body of function `func_idx` (imports included).
    fn validate(
        &mut self,
        func_idx: u32,
        body: &FunctionBody,
    ) -> Result<ValidatedFunc, ValidateError> {
        let ctx = self.ctx;
        let ty: &'m FuncType = ctx.func_types[func_idx as usize];
        let local_types = local_types(ty, body).map_err(|message| ValidateError {
            func: Some(func_idx),
            op_index: None,
            message,
        })?;

        self.vals.clear();
        self.ctrls.clear();
        self.max_depth = 0;
        self.has_calls = false;
        self.uses_v128 = false;
        self.ctrls.push(CtrlFrame {
            kind: FrameKind::Func,
            start_types: &[],
            end_types: &ty.results,
            height: 0,
            unreachable: false,
        });
        for (op_index, op) in body.ops.iter().enumerate() {
            if self.ctrls.is_empty() {
                return Err(ValidateError::in_func(
                    func_idx,
                    op_index,
                    "operators remaining after end of function",
                ));
            }
            self.check_op(op, &local_types)
                .map_err(|message| ValidateError::in_func(func_idx, op_index, message))?;
        }
        if !self.ctrls.is_empty() {
            return Err(ValidateError::in_func(
                func_idx,
                body.ops.len(),
                "unexpected end of function body: missing `end`",
            ));
        }

        Ok(ValidatedFunc {
            max_stack_depth: self.max_depth as u32,
            total_locals: local_types.len() as u32,
            uses_v128: self.uses_v128 || local_types.contains(&V128),
            local_types,
            has_calls: self.has_calls,
        })
    }

    // ── Operand and control stacks ───────────────────────────────────────────

    /// The innermost control frame.
    fn frame(&self) -> Check<&CtrlFrame<'m>> {
        self.ctrls
            .last()
            .ok_or_else(|| "control stack is empty".into())
    }

    /// Pushes an operand, tracking the maximum stack height and `v128` use.
    fn push(&mut self, val: Operand) {
        self.uses_v128 |= val == Operand::Known(V128);
        self.vals.push(val);
        self.max_depth = self.max_depth.max(self.vals.len());
    }

    /// Pushes a value of type `ty`.
    fn push_val(&mut self, ty: ValType) {
        self.push(Operand::Known(ty));
    }

    /// Pushes values of `types`, in order.
    fn push_vals(&mut self, types: &[ValType]) {
        for &ty in types {
            self.push_val(ty);
        }
    }

    /// Pops any operand; `Unknown` from the bottom of an unreachable frame.
    fn pop(&mut self) -> Check<Operand> {
        let frame = self.frame()?;
        let (height, unreachable) = (frame.height, frame.unreachable);
        if self.vals.len() > height
            && let Some(val) = self.vals.pop()
        {
            return Ok(val);
        }
        if unreachable {
            Ok(Operand::Unknown)
        } else {
            Err("type mismatch: expected a value, but the operand stack is empty".into())
        }
    }

    /// Pops an operand that must have type `expected` (or be unknown); returns it as popped.
    fn pop_expect(&mut self, expected: ValType) -> Check<Operand> {
        let actual = self.pop()?;
        match actual {
            Operand::Known(ty) if ty != expected => Err(mismatch(expected, ty)),
            _ => Ok(actual),
        }
    }

    /// Pops values of `types` (the last type is on top).
    fn pop_vals(&mut self, types: &[ValType]) -> Check {
        for &ty in types.iter().rev() {
            self.pop_expect(ty)?;
        }
        Ok(())
    }

    /// Opens a control frame whose parameters are already popped, pushing them back.
    fn push_ctrl(&mut self, kind: FrameKind, start_types: &'m [ValType], end_types: &'m [ValType]) {
        self.ctrls.push(CtrlFrame {
            kind,
            start_types,
            end_types,
            height: self.vals.len(),
            unreachable: false,
        });
        self.push_vals(start_types);
    }

    /// Closes the innermost frame: its results must be exactly what is left on its stack.
    fn pop_ctrl(&mut self) -> Check<CtrlFrame<'m>> {
        let frame = *self.frame()?;
        self.pop_vals(frame.end_types)?;
        if self.vals.len() != frame.height {
            return Err(format!(
                "type mismatch: {} values remaining on the stack at the end of a block",
                self.vals.len() - frame.height
            )
            .into());
        }
        self.ctrls.pop();
        Ok(frame)
    }

    /// Marks the rest of the innermost frame unreachable.
    fn set_unreachable(&mut self) {
        if let Some(frame) = self.ctrls.last_mut() {
            self.vals.truncate(frame.height);
            frame.unreachable = true;
        }
    }

    /// The label types of the frame `depth` levels out.
    fn label(&self, depth: u32) -> Check<&'m [ValType]> {
        self.ctrls
            .len()
            .checked_sub(depth as usize)
            .and_then(|n| n.checked_sub(1))
            .map(|idx| self.ctrls[idx].label_types())
            .ok_or_else(|| format!("unknown label {depth}").into())
    }

    /// The parameters and results of a block type.
    fn block_signature(&self, bt: BlockType) -> Check<(&'m [ValType], &'m [ValType])> {
        let module: &'m Module = self.ctx.module;
        module.block_signature(bt).ok_or_else(|| match bt {
            BlockType::TypeIdx(idx) => format!("unknown type {idx}").into(),
            _ => "unknown block type".into(),
        })
    }

    // ── Instruction helpers ──────────────────────────────────────────────────

    /// `[input] -> [output]`.
    fn unop(&mut self, input: ValType, output: ValType) -> Check {
        self.pop_expect(input)?;
        self.push_val(output);
        Ok(())
    }

    /// `[input input] -> [output]`.
    fn binop(&mut self, input: ValType, output: ValType) -> Check {
        self.pop_expect(input)?;
        self.pop_expect(input)?;
        self.push_val(output);
        Ok(())
    }

    /// Pops `n` `i32` operands.
    fn pop_i32s(&mut self, n: usize) -> Check {
        for _ in 0..n {
            self.pop_expect(I32)?;
        }
        Ok(())
    }

    /// Requires memory `idx` to exist.
    fn require_memory(&self, idx: u32) -> Check {
        if (idx as usize) < self.ctx.num_memories {
            Ok(())
        } else {
            Err(format!("unknown memory {idx}").into())
        }
    }

    /// Checks memory 0 exists and the alignment does not exceed the access width.
    fn check_memarg(&self, op: &Op, memarg: MemArg) -> Check {
        let Some(width) = op.access_width() else {
            return Err(format!("{} is not a load or store", op.name()).into());
        };
        self.check_access(width, memarg)
    }

    /// Checks memory 0 exists and the alignment does not exceed `width` bytes.
    fn check_access(&self, width: u32, memarg: MemArg) -> Check {
        self.require_memory(0)?;
        if memarg.align >= 32 || (1u64 << memarg.align) > u64::from(width) {
            return Err(format!(
                "alignment must not be larger than natural: 2^{} > {width} bytes",
                memarg.align
            )
            .into());
        }
        Ok(())
    }

    /// `t.load`: `[i32] -> [ty]`.
    fn load(&mut self, op: &Op, memarg: MemArg, ty: ValType) -> Check {
        self.check_memarg(op, memarg)?;
        self.unop(I32, ty)
    }

    /// `t.store`: `[i32 ty] -> []`.
    fn store(&mut self, op: &Op, memarg: MemArg, ty: ValType) -> Check {
        self.check_memarg(op, memarg)?;
        self.pop_expect(ty)?;
        self.pop_expect(I32)?;
        Ok(())
    }

    /// Requires the `DataCount` section and data segment `idx`.
    fn require_data(&self, idx: u32) -> Check {
        let module = self.ctx.module;
        if module.data_count.is_none() {
            return Err("data count section required".into());
        }
        if (idx as usize) < module.data.len() {
            Ok(())
        } else {
            Err(format!("unknown data segment {idx}").into())
        }
    }

    /// The type of table `idx`.
    fn table(&self, idx: u32) -> Check<TableType> {
        self.ctx
            .tables
            .get(idx as usize)
            .copied()
            .ok_or_else(|| format!("unknown table {idx}").into())
    }

    /// The reference type of element segment `idx`.
    fn elem_type(&self, idx: u32) -> Check<ValType> {
        self.ctx
            .module
            .elements
            .get(idx as usize)
            .map(|segment| segment.ty)
            .ok_or_else(|| format!("unknown elem segment {idx}").into())
    }

    /// The type of global `idx`.
    fn global(&self, idx: u32) -> Check<GlobalType> {
        self.ctx
            .globals
            .get(idx as usize)
            .copied()
            .ok_or_else(|| format!("unknown global {idx}").into())
    }

    /// Pops the arguments of `ty` and pushes its results.
    fn call_sig(&mut self, ty: &FuncType) -> Check {
        self.pop_vals(&ty.params)?;
        self.push_vals(&ty.results);
        Ok(())
    }

    /// `br_table`: every target's label must have the default's arity and accept the
    /// operands; the operands popped for one target are pushed back as popped for the next.
    fn br_table(&mut self, targets: &[u32], default: u32) -> Check {
        self.pop_expect(I32)?;
        let default_types = self.label(default)?;
        let arity = default_types.len();
        let mut scratch = core::mem::take(&mut self.scratch);
        for &target in targets {
            let types = self.label(target)?;
            if types.len() != arity {
                return Err(format!(
                    "type mismatch: br_table target {target} has arity {}, default {default} has \
                     arity {arity}",
                    types.len()
                )
                .into());
            }
            scratch.clear();
            for &ty in types.iter().rev() {
                scratch.push(self.pop_expect(ty)?);
            }
            while let Some(val) = scratch.pop() {
                self.push(val);
            }
        }
        self.scratch = scratch;
        self.pop_vals(default_types)?;
        self.set_unreachable();
        Ok(())
    }

    /// A SIMD instruction: its memory and lane immediates, then its signature.
    fn simd(&mut self, op: &SimdOp) -> Check {
        if let (Some(memarg), Some(width)) = (op.memarg(), op.access_width()) {
            self.check_access(width, memarg)?;
        }
        let lane_ok = match op {
            SimdOp::I8x16Shuffle(lanes) => lanes.iter().all(|&lane| lane < 32),
            _ => op.lane().zip(op.lane_count()).is_none_or(|(lane, count)| lane < count),
        };
        if !lane_ok {
            return Err(format!("invalid lane index in {}", op.name()).into());
        }
        let (params, results) = op.signature();
        self.pop_vals(params)?;
        self.push_vals(results);
        Ok(())
    }

    /// Untyped `select`: both operands must be the same number type.
    fn select(&mut self) -> Check {
        self.pop_expect(I32)?;
        let t1 = self.pop()?;
        let t2 = self.pop()?;
        if !t1.is_num() || !t2.is_num() {
            return Err(format!(
                "type mismatch: select without a type annotation requires number operands, \
                 found {t2} and {t1}"
            )
            .into());
        }
        let ty = match (t1, t2) {
            (Operand::Known(a), Operand::Known(b)) if a != b => return Err(mismatch(b, a)),
            (Operand::Unknown, ty) | (ty, _) => ty,
        };
        self.push(ty);
        Ok(())
    }

    // ── Instructions ─────────────────────────────────────────────────────────

    /// Type-checks one instruction.
    #[allow(
        clippy::too_many_lines,
        clippy::cognitive_complexity,
        reason = "one exhaustive arm group per instruction family keeps the typing rules together"
    )]
    fn check_op(&mut self, op: &Op, locals: &[ValType]) -> Check {
        match op {
            // ── Control ──────────────────────────────────────────────────────
            Op::Unreachable => self.set_unreachable(),
            Op::Nop => {}
            Op::Block(bt) => {
                let (params, results) = self.block_signature(*bt)?;
                self.pop_vals(params)?;
                self.push_ctrl(FrameKind::Block, params, results);
            }
            Op::Loop(bt) => {
                let (params, results) = self.block_signature(*bt)?;
                self.pop_vals(params)?;
                self.push_ctrl(FrameKind::Loop, params, results);
            }
            Op::If(bt) => {
                let (params, results) = self.block_signature(*bt)?;
                self.pop_expect(I32)?;
                self.pop_vals(params)?;
                self.push_ctrl(FrameKind::If, params, results);
            }
            Op::Else => {
                if self.frame()?.kind != FrameKind::If {
                    return Err("else without a matching if".into());
                }
                let frame = self.pop_ctrl()?;
                self.push_ctrl(FrameKind::Else, frame.start_types, frame.end_types);
            }
            Op::End => {
                let frame = self.pop_ctrl()?;
                if frame.kind == FrameKind::If && frame.start_types != frame.end_types {
                    return Err(
                        "type mismatch: if without else must have matching parameter and result \
                         types"
                            .into(),
                    );
                }
                self.push_vals(frame.end_types);
            }
            Op::Br(depth) => {
                let types = self.label(*depth)?;
                self.pop_vals(types)?;
                self.set_unreachable();
            }
            Op::BrIf(depth) => {
                let types = self.label(*depth)?;
                self.pop_expect(I32)?;
                self.pop_vals(types)?;
                self.push_vals(types);
            }
            Op::BrTable { targets, default } => self.br_table(targets, *default)?,
            Op::Return => {
                let results = self.ctrls.first().map_or(&[][..], |f| f.end_types);
                self.pop_vals(results)?;
                self.set_unreachable();
            }
            Op::Call(func) => {
                let ctx = self.ctx;
                let Some(&ty) = ctx.func_types.get(*func as usize) else {
                    return Err(format!("unknown function {func}").into());
                };
                self.has_calls = true;
                self.call_sig(ty)?;
            }
            Op::CallIndirect {
                type_idx,
                table_idx,
            } => {
                let table = self.table(*table_idx)?;
                if table.elem != FuncRef {
                    return Err(mismatch(FuncRef, table.elem));
                }
                let module: &'m Module = self.ctx.module;
                let Some(ty) = module.types.get(*type_idx as usize) else {
                    return Err(format!("unknown type {type_idx}").into());
                };
                self.has_calls = true;
                self.pop_expect(I32)?;
                self.call_sig(ty)?;
            }

            // ── Reference ────────────────────────────────────────────────────
            Op::RefNull(ty) => {
                if !ty.is_ref() {
                    return Err(format!("malformed reference type {ty}").into());
                }
                self.push_val(*ty);
            }
            Op::RefIsNull => {
                let val = self.pop()?;
                if !val.is_ref() {
                    return Err(mismatch("a reference", val));
                }
                self.push_val(I32);
            }
            Op::RefFunc(func) => match self.ctx.declared.get(*func as usize) {
                None => return Err(format!("unknown function {func}").into()),
                Some(false) => {
                    return Err(format!("undeclared function reference {func}").into());
                }
                Some(true) => {
                    self.has_calls = true;
                    self.push_val(FuncRef);
                }
            },

            // ── Parametric ───────────────────────────────────────────────────
            Op::Drop => {
                self.pop()?;
            }
            Op::Select => self.select()?,
            Op::SelectTyped(ty) => {
                self.pop_expect(I32)?;
                self.pop_expect(*ty)?;
                self.pop_expect(*ty)?;
                self.push_val(*ty);
            }

            // ── Variable ─────────────────────────────────────────────────────
            Op::LocalGet(idx) => self.push_val(local(locals, *idx)?),
            Op::LocalSet(idx) => {
                self.pop_expect(local(locals, *idx)?)?;
            }
            Op::LocalTee(idx) => {
                let ty = local(locals, *idx)?;
                self.unop(ty, ty)?;
            }
            Op::GlobalGet(idx) => self.push_val(self.global(*idx)?.val_type),
            Op::GlobalSet(idx) => {
                let global = self.global(*idx)?;
                if !global.mutable {
                    return Err(format!("global is immutable: global.set {idx}").into());
                }
                self.pop_expect(global.val_type)?;
            }

            // ── Table ────────────────────────────────────────────────────────
            Op::TableGet(idx) => {
                let elem = self.table(*idx)?.elem;
                self.has_calls = true;
                self.unop(I32, elem)?;
            }
            Op::TableSet(idx) => {
                let elem = self.table(*idx)?.elem;
                self.has_calls = true;
                self.pop_expect(elem)?;
                self.pop_expect(I32)?;
            }
            Op::TableInit {
                elem_idx,
                table_idx,
            } => {
                let table_ty = self.table(*table_idx)?.elem;
                let elem_ty = self.elem_type(*elem_idx)?;
                if table_ty != elem_ty {
                    return Err(mismatch(table_ty, elem_ty));
                }
                self.has_calls = true;
                self.pop_i32s(3)?;
            }
            Op::ElemDrop(idx) => {
                self.elem_type(*idx)?;
                self.has_calls = true;
            }
            Op::TableCopy { dst, src } => {
                let dst_ty = self.table(*dst)?.elem;
                let src_ty = self.table(*src)?.elem;
                if dst_ty != src_ty {
                    return Err(mismatch(dst_ty, src_ty));
                }
                self.has_calls = true;
                self.pop_i32s(3)?;
            }
            Op::TableGrow(idx) => {
                let elem = self.table(*idx)?.elem;
                self.has_calls = true;
                self.pop_expect(I32)?;
                self.pop_expect(elem)?;
                self.push_val(I32);
            }
            Op::TableSize(idx) => {
                self.table(*idx)?;
                self.push_val(I32);
            }
            Op::TableFill(idx) => {
                let elem = self.table(*idx)?.elem;
                self.has_calls = true;
                self.pop_expect(I32)?;
                self.pop_expect(elem)?;
                self.pop_expect(I32)?;
            }

            // ── Memory ───────────────────────────────────────────────────────
            Op::I32Load(m)
            | Op::I32Load8S(m)
            | Op::I32Load8U(m)
            | Op::I32Load16S(m)
            | Op::I32Load16U(m) => self.load(op, *m, I32)?,
            Op::I64Load(m)
            | Op::I64Load8S(m)
            | Op::I64Load8U(m)
            | Op::I64Load16S(m)
            | Op::I64Load16U(m)
            | Op::I64Load32S(m)
            | Op::I64Load32U(m) => self.load(op, *m, I64)?,
            Op::F32Load(m) => self.load(op, *m, F32)?,
            Op::F64Load(m) => self.load(op, *m, F64)?,
            Op::I32Store(m) | Op::I32Store8(m) | Op::I32Store16(m) => self.store(op, *m, I32)?,
            Op::I64Store(m) | Op::I64Store8(m) | Op::I64Store16(m) | Op::I64Store32(m) => {
                self.store(op, *m, I64)?;
            }
            Op::F32Store(m) => self.store(op, *m, F32)?,
            Op::F64Store(m) => self.store(op, *m, F64)?,
            Op::MemorySize(mem) => {
                self.require_memory(*mem)?;
                self.push_val(I32);
            }
            Op::MemoryGrow(mem) => {
                self.require_memory(*mem)?;
                self.has_calls = true;
                self.unop(I32, I32)?;
            }
            Op::MemoryInit { data_idx, mem_idx } => {
                self.require_memory(*mem_idx)?;
                self.require_data(*data_idx)?;
                self.has_calls = true;
                self.pop_i32s(3)?;
            }
            Op::DataDrop(idx) => {
                self.require_data(*idx)?;
                self.has_calls = true;
            }
            Op::MemoryCopy { dst, src } => {
                self.require_memory(*dst)?;
                self.require_memory(*src)?;
                self.has_calls = true;
                self.pop_i32s(3)?;
            }
            Op::MemoryFill(mem) => {
                self.require_memory(*mem)?;
                self.has_calls = true;
                self.pop_i32s(3)?;
            }

            // ── Constants ────────────────────────────────────────────────────
            Op::I32Const(_) => self.push_val(I32),
            Op::I64Const(_) => self.push_val(I64),
            Op::F32Const(_) => self.push_val(F32),
            Op::F64Const(_) => self.push_val(F64),

            // ── Tests and comparisons ────────────────────────────────────────
            Op::I32Eqz => self.unop(I32, I32)?,
            Op::I64Eqz => self.unop(I64, I32)?,
            Op::I32Eq
            | Op::I32Ne
            | Op::I32LtS
            | Op::I32LtU
            | Op::I32GtS
            | Op::I32GtU
            | Op::I32LeS
            | Op::I32LeU
            | Op::I32GeS
            | Op::I32GeU => self.binop(I32, I32)?,
            Op::I64Eq
            | Op::I64Ne
            | Op::I64LtS
            | Op::I64LtU
            | Op::I64GtS
            | Op::I64GtU
            | Op::I64LeS
            | Op::I64LeU
            | Op::I64GeS
            | Op::I64GeU => self.binop(I64, I32)?,
            Op::F32Eq | Op::F32Ne | Op::F32Lt | Op::F32Gt | Op::F32Le | Op::F32Ge => {
                self.binop(F32, I32)?;
            }
            Op::F64Eq | Op::F64Ne | Op::F64Lt | Op::F64Gt | Op::F64Le | Op::F64Ge => {
                self.binop(F64, I32)?;
            }

            // ── Arithmetic ───────────────────────────────────────────────────
            Op::I32Clz | Op::I32Ctz => self.unop(I32, I32)?,
            Op::I32Popcnt => {
                // The x86-64 baseline can call a helper without POPCNT support.
                self.has_calls = true;
                self.unop(I32, I32)?;
            }
            Op::I32Add
            | Op::I32Sub
            | Op::I32Mul
            | Op::I32DivS
            | Op::I32DivU
            | Op::I32RemS
            | Op::I32RemU
            | Op::I32And
            | Op::I32Or
            | Op::I32Xor
            | Op::I32Shl
            | Op::I32ShrS
            | Op::I32ShrU
            | Op::I32Rotl
            | Op::I32Rotr => self.binop(I32, I32)?,
            Op::I64Clz | Op::I64Ctz => self.unop(I64, I64)?,
            Op::I64Popcnt => {
                self.has_calls = true;
                self.unop(I64, I64)?;
            }
            Op::I64Add
            | Op::I64Sub
            | Op::I64Mul
            | Op::I64DivS
            | Op::I64DivU
            | Op::I64RemS
            | Op::I64RemU
            | Op::I64And
            | Op::I64Or
            | Op::I64Xor
            | Op::I64Shl
            | Op::I64ShrS
            | Op::I64ShrU
            | Op::I64Rotl
            | Op::I64Rotr => self.binop(I64, I64)?,
            Op::F32Abs | Op::F32Neg | Op::F32Sqrt => self.unop(F32, F32)?,
            Op::F32Ceil | Op::F32Floor | Op::F32Trunc | Op::F32Nearest => {
                // The x86-64 baseline can call a helper without SSE4.1 support.
                self.has_calls = true;
                self.unop(F32, F32)?;
            }
            Op::F32Add
            | Op::F32Sub
            | Op::F32Mul
            | Op::F32Div
            | Op::F32Min
            | Op::F32Max
            | Op::F32Copysign => self.binop(F32, F32)?,
            Op::F64Abs | Op::F64Neg | Op::F64Sqrt => self.unop(F64, F64)?,
            Op::F64Ceil | Op::F64Floor | Op::F64Trunc | Op::F64Nearest => {
                self.has_calls = true;
                self.unop(F64, F64)?;
            }
            Op::F64Add
            | Op::F64Sub
            | Op::F64Mul
            | Op::F64Div
            | Op::F64Min
            | Op::F64Max
            | Op::F64Copysign => self.binop(F64, F64)?,

            // ── Conversions ──────────────────────────────────────────────────
            Op::I32WrapI64 => self.unop(I64, I32)?,
            Op::I32TruncF32S
            | Op::I32TruncF32U
            | Op::I32ReinterpretF32
            | Op::I32TruncSatF32S
            | Op::I32TruncSatF32U => self.unop(F32, I32)?,
            Op::I32TruncF64S | Op::I32TruncF64U | Op::I32TruncSatF64S | Op::I32TruncSatF64U => {
                self.unop(F64, I32)?;
            }
            Op::I64ExtendI32S | Op::I64ExtendI32U => self.unop(I32, I64)?,
            Op::I64TruncF32S | Op::I64TruncF32U | Op::I64TruncSatF32S | Op::I64TruncSatF32U => {
                self.unop(F32, I64)?;
            }
            Op::I64TruncF64S
            | Op::I64TruncF64U
            | Op::I64ReinterpretF64
            | Op::I64TruncSatF64S
            | Op::I64TruncSatF64U => self.unop(F64, I64)?,
            Op::F32ConvertI32S | Op::F32ConvertI32U | Op::F32ReinterpretI32 => {
                self.unop(I32, F32)?;
            }
            Op::F32ConvertI64S | Op::F32ConvertI64U => self.unop(I64, F32)?,
            Op::F32DemoteF64 => self.unop(F64, F32)?,
            Op::F64ConvertI32S | Op::F64ConvertI32U => self.unop(I32, F64)?,
            Op::F64ConvertI64S | Op::F64ConvertI64U | Op::F64ReinterpretI64 => {
                self.unop(I64, F64)?;
            }
            Op::F64PromoteF32 => self.unop(F32, F64)?,

            // ── Sign extension ───────────────────────────────────────────────
            Op::I32Extend8S | Op::I32Extend16S => self.unop(I32, I32)?,
            Op::I64Extend8S | Op::I64Extend16S | Op::I64Extend32S => self.unop(I64, I64)?,

            // ── Fixed-width SIMD ─────────────────────────────────────────────
            Op::Simd(simd) => self.simd(simd)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Op::*;
    use crate::types::ValType::ExternRef;
    use crate::types::{DataSegment, ElemSegment, Export, GlobalDef, Import, LocalGroup};

    // ── Fixtures ─────────────────────────────────────────────────────────────

    /// Appends a defined function and returns its function index.
    fn add_func(
        m: &mut Module,
        params: &[ValType],
        results: &[ValType],
        locals: &[(u32, ValType)],
        ops: Vec<Op>,
    ) -> u32 {
        let type_idx = m.types.len() as u32;
        m.types.push(FuncType::new(params, results));
        m.funcs.push(type_idx);
        m.bodies.push(FunctionBody {
            locals: locals
                .iter()
                .map(|&(count, val_type)| LocalGroup { count, val_type })
                .collect(),
            ops: ops.into(),
        });
        (m.num_funcs() - 1) as u32
    }

    /// A module with one function.
    fn single(params: &[ValType], results: &[ValType], ops: Vec<Op>) -> Module {
        let mut m = Module::default();
        add_func(&mut m, params, results, &[], ops);
        m
    }

    /// A module with one function and one 1-page memory.
    fn with_memory(params: &[ValType], results: &[ValType], ops: Vec<Op>) -> Module {
        let mut m = single(params, results, ops);
        m.memories.push(mem_type(1, None));
        m
    }

    const fn mem_type(min: u32, max: Option<u32>) -> MemType {
        MemType {
            limits: Limits { min, max },
        }
    }

    const fn table_type(elem: ValType, min: u32) -> TableType {
        TableType {
            elem,
            limits: Limits { min, max: None },
        }
    }

    fn import(kind: ImportKind) -> Import {
        Import {
            module: "env".into(),
            name: "x".into(),
            kind,
        }
    }

    fn export(name: &str, kind: ExportKind, index: u32) -> Export {
        Export {
            name: name.into(),
            kind,
            index,
        }
    }

    const fn global(val_type: ValType, mutable: bool, init: InitExpr) -> GlobalDef {
        GlobalDef {
            ty: GlobalType { val_type, mutable },
            init,
        }
    }

    fn elem(ty: ValType, mode: ElemMode, items: &[ElemItem]) -> ElemSegment {
        ElemSegment {
            ty,
            mode,
            items: items.into(),
        }
    }

    fn passive_data(bytes: &[u8]) -> DataSegment {
        DataSegment {
            mode: DataMode::Passive,
            data: bytes.into(),
        }
    }

    const fn ma(align: u32) -> MemArg {
        MemArg { align, offset: 0 }
    }

    fn valid(m: &Module) -> ValidatedModule {
        validate_module(m).unwrap_or_else(|e| panic!("expected a valid module, got: {e}"))
    }

    fn invalid(m: &Module, needle: &str) -> ValidateError {
        let Err(e) = validate_module(m) else {
            panic!("expected an invalid module ({needle})");
        };
        assert!(e.message.contains(needle), "expected {needle:?}, got: {e}");
        e
    }

    // ── Valid modules ────────────────────────────────────────────────────────

    #[test]
    fn simple_function_summary() {
        let mut m = Module::default();
        add_func(
            &mut m,
            &[I32, I64],
            &[I32],
            &[(2, F32), (1, F64)],
            vec![
                I32Const(1),
                I32Const(2),
                I32Const(3),
                I32Add,
                I32Add,
                LocalGet(0),
                I32Add,
                End,
            ],
        );
        let v = valid(&m);
        assert_eq!(v.funcs.len(), 1);
        let f = &v.funcs[0];
        assert_eq!(f.max_stack_depth, 3);
        assert_eq!(f.total_locals, 5);
        assert_eq!(&*f.local_types, &[I32, I64, F32, F32, F64]);
        assert!(!f.has_calls);
        assert_eq!(&*v.declared_funcs, &[false]);
    }

    #[test]
    fn multi_value_blocks_and_loops() {
        let mut m = Module::default();
        // type 0: [i32 i32] -> [i32 i32]; type 1: [i32] -> [i32]
        m.types.push(FuncType::new(&[I32, I32], &[I32, I32]));
        m.types.push(FuncType::new(&[I32], &[I32]));
        let f = add_func(
            &mut m,
            &[I32, I32],
            &[I32, I32],
            &[],
            vec![
                LocalGet(0),
                LocalGet(1),
                Block(BlockType::TypeIdx(0)),
                Br(0),
                End,
                // swap through a block with params
                Block(BlockType::TypeIdx(0)),
                LocalSet(0),
                LocalSet(1),
                LocalGet(0),
                LocalGet(1),
                End,
                Drop,
                Loop(BlockType::TypeIdx(1)),
                I32Const(1),
                I32Add,
                LocalGet(0),
                BrIf(0),
                End,
                LocalGet(1),
                I32Const(0),
                If(BlockType::TypeIdx(0)),
                Else,
                Drop,
                Drop,
                I32Const(1),
                I32Const(2),
                End,
                Drop,
                Drop,
                LocalGet(0),
                LocalGet(1),
                End,
            ],
        );
        let v = valid(&m);
        assert_eq!(v.funcs[f as usize].max_stack_depth, 3);
    }

    #[test]
    fn if_with_params_and_no_else_is_valid_when_signature_is_identity() {
        let mut m = Module::default();
        m.types.push(FuncType::new(&[I32], &[I32]));
        add_func(
            &mut m,
            &[],
            &[I32],
            &[],
            vec![
                I32Const(5),
                I32Const(1),
                If(BlockType::TypeIdx(0)),
                I32Const(1),
                I32Add,
                End,
                End,
            ],
        );
        valid(&m);
    }

    #[test]
    fn polymorphic_unreachable_code() {
        // Operands below an unreachable frame are unknown and satisfy any type.
        valid(&single(&[], &[I32], vec![Unreachable, I32Add, End]));
        valid(&single(&[], &[I64], vec![Unreachable, Select, End]));
        valid(&single(&[], &[F64], vec![Unreachable, End]));
        valid(&single(
            &[],
            &[I32],
            vec![I32Const(1), Return, I64Const(0), Drop, F32Add, Drop, End],
        ));
        valid(&single(
            &[],
            &[],
            vec![Block(BlockType::Empty), Br(0), I32Add, Drop, End, End],
        ));
        // Polymorphic `select` adopts the known operand's type.
        valid(&single(
            &[],
            &[F32],
            vec![Unreachable, F32Const(0), I32Const(1), Select, End],
        ));
        // Unknown values still must not leave stray known values behind.
        invalid(
            &single(&[], &[I32], vec![Unreachable, F32Const(0), End]),
            "type mismatch",
        );
        invalid(
            &single(&[], &[], vec![Unreachable, I64Const(0), I32Add, Drop, End]),
            "type mismatch",
        );
    }

    #[test]
    fn br_table_unifies_targets() {
        let ops = vec![
            Block(BlockType::Value(I32)),
            Block(BlockType::Value(I32)),
            I32Const(7),
            LocalGet(0),
            BrTable {
                targets: [0, 1, 0].into(),
                default: 1,
            },
            End,
            End,
            End,
        ];
        let m = single(&[I32], &[I32], ops);
        assert_eq!(valid(&m).funcs[0].max_stack_depth, 2);

        // A loop label's types are its parameters (none here), so the arities differ.
        invalid(
            &single(
                &[I32],
                &[I32],
                vec![
                    Block(BlockType::Value(I32)),
                    Loop(BlockType::Value(I32)),
                    I32Const(7),
                    LocalGet(0),
                    BrTable {
                        targets: [0].into(),
                        default: 1,
                    },
                    End,
                    End,
                    End,
                ],
            ),
            "arity",
        );
        // Same arity, different types.
        invalid(
            &single(
                &[I32],
                &[],
                vec![
                    Block(BlockType::Value(F32)),
                    Block(BlockType::Value(I32)),
                    I32Const(7),
                    LocalGet(0),
                    BrTable {
                        targets: [0].into(),
                        default: 1,
                    },
                    End,
                    Drop,
                    End,
                    Drop,
                    End,
                ],
            ),
            "type mismatch",
        );
    }

    #[test]
    fn br_table_in_unreachable_code_and_bad_labels() {
        // In unreachable code the operands are unknown, so differing types unify.
        valid(&single(
            &[],
            &[],
            vec![
                Block(BlockType::Value(F32)),
                Block(BlockType::Value(I32)),
                Unreachable,
                BrTable {
                    targets: [0].into(),
                    default: 1,
                },
                End,
                Drop,
                F32Const(0),
                End,
                Drop,
                End,
            ],
        ));
        invalid(
            &single(
                &[],
                &[],
                vec![
                    I32Const(0),
                    BrTable {
                        targets: [0, 3].into(),
                        default: 0,
                    },
                    End,
                ],
            ),
            "unknown label 3",
        );
    }

    #[test]
    fn bulk_memory() {
        let mut m = with_memory(
            &[],
            &[I32],
            vec![
                I32Const(0),
                I32Const(0),
                I32Const(4),
                MemoryInit {
                    data_idx: 0,
                    mem_idx: 0,
                },
                DataDrop(0),
                I32Const(8),
                I32Const(0),
                I32Const(4),
                MemoryCopy { dst: 0, src: 0 },
                I32Const(0),
                I32Const(0xFF),
                I32Const(16),
                MemoryFill(0),
                I32Const(1),
                MemoryGrow(0),
                Drop,
                MemorySize(0),
                I64Load(ma(3)),
                I32WrapI64,
                End,
            ],
        );
        m.data.push(passive_data(b"abcd"));
        m.data_count = Some(1);
        let v = valid(&m);
        assert!(v.funcs[0].has_calls);
        assert_eq!(v.funcs[0].max_stack_depth, 3);
    }

    #[test]
    fn reference_types_and_tables() {
        let mut m = Module::default();
        m.tables.push(table_type(FuncRef, 2));
        m.tables.push(table_type(ExternRef, 2));
        m.tables.push(table_type(FuncRef, 2));
        let callee = add_func(&mut m, &[I32], &[I32], &[], vec![LocalGet(0), End]);
        m.elements.push(elem(
            FuncRef,
            ElemMode::Declarative,
            &[ElemItem::FuncIdx(callee)],
        ));
        m.elements.push(elem(
            ExternRef,
            ElemMode::Passive,
            &[ElemItem::Expr(InitExpr::RefNull(ExternRef))],
        ));
        let f = add_func(
            &mut m,
            &[],
            &[I32],
            &[(1, FuncRef)],
            vec![
                I32Const(0),
                RefFunc(callee),
                TableSet(0),
                I32Const(0),
                TableGet(0),
                LocalTee(0),
                RefIsNull,
                Drop,
                RefNull(ExternRef),
                I32Const(1),
                TableGrow(1),
                TableSize(1),
                I32Add,
                Drop,
                I32Const(0),
                RefNull(ExternRef),
                I32Const(1),
                TableFill(1),
                I32Const(0),
                I32Const(0),
                I32Const(1),
                TableCopy { dst: 2, src: 0 },
                I32Const(0),
                I32Const(0),
                I32Const(1),
                TableInit {
                    elem_idx: 1,
                    table_idx: 1,
                },
                ElemDrop(1),
                LocalGet(0),
                RefNull(FuncRef),
                I32Const(1),
                SelectTyped(FuncRef),
                Drop,
                I32Const(41),
                I32Const(0),
                CallIndirect {
                    type_idx: 0,
                    table_idx: 0,
                },
                End,
            ],
        );
        let v = valid(&m);
        let func = &v.funcs[f as usize];
        assert!(func.has_calls);
        assert_eq!(&*v.declared_funcs, &[true, false]);
        assert!(!v.funcs[callee as usize].has_calls);
    }

    #[test]
    fn declared_funcs_from_elements_globals_and_exports() {
        let mut m = Module::default();
        m.imports.push(import(ImportKind::Func(0)));
        m.types.push(FuncType::new(&[], &[]));
        for _ in 0..4 {
            m.funcs.push(0);
            m.bodies.push(FunctionBody {
                locals: Box::new([]),
                ops: Box::new([End]),
            });
        }
        m.tables.push(table_type(FuncRef, 1));
        m.elements.push(elem(
            FuncRef,
            ElemMode::Active {
                table_idx: 0,
                offset: InitExpr::I32Const(0),
            },
            &[ElemItem::FuncIdx(1)],
        ));
        m.elements.push(elem(
            FuncRef,
            ElemMode::Passive,
            &[ElemItem::Expr(InitExpr::RefFunc(0))],
        ));
        m.globals.push(global(FuncRef, false, InitExpr::RefFunc(3)));
        m.exports.push(export("f", ExportKind::Func, 4));
        let v = valid(&m);
        assert_eq!(&*v.declared_funcs, &[true, true, false, true, true]);
        assert_eq!(v.funcs.len(), 4);
    }

    #[test]
    fn calls_and_imports() {
        let mut m = Module::default();
        m.types.push(FuncType::new(&[I32, I64, F32], &[F64]));
        m.imports.push(import(ImportKind::Func(0)));
        let f = add_func(
            &mut m,
            &[],
            &[F64],
            &[],
            vec![I32Const(1), I64Const(2), F32Const(0), Call(0), End],
        );
        assert_eq!(f, 1);
        let v = valid(&m);
        assert_eq!(v.funcs.len(), 1);
        assert!(v.funcs[0].has_calls);
        assert_eq!(v.funcs[0].max_stack_depth, 3);

        let mut bad = m.clone();
        bad.bodies[0].ops = vec![I32Const(1), I64Const(2), Call(0), End].into();
        let e = invalid(&bad, "type mismatch");
        assert_eq!(e.func, Some(1));
        assert_eq!(e.op_index, Some(2));
        let mut bad = m;
        bad.bodies[0].ops = vec![Call(9), End].into();
        invalid(&bad, "unknown function 9");
    }

    #[test]
    fn globals_and_constant_expressions() {
        let mut m = Module::default();
        m.imports.push(import(ImportKind::Global(GlobalType {
            val_type: I64,
            mutable: false,
        })));
        m.globals.push(global(I64, true, InitExpr::GlobalGet(0)));
        m.globals.push(global(F32, false, InitExpr::F32Const(0)));
        add_func(
            &mut m,
            &[],
            &[F32],
            &[],
            vec![GlobalGet(0), GlobalSet(1), GlobalGet(2), End],
        );
        valid(&m);

        let mut bad = m.clone();
        bad.bodies[0].ops = vec![F32Const(0), GlobalSet(2), F32Const(0), End].into();
        invalid(&bad, "global is immutable");
        let mut bad = m.clone();
        bad.bodies[0].ops = vec![GlobalGet(3), End].into();
        invalid(&bad, "unknown global 3");
        let mut bad = m;
        bad.globals[1].init = InitExpr::I32Const(0);
        invalid(&bad, "type mismatch");
    }

    #[test]
    fn locals_are_bounds_checked() {
        let mut m = Module::default();
        add_func(
            &mut m,
            &[I32],
            &[],
            &[(1, I64)],
            vec![LocalGet(1), LocalSet(1), LocalGet(0), LocalTee(0), Drop, End],
        );
        valid(&m);
        invalid(&single(&[I32], &[], vec![LocalGet(1), Drop, End]), "unknown local 1");
        invalid(
            &single(&[I32], &[], vec![I64Const(0), LocalSet(0), End]),
            "type mismatch",
        );
        let mut huge = Module::default();
        add_func(&mut huge, &[], &[], &[(u32::MAX, I32), (u32::MAX, I32)], vec![End]);
        invalid(&huge, "too many locals");
    }

    // ── Invalid function bodies ──────────────────────────────────────────────

    #[test]
    fn type_mismatch_and_underflow() {
        let e = invalid(
            &single(&[], &[], vec![I64Const(1), I32Const(2), I32Add, Drop, End]),
            "type mismatch",
        );
        assert_eq!((e.func, e.op_index), (Some(0), Some(2)));
        invalid(&single(&[], &[I32], vec![I32Add, End]), "operand stack is empty");
        invalid(&single(&[], &[I32], vec![End]), "operand stack is empty");
        invalid(
            &single(&[], &[], vec![I32Const(1), End]),
            "values remaining on the stack",
        );
        invalid(
            &single(&[], &[], vec![I32Const(1), Block(BlockType::Empty), Drop, End, End]),
            "operand stack is empty",
        );
        invalid(&single(&[], &[], vec![F32Const(0), I64Eqz, Drop, End]), "type mismatch");
        invalid(
            &single(&[], &[], vec![I32Const(0), F64ConvertI64S, Drop, End]),
            "type mismatch",
        );
        invalid(
            &single(&[], &[], vec![F64Const(0), I32TruncSatF32S, Drop, End]),
            "type mismatch",
        );
    }

    #[test]
    fn structural_errors() {
        invalid(&single(&[], &[], vec![]), "missing `end`");
        invalid(&single(&[], &[], vec![Nop]), "missing `end`");
        invalid(&single(&[], &[], vec![End, Nop]), "operators remaining");
        invalid(&single(&[], &[], vec![Else, End]), "else without");
        invalid(
            &single(&[], &[], vec![Block(BlockType::Empty), Else, End, End]),
            "else without",
        );
        invalid(&single(&[], &[], vec![Br(1), End]), "unknown label 1");
        invalid(&single(&[], &[], vec![I32Const(0), BrIf(1), End]), "unknown label 1");
        invalid(&single(&[], &[], vec![Block(BlockType::TypeIdx(7)), End, End]), "unknown type 7");
        invalid(
            &single(&[], &[], vec![I32Const(0), If(BlockType::Empty), Else, Else, End, End]),
            "else without",
        );
    }

    #[test]
    fn if_without_else_requires_identity_signature() {
        invalid(
            &single(
                &[],
                &[I32],
                vec![I32Const(1), If(BlockType::Value(I32)), I32Const(1), End, End],
            ),
            "if without else",
        );
        let mut m = Module::default();
        m.types.push(FuncType::new(&[I32], &[I64]));
        add_func(
            &mut m,
            &[],
            &[I64],
            &[],
            vec![
                I32Const(1),
                I32Const(1),
                If(BlockType::TypeIdx(0)),
                I64ExtendI32U,
                End,
                End,
            ],
        );
        invalid(&m, "if without else");
        // With an else arm, the same signature is fine.
        let mut ok = m;
        ok.bodies[0].ops = vec![
            I32Const(1),
            I32Const(1),
            If(BlockType::TypeIdx(0)),
            I64ExtendI32U,
            Else,
            I64ExtendI32S,
            End,
            End,
        ]
        .into();
        valid(&ok);
    }

    #[test]
    fn memory_alignment_and_presence() {
        valid(&with_memory(
            &[],
            &[],
            vec![
                I32Const(0),
                I64Load(ma(3)),
                Drop,
                I32Const(0),
                I32Load16U(ma(1)),
                Drop,
                I32Const(0),
                I64Const(0),
                I64Store32(ma(2)),
                I32Const(0),
                F64Const(0),
                F64Store(ma(0)),
                End,
            ],
        ));
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), I32Load(ma(3)), Drop, End]),
            "alignment must not be larger than natural",
        );
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), I32Load8S(ma(1)), Drop, End]),
            "alignment",
        );
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), I64Const(0), I64Store16(ma(2)), End]),
            "alignment",
        );
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), I64Load(ma(32)), Drop, End]),
            "alignment",
        );
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), I64Load(ma(u32::MAX)), Drop, End]),
            "alignment",
        );
        invalid(
            &single(&[], &[], vec![I32Const(0), I32Load(ma(2)), Drop, End]),
            "unknown memory 0",
        );
        invalid(&single(&[], &[], vec![MemorySize(0), Drop, End]), "unknown memory 0");
        invalid(
            &single(&[], &[], vec![I32Const(0), I32Const(0), I32Const(0), MemoryFill(0), End]),
            "unknown memory 0",
        );
        invalid(
            &with_memory(
                &[],
                &[],
                vec![
                    I32Const(0),
                    I32Const(0),
                    I32Const(0),
                    MemoryCopy { dst: 0, src: 1 },
                    End,
                ],
            ),
            "unknown memory 1",
        );
        invalid(
            &with_memory(&[], &[], vec![I32Const(0), F32Const(0), I32Store(ma(2)), End]),
            "type mismatch",
        );
    }

    #[test]
    fn data_count_is_required_for_memory_init_and_data_drop() {
        let ops = vec![
            I32Const(0),
            I32Const(0),
            I32Const(0),
            MemoryInit {
                data_idx: 0,
                mem_idx: 0,
            },
            End,
        ];
        let mut m = with_memory(&[], &[], ops);
        m.data.push(passive_data(b"x"));
        invalid(&m, "data count section required");
        m.data_count = Some(1);
        valid(&m);
        m.bodies[0].ops = vec![DataDrop(1), End].into();
        invalid(&m, "unknown data segment 1");
        m.data_count = None;
        m.bodies[0].ops = vec![DataDrop(0), End].into();
        invalid(&m, "data count section required");
        m.data_count = Some(2);
        invalid(&m, "inconsistent lengths");
    }

    #[test]
    fn untyped_select_rejects_references() {
        invalid(
            &single(
                &[],
                &[],
                vec![RefNull(FuncRef), RefNull(FuncRef), I32Const(1), Select, Drop, End],
            ),
            "number operands",
        );
        invalid(
            &single(
                &[],
                &[],
                vec![Unreachable, RefNull(ExternRef), I32Const(1), Select, Drop, End],
            ),
            "number operands",
        );
        invalid(
            &single(&[], &[], vec![I32Const(1), I64Const(1), I32Const(1), Select, Drop, End]),
            "type mismatch",
        );
        valid(&single(
            &[],
            &[F64],
            vec![F64Const(1), F64Const(2), I32Const(1), Select, End],
        ));
        invalid(
            &single(
                &[],
                &[],
                vec![I32Const(1), I32Const(1), I32Const(1), SelectTyped(FuncRef), Drop, End],
            ),
            "type mismatch",
        );
    }

    #[test]
    fn ref_func_requires_declaration() {
        let mut m = Module::default();
        add_func(&mut m, &[], &[FuncRef], &[], vec![RefFunc(0), End]);
        invalid(&m, "undeclared function reference 0");
        m.exports.push(export("self", ExportKind::Func, 0));
        valid(&m);
        m.bodies[0].ops = vec![RefFunc(1), End].into();
        invalid(&m, "unknown function 1");
        invalid(&single(&[], &[], vec![I32Const(0), RefIsNull, Drop, End]), "type mismatch");
        invalid(&single(&[], &[], vec![RefNull(I32), Drop, End]), "malformed reference type");
    }

    #[test]
    fn table_instructions_check_types() {
        let mut m = Module::default();
        m.tables.push(table_type(FuncRef, 1));
        m.tables.push(table_type(ExternRef, 1));
        m.elements.push(elem(FuncRef, ElemMode::Passive, &[]));
        add_func(&mut m, &[], &[], &[], vec![End]);
        let check = |ops: Vec<Op>, needle: &str| {
            let mut bad = m.clone();
            bad.bodies[0].ops = ops.into();
            invalid(&bad, needle);
        };
        check(
            vec![I32Const(0), I32Const(0), I32Const(0), TableCopy { dst: 0, src: 1 }, End],
            "type mismatch",
        );
        check(
            vec![
                I32Const(0),
                I32Const(0),
                I32Const(0),
                TableInit {
                    elem_idx: 0,
                    table_idx: 1,
                },
                End,
            ],
            "type mismatch",
        );
        check(vec![ElemDrop(1), End], "unknown elem segment 1");
        check(vec![TableSize(2), Drop, End], "unknown table 2");
        check(vec![I32Const(0), RefNull(FuncRef), TableSet(1), End], "type mismatch");
        check(vec![RefNull(FuncRef), I32Const(1), TableGrow(1), Drop, End], "type mismatch");
        check(
            vec![I32Const(0), I32Const(0), CallIndirect { type_idx: 0, table_idx: 1 }, End],
            "type mismatch",
        );
        check(
            vec![I32Const(0), CallIndirect { type_idx: 5, table_idx: 0 }, End],
            "unknown type 5",
        );
    }

    // ── Invalid module structure ─────────────────────────────────────────────

    #[test]
    fn constant_expressions_only_read_immutable_imported_globals() {
        let mut m = Module::default();
        m.imports.push(import(ImportKind::Global(GlobalType {
            val_type: I32,
            mutable: true,
        })));
        m.globals.push(global(I32, false, InitExpr::GlobalGet(0)));
        invalid(&m, "constant expression required");

        let mut m = Module::default();
        m.globals.push(global(I32, false, InitExpr::I32Const(0)));
        m.globals.push(global(I32, false, InitExpr::GlobalGet(0)));
        invalid(&m, "constant expression required");

        let mut m = Module::default();
        m.globals.push(global(I32, false, InitExpr::GlobalGet(4)));
        invalid(&m, "unknown global 4");

        let mut m = Module::default();
        m.globals.push(global(FuncRef, false, InitExpr::RefFunc(0)));
        invalid(&m, "unknown function 0");

        let mut m = Module::default();
        m.memories.push(mem_type(1, None));
        m.data.push(DataSegment {
            mode: DataMode::Active {
                mem_idx: 0,
                offset: InitExpr::I64Const(0),
            },
            data: Box::new([]),
        });
        invalid(&m, "offset must be i32");
    }

    #[test]
    fn exports_must_be_unique_and_in_bounds() {
        let mut m = single(&[], &[], vec![End]);
        m.exports.push(export("a", ExportKind::Func, 0));
        m.exports.push(export("b", ExportKind::Func, 0));
        valid(&m);
        m.exports.push(export("a", ExportKind::Func, 0));
        invalid(&m, "duplicate export name \"a\"");

        let mut m = Module::default();
        m.exports.push(export("mem", ExportKind::Memory, 0));
        invalid(&m, "unknown memory 0");
        let mut m = Module::default();
        m.exports.push(export("t", ExportKind::Table, 0));
        invalid(&m, "unknown table 0");
        let mut m = Module::default();
        m.exports.push(export("g", ExportKind::Global, 0));
        invalid(&m, "unknown global 0");
        let mut m = Module::default();
        m.exports.push(export("f", ExportKind::Func, 0));
        invalid(&m, "unknown function 0");
    }

    #[test]
    fn start_function_signature() {
        let mut m = single(&[], &[], vec![End]);
        m.start = Some(0);
        valid(&m);
        m.start = Some(1);
        invalid(&m, "unknown function 1");
        let mut m = single(&[I32], &[], vec![End]);
        m.start = Some(0);
        invalid(&m, "start function");
        let mut m = single(&[], &[I32], vec![I32Const(0), End]);
        m.start = Some(0);
        invalid(&m, "start function");
    }

    #[test]
    fn limits_and_memory_count() {
        let mut m = Module::default();
        m.memories.push(mem_type(2, Some(1)));
        invalid(&m, "size minimum must not be greater than maximum");
        let mut m = Module::default();
        m.memories.push(mem_type(65_537, None));
        invalid(&m, "65536 pages");
        let mut m = Module::default();
        m.memories.push(mem_type(0, Some(65_537)));
        invalid(&m, "65536 pages");
        let mut m = Module::default();
        m.memories.push(mem_type(65_536, Some(65_536)));
        valid(&m);
        m.imports.push(import(ImportKind::Memory(mem_type(1, None))));
        invalid(&m, "multiple memories");
        let mut m = Module::default();
        m.tables.push(TableType {
            elem: FuncRef,
            limits: Limits {
                min: 10,
                max: Some(9),
            },
        });
        invalid(&m, "size minimum");
        let mut m = Module::default();
        m.tables.push(table_type(I32, 1));
        invalid(&m, "malformed reference type");
    }

    #[test]
    fn type_indices_and_body_count() {
        let mut m = Module::default();
        m.funcs.push(0);
        invalid(&m, "unknown type 0");
        let mut m = Module::default();
        m.imports.push(import(ImportKind::Func(3)));
        invalid(&m, "unknown type 3");
        let mut m = single(&[], &[], vec![End]);
        m.bodies.clear();
        invalid(&m, "inconsistent lengths");
    }

    #[test]
    fn element_segments_are_checked() {
        let base = || {
            let mut m = single(&[], &[], vec![End]);
            m.tables.push(table_type(ExternRef, 1));
            m
        };
        let mut m = base();
        m.elements.push(elem(
            FuncRef,
            ElemMode::Active {
                table_idx: 0,
                offset: InitExpr::I32Const(0),
            },
            &[ElemItem::FuncIdx(0)],
        ));
        invalid(&m, "type mismatch");
        let mut m = base();
        m.elements.push(elem(
            ExternRef,
            ElemMode::Active {
                table_idx: 1,
                offset: InitExpr::I32Const(0),
            },
            &[],
        ));
        invalid(&m, "unknown table 1");
        let mut m = base();
        m.elements.push(elem(
            ExternRef,
            ElemMode::Active {
                table_idx: 0,
                offset: InitExpr::F32Const(0),
            },
            &[],
        ));
        invalid(&m, "offset must be i32");
        let mut m = base();
        m.elements.push(elem(ExternRef, ElemMode::Passive, &[ElemItem::FuncIdx(0)]));
        invalid(&m, "type mismatch");
        let mut m = base();
        m.elements.push(elem(
            FuncRef,
            ElemMode::Passive,
            &[ElemItem::Expr(InitExpr::RefNull(ExternRef))],
        ));
        invalid(&m, "type mismatch");
        let mut m = base();
        m.elements.push(elem(FuncRef, ElemMode::Declarative, &[ElemItem::FuncIdx(5)]));
        invalid(&m, "unknown function 5");
        let mut m = base();
        m.elements.push(elem(
            ExternRef,
            ElemMode::Active {
                table_idx: 0,
                offset: InitExpr::I32Const(0),
            },
            &[ElemItem::Expr(InitExpr::RefNull(ExternRef))],
        ));
        valid(&m);
    }
}
