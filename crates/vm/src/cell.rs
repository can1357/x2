//! The `cell` family: one `Value`, `UNBOUND` when empty. Closures hold cells,
//! never pointers into frames.
//!
//! # Python-visible attributes (for the builtins engineers)
//!
//! | Attribute | Behaviour |
//! |---|---|
//! | `cell_contents` | get: the contents, `ValueError: Cell is empty` when empty; set: store; delete: empty it |
//! | `__new__(contents=<empty>)` | `cell()` is empty, `cell(x)` holds `x` |
//! | `__eq__` … `__ge__` | compare contents (empty sorts first), CPython's `cell_richcompare` |
//! | `__repr__` | `<cell at 0x…: int object at 0x…>`, `<cell at 0x…: empty>` |

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;
use objects::{BuiltinType, Gc, HeapObject, InstanceLayout, PyResult, Rt, ValueCell};

/// A closure cell.
#[repr(C)]
pub struct ClosureCell {
    header: GcHeader,
    contents: ValueCell,
}

// SAFETY: `#[repr(C)]` with the header first; zero is a valid (if meaningless) value until
// `new` stores the contents; `trace` reports the contents; fixed size.
unsafe impl HeapObject for ClosureCell {
    const KIND: ObjKind = ObjKind::Cell;

    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.contents.get());
    }
}

impl ClosureCell {
    /// The contents, `UNBOUND` when empty.
    #[inline(always)]
    pub const fn get(&self) -> Value {
        self.contents.get()
    }

    /// True when empty.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.contents.get().is_unbound()
    }
}

/// Stores `value` (`UNBOUND` empties the cell), behind the barrier.
#[inline]
pub fn set(rt: &Rt, cell: Gc<ClosureCell>, value: Value) {
    cell.contents.set(rt, cell, value);
}

/// Stores `value` from outside the bytecode (`cell_contents`, the C API, a frame's locals):
/// also reports the change to the JIT, whose traces may hold an initialized `const`
/// binding's contents as a constant (no bytecode stores into such a cell again).
pub fn set_external(rt: &Rt, cell: Gc<ClosureCell>, value: Value) {
    set(rt, cell, value);
    rt.jit_dep_changed(cell.header_ptr());
}

/// Registers the `Cell` family and the `cell` type's layout.
pub fn init(rt: &mut Rt) {
    rt.register_kind::<ClosureCell>();
    // A cell holds one value: heap images take it as it is.
    rt.admit_image_kind(ObjKind::Cell, 0..0);
    rt.set_builtin_layout(
        BuiltinType::Cell,
        InstanceLayout {
            basic_size: size_of::<ClosureCell>() as u32,
            ..InstanceLayout::family(ObjKind::Cell)
        },
    );
}

/// [`new`] for callers that must not collect (the interpreter's fast handler variants):
/// `None`, having made nothing visible, unless the heap grants the cell without collecting.
#[inline(always)]
pub fn try_new(rt: &mut Rt, contents: Value) -> Option<Gc<ClosureCell>> {
    let ty = rt.ty(BuiltinType::Cell);
    let header = rt
        .heap_mut()
        .try_alloc_granted(ObjKind::Cell, ty.as_ptr().cast(), size_of::<ClosureCell>())?;
    // SAFETY: a fresh, zeroed cell.
    let cell = unsafe { Gc::<ClosureCell>::from_header(header) };
    set(rt, cell, contents);
    Some(cell)
}

/// A new cell holding `contents` (`UNBOUND` for an empty cell).
pub fn new(rt: &mut Rt, contents: Value) -> PyResult<Gc<ClosureCell>> {
    let ty = rt.ty(BuiltinType::Cell);
    let cell = rt.alloc::<ClosureCell>(ty, size_of::<ClosureCell>())?;
    set(rt, cell, contents);
    Ok(cell)
}
