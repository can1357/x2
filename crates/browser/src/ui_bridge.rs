//! Persistent interactive UI bridge for `x2-browser` (WASM/Emscripten).
//!
//! Keeps one live [`Interpreter`], [`SuiRuntime`], and [`DomHost`] in thread-local storage
//! across browser events, input updates, keyboard shortcuts, and live `.sui` hot reloads.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::{slice, str};

use abi::Value;
use objects::{Gc, dict, intern, string};
use sui::{HostNode, InstanceId, ReloadTier, SuiRuntime};
use vm::{Driver, Interpreter, VmConfig, import, js_runtime, module, traceback};

use crate::dom_host::{DomHost, json_str};

/// Owned UTF-8 result buffer matching `CompileText` in wasm32 ABI (3 × u32 words).
#[repr(C)]
pub struct UiText {
    ptr: *mut u8,
    len: usize,
    capacity: usize,
}

struct UiSession {
    interp: Box<Interpreter>,
    runtime: SuiRuntime,
    host: DomHost,
    root_instance: Option<InstanceId>,
}

thread_local! {
    static SESSION: RefCell<Option<UiSession>> = const { RefCell::new(None) };
}

fn write_ui_text(output: *mut UiText, text: String) {
    let (ptr, len, capacity) = text.into_bytes().into_raw_parts();
    // SAFETY: caller provides a distinct, aligned writable `UiText` slot.
    unsafe { output.write(UiText { ptr, len, capacity }) };
}

fn read_utf8<'a>(ptr: *const u8, len: usize) -> Result<&'a str, &'static str> {
    if len == 0 {
        return Ok("");
    }
    // SAFETY: caller guarantees `ptr..ptr+len` is valid for the duration of the FFI call.
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    str::from_utf8(bytes).map_err(|_| "invalid UTF-8")
}

fn tier_name(tier: ReloadTier) -> &'static str {
    match tier {
        ReloadTier::Unchanged => "unchanged",
        ReloadTier::StyleOnly => "style_only",
        ReloadTier::Template => "template",
        ReloadTier::Script => "script",
        ReloadTier::ErrorPreserved => "error_preserved",
    }
}

fn init_session() -> Result<UiSession, String> {
    let config = VmConfig {
        driver: Driver::Match,
        ..VmConfig::default()
    };
    let mut interp = Interpreter::new(config).map_err(|e| format!("x2: {e}"))?;
    let vm = interp.main_context_mut();
    let options = builtins::InstallOptions {
        path: Some(vec![
            "/app".to_owned(),
            String::new(),
            import::default_stdlib_path().display().to_string(),
        ]),
        argv: vec!["x2-ui".to_owned()],
        ..builtins::InstallOptions::default()
    };
    builtins::install_with_options(vm, &options).map_err(|_| {
        let exc = vm.rt.take_exception();
        traceback::format_exception(vm, exc)
    })?;
    sui::install(vm).map_err(|_| {
        let exc = vm.rt.take_exception();
        traceback::format_exception(vm, exc)
    })?;
    js_runtime::ensure_installed(vm).map_err(|_| {
        let exc = vm.rt.take_exception();
        traceback::format_exception(vm, exc)
    })?;
    Ok(UiSession {
        interp,
        runtime: SuiRuntime::new(),
        host: DomHost::new(),
        root_instance: None,
    })
}

/// Initializes (or resets) the browser UI session. Returns 0 on success, 1 on error.
///
/// # Safety
/// `output` must be a valid writable [`UiText`] slot freed with [`x2_ui_free_text`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_init(output: *mut UiText) -> u32 {
    match init_session() {
        Ok(session) => {
            let root_id = session.host.root().0;
            SESSION.with(|slot| *slot.borrow_mut() = Some(session));
            write_ui_text(output, format!("{{\"root\":{root_id}}}"));
            0
        }
        Err(msg) => {
            write_ui_text(output, format!("{{\"error\":{}}}", json_str(&msg)));
            1
        }
    }
}

/// Writes a virtual source file into the Emscripten in-memory filesystem (creating parent dirs).
///
/// # Safety
/// `path..path+path_len` and `src..src+src_len` must be valid UTF-8 buffers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_write_file(
    path: *const u8,
    path_len: usize,
    src: *const u8,
    src_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(path_str) = read_utf8(path, path_len) else {
        write_ui_text(output, "{\"error\":\"invalid path UTF-8\"}".to_owned());
        return 2;
    };
    let Ok(src_str) = read_utf8(src, src_len) else {
        write_ui_text(output, "{\"error\":\"invalid source UTF-8\"}".to_owned());
        return 2;
    };
    let p = Path::new(path_str);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        write_ui_text(output, format!("{{\"error\":{}}}", json_str(&e.to_string())));
        return 1;
    }
    match std::fs::write(p, src_str) {
        Ok(()) => {
            write_ui_text(output, "{\"ok\":true}".to_owned());
            0
        }
        Err(e) => {
            write_ui_text(output, format!("{{\"error\":{}}}", json_str(&e.to_string())));
            1
        }
    }
}

/// Mounts a `.sui` source string onto the root browser container and returns initial DOM ops JSON.
///
/// # Safety
/// Input pointers and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_mount_sui(
    path: *const u8,
    path_len: usize,
    src: *const u8,
    src_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(path_str) = read_utf8(path, path_len) else {
        write_ui_text(output, "{\"error\":\"invalid path UTF-8\"}".to_owned());
        return 2;
    };
    let Ok(src_str) = read_utf8(src, src_len) else {
        write_ui_text(output, "{\"error\":\"invalid source UTF-8\"}".to_owned());
        return 2;
    };

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"error\":\"session not initialized\"}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        if let Some(prev) = sess.root_instance.take() {
            sess.runtime.unmount(vm, prev, &mut sess.host);
        }
        let root = sess.host.root();
        match sess.runtime.mount_source(
            vm,
            path_str,
            src_str,
            &mut sess.host,
            root,
            &BTreeMap::new(),
        ) {
            Ok(id) => {
                sess.root_instance = Some(id);
                let ops = sess.host.drain_ops_json();
                write_ui_text(output, format!("{{\"instance\":{},\"ops\":{ops}}}", id.0));
                0
            }
            Err(err) => {
                let ops = sess.host.drain_ops_json();
                write_ui_text(
                    output,
                    format!("{{\"error\":{},\"ops\":{ops}}}", json_str(&err.to_string())),
                );
                1
            }
        }
    })
}

/// Loads a `.tsx`/`.jsx` module from the virtual filesystem and mounts its default export onto
/// the root browser container, returning initial DOM ops JSON.
///
/// # Safety
/// `path..path+path_len` and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_mount_tsx(
    path: *const u8,
    path_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(path_str) = read_utf8(path, path_len) else {
        write_ui_text(output, "{\"error\":\"invalid path UTF-8\"}".to_owned());
        return 2;
    };

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"error\":\"session not initialized\"}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        if let Some(prev) = sess.root_instance.take() {
            sess.runtime.unmount(vm, prev, &mut sess.host);
        }
        let mod_val = match js_runtime::load_path(vm, Path::new(path_str)) {
            Ok(v) => v,
            Err(_) => {
                let exc = vm.rt.take_exception();
                let msg = traceback::format_exception(vm, exc);
                write_ui_text(output, format!("{{\"error\":{}}}", json_str(&msg)));
                return 1;
            }
        };
        let Some(mod_gc) = Gc::<module::Module>::downcast(mod_val) else {
            write_ui_text(output, "{\"error\":\"loaded tsx is not a module\"}".to_owned());
            return 1;
        };
        let ns = module::namespace(mod_gc);
        let Ok(def_key) = intern::intern_static(&mut vm.rt, "default") else {
            write_ui_text(output, "{\"error\":\"oom\"}".to_owned());
            return 1;
        };
        let Ok(app_key) = intern::intern_static(&mut vm.rt, "App") else {
            write_ui_text(output, "{\"error\":\"oom\"}".to_owned());
            return 1;
        };
        let target = dict::lookup(&mut vm.rt, ns, def_key)
            .ok()
            .flatten()
            .or_else(|| dict::lookup(&mut vm.rt, ns, app_key).ok().flatten());
        let Some(comp) = target else {
            write_ui_text(
                output,
                "{\"error\":\"expected default or App export\"}".to_owned(),
            );
            return 1;
        };

        let root = sess.host.root();
        let mounted = sess
            .runtime
            .mount_react_component(vm, comp, &BTreeMap::new(), &mut sess.host, root);
        match mounted {
            Ok(id) => {
                sess.root_instance = Some(id);
                let ops = sess.host.drain_ops_json();
                write_ui_text(output, format!("{{\"instance\":{},\"ops\":{ops}}}", id.0));
                0
            }
            Err(msg) => {
                let ops = sess.host.drain_ops_json();
                write_ui_text(
                    output,
                    format!("{{\"error\":{},\"ops\":{ops}}}", json_str(&msg)),
                );
                1
            }
        }
    })
}

/// Dispatches a browser DOM event on `node_id` and returns the surgical DOM patch ops JSON.
///
/// # Safety
/// String pointers and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_dispatch_event(
    node_id: u32,
    event: *const u8,
    event_len: usize,
    payload: *const u8,
    payload_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(event_str) = read_utf8(event, event_len) else {
        write_ui_text(output, "{\"error\":\"invalid event UTF-8\"}".to_owned());
        return 2;
    };
    let payload_str = read_utf8(payload, payload_len).unwrap_or("");

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"ops\":[]}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        let payload_val = if payload_str.is_empty() {
            None
        } else {
            string::from_str(&mut vm.rt, payload_str).ok()
        };
        let handlers = sess
            .host
            .collect_handlers(HostNode(u64::from(node_id)), event_str);
        for hid in handlers {
            sess.runtime
                .dispatch_handler(vm, &mut sess.host, hid, payload_val);
        }
        let updated = sess.runtime.flush_dirty(vm, &mut sess.host);
        let ops = sess.host.drain_ops_json();
        write_ui_text(
            output,
            format!("{{\"updated\":{updated},\"ops\":{ops}}}"),
        );
        0
    })
}

/// Dispatches an `<input>` / `<textarea>` text update on `node_id` and returns surgical DOM ops.
///
/// # Safety
/// String pointers and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_dispatch_input(
    node_id: u32,
    text: *const u8,
    text_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(text_str) = read_utf8(text, text_len) else {
        write_ui_text(output, "{\"error\":\"invalid text UTF-8\"}".to_owned());
        return 2;
    };

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"ops\":[]}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        let val = string::from_str(&mut vm.rt, text_str).unwrap_or(Value::NONE);
        let handlers = sess
            .host
            .collect_handlers(HostNode(u64::from(node_id)), "input");
        for hid in handlers {
            sess.runtime
                .dispatch_handler(vm, &mut sess.host, hid, Some(val));
        }
        let updated = sess.runtime.flush_dirty(vm, &mut sess.host);
        let ops = sess.host.drain_ops_json();
        write_ui_text(
            output,
            format!("{{\"updated\":{updated},\"ops\":{ops}}}"),
        );
        0
    })
}

/// Dispatches a keyboard shortcut chord (e.g. `"mod+k"`) and returns surgical DOM ops JSON.
///
/// # Safety
/// String pointers and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_dispatch_shortcut(
    chord: *const u8,
    chord_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(chord_str) = read_utf8(chord, chord_len) else {
        write_ui_text(output, "{\"ops\":[]}".to_owned());
        return 2;
    };

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"ops\":[]}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        let handlers = sess.host.collect_shortcuts(chord_str);
        for hid in handlers {
            sess.runtime.dispatch_handler(vm, &mut sess.host, hid, None);
        }
        let updated = sess.runtime.flush_dirty(vm, &mut sess.host);
        let ops = sess.host.drain_ops_json();
        write_ui_text(
            output,
            format!("{{\"updated\":{updated},\"ops\":{ops}}}"),
        );
        0
    })
}

/// Performs tiered lossless hot reload on all live instances matching `path`.
///
/// # Safety
/// String pointers and `output` must be valid for the call duration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_reload_sui(
    path: *const u8,
    path_len: usize,
    src: *const u8,
    src_len: usize,
    output: *mut UiText,
) -> u32 {
    let Ok(path_str) = read_utf8(path, path_len) else {
        write_ui_text(output, "{\"error\":\"invalid path UTF-8\"}".to_owned());
        return 2;
    };
    let Ok(src_str) = read_utf8(src, src_len) else {
        write_ui_text(output, "{\"error\":\"invalid source UTF-8\"}".to_owned());
        return 2;
    };

    SESSION.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(sess) = guard.as_mut() else {
            write_ui_text(output, "{\"error\":\"session not initialized\"}".to_owned());
            return 1;
        };
        let vm = sess.interp.main_context_mut();
        let outcome = sess.runtime.reload(vm, path_str, src_str, &mut sess.host);
        let ops = sess.host.drain_ops_json();
        let err_field = outcome
            .error
            .as_ref()
            .map_or_else(|| "null".to_owned(), |e| json_str(&e.message));
        write_ui_text(
            output,
            format!(
                "{{\"tier\":{},\"instances\":{},\"error\":{},\"ops\":{ops}}}",
                json_str(tier_name(outcome.tier)),
                outcome.instances_updated,
                err_field
            ),
        );
        0
    })
}

/// Returns live [`SuiRuntime::inspect`] + [`DomHost`] patch counter telemetry as JSON.
///
/// # Safety
/// `output` must be a valid writable [`UiText`] slot freed with [`x2_ui_free_text`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_inspect(output: *mut UiText) -> u32 {
    SESSION.with(|slot| {
        let guard = slot.borrow();
        let Some(sess) = guard.as_ref() else {
            write_ui_text(output, "{}".to_owned());
            return 1;
        };
        let snap = sess.runtime.inspect();
        let c = sess.host.counters();
        let html_len = sess.host.to_html().len();
        write_ui_text(
            output,
            format!(
                "{{\"mountedInstances\":{},\"activeSlots\":{},\"activeBlocks\":{},\"flushCount\":{},\"pubsubTopics\":{},\"pubsubSubs\":{},\"pubsubPublishes\":{},\"memoHits\":{},\"memoEvals\":{},\"memoSkips\":{},\"domCreates\":{},\"domRemoves\":{},\"domMoves\":{},\"domSetText\":{},\"domSetAttr\":{},\"domSheetReplaces\":{},\"htmlBytes\":{}}}",
                snap.mounted_instances,
                snap.active_slots,
                snap.active_blocks,
                snap.flush_count,
                snap.pubsub_stats.topics,
                snap.pubsub_stats.total_subscriptions,
                snap.pubsub_stats.publish_count,
                snap.memo_stats.hits,
                snap.memo_stats.evaluations,
                snap.memo_stats.unchanged_skips,
                c.creates,
                c.removes,
                c.moves,
                c.set_text,
                c.set_attr,
                c.sheet_replaces,
                html_len,
            ),
        );
        0
    })
}

/// Releases the UTF-8 buffer returned in [`UiText`].
///
/// # Safety
/// `output` must hold the exact raw parts returned by an `x2_ui_*` call and be freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn x2_ui_free_text(output: *const UiText) {
    // SAFETY: caller passes an unmodified `UiText` allocated by `write_ui_text`.
    let UiText { ptr, len, capacity } = unsafe { output.read() };
    drop(unsafe { Vec::from_raw_parts(ptr, len, capacity) });
}
