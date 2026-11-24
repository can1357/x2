//! Protocol-level builtin regression cases; Python-defined protocol tests need the other VM packages.
//! The small native protocol tests use GC stress; larger Python programs use normal GC.
mod support;
use abi::Value;
use objects::{Gc, call, dict, list, string, tuple};
use vm::{Driver, VmThread};

fn invoke(
    vm: &mut VmThread,
    name: &'static str,
    args: &[Value],
    keywords: &[&'static str],
) -> Result<Value, String> {
    let names = support::kw(vm, keywords);
    let key = string::from_str(&mut vm.rt, name).expect("name");
    let namespace = Gc::<dict::Dict>::downcast(vm.builtins()).expect("builtins");
    let function = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("builtin");
    call::call(&mut vm.rt, function, args, names).map_err(|_| support::describe_pending(vm))
}
fn start() -> Box<vm::Interpreter> {
    let mut interp = support::start(support::config(Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    interp
}
fn audit_program(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<builtin audit test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let function = vm::function::new(vm, code, globals, vm.builtins()).expect("function");
    vm::call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn id_and_breakpoint_audit_payloads_and_error_order() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    audit_program(
        vm,
        r#"
import sys
events = []
blocked = None
def audit(event, args):
    if event in ('builtins.id', 'builtins.breakpoint'):
        events.append((event, args))
        if event == blocked:
            raise RuntimeError('blocked')
sys.addaudithook(audit)
obj = object()
identity = id(obj)
assert events == [('builtins.id', (identity,))]
events.clear()
blocked = 'builtins.id'
try:
    id(obj)
except RuntimeError as error:
    assert str(error) == 'blocked'
else:
    assert False
assert events == [('builtins.id', (identity,))]
blocked = None
def hook(*args, **kwargs):
    events.append(('hook', args, kwargs))
    return 'result'
sys.breakpointhook = hook
events.clear()
assert breakpoint(1, marker=2) == 'result'
assert events == [('builtins.breakpoint', (hook,)), ('hook', (1,), {'marker': 2})]
events.clear()
blocked = 'builtins.breakpoint'
try:
    breakpoint()
except RuntimeError as error:
    assert str(error) == 'blocked'
else:
    assert False
assert events == [('builtins.breakpoint', (hook,))]
blocked = None
events.clear()
sys.breakpointhook = None
try:
    breakpoint()
except TypeError as error:
    assert str(error) == "'NoneType' object is not callable"
else:
    assert False
assert events == [('builtins.breakpoint', (None,))]
events.clear()
del sys.breakpointhook
try:
    breakpoint()
except RuntimeError as error:
    assert str(error) == 'lost sys.breakpointhook'
else:
    assert False
assert events == []
"#,
    );
}
#[test]
fn compensated_sum_and_integer_overflow() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    let values = list::from_slice(
        &mut vm.rt,
        &[
            Value::from_f64(1e16),
            Value::from_f64(1.0),
            Value::from_f64(-1e16),
        ],
    )
    .expect("list");
    assert_eq!(invoke(vm, "sum", &[values], &[]).unwrap().as_f64(), 1.0);
    let a = objects::complex::new(&mut vm.rt, 1e16, 1e16).expect("complex");
    let b = objects::complex::new(&mut vm.rt, 1.0, 1.0).expect("complex");
    let c = objects::complex::new(&mut vm.rt, -1e16, -1e16).expect("complex");
    let values = list::from_slice(&mut vm.rt, &[a, b, c]).expect("list");
    let result = invoke(vm, "sum", &[values], &[]).unwrap();
    assert_eq!(objects::complex::parts(&vm.rt, result), Some((1.0, 1.0)));
    let values = list::from_slice(
        &mut vm.rt,
        &[
            support::int((1 << 46) - 1),
            support::int(1),
            support::int(-1),
        ],
    )
    .expect("list");
    assert_eq!(
        invoke(vm, "sum", &[values], &[]).unwrap(),
        support::int((1 << 46) - 1)
    );
}
#[test]
fn direct_numeric_sequence_reductions() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    audit_program(
        vm,
        r"
huge = 1 << 1500
nan = float('nan')
for seq in (tuple, list):
    assert sum(seq([2**64, 2**127 - 1, 1, -2**64])) == 2**127
    assert sum(seq([huge, -huge, 3, True])) == 4
    assert sum(seq([1e16, True, -1e16])) == 1.0
    assert sum(seq([1e16, 1.0, -1e16]), True) == 0.0
    assert sum(seq([2**62, 2**62, -2**63, 1e16, 1.0, -1e16])) == 0.0
    assert sum(seq([huge, -huge, 1e16, 1.0, -1e16])) == 0.0
    assert sum(seq([]), huge) is huge
    assert str(sum(seq([-0.0]), -0.0)) == '-0.0'
    try:
        sum(seq([huge]), 0.0)
    except OverflowError as e:
        assert str(e) == 'int too large to convert to float'
    else:
        assert False
    for extreme in (min, max):
        assert extreme(seq([nan, 1.0, 2])) is nan
        assert str(extreme(seq([-0.0, 0.0, 0]))) == '-0.0'
        assert type(extreme(seq([1, 1.0]))) is int
        assert type(extreme(seq([1.0, 1]))) is float
        assert extreme(seq([True, 1])) is True
        assert extreme(seq([1, True])) is not True
    assert min(seq([2, nan, -9.0])) == -9.0
    assert max(seq([-4, nan, 2.5])) == 2.5

class MutatingInt(int):
    def __radd__(self, n):
        items.append(8)
        return 3
    def __gt__(self, n):
        items.append(8)
        return False

items = [1, MutatingInt(2)]
assert sum(items) == 11 and len(items) == 3
items = [1, MutatingInt(2)]
assert max(items) == 8 and len(items) == 3

class Reordered(list):
    def __iter__(self):
        return iter([9, -2])
items = Reordered([12, -7])
assert (min(items), max(items), sum(items)) == (-2, 9, 7)
",
    );
}

#[test]
fn signatures_and_protocol_errors() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    assert_eq!(
        invoke(vm, "len", &[support::int(3)], &[]).unwrap_err(),
        "TypeError: object of type 'int' has no len()"
    );
    assert_eq!(
        invoke(vm, "round", &[], &[]).unwrap_err(),
        "TypeError: round() missing required argument 'number' (pos 1)"
    );
    assert_eq!(
        invoke(vm, "pow", &[support::int(2)], &[]).unwrap_err(),
        "TypeError: pow() missing required argument 'exp' (pos 2)"
    );
    let empty = list::from_slice(&mut vm.rt, &[]).expect("list");
    assert_eq!(
        invoke(vm, "max", &[empty], &[]).unwrap_err(),
        "ValueError: max() iterable argument is empty"
    );
    assert_eq!(
        invoke(vm, "min", &[empty, Value::NONE], &["default"]).unwrap(),
        Value::NONE
    );
    assert_eq!(
        invoke(vm, "iter", &[support::int(1), Value::NONE], &[]).unwrap_err(),
        "TypeError: iter(v, w): v must be callable"
    );
}
#[test]
fn keywords_next_default_and_unicode() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    assert_eq!(
        invoke(
            vm,
            "pow",
            &[support::int(3), support::int(-1), support::int(11)],
            &["base", "exp", "mod"]
        )
        .unwrap(),
        support::int(4)
    );
    let empty = tuple::from_slice(&mut vm.rt, &[]).expect("tuple");
    let iterator = invoke(vm, "iter", &[empty], &[]).unwrap();
    assert_eq!(
        invoke(vm, "next", &[iterator, support::int(9)], &[]).unwrap(),
        support::int(9)
    );
    let character = invoke(vm, "chr", &[support::int(0xd800)], &[]).unwrap();
    assert_eq!(
        invoke(vm, "ord", &[character], &[]).unwrap(),
        support::int(0xd800)
    );
    let text = string::from_str(&mut vm.rt, "é😀").expect("string");
    assert_eq!(invoke(vm, "len", &[text], &[]).unwrap(), support::int(2));
}
#[test]
fn isinstance_tuple_short_circuits_and_sorted_copies() {
    let mut interp = start();
    let vm = interp.main_context_mut();
    let int_type = vm.rt.ty(objects::BuiltinType::Int).value(&vm.rt);
    let classes = tuple::from_slice(&mut vm.rt, &[int_type, support::int(42)]).expect("tuple");
    assert_eq!(
        invoke(vm, "isinstance", &[support::int(1), classes], &[]).unwrap(),
        Value::TRUE
    );
    let values = list::from_slice(&mut vm.rt, &[support::int(2), support::int(1)]).expect("list");
    let result = invoke(vm, "sorted", &[values, Value::TRUE], &["reverse"]).unwrap();
    assert_eq!(support::repr_of(vm, result), "[2, 1]");
    assert_ne!(result, values);
}

/// Native consumers of generators (`sum`, `min`/`max`, `any`/`all`, `set`, `frozenset`,
/// `dict`, `list`) give CPython's results and run the generator's and the items' Python code
/// in CPython's order, including items a generator sink declines.
#[test]
fn generator_consumers_match_per_item_iteration() {
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("install");
    audit_program(
        vm,
        r#"
log = []
def gen(items):
    for item in items:
        log.append(item)
        yield item
class Truthy:
    def __bool__(self):
        log.append('bool')
        return True
class Key:
    def __init__(self, v): self.v = v
    def __hash__(self): log.append('hash'); return hash(self.v)
    def __eq__(self, other): return isinstance(other, Key) and other.v == self.v
    def __lt__(self, other): log.append('lt'); return self.v < other.v
    def __gt__(self, other): log.append('gt'); return self.v > other.v
    def __radd__(self, other): log.append('radd'); return other + self.v
assert sum(gen([1, 2, 3])) == 6
assert sum(gen([1, 2.5, 3])) == 6.5
assert sum(gen([0.1] * 10)) == 1.0
assert sum(gen([2**62, 2**62, 1])) == 2**63 + 1
assert sum(gen([1, Key(5), 2])) == 8
assert sum(gen([1, 1j, 2])) == (3+1j)
assert sum(gen([]), 7) == 7
log.clear()
assert any(gen([0, '', [], 3, 4])) is True and log == [0, '', [], 3]
log.clear()
assert all(gen([1, Truthy(), 0, 5])) is False and [type(x).__name__ if isinstance(x, Truthy) else x for x in log] == [1, 'Truthy', 'bool', 0]
assert any(gen([])) is False and all(gen([])) is True
assert max(gen([3, 9, 2])) == 9 and min(gen([3.5, -1.0, 2.0])) == -1.0
log.clear()
assert max(gen([Key(1), Key(4), Key(7), Key(2)])).v == 7 and log.count("gt") == 3
assert min(gen([5, 2, 9]), default=0) == 2 and max(gen([]), default='d') == 'd'
assert set(gen(['a', 'b', 'a', 1, 1.0, True])) == {'a', 'b', 1}
log.clear()
s = frozenset(gen([1, Key(1), 2]))
assert len(s) == 3 and [x if not isinstance(x, Key) else "K" for x in log] == [1, "K", "hash", 2]
assert dict(gen([('a', 1), ('b', 2), ('a', 3)])) == {'a': 3, 'b': 2}
assert dict(gen([('a', 1), ['b', 2], (Key(3), 4)]))['b'] == 2
try:
    dict(gen([('a', 1), (1, 2, 3)]))
except ValueError as e:
    assert str(e) == 'dictionary update sequence element #1 has length 3; 2 is required', e
assert list(gen(range(5))) == [0, 1, 2, 3, 4]
g = gen([1, 2, 3, 4])
assert any(x > 1 for x in g) and next(g) == 3
"#,
    );
}
