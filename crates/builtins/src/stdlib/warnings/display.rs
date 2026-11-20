//! Warning presentation through the unchanged Python warnings module and its hooks.

use super::{Access, import_module, method, warnings_attr};
use abi::Value;
use objects::dict;
use objects::string::{self, Str};
use objects::{BuiltinType, Exc, Gc, PyResult, Slot, attribute, call, intern, list, mro, repr};
use vm::VmThread;

/// Reuses importlib's loader validation and retrieves the explicit warning's source line;
/// `None` when the loader cannot provide it (CPython 3.15's optional source line).
pub(super) fn source_line(vm: &mut VmThread, globals: Value, lineno: i32) -> PyResult<Value> {
    let bootstrap = import_module(vm, "importlib._bootstrap_external")?;
    let loader = method(&mut vm.rt, bootstrap, "_bless_my_loader", &[globals])?;
    let namespace = dict::storage(globals).expect("module globals dict or frozendict");
    // `__spec__.name` is preferred: `__name__` is "__main__" for a script.
    let spec_key = vm.rt.name(objects::Name::Spec);
    let name = match dict::lookup(&mut vm.rt, namespace, spec_key)? {
        Some(spec) => {
            let key = intern::intern_static(&mut vm.rt, "name")?;
            attribute::getattr_opt(&mut vm.rt, spec, key)?.filter(|name| !name.is_none())
        }
        None => None,
    };
    let name = if let Some(name) = name {
        name
    } else {
        let key = vm.rt.name(objects::Name::DunderName);
        let Some(name) = dict::lookup(&mut vm.rt, namespace, key)? else {
            return Ok(Value::NONE);
        };
        name
    };
    let key = intern::intern_static(&mut vm.rt, "get_source")?;
    let Some(get_source) = attribute::getattr_opt(&mut vm.rt, loader, key)? else {
        return Ok(Value::NONE);
    };
    let source = match call::call(&mut vm.rt, get_source, &[name], Value::NONE) {
        Ok(source) => source,
        Err(_) if vm.rt.catch(Exc::ImportError) => return Ok(Value::NONE),
        Err(error) => return Err(error),
    };
    if source.is_none() {
        return Ok(Value::NONE);
    }
    if Gc::<Str>::downcast(source).is_none() {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "bad argument type for built-in operation"));
    }
    // `PyUnicode_Splitlines`: str's own method, whatever a subclass overrides.
    let key = intern::intern_static(&mut vm.rt, "splitlines")?;
    let key = Gc::<Str>::downcast(key).expect("interned string");
    let splitlines = mro::lookup(vm.rt.ty(BuiltinType::Str), key).expect("str.splitlines");
    let lines = call::call(&mut vm.rt, splitlines, &[source], Value::NONE)?;
    let lines = Gc::<list::List>::downcast(lines).expect("str.splitlines returns list");
    let index = usize::try_from(lineno)
        .ok()
        .and_then(|line| line.checked_sub(1));
    Ok(index
        .and_then(|index| list::item_at(lines, index))
        .unwrap_or(Value::NONE))
}

/// Invokes Python's replaceable warning presentation hook, with CPython's startup fallback.
pub(super) fn show(
    vm: &mut VmThread,
    message: Value,
    category: Value,
    text: Value,
    filename: Value,
    lineno: i32,
    source_line: Value,
    source: Value,
    module: Value,
) -> PyResult<()> {
    let Some(show) = warnings_attr(vm, "_showwarnmsg", Access::Import)? else {
        fallback(vm, category, text, filename, lineno, source_line);
        return Ok(());
    };
    if !show.is_func() && vm.rt.type_of(show).slot(Slot::Call).is_none() {
        return Err(vm.rt.raise(
            Exc::TypeError,
            "warnings._showwarnmsg() must be set to a callable",
        ));
    }
    let constructor = warnings_attr(vm, "WarningMessage", Access::Loaded)?.ok_or_else(|| {
        vm.rt
            .raise(Exc::RuntimeError, "unable to get warnings.WarningMessage")
    })?;
    let line = Value::int(lineno as i64).expect("C int fits immediate");
    // CPython passes the explicit source line and the module; an absent module ends the
    // argument list, so `WarningMessage` keeps its default.
    let arguments = [
        message,
        category,
        filename,
        line,
        Value::NONE,
        source_line,
        source,
        module,
    ];
    let count = if module == Value::MISSING { 7 } else { 8 };
    let warning = call::call(&mut vm.rt, constructor, &arguments[..count], Value::NONE)?;
    call::call(&mut vm.rt, show, &[warning], Value::NONE)?;
    Ok(())
}

fn fallback(
    vm: &mut VmThread,
    category: Value,
    text: Value,
    filename: Value,
    lineno: i32,
    source_line: Value,
) {
    let result: PyResult<()> = (|| {
        let name = vm.rt.name(objects::Name::DunderName);
        let name = attribute::getattr(&mut vm.rt, category, name)?;
        let key = intern::intern_static(&mut vm.rt, "stderr")?;
        let sys = vm.sys_module();
        let stderr = attribute::getattr_opt(&mut vm.rt, sys, key)?;
        let Some(stderr) = stderr else {
            eprintln!("lost sys.stderr");
            return Ok(());
        };
        let line = string::from_str(&mut vm.rt, &format!(":{lineno}: "))?;
        let separator = vm.rt.shared().consts.latin1_chars[58];
        let space = vm.rt.shared().consts.latin1_chars[32];
        let newline = vm.rt.shared().consts.latin1_chars[10];
        for value in [filename, line, name, separator, space, text, newline] {
            let value = repr::to_str(&mut vm.rt, value)?;
            method(&mut vm.rt, stderr, "write", &[value])?;
        }
        if !source_line.is_none() {
            method(&mut vm.rt, stderr, "write", &[source_line])?;
            method(&mut vm.rt, stderr, "write", &[newline])?;
        } else if let Some(filename) = Gc::<Str>::downcast(filename)
            && let Ok(source) = std::fs::read_to_string(filename.to_string())
            && let Some(line) = usize::try_from(lineno)
                .ok()
                .and_then(|line| line.checked_sub(1))
                .and_then(|index| source.lines().nth(index))
        {
            let text = string::from_str(
                &mut vm.rt,
                &format!("  {}\n", line.trim_start_matches([' ', '\t', '\u{c}'])),
            )?;
            method(&mut vm.rt, stderr, "write", &[text])?;
        }
        Ok(())
    })();
    if result.is_err() {
        vm.rt.clear_exception();
    }
}
