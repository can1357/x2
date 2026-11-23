//! JavaScriptCore's `TypeError` texts for calling a value that is not a function, as Bun
//! reports them: `o.foo is not a function. (In 'o.foo(1)', 'o.foo' is undefined)`.
//!
//! The callee and call texts come from the call instruction's source span (the method name
//! through the closing parenthesis), widened backwards over the member expression it ends
//! (`o.a.`, `this.`, `x[0].`, `f().`). Without a readable source the message names the value
//! (`undefined is not a function`).

use abi::Value;
use objects::string::Str;
use objects::{Gc, PyResult, Rt};

use super::ops_helpers::{get_prop, number_to_text};
use super::{is_callable, name, symbols, type_error};
use crate::state::VmThread;

/// The `TypeError` for calling `callee`, which is not callable, from the innermost JS frame.
pub(crate) fn not_a_function(vm: &mut VmThread, callee: Value) -> objects::Raised {
    let texts = call_texts(vm);
    let rt = &mut vm.rt;
    let shown = match describe(rt, callee) {
        Ok(shown) => shown,
        Err(raised) => return raised,
    };
    match texts {
        Some((callee_text, call_text)) => type_error(
            rt,
            format_args!("{callee_text} is not a function. (In '{call_text}', '{callee_text}' is {shown})"),
        ),
        None => type_error(rt, format_args!("{shown} is not a function")),
    }
}

/// JSC's `TypeError` for `new` of the function `callee`, which is not a constructor, from the
/// innermost JS frame: `function is not a constructor (evaluating 'new BigInt(1)')`, the
/// expression read from the source (an empty argument list left out, as Bun prints it).
pub(crate) fn not_a_constructor(vm: &mut VmThread) -> objects::Raised {
    let text = new_expression_text(vm);
    let rt = &mut vm.rt;
    match text {
        Some(text) => type_error(rt, format_args!("function is not a constructor (evaluating '{text}')")),
        None => type_error(rt, "function is not a constructor"),
    }
}

/// The source text of the `new` expression the innermost frame's current instruction runs.
fn new_expression_text(vm: &VmThread) -> Option<String> {
    let frame = vm.python_frames().next()?;
    if !frame.function.code().has_flags(compiler::CodeFlags::JS) {
        return None;
    }
    let (_, call) = call_texts(vm)?;
    let call = call.strip_prefix("new ").unwrap_or(&call).trim_start();
    let call = call.strip_suffix("()").unwrap_or(call);
    Some(format!("new {call}"))
}

/// Whether a call of `callee` from the innermost frame needs [`not_a_function`]: the
/// frame runs JS code and `callee` cannot be called.
pub(crate) fn js_call_of_non_callable(vm: &VmThread, callee: Value) -> bool {
    !is_callable(&vm.rt, callee)
        && vm
            .python_frames()
            .next()
            .is_some_and(|frame| frame.function.code().has_flags(compiler::CodeFlags::JS))
}

/// Whether the innermost JS frame's current instruction is part of a call the compiler
/// lowered to `.call`/`.apply` (`o[k](…)`, `f(...args)`): its source is a call whose callee
/// text does not itself end in `.call`/`.apply`.
pub(crate) fn lowered_call(vm: &VmThread) -> bool {
    vm.python_frames()
        .next()
        .is_some_and(|frame| frame.function.code().has_flags(compiler::CodeFlags::JS))
        && call_texts(vm).is_some_and(|(callee, _)| !callee.ends_with(".call") && !callee.ends_with(".apply"))
}

/// JSC's description of a value in the `(In …)` part: `undefined`, `null`, numbers and
/// booleans as text, strings quoted, objects as `an instance of <constructor name>`.
fn describe(rt: &mut Rt, value: Value) -> PyResult<String> {
    if value.is_undefined() {
        return Ok("undefined".to_owned());
    }
    if value.is_none() {
        return Ok("null".to_owned());
    }
    if value.is_bool() {
        return Ok(if value == Value::TRUE { "true" } else { "false" }.to_owned());
    }
    if value.is_int() {
        return Ok(value.as_int().to_string());
    }
    if value.is_float() {
        return Ok(number_to_text(value.as_f64()));
    }
    if let Some(text) = Gc::<Str>::exact(value) {
        return Ok(format!("\"{}\"", super::rust_text(text)));
    }
    if symbols::is_symbol(rt, value) {
        let shown = symbols::descriptive_string(rt, value)?;
        return Ok(Gc::<Str>::exact(shown).map_or_default(super::rust_text));
    }
    let key = name(rt, "constructor")?;
    let constructor = get_prop(rt, value, key).unwrap_or(Value::UNDEFINED);
    if !constructor.is_undefined() && !constructor.is_none() {
        let key = name(rt, "name")?;
        if let Ok(shown) = get_prop(rt, constructor, key)
            && let Some(text) = Gc::<Str>::exact(shown)
            && objects::string::len(text) != 0
        {
            return Ok(format!("an instance of {}", super::rust_text(text)));
        }
    }
    Ok("an instance of Object".to_owned())
}

/// The callee expression's text and the whole call's text of the innermost frame's current
/// call instruction, read from its source file.
fn call_texts(vm: &VmThread) -> Option<(String, String)> {
    let frame = vm.python_frames().next()?;
    let code = frame.function.code();
    let location = code.location(frame.offset());
    if location.line == 0 || location.line != location.end_line {
        return None;
    }
    let filename = Gc::<Str>::exact(code.filename()).map(super::rust_text)?;
    let source = std::fs::read_to_string(filename).ok()?;
    let line = source.lines().nth(usize::try_from(location.line).ok()? - 1)?;
    let (col, end) = (usize::try_from(location.col).ok()?, usize::try_from(location.end_col).ok()?);
    let open = col + argument_list_start(line.get(col..end)?)?;
    let start = member_expression_start(line.as_bytes(), col);
    let callee = line.get(start..open)?.trim_end();
    let call = line.get(start..end)?;
    (!callee.is_empty()).then(|| (callee.to_owned(), call.to_owned()))
}

/// The byte offset in `span` (a call ending in `)`) of the `(` opening its argument list.
fn argument_list_start(span: &str) -> Option<usize> {
    let bytes = span.as_bytes();
    if bytes.last() != Some(&b')') {
        return None;
    }
    let mut depth = 0_usize;
    for index in (0..bytes.len()).rev() {
        match bytes[index] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return (bytes[index] == b'(').then_some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// Widens a callee that starts at `start` (a method name) backwards over the member
/// expression it belongs to: `a.b.`, `this.`, `x[0].`, `f().`, `o?.`.
fn member_expression_start(line: &[u8], mut start: usize) -> usize {
    loop {
        let mut cursor = start;
        while cursor > 0 && line[cursor - 1] == b' ' {
            cursor -= 1;
        }
        if cursor == 0 || line[cursor - 1] != b'.' {
            return start;
        }
        cursor -= 1;
        if cursor > 0 && line[cursor - 1] == b'?' {
            cursor -= 1;
        }
        // The object: an identifier, or a bracketed or called expression with its head.
        let mut object_end = cursor;
        loop {
            match object_end.checked_sub(1).map(|index| line[index]) {
                Some(b')' | b']') => {
                    let Some(open) = matching_open(line, object_end - 1) else { return start };
                    object_end = open;
                }
                _ => break,
            }
        }
        let mut object_start = object_end;
        while object_start > 0 && (line[object_start - 1].is_ascii_alphanumeric() || matches!(line[object_start - 1], b'_' | b'$')) {
            object_start -= 1;
        }
        if object_start == cursor {
            return start;
        }
        start = object_start;
    }
}

/// The index of the bracket opening the one closing at `close`.
fn matching_open(line: &[u8], close: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for index in (0..=close).rev() {
        match line[index] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}
