//! The native `_suggestions` module: `_generate_suggestions`, which `traceback` needs for
//! keyword typo hints (`Did you mean 'import'?`) and uses for name and attribute hints.
//!
//! The metric is the VM's port of `_Py_CalculateSuggestions` ([`vm::call::suggestion`]),
//! so the traceback module and the native error renderer agree.

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, intern, list, string};
use vm::VmThread;

/// A candidate or the wrong name as UTF-8, raising `UnicodeEncodeError` for surrogates as
/// `PyUnicode_AsUTF8AndSize` does.
fn utf8(rt: &mut Rt, text: Gc<string::Str>) -> PyResult<String> {
    if string::code_points(text).any(|point| (0xD800..0xE000).contains(&point)) {
        let encoding = intern::intern_static(rt, "utf-8")?;
        let errors = intern::intern_static(rt, "strict")?;
        string::encode(rt, text, encoding, errors)?;
    }
    Ok(text.to_string())
}

fn generate_suggestions(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (candidates, item) = (args[0], args[1]);
    let Some(name) = Gc::<string::Str>::downcast(item) else {
        let message = format!(
            "_generate_suggestions() argument 2 must be str, not {}",
            rt.type_name(item)
        );
        return Err(rt.raise(Exc::TypeError, message));
    };
    let Some(entries) = Gc::<list::List>::exact(candidates) else {
        return Err(rt.raise(Exc::TypeError, "candidates must be a list"));
    };
    let mut texts = Vec::with_capacity(list::len(entries));
    let mut index = 0;
    while let Some(entry) = list::item_at(entries, index) {
        let Some(text) = Gc::<string::Str>::downcast(entry) else {
            return Err(rt.raise(
                Exc::TypeError,
                "all elements in 'candidates' must be strings",
            ));
        };
        texts.push(text);
        index += 1;
    }
    if texts.len() >= 750 {
        return Ok(Value::NONE);
    }
    let name = utf8(rt, name)?;
    let mut spellings = Vec::with_capacity(texts.len());
    for &text in &texts {
        spellings.push(utf8(rt, text)?);
    }
    let Some(best) = vm::call::suggestion(&name, &spellings) else {
        return Ok(Value::NONE);
    };
    let position = spellings
        .iter()
        .position(|spelling| core::ptr::eq(spelling.as_str(), best))
        .expect("suggestion is a candidate");
    Ok(list::item_at(entries, position).expect("candidate index"))
}

static GENERATE_SUGGESTIONS: MethodDef = MethodDef::method(
    "_generate_suggestions",
    NativeFn::Positional {
        min: 2,
        max: 2,
        f: generate_suggestions,
    },
)
.with_doc(
    "_generate_suggestions($module, candidates, item, /)\n--\n\nReturns the candidate in candidates that's closest to item",
);

/// Creates `_suggestions`, the spelling-suggestion helper behind `traceback`'s hints.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_suggestions")?;
    crate::module::native(&mut vm.rt, module, &GENERATE_SUGGESTIONS)?;
    Ok(module)
}
