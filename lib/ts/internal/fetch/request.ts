// internal:fetch/request — Bun's Request constructor, body readers and dispatch metadata.
import { codedError } from "internal:errors";
import { AbortController, AbortSignal } from "internal:event-target";
import {
	BodyInternal, bodyArrayBuffer, bodyBlob, bodyBytes, bodyFormData, bodyJson, bodyStream,
	bodyText, bodyTextStream, cloneBody, extractBody, isBodyUsed, registerBodyOwner,
} from "internal:fetch/body";
import { type Headers, HeaderList, fillHeaders, headersFromList } from "internal:fetch/headers";
import { HTTP_METHODS } from "internal:http-methods";
import { type ReadableStream } from "internal:webstreams/readable";
import { type Dynamic, redefineInOrder, setLength } from "internal:webstreams/util";
import { Buffer } from "node:buffer";
import { URL } from "node:url";
import { MapPrototypeSet, ObjectDefineProperty, StringPrototypeToLowerCase } from "internal:primordials";

const methods = new Map<string, string>();
for (let index = 0; index < HTTP_METHODS.length; index++) {
	const method = HTTP_METHODS[index];
	MapPrototypeSet(methods, method, method);
	MapPrototypeSet(methods, StringPrototypeToLowerCase(method), method);
}
const MODES = ["same-origin", "no-cors", "cors", "navigate"];
const CACHES = ["default", "no-store", "reload", "no-cache", "force-cache", "only-if-cached"];
const REDIRECTS = ["follow", "manual", "error"];

function option(value: unknown, fallback: string, allowed: string[], key: string): string {
	if (value == null) return fallback;
	if (typeof value !== "string") throw codedError("ERR_INVALID_ARG_TYPE", `${key} must be a string`, TypeError);
	if (!allowed.includes(value)) {
		const choices = allowed.slice(0, -1).map((s) => `'${s}'`).join(", ");
		throw codedError("ERR_INVALID_ARG_TYPE", `${key} must be one of ${choices} or '${allowed[allowed.length - 1]}'`, TypeError);
	}
	return value;
}

function absoluteURL(input: unknown): string {
	const url = String(input);
	if (url === "") throw new Error("Failed to construct 'Request': url is required.");
	try {
		return new URL(url).href;
	} catch {
		throw codedError("ERR_INVALID_URL", `Failed to construct 'Request': Invalid URL ${JSON.stringify(url)}`, TypeError);
	}
}

type State = {
	url: string; method: string; mode: string; redirect: string; cache: string;
	signal: AbortSignal | null; list: HeaderList; headers: Headers | null; body: BodyInternal | null;
};
const CREATE = Symbol("create");
let stateOf: (value: unknown) => State | undefined;
function object(value: unknown): value is object {
	return value !== null && (typeof value === "object" || typeof value === "function");
}

function signalOf(state: State): AbortSignal {
	return state.signal ??= new AbortController().signal;
}

/** A request built from bytes is spent as soon as its stream acquires a reader, even if released unread. */
function bodyOf(state: State): BodyInternal | null {
	const body = state.body;
	if (body !== null && body.source.kind !== "stream" && body.stream?.everLocked) body.used = true;
	return body;
}

function locked(body: BodyInternal): boolean {
	return body.stream !== null && body.stream.reader !== undefined;
}

function lockedError(): Error {
	return codedError("ERR_INVALID_STATE", "Invalid state: ReadableStream is locked", TypeError);
}

/** A tee does not change the immutable source of a replayable Request. Both branches retain it. */
function cloneRequestBody(body: BodyInternal | null): BodyInternal | null {
	const copy = cloneBody(body);
	if (copy !== null && body !== null) copy.source = body.source;
	return copy;
}

/** Copy construction differs from clone(): it propagates an already disturbed stream rather than rejecting. */
function copyBody(state: State, hasInit: boolean): BodyInternal | null {
	const body = bodyOf(state);
	if (body === null) return null;
	if (isBodyUsed(body)) {
		if (body.stream === null) {
			if (hasInit) throw new TypeError("Body object should not be disturbed or locked");
			return extractBody("");
		}
		const copy = new BodyInternal(body.source, null, body.type, body.headerType);
		copy.used = true;
		return copy;
	}
	if (locked(body)) throw lockedError();
	return cloneRequestBody(body);
}

function prepare(input: Dynamic, init: Dynamic, forFetch: boolean): State {
	const source = stateOf(input);
	const hasInit = object(init);
	const dict = source === undefined && object(input) && !(input instanceof URL) ? input : undefined;
	let url: string;
	if (source !== undefined) {
		const override = init?.url;
		url = override === undefined ? source.url : absoluteURL(override);
	} else if (typeof input === "string" || input instanceof URL) {
		url = absoluteURL(input);
	} else if (dict !== undefined) {
		const override = init?.url;
		const given = override === undefined ? dict.url : override;
		if (given !== undefined) url = absoluteURL(given);
		else if (typeof dict.toString === "function" && dict.toString !== Object.prototype.toString) url = absoluteURL(dict);
		else throw new Error("Failed to construct 'Request': url is required.");
	} else {
		throw new Error("Failed to construct 'Request': expected non-empty string or object" + (typeof input === "symbol" ? "" : ", got undefined"));
	}
	const methodOverride = init?.method;
	const methodInput = hasInit ? methodOverride : dict?.method;
	// Bun recognizes all-upper and all-lower spellings; unknown methods fall back to GET.
	const method = methodInput === undefined ? source?.method ?? "GET" : methods.get(String(methodInput)) ?? "GET";
	const mode = option(init?.mode ?? dict?.mode, source?.mode ?? "cors", MODES, "mode");
	const cache = option(init?.cache ?? dict?.cache, source?.cache ?? "default", CACHES, "cache");
	const redirect = option(init?.redirect ?? dict?.redirect, source?.redirect ?? "follow", REDIRECTS, "redirect");
	const signalOverride = init?.signal;
	const signalInit = signalOverride === undefined ? dict?.signal : signalOverride;
	let signal: AbortSignal | null;
	if (signalInit === undefined && source !== undefined) signal = hasInit ? signalOf(source) : source.signal;
	else if (signalInit == null) signal = null;
	else if (signalInit instanceof AbortSignal) signal = signalInit;
	else throw new TypeError("Failed to construct 'Request': signal is not of type AbortSignal.");
	const headersOverride = init?.headers;
	const headersInit = headersOverride === undefined ? dict?.headers : headersOverride;
	if (headersInit === null) throw new TypeError("Type error");
	const list = headersInit === undefined && source !== undefined ? source.list.copy() : new HeaderList();
	if (headersInit !== undefined) fillHeaders(list, headersInit);
	const bodyOverride = init?.body;
	const bodyInit = bodyOverride === undefined ? dict?.body : bodyOverride;
	let body: BodyInternal | null = null;
	if (bodyInit !== undefined && bodyInit !== null) body = extractBody(bodyInit);
	else if (bodyInit === undefined && source !== undefined) body = forFetch ? bodyOf(source) : copyBody(source, hasInit);
	// GET and HEAD may carry a body on a constructed Request; fetch validates that at dispatch.
	return { url, method, cache, mode, redirect, signal, list, headers: null, body };
}

/** Reads fail differently for an undisturbed locked source stream and an already spent body. */
function consume<T>(state: State, read: (body: BodyInternal | null, headers: HeaderList) => Promise<T>): Promise<T> {
	const body = bodyOf(state);
	if (body !== null && !isBodyUsed(body) && locked(body)) return Promise.reject(lockedError());
	return read(body, state.list);
}

export class Request {
	#r: State;
	static {
		stateOf = (value) => object(value) && #r in value ? value.#r : undefined;
	}
	constructor(input: Dynamic = undefined, init: Dynamic = undefined) {
		if (arguments.length === 0) throw new Error("Failed to construct 'Request': 1 argument required, but only 0 present.");
		this.#r = input === CREATE ? init : prepare(input, init, false);
	}

	get url(): string { return this.#r.url; }
	get method(): string { return this.#r.method; }
	get mode(): string { return this.#r.mode; }
	get cache(): string { return this.#r.cache; }
	get redirect(): string { return this.#r.redirect; }
	get credentials(): string { void this.#r; return "include"; }
	get destination(): string { void this.#r; return ""; }
	get integrity(): string { void this.#r; return ""; }
	get referrer(): string { return this.#r.list.get("referrer") ?? ""; }
	get referrerPolicy(): string { void this.#r; return ""; }
	get signal(): AbortSignal { return signalOf(this.#r); }
	get headers(): Headers {
		const state = this.#r;
		if (state.headers === null) {
			const body = bodyOf(state);
			if (body !== null && body.headerType !== null && !isBodyUsed(body) && !state.list.has("content-type")) {
				state.list.set("content-type", body.headerType);
			}
			state.headers = headersFromList(state.list);
		}
		return state.headers;
	}
	get body(): ReadableStream | null {
		const body = this.#r.body;
		return body === null ? null : bodyStream(body).object;
	}
	get bodyUsed(): boolean { return isBodyUsed(bodyOf(this.#r)); }
	arrayBuffer(): Promise<ArrayBuffer> { return consume(this.#r, bodyArrayBuffer); }
	bytes(): Promise<Uint8Array> { return consume(this.#r, bodyBytes); }
	blob(): Promise<unknown> { return consume(this.#r, bodyBlob); }
	formData(): Promise<unknown> { return consume(this.#r, bodyFormData); }
	json(): Promise<unknown> { return consume(this.#r, bodyJson); }
	text(): Promise<string> { return consume(this.#r, bodyText); }
	textStream(): ReadableStream { return bodyTextStream(bodyOf(this.#r)).object; }
	clone(): Request {
		const state = this.#r;
		return new Request(CREATE, { ...state, list: state.list.copy(), headers: null, body: cloneRequestBody(bodyOf(state)) });
	}
}

registerBodyOwner((value) => stateOf(value)?.body);

/** Fetch consumes the original request's body, unlike the public copy constructor. */
export function requestForFetch(input: Dynamic, init: Dynamic = undefined): Request {
	if (init == null && stateOf(input) !== undefined) return input;
	return new Request(CREATE, prepare(input, init, true));
}

function requestBody(request: Request): BodyInternal | null {
	return (stateOf(request) as State).body;
}

export function requestBodyKind(request: Request): "none" | "stream" | "replayable" {
	const body = requestBody(request);
	return body === null ? "none" : body.source.kind === "stream" ? "stream" : "replayable";
}

/** The size of the encoded body for HTTP framing, if known without consuming it. */
export function requestBodyLength(request: Request): number | undefined {
	const body = requestBody(request);
	if (body === null) return 0;
	const source = body.source;
	if (source.kind === "bytes") return source.bytes.byteLength;
	if (source.kind === "text") return Buffer.byteLength(source.text);
	if (source.kind === "blob") return source.blob.size;
	return undefined;
}

/** Replay a preserved upload source on redirect, without teeing or buffering a one-shot stream. */
export function requestBodyReplay(request: Request): ReadableStream | null {
	const body = requestBody(request);
	if (body === null || body.source.kind === "stream") return null;
	return bodyStream(new BodyInternal(body.source, null, body.type, body.headerType)).object;
}

{
	const proto = Request.prototype;
	setLength(proto.clone, 1);
	const members = ["arrayBuffer", "blob", "body", "bodyUsed", "bytes", "cache", "clone", "credentials", "destination", "formData", "headers", "integrity", "json", "method", "mode", "redirect", "referrer", "referrerPolicy", "signal", "text", "textStream", "url"];
	redefineInOrder(proto, members, (descriptor) => { descriptor.enumerable = true; descriptor.configurable = false; });
	redefineInOrder(proto, ["constructor"], () => {});
	ObjectDefineProperty(proto, Symbol.toStringTag, { value: "Request", configurable: true });
}
