//! End-to-end integration tests for the host-agnostic `.sui` runtime:
//! - Counter & surgical reactive updates
//! - Keyed `{#each}` LIS reconciliation + cross-parent Kanban `key-scope` transfer (0 recreates!)
//! - `<#vlist>` pull-windowed virtualization
//! - Automatic `MemoNode` memoization (skip count = 0 when unrelated state changes)
//! - Tiered lossless hot reload (`StyleOnly` 0 DOM ops, `Template` node preservation,
//!   `Script` state preservation, compile-error boundary + recovery)
//! - `ScriptHost` driven from a Python host object
//! - Python `x2.ui` built-in module & `.sui` `sys.meta_path` import hook
//! - Deterministic `CompiledSui` binary serialization round-trip

use std::collections::BTreeMap;

use objects::string;
use sui::{CompiledSui, HtmlHost, ReloadTier, SuiRuntime, TestHost, compile_sui};
use vm::{Interpreter, VmConfig};

fn make_vm() -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig::default()).expect("interpreter");
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("builtins");
    sui::install(vm).expect("sui install");
    interp
}

#[test]
fn counter_reactive_click_and_surgical_patch() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let src = r#"
<script>
count = 0
def inc():
    global count
    count += 1
</script>
<div class="box">
  <span class="val">Count: {count}</span>
  <button on:click={inc}>+1</button>
</div>
"#;

    let id = runtime
        .mount_source(vm, "counter.sui", src, &mut host, root, &BTreeMap::new())
        .expect("mount counter");
    assert!(host.to_html().contains("Count: 0"), "html={}", host.to_html());

    let btn = host.find_all_by_tag("button")[0];
    host.reset_counters();

    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    assert!(host.to_html().contains("Count: 1"), "html={}", host.to_html());
    assert_eq!(host.counters().creates, 0, "surgical update must not recreate elements");
    assert_eq!(host.counters().set_text, 1, "only the count text node should be patched");

    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    assert!(host.to_html().contains("Count: 2"), "html={}", host.to_html());

    runtime.unmount(vm, id, &mut host);
    assert_eq!(host.to_html(), "");
}

#[test]
fn kanban_key_scope_moves_card_across_columns_without_recreating() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let src = r#"
<script>
todo = [{"id": "c1", "title": "Ship SUI"}, {"id": "c2", "title": "Add Tests"}]
done = []

def move_first():
    card = todo.pop(0)
    done.append(card)
</script>
<div class="board">
  <section class="todo" key-scope="cards">
    {#each todo as card (card["id"])}
      <article class="card">{card["title"]}</article>
    {/each}
  </section>
  <section class="done" key-scope="cards">
    {#each done as card (card["id"])}
      <article class="card">{card["title"]}</article>
    {/each}
  </section>
  <button on:click={move_first}>Move</button>
</div>
"#;

    runtime
        .mount_source(vm, "kanban.sui", src, &mut host, root, &BTreeMap::new())
        .expect("mount kanban");

    let initial_articles = host.find_all_by_tag("article");
    assert_eq!(initial_articles.len(), 2);
    let moved_card_node = initial_articles[0];

    let btn = host.find_all_by_tag("button")[0];
    host.reset_counters();
    runtime.dispatch_event(vm, &mut host, btn, "click", None);

    // Card 1 moved from `todo` to `done` while preserving the EXACT same HostNode identity!
    assert_eq!(
        host.counters().creates, 0,
        "cross-parent key-scope move must reuse the existing HostNode without creating elements"
    );
    let sections = host.find_all_by_tag("section");
    let done_children = host.children_of(sections[1]);
    assert!(
        done_children.contains(&moved_card_node),
        "expected moved card node {:?} in done column {:?}",
        moved_card_node,
        done_children
    );
}

#[test]
fn vlist_mounts_only_visible_window_and_updates_on_scroll() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let src = r#"
<script>
rows = [f"Row {i}" for i in range(1000)]
</script>
<#vlist items={rows} item-height={20} overscan={2} as item, idx>
  <div class="row">{item}</div>
</#vlist>
"#;

    let id = runtime
        .mount_source(vm, "vlist.sui", src, &mut host, root, &BTreeMap::new())
        .expect("mount vlist");

    // Default viewport is 600px -> 30 visible + 2 overscan = ~32 rows (far fewer than 1000!).
    let initial_rows = host.find_all_by_tag("div");
    assert!(
        initial_rows.len() < 80 && initial_rows.len() >= 10,
        "expected windowed row count, got {}",
        initial_rows.len()
    );
    assert!(host.to_html().contains("Row 0"));
    assert!(!host.to_html().contains("Row 500"));

    // Scroll down to row 500 (500 * 20 = 10000px).
    runtime.set_vlist_viewport(vm, &mut host, id, 10_000.0, 200.0);
    let scrolled_html = host.to_html();
    assert!(scrolled_html.contains("Row 500"), "html={scrolled_html}");
    assert!(!scrolled_html.contains("Row 0"));
}

#[test]
fn automatic_memo_skips_recompute_when_unrelated_state_changes() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let src = r#"
<script>
items = ["alpha", "beta", "gamma"]
query = "a"
cursor = 0
calls = 0

def visible():
    global calls
    calls += 1
    return [x for x in items if query in x]

def move_cursor():
    global cursor
    cursor += 1
</script>
<div>
  <span class="cur">{cursor}</span>
  <span class="vis">{len(visible())}</span>
  <button on:click={move_cursor}>Next</button>
</div>
"#;

    let id = runtime
        .mount_source(vm, "memo.sui", src, &mut host, root, &BTreeMap::new())
        .expect("mount memo");

    let globals = runtime.instance_globals(vm, id).expect("globals");
    let get_calls = |vm: &mut vm::VmThread| -> i64 {
        let g = objects::Gc::<objects::dict::Dict>::exact(globals).unwrap();
        let k = string::from_str(&mut vm.rt, "calls").unwrap();
        objects::dict::lookup(&mut vm.rt, g, k)
            .unwrap()
            .unwrap()
            .as_int()
    };
    let initial_calls = get_calls(vm);
    assert_eq!(initial_calls, 1);

    let btn = host.find_all_by_tag("button")[0];
    for _ in 0..5 {
        runtime.dispatch_event(vm, &mut host, btn, "click", None);
    }

    assert!(host.to_html().contains(">5<"), "cursor should update to 5");
    assert_eq!(
        get_calls(vm),
        initial_calls,
        "moving cursor must NOT recompute `visible()`"
    );
}

#[test]
fn tiered_lossless_hot_reload_and_error_recovery() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let v1 = r#"
<script>
count = 0
def inc():
    global count
    count += 1
</script>
<style>
.box { color: red; }
</style>
<div class="box">
  <span class="val">v1: {count}</span>
  <button on:click={inc}>+</button>
</div>
"#;

    runtime
        .mount_source(vm, "app.sui", v1, &mut host, root, &BTreeMap::new())
        .expect("mount v1");

    // Increment live state to count = 3.
    let btn = host.find_all_by_tag("button")[0];
    for _ in 0..3 {
        runtime.dispatch_event(vm, &mut host, btn, "click", None);
    }
    assert!(host.to_html().contains("v1: 3"));
    let orig_div = host.find_all_by_tag("div")[0];

    // Tier 1: StyleOnly reload -> 0 DOM ops, state preserved.
    let v2_style = v1.replace("color: red;", "color: blue;");
    host.reset_counters();
    let tier = runtime.reload(vm, "app.sui", &v2_style, &mut host).tier;
    assert_eq!(tier, ReloadTier::StyleOnly);
    assert_eq!(host.counters().creates, 0);
    assert_eq!(host.counters().sheet_replaces, 1);
    assert!(host.to_html().contains("v1: 3"));

    // Tier 2: Template-only reload -> preserves existing HostNode & live count = 3!
    let v3_tpl = v2_style.replace("v1: {count}", "v2: {count}");
    let tier = runtime.reload(vm, "app.sui", &v3_tpl, &mut host).tier;
    assert_eq!(tier, ReloadTier::Template);
    assert_eq!(host.find_all_by_tag("div")[0], orig_div, "root div node preserved in-place");
    assert!(host.to_html().contains("v2: 3"), "html={}", host.to_html());

    // Tier 3: Script reload -> updates `inc` to += 10 while preserving live `count = 3`!
    let v4_script = v3_tpl.replace("count += 1", "count += 10");
    let tier = runtime.reload(vm, "app.sui", &v4_script, &mut host).tier;
    assert_eq!(tier, ReloadTier::Script);
    assert!(host.to_html().contains("v2: 3"), "count preserved across script reload");
    let btn2 = host.find_all_by_tag("button")[0];
    runtime.dispatch_event(vm, &mut host, btn2, "click", None);
    assert!(host.to_html().contains("v2: 13"), "html={}", host.to_html());

    // Tier 4: Broken edit -> ErrorPreserved keeps last good DOM & state alive!
    let v5_broken = "<script>\ndef broken(:\n</script><div>bad</div>";
    let tier = runtime.reload(vm, "app.sui", v5_broken, &mut host).tier;
    assert_eq!(tier, ReloadTier::ErrorPreserved);
    assert!(!host.errors().is_empty());
    assert!(host.to_html().contains("v2: 13"), "state preserved across broken edit");

    // Recovery after fixing the syntax error.
    let v6_fixed = v4_script.replace("v2: {count}", "recovered: {count}");
    let tier = runtime.reload(vm, "app.sui", &v6_fixed, &mut host).tier;
    assert_eq!(tier, ReloadTier::Template);
    assert!(host.to_html().contains("recovered: 13"));
}

#[test]
fn python_x2_ui_module_script_host_and_import_hook() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();

    // Create a temporary `.sui` file on disk to test `import widget_test` via `sys.meta_path`.
    let tmp_dir = std::env::temp_dir().join("x2_sui_import_test");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let sui_file = tmp_dir.join("hello_card.sui");
    std::fs::write(
        &sui_file,
        "<script>\nwho = props.get('who', 'World')\n</script>\n<p class=\"greet\">Hello {who}!</p>\n",
    )
    .expect("write .sui file");

    let py_code = format!(
        r#"
import sys
import x2.ui as ui

# 1. Test `compile` + `TestHost` + `mount` + `dispatch_event` + `inspect`
comp = ui.compile("c.sui", '''
<script>
n = 10
def bump():
    global n
    n += 5
</script>
<div><span>{{n}}</span><button on:click={{bump}}>go</button></div>
''')
h = ui.TestHost()
inst = ui.mount(comp, h)
assert "10" in h.to_html(), h.to_html()
btn = h.find_by_tag("button")[0]
h.dispatch_event(btn, "click")
assert "15" in h.to_html(), h.to_html()
stats = ui.inspect(h)
assert stats["mounted_instances"] == 1

# 2. Test `render_to_string`
html = ui.render_to_string(comp)
assert "<span>10</span>" in html, html

# 3. Test custom Python host bridged through `ScriptHost`
class LogHost:
    def __init__(self):
        self.ops = []
        self._next = 1
    def create_element(self, tag):
        self.ops.append(("el", tag))
        nid = self._next
        self._next += 1
        return nid
    def create_text(self, text):
        self.ops.append(("text", text))
        nid = self._next
        self._next += 1
        return nid
    def append(self, parent, child):
        self.ops.append(("append", parent, child))

lh = LogHost()
ui.mount(comp, lh)
assert ("el", "div") in lh.ops
assert ("el", "button") in lh.ops

# 4. Test `.sui` Python import hook (`sys.meta_path`)
sys.path.insert(0, {dir:?})
import hello_card
rendered = hello_card.render_to_html({{"who": "Antigravity"}})
assert "Hello Antigravity!" in rendered, rendered
"#,
        dir = tmp_dir.to_string_lossy()
    );

    let globals = objects::dict::new(&mut vm.rt).expect("dict");
    let unit = vm::source::compile_text_mode(
        vm,
        &py_code,
        "<test_x2_ui>",
        &compiler::Options::default(),
        frontend::ast::Mode::Module,
    )
    .expect("compile test py");
    let code = vm.load_code(&unit).expect("load code");
    let builtins = vm.builtins();
    let func = vm::function::new(vm, code, globals, builtins).expect("func");
    if let Err(_) = vm::call::run_with_locals(vm, func, globals) {
        let exc = vm.rt.take_exception();
        panic!("Python test failed:\n{}", vm::traceback::format_exception(vm, exc));
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn compiled_sui_binary_roundtrip_and_html_host() {
    let src = r#"
<script>
title = "Binary Cache"
</script>
<style>
h1 { font-weight: bold; }
</style>
<main><h1>{title}</h1></main>
"#;
    let compiled = compile_sui("cached.sui", src).expect("compile");
    let bytes = compiled.to_bytes();
    let decoded = CompiledSui::from_bytes(&bytes).expect("decode");
    assert_eq!(compiled, decoded);

    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = HtmlHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();
    runtime
        .mount_compiled(vm, decoded, &mut host, root, &BTreeMap::new())
        .expect("mount decoded");
    assert_eq!(host.to_html(), "<main><h1>Binary Cache</h1></main>");
}
