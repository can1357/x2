//! Warning presentation through the unchanged Python warnings module and its hooks.

use super::{Access, import_module, method, warnings_attr};
use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, Slot, attribute, call, intern, list, repr};
use vm::VmThread;

/// Reuses importlib's loader validation and retrieves the explicit warning's source line.
pub(super) fn source_line(vm: &mut VmThread, globals: Value, lineno: i32) -> PyResult<Value> {
    let bootstrap = import_module(vm, "importlib._bootstrap_external")?;
    let loader = method(&mut vm.rt, bootstrap, "_bless_my_loader", &[globals])?;
    let namespace = Gc::<Dict>::downcast(globals).expect("module globals dict");
    let name = vm.rt.name(objects::Name::DunderName);
    let Some(name) = dict::lookup(&mut vm.rt, namespace, name)? else {
        return Ok(Value::NONE);
    };
    let key = intern::intern_static(&mut vm.rt, "get_source")?;
    let Some(get_source) = attribute::getattr_opt(&mut vm.rt, loader, key)? else {
        return Ok(Value::NONE);
    };
    let source = call::call(&mut vm.rt, get_source, &[name], Value::NONE)?;
    if source.is_none() {
        return Ok(Value::NONE);
    }
    if Gc::<Str>::downcast(source).is_none() {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "bad argument type for built-in operation"));
    }
    let lines = method(&mut vm.rt, source, "splitlines", &[])?;
    let lines = Gc::<list::List>::downcast(lines).expect("str.splitlines returns list");
    let index = usize::try_from(lineno)
        .ok()
        .and_then(|line| line.checked_sub(1));
    index
        .and_then(|index| list::item_at(lines, index))
        .ok_or_else(|| vm.rt.raise(Exc::IndexError, "list index out of range"))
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
    let warning = call::call(
        &mut vm.rt,
        constructor,
        &[
            message,
            category,
            filename,
            line,
            Value::NONE,
            Value::NONE,
            source,
        ],
        Value::NONE,
    )?;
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
        let separator = vm.rt.consts.latin1_chars[58];
        let space = vm.rt.consts.latin1_chars[32];
        let newline = vm.rt.consts.latin1_chars[10];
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
