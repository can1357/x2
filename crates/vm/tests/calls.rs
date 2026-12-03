//! Calls/classes/attribute regressions, with expectations recorded from CPython 3.14.6.

mod support;

use abi::{Ins, Op, Value};
use compiler::{
    CallSite, CellDesc, CellSource, CodeFlags, ConstIdx, Constant, ExceptionEntry, FunctionInputs,
    FunctionSpec, Location, NameIdx, PositionEntry,
};
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, compare, descr, intern,
};
use support::{
    MODES, config, describe_pending, function_unit, int, invoke, make_function, repr_of, set,
    start_vm as start, text,
};
use vm::cell::{self, ClosureCell};
use vm::function::{self, Function, FunctionField};
use vm::{Driver, VmThread, call, callables, class};

fn attr(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("attribute name");
    attribute::getattr(&mut vm.rt, object, name)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)))
}

fn put_attr(vm: &mut VmThread, object: Value, name: &'static str, value: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("attribute name");
    attribute::setattr(&mut vm.rt, object, name, value)
        .unwrap_or_else(|_| panic!("{}", describe_pending(vm)));
}

fn dict_put(vm: &mut VmThread, dictionary: Value, name: &'static str, value: Value) {
    let key = intern::intern_static(&mut vm.rt, name).expect("dict name");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::downcast(dictionary).expect("dict"),
        key,
        value,
    )
    .expect("dict insertion");
}

fn dict_get(vm: &mut VmThread, dictionary: Value, name: &'static str) -> Value {
    let key = intern::intern_static(&mut vm.rt, name).expect("dict name");
    dict::lookup(
        &mut vm.rt,
        Gc::<Dict>::downcast(dictionary).expect("dict"),
        key,
    )
    .expect("lookup")
    .expect("present key")
}

#[test]
fn calls_reuse_the_binder_in_every_driver_and_reentry_mode() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, true));
        let add = make_function(
            &mut vm,
            &function_unit(
                "add",
                &["x", "y"],
                vec![
                    Ins::ad(Op::ENTER, 0, 0),
                    Ins::abc(Op::ADDVV, 0, 0, 1),
                    Ins::ad(Op::RETURN, 0, 0),
                ],
            ),
        );
        let add = add.value(&vm.rt);
        let mut unit = function_unit(
            "caller",
            &["f", "x", "y"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::MOVE, 6, 0),
                Ins::ad(Op::MOVE, 8, 1),
                Ins::ad(Op::MOVE, 9, 2),
                Ins::abc(Op::CALL, 0, 8, 2),
                Ins::x(0),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        unit.sites.call.push(CallSite { kwnames: None });
        let caller = make_function(&mut vm, &unit);
        assert_eq!(
            invoke(&mut vm, caller, &[add, int(20), int(22)], &[]).expect("positional call"),
            int(42)
        );
        unit.code[4] = Ins::abc(Op::CALL_KW, 0, 8, 2);
        unit.consts = vec![Constant::KwNames([NameIdx::new(2)].into())];
        unit.sites.call[0].kwnames = Some(ConstIdx::new(0));
        let caller = make_function(&mut vm, &unit);
        assert_eq!(
            invoke(&mut vm, caller, &[add, int(20), int(22)], &[]).expect("keyword call"),
            int(42)
        );

        unit.code[4] = Ins::abc(Op::CALL_EX, 0, 8, 8);
        unit.sites.call[0].kwnames = None;
        let caller = make_function(&mut vm, &unit);
        let positional = tuple::from_slice(&mut vm.rt, &[int(20)]).expect("positional tuple");
        let keywords = dict::new(&mut vm.rt).expect("keywords");
        dict_put(&mut vm, keywords, "y", int(22));
        assert_eq!(
            invoke(&mut vm, caller, &[add, positional, keywords], &[]).expect("expanded call"),
            int(42)
        );

        unit.code[4] = Ins::abc(Op::CALL_METHOD, 0, 8, 1);
        // Method windows contain receiver or NO_SELF at B and explicit args at B+1.
        let caller = make_function(&mut vm, &unit);
        assert_eq!(
            invoke(&mut vm, caller, &[add, int(20), int(22)], &[]).expect("receiver call"),
            int(42)
        );
        let identity = make_function(
            &mut vm,
            &function_unit(
                "identity",
                &["x"],
                vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
            ),
        );
        let identity = identity.value(&vm.rt);
        assert_eq!(
            invoke(&mut vm, caller, &[identity, Value::NO_SELF, int(42)], &[])
                .expect("NO_SELF call"),
            int(42)
        );
        assert_eq!(vm.rt.th.depth, 0);
    }
}

#[test]
fn failed_binding_does_not_overwrite_the_destination() {
    let mut vm = start(config(Driver::Match, true, true));
    let callee = make_function(
        &mut vm,
        &function_unit(
            "needs_x",
            &["x"],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
        ),
    );
    let callee = callee.value(&vm.rt);
    let mut unit = function_unit(
        "caller",
        &["f"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::aj(Op::LOAD_SMALLINT, 1, 123),
            Ins::ad(Op::MOVE, 6, 0),
            Ins::abc(Op::CALL, 1, 8, 0),
            Ins::x(0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.framesize = 10;
    unit.sites.call.push(CallSite { kwnames: None });
    unit.exceptions.push(ExceptionEntry {
        start: 3,
        end: 5,
        target: 5,
        exc_dst: 2,
    });
    let caller = make_function(&mut vm, &unit);
    assert_eq!(
        invoke(&mut vm, caller, &[callee], &[]).expect("caught binding error"),
        int(123)
    );
    unit.exceptions.clear();
    let caller = make_function(&mut vm, &unit);
    assert_eq!(
        invoke(&mut vm, caller, &[callee], &[]).expect_err("binding failure"),
        "TypeError: needs_x() missing 1 required positional argument: 'x'"
    );
}

#[test]
fn make_function_reads_flag_order_and_preserves_closure_order() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, true));
        let mut child = function_unit(
            "child",
            &["x", "y"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::CELL_REF, 2, 0),
                Ins::ad(Op::RETURN, 2, 0),
            ],
        );
        child.argcount = 1;
        child.kwonly = 1;
        child
            .names
            .extend(["Z", "a", "b"].into_iter().map(Into::into));
        child.cells = (0..3)
            .map(|index| CellDesc {
                name: NameIdx::new(index + 2),
                source: CellSource::Closure(index),
                constant: false,
            })
            .collect();
        let mut unit = function_unit(
            "maker",
            &[
                "defaults",
                "kwdefaults",
                "annotate",
                "type_params",
                "Z",
                "a",
                "b",
            ],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::abc(Op::MAKE_FUNCTION, 0, 0, 1),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        );
        unit.children.push(child);
        unit.consts = vec![
            Constant::Code(0),
            Constant::Function(FunctionSpec {
                inputs: FunctionInputs::DEFAULTS
                    | FunctionInputs::KWDEFAULTS
                    | FunctionInputs::ANNOTATE
                    | FunctionInputs::TYPE_PARAMS,
                base: 0,
                cells: 3,
                env: None,
            }),
        ];
        let maker = make_function(&mut vm, &unit);
        let defaults = tuple::from_slice(&mut vm.rt, &[int(4)]).expect("defaults");
        let kwdefaults = dict::new(&mut vm.rt).expect("kwdefaults");
        dict_put(&mut vm, kwdefaults, "y", int(5));
        let annotate = make_function(
            &mut vm,
            &function_unit(
                "annotations",
                &["format"],
                vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
            ),
        );
        let annotate = annotate.value(&vm.rt);
        let type_params = tuple::from_slice(&mut vm.rt, &[int(7)]).expect("type parameters");
        let z = cell::new(&mut vm.rt, int(10)).expect("Z");
        let a = cell::new(&mut vm.rt, int(20)).expect("a");
        let b = cell::new(&mut vm.rt, int(30)).expect("b");
        let inputs = [
            defaults,
            kwdefaults,
            annotate,
            type_params,
            z.value(&vm.rt),
            a.value(&vm.rt),
            b.value(&vm.rt),
        ];
        let value = invoke(&mut vm, maker, &inputs, &[]).expect("make function");
        let function = Gc::<Function>::exact(value).expect("function");
        assert_eq!(function.defaults(), defaults);
        assert_eq!(function.kwdefaults(), kwdefaults);
        assert_eq!(function.field(FunctionField::Annotate), annotate);
        assert_eq!(function.field(FunctionField::TypeParams), type_params);
        assert_eq!(function.globals(), maker.globals());
        assert_eq!(function.builtins(), maker.builtins());
        let closure = Gc::<Tuple>::exact(function.closure()).expect("closure");
        assert_eq!(
            (
                tuple::item(closure, 0),
                tuple::item(closure, 1),
                tuple::item(closure, 2)
            ),
            (inputs[4], inputs[5], inputs[6])
        );
        assert_eq!(
            invoke(&mut vm, function, &[], &[]).expect("closure reference"),
            inputs[4]
        );
    }
}

#[test]
fn make_cell_keep_empty_and_slot_references() {
    let mut vm = start(config(Driver::Threaded, false, true));
    let mut unit = function_unit(
        "cell_maker",
        &["x"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::MAKE_CELL, 0, 1),
            Ins::ad(Op::CELL_REF, 1, 0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.cells.push(CellDesc {
        name: NameIdx::new(0),
        source: CellSource::Slot(0),
        constant: false,
    });
    let maker = make_function(&mut vm, &unit);
    let value = invoke(&mut vm, maker, &[int(42)], &[]).expect("cell");
    assert_eq!(
        Gc::<ClosureCell>::downcast(value).expect("cell").get(),
        int(42)
    );
    unit.code[1] = Ins::ad(Op::MAKE_CELL, 0, 0);
    let maker = make_function(&mut vm, &unit);
    let value = invoke(&mut vm, maker, &[int(42)], &[]).expect("empty cell");
    assert!(Gc::<ClosureCell>::downcast(value).expect("cell").is_empty());
}

#[test]
fn load_build_class_ignores_globals_and_has_its_special_missing_message() {
    let mut vm = start(config(Driver::Match, false, true));
    let mut unit = function_unit(
        "load",
        &[],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::LOAD_BUILD_CLASS, 0, 0),
            Ins::ad(Op::RETURN, 0, 0),
        ],
    );
    unit.names.push("__build_class__".into());
    unit.sites.global.push(NameIdx::new(0));
    let function = make_function(&mut vm, &unit);
    dict_put(&mut vm, function.globals(), "__build_class__", int(11));
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    set(&mut vm, function, FunctionField::Builtins, builtins);
    assert_eq!(
        invoke(&mut vm, function, &[], &[]).expect_err("missing builtin"),
        "NameError: __build_class__ not found"
    );
    dict_put(&mut vm, builtins, "__build_class__", int(42));
    assert_eq!(
        invoke(&mut vm, function, &[], &[]).expect("builtin"),
        int(42)
    );
}

#[test]
fn dict_merge_duplicates_and_nonmapping_errors_use_the_callables_name() {
    let mut vm = start(config(Driver::Match, false, true));
    callables::install(&mut vm).expect("callable attributes");
    let f = make_function(
        &mut vm,
        &function_unit(
            "f",
            &[],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
        ),
    );
    let f = f.value(&vm.rt);
    let merge = make_function(
        &mut vm,
        &function_unit(
            "merge",
            &["f", "target", "source"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::MOVE, 3, 0),
                Ins::ad(Op::MOVE, 6, 1),
                Ins::ad(Op::DICT_MERGE, 6, 2),
                Ins::ad(Op::RETURN, 6, 0),
            ],
        ),
    );
    let target = dict::new(&mut vm.rt).expect("target");
    let source = dict::new(&mut vm.rt).expect("source");
    dict_put(&mut vm, target, "x", int(1));
    dict_put(&mut vm, source, "x", int(2));
    assert_eq!(
        invoke(&mut vm, merge, &[f, target, source], &[]).expect_err("duplicate"),
        "TypeError: f() got multiple values for keyword argument 'x'"
    );
    assert_eq!(
        invoke(&mut vm, merge, &[f, target, int(3)], &[]).expect_err("nonmapping"),
        "TypeError: Value after ** must be a mapping, not int"
    );
}

fn build_class_builtin(rt: &mut Rt, _this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    // SAFETY: this native function is installed only in a VM runtime.
    class::build_class(unsafe { VmThread::from_rt(rt) }, args, names)
}

static BUILD_CLASS: MethodDef =
    MethodDef::method("__build_class__", NativeFn::Keywords(build_class_builtin));

/// Source-based tests below also require packages A (data), C (access), and D for `raise`.
fn source_vm(source: &str) -> (support::TestVm, Value) {
    let mut vm = start(config(Driver::Match, false, true));
    callables::install(&mut vm).expect("callable attributes");
    class::install(&mut vm).expect("super support");
    let builtins = dict::new(&mut vm.rt).expect("builtins");
    vm.set_builtins(builtins);
    for (name, ty) in [
        ("object", BuiltinType::Object),
        ("type", BuiltinType::Type),
        ("super", BuiltinType::Super),
        ("int", BuiltinType::Int),
        ("str", BuiltinType::Str),
        ("dict", BuiltinType::Dict),
        ("tuple", BuiltinType::Tuple),
        ("classmethod", BuiltinType::ClassMethod),
        ("staticmethod", BuiltinType::StaticMethod),
        ("property", BuiltinType::Property),
        ("TypeError", BuiltinType::TypeError),
        ("ValueError", BuiltinType::ValueError),
        ("AttributeError", BuiltinType::AttributeError),
    ] {
        let value = vm.rt.ty(ty).value(&vm.rt);
        dict_put(&mut vm, builtins, name, value);
    }
    let build =
        descr::new_native_function(&mut vm.rt, &BUILD_CLASS, Value::NONE).expect("build_class");
    dict_put(&mut vm, builtins, "__build_class__", build);
    let globals = dict::new(&mut vm.rt).expect("globals");
    let name = intern::intern_static(&mut vm.rt, "test").expect("module name");
    dict_put(&mut vm, globals, "__name__", name);
    dict_put(&mut vm, globals, "__builtins__", builtins);
    let unit = vm::source::compile(
        &mut vm,
        source.as_bytes(),
        "<calls-test>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile source: {}", describe_pending(&mut vm)));
    let code = vm.load_code(&unit).expect("load compiled code");
    let function = function::new(&mut vm, code, globals, builtins).expect("module function");
    call::run_with_locals(&mut vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", describe_pending(&mut vm)));
    (vm, globals)
}

#[test]
fn source_closures_defaults_and_annotations_match_cpython() {
    let (mut vm, globals) = source_vm(
        "def outer(z,a):\n b=30\n def f(x=4,*,y=5):\n  return z+a+b+x+y\n return f\nf=outer(1,2)\nresult=(f(),f(6,y=7),f.__code__.co_freevars,f.__defaults__,f.__kwdefaults__)\n",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(
        repr_of(&mut vm, result),
        "(42, 46, ('a', 'b', 'z'), (4,), {'y': 5})"
    );
    let (mut vm, globals) = source_vm(
        "def f(x:int)->str:pass\nfirst=f.__annotations__\nf.__annotations__={'replacement':1}\none=f.__annotate__\nf.__annotate__=lambda format:{'format':format}\ntwo=f.__annotations__\nf.__annotate__=None\nthree=f.__annotations__\nresult=(first,one,two,three)\n",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(
        repr_of(&mut vm, result),
        "({'x': <class 'int'>, 'return': <class 'str'>}, None, {'format': 1}, {'format': 1})"
    );
}

#[test]
fn mro_entries_prepare_body_and_metaclass_forward_keywords_in_order() {
    let (mut vm, globals) = source_vm(
        "events=[]\nclass Meta(type):\n @classmethod\n def __prepare__(m,name,bases,**kw):\n  events.append(('prepare',name,kw))\n  return {}\n def __new__(m,name,bases,ns,**kw):\n  events.append(('new',name,kw))\n  return type.__new__(m,name,bases,ns)\nclass Base:pass\nclass Alias:\n def __mro_entries__(self,bases):\n  events.append(('mro',bases[0] is self))\n  return (Base,)\nalias=Alias()\nclass C(alias,metaclass=Meta,flag=7):\n events.append(('body',))\nresult=(events,C.__bases__==(Base,),C.__orig_bases__==(alias,))\n",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(
        repr_of(&mut vm, result),
        "([('mro', True), ('prepare', 'C', {'flag': 7}), ('body',), ('new', 'C', {'flag': 7})], True, True)"
    );
}

#[test]
fn zero_argument_super_and_its_four_frame_errors() {
    let (mut vm, globals) = source_vm(
        "class A:\n def f(self):return 20\nclass B(A):\n def f(self):return super().f()+2\n def g(self):return super()\nresult=(B().f(),B.f.__closure__[0].cell_contents is B)\ndef noargs():return super()\ndef missing(x):return super()\ndef deleted(x):\n del x\n return super()\n",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(repr_of(&mut vm, result), "(22, True)");
    for (name, args, message) in [
        ("noargs", &[][..], "RuntimeError: super(): no arguments"),
        (
            "missing",
            &[int(1)][..],
            "RuntimeError: super(): __class__ cell not found",
        ),
        (
            "deleted",
            &[int(1)][..],
            "RuntimeError: super(): arg[0] deleted",
        ),
    ] {
        let function = dict_get(&mut vm, globals, name);
        assert!(call::call_value(&mut vm, function, args, Value::NONE).is_err());
        assert_eq!(describe_pending(&mut vm), message);
    }
    let class = dict_get(&mut vm, globals, "B");
    let method = attr(&mut vm, class, "g");
    let closure = attr(&mut vm, method, "__closure__");
    let closure = Gc::<Tuple>::exact(closure).expect("closure");
    let cell = Gc::<ClosureCell>::downcast(tuple::item(closure, 0)).expect("class cell");
    cell::set(&vm.rt, cell, Value::UNBOUND);
    assert!(call::call_value(&mut vm, method, &[int(1)], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "RuntimeError: super(): empty __class__ cell"
    );
    // `super().f()` loads the cell itself (LOAD_SUPER_METHOD's window), as CPython does.
    let method = attr(&mut vm, class, "f");
    assert!(call::call_value(&mut vm, method, &[int(1)], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "NameError: cannot access free variable '__class__' where it is not associated with a \
         value in enclosing scope"
    );
}

#[test]
fn classcell_and_metaclass_conflict_errors_match_cpython() {
    let (mut vm, globals) = source_vm(
        "class LeftMeta(type):pass\nclass RightMeta(type):pass\nclass Left(metaclass=LeftMeta):pass\nclass Right(metaclass=RightMeta):pass\ndef conflict():\n class Child(Left,Right):pass\nclass Drop(type):\n def __new__(m,n,b,ns):\n  ns.pop('__classcell__',None)\n  return type.__new__(m,n,b,ns)\ndef dropped():\n class C(metaclass=Drop):\n  def f(self):return __class__\n",
    );
    for (name, message) in [
        (
            "conflict",
            "TypeError: metaclass conflict: the metaclass of a derived class must be a (non-strict) subclass of the metaclasses of all its bases",
        ),
        (
            "dropped",
            "RuntimeError: __class__ not set defining 'C' as <class 'test.dropped.<locals>.C'>. Was __classcell__ propagated to type.__new__?",
        ),
    ] {
        let function = dict_get(&mut vm, globals, name);
        assert!(call::call_value(&mut vm, function, &[], Value::NONE).is_err());
        assert_eq!(describe_pending(&mut vm), message);
    }
}

#[test]
fn class_protocol_rejections_and_type_new_hooks_are_not_duplicated() {
    let (mut vm, globals) = source_vm(
        "class Alias:\n def __mro_entries__(self,bases):return []\ndef badbase():\n class C(Alias()):pass\nclass Prep(type):\n @classmethod\n def __prepare__(*args):return 3\ndef badprepare():\n class C(metaclass=Prep):pass\nclass Wrong(type):\n def __new__(m,n,b,ns):\n  cell=ns['__classcell__']\n  cls=type.__new__(m,n,b,ns)\n  cell.cell_contents=42\n  return cls\ndef wrongcell():\n class C(metaclass=Wrong):\n  def f(self):return __class__\ndef noncell():\n class C:__classcell__=3\nevents=[]\nclass Descriptor:\n def __set_name__(self,owner,name):events.append(('set_name',name))\nclass Base:\n def __init_subclass__(cls,flag=0,**kw):events.append(('init_subclass',flag))\nclass C(Base,flag=7):x=Descriptor()\n",
    );
    for (name, expected) in [
        ("badbase", "TypeError: __mro_entries__ must return a tuple"),
        (
            "badprepare",
            "TypeError: Prep.__prepare__() must return a mapping, not int",
        ),
        (
            "wrongcell",
            "TypeError: __class__ set to 42 defining 'C' as <class 'test.wrongcell.<locals>.C'>",
        ),
        (
            "noncell",
            "TypeError: __classcell__ must be a nonlocal cell, not <class 'int'>",
        ),
    ] {
        let function = dict_get(&mut vm, globals, name);
        assert!(call::call_value(&mut vm, function, &[], Value::NONE).is_err());
        assert_eq!(describe_pending(&mut vm), expected);
    }
    let events = dict_get(&mut vm, globals, "events");
    assert_eq!(
        repr_of(&mut vm, events),
        "[('set_name', 'x'), ('init_subclass', 7)]"
    );
}

#[test]
fn slot_refresh_preserves_c3_precedence_and_nonexact_string_names() {
    let (mut vm, globals) = source_vm(
        r"
class Root:
    def __add__(self, other): return 'root'
class L1(Root): pass
class L2(L1): pass
class R1(Root):
    def __add__(self, other): return 'right'
class Leaf(L2, R1): pass
before = L2() + 1, Leaf() + 1
del R1.__add__
after = Leaf() + 1

class Key(str): pass
Mixed = type('Mixed', (Root,), {Key('__add__'): lambda self, other: 'mixed'})
result = before, after, Mixed() + 1
",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(
        repr_of(&mut vm, result),
        "(('root', 'right'), 'root', 'mixed')"
    );
}

#[test]
fn set_name_hooks_see_the_snapshot_even_when_they_mutate_the_class() {
    let (mut vm, globals) = source_vm(
        r"
events = []
class Hook:
    def __set_name__(self, owner, name):
        events.append(name)
        if name == 'first':
            owner.second = 'replaced'
            owner.third = Hook()
class HasHooks:
    first = Hook()
    second = Hook()
result = events, HasHooks.second
",
    );
    let result = dict_get(&mut vm, globals, "result");
    assert_eq!(
        repr_of(&mut vm, result),
        "(['first', 'second'], 'replaced')"
    );
}

#[test]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "the literal is Python source under test"
)]
fn keyword_mapping_checks_duplicates_before_fetching_again_or_validating_strings() {
    let (mut vm, globals) = source_vm(
        "events=[]\ndef consume(**kw):return kw\nclass Mapping:\n def keys(self):\n  events.append('keys')\n  return ('x','x')\n def __getitem__(self,key):\n  events.append(('get',key))\n  return 1\ndef duplicate():return consume(**Mapping())\ndef nonstring_duplicate():return consume(**{1:2},**{1:3})\ndef nonstring():return consume(**{1:2})\n",
    );
    for (name, expected) in [
        (
            "duplicate",
            "TypeError: test.consume() got multiple values for keyword argument 'x'",
        ),
        (
            "nonstring_duplicate",
            "TypeError: test.consume() got multiple values for keyword argument '1'",
        ),
        ("nonstring", "TypeError: keywords must be strings"),
    ] {
        let function = dict_get(&mut vm, globals, name);
        assert!(call::call_value(&mut vm, function, &[], Value::NONE).is_err());
        assert_eq!(describe_pending(&mut vm), expected);
    }
    let events = dict_get(&mut vm, globals, "events");
    assert_eq!(repr_of(&mut vm, events), "['keys', ('get', 'x')]");
}

fn collected(vm: &mut VmThread, iterator: Value) -> Value {
    let tuple_type = vm.rt.ty(BuiltinType::Tuple).value(&vm.rt);
    call::call_value(vm, tuple_type, &[iterator], Value::NONE).expect("collect iterator")
}

#[test]
fn code_tables_are_derived_without_private_specs_or_lost_parameter_cells() {
    let mut vm = start(config(Driver::Match, false, true));
    callables::install(&mut vm).expect("attributes");
    let mut unit = function_unit(
        "f",
        &["x"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::MAKE_CELL, 0, 1),
            Ins::abc(Op::MAKE_FUNCTION, 1, 0, 1),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.children.push(function_unit(
        "child",
        &[],
        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
    ));
    unit.consts = vec![
        Constant::Code(0),
        Constant::Function(FunctionSpec {
            inputs: FunctionInputs::empty(),
            base: 2,
            cells: 0,
            env: None,
        }),
        Constant::None,
    ];
    unit.cells.push(CellDesc {
        name: NameIdx::new(0),
        source: CellSource::Slot(0),
        constant: false,
    });
    let function = make_function(&mut vm, &unit);
    let value = function.code().value(&vm.rt);
    let varnames = attr(&mut vm, value, "co_varnames");
    let cellvars = attr(&mut vm, value, "co_cellvars");
    assert_eq!(repr_of(&mut vm, varnames), "('x',)");
    assert_eq!(repr_of(&mut vm, cellvars), "('x',)");
    assert_eq!(attr(&mut vm, value, "co_nlocals"), int(1));
    let constants = attr(&mut vm, value, "co_consts");
    let constants = Gc::<Tuple>::exact(constants).expect("constants");
    assert_eq!(tuple::len(constants), 2, "private function spec is omitted");
    assert!(Gc::<vm::code::Code>::downcast(tuple::item(constants, 0)).is_some());
    assert_eq!(tuple::item(constants, 1), Value::NONE);
    let positions = attr(&mut vm, value, "co_positions");
    let positions =
        call::call_value(&mut vm, positions, &[], Value::NONE).expect("position iterator");
    let positions = collected(&mut vm, positions);
    assert_eq!(
        repr_of(&mut vm, positions),
        "((1, 1, 0, 0), (1, 1, 0, 0), (1, 1, 0, 0), (1, 1, 0, 0))"
    );
    let lines = attr(&mut vm, value, "co_lines");
    let lines = call::call_value(&mut vm, lines, &[], Value::NONE).expect("line iterator");
    let lines = collected(&mut vm, lines);
    assert_eq!(repr_of(&mut vm, lines), "((0, 8, 1),)");
}

#[test]
fn code_linetable_encodes_shown_positions() {
    let mut vm = start(config(Driver::Match, false, true));
    callables::install(&mut vm).expect("attributes");
    let mut words = vec![Ins::ad(Op::ENTER, 0, 0)];
    words.extend([Ins::ad(Op::NOP, 0, 0); 6]);
    words.extend(Ins::wide_aj(Op::LOAD_SMALLINT, 0, 100_000));
    words.extend([
        Ins::aj(Op::JMP, 0, 1),
        Ins::ad(Op::NOP, 0, 0),
        Ins::ad(Op::RETURN_NONE, 0, 0),
    ]);
    let mut unit = function_unit("metadata", &[], words);
    unit.positions = vec![
        PositionEntry {
            pc: 0,
            location: Location::MODULE_PROLOGUE,
        },
        PositionEntry {
            pc: 1,
            location: Location {
                line: 100,
                end_line: 102,
                col: 130,
                end_col: 200,
            },
        },
        PositionEntry {
            pc: 9,
            location: Location::NONE,
        },
        PositionEntry {
            pc: 11,
            location: Location::line(3),
        },
    ];
    let code = make_function(&mut vm, &unit).code().value(&vm.rt);
    let table = attr(&mut vm, code, "co_linetable");
    let table = Gc::<objects::bytes::Bytes>::downcast(table).expect("co_linetable is bytes");
    assert_eq!(
        objects::bytes::as_bytes(&table),
        &[
            0xf0, 3, 1, 1, 1, // Module prologue: (0, 1, 0, 0), relative to first line 1.
            0xf7, 72, 3, 2, 67, 2, 73, 3, // First eight words at (100, 102, 130, 200).
            0xf0, 0, 2, 67, 2, 73, 3,    // Ninth word: the positionless JMP inherits its span.
            0xf8, // NOP with no location; the last encoded line is still 100.
            0xf0, 67, 3, 0, 1, 1, // Return on line 3: signed delta -97.
        ],
    );
}

#[test]
fn opaque_bytecode_attributes_keep_code_identity() {
    for (driver, step) in MODES {
        let mut vm = start(config(driver, step, true));
        callables::install(&mut vm).expect("attributes");
        let unit = function_unit(
            "metadata",
            &["x"],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
        );
        let function = make_function(&mut vm, &unit);
        let value = function.code().value(&vm.rt);
        let other = make_function(&mut vm, &unit).code().value(&vm.rt);
        let hash = objects::hashing::hash(&mut vm.rt, value).expect("identity hash");

        // `co_code` is x2's opaque bytecode (ADR 0011): CPython `NOP` units carrying the
        // canonical words, equal for code objects that execute the same way.
        let co_code = attr(&mut vm, value, "co_code");
        let bytes = Gc::<objects::bytes::Bytes>::downcast(co_code).expect("co_code is bytes");
        let raw = objects::bytes::as_bytes(&bytes).to_vec();
        assert!(raw.len() % 2 == 0 && raw.iter().step_by(2).all(|&op| op == 25));
        let tag: Vec<u8> = raw.iter().skip(1).step_by(2).take(4).copied().collect();
        assert_eq!(tag, b"x2w\x02");
        for (code, name) in [(value, "_co_code_adaptive"), (other, "co_code")] {
            let same = attr(&mut vm, code, name);
            let same = Gc::<objects::bytes::Bytes>::downcast(same).expect("bytes");
            assert_eq!(objects::bytes::as_bytes(&same), raw.as_slice());
        }
        // `_varname_from_oparg` numbers the variables in CPython's fast-locals-plus order
        // (ADR 0094); past the last one it raises as CPython's tuple lookup does.
        let method = attr(&mut vm, value, "_varname_from_oparg");
        let name = call::call_value(&mut vm, method, &[int(0)], Value::NONE).expect("x");
        assert_eq!(text(name), "x");
        assert!(call::call_value(&mut vm, method, &[int(1)], Value::NONE).is_err());
        assert_eq!(
            describe_pending(&mut vm),
            "IndexError: tuple index out of range"
        );
        // CPython 3.15 removed `co_lnotab`.
        let key = intern::intern_static(&mut vm.rt, "co_lnotab").expect("legacy table name");
        assert!(attribute::getattr(&mut vm.rt, value, key).is_err());
        assert_eq!(
            describe_pending(&mut vm),
            "AttributeError: 'code' object has no attribute 'co_lnotab'"
        );

        assert_eq!(text(attr(&mut vm, value, "co_name")), "metadata");
        assert_eq!(attr(&mut vm, value, "co_argcount"), int(1));
        assert_eq!(attr(&mut vm, value, "co_nlocals"), int(1));
        assert_eq!(attr(&mut vm, value, "co_stacksize"), int(9));
        assert_eq!(
            compare::rich_compare(&mut vm.rt, value, value, objects::RichOp::Eq)
                .expect("same code"),
            Value::TRUE
        );
        // Code objects compare by fields, as in CPython: two loads of one unit are equal and
        // hash alike.
        assert_eq!(
            compare::rich_compare(&mut vm.rt, value, other, objects::RichOp::Eq)
                .expect("equal code"),
            Value::TRUE
        );
        assert_eq!(
            objects::hashing::hash(&mut vm.rt, value).expect("hash after access"),
            hash
        );
        assert_eq!(
            objects::hashing::hash(&mut vm.rt, other).expect("hash of the equal code"),
            hash
        );
        let dictionary = dict::new(&mut vm.rt).expect("code-key dict");
        let dictionary = Gc::<Dict>::downcast(dictionary).expect("dict");
        dict::setitem(&mut vm.rt, dictionary, value, int(42)).expect("code is a valid key");
        assert_eq!(
            dict::getitem(&mut vm.rt, dictionary, value).expect("retrieve code key"),
            int(42)
        );
    }
}

#[test]
fn writable_code_checks_closure_count_and_annotations_deletions_clear_producers() {
    let (mut vm, globals) = source_vm(
        "def outer(x):\n def inner():return x\n return inner\ndef f():pass\ng=outer(7)\ndef annotations(format):return {'format':format}\n",
    );
    let f = dict_get(&mut vm, globals, "f");
    let g = dict_get(&mut vm, globals, "g");
    let code = attr(&mut vm, g, "__code__");
    let key = intern::intern_static(&mut vm.rt, "__code__").expect("code name");
    assert!(attribute::setattr(&mut vm.rt, f, key, code).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "ValueError: f() requires a code object with 0 free vars, not 1"
    );
    let replacement = make_function(
        &mut vm,
        &function_unit(
            "replacement",
            &[],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::aj(Op::LOAD_SMALLINT, 0, 42),
                Ins::ad(Op::RETURN, 0, 0),
            ],
        ),
    );
    let code = replacement.code().value(&vm.rt);
    put_attr(&mut vm, f, "__code__", code);
    assert_eq!(
        call::call_value(&mut vm, f, &[], Value::NONE).expect("replaced code"),
        int(42)
    );
    let producer = dict_get(&mut vm, globals, "annotations");
    put_attr(&mut vm, f, "__annotate__", producer);
    let annotations = attr(&mut vm, f, "__annotations__");
    assert_eq!(repr_of(&mut vm, annotations), "{'format': 1}");
    let key = intern::intern_static(&mut vm.rt, "__annotations__").expect("annotations name");
    attribute::delattr(&mut vm.rt, f, key).expect("delete annotations");
    assert_eq!(attr(&mut vm, f, "__annotate__"), Value::NONE);
    let annotations = attr(&mut vm, f, "__annotations__");
    assert_eq!(repr_of(&mut vm, annotations), "{}");
    let key = intern::intern_static(&mut vm.rt, "__annotate__").expect("annotate name");
    assert!(attribute::delattr(&mut vm.rt, f, key).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: __annotate__ cannot be deleted"
    );
}

#[test]
fn callable_attributes_mutation_and_cell_contents_are_python_visible() {
    let mut vm = start(config(Driver::Match, false, true));
    callables::install(&mut vm).expect("attributes");
    let f = make_function(
        &mut vm,
        &function_unit(
            "f",
            &["x"],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
        ),
    );
    let f_value = f.value(&vm.rt);
    let defaults = tuple::from_slice(&mut vm.rt, &[int(42)]).expect("defaults");
    let previous = f.version();
    put_attr(&mut vm, f_value, "__defaults__", defaults);
    assert_ne!(f.version(), previous);
    assert_eq!(
        invoke(&mut vm, f, &[], &[]).expect("updated default"),
        int(42)
    );
    for (name, message) in [
        (
            "__defaults__",
            "TypeError: __defaults__ must be set to a tuple object",
        ),
        (
            "__kwdefaults__",
            "TypeError: __kwdefaults__ must be set to a dict object",
        ),
        (
            "__name__",
            "TypeError: __name__ must be set to a string object",
        ),
        (
            "__qualname__",
            "TypeError: __qualname__ must be set to a string object",
        ),
        (
            "__annotations__",
            "TypeError: __annotations__ must be set to a dict object",
        ),
        (
            "__annotate__",
            "TypeError: __annotate__ must be callable or None",
        ),
        (
            "__type_params__",
            "TypeError: __type_params__ must be set to a tuple",
        ),
        (
            "__code__",
            "TypeError: __code__ must be set to a code object",
        ),
        ("__globals__", "AttributeError: readonly attribute"),
    ] {
        let key = intern::intern_static(&mut vm.rt, name).expect("name");
        assert!(attribute::setattr(&mut vm.rt, f_value, key, int(3)).is_err());
        assert_eq!(describe_pending(&mut vm), message);
    }
    put_attr(&mut vm, f_value, "__wrapped__", int(99));
    assert_eq!(attr(&mut vm, f_value, "__wrapped__"), int(99));
    let dictionary = attr(&mut vm, f_value, "__dict__");
    assert_eq!(dict_get(&mut vm, dictionary, "__wrapped__"), int(99));
    let code = attr(&mut vm, f_value, "__code__");
    assert_eq!(text(attr(&mut vm, code, "co_name")), "f");
    let varnames = attr(&mut vm, code, "co_varnames");
    assert_eq!(repr_of(&mut vm, varnames), "('x',)");
    let cell_type = vm.rt.ty(BuiltinType::Cell).value(&vm.rt);
    let empty = call::call_value(&mut vm, cell_type, &[], Value::NONE).expect("empty cell");
    let key = intern::intern_static(&mut vm.rt, "cell_contents").expect("contents");
    assert!(attribute::getattr(&mut vm.rt, empty, key).is_err());
    assert_eq!(describe_pending(&mut vm), "ValueError: Cell is empty");
    attribute::setattr(&mut vm.rt, empty, key, int(7)).expect("set cell");
    assert_eq!(
        attribute::getattr(&mut vm.rt, empty, key).expect("contents"),
        int(7)
    );
    let full = call::call_value(&mut vm, cell_type, &[int(9)], Value::NONE).expect("full cell");
    assert_eq!(
        compare::rich_compare(&mut vm.rt, empty, full, objects::RichOp::Lt)
            .expect("compare contents"),
        Value::TRUE
    );
    attribute::delattr(&mut vm.rt, empty, key).expect("empty cell again");
    assert_eq!(
        compare::rich_compare(&mut vm.rt, empty, full, objects::RichOp::Lt)
            .expect("empty sorts first"),
        Value::TRUE
    );
}

#[test]
fn machine_code_images_are_the_functions_made_for_each_layout() {
    // The JIT builds a function in place from `function::image`: word for word what
    // `try_new` makes, 80 bytes for JavaScript code and 120 with the tail otherwise.
    for (flags, bytes) in [(CodeFlags::empty(), 120), (CodeFlags::JS, 80)] {
        let mut vm = start(config(MODES[0].0, MODES[0].1, false));
        let mut unit = function_unit(
            "made",
            &["x"],
            vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN, 0, 0)],
        );
        unit.flags |= flags;
        // The first function refills the size class's grant `try_new` takes from.
        let code = make_function(&mut vm, &unit).code();
        let globals = dict::new(&mut vm.rt).expect("dict");
        let image = function::image(code, globals, globals).expect("no docstring");
        let made = function::try_new(&mut vm, code, globals, globals).expect("a granted slot");
        assert_eq!(function::is_compact(&code), flags == CodeFlags::JS);
        assert_eq!(8 * (2 + image.len()), bytes);
        assert_eq!(objects::typeops::allocation_size(&vm.rt, made.value(&vm.rt)), bytes);
        // SAFETY: the function's allocation, after its header.
        let words = unsafe { core::slice::from_raw_parts(made.as_ptr().cast::<u64>().add(2), image.len()) };
        assert_eq!(words, image.as_slice());
        // Members a compact function has no word for read as a full function's do.
        assert!(made.defaults().is_none() && made.kwdefaults().is_none());
        assert_eq!(function::field_value(&vm.rt, made, FunctionField::Module), Value::NONE);
    }
}
