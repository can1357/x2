import { expect, test } from "bun:test";

test("transformed TS runs as JavaScript and keeps value imports", () => {
	const ts = new Bun.Transpiler({ loader: "ts" });
	const source = ts.transformSync(`
		interface Box<T> { value: T }
		type N = number;
		function read<T>(box: Box<T>): T { return box.value! }
		enum Scale { Double = 2, Quad = Double * 2 }
		class Boxed { constructor(public readonly value: number) {} }
		return read<N>(new Boxed(Scale.Quad)) satisfies number;
	`);
	expect(new Function(source)()).toBe(4);
	const esm = ts.transformSync(`import type {Shape} from "type-only"; import {n} from "values"; export const v: Shape = n`);
	expect(esm.includes("type-only")).toBe(false);
	expect(esm.includes("values")).toBe(true);
	expect(esm.includes("export")).toBe(true);
});

test("TSX lowers component, props and children to executable factory calls", () => {
	const tsx = new Bun.Transpiler({ loader: "tsx", tsconfig: { compilerOptions: { jsx: "react", jsxFactory: "h" } } });
	const js = tsx.transformSync(`function App({n}: {n: number}) { return <span title={n + 1}>{n}</span> } return App({n: 4})`);
	expect(new Function("h", js)((tag: string, props: {title: number}, child: number) => [tag, props.title, child])).toEqual(["span", 5, 4]);
});

test("syntax errors are reported instead of returning the input", () => {
	const ts = new Bun.Transpiler({ loader: "ts" });
	expect(() => ts.transformSync("const value: number = ;")).toThrow();
});
