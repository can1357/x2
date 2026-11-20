//! Byte-exact strings captured from CPython 3.14.6's default excepthook.
//!
//! These construct traceback entries directly, so no raise/handler/builtin package is required.
mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use abi::{Ins, Op, Value};
use compiler::{Location, PositionEntry};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::repr;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, Name, NativeFn, PyResult, Rt, Type, attribute, buffer, call,
    descr, int, intern, string, tuple, typeops,
};
use vm::{Driver, VmThread, module, traceback};

static NEXT_SOURCE: AtomicUsize = AtomicUsize::new(0);

struct Source(PathBuf);
impl Source {
    fn new(text: &str) -> Self {
        Self::from_bytes(text.as_bytes())
    }
    fn from_bytes(raw: &[u8]) -> Self {
        let serial = NEXT_SOURCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("x2-traceback-{}-{serial}.py", std::process::id()));
        fs::write(&path, raw).expect("write temporary source");
        Self(path)
    }
    fn filename(&self) -> &str {
        self.0.to_str().expect("UTF-8 temporary filename")
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn source_registry_decode(rt: &mut Rt, _this: Value, data: Value) -> PyResult<Value> {
    rt.collect();
    let raw = buffer::to_vec(rt, data)?;
    let consumed = int::from_i64(rt, raw.len() as i64)?;
    let points: Vec<u32> = raw
        .into_iter()
        .map(|byte| {
            if byte == 0x80 {
                0x20ac
            } else {
                u32::from(byte)
            }
        })
        .collect();
    let decoded = string::from_code_points(rt, &points)?;
    tuple::from_slice(rt, &[decoded, consumed])
}

static SOURCE_DECODER: MethodDef =
    MethodDef::method("decode", NativeFn::OneArg(source_registry_decode));

fn source_registry_lookup(rt: &mut Rt, encoding: Value) -> PyResult<Value> {
    let encoding = support::text(encoding);
    if encoding != "x_traceback" {
        return Err(rt.raise(
            Exc::LookupError,
            format_args!("unknown encoding: {encoding}"),
        ));
    }
    let decoder = descr::new_native_function(rt, &SOURCE_DECODER, Value::NONE)?;
    tuple::from_slice(rt, &[Value::NONE, decoder, Value::NONE, Value::NONE])
}

#[test]
fn source_lines_use_registered_codecs_and_reread_files_on_each_display() {
    for stress in [false, true] {
        let mut vm = support::start_vm(support::config(Driver::Match, false, stress));
        vm.rt.set_codec_lookup_hook(source_registry_lookup);
        let source = Source::from_bytes(b"# coding: x_traceback\nraise ValueError('x') # \x80\n");
        let message = text(&mut vm.rt, "x");
        let error = exception(&mut vm, BuiltinType::ValueError, &[message]);
        let head = entry(
            &mut vm,
            Value::NONE,
            source.filename(),
            "<module>",
            Location::line(2),
        );
        traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head)
            .expect("traceback");
        let header = format!(
            "Traceback (most recent call last):\n  File \"{}\", line 2, in <module>\n",
            source.filename()
        );
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            format!("{header}    raise ValueError('x') # €\nValueError: x\n")
        );
        fs::write(
            &source.0,
            b"# coding: x_traceback\nraise ValueError('new') # \xa3\n",
        )
        .expect("rewrite source");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            format!("{header}    raise ValueError('new') # £\nValueError: x\n")
        );
        fs::write(
            &source.0,
            b"# coding: no_such_traceback_codec\nraise ValueError('x')\n",
        )
        .expect("invalid encoding");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            format!("{header}ValueError: x\n")
        );
        assert!(!vm.rt.is_pending());
        let pseudo = entry(
            &mut vm,
            Value::NONE,
            "<string>",
            "<module>",
            Location::line(2),
        );
        traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, pseudo)
            .expect("pseudo traceback");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "Traceback (most recent call last):\n  File \"<string>\", line 2, in <module>\nValueError: x\n"
        );
    }
}

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}
fn exception(vm: &mut VmThread, class: BuiltinType, args: &[Value]) -> Value {
    let class = vm.rt.ty(class).value(&vm.rt);
    call::call(&mut vm.rt, class, args, Value::NONE).expect("construct exception")
}
fn entry(vm: &mut VmThread, next: Value, filename: &str, name: &str, location: Location) -> Value {
    let mut unit = support::function_unit(
        name,
        &[],
        vec![Ins::ad(Op::ENTER, 0, 0), Ins::ad(Op::RETURN_NONE, 0, 0)],
    );
    unit.filename = filename.into();
    unit.positions = vec![PositionEntry { pc: 0, location }];
    let function = support::make_function(vm, &unit).value(&vm.rt);
    traceback::new_entry(vm, next, function, 0).expect("traceback entry")
}

struct Case {
    name: &'static str,
    source: &'static str,
    class: BuiltinType,
    message: &'static str,
    frames: &'static [(&'static str, Location)],
    expected: &'static str,
}

static CASES: &[Case] = &[
    Case {
        name: "division",
        source: "x = 1 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 4,
                end_col: 9,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    x = 1 / 0\n        ~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "call",
        source: "def f():\n    raise ValueError(\"x\")\nf()\n",
        class: BuiltinType::ValueError,
        message: "x",
        frames: &[
            (
                "<module>",
                Location {
                    line: 3,
                    end_line: 3,
                    col: 0,
                    end_col: 3,
                },
            ),
            (
                "f",
                Location {
                    line: 2,
                    end_line: 2,
                    col: 4,
                    end_col: 25,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 3, in <module>\n    f()\n    ~^^\n  File \"@@FILE@@\", line 2, in f\n    raise ValueError(\"x\")\nValueError: x\n",
    },
    Case {
        name: "return_call",
        source: "def f():\n    raise ValueError(\"x\")\ndef g():\n    return f()\ng()\n",
        class: BuiltinType::ValueError,
        message: "x",
        frames: &[
            (
                "<module>",
                Location {
                    line: 5,
                    end_line: 5,
                    col: 0,
                    end_col: 3,
                },
            ),
            (
                "g",
                Location {
                    line: 4,
                    end_line: 4,
                    col: 11,
                    end_col: 14,
                },
            ),
            (
                "f",
                Location {
                    line: 2,
                    end_line: 2,
                    col: 4,
                    end_col: 25,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 5, in <module>\n    g()\n    ~^^\n  File \"@@FILE@@\", line 4, in g\n    return f()\n  File \"@@FILE@@\", line 2, in f\n    raise ValueError(\"x\")\nValueError: x\n",
    },
    Case {
        name: "assign_call",
        source: "def f():\n    raise ValueError(\"x\")\nx = f()\n",
        class: BuiltinType::ValueError,
        message: "x",
        frames: &[
            (
                "<module>",
                Location {
                    line: 3,
                    end_line: 3,
                    col: 4,
                    end_col: 7,
                },
            ),
            (
                "f",
                Location {
                    line: 2,
                    end_line: 2,
                    col: 4,
                    end_col: 25,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 3, in <module>\n    x = f()\n  File \"@@FILE@@\", line 2, in f\n    raise ValueError(\"x\")\nValueError: x\n",
    },
    Case {
        name: "attribute",
        source: "obj = None\nobj.foo\n",
        class: BuiltinType::AttributeError,
        message: "'NoneType' object has no attribute 'foo'",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 0,
                end_col: 7,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    obj.foo\nAttributeError: 'NoneType' object has no attribute 'foo'\n",
    },
    Case {
        name: "attribute_assignment",
        source: "obj = None\nx = obj.foo\n",
        class: BuiltinType::AttributeError,
        message: "'NoneType' object has no attribute 'foo'",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 4,
                end_col: 11,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x = obj.foo\n        ^^^^^^^\nAttributeError: 'NoneType' object has no attribute 'foo'\n",
    },
    Case {
        name: "subscript",
        source: "x = [1]\nx[5]\n",
        class: BuiltinType::IndexError,
        message: "list index out of range",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 0,
                end_col: 4,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x[5]\n    ~^^^\nIndexError: list index out of range\n",
    },
    Case {
        name: "name",
        source: "oops\n",
        class: BuiltinType::NameError,
        message: "name 'oops' is not defined",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 0,
                end_col: 4,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    oops\nNameError: name 'oops' is not defined\n",
    },
    Case {
        name: "parentheses",
        source: "x = (1) / (0)\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 4,
                end_col: 13,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    x = (1) / (0)\n        ~~~~^~~~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "tabs",
        source: "if True:\n\tx = 1 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 5,
                end_col: 10,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x = 1 / 0\n        ~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "wide",
        source: "日本 = 0\nx = 日本 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 4,
                end_col: 14,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x = 日本 / 0\n        ~~~~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "multiline",
        source: "x = (\n    1\n    /\n    0\n)\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 4,
                col: 4,
                end_col: 5,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    1\n    ~\n    /\n    ^\n    0\n    ~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "multiline_call",
        source: "def f(*a):\n    raise ValueError(\"x\")\nx = f(\n    1,\n    2,\n    3\n)\n",
        class: BuiltinType::ValueError,
        message: "x",
        frames: &[
            (
                "<module>",
                Location {
                    line: 3,
                    end_line: 7,
                    col: 4,
                    end_col: 1,
                },
            ),
            (
                "f",
                Location {
                    line: 2,
                    end_line: 2,
                    col: 4,
                    end_col: 25,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 3, in <module>\n    x = f(\n        1,\n        2,\n        3\n    )\n  File \"@@FILE@@\", line 2, in f\n    raise ValueError(\"x\")\nValueError: x\n",
    },
    Case {
        name: "abbreviated_call",
        source: "def f(*a):\n    raise ValueError(\"x\")\nf(\n    1,\n    2,\n    3,\n    4,\n    5,\n    6,\n    7,\n    8,\n    9,\n    10\n)\n",
        class: BuiltinType::ValueError,
        message: "x",
        frames: &[
            (
                "<module>",
                Location {
                    line: 3,
                    end_line: 14,
                    col: 0,
                    end_col: 1,
                },
            ),
            (
                "f",
                Location {
                    line: 2,
                    end_line: 2,
                    col: 4,
                    end_col: 25,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 3, in <module>\n    f(\n    ~^\n        1,\n        ^^\n    ...<8 lines>...\n        10\n        ^^\n    )\n    ^\n  File \"@@FILE@@\", line 2, in f\n    raise ValueError(\"x\")\nValueError: x\n",
    },
    Case {
        name: "power",
        source: "x = 0 ** -1\n",
        class: BuiltinType::ZeroDivisionError,
        message: "zero to a negative power",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 4,
                end_col: 11,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    x = 0 ** -1\n        ~~^^~~~\nZeroDivisionError: zero to a negative power\n",
    },
    Case {
        name: "nested_binop",
        source: "x = 10 + 1 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 9,
                end_col: 14,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    x = 10 + 1 / 0\n             ~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "keyboard",
        source: "raise KeyboardInterrupt\n",
        class: BuiltinType::KeyboardInterrupt,
        message: "",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 0,
                end_col: 23,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    raise KeyboardInterrupt\nKeyboardInterrupt\n",
    },
];

fn assert_traceback_type_error<T>(vm: &mut VmThread, result: PyResult<T>, message: &str) {
    assert!(result.is_err());
    assert!(vm.rt.pending_matches(Exc::TypeError));
    let error = vm.rt.take_exception();
    let text = repr::to_str(&mut vm.rt, error).expect("error message");
    assert_eq!(support::text(text), message);
}

#[test]
fn registered_tracebacks_validate_both_public_setters() {
    for stress in [false, true] {
        let mut vm = support::start_vm(support::config(Driver::Match, false, stress));
        let error = exception(&mut vm, BuiltinType::ValueError, &[]);
        let traceback = entry(&mut vm, Value::NONE, "<validation>", "f", Location::line(1));
        let method_name = intern::intern_static(&mut vm.rt, "with_traceback").expect("intern");
        let method = attribute::getattr(&mut vm.rt, error, method_name).expect("method");
        let traceback_name = vm.rt.name(Name::Traceback);
        assert_eq!(
            call::call(&mut vm.rt, method, &[traceback], Value::NONE).expect("with_traceback"),
            error
        );
        assert_eq!(
            traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback"),
            traceback
        );
        attribute::setattr(&mut vm.rt, error, traceback_name, Value::NONE)
            .expect("clear traceback");
        assert_eq!(
            traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback"),
            Value::NONE
        );
        attribute::setattr(&mut vm.rt, error, traceback_name, traceback)
            .expect("restore traceback");
        let bad = text(&mut vm.rt, "bad");
        for invalid in [support::int(42), bad, error] {
            let result = call::call(&mut vm.rt, method, &[invalid], Value::NONE);
            assert_traceback_type_error(
                &mut vm,
                result,
                "__traceback__ must be a traceback or None",
            );
            let result = attribute::setattr(&mut vm.rt, error, traceback_name, invalid);
            assert_traceback_type_error(
                &mut vm,
                result,
                "__traceback__ must be a traceback or None",
            );
            assert_eq!(
                traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback"),
                traceback
            );
        }
        let result = attribute::delattr(&mut vm.rt, error, traceback_name);
        assert_traceback_type_error(&mut vm, result, "__traceback__ may not be deleted");
        assert_eq!(
            traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback"),
            traceback
        );
        assert_eq!(
            call::call(&mut vm.rt, method, &[Value::NONE], Value::NONE)
                .expect("clear with_traceback"),
            error
        );
        assert_eq!(
            traceback::exception_field(&mut vm.rt, error, Name::Traceback).expect("traceback"),
            Value::NONE
        );
        vm.rt.collect();
    }
}

fn source_case(vm: &mut VmThread, case: &Case) {
    let source = Source::new(case.source);
    let message = text(&mut vm.rt, case.message);
    let error = exception(vm, case.class, &[message]);
    let mut head = Value::NONE;
    for &(name, location) in case.frames.iter().rev() {
        head = entry(vm, head, source.filename(), name, location);
    }
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head)
        .expect("set traceback");
    assert_eq!(
        traceback::format_exception(vm, error),
        case.expected.replace("@@FILE@@", source.filename()),
        "{}",
        case.name
    );
}

#[test]
fn pep657_source_ranges_match_the_oracle() {
    for stress in [false, true] {
        let mut vm = support::start_vm(support::config(Driver::Match, false, stress));
        for case in CASES.iter().chain(EDGE_CASES) {
            source_case(&mut vm, case);
        }
    }
}

#[test]
fn chaining_suppression_and_cycles_match_the_oracle() {
    for stress in [false, true] {
        let mut vm = support::start_vm(support::config(Driver::Match, false, stress));
        let inner_text = text(&mut vm.rt, "inner");
        let inner = exception(&mut vm, BuiltinType::ValueError, &[inner_text]);
        let outer_text = text(&mut vm.rt, "outer");
        let error = exception(&mut vm, BuiltinType::TypeError, &[outer_text]);
        traceback::set_exception_field(&mut vm.rt, error, Name::Cause, inner).expect("cause");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "ValueError: inner\n\nThe above exception was the direct cause of the following exception:\n\nTypeError: outer\n"
        );
        traceback::set_exception_field(&mut vm.rt, error, Name::Cause, Value::NONE)
            .expect("clear cause");
        traceback::set_exception_field(&mut vm.rt, error, Name::SuppressContext, Value::FALSE)
            .expect("unsuppress");
        traceback::set_exception_field(&mut vm.rt, error, Name::Context, inner).expect("context");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "ValueError: inner\n\nDuring handling of the above exception, another exception occurred:\n\nTypeError: outer\n"
        );
        traceback::set_exception_field(&mut vm.rt, error, Name::SuppressContext, Value::TRUE)
            .expect("suppress");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "TypeError: outer\n"
        );
        traceback::set_exception_field(&mut vm.rt, error, Name::SuppressContext, Value::FALSE)
            .expect("unsuppress");
        traceback::set_exception_field(&mut vm.rt, inner, Name::Context, error).expect("cycle");
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "ValueError: inner\n\nDuring handling of the above exception, another exception occurred:\n\nTypeError: outer\n"
        );
    }
}

fn group(vm: &mut VmThread, message: &str, children: Value) -> Value {
    let message = text(&mut vm.rt, message);
    exception(vm, BuiltinType::ExceptionGroup, &[message, children])
}

#[test]
fn nested_groups_width_and_depth_limits_match_the_oracle() {
    for stress in [false, true] {
        let mut vm = support::start_vm(support::config(Driver::Match, false, stress));
        let message = text(&mut vm.rt, "a");
        let a = exception(&mut vm, BuiltinType::ValueError, &[message]);
        let message = text(&mut vm.rt, "b");
        let b = exception(&mut vm, BuiltinType::TypeError, &[message]);
        let nested = tuple::from_slice(&mut vm.rt, &[b]).expect("children");
        let nested = group(&mut vm, "h", nested);
        let children = tuple::from_slice(&mut vm.rt, &[a, nested]).expect("children");
        let error = group(&mut vm, "g", children);
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "  | ExceptionGroup: g (2 sub-exceptions)\n  +-+---------------- 1 ----------------\n    | ValueError: a\n    +---------------- 2 ----------------\n    | ExceptionGroup: h (1 sub-exception)\n    +-+---------------- 1 ----------------\n      | TypeError: b\n      +------------------------------------\n"
        );
        let children = list::from_slice(&mut vm.rt, &[]).expect("children");
        let list = Gc::<List>::exact(children).expect("list");
        for i in 0..17 {
            let error = exception(&mut vm, BuiltinType::ValueError, &[support::int(i)]);
            list::append(&mut vm.rt, list, error).expect("append");
        }
        let error = group(&mut vm, "wide", children);
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "  | ExceptionGroup: wide (17 sub-exceptions)\n  +-+---------------- 1 ----------------\n    | ValueError: 0\n    +---------------- 2 ----------------\n    | ValueError: 1\n    +---------------- 3 ----------------\n    | ValueError: 2\n    +---------------- 4 ----------------\n    | ValueError: 3\n    +---------------- 5 ----------------\n    | ValueError: 4\n    +---------------- 6 ----------------\n    | ValueError: 5\n    +---------------- 7 ----------------\n    | ValueError: 6\n    +---------------- 8 ----------------\n    | ValueError: 7\n    +---------------- 9 ----------------\n    | ValueError: 8\n    +---------------- 10 ----------------\n    | ValueError: 9\n    +---------------- 11 ----------------\n    | ValueError: 10\n    +---------------- 12 ----------------\n    | ValueError: 11\n    +---------------- 13 ----------------\n    | ValueError: 12\n    +---------------- 14 ----------------\n    | ValueError: 13\n    +---------------- 15 ----------------\n    | ValueError: 14\n    +---------------- ... ----------------\n    | and 2 more exceptions\n    +------------------------------------\n"
        );
        let message = text(&mut vm.rt, "x");
        let mut error = exception(&mut vm, BuiltinType::ValueError, &[message]);
        for i in 0..12 {
            let children = tuple::from_slice(&mut vm.rt, &[error]).expect("children");
            error = group(&mut vm, &i.to_string(), children);
        }
        assert_eq!(
            traceback::format_exception(&mut vm, error),
            "  | ExceptionGroup: 11 (1 sub-exception)\n  +-+---------------- 1 ----------------\n    | ExceptionGroup: 10 (1 sub-exception)\n    +-+---------------- 1 ----------------\n      | ExceptionGroup: 9 (1 sub-exception)\n      +-+---------------- 1 ----------------\n        | ExceptionGroup: 8 (1 sub-exception)\n        +-+---------------- 1 ----------------\n          | ExceptionGroup: 7 (1 sub-exception)\n          +-+---------------- 1 ----------------\n            | ExceptionGroup: 6 (1 sub-exception)\n            +-+---------------- 1 ----------------\n              | ExceptionGroup: 5 (1 sub-exception)\n              +-+---------------- 1 ----------------\n                | ExceptionGroup: 4 (1 sub-exception)\n                +-+---------------- 1 ----------------\n                  | ExceptionGroup: 3 (1 sub-exception)\n                  +-+---------------- 1 ----------------\n                    | ExceptionGroup: 2 (1 sub-exception)\n                    +-+---------------- 1 ----------------\n                      | ... (max_group_depth is 10)\n                      +------------------------------------\n"
        );
    }
}

#[test]
fn syntax_error_ranges_tabs_and_subclasses_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "SyntaxError: <no detail available>\n"
    );
    let message = text(&mut vm.rt, "bad");
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "    hello world\n");
    let info = tuple::from_slice(
        &mut vm.rt,
        &[
            field0,
            support::int(3),
            support::int(5),
            field3,
            support::int(3),
            support::int(10),
        ],
    )
    .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"f\", line 3\n    hello world\n    ^^^^^\nSyntaxError: bad\n"
    );
    let message = text(&mut vm.rt, "bad");
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "\tfoo bar\n");
    let info = tuple::from_slice(
        &mut vm.rt,
        &[
            field0,
            support::int(1),
            support::int(2),
            field3,
            support::int(1),
            support::int(5),
        ],
    )
    .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"f\", line 1\n    \tfoo bar\n     ^^^\nSyntaxError: bad\n"
    );
    let message = text(&mut vm.rt, "bad");
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "bad\n");
    let info = tuple::from_slice(&mut vm.rt, &[field0, Value::NONE, Value::NONE, field3])
        .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "    bad\nSyntaxError: bad (f)\n"
    );
    let message = text(&mut vm.rt, "bad");
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "日本x\n");
    let info = tuple::from_slice(
        &mut vm.rt,
        &[
            field0,
            support::int(1),
            support::int(3),
            field3,
            support::int(1),
            support::int(4),
        ],
    )
    .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"f\", line 1\n    日本x\n        ^\nSyntaxError: bad\n"
    );
    let message = text(&mut vm.rt, "unexpected indent");
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "    x = 1\n");
    let info = tuple::from_slice(
        &mut vm.rt,
        &[
            field0,
            support::int(1),
            support::int(4),
            field3,
            support::int(1),
            support::int(-1),
        ],
    )
    .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::IndentationError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"f\", line 1\n    x = 1\nIndentationError: unexpected indent\n"
    );
    let message = text(
        &mut vm.rt,
        "inconsistent use of tabs and spaces in indentation",
    );
    let field0 = text(&mut vm.rt, "f");
    let field3 = text(&mut vm.rt, "\tpass\n");
    let info = tuple::from_slice(
        &mut vm.rt,
        &[
            field0,
            support::int(2),
            support::int(1),
            field3,
            support::int(2),
            support::int(0),
        ],
    )
    .expect("syntax location");
    let error = exception(&mut vm, BuiltinType::TabError, &[message, info]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"f\", line 2\n    \tpass\n    ^\nTabError: inconsistent use of tabs and spaces in indentation\n"
    );
}

fn native_class(
    vm: &mut VmThread,
    name: &str,
    base: BuiltinType,
    methods: &'static [MethodDef],
) -> Gc<Type> {
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let dict = Gc::<Dict>::exact(namespace).expect("dict");
    let module_key = intern::intern_static(&mut vm.rt, "__module__").expect("intern");
    let module = string::from_str(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, dict, module_key, module).expect("module");
    let name = string::from_str(&mut vm.rt, name).expect("class name");
    let base = vm.rt.ty(base).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base]).expect("bases");
    let metatype = vm.rt.ty(BuiltinType::Type);
    let class = typeops::call_type(&mut vm.rt, metatype, &[name, bases, namespace], Value::NONE)
        .expect("class");
    let class = Gc::<Type>::downcast(class).expect("class object");
    for method in methods {
        let descriptor = descr::from_method_def(&mut vm.rt, class, method).expect("descriptor");
        named_class_member(vm, class, method.name, descriptor);
    }
    class
}

fn named_class_member(vm: &mut VmThread, class: Gc<Type>, name: &'static str, value: Value) {
    let name = intern::intern_static(&mut vm.rt, name).expect("intern");
    typeops::type_setattr(&mut vm.rt, class, name, Some(value)).expect("class member");
}

fn bad_string(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "str broke"))
}
fn bad_notes(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    Err(rt.raise(Exc::ValueError, "bad notes"))
}
fn hidden_type_getattribute(rt: &mut Rt, this: Value, name: Value) -> PyResult<Value> {
    let text = support::text(name);
    if matches!(text.as_str(), "__module__" | "__qualname__") {
        return Err(rt.raise(Exc::ValueError, "hidden"));
    }
    let class = Gc::<Type>::downcast(this).expect("metaclass receiver");
    typeops::type_getattr(rt, class, name)?.ok_or_else(|| rt.raise(Exc::AttributeError, "missing"))
}
static BROKEN_STRING: &[MethodDef] = &[MethodDef::method("__str__", NativeFn::NoArgs(bad_string))];
static BROKEN_NOTES: &[MethodDef] = &[MethodDef::getter("__notes__", bad_notes)];
static HIDDEN_META: &[MethodDef] = &[MethodDef::method(
    "__getattribute__",
    NativeFn::OneArg(hidden_type_getattribute),
)];

#[test]
fn notes_sequences_and_str_failures_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let message = string::from_str(&mut vm.rt, "message").expect("str");
    let error = exception(&mut vm, BuiltinType::ValueError, &[message]);
    let notes = Value::NONE;
    named_class_note(&mut vm, error, notes);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: message\n"
    );
    let notes = string::from_str(&mut vm.rt, "hello").expect("str");
    named_class_note(&mut vm, error, notes);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: message\n'hello'\n"
    );
    let notes = support::int(42);
    named_class_note(&mut vm, error, notes);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: message\n42\n"
    );
    let bad_note =
        native_class(&mut vm, "BadNote", BuiltinType::Object, BROKEN_STRING).value(&vm.rt);
    let bad_note = call::call(&mut vm.rt, bad_note, &[], Value::NONE).expect("bad note");
    let first = string::from_str(&mut vm.rt, "a\nb").expect("str");
    let second = string::from_str(&mut vm.rt, "trailing\n").expect("str");
    let notes =
        list::from_slice(&mut vm.rt, &[first, second, Value::NONE, bad_note]).expect("notes");
    named_class_note(&mut vm, error, notes);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: message\na\nb\ntrailing\n\nNone\n<note str() failed>\n"
    );
}

fn named_class_note(vm: &mut VmThread, exception: Value, notes: Value) {
    let key = vm.rt.name(Name::Notes);
    attribute::setattr(&mut vm.rt, exception, key, notes).expect("notes");
}

#[test]
fn type_names_and_failed_lookups_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let class = native_class(
        &mut vm,
        "BrokenError",
        BuiltinType::Exception,
        BROKEN_STRING,
    )
    .value(&vm.rt);
    let error = call::call(&mut vm.rt, class, &[], Value::NONE).expect("error");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "BrokenError: <exception str() failed>\n"
    );
    let class =
        native_class(&mut vm, "NoteError", BuiltinType::Exception, BROKEN_NOTES).value(&vm.rt);
    let message = string::from_str(&mut vm.rt, "msg").expect("str");
    let error = call::call(&mut vm.rt, class, &[message], Value::NONE).expect("error");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "NoteError: msg\nIgnored error getting __notes__: ValueError('bad notes')\n"
    );
    let class = native_class(&mut vm, "RemoteError", BuiltinType::Exception, &[]);
    let module = string::from_str(&mut vm.rt, "remote").expect("module");
    named_class_member(&mut vm, class, "__module__", module);
    let class = class.value(&vm.rt);
    let error = call::call(&mut vm.rt, class, &[message], Value::NONE).expect("error");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "remote.RemoteError: msg\n"
    );
    let meta = native_class(&mut vm, "HiddenMeta", BuiltinType::Type, HIDDEN_META);
    let name = string::from_str(&mut vm.rt, "HiddenError").expect("name");
    let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
    let bases = tuple::from_slice(&mut vm.rt, &[base]).expect("bases");
    let namespace = dict::new(&mut vm.rt).expect("namespace");
    let class = typeops::call_type(&mut vm.rt, meta, &[name, bases, namespace], Value::NONE)
        .expect("hidden class");
    let error = call::call(&mut vm.rt, class, &[message], Value::NONE).expect("error");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "<unknown>.HiddenError: msg\n"
    );
}

#[test]
fn missing_source_repetition_and_pending_exception_preservation() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let message = string::from_str(&mut vm.rt, "x").expect("str");
    let error = exception(&mut vm, BuiltinType::ValueError, &[message]);
    let mut head = Value::NONE;
    for _ in 0..7 {
        head = entry(
            &mut vm,
            head,
            "<x2-missing-source>",
            "f",
            Location::line(2),
        );
    }
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    let _ = vm.rt.raise(Exc::RuntimeError, "pending");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "Traceback (most recent call last):\n  File \"<x2-missing-source>\", line 2, in f\n  File \"<x2-missing-source>\", line 2, in f\n  File \"<x2-missing-source>\", line 2, in f\n  [Previous line repeated 4 more times]\nValueError: x\n"
    );
    assert!(vm.rt.pending_matches(Exc::RuntimeError));
    assert_eq!(support::describe_pending(&mut vm), "RuntimeError: pending");
}

static CORPUS_CASES: &[Case] = &[
    Case {
        name: "corpus/t3/uncaught/nested_call.py",
        source: "# tier: 3\n# features: uncaught\n# expect: error: ValueError\ndef inner(): raise ValueError('deep')\ndef middle(): inner()\ndef outer(): middle()\nprint('before')\nouter()\n",
        class: BuiltinType::ValueError,
        message: "deep",
        frames: &[
            (
                "<module>",
                Location {
                    line: 8,
                    end_line: 8,
                    col: 0,
                    end_col: 7,
                },
            ),
            (
                "outer",
                Location {
                    line: 6,
                    end_line: 6,
                    col: 13,
                    end_col: 21,
                },
            ),
            (
                "middle",
                Location {
                    line: 5,
                    end_line: 5,
                    col: 14,
                    end_col: 21,
                },
            ),
            (
                "inner",
                Location {
                    line: 4,
                    end_line: 4,
                    col: 13,
                    end_col: 37,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 8, in <module>\n    outer()\n    ~~~~~^^\n  File \"@@FILE@@\", line 6, in outer\n    def outer(): middle()\n                 ~~~~~~^^\n  File \"@@FILE@@\", line 5, in middle\n    def middle(): inner()\n                  ~~~~~^^\n  File \"@@FILE@@\", line 4, in inner\n    def inner(): raise ValueError('deep')\n                 ^^^^^^^^^^^^^^^^^^^^^^^^\nValueError: deep\n",
    },
    Case {
        name: "corpus/t3/uncaught_zero_div.py",
        source: "# tier: 3\n# features: exceptions, uncaught, traceback\n# expect: error: ZeroDivisionError\ndef ratio(a, b):\n    return a / b\n\n\nprint(\"before\", ratio(1, 2))\ntry:\n    ratio(1, 0)\nexcept ZeroDivisionError:\n    print(\"caught once\")\nprint(\"about to fail\")\nratio(3, 0)\nprint(\"never printed\")\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[
            (
                "<module>",
                Location {
                    line: 14,
                    end_line: 14,
                    col: 0,
                    end_col: 11,
                },
            ),
            (
                "ratio",
                Location {
                    line: 5,
                    end_line: 5,
                    col: 11,
                    end_col: 16,
                },
            ),
        ],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 14, in <module>\n    ratio(3, 0)\n    ~~~~~^^^^^^\n  File \"@@FILE@@\", line 5, in ratio\n    return a / b\n           ~~^~~\nZeroDivisionError: division by zero\n",
    },
];

#[test]
fn uncaught_corpus_sources_match_captured_stderr() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    for case in CORPUS_CASES {
        source_case(&mut vm, case);
    }
}

static EDGE_CASES: &[Case] = &[
    Case {
        name: "edge0",
        source: "x\t=\t1 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 1,
                end_line: 1,
                col: 4,
                end_col: 9,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 1, in <module>\n    x\t=\t1 / 0\n        ~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "edge1",
        source: "if True:\n\tx\t= 1 / 0\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 5,
                end_col: 10,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x\t= 1 / 0\n        ~~^~~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "edge2",
        source: "x = (\n\t1\n\t/\n\t0\n)\n",
        class: BuiltinType::ZeroDivisionError,
        message: "division by zero",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 4,
                col: 1,
                end_col: 2,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    1\n    ~\n    /\n    ^\n    0\n    ~\nZeroDivisionError: division by zero\n",
    },
    Case {
        name: "edge3",
        source: "日本 = [1]\nx = 日本[3]\n",
        class: BuiltinType::IndexError,
        message: "list index out of range",
        frames: &[(
            "<module>",
            Location {
                line: 2,
                end_line: 2,
                col: 4,
                end_col: 13,
            },
        )],
        expected: "Traceback (most recent call last):\n  File \"@@FILE@@\", line 2, in <module>\n    x = 日本[3]\n        ~~~~^^^\nIndexError: list index out of range\n",
    },
];

#[test]
fn corpus_chained_tracebacks_match_captured_stderr() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let source = Source::new(
        "# tier: 3\n# features: uncaught, raise_from\n# expect: error: TypeError\ntry: raise KeyError('cause')\nexcept KeyError as e: raise TypeError('outer') from e\n",
    );
    let message = text(&mut vm.rt, "cause");
    let inner = exception(&mut vm, BuiltinType::KeyError, &[message]);
    let mut head = Value::NONE;
    for &(name, location) in std::iter::once(&(
        "<module>",
        Location {
            line: 4,
            end_line: 4,
            col: 5,
            end_col: 28,
        },
    ))
    .rev()
    {
        head = entry(&mut vm, head, source.filename(), name, location);
    }
    traceback::set_exception_field(&mut vm.rt, inner, Name::Traceback, head).expect("traceback");
    let message = text(&mut vm.rt, "outer");
    let error = exception(&mut vm, BuiltinType::TypeError, &[message]);
    let mut head = Value::NONE;
    for &(name, location) in std::iter::once(&(
        "<module>",
        Location {
            line: 5,
            end_line: 5,
            col: 22,
            end_col: 53,
        },
    ))
    .rev()
    {
        head = entry(&mut vm, head, source.filename(), name, location);
    }
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    traceback::set_exception_field(&mut vm.rt, error, Name::Cause, inner).expect("chain");
    assert_eq!(traceback::format_exception(&mut vm, error), "Traceback (most recent call last):\n  File \"@@FILE@@\", line 4, in <module>\n    try: raise KeyError('cause')\n         ^^^^^^^^^^^^^^^^^^^^^^^\nKeyError: 'cause'\n\nThe above exception was the direct cause of the following exception:\n\nTraceback (most recent call last):\n  File \"@@FILE@@\", line 5, in <module>\n    except KeyError as e: raise TypeError('outer') from e\n                          ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^\nTypeError: outer\n".replace("@@FILE@@", source.filename()));
    let source = Source::new(
        "# tier: 3\n# features: uncaught, context\n# expect: error: LookupError\ntry: raise ValueError('context')\nexcept ValueError: raise LookupError('outer')\n",
    );
    let message = text(&mut vm.rt, "context");
    let inner = exception(&mut vm, BuiltinType::ValueError, &[message]);
    let mut head = Value::NONE;
    for &(name, location) in std::iter::once(&(
        "<module>",
        Location {
            line: 4,
            end_line: 4,
            col: 5,
            end_col: 32,
        },
    ))
    .rev()
    {
        head = entry(&mut vm, head, source.filename(), name, location);
    }
    traceback::set_exception_field(&mut vm.rt, inner, Name::Traceback, head).expect("traceback");
    let message = text(&mut vm.rt, "outer");
    let error = exception(&mut vm, BuiltinType::LookupError, &[message]);
    let mut head = Value::NONE;
    for &(name, location) in std::iter::once(&(
        "<module>",
        Location {
            line: 5,
            end_line: 5,
            col: 19,
            end_col: 45,
        },
    ))
    .rev()
    {
        head = entry(&mut vm, head, source.filename(), name, location);
    }
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    traceback::set_exception_field(&mut vm.rt, error, Name::Context, inner).expect("chain");
    assert_eq!(traceback::format_exception(&mut vm, error), "Traceback (most recent call last):\n  File \"@@FILE@@\", line 4, in <module>\n    try: raise ValueError('context')\n         ^^^^^^^^^^^^^^^^^^^^^^^^^^^\nValueError: context\n\nDuring handling of the above exception, another exception occurred:\n\nTraceback (most recent call last):\n  File \"@@FILE@@\", line 5, in <module>\n    except ValueError: raise LookupError('outer')\n                       ^^^^^^^^^^^^^^^^^^^^^^^^^^\nLookupError: outer\n".replace("@@FILE@@", source.filename()));
}

#[test]
fn exception_group_traceback_header_and_margins_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let source = Source::new("raise ExceptionGroup('g', [ValueError('a')])\n");
    let message = text(&mut vm.rt, "a");
    let child = exception(&mut vm, BuiltinType::ValueError, &[message]);
    let children = tuple::from_slice(&mut vm.rt, &[child]).expect("children");
    let error = group(&mut vm, "g", children);
    let head = entry(
        &mut vm,
        Value::NONE,
        source.filename(),
        "<module>",
        Location {
            line: 1,
            end_line: 1,
            col: 0,
            end_col: 44,
        },
    );
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    assert_eq!(traceback::format_exception(&mut vm, error), "  + Exception Group Traceback (most recent call last):\n  |   File \"@@FILE@@\", line 1, in <module>\n  |     raise ExceptionGroup('g', [ValueError('a')])\n  | ExceptionGroup: g (1 sub-exception)\n  +-+---------------- 1 ----------------\n    | ValueError: a\n    +------------------------------------\n".replace("@@FILE@@", source.filename()));
}

#[test]
fn tracebacklimit_uses_the_last_frames_or_hides_the_stack() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let message = text(&mut vm.rt, "x");
    let error = exception(&mut vm, BuiltinType::ValueError, &[message]);
    let mut head = Value::NONE;
    for _ in 0..7 {
        head = entry(
            &mut vm,
            head,
            "<x2-missing-source>",
            "f",
            Location::line(2),
        );
    }
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    let sys_name = text(&mut vm.rt, "sys");
    let sys = module::new(&mut vm.rt, sys_name)
        .expect("sys module")
        .value(&vm.rt);
    let modules = dict::new(&mut vm.rt).expect("modules");
    dict::setitem(
        &mut vm.rt,
        Gc::<Dict>::exact(modules).expect("dict"),
        sys_name,
        sys,
    )
    .expect("sys module entry");
    vm.set_modules(modules);
    named_class_note_limit(&mut vm, sys, 0);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: x\n"
    );
    named_class_note_limit(&mut vm, sys, 2);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "Traceback (most recent call last):\n  File \"<x2-missing-source>\", line 2, in f\n  File \"<x2-missing-source>\", line 2, in f\nValueError: x\n"
    );
}
#[test]
fn syntax_messages_with_false_values_or_broken_str_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[Value::FALSE]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "SyntaxError: <no detail available>\n"
    );
    let class =
        native_class(&mut vm, "BadMessage", BuiltinType::Object, BROKEN_STRING).value(&vm.rt);
    let bad_message = call::call(&mut vm.rt, class, &[], Value::NONE).expect("message");
    let error = exception(&mut vm, BuiltinType::SyntaxError, &[bad_message]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "  File \"<string>\", line 0\nSyntaxError: <exception str() failed>\n"
    );
}

#[test]
fn absent_positions_and_stderr_surrogate_escaping_match_the_oracle() {
    let mut vm = support::start_vm(support::config(Driver::Match, false, true));
    let message = text(&mut vm.rt, "division by zero");
    let error = exception(&mut vm, BuiltinType::ZeroDivisionError, &[message]);
    let head = entry(
        &mut vm,
        Value::NONE,
        "<no-positions>",
        "<module>",
        Location::NONE,
    );
    traceback::set_exception_field(&mut vm.rt, error, Name::Traceback, head).expect("traceback");
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "Traceback (most recent call last):\n  File \"<no-positions>\", line -1, in <module>\nZeroDivisionError: division by zero\n"
    );
    let message = string::from_code_points(&mut vm.rt, &[0xd800]).expect("surrogate");
    let error = exception(&mut vm, BuiltinType::ValueError, &[message]);
    assert_eq!(
        traceback::format_exception(&mut vm, error),
        "ValueError: \\ud800\n"
    );
}

fn named_class_note_limit(vm: &mut VmThread, sys: Value, limit: i64) {
    let key = intern::intern_static(&mut vm.rt, "tracebacklimit").expect("intern");
    attribute::setattr(&mut vm.rt, sys, key, support::int(limit)).expect("limit");
}
