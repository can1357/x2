//! Values of the flag operands (`Role::Flags`) the compiler emits; the runtime decodes the same
//! values. `docs/contracts/codegen.md` Part 1 gives each opcode's semantics.

/// `MAKE_CELL` D: keep the slot's current value (a parameter) as the cell's contents.
///
/// Without it the new cell is empty.
pub const MAKE_CELL_KEEP: u32 = 1;
/// `MAKE_CELL` D: reset a lazy JS loop binding to an unbound raw slot.
pub const MAKE_CELL_LAZY_EMPTY: u32 = 2;
/// `MAKE_CELL` D: copy the prior JS iteration's value into the new raw binding.
pub const MAKE_CELL_LAZY_NEXT: u32 = 3;

/// `RESUME` D at the start of resumable code: the first resumption, which must receive `None`.
pub const RESUME_START: u32 = 0;

/// `YIELD` C: a `yield` expression's own value.
pub const YIELD_VALUE: u32 = 0;
/// `YIELD` C: a value passed through from the delegate in `R[A-1]` (`await`, `yield from`).
pub const YIELD_DELEGATED: u32 = 1;
/// `YIELD` C: the driver of a JS async function or async generator awaits the operand A and
/// delivers its outcome to B in a job.
pub const YIELD_JS_AWAIT: u32 = 2;
/// `YIELD` C: a `for await` step of a JS async function or async generator.
///
/// The driver calls `next()` on the async iterator A (a JS async generator gets a request
/// whose outcome goes straight to the driver), awaits the result and delivers it to B in a
/// job.
pub const YIELD_JS_AWAIT_NEXT: u32 = 3;
/// `YIELD` C: a `for await` step with a one-word jump to ordinary result unpacking after
/// the YIELD. The driver can skip the jump and send a native iterator's raw item to B.
pub const YIELD_JS_AWAIT_NEXT_ITEM: u32 = 4;
/// `YIELD` C: like [`YIELD_JS_AWAIT_NEXT_ITEM`], but entered only by the guarded native
/// zero-argument `next()` call when its Promise is immediately awaited and `.value` read.
pub const YIELD_JS_AWAIT_CALL_ITEM: u32 = 5;

/// `RAISE` C bit: `R[A]` holds the exception (clear for a bare `raise`).
pub const RAISE_EXC: u32 = 1;
/// `RAISE` C bit: `R[B]` holds the cause (`raise … from …`).
pub const RAISE_CAUSE: u32 = 2;
/// `RAISE` C bit: throw a JavaScript value, wrapping only non-exception instances.
pub const RAISE_JS: u32 = 4;

/// The native JS control helper's operation. This is a normal call argument, not an opcode
/// operand; the callee checks its arity and types independently of bytecode verification.
#[derive(Clone, Copy)]
#[repr(i64)]
pub enum JsControlOp {
    /// Get a `for … in` key iterator.
    Enum,
    /// Start an array binding iterator; the second argument is a dense minimum or `-1`.
    BindStart,
    /// Read one element (or `undefined` on exhaustion); the second argument is its index.
    BindNext,
    /// Collect the rest in a new list; the second argument is the first rest index.
    BindRest,
    /// Close a binding iterator that has not been exhausted.
    BindClose,
    /// Close while propagating an existing exception, which takes precedence.
    BindAbort,
    /// Return the ordinal of a matching static case, or `-1`. Keys are sorted
    /// primitive literals. A tuple of ASCII strings can start with an index
    /// header (`bytes` is never a case key): `[selector, low, slots...]`.
    /// Selector 0 extracts string length, 1 the initial code point. At offset
    /// `extracted - low`, zero means miss; `n` selects literal ordinal `n-1`,
    /// which still must match by strict equality.
    Switch,
    /// Advance past an elision without reading the iterator result's `value`.
    BindSkip,
    /// Advance the end of a fresh literal by a run of elided elements.
    ArrayElide = 9,
    /// Append values from the JavaScript iterator, materializing absent positions.
    ArraySpread,
    /// Acquire the live JavaScript iterator passed to the `for … of` step.
    LoopIter,
    /// Call an async iterator's `next()` (`next(R)` when a second argument is given, for
    /// `yield*`); the result is awaited by the caller.
    AsyncNext,
    /// `IteratorComplete` of an awaited async iterator result, which must be an object.
    AsyncDone,
    /// Forward the exception (the second argument) a `yield*` received at its `yield` to the
    /// inner async iterator: `return(v)` for a return signal, else `throw(e)`; the result is
    /// awaited by the caller.
    AsyncAbrupt,
    /// Whether the exception is an async generator's return signal.
    AsyncIsReturn,
    /// Raise the return signal that completes an async generator with the value.
    AsyncReturn,
    /// Builds the frozen cooked and raw arrays belonging to one tagged template site.
    TemplateObject,
    /// Acquires the iterator record for synchronous `yield*`.
    YieldIterator,
    /// Calls the synchronous delegate's cached `next`.
    YieldNext,
    /// Forwards an abrupt completion to the synchronous delegate.
    YieldAbrupt,
    /// Whether array iteration is still the builtin one (`Array.prototype[Symbol.iterator]`
    /// is the original `values`): destructuring a fresh array literal then binds its element
    /// registers directly. The second argument is ignored.
    ArrayIntact,
    /// The running function's `new.target`, at its entry: the target the construct that
    /// entered it offered, else (a class constructor) the class of the receiver in the
    /// second argument, else `undefined` (`docs/contracts/vm.md`).
    NewTarget,
    /// `super[key]` in a method of the class (the first operand), `this` and the key the
    /// second and third (`js_runtime::super_get`).
    SuperGet,
}

impl JsControlOp {
    /// Decode a checked native call argument.
    pub const fn from_i64(op: i64) -> Option<Self> {
        Some(match op {
            0 => Self::Enum,
            1 => Self::BindStart,
            2 => Self::BindNext,
            3 => Self::BindRest,
            4 => Self::BindClose,
            5 => Self::BindAbort,
            6 => Self::Switch,
            7 => Self::BindSkip,
            9 => Self::ArrayElide,
            10 => Self::ArraySpread,
            11 => Self::LoopIter,
            12 => Self::AsyncNext,
            13 => Self::AsyncDone,
            14 => Self::AsyncAbrupt,
            15 => Self::AsyncIsReturn,
            16 => Self::AsyncReturn,
            17 => Self::TemplateObject,
            18 => Self::YieldIterator,
            19 => Self::YieldNext,
            20 => Self::YieldAbrupt,
            21 => Self::ArrayIntact,
            22 => Self::NewTarget,
            23 => Self::SuperGet,
            _ => return None,
        })
    }
}

/// Operation of an `Intrinsic::JsPrivate` selector, its first call argument
/// ([`JsPrivateOp::selector`]). Each operation but [`JsPrivateOp::Environment`] names a
/// private element by its environment (the call's third argument) and the element's slot
/// in that environment's per-receiver records (the selector's upper bits).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i64)]
pub enum JsPrivateOp {
    /// Creates the private environment of one placement (instance or static) of one class
    /// evaluation, from the tuple of its `#name`s in slot order.
    Environment,
    /// Gets a branded field or method.
    GetData,
    /// Assigns a branded field.
    SetField,
    /// Tests for this brand on the receiver alone.
    Has,
    /// Defines a writable branded field on the receiver.
    Field,
    /// Defines a read-only branded method on the receiver.
    Method,
    /// Defines a getter, preserving the matching setter if already installed.
    Getter,
    /// Defines a setter, preserving the matching getter if already installed.
    Setter,
    /// Calls the getter of a branded accessor.
    GetAccessor,
    /// Rejects assignment to a branded method.
    SetMethod,
    /// Calls the setter of a branded accessor.
    SetAccessor,
    /// Gives the instance private environment (the brand, argument 2) fields of its own in
    /// the instances of the class just created (argument 1), before any instance exists.
    Bind,
}

impl JsPrivateOp {
    /// Selector bits below the element slot.
    const SLOT_SHIFT: u32 = 4;

    /// The selector of this operation on the element at `slot`.
    #[inline]
    pub const fn selector(self, slot: u32) -> i64 {
        self as i64 | (slot as i64) << Self::SLOT_SHIFT
    }

    /// Decodes a selector issued by the compiler into its operation and element slot.
    #[inline]
    pub const fn decode(selector: i64) -> Option<(Self, usize)> {
        if selector < 0 {
            return None;
        }
        let op = match selector & ((1 << Self::SLOT_SHIFT) - 1) {
            0 => Self::Environment,
            1 => Self::GetData,
            2 => Self::SetField,
            3 => Self::Has,
            4 => Self::Field,
            5 => Self::Method,
            6 => Self::Getter,
            7 => Self::Setter,
            8 => Self::GetAccessor,
            9 => Self::SetMethod,
            10 => Self::SetAccessor,
            11 => Self::Bind,
            _ => return None,
        };
        Some((op, (selector >> Self::SLOT_SHIFT) as usize))
    }
}

/// `ASSERT_FAIL` D: no message; `A` is ignored.
pub const ASSERT_NO_MESSAGE: u32 = 1;

/// Conversion in `FORMAT_VALUE` X bits 0–1 and `BUILD_INTERPOLATION` C: none.
pub const CONVERSION_NONE: u32 = 0;
/// Conversion `!s`.
pub const CONVERSION_STR: u32 = 1;
/// Conversion `!r`.
pub const CONVERSION_REPR: u32 = 2;
/// Conversion `!a`.
pub const CONVERSION_ASCII: u32 = 3;
/// `FORMAT_VALUE` X bit 2: `R[C]` holds a format spec (else `C == B` and is ignored).
pub const FORMAT_HAS_SPEC: u32 = 4;

/// `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` X: `super()`, staged as `super`, `__class__`, the
/// first argument (a generic fallback calls `super` with no arguments).
pub const SUPER_ZERO_ARGS: u32 = 0;
/// `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` X: `super(C, obj)`, staged as `super`, `C`, `obj`.
pub const SUPER_TWO_ARGS: u32 = 1;
/// `LOAD_SUPER_ATTR`/`LOAD_SUPER_METHOD` X bit 1: JavaScript's `super.name` in a method of
/// the class `R[B+1]` (`js_runtime::super_get`).
///
/// A `[[Get]]` from the home object's `[[Prototype]]` with the object as receiver, the value
/// unbound; the method form passes the object to a callee that takes `this`.
pub const SUPER_JS: u32 = 2;

/// `IMPORT_NAME` C bits 0–1: an import the PEP 810 global mode (`-X lazy_imports`,
/// `sys.set_lazy_imports`, `__lazy_modules__`, the filter) may make lazy.
pub const IMPORT_PLAIN: u32 = 0;
/// `IMPORT_NAME` C bits 0–1: a `lazy import` or `lazy from … import` statement.
pub const IMPORT_LAZY: u32 = 1;
/// `IMPORT_NAME` C bits 0–1: always eager (inside a function or class body, a `try` body,
/// an `except` clause or an exceptional `finally` path, or `from … import *`).
pub const IMPORT_EAGER: u32 = 2;
/// Mask of the import mode in `IMPORT_NAME` C.
pub const IMPORT_MODE_MASK: u32 = 3;
/// Shift of the relative-import level in `IMPORT_NAME` C (`C = level << 2 | mode`).
pub const IMPORT_LEVEL_SHIFT: u32 = 2;

/// `JS_BINOP`/`JS_BINOP_K` X: `+`.
pub const JS_OP_ADD: u32 = 0;
/// `JS_BINOP`/`JS_BINOP_K` X: `-`.
pub const JS_OP_SUB: u32 = 1;
/// `JS_BINOP`/`JS_BINOP_K` X: `*`.
pub const JS_OP_MUL: u32 = 2;
/// `JS_BINOP`/`JS_BINOP_K` X: `/`.
pub const JS_OP_DIV: u32 = 3;
/// `JS_BINOP`/`JS_BINOP_K` X: `%`.
pub const JS_OP_MOD: u32 = 4;
/// `JS_BINOP`/`JS_BINOP_K` X: `**`.
pub const JS_OP_POW: u32 = 5;
/// `JS_BINOP`/`JS_BINOP_K` X: `&`.
pub const JS_OP_BITAND: u32 = 6;
/// `JS_BINOP`/`JS_BINOP_K` X: `|`.
pub const JS_OP_BITOR: u32 = 7;
/// `JS_BINOP`/`JS_BINOP_K` X: `^`.
pub const JS_OP_BITXOR: u32 = 8;
/// `JS_BINOP`/`JS_BINOP_K` X: `<<`.
pub const JS_OP_SHL: u32 = 9;
/// `JS_BINOP`/`JS_BINOP_K` X: `>>`.
pub const JS_OP_SHR: u32 = 10;
/// `JS_BINOP`/`JS_BINOP_K` X: `>>>`.
pub const JS_OP_USHR: u32 = 11;
/// `JS_BINOP`/`JS_BINOP_K` X: `===`.
pub const JS_OP_SEQ: u32 = 12;
/// `JS_BINOP`/`JS_BINOP_K` X: `!==`.
pub const JS_OP_SNE: u32 = 13;
/// `JS_BINOP`/`JS_BINOP_K` X: `==`.
pub const JS_OP_AEQ: u32 = 14;
/// `JS_BINOP`/`JS_BINOP_K` X: `!=`.
pub const JS_OP_ANE: u32 = 15;
/// `JS_BINOP`/`JS_BINOP_K` X: `<`.
pub const JS_OP_LT: u32 = 16;
/// `JS_BINOP`/`JS_BINOP_K` X: `<=`.
pub const JS_OP_LE: u32 = 17;
/// `JS_BINOP`/`JS_BINOP_K` X: `>`.
pub const JS_OP_GT: u32 = 18;
/// `JS_BINOP`/`JS_BINOP_K` X: `>=`.
pub const JS_OP_GE: u32 = 19;
/// `JS_BINOP`/`JS_BINOP_K` X: `in`.
pub const JS_OP_IN: u32 = 20;
/// `JS_BINOP`/`JS_BINOP_K` X: `instanceof`.
pub const JS_OP_INSTANCEOF: u32 = 21;
/// Largest valid `JS_BINOP`/`JS_BINOP_K` operator id.
pub const JS_OP_MAX: u32 = 21;

/// Whether `JS_BINOP` operator `op` has a non-coercing number leaf, and so a binary site
/// ([`crate::StepSites`]).
pub const fn js_numeric_operator(op: u32) -> bool {
    matches!(op, JS_OP_ADD..=JS_OP_MOD | JS_OP_BITAND..=JS_OP_GE)
}

/// `JS_BINOP_K` X bit 5: `K[C]` is the left operand, rather than the right.
pub const JS_BINOP_K_LEFT: u32 = 1 << 5;
/// Register-only `JS_BINOP` X: prepare a computed literal property key `R[C]` before its value.
pub const JS_OP_PREPARE_KEY: u32 = 22;

/// `JS_UNARY` C: unary `+` (`ToNumber`).
pub const JS_UNARY_POS: u32 = 0;
/// `JS_UNARY` C: unary `-`.
pub const JS_UNARY_NEG: u32 = 1;
/// `JS_UNARY` C: `~`.
pub const JS_UNARY_BITNOT: u32 = 2;
/// `JS_UNARY` C: `!`.
pub const JS_UNARY_NOT: u32 = 3;
/// `JS_UNARY` C: `ToBoolean` (`!!`).
pub const JS_UNARY_BOOL: u32 = 4;
/// `JS_UNARY` C: `typeof`.
pub const JS_UNARY_TYPEOF: u32 = 5;
/// `JS_UNARY` C: `ToString` (template literal parts).
pub const JS_UNARY_TOSTRING: u32 = 6;
/// `JS_UNARY` C: `ToNumeric`, including BigInt.
pub const JS_UNARY_TONUMERIC: u32 = 7;
/// `JS_UNARY` C: `ToNumeric` followed by an increment of the same numeric type.
pub const JS_UNARY_INC: u32 = 8;
/// `JS_UNARY` C: `ToNumeric` followed by a decrement of the same numeric type.
pub const JS_UNARY_DEC: u32 = 9;
/// Binds the ordinary `this` of a non-strict function in place (`A == B`).
pub const JS_UNARY_SLOPPY_THIS: u32 = 10;
/// Largest valid `JS_UNARY` C.
pub const JS_UNARY_MAX: u32 = JS_UNARY_SLOPPY_THIS;

/// `JS_BR_TRUTHY` B: jump when `R[A]` is falsy.
pub const JS_BR_IF_FALSE: u32 = 0;
/// `JS_BR_TRUTHY` B: jump when `R[A]` is truthy.
pub const JS_BR_IF_TRUE: u32 = 1;

/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `===`.
pub const JS_BR_CMP_SEQ: u32 = 0;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `!==`.
pub const JS_BR_CMP_SNE: u32 = 1;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `==`.
pub const JS_BR_CMP_AEQ: u32 = 2;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `!=`.
pub const JS_BR_CMP_ANE: u32 = 3;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `<`.
pub const JS_BR_CMP_LT: u32 = 4;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `<=`.
pub const JS_BR_CMP_LE: u32 = 5;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `>`.
pub const JS_BR_CMP_GT: u32 = 6;
/// `JS_BR_CMP` comparison id (C bits 1–3, `C = id << 1 | sense`): `>=`.
pub const JS_BR_CMP_GE: u32 = 7;
/// `JS_BR_CMP` C bit 0: set to jump when the comparison holds, clear to jump when it fails.
pub const JS_BR_CMP_SENSE_BIT: u32 = 1;
/// Mask of the comparison id and sense in `JS_BR_CMP` C.
pub const JS_BR_CMP_MAX: u32 = 15;
pub use abi::JS_BR_CMP_CONST;
/// `JS_BR_CMP` C bit 5: if B is a constant, it is on the left.
pub const JS_BR_CMP_CONST_LEFT: u32 = 1 << 5;
