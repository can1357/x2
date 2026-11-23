//! `bun:test`'s `mock.module` in the module loader, and `internal:bun-mock-native`, the natives
//! `internal:bun/test/mock` needs for it.
//!
//! Bun consults its registry of module mocks (`onLoadPlugins.virtualModules`) whenever it
//! resolves or loads a module. Here `js_import` asks [`intercept`] first: once
//! `internal:bun/test/mock` has installed its hook (`setHook(fn)`, on the first
//! `mock.module()`), every `import` calls `fn(specifier, importerFile)`, which returns
//! `undefined` for a module that is not mocked, else `[module, evaluation]`: the namespace the
//! import binds and, while the factory's promise is still pending, the promise that fills it.
//! That promise is waited for as a pending top-level await is ([`host::block_on`]): a
//! synchronous importer waits for it, an `import()` resolves when it fulfills.
//!
//! - `setHook(fn)`: installs the import hook.
//! - `reexports(path)`: the re-exports of the source file `path`, `[exported, specifier,
//!   imported]` each (`["*", specifier, "*"]` for `export * from`): `export { a as b } from
//!   "m"`, and `export { b }` of a binding imported by name or as default. An override of a
//!   re-exported name changes the module that declares the binding, as JSC's
//!   `JSModuleNamespaceObject::overrideExportValue` does.

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt};
use ts::ast::{ExportDecl, ImportSpecifier, Stmt};

use crate::registry::StateKey;
use crate::state::VmThread;

use super::{add_natives, arg, call_this, host, new_str, rust_text, syntax_error, type_error, vm_of};

/// The specifier of the natives module.
const NATIVES_SPECIFIER: &str = "internal:bun-mock-native";

/// The natives module, built once per interpreter.
static MODULE: StateKey = StateKey::new("js.bun_mock_native");
/// The import hook `setHook` installed.
static HOOK: StateKey = StateKey::new("js.bun_mock_native.hook");

static FUNCTIONS: &[MethodDef] = &[
    // No `NativeSig`: called once per process; what it stores is called back as JavaScript.
    MethodDef::method("setHook", NativeFn::JsOneArg(set_hook)),
    // No `NativeSig`: reads and parses a source file.
    MethodDef::method("reexports", NativeFn::JsOneArg(reexports)),
];

/// `js_import`'s first step: the natives module for its specifier, the mocked module when the
/// hook mocks `specifier` (args: `[specifier, importerFile]`), else `None` and the import
/// proceeds.
///
/// # Errors
/// What the hook raises (a factory's error, a non-object export) and what waiting for a
/// pending factory raises (its rejection).
pub(super) fn intercept(rt: &mut Rt, spec: &str, args: &[Value]) -> PyResult<Option<Value>> {
    let vm = vm_of(rt);
    if spec == NATIVES_SPECIFIER {
        return module(vm).map(Some);
    }
    let hook = vm.state(&HOOK);
    if hook.is_unbound() || hook.is_undefined() {
        return Ok(None);
    }
    let result = call_this(&mut vm.rt, hook, Value::UNDEFINED, &[arg(args, 0), arg(args, 1)])?;
    let Some(pair) = Gc::<List>::exact(result) else {
        return Ok(None);
    };
    let namespace = list::item_at(pair, 0).unwrap_or(Value::UNDEFINED);
    let evaluation = list::item_at(pair, 1).unwrap_or(Value::UNDEFINED);
    if evaluation.is_undefined() {
        return Ok(Some(namespace));
    }
    abi::rooted(&mut vm.rt, 2, |rt, roots| {
        roots.set(0, namespace);
        roots.set(1, evaluation);
        host::block_on(vm_of(rt), evaluation)?;
        Ok(Some(roots[0]))
    })
}

/// The `internal:bun-mock-native` module object.
fn module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    let value = dict::new(&mut vm.rt)?;
    vm.set_state(&MODULE, value);
    add_natives(&mut vm.rt, Gc::<Dict>::exact(value).expect("fresh dict"), FUNCTIONS)?;
    Ok(value)
}

fn set_hook(rt: &mut Rt, _: Value, hook: Value) -> PyResult<Value> {
    vm_of(rt).set_state(&HOOK, hook);
    Ok(Value::UNDEFINED)
}

fn reexports(rt: &mut Rt, _: Value, path: Value) -> PyResult<Value> {
    let Some(path) = Gc::<Str>::exact(path).map(rust_text) else {
        return Err(type_error(rt, "reexports() needs a file path"));
    };
    let source = std::fs::read_to_string(&path).map_err(|error| rt.raise(Exc::OSError, format_args!("{path}: {error}")))?;
    let program = ts::parser::parse(&source, ts::Mode::Module, ts::Dialect::of_filename(&path))
        .map_err(|error| syntax_error(rt, error.message))?;
    let links = links(&program.body);
    abi::rooted(rt, 4, |rt, roots| {
        let out = list::with_capacity(rt, links.len())?;
        roots.set(0, out.value(rt));
        for (exported, specifier, imported) in links {
            let text = new_str(rt, exported)?;
            roots.set(1, text);
            let text = new_str(rt, specifier)?;
            roots.set(2, text);
            let text = new_str(rt, imported)?;
            roots.set(3, text);
            let entry = list::from_slice(rt, &roots[1..4])?;
            list::append(rt, out, entry)?;
        }
        Ok(roots[0])
    })
}

/// The re-exports of a module body (see the module documentation).
fn links(body: &[Stmt]) -> Vec<(&str, &str, &str)> {
    let mut imports: Vec<(&str, &str, &str)> = Vec::new();
    for stmt in body {
        let Stmt::Import(decl) = stmt else { continue };
        for specifier in &decl.specifiers {
            match specifier {
                ImportSpecifier::Default(local) => imports.push((&**local, &*decl.source, "default")),
                ImportSpecifier::Named { imported, local } => imports.push((&**local, &*decl.source, &**imported)),
                ImportSpecifier::Namespace(_) => {}
            }
        }
    }
    let mut links = Vec::new();
    for stmt in body {
        let Stmt::Export(decl, _) = stmt else { continue };
        match decl {
            ExportDecl::Named {
                decl: None,
                specifiers,
                source: Some(source),
                ..
            } => {
                for specifier in specifiers {
                    links.push((&*specifier.exported, &**source, &*specifier.local));
                }
            }
            ExportDecl::Named {
                decl: None,
                specifiers,
                source: None,
                ..
            } => {
                for specifier in specifiers {
                    let local = &*specifier.local;
                    if let Some(&(_, source, imported)) = imports.iter().find(|&&(name, ..)| name == local) {
                        links.push((&*specifier.exported, source, imported));
                    }
                }
            }
            ExportDecl::All { alias: None, source, .. } => links.push(("*", &**source, "*")),
            _ => {}
        }
    }
    links
}
