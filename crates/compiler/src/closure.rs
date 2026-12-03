//! Function objects: staging `MAKE_FUNCTION`'s inputs and closure cells.
//!
//! The inputs live in one window of temporaries, described by a `FunctionSpec` constant:
//! the optional inputs in [`FunctionInput`] order, then one cell per free variable of the
//! child code, fetched with `CELL_REF`.
//!
//! ```text
//! let mut function = cx.begin_function();
//! let defaults = cx.function_input(&mut function, FunctionInput::Defaults);
//! … evaluate the defaults tuple into `defaults` …
//! let code = cx.nested_unit(ScopeKey::Function(stmt), |cx| stmt::body(cx, body));
//! let value = cx.finish_function(function, code);
//! ```

use abi::Op;

use crate::code::{CodeUnit, Constant, FunctionInputs, FunctionSpec};
use crate::desc::ExprDesc;
use crate::driver::Compiler;
use crate::emit::InsId;
use crate::operand::Reg;

/// One optional input of `MAKE_FUNCTION`; inputs are added in declaration order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FunctionInput {
    /// Tuple of positional defaults.
    Defaults,
    /// Dict of keyword-only defaults.
    KwDefaults,
    /// The `__annotate__` function.
    Annotate,
    /// The `__type_params__` tuple.
    TypeParams,
}

impl FunctionInput {
    const fn flag(self) -> FunctionInputs {
        match self {
            Self::Defaults => FunctionInputs::DEFAULTS,
            Self::KwDefaults => FunctionInputs::KWDEFAULTS,
            Self::Annotate => FunctionInputs::ANNOTATE,
            Self::TypeParams => FunctionInputs::TYPE_PARAMS,
        }
    }
}

/// A `MAKE_FUNCTION` whose input window is being filled.
#[must_use = "a function must be finished"]
#[derive(Debug)]
pub struct FunctionBuilder {
    base: Reg,
    inputs: FunctionInputs,
}

impl Compiler<'_> {
    /// Starts a function object: its input window begins at the watermark.
    pub fn begin_function(&mut self) -> FunctionBuilder {
        FunctionBuilder {
            base: self.regs().top(),
            inputs: FunctionInputs::empty(),
        }
    }

    /// Reserves the slot of `input`. Evaluate the input into it before reserving the next.
    pub fn function_input(&mut self, function: &mut FunctionBuilder, input: FunctionInput) -> Reg {
        let flag = input.flag();
        assert!(
            flag.bits() > function.inputs.bits(),
            "function inputs come once each, in order"
        );
        assert_eq!(
            self.regs().top(),
            function.base.offset(function.inputs.len()),
            "a temporary is live inside the function input window"
        );
        function.inputs |= flag;
        self.regs().alloc()
    }

    /// Emits the closure cells and `MAKE_FUNCTION` for `code`; the window is released.
    pub fn finish_function(&mut self, function: FunctionBuilder, code: CodeUnit) -> ExprDesc {
        assert_eq!(
            self.regs().top(),
            function.base.offset(function.inputs.len()),
            "a temporary is live inside the function input window"
        );
        let mut cells = 0;
        for name in code.free_vars() {
            let cell = self
                .cell(name)
                .unwrap_or_else(|| panic!("no cell `{name}` to close over"));
            let slot = self.regs().alloc();
            self.emit().ad(Op::CELL_REF, slot, cell);
            cells += 1;
        }
        if !self.is_reachable() {
            // A definition in dead code is compiled for its diagnostics only (CPython keeps no
            // constant for it either).
            self.regs().release_to(function.base);
            return ExprDesc::Reloc(InsId::DEAD);
        }
        let spec = FunctionSpec {
            inputs: function.inputs,
            base: function.base.index(),
            cells,
            env: None,
        };
        let code = self.emit().code(code);
        let spec = self.emit().constant(Constant::Function(spec));
        let ins = self.emit().abc(Op::MAKE_FUNCTION, Reg::PENDING, code, spec);
        self.regs().release_to(function.base);
        ExprDesc::Reloc(ins)
    }
}
