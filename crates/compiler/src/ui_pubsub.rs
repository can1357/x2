//! Opt-in Svelte-style UI pub/sub bytecode emission (`Options::ui_pubsub`).
//!
//! When [`crate::Options::ui_pubsub`] is `true`, reactive mutations emit a fast JIT-friendly
//! bitmask precheck against [`PUB_MASK_NAME`] (`__sui_mask__`) guarding a direct call to
//! [`PUB_HELPER_NAME`] (`__sui_pub__(var_name_or_none, target_obj)`) on the same source line:
//! - Module/global variable writes (`x = v`, `x += v`, `x: T = v`) check
//!   `pub_var_mask("x") | PUB_OBJ_BIT` and call `__sui_pub__("x", x)`.
//! - Module/global variable deletes (`del x`) check `pub_var_mask("x")` and call
//!   `__sui_pub__("x", None)` without reading `x`.
//! - Attribute/subscript mutations (`x.y = v`, `x.y += v`, `del x.y`, `x[k] = v`, `x[k] += v`,
//!   `del x[k]`, `a.b[i].c = v`) and mutating container method calls (`items.append(v)`,
//!   `state.items.pop()`, `d.update(...)`, etc.) resolve the root identifier `x`:
//!   - If `x` is a module/global variable, check `pub_var_mask("x") | PUB_OBJ_BIT` and call
//!     `__sui_pub__("x", x)`.
//!   - If `x` is a local, parameter, or cell variable, check `PUB_OBJ_BIT` and call
//!     `__sui_pub__(None, x)`.
//!
//! When `Options::ui_pubsub` is `false` (the default), none of these helpers run and non-UI code
//! compiles to identical bytecode with zero overhead.

use abi::{BranchSense, Op};
use frontend::ast::{Ast, Expr, ExprId, Name, Operator, PyStr};

use crate::code::{BranchHint, Constant, Int};
use crate::desc::ExprDesc;
use crate::driver::{Compiler, UnitKind};
use crate::names::Access;
use crate::operand::Reg;

/// Global helper looked up via `LOAD_GLOBAL` in instrumented UI code units.
pub const PUB_HELPER_NAME: &str = "__sui_pub__";

/// Global active-subscription bitmask looked up via `LOAD_GLOBAL` before calling `__sui_pub__`.
///
/// Low bits `0..PUB_VAR_BITS` record active component variable hash buckets and [`PUB_OBJ_BIT`]
/// records whether any `Topic::Obj` subscriber is registered.
pub const PUB_MASK_NAME: &str = "__sui_mask__";

/// Number of variable hash buckets packed into [`PUB_MASK_NAME`].
///
/// Uses 45 bits (`0..45`) plus [`PUB_OBJ_BIT`] at bit 45 so every possible mask stays within
/// x2's unboxed 47-bit signed immediate integer (`0..=abi::Value::INT_MAX`), allowing the JIT
/// to fold the precheck to an unboxed `AND` + branch with zero `BigInt` boxing.
pub const PUB_VAR_BITS: u32 = 45;

/// Bit in [`PUB_MASK_NAME`] indicating at least one active `Topic::Obj` subscriber.
///
/// Placed at bit 45 so `((1 << PUB_VAR_BITS) - 1) | PUB_OBJ_BIT == abi::Value::INT_MAX`.
pub const PUB_OBJ_BIT: i64 = 1i64 << PUB_VAR_BITS;

const _: () = {
    assert!(PUB_OBJ_BIT <= abi::Value::INT_MAX);
    assert!((((1i64 << PUB_VAR_BITS) - 1) | PUB_OBJ_BIT) == abi::Value::INT_MAX);
};

/// Deterministic FNV-1a hash mapping a variable name to a single bit in `0..PUB_VAR_BITS`.
#[must_use]
pub const fn pub_var_mask(name: &str) -> i64 {
    let bytes = name.as_bytes();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    1i64 << ((hash % (PUB_VAR_BITS as u64)) as u32)
}

/// Python container method names whose invocation mutates their receiver in place.
const MUTATING_METHODS: &[&str] = &[
    "append",
    "appendleft",
    "extend",
    "extendleft",
    "insert",
    "pop",
    "popleft",
    "popitem",
    "remove",
    "clear",
    "sort",
    "reverse",
    "rotate",
    "add",
    "discard",
    "update",
    "setdefault",
    "difference_update",
    "intersection_update",
    "symmetric_difference_update",
];

/// Whether `method` is a standard Python in-place mutating container method.
pub(crate) fn is_mutating_method(method: &str) -> bool {
    MUTATING_METHODS.contains(&method)
}

/// Walks attribute and subscript chains (`a.b[i].c`) back to their root identifier `a`.
fn root_name(ast: &Ast, mut expr: ExprId) -> Option<Name> {
    loop {
        match ast[expr] {
            Expr::Name { id, .. } => return Some(id),
            Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => expr = value,
            _ => return None,
        }
    }
}

impl Compiler<'_> {
    /// Whether `access` refers to a module/global binding in the current unit.
    fn is_module_global(&self, access: Access) -> bool {
        matches!(access, Access::Global)
            || (matches!(access, Access::Name) && self.unit().kind == UnitKind::Module)
    }

    /// Emits a mask-guarded `__sui_pub__("name", name)` after writing a module/global variable.
    /// Does nothing for local, parameter, cell, or class-body bindings.
    pub(crate) fn emit_ui_pub_name_write(&mut self, name: Name) {
        let resolved = self.resolve(name);
        if !self.is_module_global(resolved.access) {
            return;
        }
        let text = resolved.text.into_owned();
        self.emit_ui_pub_call(Some(&text), Some(name));
    }

    /// Emits a mask-guarded `__sui_pub__("name", None)` after deleting a module/global variable
    /// (`del x`), passing `None` as the second argument so no `NameError` is raised.
    pub(crate) fn emit_ui_pub_name_delete(&mut self, name: Name) {
        let resolved = self.resolve(name);
        if !self.is_module_global(resolved.access) {
            return;
        }
        let text = resolved.text.into_owned();
        self.emit_ui_pub_call(Some(&text), None);
    }

    /// Emits a mask-guarded `__sui_pub__(name_or_none, root)` after mutating an attribute,
    /// subscript, or mutating method receiver (`x.y = z`, `x[k] = z`, `del x[k]`,
    /// `a.b[i].c = z`, `items.append(v)`).
    pub(crate) fn emit_ui_pub_expr_mutation(&mut self, receiver: ExprId) {
        let Some(root) = root_name(self.ast, receiver) else {
            return;
        };
        let resolved = self.resolve(root);
        let name = self
            .is_module_global(resolved.access)
            .then(|| resolved.text.into_owned());
        self.emit_ui_pub_call(name.as_deref(), Some(root));
    }

    /// Emits the fast `__sui_mask__ & mask` precheck followed by
    /// `LOAD_GLOBAL __sui_pub__; CALL (var_name_or_none, target_or_none)` on the current source
    /// location, leaving the register watermark unchanged.
    fn emit_ui_pub_call(&mut self, var_name: Option<&str>, target: Option<Name>) {
        let mask_val = match (var_name, target) {
            (Some(name), Some(_)) => pub_var_mask(name) | PUB_OBJ_BIT,
            (Some(name), None) => pub_var_mask(name),
            (None, Some(_)) => PUB_OBJ_BIT,
            (None, None) => return,
        };

        // Fast JIT-friendly precheck: skip the native callout when `__sui_mask__ & mask == 0`.
        let mask_site = self.emit().global_site(PUB_MASK_NAME);
        let active = ExprDesc::Reloc(self.emit().ad(Op::LOAD_GLOBAL, Reg::PENDING, mask_site));
        let active = self.pin(active);
        let mask_const = self.int(Int::Small(mask_val));
        let masked = self.binary(Operator::BitAnd, active, mask_const);
        let skip = self.label();
        self.branch_truth_hint(masked, BranchSense::IfFalse, skip, BranchHint::Likely);

        let mut call = self.open_call();
        let site = self.emit().global_site(PUB_HELPER_NAME);
        self.emit().ad(Op::LOAD_GLOBAL, call.callee(), site);

        let arg0 = self.call_arg(&mut call);
        match var_name {
            Some(name) => {
                let s = self.constant(Constant::str(PyStr::new(name)));
                self.materialize_reg(s, arg0);
            }
            None => self.materialize_reg(ExprDesc::None, arg0),
        }

        let arg1 = self.call_arg(&mut call);
        match target {
            Some(id) => {
                let val = self.load_name(id);
                self.materialize_reg(val, arg1);
            }
            None => self.materialize_reg(ExprDesc::None, arg1),
        }

        let result = self.finish_call(call, &[]);
        self.discard(result);

        self.bind(skip);
    }
}
