//! Script-facing JIT introspection for Python (`_jit`) and JavaScript (`internal:jit`).
//!
//! Both namespaces use the same native bodies. Report bodies copy out what they need
//! from borrowed engine state before allocating any guest objects.

mod baseline;
mod control;
pub(crate) mod events;
pub(crate) mod inline_ir;
mod options;
mod read;
mod trace;

use abi::Value;
use objects::{Gc, Rt, descr};
use vm::VmThread;
use vm::binding::{Fault, native_module};
use vm::code::Code;
use vm::function::Function;

use crate::engine::Engine;

/// The interpreter's engine, if installed.
fn installed_engine<'a>(rt: &Rt) -> Option<&'a Engine> {
    // SAFETY: introspection bodies run with the linked runtime of the executing VM thread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let ptr = vm.jit_engine_ptr()?;
    // SAFETY: the interpreter owns the engine while the current native is running.
    // Callers use the reference only within that native; the guest cannot replace it.
    unsafe { ptr.as_ref() }.as_any().downcast_ref::<Engine>()
}

/// The calling thread's engine, provided its state can be borrowed.
pub(crate) fn engine<'a>(rt: &mut Rt) -> Result<&'a Engine, Fault> {
    let engine = installed_engine(rt).ok_or_else(|| Fault::runtime("no JIT engine"))?;
    drop(engine.state.try_borrow().map_err(|_| busy())?);
    Ok(engine)
}

/// The fault raised when an introspection operation cannot borrow engine state.
pub(crate) fn busy() -> Fault {
    Fault::runtime("engine busy")
}

/// The code object named by a code object, function or bound method.
pub(crate) fn code_arg(rt: &mut Rt, value: Value) -> Result<Gc<Code>, Fault> {
    Gc::<Code>::downcast(value)
        .or_else(|| function_arg(value).map(|function| function.code()))
        .ok_or_else(|| {
            Fault::type_error(format!(
                "expected a code object or function, not {}",
                rt.type_name(value)
            ))
        })
}

/// The function object named by a function or bound method.
pub(crate) fn function_arg(value: Value) -> Option<Gc<Function>> {
    let value = Gc::<descr::BoundMethod>::downcast(value).map_or(value, |method| method.function());
    Gc::<Function>::downcast(value)
}

/// Returns a trailing argument, treating absent, `None` and `undefined` as the default.
pub(crate) fn optional(args: &[Value], index: usize) -> Option<Value> {
    args.get(index).copied().filter(|value| !value.is_none() && !value.is_undefined())
}

native_module! {
    /// Inspect and control x2's JIT and baseline tiers.
    pub(crate) static JIT = { py: "_jit", js: "internal:jit" };
    exports: [
        baseline::EXPORTS,
        control::EXPORTS,
        events::EXPORTS,
        inline_ir::EXPORTS,
        options::EXPORTS,
        read::EXPORTS,
        trace::EXPORTS,
    ],
}

/// Registers both namespaces independently of whether the interpreter uses a JIT tier.
pub(crate) fn register(vm: &mut VmThread) {
    JIT.register(vm);
}

#[cfg(test)]
mod tests {
    use vm::binding::{
        PublicClass, PublicFn, PublicParam, PublicProp, PublicSpec, TargetLang, emit_dts,
        emit_public_dts, emit_public_pyi, emit_pyi, reconcile,
    };

    use super::JIT;

    const fn req(name: &'static str, ts_type: &'static str, py_type: &'static str) -> PublicParam {
        PublicParam {
            name,
            ts_type,
            py_type,
            optional: false,
            py_default: None,
            variadic: false,
        }
    }

    const fn opt(
        name: &'static str,
        ts_type: &'static str,
        py_type: &'static str,
        py_default: &'static str,
    ) -> PublicParam {
        PublicParam {
            name,
            ts_type,
            py_type,
            optional: true,
            py_default: Some(py_default),
            variadic: false,
        }
    }

    const fn rest(name: &'static str, ts_type: &'static str, py_type: &'static str) -> PublicParam {
        PublicParam {
            name,
            ts_type,
            py_type,
            optional: false,
            py_default: None,
            variadic: true,
        }
    }

    const fn pfn(
        py_name: &'static str,
        js_name: &'static str,
        params: &'static [PublicParam],
        ts_ret: &'static str,
        py_ret: &'static str,
    ) -> PublicFn {
        PublicFn {
            py_name: Some(py_name),
            js_name: Some(js_name),
            aliases: &[],
            doc: None,
            params,
            ts_ret,
            py_ret,
            static_method: false,
            wrapper_only: false,
        }
    }

    const fn prop(
        py_name: &'static str,
        js_name: &'static str,
        ts_type: &'static str,
        py_type: &'static str,
    ) -> PublicProp {
        PublicProp {
            py_name: Some(py_name),
            js_name: Some(js_name),
            doc: None,
            ts_type,
            py_type,
            writable: false,
        }
    }

    static PUBLIC_JIT: PublicSpec = PublicSpec {
        py_name: Some("_jit"),
        js_name: Some("x2:jit"),
        doc: Some("Inspect and control x2's JIT and baseline tiers."),
        aliases: &[],
        classes: &[PublicClass {
            py_name: Some("Trace"),
            js_name: Some("Trace"),
            doc: Some("A handle to a JIT trace."),
            constructors: &[],
            properties: &[
                prop("id", "id", "number", "int"),
                prop("kind", "kind", "TraceKind", "str"),
                prop("code", "code", "object", "CodeType"),
                prop("anchor", "anchor", "number", "int"),
                prop("parent", "parent", "[number, number] | null", "tuple[int, int] | None"),
                prop("title", "title", "string", "str"),
                prop("retired", "retired", "boolean", "bool"),
            ],
            methods: &[
                pfn("info", "info", &[], "TraceInfo", "dict[str, Any]"),
                pfn("exits", "exits", &[], "TraceExit[]", "list[dict[str, Any]]"),
                pfn("ir", "ir", &[opt("plain", "boolean", "bool", "False")], "string", "str"),
                pfn("mcode", "mcode", &[], "Uint8Array", "bytes"),
                pfn("layout", "layout", &[], "TraceLayout", "dict[str, Any]"),
                pfn("listing", "listing", &[], "ListingNote[]", "list[tuple[int, str, str]]"),
                pfn("disasm", "disasm", &[], "Instruction<string>[]", "list[tuple[int, int, str, str | None]]"),
                pfn("render", "render", &[], "string", "str"),
                pfn("flush", "flush", &[], "void", "None"),
                pfn("reinstall", "reinstall", &[req("text", "string", "str")], "Trace", "Trace"),
            ],
        }],
        functions: &[
            pfn("baseline", "baseline", &[req("func", "unknown", "Any")], "Baseline | null", "dict[str, Any] | None"),
            pfn("tier", "tier", &[req("func", "unknown", "Any")], "Tier", "str"),
            pfn("tier_here", "tierHere", &[], "string", "str"),
            pfn("compile_baseline", "compileBaseline", &[req("func", "unknown", "Any")], "void", "None"),
            pfn("drop_baseline", "dropBaseline", &[req("func", "unknown", "Any")], "void", "None"),
            pfn("on", "on", &[req("func", "unknown", "Any")], "void", "None"),
            pfn("off", "off", &[req("func", "unknown", "Any")], "void", "None"),
            pfn("no_inline", "noInline", &[req("func", "unknown", "Any"), opt("flag", "boolean", "bool", "True")], "void", "None"),
            pfn("trip", "trip", &[req("func", "unknown", "Any")], "void", "None"),
            pfn("trip_loop", "tripLoop", &[req("func", "unknown", "Any"), req("pc", "number", "int")], "void", "None"),
            pfn("flush", "flush", &[opt("func", "unknown", "Any", "None")], "void", "None"),
            pfn("events", "events", &[], "Event[]", "list[dict[str, Any]]"),
            pfn("attach", "attach", &[req("callback", "Function", "Callable[..., Any]"), opt("kinds", "string", "str", "None")], "void", "None"),
            pfn("detach", "detach", &[req("callback", "Function", "Callable[..., Any]")], "void", "None"),
            pfn("capture", "capture", &[req("func", "unknown", "Any"), rest("args", "unknown[]", "Any")], "void", "None"),
            pfn("captured", "captured", &[], "Capture | null", "dict[str, Any] | None"),
            pfn("install_ir", "installIr", &[req("handle", "Trace", "Trace"), req("text", "string", "str")], "Trace", "Trace"),
            pfn("options", "options", &[], "Options", "dict[str, Any]"),
            pfn("opt", "opt", &[rest("switches", "string[]", "str")], "Options", "dict[str, Any]"),
            pfn("dump", "dump", &[req("kinds", "string", "str")], "void", "None"),
            pfn("retain", "retain", &[req("kinds", "string", "str")], "void", "None"),
            pfn("enabled", "enabled", &[], "boolean", "bool"),
            pfn("tiers", "tiers", &[], "{ jit: boolean; baseline: boolean }", "dict[str, bool]"),
            pfn("stats", "stats", &[], "Stats", "dict[str, int]"),
            pfn("disasm", "disasm", &[req("data", "Uint8Array", "bytes"), opt("address", "number", "int", "0")], "Instruction<number>[]", "list[tuple[int, int, str, int | None]]"),
            pfn("traces", "traces", &[], "Trace[]", "list[Trace]"),
            pfn("trace", "trace", &[req("id", "number", "int")], "Trace", "Trace"),
            pfn("traces_of", "tracesOf", &[req("func", "unknown", "Any")], "Trace[]", "list[Trace]"),
            pfn("trace_at", "traceAt", &[req("func", "unknown", "Any"), req("pc", "number", "int")], "Trace | null", "Trace | None"),
        ],
    };

    #[test]
    fn jit_runtime_schema_reconciles_with_public_declarations() {
        let schema = JIT.schema();
        let dts = emit_dts(&schema);
        let pyi = emit_pyi(&schema);
        assert!(dts.contains("export function enabled(): boolean;"));
        assert!(dts.contains("export class Trace"));
        assert!(pyi.contains("def enabled() -> bool: ..."));
        assert!(pyi.contains("class Trace:"));

        let py_report = reconcile(&schema, &PUBLIC_JIT, TargetLang::Python);
        assert!(py_report.is_clean(), "Python drift: {:?}", py_report.diffs);
        let js_report = reconcile(&schema, &PUBLIC_JIT, TargetLang::JavaScript);
        assert!(js_report.is_clean(), "JS drift: {:?}", js_report.diffs);

        let pub_dts = emit_public_dts(&PUBLIC_JIT);
        let pub_pyi = emit_public_pyi(&PUBLIC_JIT);
        assert!(pub_dts.contains("export function traceAt(func: unknown, pc: number): Trace | null;"));
        assert!(pub_pyi.contains("def trace_at(func: Any, pc: int, /) -> Trace | None: ..."));
    }
}
