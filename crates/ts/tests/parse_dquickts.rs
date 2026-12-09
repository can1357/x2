//! Parser and bytecode-compiler coverage for real-world `TypeScript`.
//!
//! The smoke tests compile self-contained modules spanning the `TypeScript` surface x2
//! accepts and re-verify every resulting code unit with `compiler::verify`.
//!
//! The corpus tests walk the `dquickts` checkout named by `$DQUICKTS_DIR`:
//! every `.ts` module under `node/lib` is parsed, every module that parses is compiled
//! and verified, the core modules must make it all the way through, and
//! `tests/test_typescript.ts` must compile. They return early when the variable is unset or
//! the checkout is absent.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use compiler::{CodeFlags, CodeUnit, VerifyError};
use ts::ast::{BinaryOp, Expr, Stmt};
use ts::{CompileError, Mode};

// ── helpers ──────────────────────────────────────────────────────────────────────

/// `root` and all its descendant code units, parents before children.
fn units(root: &CodeUnit) -> Vec<&CodeUnit> {
    let mut all = Vec::new();
    let mut pending = vec![root];
    while let Some(unit) = pending.pop() {
        pending.extend(unit.children.iter().rev());
        all.push(unit);
    }
    all
}

#[test]
fn duplicate_prototype_setters_in_unused_functions_are_early_errors() {
    let source = "function unused() { return { __proto__: null,\n '__proto__': {} }; }";
    let arena = ts::parser::ParseArena::new();
    let program = ts::parser::parse(source, &arena, Mode::Module, ts::Dialect::JavaScript).unwrap();
    let error = ts::scope::analyze(&program, Mode::Module).expect_err("scope must reject duplicate setters");
    assert_eq!(error.line, 2);
    assert_eq!(&*error.message, "Duplicate __proto__ fields are not allowed in object literals");
    assert!(ts::compile_module(source, "unused.js", &ts::JsxOptions::default()).is_err());

    // Computed names and shorthand do not set the prototype; the colon form in a
    // destructuring pattern is an ordinary property selection, not a setter either.
    compile_verified("prototype.js", r#"
        function unused(__proto__, object) {
            const value = { __proto__, ["__proto__"]: 1, __proto__: null };
            const { __proto__: a, "__proto__": b } = object;
            return [value, a, b];
        }
    "#);
}

#[test]
fn unused_function_register_overflow_is_reported_without_a_call() {
    // Neither parsing nor lexical analysis allocates a call window. The lowering of
    // this method call alone needs more temporaries than a WIDE register can address.
    let arguments = "null,".repeat(compiler::MAX_FRAMESIZE as usize);
    let source = format!("function unused(receiver) {{ return receiver.call({arguments}); }}");
    let arena = ts::parser::ParseArena::new();
    let program = ts::parser::parse(&source, &arena, Mode::Module, ts::Dialect::JavaScript).unwrap();
    ts::scope::analyze(&program, Mode::Module).expect("scope fits; only the call window overflows");
    let error = ts::compile_module(&source, "unused.js", &ts::JsxOptions::default())
        .expect_err("compilation rejects the oversized unused function");
    assert_eq!(&*error.message, "too many registers in one code object");
}

#[test]
fn static_object_prefix_shapes_survive_cache() {
    let code = ts::compile_module(
        r#"const a = {right: f(), "left": g(), 3: h()};
           const b = {x: f(), "x": g()};
           const c = {x: 1, [f()]: 2};
           const d = {x: 1, ...a};
           const e = {x: 1, __proto__: a};
           const m = {x: 1, method() {}, get y() { return 2; }, set y(v) {}};
           const k = {get z() { return 1; }, w: 2, z: 3};"#,
        "objects.js",
        &ts::JsxOptions::default(),
    ).unwrap();
    let cached = compiler::cache::decode(&compiler::cache::encode(&code)).unwrap();
    let shapes: Vec<_> = cached.consts.iter().filter_map(|constant| match constant {
        compiler::Constant::DictShape(names) => {
            Some(names.iter().map(|key| {
                let compiler::Constant::Str(text) = &cached.consts[key.index()] else {
                    panic!("static literal key is not a string")
                };
                text.as_py_str().as_str().unwrap()
            }).collect::<Vec<_>>())
        }
        _ => None,
    }).collect();
    // The duplicate reuses one slot; computed, spread and prototype properties stop the
    // static prefix, as does a key that is both an accessor and a data property. Methods
    // and both halves of an accessor remain in it.
    assert_eq!(shapes, [vec!["right", "left", "3"], vec!["x"], vec!["x", "method", "y"], vec!["z", "w"]]);
}

/// Whether `root` or any descendant unit carries `flag`.
fn any_unit_has(root: &CodeUnit, flag: CodeFlags) -> bool {
    units(root).iter().any(|unit| unit.flags.contains(flag))
}

/// Compiles `source` as an ES module named `name`, then re-verifies the whole unit tree
/// and checks every unit is marked as `JavaScript` code.
fn compile_verified(name: &str, source: &str) -> CodeUnit {
    let unit = ts::compile_module(source, name, &ts::JsxOptions::default()).unwrap_or_else(|error| panic!("{name}: {error}"));
    compiler::verify(&unit).unwrap_or_else(|error| panic!("{name}: invalid bytecode: {error}"));
    for code in units(&unit) {
        assert!(
            code.flags.contains(CodeFlags::JS),
            "{name}: unit `{}` lacks CodeFlags::JS",
            code.qualname
        );
    }
    unit
}

/// The initializer of the first declarator of the `index`th top-level statement.
fn first_init<'a>(body: &'a [Stmt<'a>], index: usize) -> &'a Expr<'a> {
    match &body[index] {
        Stmt::VarDecl { decls, .. } => decls[0].init.as_ref().expect("initializer"),
        other => panic!("statement {index}: expected a declaration, got {other:?}"),
    }
}

// ── smoke tests ──────────────────────────────────────────────────────────────────

#[test]
fn constant_branch_and_binary_forms_use_wide_k_and_no_staging_moves() {
    use std::fmt::Write as _;

    let mut source = "function f(obj: any, value: any, sink: any) {\n".to_owned();
    for i in 0..260 {
        writeln!(source, "sink('seed{i}');").unwrap();
    }
    source.push_str(
        "obj.value = value;\nobj.tick();\n\
         if (3 < value) return 'prefix' + value;\n\
         if (value < 9) return value - 2;\n\
         return 20 - value;\n}",
    );
    let unit = compile_verified("const_forms.ts", &source);
    let cached = compiler::cache::decode(&compiler::cache::encode(&unit)).unwrap();
    let dump = compiler::disassemble(&cached);
    let lines: Vec<_> = dump.lines().collect();
    for form in ["JS_BR_CMP_K", "JS_BINOP_KV", "JS_BINOP_K "] {
        assert!(
            lines.iter().any(|line| line.contains(form) && line.contains("[wide]")),
            "{form} isn't wide in {dump}",
        );
    }
    assert!(lines.iter().any(|line| line.contains("JS_SET_PROP r1, r0, @value")));
    assert!(lines.iter().any(|line| line.contains("JS_LOAD_METHOD") && line.contains(", r0, @tick")));
    assert!(
        lines.iter().filter(|line| line.contains("JS_BR_CMP_K")).any(|line| line.contains("|KLeft")),
        "{dump}",
    );
}

#[test]
fn type_level_constructs_are_erased() {
    let source = r#"
        interface Shape<T = number> {
            readonly kind: string;
            size?: T;
            [extra: string]: unknown;
            area(): number;
            scale?(by: number): Shape<T>;
        }
        interface Square extends Shape { side: number }
        type Grid = Array<Array<number>>;
        type Nested = Map<string, Set<Array<number>>>;
        type ReadonlyDeep<T> = { readonly [K in keyof T]: T[K] extends object ? ReadonlyDeep<T[K]> : T[K] };
        type Getters<T> = { [K in keyof T as `get${Capitalize<string & K>}`]: () => T[K] };
        type Optional<T> = { [K in keyof T]+?: T[K] };
        type Unwrap<T> = T extends Promise<infer U> ? U : T;
        type Handler = (event: string, ...args: unknown[]) => void;
        type Ctor<T> = new (...args: any[]) => T;
        declare const process: { env: Record<string, string | undefined> };
        declare function external(x: number): string;

        function isString(x: unknown): x is string {
            return typeof x === "string";
        }
        function assertNumber(x: unknown): asserts x is number {
            if (typeof x !== "number") throw new TypeError("not a number");
        }
        interface Counter { count: number }
        function advance(this: Counter, step: number): number {
            return this.count + step;
        }
        function pick<T extends object = {}, K extends keyof T = keyof T>(obj: T, key: K): T[K] {
            return obj[key];
        }
        function overloaded(x: string): string;
        function overloaded(x: number): number;
        function overloaded(x: string | number): string | number {
            return x;
        }
        const identity = <T,>(x: T): T => x;
        const wrap = <T extends object = {}>(x: T): { value: T } => ({ value: x });
        const grid: Grid = [[1, 2], [3, 4]];
        const config = { port: 8080, host: "localhost" } satisfies { port: number; host: string };
        const unknownValue: unknown = "text";
        const length = (unknownValue as string).length + (<string>unknownValue).length;
        let maybe: { value: number } | undefined = { value: 1 };
        const forced = maybe!.value;
        let definite!: number;
        definite = forced + length;
        const tuple = [1, "two"] as const;
        assertNumber(definite);
        const result = isString(unknownValue)
            ? advance.call({ count: grid.length }, pick(config, "port"))
            : identity(wrap(tuple)).value.length;
        "#;
    compile_verified("types.ts", source);
    // Interfaces, type aliases, and `declare`s vanish; `this: Counter` is not a parameter.
    let arena = ts::parser::ParseArena::new();
    let program = ts::parser::parse(source, &arena, Mode::Module, ts::Dialect::TypeScript).unwrap_or_else(|error| panic!("{error}"));
    assert!(
        !program
            .body
            .iter()
            .any(|stmt| matches!(stmt, Stmt::FuncDecl(func) if func.name == "external")),
        "`declare function` is erased"
    );
    let advance = program
        .body
        .iter()
        .find_map(|stmt| match stmt {
            Stmt::FuncDecl(func) if func.name == "advance" => Some(func),
            _ => None,
        })
        .expect("function `advance`");
    assert_eq!(advance.params.len(), 1, "`this` is not a parameter");
}

#[test]
fn classes_compile() {
    let unit = compile_verified(
        "classes.ts",
        r#"
        interface Describable { describe(): string }
        abstract class Animal implements Describable {
            static count = 0;
            static readonly registry: Map<string, Animal> = new Map();
            #secret = 42;
            protected legs: number = 4;
            declare tag: string;
            constructor(public readonly name: string, private age: number = 0) {
                Animal.count++;
            }
            abstract speak(): string;
            get description(): string {
                return `${this.name} (${this.age})`;
            }
            set years(value: number) {
                this.age = value;
            }
            static get total(): number {
                return Animal.count;
            }
            static {
                Animal.count = 0;
            }
            #format(): string {
                return this.name.toUpperCase();
            }
            hasSecret(other: object): boolean {
                return #secret in other && this.#secret === 42;
            }
            describe(): string {
                return this.#format() + this.description;
            }
        }
        class Dog extends Animal {
            constructor(name: string, private readonly breed: string = "mutt") {
                super(name, 3);
            }
            override speak(): string {
                return `woof from ${super.describe()} the ${this.breed}`;
            }
            override get description(): string {
                return "dog: " + super.description;
            }
        }
        class Box<in out T> {
            constructor(public value: T) {}
            map<U>(fn: (value: T) => U): Box<U> {
                return new Box(fn(this.value));
            }
        }
        const Point = class<T> {
            constructor(public x: T, public y: T) {}
            toString() { return `(${this.x}, ${this.y})`; }
        };
        const dog = new Dog("rex");
        dog.years = 4;
        const summary = [dog.speak(), dog.hasSecret(dog), Animal.total, new Box(2).map(String).value, String(new Point(1, 2))];
        "#,
    );
    assert!(any_unit_has(&unit, CodeFlags::METHOD), "class methods use `this`");
}

#[test]
fn enums_and_namespaces_compile() {
    compile_verified(
        "enums.ts",
        r#"
        enum Color { Red, Green = 5, Blue }
        enum Direction { Up = "UP", Down = "DOWN" }
        enum Computed { A = 1 << 4, B = A | 3, C = ~B, D = "x".length }
        const enum Flags { None = 0, Read = 1 << 0, Write = 1 << 1, ReadWrite = Read | Write }
        namespace Geometry.Shapes {
            export const unit = 1;
            export function area(radius: number): number {
                return Math.PI * radius * radius * unit;
            }
        }
        namespace Util {
            const hidden = 10;
            export enum Level { Low, High }
            export function bump(): number {
                return hidden + Level.High;
            }
            export namespace Inner {
                export const depth = hidden + 1;
            }
        }
        const name: string = Color[Color.Green];
        const canWrite = (Flags.ReadWrite & Flags.Write) !== Flags.None;
        const results = [name, Direction.Up, Computed.C, canWrite, Geometry.Shapes.area(2), Util.bump(), Util.Inner.depth];
        "#,
    );
}

#[test]
fn control_flow_compiles() {
    compile_verified(
        "control.ts",
        r"
        declare function cleanup(): void;
        function risky(n: number): number {
            try {
                if (n < 0) throw new RangeError('negative');
                return n;
            } catch (error: unknown) {
                if (error instanceof RangeError) return -1;
                throw error;
            } finally {
                cleanup();
            }
        }
        function parses(text: string): boolean {
            try {
                JSON.parse(text);
                return true;
            } catch {
                return false;
            }
        }
        function search(grid: number[][], target: number): [number, number] | null {
            let found: [number, number] | null = null;
            outer: for (let r = 0; r < grid.length; r++) {
                for (let c = 0; c < grid[r].length; c++) {
                    if (grid[r][c] < 0) continue outer;
                    if (grid[r][c] === target) {
                        found = [r, c];
                        break outer;
                    }
                }
            }
            return found;
        }
        const fns: Array<() => number> = [];
        for (let i = 0; i < 3; i++) {
            fns.push(() => i);
        }
        const keys: string[] = [];
        for (const key in { a: 1, b: 2 }) keys.push(key);
        let total = 0;
        for (const value of [1, 2, 3]) total += value;
        for (const [k, v] of new Map<string, number>([['a', 1]])) total += v + k.length;
        let w = 0;
        while (w < 10) {
            w++;
            if (w % 2) continue;
            total += w;
        }
        do {
            w--;
        } while (w > 0);
        switch (total) {
            case 0:
                break;
            case 1:
            case 2:
                total++;
                break;
            default:
                total = risky(total) + Number(parses('{}'));
        }
        block: {
            if (total > 100) break block;
            total = fns.reduce((sum, fn) => sum + fn(), 0);
        }
        const found = search([[1, -1], [2, 3]], 3);
        ",
    );
}

#[test]
fn async_functions_and_generators_compile() {
    let unit = compile_verified(
        "async.ts",
        r"
        async function fetchText(url: string): Promise<string> {
            const response = await fetch(url);
            if (!response.ok) throw new Error(`HTTP ${response.status}`);
            return await response.text();
        }
        const delay = async (ms: number): Promise<void> => {
            await new Promise<void>((resolve) => setTimeout(resolve, ms));
        };
        function* range(start: number, end: number, step = 1): Generator<number, void, unknown> {
            for (let i = start; i < end; i += step) yield i;
        }
        function* indexed<T>(items: T[]): Generator<[number, T]> {
            let index = 0;
            for (const item of items) yield [index++, item];
        }
        function* delegating(): Generator<number, unknown, string> {
            const received = yield 0;
            yield* range(0, 3);
            return received;
        }
        async function* ticks(limit: number): AsyncGenerator<number> {
            for (let i = 0; i < limit; i++) {
                await delay(1);
                yield i;
            }
        }
        async function consume(): Promise<number> {
            let sum = 0;
            for await (const tick of ticks(3)) sum += tick;
            for (const n of range(0, 5)) sum += n;
            for (const [i] of indexed(['a', 'b'])) sum += i;
            return sum + [...delegating()].length;
        }
        class Queue<T> {
            private items: T[] = [];
            *[Symbol.iterator](): Iterator<T> {
                yield* this.items;
            }
            async drain(): Promise<T[]> {
                await null;
                return this.items.splice(0);
            }
        }
        const total = await consume();
        const text = fetchText('https://example.com').catch(() => '');
        const drained = await new Queue<number>().drain();
        ",
    );
    assert!(
        unit.flags.contains(CodeFlags::COROUTINE),
        "top-level `await` makes the module a coroutine"
    );
    assert!(any_unit_has(&unit, CodeFlags::GENERATOR), "function* units");
    assert!(any_unit_has(&unit, CodeFlags::ASYNC_GENERATOR), "async function* units");
}

#[test]
fn expressions_compile() {
    compile_verified(
        "expressions.ts",
        r#"
        interface TreeNode { parent?: TreeNode; name?: string; visit?(): string; children: TreeNode[] }
        declare const node: TreeNode | undefined;
        const visited = node?.parent?.visit?.();
        const chained = node?.parent?.children[0]?.name ?? "anonymous";
        const first = node?.children?.[0];
        let cache: Map<string, number> | undefined;
        cache ??= new Map();
        let count = 0;
        count ||= 1;
        count &&= 2;
        const fallback = (node?.name ?? "") || "unnamed";

        const { name = "root", parent: { name: parentName } = { name: "none" }, ...others } = node ?? { children: [] };
        const [head, , third = 3, ...tail] = [1, 2, undefined, 4, 5];
        let a = 1, b = 2;
        [a, b] = [b, a];
        function sum(...values: number[]): number {
            return values.reduce((acc, value) => acc + value, 0);
        }
        const defaults = { verbose: false, depth: 2 };
        const merged = { ...defaults, ...others, depth: 3, [`key${count}`]: true };
        const all = [head, third, ...tail];
        const total = sum(...all, a, b);

        const message = `outer ${`inner ${count + 1} ${`deep ${name}`}`} end ${parentName}`;
        const raw = String.raw`a\nb${count}`;

        const ratioRe = /^(\d+)\/(\d+)$/u;
        const ratio = total / count / 2;
        const parts = "a/b/c".split(/\//g).length / 3;
        const matched = ratioRe.test("1/2") ? (total + 1) / 2 : /x/.source.length;
        let half = count;
        half /= 2;

        const big = 10n ** 2n;
        const kind = typeof merged === "object" && "depth" in merged && !(merged instanceof Array);
        const nothing = void 0;
        const obj = {
            count,
            get doubled() { return this.count * 2; },
            set doubled(value: number) { this.count = value / 2; },
            method<T>(x: T): T { return x; },
            async load() { return await Promise.resolve(1); },
            *items() { yield 1; },
        };
        delete merged.verbose;
        const results = [visited, chained, first, fallback, message, raw, ratio, parts, matched, half, big, kind, nothing, obj.doubled];
        "#,
    );
}

#[test]
fn regex_literals_versus_division() {
    let arena = ts::parser::ParseArena::new();
    let program = ts::parser::parse(
        "declare const total: number, count: number;\n\
         const re = /ab+c\\/d[/]/gi;\n\
         const ratio = total! / [count][0]! / 2;\n\
         const avg = (total + count) / 2;",
        &arena,
        Mode::Module,
        ts::Dialect::TypeScript,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(program.body.len(), 3, "the `declare` statement is erased");
    let Expr::Regex { pattern, flags, .. } = first_init(program.body, 0) else {
        panic!("expected a regex literal");
    };
    assert_eq!(*pattern, "ab+c\\/d[/]");
    assert_eq!(*flags, "gi");
    let Expr::Binary {
        op: BinaryOp::Div,
        left,
        ..
    } = first_init(program.body, 1)
    else {
        panic!("expected a division");
    };
    assert!(matches!(**left, Expr::Binary { op: BinaryOp::Div, .. }));
    assert!(matches!(
        first_init(program.body, 2),
        Expr::Binary { op: BinaryOp::Div, .. }
    ));
}

#[test]
fn initialized_private_primitive_reads_avoid_module_cells_and_globals() {
    let unit = compile_verified(
        "consts.ts",
        r"
let caught = false;
try { tooLate(); } catch { caught = true; }
const delayed = 17;
function tooLate() { return delayed; }
const ready = 19;
export const afterInit = (n: number) => n + ready;
export const early = tooLate;
",
    );
    let all = units(&unit);
    let after = all.iter().find(|code| &*code.name == "afterInit").unwrap();
    let early = all.iter().find(|code| &*code.name == "tooLate").unwrap();
    assert!(after.cells.is_empty());
    assert!(after.consts.contains(&compiler::Constant::Int(compiler::Int::Small(19))));
    assert!(early.cells.iter().any(|cell| early.name(cell.name) == "delayed"));
}

#[test]
fn lowered_callables_share_collision_free_names_within_one_module() {
    let functions = "export function first() { return <a/>; }\nexport function second() { return <b/>; }";
    // Only the decoded binding name, not the raw source, collides with the JSX helper.
    for (binding, helper) in [(r"const \u0024x2\u0024jsxDEV = 1;", "$x2$$jsxDEV"), ("", "$x2$jsxDEV")] {
        let code = compile_verified("components.tsx", &format!("{binding}\n{functions}"));
        for name in ["first", "second"] {
            let child = code.children.iter().find(|child| &*child.name == name).unwrap();
            let Some(compiler::Constant::Tuple(metadata)) = child.consts.last() else {
                panic!("missing metadata for {name}");
            };
            let compiler::Constant::Str(source) = &child.consts[metadata[1].index()] else {
                panic!("missing source for {name}");
            };
            let source = source.as_py_str().as_str().unwrap();
            assert!(source.contains(helper), "{name}: {source}");
        }
    }
}

#[test]
fn es_modules_compile() {
    let source = r#"
        import fs, { readFileSync as readSync, type Stats } from "node:fs";
        import * as path from "node:path";
        import "./side-effect.js";
        import type { Config } from "./config.js";
        import data from "./data.json" with { type: "json" };
        export const VERSION = "1.0.0";
        export function joinAll(...parts: string[]): string {
            return path.join(...parts);
        }
        export class Loader {
            load(file: string): string {
                return readSync(file, "utf8");
            }
        }
        export enum Kind { File, Dir }
        export type { Config };
        export interface Exported { kind: Kind; stats?: Stats }
        export { fs as fileSystem, data };
        export * from "./reexported.js";
        export * as utils from "./utils.js";
        export default class DefaultLoader extends Loader {}
        const lazy = await import("./lazy.js");
        export { lazy };
        export const here = import.meta.url;
    "#;
    compile_verified("modules.ts", source);
    assert!(
        ts::compile(source, "modules.ts", Mode::Script, ts::Dialect::TypeScript).is_err(),
        "scripts reject `import`/`export`"
    );
}

#[test]
fn node_style_module_compiles() {
    compile_verified(
        "emitter.ts",
        r#"
        type Listener = (...args: any[]) => void;
        const kCapture = Symbol("kCapture");
        export class EventEmitter {
            static defaultMaxListeners = 10;
            #events = new Map<string | symbol, Listener[]>();
            [kCapture] = false;
            on(event: string | symbol, listener: Listener): this {
                const list = this.#events.get(event) ?? [];
                list.push(listener);
                this.#events.set(event, list);
                return this;
            }
            once(event: string | symbol, listener: Listener): this {
                const wrapper: Listener = (...args) => {
                    this.off(event, wrapper);
                    listener.apply(this, args);
                };
                return this.on(event, wrapper);
            }
            off(event: string | symbol, listener: Listener): this {
                const list = this.#events.get(event);
                if (!list) return this;
                const index = list.indexOf(listener);
                if (index !== -1) list.splice(index, 1);
                if (list.length === 0) this.#events.delete(event);
                return this;
            }
            emit(event: string | symbol, ...args: unknown[]): boolean {
                const list = this.#events.get(event);
                if (list === undefined || list.length === 0) {
                    if (event === "error") throw args[0] instanceof Error ? args[0] : new Error(String(args[0]));
                    return false;
                }
                for (const listener of [...list]) listener.apply(this, args);
                return true;
            }
            listenerCount(event: string | symbol): number {
                return this.#events.get(event)?.length ?? 0;
            }
        }
        export function once(emitter: EventEmitter, event: string): Promise<unknown[]> {
            return new Promise((resolve, reject) => {
                emitter.once(event, (...args: unknown[]) => resolve(args));
                if (event !== "error") emitter.once("error", reject);
            });
        }
        export default EventEmitter;
        "#,
    );
}

// ── dquickts corpus ─────────────────────────────────────────────────────────────

/// Modules under `node/lib` that must parse, compile, and verify.
const CORE_MODULES: &[&str] = &[
    "node/path.ts",
    "node/events.ts",
    "node/os.ts",
    "node/assert.ts",
    "node/querystring.ts",
    "internal/errors.ts",
    "internal/bootstrap.ts",
    "internal/encoding.ts",
];

/// The smallest share of corpus modules, in percent, that must parse.
const MIN_PARSE_PERCENT: usize = 90;

/// The smallest number of `.ts` modules expected under `node/lib`.
const MIN_CORPUS_FILES: usize = 80;

/// The `dquickts` checkout named by `$DQUICKTS_DIR`, if set.
fn dquickts_dir() -> Option<PathBuf> {
    env::var_os("DQUICKTS_DIR").map(PathBuf::from)
}

/// Every `.ts` file below `root`, sorted.
fn ts_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display()));
        for entry in entries {
            let path = entry
                .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
                .path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "ts") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// How far one corpus module got through the pipeline.
enum Outcome {
    /// Parsed, compiled, and verified.
    Compiled,
    /// Rejected by the parser.
    ParseFailed(CompileError),
    /// Parsed, then rejected by scope analysis or code generation.
    CompileFailed(CompileError),
    /// Compiled to bytecode that `compiler::verify` rejects.
    VerifyFailed(VerifyError),
}

/// Runs one module through `ts::parser::parse`, `ts::compile_module`, and `compiler::verify`.
fn check_module(filename: &str, source: &str) -> Outcome {
    if let Err(error) = ts::parser::parse(source, &ts::parser::ParseArena::new(), Mode::Module, ts::Dialect::TypeScript) {
        return Outcome::ParseFailed(error);
    }
    match ts::compile_module(source, filename, &ts::JsxOptions::default()) {
        Err(error) => Outcome::CompileFailed(error),
        Ok(unit) => compiler::verify(&unit).map_or_else(Outcome::VerifyFailed, |()| Outcome::Compiled),
    }
}

/// `name:line:column: message`.
fn located(name: &str, error: &CompileError) -> String {
    format!("{name}:{}:{}: {}", error.line, error.column, error.message)
}

#[test]
fn dquickts_node_lib_corpus() {
    let Some(dir) = dquickts_dir() else {
        println!("skipping: DQUICKTS_DIR is not set");
        return;
    };
    let root = dir.join("node/lib");
    if !root.is_dir() {
        println!("skipping: {} does not exist", root.display());
        return;
    }
    let files = ts_files(&root);
    let mut parsed = 0_usize;
    let mut compiled = BTreeSet::new();
    let mut failures = Vec::new();
    for path in &files {
        let name = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).unwrap_or_else(|error| panic!("{name}: {error}"));
        match check_module(&path.to_string_lossy(), &source) {
            Outcome::Compiled => {
                parsed += 1;
                compiled.insert(name);
            }
            Outcome::ParseFailed(error) => failures.push(format!("  parse   {}", located(&name, &error))),
            Outcome::CompileFailed(error) => {
                parsed += 1;
                failures.push(format!("  compile {}", located(&name, &error)));
            }
            Outcome::VerifyFailed(error) => {
                parsed += 1;
                failures.push(format!("  verify  {name}: {error}"));
            }
        }
    }

    let total = files.len();
    let percent = parsed as f64 * 100.0 / total.max(1) as f64;
    let mut report = format!(
        "dquickts corpus {}: {total} files, {parsed} parsed ({percent:.1}%), {} compiled+verified, {} failing",
        root.display(),
        compiled.len(),
        failures.len()
    );
    for failure in &failures {
        report.push('\n');
        report.push_str(failure);
    }
    println!("{report}");

    assert!(
        total >= MIN_CORPUS_FILES,
        "expected at least {MIN_CORPUS_FILES} modules under {}, found {total}",
        root.display()
    );
    let missing: Vec<&str> = CORE_MODULES
        .iter()
        .copied()
        .filter(|module| !compiled.contains(*module))
        .collect();
    assert!(
        missing.is_empty(),
        "core modules failed to parse, compile, or verify: {missing:?}\n{report}"
    );
    assert!(
        parsed * 100 >= total * MIN_PARSE_PERCENT,
        "parse rate {percent:.1}% is below {MIN_PARSE_PERCENT}%\n{report}"
    );
}

#[test]
fn dquickts_typescript_test_file() {
    let Some(dir) = dquickts_dir() else {
        println!("skipping: DQUICKTS_DIR is not set");
        return;
    };
    let path = dir.join("tests/test_typescript.ts");
    if !path.is_file() {
        println!("skipping: {} does not exist", path.display());
        return;
    }
    let name = path.to_string_lossy();
    let source = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{name}: {error}"));
    // The `assertSyntaxError(...)` sources are string literals: the file itself is valid.
    let arena = ts::parser::ParseArena::new();
    let program = ts::parser::parse(&source, &arena, Mode::Module, ts::Dialect::TypeScript).unwrap_or_else(|error| panic!("{}", located(&name, &error)));
    let functions: BTreeSet<&str> = program
        .body
        .iter()
        .filter_map(|stmt| match stmt {
            Stmt::FuncDecl(func) => Some(func.name),
            _ => None,
        })
        .collect();
    for expected in ["evalTS", "assertSyntaxError", "test_type_erasure", "test_classes", "test_namespaces"] {
        assert!(functions.contains(expected), "{name}: missing top-level function `{expected}`");
    }
    let unit = compile_verified(&name, &source);
    assert!(
        unit.flags.contains(CodeFlags::COROUTINE),
        "{name}: top-level `await` makes the module a coroutine"
    );
}
