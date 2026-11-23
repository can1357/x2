//! JSX through the `x2` binary, as Bun 1.4.4's runtime transpiler compiles it: which files
//! parse it, the automatic runtime in development and production, the classic runtime from
//! the working directory's `tsconfig.json`, `jsxImportSource`, and pragma comments. The
//! runtime modules are small local fixtures under `node_modules` that describe each call;
//! every expected output is what Bun 1.4.4 prints for the same files.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// `react`'s runtime modules: each call returns what it was called with.
const REACT: [(&str, &str); 3] = [
    (
        "node_modules/react/jsx-dev-runtime.js",
        r#"export const Fragment = "Fragment";
export function jsxDEV(type, props, key, isStatic, source, self) {
  return { f: "jsxDEV", type: typeof type === "function" ? type.name : type, props, key, isStatic, source, self: typeof self, n: arguments.length };
}
"#,
    ),
    (
        "node_modules/react/jsx-runtime.js",
        r#"export const Fragment = "Fragment";
export function jsx(type, props, key) {
  return { f: "jsx", type: typeof type === "function" ? type.name : type, props, key, n: arguments.length };
}
export function jsxs(type, props, key) {
  return { f: "jsxs", type: typeof type === "function" ? type.name : type, props, key, n: arguments.length };
}
"#,
    ),
    (
        "node_modules/react/index.js",
        r#"export const Fragment = "Fragment";
export function createElement(type, props, ...children) {
  return { f: "createElement", type: typeof type === "function" ? type.name : type, props, children, n: arguments.length };
}
"#,
    ),
];

/// A fresh directory for one test's files, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x2_js_jsx_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        let dir = dir.canonicalize().expect("canonical scratch directory");
        Self { dir }
    }

    /// A scratch directory holding the `react` fixture.
    fn with_react(name: &str) -> Self {
        let scratch = Self::new(name);
        for (path, contents) in REACT {
            scratch.write(path, contents);
        }
        scratch
    }

    /// Writes `contents` to the relative path `name` (creating directories) and returns it.
    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create directories");
        std::fs::write(&path, contents).expect("write a scratch file");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Runs `x2 <script>` inside the scratch directory, with `NODE_ENV` set to `node_env` (or
/// unset).
fn run(scratch: &Scratch, script: &Path, node_env: Option<&str>) -> Output {
    let mut command = Command::new(support::x2());
    command
        .arg(script)
        .current_dir(&scratch.dir)
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("X2_CODE_CACHE", "0");
    match node_env {
        Some(value) => command.env("NODE_ENV", value),
        None => command.env_remove("NODE_ENV"),
    };
    command.output().expect("run x2")
}

/// Runs `script` (relative to the scratch directory) and checks that it exits with 0 and
/// prints `stdout`.
fn expect(scratch: &Scratch, script: &str, node_env: Option<&str>, stdout: &str) {
    let output = run(scratch, &scratch.dir.join(script), node_env);
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{script} failed ({:?})\nstdout:\n{out}\nstderr:\n{err}", output.status);
    assert_eq!(out, stdout, "{script} stdout\nstderr:\n{err}");
}

/// Runs `script` and checks that it fails with `message` on stderr.
fn expect_error(scratch: &Scratch, script: &str, message: &str) {
    let output = run(scratch, &scratch.dir.join(script), None);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{script} should fail\nstderr:\n{err}");
    assert!(err.contains(message), "{script}: expected {message:?} in stderr:\n{err}");
}

/// Elements of every kind, in a `.tsx` file that also has generic arrows and function types.
const APP: &str = r##"const show = (value: unknown) => console.log(JSON.stringify(value));
function Button(props: { label: string }) { return props.label; }
const x = 1;
const rest = { title: "t" };
show(<div className="a" key="k" id={x}>hi &amp; there {x} <b/> </div>);
show(<><span>a</span>text</>);
show(<Button label="go" {...rest} data-x='y' aria-hidden />);
show(<div {...rest} key="late">child</div>);
show(<ul>
  {[1, 2].map((n) => <li key={n}>item {n}</li>)}
  {/* a comment */}
</ul>);
show(<p>{...["s", "t"]}</p>);
show(<p>a&nbsp;b &lt;&gt; &#65;&#x42; &unknown; &amp</p>);
show(<svg:rect xlink:href="#r" />);
class Widget { name = "w"; render() { return <i>{this.name}</i>; } }
show(new Widget().render());
const id = <T,>(value: T) => value;
type Render = <P>(props: P) => P;
show(id(<br />));
"##;

#[test]
fn automatic_runtime_development() {
    let scratch = Scratch::with_react("dev");
    scratch.write("app.tsx", APP);
    expect(
        &scratch,
        "app.tsx",
        None,
        concat!(
            r#"{"f":"jsxDEV","type":"div","props":{"className":"a","id":1,"children":["hi & there ",1," ",{"f":"jsxDEV","type":"b","props":{},"isStatic":false,"self":"undefined","n":6}," "]},"key":"k","isStatic":true,"self":"undefined","n":6}"#,
            "\n",
            r#"{"f":"jsxDEV","type":"Fragment","props":{"children":[{"f":"jsxDEV","type":"span","props":{"children":"a"},"isStatic":false,"self":"undefined","n":6},"text"]},"isStatic":true,"self":"undefined","n":6}"#,
            "\n",
            r#"{"f":"jsxDEV","type":"Button","props":{"label":"go","title":"t","data-x":"y","aria-hidden":true},"isStatic":false,"self":"undefined","n":6}"#,
            "\n",
            r#"{"f":"createElement","type":"div","props":{"title":"t","key":"late"},"children":["child"],"n":3}"#,
            "\n",
            r#"{"f":"jsxDEV","type":"ul","props":{"children":[{"f":"jsxDEV","type":"li","props":{"children":["item ",1]},"key":1,"isStatic":true,"self":"undefined","n":6},{"f":"jsxDEV","type":"li","props":{"children":["item ",2]},"key":2,"isStatic":true,"self":"undefined","n":6}]},"isStatic":false,"self":"undefined","n":6}"#,
            "\n",
            r#"{"f":"jsxDEV","type":"p","props":{"children":["s","t"]},"isStatic":true,"self":"undefined","n":6}"#,
            "\n",
            "{\"f\":\"jsxDEV\",\"type\":\"p\",\"props\":{\"children\":\"a\u{a0}b <> AB &unknown; &amp\"},\"isStatic\":false,\"self\":\"undefined\",\"n\":6}",
            "\n",
            r##"{"f":"jsxDEV","type":"svg:rect","props":{"xlink:href":"#r"},"isStatic":false,"self":"undefined","n":6}"##,
            "\n",
            r#"{"f":"jsxDEV","type":"i","props":{"children":"w"},"isStatic":false,"self":"object","n":6}"#,
            "\n",
            r#"{"f":"jsxDEV","type":"br","props":{},"isStatic":false,"self":"undefined","n":6}"#,
            "\n",
        ),
    );
}

#[test]
fn automatic_runtime_production() {
    let scratch = Scratch::with_react("prod");
    scratch.write("app.tsx", APP);
    expect(
        &scratch,
        "app.tsx",
        Some("production"),
        concat!(
            r#"{"f":"jsxs","type":"div","props":{"className":"a","id":1,"children":["hi & there ",1," ",{"f":"jsx","type":"b","props":{},"n":2}," "]},"key":"k","n":3}"#,
            "\n",
            r#"{"f":"jsxs","type":"Fragment","props":{"children":[{"f":"jsx","type":"span","props":{"children":"a"},"n":2},"text"]},"n":2}"#,
            "\n",
            r#"{"f":"jsx","type":"Button","props":{"label":"go","title":"t","data-x":"y","aria-hidden":true},"n":2}"#,
            "\n",
            r#"{"f":"createElement","type":"div","props":{"title":"t","key":"late"},"children":["child"],"n":3}"#,
            "\n",
            r#"{"f":"jsx","type":"ul","props":{"children":[{"f":"jsxs","type":"li","props":{"children":["item ",1]},"key":1,"n":3},{"f":"jsxs","type":"li","props":{"children":["item ",2]},"key":2,"n":3}]},"n":2}"#,
            "\n",
            r#"{"f":"jsxs","type":"p","props":{"children":["s","t"]},"n":2}"#,
            "\n",
            "{\"f\":\"jsx\",\"type\":\"p\",\"props\":{\"children\":\"a\u{a0}b <> AB &unknown; &amp\"},\"n\":2}",
            "\n",
            r##"{"f":"jsx","type":"svg:rect","props":{"xlink:href":"#r"},"n":2}"##,
            "\n",
            r#"{"f":"jsx","type":"i","props":{"children":"w"},"n":2}"#,
            "\n",
            r#"{"f":"jsx","type":"br","props":{},"n":2}"#,
            "\n",
        ),
    );
}

/// The classic runtime comes from the working directory's `tsconfig.json` (JSONC, merged
/// along `extends`); the module's own directory's config does not count.
#[test]
fn classic_runtime_from_the_working_directory_tsconfig() {
    let scratch = Scratch::with_react("classic");
    scratch.write(
        "base.json",
        r#"{ "compilerOptions": { "jsx": "react", "jsxFactory": "h.make", "jsxFragmentFactory": "h.Frag" } }"#,
    );
    scratch.write(
        "tsconfig.json",
        r#"{
  // JSONC, extending the base
  "extends": "./base.json",
  "compilerOptions": { "jsxFragmentFactory": "Frag", },
}
"#,
    );
    scratch.write("sub/tsconfig.json", r#"{ "compilerOptions": { "jsx": "react-jsx" } }"#);
    scratch.write(
        "sub/view.jsx",
        r#"globalThis.h = { make: (type, props, ...children) => ({ type, props, children }) };
globalThis.Frag = "Frag";
console.log(JSON.stringify(<a href="/">x{1}</a>));
console.log(JSON.stringify(<>{2}</>));
"#,
    );
    expect(
        &scratch,
        "sub/view.jsx",
        None,
        concat!(
            r#"{"type":"a","props":{"href":"/"},"children":["x",1]}"#,
            "\n",
            r#"{"type":"Frag","props":null,"children":[2]}"#,
            "\n",
        ),
    );
}

/// `react-jsx` compiles for production whatever `NODE_ENV` says; `jsxImportSource` names
/// the package the runtime is imported from.
#[test]
fn react_jsx_and_import_source() {
    let scratch = Scratch::new("source");
    scratch.write(
        "node_modules/preact/jsx-runtime.js",
        r#"export const Fragment = "preact.Fragment";
export function jsx(type, props, key) { return { f: "preact.jsx", type, props, key }; }
export function jsxs(type, props, key) { return { f: "preact.jsxs", type, props, key }; }
"#,
    );
    scratch.write(
        "tsconfig.json",
        r#"{ "compilerOptions": { "jsx": "React-JSX", "jsxImportSource": "preact" } }"#,
    );
    scratch.write("main.tsx", "console.log(JSON.stringify(<p>{1}{2}</p>), JSON.stringify(<></>));\n");
    let expected = concat!(
        r#"{"f":"preact.jsxs","type":"p","props":{"children":[1,2]}} {"f":"preact.jsx","type":"preact.Fragment","props":{}}"#,
        "\n",
    );
    expect(&scratch, "main.tsx", None, expected);
    expect(&scratch, "main.tsx", Some("development"), expected);
}

/// Pragma comments switch a file to the classic runtime with their own factory and fragment.
#[test]
fn pragmas() {
    let scratch = Scratch::with_react("pragma");
    scratch.write(
        "pragma.jsx",
        r#"/** @jsxRuntime classic @jsx dom.el @jsxFrag dom.frag */
const dom = { el: (type, props, ...children) => [type, props, children.length], frag: "F" };
console.log(JSON.stringify([<p id="1" />, <>{1}{2}</>]));
"#,
    );
    expect(&scratch, "pragma.jsx", None, "[[\"p\",{\"id\":\"1\"},0],[\"F\",null,2]]\n");
}

/// `.js` files parse JSX (Bun's `js` loader is its `jsx` loader).
#[test]
fn javascript_files_parse_jsx() {
    let scratch = Scratch::with_react("js");
    scratch.write("strict.js", "export const strict = \"ok\";\n");
    scratch.write(
        "plain.js",
        r#"import { strict } from "./strict.js";
export const view = (name) => <b title={name}>{name.toUpperCase()}</b>;
console.log(JSON.stringify(view("js")), strict);
"#,
    );
    expect(
        &scratch,
        "plain.js",
        None,
        concat!(
            r#"{"f":"jsxDEV","type":"b","props":{"title":"js","children":"JS"},"isStatic":false,"self":"undefined","n":6} ok"#,
            "\n",
        ),
    );
}

/// `.ts` and `.mjs` files have no JSX; a malformed element is Bun's syntax error.
#[test]
fn syntax_errors() {
    let scratch = Scratch::with_react("errors");
    scratch.write("bad.ts", "const a = <p/>;\n");
    scratch.write("bad.mjs", "const a = <p/>;\n");
    scratch.write("mismatch.jsx", "console.log(<p></q>);\n");
    scratch.write("entity.tsx", "console.log(<p>&#X41;</p>);\n");
    for script in ["bad.ts", "bad.mjs"] {
        let output = run(&scratch, &scratch.dir.join(script), None);
        assert!(!output.status.success(), "{script} should fail");
    }
    expect_error(&scratch, "mismatch.jsx", "Expected closing JSX tag to match opening tag \"<p>\"");
    expect_error(&scratch, "entity.tsx", "Invalid JSX entity escape: #X41");
}
