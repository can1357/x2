//! End-to-end native-module coverage for the T6 operator/functools corpus.
//! CPython 3.14.6 was used to check every committed stdout expectation.
//!
//! Designed target count: 19 normal Match interpreters (18 corpus programs and
//! 1 cross-module integration program), zero stressed interpreters or matrices.

mod support;

use objects::{Gc, dict, intern};
use vm::{Driver, call, function};

const CAPTURE: &str = r"
import sys
import _operator
import _functools
class _NativeModuleCapture:
    def __init__(self):
        self.output = ''
    def write(self, text):
        self.output += text
_capture = _NativeModuleCapture()
sys.stdout = _capture
";

fn expected_stdout(envelope: &str) -> &str {
    let (_, stdout) = envelope.split_once("\nstdout ").expect("stdout header");
    let (length, payload) = stdout.split_once('\n').expect("stdout payload");
    let length = length.parse::<usize>().expect("stdout byte length");
    &payload[..length]
}

fn check_source_stdout(name: &str, source: &str, expected: &str) {
    let source = format!("{CAPTURE}\n{source}\n_captured_output = _capture.output\n");
    let mut interp = support::start(support::config(Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{name}: {}", support::describe_pending(vm)));
    let unit = support::compile(vm, &source, name);
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{name}: {}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("globals dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, value).expect("module name");
    let builtins = vm.builtins();
    let function = function::new(vm, code, globals, builtins).expect("module function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{name}: {}", support::describe_pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "_captured_output").expect("capture key");
    let output = dict::getitem(&mut vm.rt, namespace, key).expect("captured stdout");
    assert_eq!(support::text(output), expected, "{name}");
}

macro_rules! corpus_case {
    ($test:ident, $area:literal, $name:literal) => {
        #[test]
        fn $test() {
            check_source_stdout(
                concat!("corpus/t6/", $area, "/", $name, ".py"),
                include_str!(concat!("../../../corpus/t6/", $area, "/", $name, ".py")),
                expected_stdout(include_str!(concat!(
                    "../../../corpus/t6/",
                    $area,
                    "/",
                    $name,
                    ".out"
                ))),
            );
        }
    };
}

corpus_case!(operator_arithmetic_forms, "operator", "arithmetic_forms");
corpus_case!(operator_attrgetter_dotted, "operator", "attrgetter_dotted");
corpus_case!(operator_comparison_truth, "operator", "comparison_truth");
corpus_case!(operator_index_protocol, "operator", "index_protocol");
corpus_case!(operator_inplace_mutation, "operator", "inplace_mutation");
corpus_case!(operator_item_mutators, "operator", "item_mutators");
corpus_case!(operator_itemgetter_shapes, "operator", "itemgetter_shapes");
corpus_case!(
    operator_length_hint_protocol,
    "operator",
    "length_hint_protocol"
);
corpus_case!(
    operator_methodcaller_keywords,
    "operator",
    "methodcaller_keywords"
);
corpus_case!(functools_cache_typed, "functools", "cache_typed");
corpus_case!(
    functools_cached_property_override,
    "functools",
    "cached_property_override"
);
corpus_case!(
    functools_cmp_to_key_stability,
    "functools",
    "cmp_to_key_stability"
);
corpus_case!(functools_lru_eviction, "functools", "lru_eviction");
corpus_case!(functools_partial_keywords, "functools", "partial_keywords");
corpus_case!(functools_reduce_empty, "functools", "reduce_empty");
corpus_case!(
    functools_singledispatch_mro,
    "functools",
    "singledispatch_mro"
);
corpus_case!(functools_total_ordering, "functools", "total_ordering");
corpus_case!(functools_wraps_metadata, "functools", "wraps_metadata");

#[test]
fn native_accessors_partial_placeholders_cache_descriptors_and_pickle_compose() {
    check_source_stdout(
        "<native operator/functools integration>",
        r"
import operator
import functools
import pickle
P = functools.Placeholder
call = operator.methodcaller('replace', 'a', 'b', count=1)
assert call('aab') == 'bab'
assert pickle.loads(pickle.dumps(call))('aab') == 'bab'
assert pickle.loads(pickle.dumps(operator.attrgetter('real')))(3+4j) == 3.0
assert pickle.loads(pickle.dumps(operator.itemgetter(2, 0)))([1, 2, 3]) == (3, 1)
add = functools.partial(operator.add, P, 10)
restored = pickle.loads(pickle.dumps(add))
assert restored.args[0] is P
assert restored(5) == 15
class Methods:
    def target(self, *args, **kw):
        return args, kw
    method = functools.partialmethod(target, P, 20, flag=1)
    @functools.lru_cache(maxsize=2)
    def real(self, value):
        return operator.attrgetter('real')(value)
m = Methods()
assert m.method(10, flag=2) == ((10, 20), {'flag': 2})
assert m.real(3+4j) == m.real(3+4j) == 3.0
assert tuple(m.real.cache_info()) == (1, 1, 2, 1)
method = functools.partial(Methods.target, m, P, 20)
assert method(10) == ((10, 20), {})
assert functools.reduce(operator.add, range(5), initial=10) == 20
assert sorted(['aaa', 'b', 'cc'], key=functools.cmp_to_key(lambda a, b: operator.sub(len(a), len(b)))) == ['b', 'cc', 'aaa']
",
        "",
    );
}
