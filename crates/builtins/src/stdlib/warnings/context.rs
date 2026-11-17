//! Native argument validation and warning source-frame attribution.

use super::{Explicit, emit, locked};
use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Type, TypeFlags, int, intern, mro, number, typeops,
};
use vm::{VmThread, frame::PythonFrame};

fn bind<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
    positional_limit: usize,
) -> PyResult<[Value; N]> {
    let names = Gc::<Tuple>::downcast(names);
    let keywords = names.map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most {N} arguments ({} given)",
                args.len()
            ),
        ));
    }
    if positional > positional_limit {
        return Err(rt.raise(Exc::TypeError, format!("{function}() takes at most {positional_limit} positional arguments ({positional} given)")));
    }
    for (index, parameter) in parameters
        .iter()
        .enumerate()
        .take(required)
        .skip(positional)
    {
        if !(0..keywords).any(|i| {
            crate::module::name_is(tuple::item(names.expect("keyword tuple"), i), parameter)
        }) {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() missing required argument '{parameter}' (pos {})",
                    index + 1
                ),
            ));
        }
    }
    let mut result = [Value::MISSING; N];
    result[..positional].copy_from_slice(&args[..positional]);
    for i in 0..keywords {
        let key = tuple::item(names.expect("keyword tuple"), i);
        let Some(index) = parameters
            .iter()
            .position(|name| crate::module::name_is(key, name))
        else {
            let name = Gc::<Str>::downcast(key).expect("keyword str");
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{function}() got an unexpected keyword argument '{}'",
                    *name
                ),
            ));
        };
        if result[index] != Value::MISSING {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {function}() given by name ('{}') and position ({})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
        result[index] = args[positional + i];
    }
    Ok(result)
}

/// Converts an index with CPython's `Py_ssize_t` overflow wording.
pub(super) fn ssize(rt: &mut Rt, value: Value) -> PyResult<isize> {
    let integer = number::index(rt, value)?;
    int::to_i64(integer)
        .and_then(|v| isize::try_from(v).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C ssize_t",
            )
        })
}

fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let integer = number::index(rt, value)?;
    int::to_i64(integer)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or_else(|| {
            rt.raise(
                Exc::OverflowError,
                "Python int too large to convert to C int",
            )
        })
}

/// Resolves an existing warning instance's category and validates the selected warning class.
pub(super) fn category(rt: &mut Rt, message: Value, category: Value) -> PyResult<Value> {
    let warning = rt.ty(BuiltinType::Warning);
    // An exact type check: CPython 3.15 no longer consults `__instancecheck__` here.
    if mro::is_subtype(rt.type_of(message), warning) {
        return Ok(rt.type_of(message).value(rt));
    }
    if category.is_none() || category == Value::MISSING {
        return Ok(rt.ty(BuiltinType::UserWarning).value(rt));
    }
    let Some(class) = Gc::<Type>::downcast(category) else {
        let ty = rt.type_of(category);
        let name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("category must be a Warning subclass, not '{name}'"),
        ));
    };
    if !mro::is_subtype(class, warning) {
        let name = typeops::fully_qualified_name(rt, class)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("category must be a Warning subclass, not class '{name}'"),
        ));
    }
    Ok(category)
}

/// Parses the native `warn` signature before selecting its Python source frame.
pub(super) fn warn_python(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [message, category_value, stacklevel, source, prefixes] = bind(
        rt,
        "warn",
        args,
        names,
        [
            "message",
            "category",
            "stacklevel",
            "source",
            "skip_file_prefixes",
        ],
        1,
        4,
    )?;
    let mut stacklevel = if stacklevel == Value::MISSING {
        1
    } else {
        ssize(rt, stacklevel)?
    };
    let prefixes = if prefixes == Value::MISSING {
        rt.consts.empty_tuple
    } else {
        if Gc::<Tuple>::downcast(prefixes).is_none() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "warn() argument 'skip_file_prefixes' must be tuple, not {}",
                    rt.type_name(prefixes)
                ),
            ));
        }
        prefixes
    };
    let category = category(rt, message, category_value)?;
    if tuple::len(Gc::<Tuple>::downcast(prefixes).expect("prefix tuple")) != 0 {
        stacklevel = stacklevel.max(2);
    }
    let source = if source == Value::MISSING {
        Value::NONE
    } else {
        source
    };
    // SAFETY: native functions receive the runtime of their enclosing interpreter.
    warn_at(
        // SAFETY: native functions receive the runtime of their enclosing interpreter.
        unsafe { VmThread::from_rt(rt) },
        message,
        category,
        stacklevel,
        source,
        prefixes,
    )?;
    Ok(Value::NONE)
}

/// Parses `warn_explicit` and obtains optional loader-provided source before filtering.
pub(super) fn warn_explicit_python(
    rt: &mut Rt,
    _: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [
        message,
        category,
        filename,
        lineno,
        module,
        registry,
        globals,
        source,
    ] = bind(
        rt,
        "warn_explicit",
        args,
        names,
        [
            "message",
            "category",
            "filename",
            "lineno",
            "module",
            "registry",
            "module_globals",
            "source",
        ],
        4,
        8,
    )?;
    if !rt.has_type_flags(filename, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "warn_explicit() argument 'filename' must be str, not {}",
                rt.type_name(filename)
            ),
        ));
    }
    let lineno = c_int(rt, lineno)?;
    let globals = if globals == Value::MISSING {
        Value::NONE
    } else {
        globals
    };
    if !globals.is_none() && objects::dict::storage(globals).is_none() {
        let ty = rt.type_of(globals);
        let name = typeops::fully_qualified_name(rt, ty)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("module_globals must be a dict or a frozendict, not {name}"),
        ));
    }
    // SAFETY: native functions receive the runtime of their enclosing interpreter.
    let vm = unsafe { VmThread::from_rt(rt) };
    let source_line = if globals.is_none() {
        Value::NONE
    } else {
        super::display::source_line(vm, globals, lineno)?
    };
    let registry = if registry == Value::MISSING {
        Value::NONE
    } else {
        registry
    };
    let source = if source == Value::MISSING {
        Value::NONE
    } else {
        source
    };
    locked(vm, |vm| {
        emit(
            vm,
            Explicit {
                message,
                category,
                filename,
                lineno,
                module,
                registry,
                source_line,
                source,
            },
        )
    })?;
    Ok(Value::NONE)
}

fn filename(frame: PythonFrame) -> Gc<Str> {
    Gc::<Str>::downcast(frame.function.code().filename()).expect("code filename")
}

fn contains_ascii(text: Gc<Str>, needle: &[u8]) -> bool {
    let length = string::len(text);
    (0..=length.saturating_sub(needle.len())).any(|start| {
        start + needle.len() <= length
            && needle
                .iter()
                .enumerate()
                .all(|(i, &byte)| string::code_point_at(text, start + i) == u32::from(byte))
    })
}

fn internal(frame: PythonFrame) -> bool {
    let filename = filename(frame);
    contains_ascii(filename, b"importlib") && contains_ascii(filename, b"_bootstrap")
}

fn skip(frame: PythonFrame, prefixes: Gc<Tuple>) -> bool {
    let filename = filename(frame);
    (0..tuple::len(prefixes)).any(|i| {
        let prefix = Gc::<Str>::downcast(tuple::item(prefixes, i)).expect("validated prefix str");
        string::len(prefix) <= string::len(filename)
            && string::code_points(filename)
                .take(string::len(prefix))
                .eq(string::code_points(prefix))
    })
}

/// Selects the warning's live frame, globals and registry without materializing frame objects.
pub(super) fn warn_at(
    vm: &mut VmThread,
    message: Value,
    category: Value,
    stacklevel: isize,
    source: Value,
    prefixes: Value,
) -> PyResult<()> {
    let prefixes = Gc::<Tuple>::downcast(prefixes).expect("prefix tuple");
    for i in 0..tuple::len(prefixes) {
        let value = tuple::item(prefixes, i);
        if !vm.rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
            return Err(vm.rt.raise(
                Exc::TypeError,
                format!(
                    "Found non-str '{}' in skip_file_prefixes.",
                    vm.rt.type_name(value)
                ),
            ));
        }
    }
    let selected = {
        let mut frames = vm.python_frames();
        let mut selected = frames.next();
        let raw = stacklevel <= 0 || selected.is_some_and(internal);
        for _ in 1..stacklevel {
            selected = if raw {
                frames.next()
            } else {
                frames.find(|frame| !internal(*frame) && !skip(*frame, prefixes))
            };
            if selected.is_none() {
                break;
            }
        }
        selected
    };
    let (globals, filename, lineno) = if let Some(selected) = selected {
        let function = selected.function;
        let code = function.code();
        let line = code.location(selected.offset()).line;
        (function.globals(), code.filename(), line as i32)
    } else {
        let module = Gc::<vm::module::Module>::downcast(vm.sys_module()).expect("sys module");
        let globals = vm::module::namespace(module).value(&vm.rt);
        let filename = intern::intern_static(&mut vm.rt, "<sys>")?;
        (globals, filename, 0)
    };
    let globals = Gc::<Dict>::downcast(globals).expect("frame globals");
    // A finalizer the collector runs (an unclosed file's `ResourceWarning`) interrupts
    // whatever code allocated last, possibly in the middle of iterating its globals; CPython
    // would have finalized when the last reference dropped. Its warnings keep the filename,
    // line and module of the frame they are attributed to but record in a runtime registry,
    // never in an interrupted frame's globals.
    let entry = vm.rt.finalizer_frame();
    let interrupted =
        !entry.is_null() && selected.is_none_or(|frame| frame.base.cast_const() <= entry);
    let registry_key = intern::intern_static(&mut vm.rt, "__warningregistry__")?;
    let registry = if interrupted {
        // One registry per file, as each module's globals would hold one.
        let registries = super::finalizer_registry(vm)?;
        let registries = Gc::<Dict>::downcast(registries).expect("finalizer registries");
        if let Some(value) = dict::lookup(&mut vm.rt, registries, filename)? {
            value
        } else {
            let registry = dict::new(&mut vm.rt)?;
            dict::setitem(&mut vm.rt, registries, filename, registry)?;
            registry
        }
    } else if let Some(value) = dict::lookup(&mut vm.rt, globals, registry_key)? {
        value
    } else {
        let registry = dict::new(&mut vm.rt)?;
        dict::setitem(&mut vm.rt, globals, registry_key, registry)?;
        registry
    };
    let name = vm.rt.name(objects::Name::DunderName);
    let module = match dict::lookup(&mut vm.rt, globals, name)? {
        Some(value) if value.is_none() || vm.rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) => {
            value
        }
        _ => intern::intern_static(&mut vm.rt, "<string>")?,
    };
    locked(vm, |vm| {
        emit(
            vm,
            Explicit {
                message,
                category,
                filename,
                lineno,
                module,
                registry,
                source_line: Value::NONE,
                source,
            },
        )
    })
}
