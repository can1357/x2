// The native parser erases TypeScript, lowers JSX, and prints JavaScript without
// loading the source's imports or evaluating any part of it.
import { transform as emit } from "internal:transpiler";
import { invalidArguments } from "internal:bun/errors";

type Loader = "ts" | "tsx" | "js" | "jsx";
type Source = string | ArrayBufferView | ArrayBuffer;
type CompilerOptions = { jsx?: string; jsxFactory?: string; jsxFragmentFactory?: string; jsxImportSource?: string };
type Options = { loader?: Loader; tsconfig?: string | { compilerOptions?: CompilerOptions } };

function loaderFlags(loader: Loader): number {
	switch (loader) {
		case "ts": return 1;
		case "js":
		case "jsx": return 2;
		case "tsx": return 3;
		default: throw invalidArguments(`Unsupported JavaScript loader: ${loader}`);
	}
}

export class Transpiler {
	#loader: number;
	#jsx?: string;
	#factory?: string;
	#fragment?: string;
	#importSource?: string;

	constructor(options: Options = {}) {
		this.#loader = loaderFlags(options.loader ?? "jsx");
		const config = typeof options.tsconfig === "string" ? JSON.parse(options.tsconfig) : options.tsconfig;
		const compiler = config?.compilerOptions;
		this.#jsx = compiler?.jsx;
		this.#factory = compiler?.jsxFactory;
		this.#fragment = compiler?.jsxFragmentFactory;
		this.#importSource = compiler?.jsxImportSource;
	}

	transformSync(code: Source, loader?: Loader | object): string {
		const flags = typeof loader === "string" ? loaderFlags(loader) : this.#loader;
		if (typeof code !== "string") {
			if (!ArrayBuffer.isView(code) && !(code instanceof ArrayBuffer)) {
				throw invalidArguments("Expected code to be a string or buffer");
			}
			code = new TextDecoder().decode(code);
		}
		return emit(code, flags, this.#jsx, this.#factory, this.#fragment, this.#importSource);
	}

	async transform(code: Source, loader?: Loader): Promise<string> {
		return this.transformSync(code, loader);
	}
}
