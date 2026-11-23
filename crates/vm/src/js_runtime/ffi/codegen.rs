//! C source for the code `bun:ffi` compiles with TinyCC (ADR 0184):
//!
//! - per symbol, a typed entry `uint64_t x2_ffi_entry_N(void *th, uint64_t a0, …)` over
//!   x2's boxed `Value` words (the symbol's `NativeSig` entry when it is not ABI-direct)
//!   and `uint64_t x2_ffi_argv_N(void *th, const uint64_t *argv, uint64_t argc)` for the
//!   boxed body, which pads missing arguments with `undefined`. The common conversions
//!   (immediate ints, floats, booleans, `null`) are inline; the rest call the runtime's
//!   `x2_ffi_to_slot`/`x2_ffi_box` (`convert.rs`), which may allocate, throw or run
//!   JavaScript. A pending exception after the C call (a `JSCallback` threw) makes the
//!   entry return `Value::ERR`;
//! - per `JSCallback`, a C function with the declared signature that stores its arguments
//!   in 64-bit slots, calls `x2_ffi_callback_dispatch(record, slots)` and returns the
//!   slot the callback's result was converted into.
//!
//! [`header`] describes x2's NaN-boxed value encoding (`abi::Value`) to that C code.

use std::fmt::Write as _;

use abi::Value;

use super::types::{FfiType, Signature};

/// The preamble every generated unit starts with: fixed-width types, x2's `Value`
/// encoding, and the runtime entry points.
pub(super) fn header() -> String {
    let int_bits = Value::int(0).expect("zero is an immediate int").to_bits();
    format!(
        r"/* x2 bun:ffi: generated wrapper code (TinyCC). */
typedef signed char int8_t;
typedef unsigned char uint8_t;
typedef short int16_t;
typedef unsigned short uint16_t;
typedef int int32_t;
typedef unsigned int uint32_t;
typedef long long int64_t;
typedef unsigned long long uint64_t;
typedef unsigned long uintptr_t;
typedef _Bool bool;

/* abi::Value: a float below X2_TAGGED_MIN, else NAN_BASE | kind << 47 | payload. */
#define X2_TAGGED_MIN 0x{tagged:016x}ULL
#define X2_INT_BITS 0x{int_bits:016x}ULL
#define X2_PAYLOAD_MASK 0x{payload:016x}ULL
#define X2_INT_MIN ({int_min}LL)
#define X2_INT_MAX {int_max}LL
#define X2_CANON_NAN 0x{nan:016x}ULL
#define X2_NULL 0x{none:016x}ULL
#define X2_UNDEFINED 0x{undefined:016x}ULL
#define X2_TRUE 0x{true_:016x}ULL
#define X2_FALSE 0x{false_:016x}ULL
#define X2_ERR 0x{err:016x}ULL
#define X2_MAX_SAFE_INTEGER 9007199254740991LL
/* Byte offset of the pending exception in abi::Thread (Value::NONE when none). */
#define X2_THREAD_EXC {exc}

void x2_ffi_to_slot(void *th, uint32_t type, uint64_t value, uint64_t *slot, void **arena, bool *threw);
void x2_ffi_arena_settle(void *arena);
uint64_t x2_ffi_cc_to_slot(void *th, uint32_t type, uint64_t value, bool *threw);
uint64_t x2_ffi_box(void *th, uint32_t type, uint64_t slot);
void x2_ffi_arena_free(void *arena);
void x2_ffi_callback_dispatch(void *record, uint64_t *slots);
void *x2_ffi_napi_env(void *th);
void *x2_ffi_napi_open(void *env);
void x2_ffi_napi_close(void *env, void *scope);
bool x2_ffi_napi_throw(void *th, void *env);
uint64_t x2_ffi_to_napi(void *env, uint64_t value);
uint64_t x2_ffi_from_napi(void *env, void *handle);

static inline bool x2_is_int(uint64_t v) {{ return (v & ~X2_PAYLOAD_MASK) == X2_INT_BITS; }}
static inline int64_t x2_int(uint64_t v) {{ return ((int64_t)(v << 17)) >> 17; }}
static inline bool x2_is_float(uint64_t v) {{ return v < X2_TAGGED_MIN; }}
static inline double x2_bits_f64(uint64_t v) {{ union {{ uint64_t u; double d; }} x; x.u = v; return x.d; }}
static inline uint64_t x2_f64_bits(double d) {{ union {{ uint64_t u; double d; }} x; x.d = d; return x.u; }}
static inline float x2_bits_f32(uint32_t v) {{ union {{ uint32_t u; float f; }} x; x.u = v; return x.f; }}
static inline uint32_t x2_f32_bits(float f) {{ union {{ uint32_t u; float f; }} x; x.f = f; return x.u; }}
static inline bool x2_in_i64(double d) {{ return d > -9.2e18 && d < 9.2e18; }}
static inline uint64_t x2_box_int(int64_t i) {{ return X2_INT_BITS | ((uint64_t)i & X2_PAYLOAD_MASK); }}
static inline uint64_t x2_box_f64(double d) {{
  uint64_t bits = x2_f64_bits(d);
  if (d != d) return X2_CANON_NAN | (bits & 0x8000000000000000ULL);
  return bits;
}}
static inline uint64_t x2_number(int64_t i) {{
  if (i >= X2_INT_MIN && i <= X2_INT_MAX) return x2_box_int(i);
  return x2_box_f64((double)i);
}}
/* arm64's fcvtzu: NaN and negatives give 0, values past 2^64 saturate. */
static inline uint64_t x2_f64_to_u64(double d) {{
  if (!(d > 0)) return 0;
  if (d >= 18446744073709551616.0) return 0xFFFFFFFFFFFFFFFFULL;
  if (d < 9223372036854775808.0) return (uint64_t)(int64_t)d;
  return (uint64_t)(int64_t)(d - 9223372036854775808.0) + 0x8000000000000000ULL;
}}
static inline double x2_u64_to_f64(uint64_t u) {{
  if ((int64_t)u >= 0) return (double)(int64_t)u;
  return (double)(int64_t)(u >> 1) * 2.0;
}}
static inline bool x2_fits_i32(int64_t i) {{ return i >= -2147483648LL && i <= 2147483647LL; }}
/* The low 32 bits of the value as JavaScriptCore encodes it, which Bun's cc() wrappers
   pass for 32-bit-or-narrower integers: an int32 itself, a double's bits plus 2^49,
   undefined 10, null 2, true 7, false 6; an object's address has no equivalent here (0). */
static inline uint32_t x2_jsc_low_bits(uint64_t v) {{
  double d;
  if (x2_is_int(v)) {{
    if (x2_fits_i32(x2_int(v))) return (uint32_t)x2_int(v);
    d = (double)x2_int(v);
  }} else if (x2_is_float(v)) {{
    d = x2_bits_f64(v);
    if (d == d && d >= -2147483648.0 && d <= 2147483647.0 && d == (double)(int32_t)d && !(d == 0 && x2_f64_bits(d) != 0))
      return (uint32_t)(int32_t)d;
  }} else if (v == X2_UNDEFINED) return 10;
  else if (v == X2_NULL) return 2;
  else if (v == X2_TRUE) return 7;
  else if (v == X2_FALSE) return 6;
  else return 0;
  if (d != d) return 0;
  return (uint32_t)x2_f64_bits(d);
}}
static inline bool x2_pending(void *th) {{ return *(uint64_t *)((char *)th + X2_THREAD_EXC) != X2_NULL; }}
",
        tagged = Value::TAGGED_MIN,
        payload = Value::PAYLOAD_MASK,
        int_min = Value::INT_MIN,
        int_max = Value::INT_MAX,
        nan = Value::CANON_NAN,
        none = Value::NONE.to_bits(),
        undefined = Value::UNDEFINED.to_bits(),
        true_ = Value::TRUE.to_bits(),
        false_ = Value::FALSE.to_bits(),
        err = Value::ERR.to_bits(),
        exc = core::mem::offset_of!(abi::Thread, exc),
    )
}

/// Which conversions a wrapper makes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Flavor {
    /// `dlopen`, `linkSymbols`, `CFunction`: Bun's engine conversions (`convert.rs`).
    Engine,
    /// `cc()`: the conversions of Bun's generated C (`FFI.h`): numbers only for integers
    /// and floats (anything else is 0 or NaN), `true` alone is true, pointers from
    /// numbers, views, BigInts and own data `ptr` properties, no JavaScript strings, and
    /// pointer results as numbers.
    Compiled,
}

/// What a generated wrapper calls.
#[derive(Clone, Copy)]
pub(super) enum Target<'a> {
    /// The function at this address (compiled code).
    Address(usize),
    /// A function of this name, declared in the unit (`viewSource`).
    Named(&'a str),
}

/// The C type an argument or result of `ty` has in generated code. `char` is spelled
/// `int8_t`: `bun:ffi` reads it as signed on every platform.
const fn c_type(ty: FfiType) -> &'static str {
    match ty {
        FfiType::Char => "int8_t",
        FfiType::NapiEnv => "void*",
        FfiType::NapiValue => "uint64_t",
        _ => ty.c_type(),
    }
}

/// The parameter list of a C declaration of `args`.
fn parameter_types(args: &[FfiType]) -> String {
    if args.is_empty() {
        return "void".to_owned();
    }
    args.iter().map(|&ty| c_type(ty)).collect::<Vec<_>>().join(", ")
}

/// Where an argument of a call by the platform's C convention lives, when some of them are
/// passed on the stack under Apple's arm64 convention, which TinyCC does not implement:
/// arguments past the eight general and eight floating-point registers are packed at their
/// natural size and alignment, where TinyCC gives each its own 8-byte slot. Generated code
/// then passes (or receives) the stack area itself as 8-byte words after filling the unused
/// general registers with dummies, which TinyCC lays out exactly as Apple's convention.
struct StackLayout {
    /// `Some(offset)` for each argument passed on the stack.
    offsets: Vec<Option<usize>>,
    /// General registers the register arguments use.
    general: usize,
    /// 8-byte words of the stack area.
    words: usize,
}

/// The size of `ty` as a C argument.
const fn argument_size(ty: FfiType) -> usize {
    match ty {
        FfiType::Char | FfiType::I8 | FfiType::U8 | FfiType::Bool => 1,
        FfiType::I16 | FfiType::U16 => 2,
        FfiType::I32 | FfiType::U32 | FfiType::F32 => 4,
        _ => 8,
    }
}

/// The Apple arm64 stack layout of `args`, `None` when every argument is in a register or
/// the platform is another one (whose conventions TinyCC follows).
fn apple_stack_layout(args: &[FfiType]) -> Option<StackLayout> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return None;
    }
    let (mut general, mut float, mut stack) = (0, 0, 0_usize);
    let mut offsets = Vec::with_capacity(args.len());
    for &ty in args {
        let in_register = if matches!(ty, FfiType::F32 | FfiType::F64) {
            float += 1;
            float <= 8
        } else {
            general += 1;
            general <= 8
        };
        if in_register {
            offsets.push(None);
        } else {
            let size = argument_size(ty);
            stack = stack.next_multiple_of(size);
            offsets.push(Some(stack));
            stack += size;
        }
    }
    (stack > 0).then(|| StackLayout {
        general: offsets.iter().zip(args).filter(|(offset, ty)| offset.is_none() && !matches!(ty, FfiType::F32 | FfiType::F64)).count(),
        words: stack.div_ceil(8),
        offsets,
    })
}

/// The C type an argument is stored as in a packed stack area.
const fn stack_type(ty: FfiType) -> &'static str {
    match ty {
        FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer | FfiType::NapiEnv => "uint64_t",
        _ => c_type(ty),
    }
}

/// The parameter list of a call whose stack arguments are passed as packed words: the
/// register arguments, dummies for the unused general registers, then the words.
fn packed_parameters(args: &[FfiType], layout: &StackLayout) -> String {
    let mut params: Vec<&str> = args
        .iter()
        .zip(&layout.offsets)
        .filter(|(_, offset)| offset.is_none())
        .map(|(&ty, _)| c_type(ty))
        .collect();
    params.extend(core::iter::repeat_n("uint64_t", 8 - layout.general + layout.words));
    params.join(", ")
}

/// Appends the typed entry and the argv entry of function `index`.
pub(super) fn function_wrapper(out: &mut String, index: usize, signature: &Signature, target: Target<'_>, flavor: Flavor) {
    let args = &signature.args;
    let returns = signature.returns;
    let napi = signature.needs_handle_scope();
    // `viewSource` shows one symbol's wrapper under Bun's entry name.
    let (entry, argv, boxer) = match target {
        Target::Address(_) => (
            format!("x2_ffi_entry_{index}"),
            format!("x2_ffi_argv_{index}"),
            format!("x2_ffi_box_{index}"),
        ),
        Target::Named(_) => ("JSFunctionCall".to_owned(), "JSFunctionCallArgv".to_owned(), "JSFunctionCallBox".to_owned()),
    };
    // Code a system compiler built follows Apple's convention; `cc()` code is TinyCC's own.
    let layout = match (target, flavor) {
        (Target::Address(_), Flavor::Engine) => apple_stack_layout(args),
        _ => None,
    };
    let callee = match target {
        Target::Address(address) => {
            let params = match &layout {
                Some(layout) => packed_parameters(args, layout),
                None => parameter_types(args),
            };
            format!("(({ret} (*)({params}))0x{address:x}ULL)", ret = c_type(returns))
        }
        Target::Named(name) => {
            let _ = writeln!(out, "{} {name}({});", c_type(returns), parameter_types(args));
            name.to_owned()
        }
    };

    // The result's boxing, as its own function so every exit path can share it.
    let _ = write!(out, "\nstatic uint64_t {boxer}(void *th, void *env");
    if returns != FfiType::Void {
        let _ = write!(out, ", {} r", c_type(returns));
    }
    out.push_str(") {\n  (void)th; (void)env;\n");
    box_result(out, returns, flavor);
    out.push_str("}\n");

    let _ = write!(out, "\nuint64_t {entry}(void *th");
    for i in 0..args.len() {
        let _ = write!(out, ", uint64_t a{i}");
    }
    out.push_str(") {\n  void *arena = 0;\n  bool threw = 0;\n  void *env = 0;\n");
    // Conversions that can throw run before the Node-API handle scope opens.
    for (i, &ty) in args.iter().enumerate() {
        if !matches!(ty, FfiType::NapiEnv | FfiType::NapiValue) {
            match flavor {
                Flavor::Engine => convert_argument(out, i, ty),
                Flavor::Compiled => convert_compiled(out, i, ty),
            }
        }
    }
    // An engine conversion can run JavaScript that detaches or resizes a view an earlier
    // argument came from; those slots are read again once all are converted. (A `cc()`
    // wrapper reads views and own data properties only, and keeps no arena.)
    if flavor == Flavor::Engine {
        out.push_str("  if (arena) x2_ffi_arena_settle(arena);\n");
    }
    if napi {
        out.push_str("  env = x2_ffi_napi_env(th);\n  void *scope = x2_ffi_napi_open(env);\n");
        for (i, &ty) in args.iter().enumerate() {
            if ty == FfiType::NapiValue {
                let _ = writeln!(out, "  uint64_t s{i} = x2_ffi_to_napi(env, a{i});");
            }
        }
    }
    if let Some(layout) = &layout {
        let _ = writeln!(out, "  uint64_t stack[{}] = {{0}};", layout.words);
        for (i, (&ty, offset)) in args.iter().zip(&layout.offsets).enumerate() {
            if let Some(offset) = offset {
                let ty_name = stack_type(ty);
                let _ = writeln!(out, "  *({ty_name} *)((char *)stack + {offset}) = ({ty_name}){};", pass_argument(i, ty));
            }
        }
    }
    out.push_str("  ");
    if returns != FfiType::Void {
        let _ = write!(out, "{} r = ", c_type(returns));
    }
    let _ = write!(out, "{callee}(");
    let mut first = true;
    for (i, &ty) in args.iter().enumerate() {
        if layout.as_ref().is_some_and(|layout| layout.offsets[i].is_some()) {
            continue;
        }
        if !first {
            out.push_str(", ");
        }
        first = false;
        out.push_str(&pass_argument(i, ty));
    }
    if let Some(layout) = &layout {
        for _ in layout.general..8 {
            out.push_str(if first { "0" } else { ", 0" });
            first = false;
        }
        for word in 0..layout.words {
            let _ = write!(out, ", stack[{word}]");
        }
    }
    out.push_str(");\n");
    // A `cstring` result may point into the call's arena: box it before freeing that.
    let _ = write!(out, "  uint64_t result = {boxer}(th, env");
    if returns != FfiType::Void {
        out.push_str(", r");
    }
    out.push_str(");\n  if (arena) x2_ffi_arena_free(arena);\n");
    if napi {
        out.push_str("  x2_ffi_napi_close(env, scope);\n  if (x2_ffi_napi_throw(th, env)) return X2_ERR;\n");
    }
    out.push_str("  if (x2_pending(th)) return X2_ERR;\n  return result;\n");
    out.push_str("fail:\n  if (arena) x2_ffi_arena_free(arena);\n  return X2_ERR;\n}\n");

    let _ = write!(out, "\nuint64_t {argv}(void *th, const uint64_t *argv, uint64_t argc) {{\n");
    if !args.is_empty() {
        let _ = writeln!(
            out,
            "  uint64_t a[{n}];\n  for (uint64_t i = 0; i < {n}; i++) a[i] = i < argc ? argv[i] : X2_UNDEFINED;",
            n = args.len()
        );
    }
    let _ = write!(out, "  return {entry}(th");
    for i in 0..args.len() {
        let _ = write!(out, ", a[{i}]");
    }
    out.push_str(");\n}\n");
}

/// The slow path: the runtime converts `a{i}` as `code` into `slot`, jumping to `fail` on a
/// throw.
fn slow(i: usize, code: u8, slot: &str) -> String {
    format!("{{ x2_ffi_to_slot(th, {code}, a{i}, &{slot}, &arena, &threw); if (threw) goto fail; }}")
}

fn convert_argument(out: &mut String, i: usize, ty: FfiType) {
    let code = ty.code();
    match ty {
        FfiType::F32 | FfiType::F64 => {
            let decode = if ty == FfiType::F32 { "(double)x2_bits_f32((uint32_t)b)" } else { "x2_bits_f64(b)" };
            let _ = writeln!(
                out,
                "  double d{i};\n  if (x2_is_float(a{i})) d{i} = x2_bits_f64(a{i});\n  else if (x2_is_int(a{i})) d{i} = (double)x2_int(a{i});\n  else {{ uint64_t b; {} d{i} = {decode}; }}",
                slow(i, code, "b")
            );
        }
        FfiType::Bool => {
            let _ = writeln!(
                out,
                "  uint64_t s{i};\n  if (a{i} == X2_TRUE) s{i} = 1;\n  else if (a{i} == X2_FALSE) s{i} = 0;\n  else {}",
                slow(i, code, &format!("s{i}"))
            );
        }
        FfiType::Buffer | FfiType::BufferLength => {
            let _ = writeln!(out, "  uint64_t s{i};\n  {}", slow(i, code, &format!("s{i}")));
        }
        FfiType::NapiEnv | FfiType::NapiValue | FfiType::Void => {}
        _ => {
            let nullish = if ty.is_pointer() && ty != FfiType::Function {
                format!("\n  else if (a{i} == X2_NULL || a{i} == X2_UNDEFINED) s{i} = 0;")
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  uint64_t s{i};\n  if (x2_is_int(a{i})) s{i} = (uint64_t)x2_int(a{i});{nullish}\n  else if (x2_is_float(a{i}) && x2_in_i64(x2_bits_f64(a{i}))) s{i} = (uint64_t)(int64_t)x2_bits_f64(a{i});\n  else {}",
                slow(i, code, &format!("s{i}"))
            );
        }
    }
}

/// The slow path of a `cc()` wrapper (`JSVALUE_TO_SLOT_SLOW`).
fn slow_compiled(i: usize, code: u8, slot: &str) -> String {
    format!("{{ {slot} = x2_ffi_cc_to_slot(th, {code}, a{i}, &threw); if (threw) goto fail; }}")
}

fn convert_compiled(out: &mut String, i: usize, ty: FfiType) {
    let code = ty.code();
    let line = match ty {
        FfiType::F32 | FfiType::F64 => format!(
            "  double d{i};\n  if (x2_is_float(a{i})) d{i} = x2_bits_f64(a{i});\n  else if (x2_is_int(a{i})) d{i} = (double)x2_int(a{i});\n  else d{i} = x2_bits_f64(X2_CANON_NAN);"
        ),
        FfiType::Bool => format!("  uint64_t s{i} = a{i} == X2_TRUE;"),
        FfiType::I64 | FfiType::I64Fast => format!(
            "  uint64_t s{i};\n  if (x2_is_int(a{i})) s{i} = (uint64_t)x2_int(a{i});\n  else if (x2_is_float(a{i})) s{i} = (uint64_t)(int64_t)x2_bits_f64(a{i});\n  else {}",
            slow_compiled(i, code, &format!("s{i}"))
        ),
        FfiType::U64 | FfiType::U64Fast => format!(
            "  uint64_t s{i};\n  if (x2_is_int(a{i})) s{i} = x2_fits_i32(x2_int(a{i})) ? (uint64_t)x2_int(a{i}) : x2_f64_to_u64((double)x2_int(a{i}));\n  else if (x2_is_float(a{i})) s{i} = x2_f64_to_u64(x2_bits_f64(a{i}));\n  else {}",
            slow_compiled(i, code, &format!("s{i}"))
        ),
        FfiType::Ptr | FfiType::CString | FfiType::Function => format!(
            "  uint64_t s{i};\n  if (a{i} == X2_NULL || a{i} == X2_UNDEFINED) s{i} = 0;\n  else if (x2_is_int(a{i})) s{i} = x2_fits_i32(x2_int(a{i})) ? (uint64_t)x2_int(a{i}) : x2_f64_to_u64((double)x2_int(a{i}));\n  else if (x2_is_float(a{i})) s{i} = x2_f64_to_u64(x2_bits_f64(a{i}));\n  else {}",
            slow_compiled(i, code, &format!("s{i}"))
        ),
        FfiType::Buffer | FfiType::BufferLength => format!("  uint64_t s{i};\n  {}", slow_compiled(i, code, &format!("s{i}"))),
        FfiType::NapiEnv | FfiType::NapiValue | FfiType::Void => return,
        _ => format!("  uint64_t s{i} = x2_jsc_low_bits(a{i});"),
    };
    out.push_str(&line);
    out.push('\n');
}

fn pass_argument(i: usize, ty: FfiType) -> String {
    match ty {
        FfiType::F64 => format!("d{i}"),
        FfiType::F32 => format!("(float)d{i}"),
        FfiType::Bool => format!("(bool)s{i}"),
        FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer => format!("(void*)(uintptr_t)s{i}"),
        FfiType::NapiEnv => "env".to_owned(),
        _ => format!("({})s{i}", c_type(ty)),
    }
}

fn box_result(out: &mut String, returns: FfiType, flavor: Flavor) {
    let code = returns.code();
    let line = match returns {
        FfiType::Ptr | FfiType::Function | FfiType::CString if flavor == Flavor::Compiled => {
            "  if (!r) return X2_NULL;\n  if ((uint64_t)(uintptr_t)r <= (uint64_t)X2_MAX_SAFE_INTEGER) return x2_number((int64_t)(uintptr_t)r);\n  return x2_box_f64(x2_u64_to_f64((uint64_t)(uintptr_t)r));\n".to_owned()
        }
        FfiType::Void => "  return X2_UNDEFINED;\n".to_owned(),
        FfiType::Char | FfiType::I8 | FfiType::I16 | FfiType::I32 => "  return x2_box_int((int64_t)r);\n".to_owned(),
        FfiType::U8 | FfiType::U16 | FfiType::U32 => "  return x2_box_int((int64_t)(uint64_t)r);\n".to_owned(),
        FfiType::Bool => "  return r ? X2_TRUE : X2_FALSE;\n".to_owned(),
        FfiType::F32 | FfiType::F64 => "  return x2_box_f64((double)r);\n".to_owned(),
        FfiType::I64Fast => format!(
            "  if (r >= -X2_MAX_SAFE_INTEGER && r <= X2_MAX_SAFE_INTEGER) return x2_number(r);\n  return x2_ffi_box(th, {code}, (uint64_t)r);\n"
        ),
        FfiType::U64Fast => format!(
            "  if (r < (uint64_t)X2_MAX_SAFE_INTEGER) return x2_number((int64_t)r);\n  return x2_ffi_box(th, {code}, r);\n"
        ),
        FfiType::Ptr | FfiType::Function | FfiType::Buffer => format!(
            "  if (!r) return X2_NULL;\n  if ((uint64_t)(uintptr_t)r <= (uint64_t)X2_MAX_SAFE_INTEGER) return x2_number((int64_t)(uintptr_t)r);\n  return x2_ffi_box(th, {code}, (uint64_t)(uintptr_t)r);\n"
        ),
        FfiType::CString => format!("  return x2_ffi_box(th, {code}, (uint64_t)(uintptr_t)r);\n"),
        FfiType::NapiValue => "  return r ? x2_ffi_from_napi(env, (void*)(uintptr_t)r) : X2_UNDEFINED;\n".to_owned(),
        _ => format!("  return x2_ffi_box(th, {code}, (uint64_t)r);\n"),
    };
    out.push_str(&line);
}

/// Appends a `JSCallback` trampoline named `x2_ffi_callback` that dispatches to `record`.
pub(super) fn callback_trampoline(out: &mut String, signature: &Signature, record: usize) {
    let args = &signature.args;
    let returns = signature.returns;
    let n = args.len();
    let layout = apple_stack_layout(args);
    let _ = write!(out, "\n{} x2_ffi_callback(", c_type(returns));
    if args.is_empty() {
        out.push_str("void");
    }
    let mut first = true;
    for (i, &ty) in args.iter().enumerate() {
        if layout.as_ref().is_some_and(|layout| layout.offsets[i].is_some()) {
            continue;
        }
        if !first {
            out.push_str(", ");
        }
        first = false;
        let _ = write!(out, "{} a{i}", c_type(ty));
    }
    if let Some(layout) = &layout {
        for dummy in layout.general..8 {
            let _ = write!(out, "{}uint64_t unused{dummy}", if first { "" } else { ", " });
            first = false;
        }
        for word in 0..layout.words {
            let _ = write!(out, ", uint64_t w{word}");
        }
    }
    let _ = writeln!(out, ") {{\n  uint64_t slots[{}];", n + 1);
    if let Some(layout) = &layout {
        let words: Vec<String> = (0..layout.words).map(|word| format!("w{word}")).collect();
        let _ = writeln!(out, "  uint64_t stack[{}] = {{ {} }};", layout.words, words.join(", "));
        for (i, (&ty, offset)) in args.iter().zip(&layout.offsets).enumerate() {
            if let Some(offset) = offset {
                let _ = writeln!(out, "  {} a{i} = ({})*({} *)((char *)stack + {offset});", c_type(ty), c_type(ty), stack_type(ty));
            }
        }
    }
    for (i, &ty) in args.iter().enumerate() {
        let slot = match ty {
            FfiType::F64 => format!("x2_f64_bits(a{i})"),
            FfiType::F32 => format!("(uint64_t)x2_f32_bits(a{i})"),
            FfiType::Bool => format!("a{i} ? 1 : 0"),
            FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer | FfiType::NapiEnv => {
                format!("(uint64_t)(uintptr_t)a{i}")
            }
            FfiType::Char | FfiType::I8 | FfiType::I16 | FfiType::I32 | FfiType::I64 | FfiType::I64Fast => {
                format!("(uint64_t)(int64_t)a{i}")
            }
            _ => format!("(uint64_t)a{i}"),
        };
        let _ = writeln!(out, "  slots[{i}] = {slot};");
    }
    let _ = writeln!(out, "  slots[{n}] = 0;\n  x2_ffi_callback_dispatch((void *)0x{record:x}ULL, slots);");
    let result = match returns {
        FfiType::Void => String::new(),
        FfiType::F64 => format!("  return x2_bits_f64(slots[{n}]);\n"),
        FfiType::F32 => format!("  return x2_bits_f32((uint32_t)slots[{n}]);\n"),
        FfiType::Bool => format!("  return slots[{n}] != 0;\n"),
        FfiType::Ptr | FfiType::CString | FfiType::Function | FfiType::Buffer => {
            format!("  return (void*)(uintptr_t)slots[{n}];\n")
        }
        _ => format!("  return ({})slots[{n}];\n", c_type(returns)),
    };
    out.push_str(&result);
    out.push_str("}\n");
}
