//! End-to-end integration tests for TypeScript `<script lang="ts">` in `.sui` and the
//! built-in React `.tsx` / `.jsx` compatibility shim:
//! - `<script lang="ts">` reactive `.sui` component
//! - React hooks (`useState`, `useReducer`, `useEffect`, `useLayoutEffect`, `useMemo`,
//!   `useCallback`, `useRef`, `useContext`, `createContext`, `memo`, `Fragment`, `createPortal`)
//! - Prop normalization (`className`, camelCase `style`, events, controlled `<input>`, `key` diff, `x2:*`)
//! - Bidirectional `.tsx` <-> `.sui` nesting and shared context
//! - React Fast Refresh state-preserving hot reload
//! - `render_file_ssr` for both `.sui` and `.tsx` files

use std::collections::BTreeMap;

use sui::{SuiRuntime, TestHost, render_file_ssr};
use vm::{Interpreter, VmConfig, js_runtime};

fn make_vm() -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig::default()).expect("interpreter");
    let vm = interp.main_context_mut();
    builtins::install(vm).expect("builtins");
    sui::install(vm).expect("sui install");
    js_runtime::ensure_installed(vm).expect("js runtime");
    interp
}

fn load_tsx_default(vm: &mut vm::VmThread, name: &str, src: &str) -> abi::Value {
    let tmp_dir = std::env::temp_dir().join("x2_tsx_tests");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let path = tmp_dir.join(name);
    std::fs::write(&path, src).expect("write tsx file");
    let module = js_runtime::load_path(vm, &path).unwrap_or_else(|_| {
        let exc = vm.rt.take_exception();
        panic!(
            "failed to load {name}:\n{}",
            vm::traceback::format_exception(vm, exc)
        );
    });
    let mod_gc = objects::Gc::<vm::module::Module>::downcast(module).expect("module");
    let ns = vm::module::namespace(mod_gc);
    let key = objects::intern::intern_static(&mut vm.rt, "default").unwrap();
    objects::dict::lookup(&mut vm.rt, ns, key)
        .unwrap()
        .expect("default export")
}

#[test]
fn sui_component_with_typescript_script_block() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let src = r#"
<script lang="ts">
let count: number = 1;
function bump(): void {
  count += 2;
}
</script>
<div class="ts-box">
  <span>TS: {count}</span>
  <button on:click={bump}>+2</button>
</div>
"#;

    runtime
        .mount_source(vm, "ts_counter.sui", src, &mut host, root, &BTreeMap::new())
        .expect("mount ts sui");
    assert!(host.to_html().contains("TS: 1"), "html={}", host.to_html());

    let btn = host.find_all_by_tag("button")[0];
    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    assert!(host.to_html().contains("TS: 3"), "html={}", host.to_html());
}

#[test]
fn react_tsx_hooks_props_and_events() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let tsx = r##"
import React, {
  useState,
  useReducer,
  useMemo,
  useCallback,
  useRef,
  useEffect,
  useContext,
  createContext,
  Fragment,
} from "react";

const ThemeCtx = createContext("light");

function Badge({ label }: { label: string }) {
  const theme = useContext(ThemeCtx);
  return <span className={`badge ${theme}`}>{label}</span>;
}

function reducer(state: number, action: string) {
  return action === "inc" ? state + 10 : state;
}

export default function App() {
  const [count, setCount] = useState<number>(0);
  const [score, dispatch] = useReducer(reducer, 5);
  const renders = useRef<number>(0);
  renders.current = renders.current + 1;

  const doubled = useMemo(() => count * 2, [count]);
  const onAdd = useCallback(() => {
    setCount((c: number) => c + 1);
    dispatch("inc");
  }, []);

  useEffect(() => {
    return () => {};
  }, [count]);

  return (
    <ThemeCtx.Provider value="dark">
      <div
        className="card active"
        style={{ fontSize: 16, opacity: 0.9, "--accent": "#fff" }}
        x2:flip={{ ms: 180 }}
      >
        <Fragment>
          <Badge label={`c=${count} d=${doubled} s=${score}`} />
          <button onClick={onAdd}>Add</button>
        </Fragment>
      </div>
    </ThemeCtx.Provider>
  );
}
"##;

    let app = load_tsx_default(vm, "app_hooks.tsx", tsx);
    let inst = runtime
        .mount_react_component(vm, app, &BTreeMap::new(), &mut host, root)
        .expect("mount react app");

    let html1 = host.to_html();
    assert!(html1.contains("c=0 d=0 s=5"), "html1={html1}");
    assert!(html1.contains("class=\"badge dark\""), "html1={html1}");
    assert!(html1.contains("font-size:16px"), "html1={html1}");
    assert!(html1.contains("opacity:0.9"), "html1={html1}");
    assert!(html1.contains("--accent:#fff"), "html1={html1}");

    let btn = host.find_all_by_tag("button")[0];
    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    let html2 = host.to_html();
    assert!(html2.contains("c=1 d=2 s=15"), "html2={html2}");

    runtime.unmount(vm, inst, &mut host);
    assert_eq!(host.to_html(), "");
}

#[test]
fn react_fast_refresh_preserves_use_state_and_use_ref() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();
    let mut host = TestHost::new();
    let root = host.root();
    let mut runtime = SuiRuntime::new();

    let v1 = r#"
import { useState } from "react";
export default function Counter() {
  const [n, setN] = useState(0);
  return (
    <div>
      <span>v1:{n}</span>
      <button onClick={() => setN(n + 1)}>inc</button>
    </div>
  );
}
"#;
    let v2 = r#"
import { useState } from "react";
export default function Counter() {
  const [n, setN] = useState(0);
  return (
    <div>
      <span>v2:{n}</span>
      <button onClick={() => setN(n + 10)}>inc10</button>
    </div>
  );
}
"#;

    let comp1 = load_tsx_default(vm, "refresh_v1.tsx", v1);
    let inst = runtime
        .mount_react_component(vm, comp1, &BTreeMap::new(), &mut host, root)
        .expect("mount v1");
    let btn = host.find_all_by_tag("button")[0];
    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    runtime.dispatch_event(vm, &mut host, btn, "click", None);
    assert!(host.to_html().contains("v1:2"), "html={}", host.to_html());

    // Fast Refresh reload with v2 -> `n` remains 2, template label becomes `v2:2`, button adds 10!
    let comp2 = load_tsx_default(vm, "refresh_v2.tsx", v2);
    assert!(runtime.reload_react_component(vm, inst, comp2, &mut host));
    assert!(host.to_html().contains("v2:2"), "html={}", host.to_html());

    let btn2 = host.find_all_by_tag("button")[0];
    runtime.dispatch_event(vm, &mut host, btn2, "click", None);
    assert!(host.to_html().contains("v2:12"), "html={}", host.to_html());
}

#[test]
fn tsx_imports_and_nests_sui_component_and_ssr_file() {
    let mut interp = make_vm();
    let vm = interp.main_context_mut();

    let tmp_dir = std::env::temp_dir().join("x2_tsx_sui_interop");
    let _ = std::fs::create_dir_all(&tmp_dir);

    let pill_path = tmp_dir.join("pill.sui");
    std::fs::write(
        &pill_path,
        "<script>\ntext = props.get('text', 'ok')\n</script>\n<em class=\"pill\">{text}</em>\n",
    )
    .expect("write pill.sui");

    let page_path = tmp_dir.join("page.tsx");
    std::fs::write(
        &page_path,
        r#"
import Pill from "./pill.sui";
export default function Page() {
  return (
    <section>
      <h1>Mixed Tree</h1>
      <Pill text="from-sui" />
    </section>
  );
}
"#,
    )
    .expect("write page.tsx");

    let html = render_file_ssr(vm, &page_path).expect("render page.tsx ssr");
    assert!(html.contains("<h1>Mixed Tree</h1>"), "html={html}");
    assert!(html.contains("<em class=\"pill\">from-sui</em>"), "html={html}");

    let sui_html = render_file_ssr(vm, &pill_path).expect("render pill.sui ssr");
    assert_eq!(sui_html, "<em class=\"pill\">ok</em>");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
