//! Host-agnostic UI runtime for x2: `.sui` Single-File Components (Python 3.15 default +
//! `<script lang="ts">`), Svelte-style compile-time pub/sub reactivity, native Rust reconciler
//! targeting any [`UiHost`], built-in React `.tsx`/`.jsx` compatibility shim, tiered lossless
//! hot reload, and deterministic binary template serialization.
//!
//! Zero dependency on any specific renderer or application framework — embedders implement
//! [`UiHost`] (or use the built-in [`TestHost`], [`HtmlHost`], or [`ScriptHost`]).

pub mod ast;
pub mod compile;
pub mod dedent;
pub mod host;
pub mod hosts;
pub mod hot_reload;
pub mod memo;
pub mod parser;
pub mod py_module;
pub mod react;
pub mod reactive;
pub mod reconcile;
pub mod runtime;
pub mod template;

use std::collections::BTreeMap;
use std::path::Path;

use objects::{Gc, PyResult, dict, intern};
use vm::{VmThread, import, js_runtime};

pub use compile::{CompileError, compile_sui};
pub use host::{
    DragSpec, DrawCmd, DropSpec, ErrorDiagnostic, EventModifiers, EventSpec, ExitSpec, FlipSpec,
    HandlerId, HostNode, HostValue, InputSync, LayerDismiss, LayerFocus, LayerKind, LayerSpec,
    LayoutCbId, RetentionMode, SheetId, ShortcutClaim, SwipeSpec, TimerId, UiHost, VListSpec,
};
pub use hosts::memory::{HtmlHost, PatchCounters, TestHost};
pub use hosts::script::{ScriptHost, ScriptHostOp};
pub use hot_reload::ReloadTier;
pub use memo::{MemoStats, MemoStore};
pub use reactive::{PubSubStats, ScriptDepInfo, SubscriberId, Topic, UiPubSub};
pub use reconcile::{KeyScopePool, KeyedItem, longest_increasing_subsequence, reconcile_keyed};
pub use runtime::{InspectSnapshot, InstanceId, SuiRuntime};
pub use template::{CompiledSui, CompiledTemplate};

/// Installs the x2 UI runtime into `vm`:
/// - Python `x2` / `x2.ui` / `_x2_ui` built-in modules and the `.sui` `sys.meta_path` import hook
/// - JavaScript/TypeScript built-in modules `"x2:ui"`, `"react"`, `"react/jsx-runtime"`,
///   `"react/jsx-dev-runtime"`, `"react-dom/client"`, `"react-dom"`
/// - JavaScript/TypeScript `.sui` file loader (`import Foo from "./foo.sui"`)
///
/// # Errors
/// Propagates VM allocation errors if installing the `.sui` import hook fails.
pub fn install(vm: &mut VmThread) -> PyResult<()> {
    import::register_native(vm, "x2", py_module::python_x2_package);
    import::register_native(vm, "x2.ui", py_module::python_ui_module);
    import::register_native(vm, "_x2_ui", py_module::python_ui_module);
    py_module::install_python_sui_import_hook(vm)?;

    js_runtime::register_internal(vm, "x2:ui", react::x2_ui_js_module);
    js_runtime::register_internal(vm, "react", react::react_module);
    js_runtime::register_internal(vm, "react/jsx-runtime", react::jsx_runtime_module);
    js_runtime::register_internal(vm, "react/jsx-dev-runtime", react::jsx_runtime_module);
    js_runtime::register_internal(vm, "react-dom/client", react::react_dom_client_module);
    js_runtime::register_internal(vm, "react-dom", react::react_dom_module);
    js_runtime::register_sui_loader(py_module::load_sui_js_module);
    Ok(())
}

/// Renders a `.sui`, `.tsx`, or `.jsx` file to an HTML string using [`HtmlHost`] (SSR mode).
///
/// - For `.sui`: compiles and mounts the component onto [`HtmlHost`].
/// - For `.tsx`/`.jsx`: loads the ES module, extracts `default` (or `App`) export, and mounts
///   it as a React component/element onto [`HtmlHost`].
///
/// # Errors
/// Returns a human-readable error message if reading, compiling, or mounting fails.
pub fn render_file_ssr(vm: &mut VmThread, path: &Path) -> Result<String, String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let path_str = path.to_string_lossy().into_owned();

    if ext == "sui" {
        let src = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {path_str}: {e}"))?;
        let mut host = HtmlHost::new();
        let root = host.root();
        let mut runtime = SuiRuntime::new();
        runtime
            .mount_source(vm, &path_str, &src, &mut host, root, &BTreeMap::new())
            .map_err(|e| e.to_string())?;
        return Ok(host.to_html());
    }

    if matches!(ext.as_str(), "tsx" | "jsx") {
        let _ = install(vm);
        js_runtime::ensure_installed(vm).map_err(|_| runtime::take_vm_error(vm))?;
        let module = js_runtime::load_path(vm, path).map_err(|_| runtime::take_vm_error(vm))?;
        let mod_gc = Gc::<vm::module::Module>::downcast(module)
            .ok_or_else(|| format!("{path_str}: loaded module is not a Module object"))?;
        let ns = vm::module::namespace(mod_gc);

        let default_key =
            intern::intern_static(&mut vm.rt, "default").map_err(|_| runtime::take_vm_error(vm))?;
        let app_key =
            intern::intern_static(&mut vm.rt, "App").map_err(|_| runtime::take_vm_error(vm))?;
        let target = dict::lookup(&mut vm.rt, ns, default_key)
            .ok()
            .flatten()
            .or_else(|| dict::lookup(&mut vm.rt, ns, app_key).ok().flatten())
            .ok_or_else(|| {
                format!("{path_str}: expected a default or named `App` component export")
            })?;

        let mut host = HtmlHost::new();
        let root = host.root();
        let mut runtime = SuiRuntime::new();
        if runtime::is_callable(vm, target) {
            runtime.mount_react_component(vm, target, &BTreeMap::new(), &mut host, root)?;
        } else {
            runtime.mount_react_element(vm, target, &mut host, root)?;
        }
        return Ok(host.to_html());
    }

    Err(format!(
        "{path_str}: unsupported UI file extension '.{ext}' (expected .sui, .tsx, or .jsx)"
    ))
}
