//! Expectations recorded from CPython 3.14.6; the importer regression supplies minimal
//! builtins explicitly, and all other tests need no builtins installation.
mod support;

use abi::{Ins, Op, Value};
use compiler::{ClassPattern, Constant, NameIdx};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, call,
    container, descr, hashing, instance, intern, typeops,
};
use support::{
    MODES, config, describe_pending, function_unit, int, invoke, make_function, repr_of,
    start_vm as start,
};
use vm::{VmThread, template};

fn run_unary(vm: &mut VmThread, op: Op, value: Value) -> Result<Value, String> {
    let unit = function_unit(
        "unary",
        &["subject"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(op, 1, 0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    let f = make_function(vm, &unit);
    invoke(vm, f, &[value], &[])
}

fn run_keys(vm: &mut VmThread, subject: Value, keys: Value) -> Result<Value, String> {
    let unit = function_unit(
        "keys",
        &["subject", "keys"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::MATCH_KEYS, 2, 0, 1),
            Ins::ad(Op::RETURN, 2, 0),
        ],
    );
    let f = make_function(vm, &unit);
    invoke(vm, f, &[subject, keys], &[])
}

fn run_class(
    vm: &mut VmThread,
    subject: Value,
    class: Value,
    positional: u32,
    keywords: &[&str],
) -> Result<Value, String> {
    let mut unit = function_unit(
        "class",
        &["subject", "class"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::MATCH_CLASS, 2, 0, 1),
            Ins::x(0),
            Ins::ad(Op::RETURN, 2, 0),
        ],
    );
    let mut indices = Vec::new();
    for name in keywords {
        indices.push(NameIdx::new(unit.names.len() as u32));
        unit.names.push((*name).into());
    }
    unit.consts.push(Constant::ClassPattern(ClassPattern {
        positional,
        keywords: indices.into(),
    }));
    let f = make_function(vm, &unit);
    invoke(vm, f, &[subject, class], &[])
}

fn class(vm: &mut VmThread, base: Value, namespace: Value) -> Value {
    let metatype = vm.rt.ty(BuiltinType::Type);
    class_with_metatype(vm, base, namespace, metatype)
}

fn class_with_metatype(
    vm: &mut VmThread,
    base: Value,
    namespace: Value,
    metatype: Gc<Type>,
) -> Value {
    let name = intern::intern_static(&mut vm.rt, "C").expect("name");
    let bases = tuple::from_slice(&mut vm.rt, &[base]).expect("bases");
    typeops::new_class(
        &mut vm.rt,
        metatype,
        Gc::<Str>::downcast(name).unwrap(),
        Gc::<Tuple>::exact(bases).unwrap(),
        Gc::<Dict>::exact(namespace).unwrap(),
        &[],
        Value::NONE,
    )
    .expect("class")
}

fn set(rt: &mut Rt, namespace: Value, name: &'static str, value: Value) {
    let key = intern::intern_static(rt, name).expect("name");
    dict::setitem(rt, Gc::<Dict>::exact(namespace).unwrap(), key, value).expect("set");
}

fn template_types(vm: &mut VmThread) -> (Value, Value) {
    template::install(vm).expect("template install");
    let empty = vm.rt.shared().consts.empty_str;
    let strings = tuple::from_slice(&mut vm.rt, &[empty]).expect("strings");
    let t = template::new_template(&mut vm.rt, strings, &[]).expect("template");
    let i = template::new_interpolation(&mut vm.rt, int(0), empty, Value::NONE, empty)
        .expect("interpolation");
    (
        vm.rt.type_of(t).value(&vm.rt),
        vm.rt.type_of(i).value(&vm.rt),
    )
}

#[test]
fn flags_and_length_use_the_type_protocol() {
    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        let list = objects::list::from_slice(&mut vm.rt, &[int(1), int(2)]).unwrap();
        let mapping = dict::new(&mut vm.rt).unwrap();
        let text = string::from_str(&mut vm.rt, "abc").unwrap();
        let bytes = objects::bytes::from_bytes(&mut vm.rt, b"abc").unwrap();
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, list),
            Ok(Value::TRUE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, text),
            Ok(Value::FALSE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, bytes),
            Ok(Value::FALSE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_MAPPING, mapping),
            Ok(Value::TRUE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_MAPPING, list),
            Ok(Value::FALSE)
        );
        assert_eq!(run_unary(&mut vm, Op::GET_LEN, list), Ok(int(2)));
        assert_eq!(
            run_unary(&mut vm, Op::GET_LEN, int(2)).unwrap_err(),
            "TypeError: object of type 'int' has no len()"
        );
        let ns = dict::new(&mut vm.rt).unwrap();
        let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
        let cls = class(&mut vm, object, ns);
        let cls = Gc::<Type>::downcast(cls).unwrap();
        let ns = dict::new(&mut vm.rt).unwrap();
        let cls_value = cls.value(&vm.rt);
        let child = class(&mut vm, cls_value, ns);
        let child = Gc::<Type>::downcast(child).unwrap();
        let subject = instance::new(&mut vm.rt, cls).unwrap();
        let child_subject = instance::new(&mut vm.rt, child).unwrap();
        // _abc registration invokes this native flag setter; it replaces the opposite
        // flag recursively, including on already-existing descendants.
        typeops::set_collection_flag(&mut vm.rt, cls, TypeFlags::SEQUENCE).unwrap();
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, subject),
            Ok(Value::TRUE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, child_subject),
            Ok(Value::TRUE)
        );
        typeops::set_collection_flag(&mut vm.rt, cls, TypeFlags::MAPPING).unwrap();
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_SEQUENCE, child_subject),
            Ok(Value::FALSE)
        );
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_MAPPING, child_subject),
            Ok(Value::TRUE)
        );
        let ns = dict::new(&mut vm.rt).unwrap();
        let child_value = child.value(&vm.rt);
        let later = class(&mut vm, child_value, ns);
        let later = instance::new(&mut vm.rt, Gc::<Type>::downcast(later).unwrap()).unwrap();
        assert_eq!(
            run_unary(&mut vm, Op::MATCH_MAPPING, later),
            Ok(Value::TRUE)
        );
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn mapping_get(_rt: &mut Rt, _this: Value, args: &[Value]) -> PyResult<Value> {
    assert_eq!(
        args.len(),
        2,
        "MATCH_KEYS must supply its sentinel explicitly"
    );
    Ok(if args[0] == int(0) { args[1] } else { args[0] })
}
static GET: MethodDef = MethodDef::method(
    "get",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: mapping_get,
    },
);

#[test]
fn mapping_keys_uses_get_default_and_checks_equal_duplicate_keys() {
    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        let ns = dict::new(&mut vm.rt).unwrap();
        let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
        let cls = class(&mut vm, object, ns);
        let cls = Gc::<Type>::downcast(cls).unwrap();
        let get = descr::from_method_def(&mut vm.rt, cls, &GET).unwrap();
        let name = intern::intern_static(&mut vm.rt, "get").unwrap();
        typeops::type_setattr(&mut vm.rt, cls, name, Some(get)).unwrap();
        let subject = instance::new(&mut vm.rt, cls).unwrap();
        let keys = tuple::from_slice(&mut vm.rt, &[int(1), int(2)]).unwrap();
        let result = run_keys(&mut vm, subject, keys).unwrap();
        assert_eq!(repr_of(&mut vm, result), "(1, 2)");
        let keys = tuple::from_slice(&mut vm.rt, &[int(0), int(0)]).unwrap();
        assert_eq!(
            run_keys(&mut vm, subject, keys),
            Ok(Value::NONE),
            "miss short-circuits duplicate validation"
        );
        let keys = tuple::from_slice(&mut vm.rt, &[int(1), Value::TRUE]).unwrap();
        assert_eq!(
            run_keys(&mut vm, subject, keys).unwrap_err(),
            "ValueError: mapping pattern checks duplicate key (True)"
        );
        let empty = vm.rt.shared().consts.empty_tuple;
        assert_eq!(
            run_keys(&mut vm, int(1), empty),
            Ok(empty),
            "empty keys do not look up get"
        );
    }
}

#[test]
fn class_validation_self_matching_and_attribute_duplicates() {
    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        let integer = vm.rt.ty(BuiltinType::Int).value(&vm.rt);
        let result = run_class(&mut vm, int(5), integer, 1, &[]).unwrap();
        assert_eq!(repr_of(&mut vm, result), "(5,)");
        assert_eq!(
            run_class(&mut vm, int(5), integer, 2, &[]).unwrap_err(),
            "TypeError: int() accepts 1 positional sub-pattern (2 given)"
        );
        assert_eq!(
            run_class(&mut vm, Value::NONE, int(1), 0, &[]).unwrap_err(),
            "TypeError: called match pattern must be a class"
        );
        for builtin in [
            BuiltinType::Bool,
            BuiltinType::ByteArray,
            BuiltinType::Bytes,
            BuiltinType::Dict,
            BuiltinType::Float,
            BuiltinType::FrozenSet,
            BuiltinType::Int,
            BuiltinType::List,
            BuiltinType::Set,
            BuiltinType::Str,
            BuiltinType::Tuple,
        ] {
            let class = vm.rt.ty(builtin).value(&vm.rt);
            let subject = call::call(&mut vm.rt, class, &[], Value::NONE).unwrap();
            let matched = run_class(&mut vm, subject, class, 1, &[]).unwrap();
            assert_eq!(
                tuple::item(Gc::<Tuple>::exact(matched).unwrap(), 0),
                subject
            );
        }
        let ns = dict::new(&mut vm.rt).unwrap();
        let a = string::from_str(&mut vm.rt, "a").unwrap();
        let names = tuple::from_slice(&mut vm.rt, &[a, a]).unwrap();
        set(&mut vm.rt, ns, "__match_args__", names);
        set(&mut vm.rt, ns, "a", int(7));
        let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
        let cls = class(&mut vm, object, ns);
        let subject = instance::new(&mut vm.rt, Gc::<Type>::downcast(cls).unwrap()).unwrap();
        assert_eq!(
            run_class(&mut vm, subject, cls, 2, &[]).unwrap_err(),
            "TypeError: C() got multiple sub-patterns for attribute 'a'"
        );
        assert_eq!(
            run_class(&mut vm, subject, cls, 1, &["a"]).unwrap_err(),
            "TypeError: C() got multiple sub-patterns for attribute 'a'"
        );
        assert_eq!(
            run_class(&mut vm, subject, cls, 0, &["missing"]),
            Ok(Value::NONE)
        );
        let name = vm.rt.name(Name::MatchArgs);
        typeops::type_setattr(
            &mut vm.rt,
            Gc::<Type>::downcast(cls).unwrap(),
            name,
            Some(Value::NONE),
        )
        .unwrap();
        assert_eq!(
            run_class(&mut vm, subject, cls, 1, &[]).unwrap_err(),
            "TypeError: C.__match_args__ must be a tuple (got NoneType)"
        );
        let bad = tuple::from_slice(&mut vm.rt, &[int(1)]).unwrap();
        typeops::type_setattr(
            &mut vm.rt,
            Gc::<Type>::downcast(cls).unwrap(),
            name,
            Some(bad),
        )
        .unwrap();
        assert_eq!(
            run_class(&mut vm, subject, cls, 1, &[]).unwrap_err(),
            "TypeError: __match_args__ elements must be strings (got int)"
        );
        assert_eq!(
            run_class(&mut vm, subject, cls, 2, &[]).unwrap_err(),
            "TypeError: C() accepts 1 positional sub-pattern (2 given)"
        );
        assert_eq!(
            run_class(&mut vm, Value::NONE, cls, 1, &[]),
            Ok(Value::NONE),
            "instance check precedes __match_args__ validation"
        );
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "uniform signature for registered callbacks"
)]
fn instance_check(_rt: &mut Rt, _this: Value, subject: Value) -> PyResult<Value> {
    Ok(Value::from_bool(subject == int(123)))
}
static INSTANCE_CHECK: MethodDef =
    MethodDef::method("__instancecheck__", NativeFn::OneArg(instance_check));

#[test]
fn class_patterns_call_the_metaclass_instancecheck() {
    let mut vm = start(config(vm::Driver::Match, true, true));
    let ns = dict::new(&mut vm.rt).unwrap();
    let type_base = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
    let meta = class(&mut vm, type_base, ns);
    let meta = Gc::<Type>::downcast(meta).unwrap();
    let method = descr::from_method_def(&mut vm.rt, meta, &INSTANCE_CHECK).unwrap();
    let name = vm.rt.name(Name::InstanceCheck);
    typeops::type_setattr(&mut vm.rt, meta, name, Some(method)).unwrap();
    let ns = dict::new(&mut vm.rt).unwrap();
    let object = vm.rt.ty(BuiltinType::Object).value(&vm.rt);
    let cls = class_with_metatype(&mut vm, object, ns, meta);
    let result = run_class(&mut vm, int(123), cls, 0, &[]).unwrap();
    assert_eq!(repr_of(&mut vm, result), "()");
    assert_eq!(run_class(&mut vm, int(124), cls, 0, &[]), Ok(Value::NONE));
}

#[test]
fn template_opcodes_preserve_value_and_metadata_under_wide_aliasing() {
    use compiler::ConstIdx;
    use frontend::ast::PyStr;

    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        template_types(&mut vm);
        let expression = string::from_str(&mut vm.rt, "x + 1").unwrap();
        let spec = string::from_str(&mut vm.rt, ">5").unwrap();
        let mut instructions = vec![Ins::ad(Op::ENTER, 0, 0)];
        instructions.extend(Ins::wide_abc(Op::BUILD_INTERPOLATION, 300, 0, 2));
        instructions.extend(Ins::wide_abc(Op::BUILD_TEMPLATE, 300, 300, 1));
        instructions.push(Ins::x(2));
        instructions.extend(Ins::wide_ad(Op::RETURN, 300, 0));
        let mut unit = function_unit("template", &["value", "expression", "spec"], instructions);
        unit.framesize = 301;
        unit.consts = vec![
            Constant::str(PyStr::new("before ")),
            Constant::str(PyStr::new(" after")),
            Constant::Template([ConstIdx::new(0), ConstIdx::new(1)].into()),
        ];
        let f = make_function(&mut vm, &unit);
        let value = objects::list::from_slice(&mut vm.rt, &[int(7)]).unwrap();
        let result = invoke(&mut vm, f, &[value, expression, spec], &[]).unwrap();
        assert_eq!(
            repr_of(&mut vm, result),
            "Template(strings=('before ', ' after'), interpolations=(Interpolation([7], 'x + 1', 'r', '>5'),))"
        );
        let values = intern::intern_static(&mut vm.rt, "values").unwrap();
        let values = attribute::getattr(&mut vm.rt, result, values).unwrap();
        assert_eq!(tuple::item(Gc::<Tuple>::exact(values).unwrap(), 0), value);
    }
}

#[test]
fn match_args_requires_exact_tuple_and_exact_strings_and_overrides_self_match() {
    let mut vm = start(config(vm::Driver::Match, false, true));
    let ns = dict::new(&mut vm.rt).unwrap();
    let integer = vm.rt.ty(BuiltinType::Int).value(&vm.rt);
    let cls = class(&mut vm, integer, ns);
    let subject = call::call(&mut vm.rt, cls, &[], Value::NONE).unwrap();
    let matched = run_class(&mut vm, subject, cls, 1, &[]).unwrap();
    assert_eq!(
        tuple::item(Gc::<Tuple>::exact(matched).unwrap(), 0),
        subject
    );
    let name = vm.rt.name(Name::MatchArgs);
    let empty = vm.rt.shared().consts.empty_tuple;
    typeops::type_setattr(
        &mut vm.rt,
        Gc::<Type>::downcast(cls).unwrap(),
        name,
        Some(empty),
    )
    .unwrap();
    assert_eq!(
        run_class(&mut vm, subject, cls, 1, &[]).unwrap_err(),
        "TypeError: C() accepts 0 positional sub-patterns (1 given)"
    );

    let ns = dict::new(&mut vm.rt).unwrap();
    let string = vm.rt.ty(BuiltinType::Str).value(&vm.rt);
    let string_subclass = class(&mut vm, string, ns);
    let a = string::from_str(&mut vm.rt, "a").unwrap();
    let name_subclass = call::call(&mut vm.rt, string_subclass, &[a], Value::NONE).unwrap();
    let args = tuple::from_slice(&mut vm.rt, &[name_subclass]).unwrap();
    typeops::type_setattr(
        &mut vm.rt,
        Gc::<Type>::downcast(cls).unwrap(),
        name,
        Some(args),
    )
    .unwrap();
    assert_eq!(
        run_class(&mut vm, subject, cls, 1, &[]).unwrap_err(),
        "TypeError: __match_args__ elements must be strings (got C)"
    );

    let ns = dict::new(&mut vm.rt).unwrap();
    let tuple = vm.rt.ty(BuiltinType::Tuple).value(&vm.rt);
    let tuple_subclass = class(&mut vm, tuple, ns);
    let args_subclass = call::call(&mut vm.rt, tuple_subclass, &[args], Value::NONE).unwrap();
    typeops::type_setattr(
        &mut vm.rt,
        Gc::<Type>::downcast(cls).unwrap(),
        name,
        Some(args_subclass),
    )
    .unwrap();
    assert_eq!(
        run_class(&mut vm, subject, cls, 1, &[]).unwrap_err(),
        "TypeError: C.__match_args__ must be a tuple (got C)"
    );
}

#[test]
fn template_constructor_attributes_iteration_concat_and_identity() {
    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        let (template, interpolation) = template_types(&mut vm);
        let a = string::from_str(&mut vm.rt, "a").unwrap();
        let b = string::from_str(&mut vm.rt, "b").unwrap();
        let i = call::call(&mut vm.rt, interpolation, &[int(4)], Value::NONE).unwrap();
        assert_eq!(repr_of(&mut vm, i), "Interpolation(4, '', None, '')");
        let t = call::call(&mut vm.rt, template, &[a, b, i, i], Value::NONE).unwrap();
        assert_eq!(
            repr_of(&mut vm, t),
            "Template(strings=('ab', '', ''), interpolations=(Interpolation(4, '', None, ''), Interpolation(4, '', None, '')))"
        );
        let name = intern::intern_static(&mut vm.rt, "values").unwrap();
        let values = attribute::getattr(&mut vm.rt, t, name).unwrap();
        assert_eq!(repr_of(&mut vm, values), "(4, 4)");
        let iter = container::iter(&mut vm.rt, t).unwrap();
        let first = container::next(&mut vm.rt, iter).unwrap().unwrap();
        assert_eq!(support::text(first), "ab");
        assert_eq!(container::next(&mut vm.rt, iter).unwrap(), Some(i));
        assert_eq!(container::next(&mut vm.rt, iter).unwrap(), Some(i));
        assert_eq!(container::next(&mut vm.rt, iter).unwrap(), None);
        assert_eq!(container::next(&mut vm.rt, iter).unwrap(), None);
        let t1 = call::call(&mut vm.rt, template, &[a], Value::NONE).unwrap();
        let t2 = call::call(&mut vm.rt, template, &[b], Value::NONE).unwrap();
        let sum = objects::number::binary_op(&mut vm.rt, objects::BinOp::Add, t1, t2).unwrap();
        assert_eq!(
            repr_of(&mut vm, sum),
            "Template(strings=('ab',), interpolations=())"
        );
        assert!(!objects::compare::eq(&mut vm.rt, t1, t2).unwrap());
        let same = call::call(&mut vm.rt, template, &[a], Value::NONE).unwrap();
        assert!(!objects::compare::eq(&mut vm.rt, t1, same).unwrap());
        assert!(objects::compare::eq(&mut vm.rt, t1, t1).unwrap());
        let h = hashing::hash(&mut vm.rt, t1).unwrap();
        assert_eq!(hashing::hash(&mut vm.rt, t1).unwrap(), h);
        assert_eq!(
            run_class(&mut vm, i, interpolation, 4, &[])
                .map(|v| repr_of(&mut vm, v))
                .unwrap(),
            "(4, '', None, '')"
        );
        assert_eq!(
            run_class(&mut vm, t, template, 1, &[]).unwrap_err(),
            "TypeError: string.templatelib.Template() accepts 0 positional sub-patterns (1 given)"
        );
    }
}

#[test]
fn interpolation_repr_preserves_container_cycle_recursion_and_identity() {
    let mut vm = start(config(vm::Driver::Match, false, true));
    let (_, interpolation) = template_types(&mut vm);
    let values = objects::list::from_slice(&mut vm.rt, &[]).unwrap();
    let i = call::call(&mut vm.rt, interpolation, &[values], Value::NONE).unwrap();
    objects::list::append(
        &mut vm.rt,
        Gc::<objects::list::List>::exact(values).unwrap(),
        i,
    )
    .unwrap();
    assert_eq!(
        repr_of(&mut vm, i),
        "Interpolation([Interpolation([...], '', None, '')], '', None, '')"
    );
    let other = call::call(&mut vm.rt, interpolation, &[values], Value::NONE).unwrap();
    assert!(!objects::compare::eq(&mut vm.rt, i, other).unwrap());
    assert!(objects::compare::eq(&mut vm.rt, i, i).unwrap());
    let hash = hashing::hash(&mut vm.rt, i).unwrap();
    assert_eq!(hashing::hash(&mut vm.rt, i).unwrap(), hash);
}

// Requires packages A (indexing), B (calls), and C (the Phase 4 source importer).
// The source is the exact import-time type-discovery prefix of CPython 3.14.6's
// Lib/string/templatelib.py, isolated from the rest of the string package.
#[test]
fn source_templatelib_derives_native_types_without_preregistered_modules() {
    struct Sources(std::path::PathBuf);
    impl Drop for Sources {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let sources = Sources(std::env::temp_dir().join(format!(
        "x2-template-import-{}-{unique}",
        std::process::id()
    )));
    std::fs::create_dir(&sources.0).unwrap();
    let package = sources.0.join("string");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(package.join("__init__.py"), b"").unwrap();
    std::fs::write(
        package.join("templatelib.py"),
        b"t = t\"{0}\"\nTemplate = type(t)\nInterpolation = type(t.interpolations[0])\ndel t\n",
    )
    .unwrap();

    for (driver, reenter) in MODES {
        let mut vm = start(config(driver, reenter, true));
        let (template, interpolation) = template_types(&mut vm);
        vm::modules::install(&mut vm).unwrap();
        let builtins = dict::new(&mut vm.rt).unwrap();
        vm.set_builtins(builtins);
        let type_value = vm.rt.ty(BuiltinType::Type).value(&vm.rt);
        set(&mut vm.rt, builtins, "type", type_value);
        let table = dict::new(&mut vm.rt).unwrap();
        vm.set_modules(table);
        let table = Gc::<Dict>::exact(table).unwrap();
        let sys_name = intern::intern_static(&mut vm.rt, "sys").unwrap();
        let sys = vm::module::new(&mut vm.rt, sys_name).unwrap();
        let sys_value = sys.value(&vm.rt);
        dict::setitem(&mut vm.rt, table, sys_name, sys_value).unwrap();
        let path = string::from_str(&mut vm.rt, &sources.0.to_string_lossy()).unwrap();
        let path = objects::list::from_slice(&mut vm.rt, &[path]).unwrap();
        let key = intern::intern_static(&mut vm.rt, "path").unwrap();
        dict::setitem(&mut vm.rt, vm::module::namespace(sys), key, path).unwrap();
        let key = intern::intern_static(&mut vm.rt, "modules").unwrap();
        let table_value = table.value(&vm.rt);
        dict::setitem(&mut vm.rt, vm::module::namespace(sys), key, table_value).unwrap();
        vm::import::install_sys_import_hooks(&mut vm).expect("import hooks");
        let name = intern::intern_static(&mut vm.rt, "string.templatelib").unwrap();
        let fromlist = support::kw(&mut vm, &["Template", "Interpolation"]);
        let imported =
            vm::import::import_name(&mut vm, name, Value::NONE, Value::NONE, fromlist, int(0))
                .unwrap_or_else(|_| panic!("{}", describe_pending(&mut vm)));
        for (name, expected) in [("Template", template), ("Interpolation", interpolation)] {
            let name = intern::intern_static(&mut vm.rt, name).unwrap();
            assert_eq!(
                attribute::getattr(&mut vm.rt, imported, name).unwrap(),
                expected
            );
        }
    }
}

#[test]
fn template_constructor_and_concat_errors_match_oracle() {
    let mut vm = start(config(vm::Driver::Match, false, true));
    let (template, interpolation) = template_types(&mut vm);
    let text = string::from_str(&mut vm.rt, "x").unwrap();
    assert!(call::call(&mut vm.rt, interpolation, &[], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Interpolation() missing required argument 'value' (pos 1)"
    );
    assert!(call::call(&mut vm.rt, interpolation, &[int(1), int(2)], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Interpolation() argument 'expression' must be str, not int"
    );
    assert!(
        call::call(
            &mut vm.rt,
            interpolation,
            &[int(1), text, text],
            Value::NONE
        )
        .is_err()
    );
    assert_eq!(
        describe_pending(&mut vm),
        "ValueError: Interpolation() argument 'conversion' must be one of 's', 'a' or 'r'"
    );
    let kw = support::kw(&mut vm, &["value"]);
    assert!(call::call(&mut vm.rt, interpolation, &[int(1), int(2)], kw).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: argument for Interpolation() given by name ('value') and position (1)"
    );
    let suggestion_kw = support::kw(&mut vm, &["convertion"]);
    assert!(call::call(&mut vm.rt, interpolation, &[int(1), text], suggestion_kw).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Interpolation() got an unexpected keyword argument 'convertion'. Did you mean 'conversion'?"
    );
    assert!(call::call(&mut vm.rt, template, &[int(1)], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Template.__new__ *args need to be of type 'str' or 'Interpolation', got int"
    );
    assert!(call::call(&mut vm.rt, template, &[int(1)], kw).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Template.__new__ only accepts *args arguments"
    );
    let t = call::call(&mut vm.rt, template, &[], Value::NONE).unwrap();
    assert!(objects::number::binary_op(&mut vm.rt, objects::BinOp::Add, t, text).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: can only concatenate string.templatelib.Template (not \"str\") to string.templatelib.Template"
    );
    assert!(call::call(&mut vm.rt, template, &[t], Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "TypeError: Template.__new__ *args need to be of type 'str' or 'Interpolation', got string.templatelib.Template"
    );
    let strings = intern::intern_static(&mut vm.rt, "strings").unwrap();
    assert!(attribute::setattr(&mut vm.rt, t, strings, Value::NONE).is_err());
    assert_eq!(
        describe_pending(&mut vm),
        "AttributeError: readonly attribute"
    );
}
