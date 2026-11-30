import { type Blob, BlobBacked, blobInternal } from "internal:blob";
import type { BlobInternal } from "internal:blob";
import type { DiagnosticPosition } from "internal:resolve-message";
import { ObjectDefineProperties, ObjectDefineProperty, ObjectGetOwnPropertyNames, ObjectSetPrototypeOf, ReflectDeleteProperty } from "internal:primordials";

export type Loader = "js" | "jsx" | "ts" | "tsx" | "json" | "jsonc" | "toml" | "yaml" | "xml" |
	"file" | "napi" | "wasm" | "text" | "css" | "html" | "empty" | "dataurl" | "base64";
const loaders: readonly Loader[] = ["js", "jsx", "ts", "tsx", "json", "jsonc", "toml", "yaml", "xml",
	"file", "napi", "wasm", "text", "css", "html", "empty", "dataurl", "base64"];

/** Validate loader names received from build config or plugin callbacks. */
export function isBuildLoader(value: unknown): value is Loader {
	return typeof value === "string" && loaders.some((loader) => loader === value);
}

export type Kind = "entry-point" | "chunk" | "asset" | "sourcemap" | "bytecode";

export interface BuildArtifact extends Pick<Blob, "arrayBuffer" | "json" | "size" | "slice" | "stream" | "text" | "type"> {
	readonly path: string;
	readonly kind: Kind;
	readonly loader: Loader;
	readonly hash: string | null;
	readonly sourcemap: BuildArtifact | null;
}

type Metadata = { path: string; kind: Kind; loader: Loader; hash: string | null; sourcemap: BuildArtifact | null };
const key = Symbol("BuildArtifact");
function hasMetadata(blob: BlobInternal): blob is BlobInternal & { [key]: Metadata } {
	return key in blob;
}

function artifactOf(receiver: object): BlobInternal & { [key]: Metadata } {
	const blob = blobInternal(receiver);
	if (blob === undefined || !hasMetadata(blob)) throw new TypeError("Expected this to be instanceof BuildArtifact");
	return blob;
}

class Artifact extends BlobBacked implements BuildArtifact {
	constructor(bytes: Uint8Array, type: string, data: Metadata) {
		super(bytes, type);
		Object.defineProperty(blobInternal(this)!, key, { value: data });
	}

	arrayBuffer() { return artifactOf(this).object.arrayBuffer(); }
	get hash() { return artifactOf(this)[key].hash; }
	json() { return artifactOf(this).object.json(); }
	get kind() { return artifactOf(this)[key].kind; }
	get loader() { return artifactOf(this)[key].loader; }
	get path() { return artifactOf(this)[key].path; }
	get size() { return artifactOf(this).size; }
	slice(start: unknown = undefined, end: unknown = undefined, type: unknown = undefined) {
		return artifactOf(this).object.slice(start, end, type);
	}
	get sourcemap() { return artifactOf(this)[key].sourcemap; }
	stream() { return artifactOf(this).object.stream(); }
	text() { return artifactOf(this).object.text(); }
	get type() { return artifactOf(this).type; }
}
ReflectDeleteProperty(Artifact.prototype, "constructor");
{
	const names = ObjectGetOwnPropertyNames(Artifact.prototype);
	for (let i = 0; i < names.length; i++) ObjectDefineProperty(Artifact.prototype, names[i], { enumerable: true, configurable: false });
}
ObjectDefineProperty(Artifact.prototype, Symbol.toStringTag, { value: "BuildArtifact", configurable: true });

export function artifact(bytes: Uint8Array, type: string, data: Metadata): BuildArtifact {
	return new Artifact(bytes, type, data);
}

const token = Symbol("BuildMessage");

export class BuildMessage {
	#message: string;
	#position: DiagnosticPosition | null;

	constructor(key?: symbol, message = "", position: DiagnosticPosition | null = null) {
		if (key !== token) throw new TypeError("Illegal constructor");
		this.#message = message;
		this.#position = position;
	}

	get column(): number { return this.#position?.column ?? 0; }
	get level(): "error" { return "error"; }
	get line(): number { return this.#position?.line ?? 0; }
	get message(): string { return this.#message; }
	set message(value: string) { this.#message = String(value); }
	get notes(): undefined { return undefined; }
	get position(): DiagnosticPosition | null { return this.#position; }
	toJSON() { return { name: "BuildMessage", position: this.position, message: this.message, level: this.level }; }
	toString(): string { return `BuildMessage: ${this.message}`; }
}
ObjectSetPrototypeOf(BuildMessage.prototype, Error.prototype);
{
	const names = ObjectGetOwnPropertyNames(BuildMessage.prototype);
	for (let i = 0; i < names.length; i++) {
		if (names[i] !== "constructor") ObjectDefineProperty(BuildMessage.prototype, names[i], { enumerable: true, configurable: false });
	}
}
ObjectDefineProperties(BuildMessage.prototype, {
	name: { value: "BuildMessage", enumerable: true, configurable: true },
	[Symbol.toPrimitive]: {
		value: function toPrimitive(this: BuildMessage, hint: string) { return hint === "number" ? NaN : this.toString(); },
		configurable: true,
	},
	[Symbol.toStringTag]: { value: "BuildMessage", configurable: true },
});
ObjectDefineProperty(BuildMessage, "length", { value: 0 });

export function diagnostic(message: string, position: DiagnosticPosition | null = null): BuildMessage {
	return new BuildMessage(token, message, position);
}
