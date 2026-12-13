//! Integration tests for TSX and JSX lexing, parsing, lowering, bytecode compilation,
//! script compilation, and JS emission.

use compiler::{CodeFlags, CodeUnit, Constant};
use ts::{Dialect, JsxOptions, JsxRuntime, compile_module, compile_module_lazy, compile_script};

fn has_str_const(unit: &CodeUnit, target: &str) -> bool {
    unit.consts.iter().any(|c| {
        matches!(c, Constant::Str(value) if value.as_py_str().as_bytes() == target.as_bytes())
    }) || unit.children.iter().any(|child| has_str_const(child, target))
}

fn has_name(unit: &CodeUnit, target: &str) -> bool {
    unit.names.iter().any(|name| &**name == target)
        || unit.children.iter().any(|child| has_name(child, target))
}

#[test]
fn full_react_tsx_component_compiles_in_automatic_and_classic_runtimes() {
    let source = r#"
import React, { useState, useEffect, useRef, useContext, createContext, useMemo, useCallback } from "react";
import type { ReactNode, ChangeEvent, KeyboardEvent } from "react";

interface Item {
  id: string;
  label: string;
  done?: boolean;
}

interface AppProps {
  title: string;
  initial?: Item[];
}

const ThemeCtx = createContext<"light" | "dark">("dark");

const identity = <T,>(x: T): T => x;
const withDefault = <T = string>(x: T): T => x;
const constrained = <T extends { id: string }>(item: T) => <span key={item.id}>{item.id}</span>;
const asyncGeneric = async <T,>(x: T): Promise<T> => x;
const constGeneric = <const T extends readonly string[]>(xs: T) => <div>{xs.length}</div>;

function List<T extends { id: string }>({
  items,
  render,
}: {
  items: T[];
  render: (item: T) => JSX.Element;
}): JSX.Element {
  return (
    <ul x2:retain="fragment">
      {items.map((item) => (
        <li key={item.id} x2:flip={{ ms: 200 }} x2:exit="fade" x2:drag>
          {render(item)}
        </li>
      ))}
    </ul>
  );
}

export default function App({ title, initial = [] }: AppProps): JSX.Element {
  const [items, setItems] = useState<Item[]>(initial);
  const [query, setQuery] = useState<string>("");
  const inputRef = useRef<HTMLInputElement | null>(null);
  const theme = useContext(ThemeCtx);

  const visible = useMemo<Item[]>(
    () => items.filter((it) => it.label.includes(query)),
    [items, query],
  );

  const handleKey = useCallback((e: KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Escape") setQuery("");
  }, []);

  useEffect(() => {
    const el = inputRef.current as HTMLInputElement | null;
    if (el) el.focus();
  }, []);

  const extraProps = { tabIndex: 0, "aria-label": title };

  return (
    <ThemeCtx.Provider value={theme}>
      <>
        {/* Header section */}
        <header
          // comment inside tag
          className="hdr"
          /* block comment inside tag */
          data-theme={theme}
        >
          <h1>
            {title} &mdash; ({visible.length})
          </h1>
          <input
            ref={inputRef}
            value={query}
            onChange={(e: ChangeEvent<HTMLInputElement>) => setQuery(e.target.value)}
            onKeyDown={handleKey}
            disabled={false}
            autoFocus
          />
        </header>
        <List<Item>
          items={visible}
          render={(item) => (
            <kit.Card {...extraProps} key={item.id} x2:flip={{ ms: 150 }} x2:retain="alive">
              <svg:svg viewBox="0 0 16 16">
                <svg:path d="M0 0h16v16H0z" />
              </svg:svg>
              <span>{item.label}</span>
            </kit.Card>
          )}
        />
      </>
    </ThemeCtx.Provider>
  );
}
"#;

    // Default (automatic dev runtime: react/jsx-dev-runtime + react createElement for key-after-spread)
    let dev = compile_module(source, "App.tsx", &JsxOptions::default()).expect("dev tsx compiles");
    assert!(!dev.flags.contains(CodeFlags::JS_COMMONJS));
    assert!(has_str_const(&dev, "react/jsx-dev-runtime"));
    assert!(has_str_const(&dev, "jsxDEV"));
    assert!(has_str_const(&dev, "Fragment"));
    assert!(has_str_const(&dev, "createElement"));
    for attr in ["x2:flip", "x2:exit", "x2:drag", "x2:retain", "svg:svg", "svg:path"] {
        assert!(has_str_const(&dev, attr), "missing constant {attr:?}");
    }

    // Production automatic runtime (react/jsx-runtime: jsx, jsxs, Fragment)
    let prod_opts = JsxOptions {
        development: false,
        ..JsxOptions::default()
    };
    let prod = compile_module(source, "App.tsx", &prod_opts).expect("prod tsx compiles");
    assert!(has_str_const(&prod, "react/jsx-runtime"));
    assert!(has_str_const(&prod, "jsx"));
    assert!(has_str_const(&prod, "jsxs"));
    assert!(has_str_const(&prod, "Fragment"));
    assert!(has_str_const(&prod, "createElement"));

    // Classic runtime
    let classic_opts = JsxOptions {
        runtime: JsxRuntime::Classic,
        ..JsxOptions::default()
    };
    let classic = compile_module(source, "App.tsx", &classic_opts).expect("classic tsx compiles");
    assert!(!has_str_const(&classic, "react/jsx-runtime"));
    assert!(!has_str_const(&classic, "react/jsx-dev-runtime"));
    assert!(has_str_const(&classic, "x2:flip"));

    // Lazy module pipeline also handles .tsx cleanly
    let lazy = compile_module_lazy(source, "App.tsx", &JsxOptions::default()).expect("lazy tsx compiles");
    assert!(lazy.lazy_units.is_empty());

    // JS source emission produces valid plain JavaScript that re-parses without JSX or TS
    let emitted = ts::emit_js::transform(source, Dialect::TypeScript, Some(&prod_opts))
        .expect("emit_js tsx succeeds");
    assert!(emitted.contains("\"x2:flip\""));
    assert!(emitted.contains("\"x2:exit\": \"fade\""));
    assert!(emitted.contains("\"x2:drag\": true"));
    assert!(emitted.contains("\"x2:retain\": \"alive\""));
    assert!(emitted.contains("react/jsx-runtime"));
    compile_module(&emitted, "App.mjs", &JsxOptions::default())
        .expect("emitted JS compiles as plain ES module");
}

#[test]
fn jsx_module_compiles_and_rejects_typescript_syntax() {
    let jsx_source = r"
export function Card({ title, ...rest }) {
  return (
    <section {...rest} x2:flip={{ ms: 120 }} x2:drag>
      {/* Card heading */}
      <>
        <h2>{title}</h2>
        <kit.Badge />
      </>
    </section>
  );
}
";
    let unit = compile_module(jsx_source, "Card.jsx", &JsxOptions::default()).expect("jsx compiles");
    assert!(!unit.flags.contains(CodeFlags::JS_COMMONJS));
    assert!(has_str_const(&unit, "react/jsx-dev-runtime"));
    assert!(has_str_const(&unit, "x2:flip"));
    assert!(has_str_const(&unit, "x2:drag"));

    // TypeScript syntax must still be rejected in .jsx
    let bad_jsx = "const f = (x: number) => <div>{x}</div>;";
    assert!(compile_module(bad_jsx, "Bad.jsx", &JsxOptions::default()).is_err());
}

#[test]
fn compile_script_supports_tsx_jsx_and_ts_expressions() {
    let dev_opts = JsxOptions::default();
    let prod_opts = JsxOptions {
        development: false,
        ..JsxOptions::default()
    };

    // Script with TypeScript declarations (as in `.sui` `<script lang="ts">`)
    let script_unit = compile_script(
        "let count: number = 0;\nfunction inc(): void { count += 1; }\n",
        "counter.sui",
        &dev_opts,
    )
    .expect("sui ts script compiles");
    assert!(!script_unit.flags.contains(CodeFlags::JS_COMMONJS));
    assert!(!has_str_const(&script_unit, "internal:module"));

    // Script expression evaluation (as in `.sui` template expression)
    let expr_unit = compile_script("(count * 2)", "<sui-ts-expr>", &dev_opts)
        .expect("sui ts expr compiles");
    assert!(
        expr_unit.code.iter().any(|ins| ins.op() == Some(abi::Op::RETURN)),
        "trailing expression in compile_script must emit RETURN"
    );

    // Script `.tsx` with JSX and `x2:*` directives in automatic dev & prod runtimes
    let tsx_script = r#"
const opts: { ms: number } = { ms: 200 };
<div x2:flip={opts} x2:exit="fade" x2:drag x2:retain="alive">hello &amp; world</div>
"#;
    let tsx_dev = compile_script(tsx_script, "widget.tsx", &dev_opts).expect("tsx dev script compiles");
    assert!(has_str_const(&tsx_dev, "react/jsx-dev-runtime"));
    assert!(has_str_const(&tsx_dev, "x2:flip"));
    assert!(has_str_const(&tsx_dev, "hello & world"));

    let tsx_prod = compile_script(tsx_script, "widget.tsx", &prod_opts).expect("tsx prod script compiles");
    assert!(has_str_const(&tsx_prod, "react/jsx-runtime"));
    assert!(has_str_const(&tsx_prod, "jsx"));

    // Script `.jsx` with fragments and member tags
    let jsx_script = "<><Ctx.Provider value={1}><span disabled /></Ctx.Provider></>";
    let jsx_unit = compile_script(jsx_script, "widget.jsx", &dev_opts).expect("jsx script compiles");
    assert!(has_str_const(&jsx_unit, "react/jsx-dev-runtime"));
    assert!(has_str_const(&jsx_unit, "Fragment"));
    assert!(has_name(&jsx_unit, "Ctx"));
    assert!(has_name(&jsx_unit, "Provider"));

    // User-written `export` is still rejected in script mode
    assert!(compile_script("export const x = 1;", "bad.tsx", &dev_opts).is_err());
}
