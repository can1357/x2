//! Native `_datetime`: the pure-Python `_pydatetime` types, with `datetime.__repr__` printing
//! `fold=1` before `tzinfo=` as CPython's C accelerator does (`_pydatetime` prints them in the
//! other order).

use abi::Value;
use objects::{
    Gc, MethodDef, NativeFn, PyResult, Rt, Type, attribute, call, descr, int, intern, number, repr,
    string,
};
use vm::VmThread;

/// The names `datetime.py` star-imports: `_pydatetime.__all__`.
const NAMES: [&str; 9] = [
    "date",
    "datetime",
    "time",
    "timedelta",
    "timezone",
    "tzinfo",
    "MINYEAR",
    "MAXYEAR",
    "UTC",
];

fn attr(rt: &mut Rt, object: Value, name: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, name)?;
    attribute::getattr(rt, object, key)
}

fn text(value: Value) -> String {
    Gc::<string::Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

fn pure_module(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime embedded in their VmThread.
    let vm = unsafe { VmThread::from_rt(rt) };
    let name = intern::intern_static(&mut vm.rt, "_pydatetime")?;
    vm::import::import_name(
        vm,
        name,
        Value::NONE,
        Value::NONE,
        Value::NONE,
        Value::int(0).expect("zero"),
    )
}

/// `datetime.__repr__` with the C accelerator's argument order.
fn datetime_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let mut fields = Vec::with_capacity(7);
    for name in [
        "_year",
        "_month",
        "_day",
        "_hour",
        "_minute",
        "_second",
        "_microsecond",
    ] {
        let value = attr(rt, this, name)?;
        let value = number::index(rt, value)?;
        fields.push(int::to_i64(value).unwrap_or(0));
    }
    // Trailing zero microseconds, then a zero second, are omitted.
    for _ in 0..2 {
        if fields.last() == Some(&0) {
            fields.pop();
        }
    }
    let pure = pure_module(rt)?;
    let class_module = attr(rt, pure, "_get_class_module")?;
    let prefix = call::call(rt, class_module, &[this], Value::NONE)?;
    let class = attr(rt, this, "__class__")?;
    let qualname = attr(rt, class, "__qualname__")?;
    let arguments: Vec<String> = fields.iter().map(i64::to_string).collect();
    let mut result = format!(
        "{}{}({}",
        text(prefix),
        text(qualname),
        arguments.join(", ")
    );
    let fold = attr(rt, this, "_fold")?;
    if number::truthy(rt, fold)? {
        result.push_str(", fold=1");
    }
    let tzinfo = attr(rt, this, "_tzinfo")?;
    if !tzinfo.is_none() {
        let shown = repr::repr(rt, tzinfo)?;
        result.push_str(", tzinfo=");
        result.push_str(&text(shown));
    }
    result.push(')');
    string::from_str(rt, &result)
}

static DATETIME_REPR: MethodDef =
    MethodDef::method("__repr__", NativeFn::NoArgs(datetime_repr)).with_doc("Return repr(self).");

/// Creates `_datetime` from `_pydatetime`, installing the C-ordered `datetime.__repr__`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let pure = pure_module(&mut vm.rt)?;
    let module = crate::module::new(vm, "_datetime")?;
    let doc = string::from_str(&mut vm.rt, "Fast implementation of the datetime module.")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for name in NAMES {
        let value = attr(&mut vm.rt, pure, name)?;
        crate::module::add(vm, module, name, value)?;
    }
    let class = attr(&mut vm.rt, pure, "datetime")?;
    let owner = Gc::<Type>::downcast(class).expect("_pydatetime.datetime is a class");
    let wrapper = descr::from_method_def(&mut vm.rt, owner, &DATETIME_REPR)?;
    let key = intern::intern_static(&mut vm.rt, "__repr__")?;
    attribute::setattr(&mut vm.rt, class, key, wrapper)?;
    Ok(module)
}
