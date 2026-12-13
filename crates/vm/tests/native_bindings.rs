//! Contracts at the native call window: storage identity, variadic tails and conversion policy.

mod support;

use std::cell::Cell;

use objects::{attribute, descr, dict, intern, string};
use vm::Driver;
use vm::binding::{
    Arg, ClassInfo, Export, Fault, FieldKind, FieldWrite, Gc, IntoReturn, Language, Nullable, Rt,
    SigArg, SigEffects, SigRet, Slot, Str, Value, VmThread, emit_dts, emit_pyi, exports, impl_arg,
    native, native_module,
};

thread_local! { static TAIL: Cell<*const Value> = const { Cell::new(core::ptr::null()) }; }

#[native]
fn pick(_: &mut Rt, text: Gc<Str>, tail: &[Value]) -> Gc<Str> {
    TAIL.set(tail.as_ptr());
    text
}

#[test]
fn preserves_string_identity_and_borrows_the_callers_tail() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));
    let text = string::from_code_points(&mut vm.rt, &[0xd800, 0, 0x1f600]).expect("string");
    let args = [text, Value::NONE, Value::TRUE];
    for def in [&pick::PY, &pick::JS] {
        TAIL.set(core::ptr::null());
        let result = descr::call_def(&mut vm.rt, def, Value::NONE, &args)
            .expect("arity")
            .expect("call");
        assert_eq!(result, text);
        assert_eq!(TAIL.get(), args[1..].as_ptr());
    }
}

#[native(validate, pure)]
const fn checked(x: u32) -> u32 {
    x
}

#[test]
fn validated_integer_agrees_with_each_languages_numeric_domain() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));
    for (def, value, expected) in [
        (&checked::PY, Value::from_f64(3.0), None),
        (&checked::JS, Value::from_f64(3.0), Some(3)),
        (&checked::JS, Value::from_f64(0.5), None),
        (&checked::JS, Value::from_f64(4294967296.0), None),
        (&checked::JS, Value::from_f64(-0.0), Some(0)),
        (&checked::PY, Value::int(-1).unwrap(), None),
        (
            &checked::PY,
            Value::int(i64::from(u32::MAX)).unwrap(),
            Some(i64::from(u32::MAX)),
        ),
    ] {
        let result = descr::call_def(&mut vm.rt, def, Value::NONE, &[value]).expect("arity");
        if let Some(n) = expected {
            assert_eq!(result.expect("valid integer"), Value::int(n).unwrap());
        } else {
            assert!(result.is_err());
            vm.rt.take_exception();
        }
    }
}

#[native(reads)]
fn sample_reads(_rt: &mut Rt) -> bool {
    true
}

#[native(leaf)]
fn sample_leaf() -> Option<u64> {
    Some(42)
}

#[native(frames)]
fn sample_frames(_rt: &mut Rt) -> bool {
    false
}

#[native]
fn sample_infallible(value: Value) -> bool {
    value.is_true()
}

#[native]
fn lang_tag<L: Language>(_vm: &mut VmThread) -> &'static str {
    if L::JS { "js" } else { "py" }
}

#[native(validate)]
fn opt_and_nullable(req: u64, opt: Option<bool>, nul: Nullable<i64>) -> (u64, bool, i64) {
    (req, opt.unwrap_or(false), nul.unwrap_or(-1))
}

struct Even(u32);

impl Arg for Even {
    fn from_value(_rt: &mut Rt, value: Value) -> Result<Self, Fault> {
        if value.is_int() && value.as_int() >= 0 && value.as_int() % 2 == 0 {
            Ok(Self(value.as_int() as u32))
        } else {
            Err(Fault::value("expected a non-negative even integer"))
        }
    }
}

impl_arg!(Even);

#[native(validate)]
fn half_even(value: Even) -> u32 {
    value.0 / 2
}

#[derive(IntoReturn)]
struct SampleReport {
    count: u32,
    #[native(rename = "loop")]
    is_loop: bool,
}

#[native]
fn make_report() -> SampleReport {
    SampleReport {
        count: 7,
        is_loop: true,
    }
}

const FLAG_OPEN: u32 = 1 << 0;
const FLAG_ENDED: u32 = 1 << 1;

/// A sealed payload class testing field accessors, flags, slots, and Result<Self, Fault>.
#[native(module = "_test_bindings")]
struct SampleState {
    #[native(flags(
        /// Whether the stream is open.
        open = FLAG_OPEN,
        ended = FLAG_ENDED,
    ))]
    bits: Cell<u32>,
    #[native(get, set)]
    byte_length: Cell<f64>,
    #[native(get, set)]
    pending: Slot,
}

#[native]
impl SampleState {
    #[constructor]
    fn new(initial: i32) -> Result<Self, Fault> {
        if initial < 0 {
            return Err(Fault::value("initial must be non-negative"));
        }
        Ok(Self {
            bits: Cell::new(FLAG_OPEN),
            byte_length: Cell::new(f64::from(initial)),
            pending: Slot::new(Value::NONE),
        })
    }

    fn reset(&self) -> Result<&Self, Fault> {
        self.byte_length.set(0.0);
        Ok(self)
    }
}

#[native]
fn make_state(initial: i32) -> Result<SampleState, Fault> {
    SampleState::new(initial)
}

static DEMO_EXPORTS: &[Export] = exports![
    sample_reads,
    sample_leaf,
    sample_frames,
    sample_infallible,
    lang_tag,
    opt_and_nullable,
    half_even,
    make_report,
    make_state,
    SampleState,
];

native_module! {
    /// Demo native binding module.
    static DEMO_MODULE = { py: "_demo_bindings", js: "internal:demo_bindings" };
    exports: [DEMO_EXPORTS],
}

#[test]
fn typed_sigs_and_effects_match_declarations() {
    let reads_sig = sample_reads::PY.sig.expect("reads gets NativeSig");
    assert!(reads_sig.thread);
    assert_eq!(reads_sig.args, &[]);
    assert_eq!(reads_sig.ret, SigRet::Bool);
    assert_eq!(reads_sig.effects, SigEffects::READS);
    assert_eq!(sample_reads::JS.sig.map(|s| s.effects), Some(SigEffects::READS));

    let leaf_sig = sample_leaf::PY.sig.expect("leaf gets NativeSig");
    assert!(leaf_sig.thread);
    assert_eq!(leaf_sig.args, &[]);
    assert_eq!(leaf_sig.ret, SigRet::Value);
    assert!(leaf_sig.effects.contains(SigEffects::THROWS));
    assert!(leaf_sig.effects.contains(SigEffects::ALLOCATES));

    assert!(sample_frames::PY.sig.is_none());
    assert!(sample_frames::JS.sig.is_none());

    let inf_sig = sample_infallible::JS.sig.expect("infallible scalar fn gets NativeSig");
    assert!(!inf_sig.thread);
    assert_eq!(inf_sig.args, &[SigArg::Value]);
    assert_eq!(inf_sig.ret, SigRet::Bool);
    assert_eq!(inf_sig.effects, SigEffects::WRITES);
}

#[test]
fn language_generic_vm_optional_nullable_arg_and_derive_into_return() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));

    let py = descr::call_def(&mut vm.rt, &lang_tag::PY, Value::NONE, &[])
        .expect("arity")
        .expect("py lang");
    let js = descr::call_def(&mut vm.rt, &lang_tag::JS, Value::NONE, &[])
        .expect("arity")
        .expect("js lang");
    assert_eq!(Gc::<Str>::downcast(py).unwrap().to_string(), "py");
    assert_eq!(Gc::<Str>::downcast(js).unwrap().to_string(), "js");

    // Option<T> vs Nullable<T>: JS treats undefined as absent for Option, but rejects null;
    // Nullable treats both undefined and null (Value::NONE) as absent.
    let one = Value::int(10).unwrap();
    let res = descr::call_def(&mut vm.rt, &opt_and_nullable::PY, Value::NONE, &[one])
        .expect("arity")
        .expect("py optional");
    assert!(res.is_obj());
    assert_eq!(opt_and_nullable::JS.js_length, Some(1));
    let js_null_for_opt = descr::call_def(
        &mut vm.rt,
        &opt_and_nullable::JS,
        Value::NONE,
        &[one, Value::NONE, Value::NONE],
    )
    .expect("arity");
    assert!(js_null_for_opt.is_err());
    vm.rt.take_exception();
    let js_undef_and_null = descr::call_def(
        &mut vm.rt,
        &opt_and_nullable::JS,
        Value::NONE,
        &[one, Value::UNDEFINED, Value::NONE],
    )
    .expect("arity");
    assert!(js_undef_and_null.is_ok());

    // Custom Arg + impl_arg!
    let even = descr::call_def(&mut vm.rt, &half_even::PY, Value::NONE, &[Value::int(8).unwrap()])
        .expect("arity")
        .expect("even");
    assert_eq!(even, Value::int(4).unwrap());
    let odd = descr::call_def(&mut vm.rt, &half_even::PY, Value::NONE, &[Value::int(3).unwrap()])
        .expect("arity");
    assert!(odd.is_err());
    vm.rt.take_exception();

    // #[derive(IntoReturn)] with #[native(rename = "loop")]
    let rep = descr::call_def(&mut vm.rt, &make_report::PY, Value::NONE, &[])
        .expect("arity")
        .expect("report");
    let d = Gc::<dict::Dict>::downcast(rep).expect("dict");
    let loop_key = intern::intern_static(&mut vm.rt, "loop").unwrap();
    assert_eq!(dict::lookup(&mut vm.rt, d, loop_key).unwrap(), Some(Value::TRUE));
}

#[test]
fn lazy_class_install_declared_fields_and_schema_generation() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, false));

    // Auto IntoReturn lazily installs SampleState without prior Class::install().
    let inst = descr::call_def(&mut vm.rt, &make_state::PY, Value::NONE, &[Value::int(12).unwrap()])
        .expect("arity")
        .expect("lazy class instance");
    let k_open = intern::intern_static(&mut vm.rt, "open").unwrap();
    let k_ended = intern::intern_static(&mut vm.rt, "ended").unwrap();
    let k_len = intern::intern_static(&mut vm.rt, "byte_length").unwrap();
    let k_pending = intern::intern_static(&mut vm.rt, "pending").unwrap();
    assert_eq!(attribute::getattr(&mut vm.rt, inst, k_open).unwrap(), Value::TRUE);
    assert_eq!(attribute::getattr(&mut vm.rt, inst, k_ended).unwrap(), Value::FALSE);
    assert_eq!(attribute::getattr(&mut vm.rt, inst, k_len).unwrap(), Value::from_f64(12.0));
    attribute::setattr(&mut vm.rt, inst, k_ended, Value::TRUE).unwrap();
    assert_eq!(attribute::getattr(&mut vm.rt, inst, k_ended).unwrap(), Value::TRUE);
    let tag = string::from_str(&mut vm.rt, "work").unwrap();
    attribute::setattr(&mut vm.rt, inst, k_pending, tag).unwrap();
    assert_eq!(attribute::getattr(&mut vm.rt, inst, k_pending).unwrap(), tag);
    assert!(attribute::delattr(&mut vm.rt, inst, k_len).is_err());
    vm.rt.take_exception();

    // Field layout metadata matches the struct's actual fields.
    assert_eq!(SampleState::FIELD_LAYOUT.len(), 4);
    assert_eq!(SampleState::FIELD_LAYOUT[0].kind, FieldKind::Flag { mask: FLAG_OPEN });
    assert_eq!(SampleState::FIELD_LAYOUT[2].js_name, "byteLength");
    assert_eq!(SampleState::FIELD_LAYOUT[2].write, FieldWrite::Scalar);
    assert_eq!(SampleState::FIELD_LAYOUT[3].write, FieldWrite::Barrier);

    // Module installation + .d.ts / .pyi schema generation.
    let py_mod = DEMO_MODULE.build_python(&mut vm).expect("python module");
    assert!(py_mod.is_obj());
    let js_mod = DEMO_MODULE.build_javascript(&mut vm).expect("js module");
    assert!(js_mod.is_obj());

    let schema = DEMO_MODULE.schema();
    let dts = emit_dts(&schema);
    let pyi = emit_pyi(&schema);
    assert!(dts.contains("export class SampleState"));
    assert!(dts.contains("  byteLength: number;"));
    assert!(dts.contains("export function optAndNullable(req: number, opt?: boolean, nul?: number | null): [number, boolean, number];"));
    assert!(pyi.contains("class SampleState:"));
    assert!(pyi.contains("def opt_and_nullable(req: int, opt: bool | None = None, nul: int | None = None, /) -> tuple[int, bool, int]: ..."));
}
