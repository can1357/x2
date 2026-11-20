//! Runtime source-decoding/compilation expectations recorded on CPython 3.14.6.
mod support;

use abi::Value;
use frontend::lex::SourceKind;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, attribute, descr, intern, list,
    string, tuple,
};
use vm::{StateKey, VmThread, call, function, source};

static CODEC_INPUT: StateKey = StateKey::new("test.source_codec_input");
static SOURCE_AUDITS: StateKey = StateKey::new("test.source_audits");
static DECODER: MethodDef = MethodDef::method("test_source_decode", NativeFn::OneArg(codec_decode));

fn codec_lookup(rt: &mut Rt, name: Value) -> PyResult<Value> {
    let encoding = support::text(name);
    if encoding == "source_search_error" {
        return Err(rt.raise(Exc::LookupError, "search failed"));
    }
    if !matches!(
        encoding.as_str(),
        "source_test"
            | "source_count"
            | "source_empty"
            | "source_value"
            | "source_lookup"
            | "source_runtime"
            | "source_type"
            | "source_syntax"
            | "source_interrupt"
            | "source_exit"
            | "source_bytes"
            | "source_shape"
            | "source_surrogate"
            | "source_surrogate_message"
    ) {
        return Err(rt.raise(Exc::LookupError, format!("unknown encoding: {encoding}")));
    }
    let decoder = descr::new_native_function(rt, &DECODER, name)?;
    tuple::from_slice(rt, &[Value::NONE, decoder, Value::NONE, Value::NONE])
}

fn codec_decode(rt: &mut Rt, encoding: Value, input: Value) -> PyResult<Value> {
    assert!(rt.is_exact(input, BuiltinType::MemoryView));
    let obj_key = intern::intern_static(rt, "obj")?;
    assert_eq!(attribute::getattr(rt, input, obj_key)?, Value::NONE);
    // SAFETY: this test installs the callback only on a VmThread runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&CODEC_INPUT, input);
    let encoding = support::text(encoding);
    match encoding.as_str() {
        "source_value" => return Err(rt.raise(Exc::ValueError, "decoder failed")),
        "source_lookup" => return Err(rt.raise(Exc::LookupError, "decoder dependency")),
        "source_runtime" => return Err(rt.raise(Exc::RuntimeError, "decoder runtime")),
        "source_type" => return Err(rt.raise(Exc::TypeError, "decoder type")),
        "source_syntax" => return Err(rt.raise(Exc::SyntaxError, "inner syntax")),
        "source_interrupt" => return Err(rt.raise(Exc::KeyboardInterrupt, objects::ErrArg::Empty)),
        "source_exit" => return Err(rt.raise(Exc::SystemExit, support::int(7))),
        "source_shape" => return Ok(Value::NONE),
        "source_surrogate_message" => {
            let message = string::from_code_points(rt, &[0xd800])?;
            return Err(rt.raise(Exc::ValueError, message));
        }
        _ => {}
    }
    let text = match encoding.as_str() {
        "source_bytes" => objects::bytes::from_bytes(rt, b"answer=42\n")?,
        "source_surrogate" => string::from_code_points(rt, &[0xd800])?,
        "source_empty" => rt.shared().consts.empty_str,
        _ => string::from_str(rt, "answer = 42\n")?,
    };
    // CPython ignores the count value, including its type.
    tuple::from_slice(rt, &[text, Value::NONE])
}

fn fixture() -> support::TestVm {
    let mut vm = support::start_vm(support::config(vm::Driver::Match, false, true));
    vm.rt.set_codec_lookup_hook(codec_lookup);
    vm
}
fn attr(vm: &mut VmThread, object: Value, name: &'static str) -> Value {
    let name = intern::intern_static(&mut vm.rt, name).expect("name");
    attribute::getattr(&mut vm.rt, object, name)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)))
}
fn code_source(name: &str) -> Vec<u8> {
    format!("# coding: {name}\nignored = 0\n").into_bytes()
}
fn compile_error(vm: &mut VmThread, raw: &[u8], filename: &str) -> Value {
    assert!(source::compile(vm, raw, filename, &compiler::Options::default()).is_err());
    vm.rt.take_exception()
}

#[test]
fn registered_source_codec_uses_anonymous_memoryview_and_implicit_strict() {
    let mut vm = fixture();
    let unit = source::compile(
        &mut vm,
        b"# coding: source_test\r\nignored=0\r",
        "custom.py",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("{}", support::describe_pending(&mut vm)));
    let input = vm.state(&CODEC_INPUT);
    let copy = attr(&mut vm, input, "tobytes");
    let input = call::call_value(&mut vm, copy, &[], Value::NONE).expect("copy input");
    assert_eq!(
        objects::bytes::as_vec(input).expect("bytes"),
        b"# coding: source_test\nignored=0\n"
    );
    let code = vm.load_code(&unit).expect("code");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let function = function::new(&mut vm, code, globals, globals).expect("function");
    call::run_with_locals(&mut vm, function, globals).expect("run decoded code");
    let answer = intern::intern_static(&mut vm.rt, "answer").expect("key");
    assert_eq!(
        dict::lookup(
            &mut vm.rt,
            Gc::<Dict>::downcast(globals).expect("dict"),
            answer
        )
        .expect("lookup"),
        Some(support::int(42))
    );
    for name in ["source_count", "source_empty"] {
        source::compile(
            &mut vm,
            &code_source(name),
            "custom.py",
            &compiler::Options::default(),
        )
        .expect("valid decoder result");
    }
}

#[test]
fn codec_search_and_decoder_exceptions_follow_compile_bytes_rules() {
    let mut vm = fixture();
    for (name, message) in [
        ("source_value", "decoder failed"),
        ("source_lookup", "decoder dependency"),
        ("source_search_error", "search failed"),
        ("not_registered", "unknown encoding: not_registered"),
    ] {
        let error = compile_error(&mut vm, &code_source(name), "custom.py");
        assert_eq!(vm.rt.type_of(error), vm.rt.ty(BuiltinType::SyntaxError));
        assert_eq!(support::text(attr(&mut vm, error, "msg")), message);
        assert_eq!(support::text(attr(&mut vm, error, "filename")), "custom.py");
        assert_eq!(attr(&mut vm, error, "lineno"), support::int(0));
        assert_eq!(attr(&mut vm, error, "offset"), support::int(-1));
        assert_eq!(attr(&mut vm, error, "text"), Value::NONE);
        assert_eq!(attr(&mut vm, error, "end_lineno"), Value::NONE);
    }
    for (name, class, message) in [
        (
            "source_runtime",
            BuiltinType::RuntimeError,
            "decoder runtime",
        ),
        ("source_type", BuiltinType::TypeError, "decoder type"),
        ("source_syntax", BuiltinType::SyntaxError, "inner syntax"),
        ("source_interrupt", BuiltinType::KeyboardInterrupt, ""),
        ("source_exit", BuiltinType::SystemExit, "7"),
        (
            "source_shape",
            BuiltinType::TypeError,
            "decoder must return a tuple (object,integer)",
        ),
        (
            "source_bytes",
            BuiltinType::TypeError,
            "'source_bytes' decoder returned 'bytes' instead of 'str'; use codecs.decode() to decode to arbitrary types",
        ),
    ] {
        let error = compile_error(&mut vm, &code_source(name), "custom.py");
        assert_eq!(vm.rt.type_of(error), vm.rt.ty(class));
        let actual = objects::repr::to_str(&mut vm.rt, error).expect("exception str");
        assert_eq!(support::text(actual), message);
        if name == "source_syntax" {
            assert_eq!(attr(&mut vm, error, "lineno"), Value::NONE);
        }
    }
    let error = compile_error(&mut vm, &code_source("source_surrogate"), "custom.py");
    assert_eq!(
        support::text(attr(&mut vm, error, "msg")),
        "'utf-8' codec can't encode character '\\ud800' in position 0: surrogates not allowed"
    );
    let error = compile_error(
        &mut vm,
        &code_source("source_surrogate_message"),
        "custom.py",
    );
    let message = Gc::<Str>::downcast(attr(&mut vm, error, "msg")).expect("message");
    assert_eq!(string::code_points(message).collect::<Vec<_>>(), [0xd800]);
}

#[test]
fn unicode_input_ignores_cookies_and_source_kinds_keep_their_diagnostics() {
    let mut vm = fixture();
    let raw = "# coding: latin-1\r\nx='é'\r".as_bytes();
    let text =
        source::decode(&mut vm, raw, "unicode.py", SourceKind::Unicode).expect("Unicode source");
    assert_eq!(text, "# coding: latin-1\nx='é'\n");
    let text = source::decode(
        &mut vm,
        b"\xef\xbb\xbfx=1\n",
        "unicode.py",
        SourceKind::Unicode,
    )
    .expect("literal Unicode BOM");
    assert!(text.starts_with('\u{feff}'));
    let error = compile_error(&mut vm, b"x=\0", "bytes.py");
    assert_eq!(
        support::text(attr(&mut vm, error, "msg")),
        "source code string cannot contain null bytes"
    );
    assert_eq!(attr(&mut vm, error, "filename"), Value::NONE);
    assert!(
        source::decode(
            &mut vm,
            b"# coding: latin-1\ncaf\xe9 = \0",
            "file.py",
            SourceKind::File {
                filename: "file.py"
            }
        )
        .is_err()
    );
    let error = vm.rt.take_exception();
    assert_eq!(
        support::text(attr(&mut vm, error, "msg")),
        "source code cannot contain null bytes"
    );
    assert_eq!(support::text(attr(&mut vm, error, "text")), "café = ");
    assert_eq!(attr(&mut vm, error, "lineno"), support::int(2));
    assert_eq!(attr(&mut vm, error, "offset"), support::int(0));
    assert_eq!(attr(&mut vm, error, "end_offset"), support::int(0));
    assert!(
        source::decode(
            &mut vm,
            b"# coding: utf-8\nx=\xff\n",
            "file.py",
            SourceKind::File {
                filename: "file.py"
            }
        )
        .is_err()
    );
    let error = vm.rt.take_exception();
    assert_eq!(attr(&mut vm, error, "offset"), support::int(0));
    assert_eq!(attr(&mut vm, error, "end_offset"), support::int(-1));
    assert_eq!(support::text(attr(&mut vm, error, "text")), "x=�\n");
    let error = compile_error(&mut vm, b"x=1\ry=\xff\r", "bytes.py");
    assert_eq!(attr(&mut vm, error, "lineno"), support::int(2));
    assert_eq!(attr(&mut vm, error, "offset"), support::int(3));
    assert_eq!(support::text(attr(&mut vm, error, "text")), "y=�");
}

fn record_audit(vm: &mut VmThread, event: &str, args: &[Value]) -> PyResult<()> {
    if event != "compile" {
        return Ok(());
    }
    let row = tuple::from_slice(&mut vm.rt, args)?;
    let rows = Gc::<list::List>::downcast(vm.state(&SOURCE_AUDITS)).expect("rows");
    list::append(&mut vm.rt, rows, row)
}
#[test]
fn source_compile_audits_raw_bytes_or_file_none_but_decode_and_text_core_do_not() {
    let mut vm = fixture();
    let rows = list::from_slice(&mut vm.rt, &[]).expect("rows");
    vm.set_state(&SOURCE_AUDITS, rows);
    vm.set_audit_hook(Some(record_audit));
    source::decode(&mut vm, b"x=1\n", "source.py", SourceKind::Bytes).expect("decode only");
    source::compile_text(&mut vm, "x=1\n", "source.py", &compiler::Options::default())
        .expect("text core");
    let rows = Gc::<list::List>::downcast(rows).expect("rows");
    assert_eq!(list::len(rows), 0);
    source::compile(
        &mut vm,
        b"x=1\n",
        "source.py",
        &compiler::Options::default(),
    )
    .expect("bytes compile");
    assert!(source::compile(&mut vm, b"x=\0", "nul.py", &compiler::Options::default()).is_err());
    vm.rt.clear_exception();
    assert!(
        source::compile_file(&mut vm, b"x=\0", "file.py", &compiler::Options::default()).is_err()
    );
    vm.rt.clear_exception();
    assert_eq!(list::len(rows), 2);
    let first = Gc::<tuple::Tuple>::downcast(list::item_at(rows, 0).expect("row")).expect("tuple");
    assert_eq!(
        objects::bytes::as_vec(tuple::item(first, 0)).expect("raw bytes"),
        b"x=1\n"
    );
    assert_eq!(support::text(tuple::item(first, 1)), "source.py");
    let second = Gc::<tuple::Tuple>::downcast(list::item_at(rows, 1).expect("row")).expect("tuple");
    assert_eq!(tuple::item(second, 0), Value::NONE);
    assert_eq!(support::text(tuple::item(second, 1)), "file.py");
}
