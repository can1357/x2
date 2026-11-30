// internal:resolve-message — Bun's `ResolveMessage` (src/runtime/api/ResolveMessage.rs and
// its class definition at bun-v1.4.4): the error a module specifier that does not resolve
// throws from `import`, `import()`, `require`, `require.resolve`, `import.meta.resolve` and
// `Bun.resolveSync`.
//
// The class cannot be constructed by programs (`new ResolveMessage()` is an illegal
// constructor); the module loader makes instances with `create`. An instance has no own
// properties: `message` (writable), `code`, `specifier`, `referrer`, `importKind`, `level`,
// `position`, `line`, `column`, `requireStack` and `stack` are accessors of the prototype,
// which inherits from `Error.prototype` so that `instanceof Error` holds. `util.inspect`
// shows Bun's log line (`error: Cannot find module './x' from '/dir/file.js'`).

import { ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetOwnPropertyNames, ObjectSetPrototypeOf, SymbolFor } from "internal:primordials";

/** A JS value whose shape is only known at run time. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** The key that lets `create` through the constructor's guard. */
const token = Symbol("ResolveMessage");

export interface DiagnosticPosition {
	lineText: string;
	file: string;
	namespace: string;
	line: number;
	column: number;
	length: number;
	offset: number;
}

/** The fields of one message. */
interface Fields {
	message: string;
	code: string;
	specifier: string;
	referrer: string;
	importKind: string;
	requireStack: string[] | undefined;
	stack: string | undefined;
	position: DiagnosticPosition | null;
}

/** `Cannot find module 'x' from 'referrer'`: the line Bun's log prints for the failure. */
function logText(f: Fields): string {
	if (f.code === "ERR_UNKNOWN_BUILTIN_MODULE") return f.message;
	const what = f.message.startsWith("Cannot find package") ? "package" : "module";
	const prefix = "Cannot find package '";
	const end = f.message.indexOf("' imported from ");
	const name = what === "package" && end > prefix.length ? f.message.slice(prefix.length, end) : f.specifier;
	return `Cannot find ${what} '${name}' from '${f.referrer}'`;
}

/** The private fields of a `ResolveMessage`, or `undefined` for any other value (set by the
 * class's static block, which alone can name the private field). */
let fieldsOf: (value: object) => Fields | undefined;

/** The fields of a `ResolveMessage` receiver; a `TypeError` for anything else. */
function of(self: unknown): Fields {
	const found = typeof self === "object" && self !== null ? fieldsOf(self) : undefined;
	if (found === undefined) throw new TypeError("Expected this to be instanceof ResolveMessage");
	return found;
}

export class ResolveMessage {
	#fields: Fields;

	constructor(...args: unknown[]) {
		if (args[0] !== token) throw new TypeError("Illegal constructor");
		this.#fields = args[1] as Fields;
	}

	static {
		fieldsOf = (value) => (#fields in value ? (value as ResolveMessage).#fields : undefined);
	}

	get code(): string {
		return of(this).code;
	}

	get column(): number {
		return of(this).position?.column ?? 0;
	}

	get importKind(): string {
		return of(this).importKind;
	}

	get level(): string {
		of(this);
		return "error";
	}

	get line(): number {
		return of(this).position?.line ?? 0;
	}

	get message(): string {
		return of(this).message;
	}

	set message(value: string) {
		of(this).message = String(value);
	}

	get position(): DiagnosticPosition | null {
		return of(this).position;
	}

	get referrer(): string {
		return of(this).referrer;
	}

	get requireStack(): string[] | undefined {
		return of(this).requireStack;
	}

	get specifier(): string {
		return of(this).specifier;
	}

	get stack(): string {
		const f = of(this);
		return f.stack ?? `ResolveMessage: ${f.message}`;
	}

	set stack(value: string) {
		of(this).stack = String(value);
	}

	toJSON(): Dynamic {
		const f = of(this);
		return {
			name: "ResolveMessage",
			position: f.position,
			message: f.message,
			level: "error",
			specifier: f.specifier,
			importKind: f.importKind,
			referrer: f.referrer,
		};
	}

	toString(): string {
		return `ResolveMessage: ${of(this).message}`;
	}
}

const proto: Dynamic = ResolveMessage.prototype;
ObjectSetPrototypeOf(proto, Error.prototype);
for (let index = 0, items = ObjectGetOwnPropertyNames(proto); index < items.length; index++) {
	const key = items[index];
	if (key === "constructor") continue;
	const descriptor = ObjectGetOwnPropertyDescriptor(proto, key) as PropertyDescriptor;
	descriptor.enumerable = true;
	descriptor.configurable = false;
	ObjectDefineProperty(proto, key, descriptor);
}
ObjectDefineProperty(proto, "name", { value: "ResolveMessage", writable: true, enumerable: true, configurable: true });
ObjectDefineProperty(proto, Symbol.toPrimitive, {
	value: function toPrimitive(this: unknown, hint: string): string {
		return hint === "number" ? (Number.NaN as unknown as string) : `ResolveMessage: ${of(this).message}`;
	},
	writable: true,
	enumerable: false,
	configurable: true,
});
ObjectDefineProperty(proto, Symbol.toStringTag, { value: "ResolveMessage", writable: false, enumerable: false, configurable: true });
ObjectDefineProperty(proto, SymbolFor("nodejs.util.inspect.custom"), {
	value: function inspect(this: unknown): string {
		return `error: ${logText(of(this))}`;
	},
	writable: true,
	enumerable: false,
	configurable: true,
});

/** A new `ResolveMessage` (the module loader's constructor). */
export function create(
	message: string,
	code: string,
	specifier: string,
	referrer: string,
	importKind: string,
	requireStack?: string[],
	position: DiagnosticPosition | null = null,
): ResolveMessage {
	return new ResolveMessage(token, { message, code, specifier, referrer, importKind, requireStack, stack: undefined, position });
}

export default ResolveMessage;
