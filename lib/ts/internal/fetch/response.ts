// internal:fetch/response — the Fetch `Response` class as Bun exposes it: the constructor,
// `Response.json`/`error`/`redirect`, the response attributes and the body methods (shared
// with `Request` through `internal:fetch/body`), plus Bun's `textStream()`.
//
// As in Bun, a body's own content type (a typed blob, FormData, URLSearchParams) joins the
// headers when `headers` is first read while the body is still unused.

import { codedError } from "internal:errors";
import {
	type BodyInternal,
	bodyArrayBuffer,
	bodyBlob,
	bodyBytes,
	bodyFormData,
	bodyJson,
	bodyStream,
	bodyText,
	bodyTextStream,
	cloneBody,
	extractBody,
	isBodyUsed,
	registerBodyOwner,
	textBody,
} from "internal:fetch/body";
import { HeaderList, type Headers, fillHeaders, headersFromList } from "internal:fetch/headers";
import { type Dynamic, redefineInOrder, setLength } from "internal:webstreams/util";
import { URL } from "node:url";
import { ObjectDefineProperty } from "internal:primordials";

export class ResponseInternal {
	type: "default" | "error" | "basic" | "cors" | "opaque" | "opaqueredirect" = "default";
	status = 200;
	statusText = "";
	url = "";
	redirected = false;
	headerList: HeaderList = new HeaderList();
	headers: Headers | null = null;
	body: BodyInternal | null = null;
}

let responseOf: (value: unknown) => ResponseInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The internal record of a `Response`, or `undefined`. */
export function responseInternal(value: unknown): ResponseInternal | undefined {
	return responseOf(value);
}

const CREATE = Symbol("create");

function receiverError(member: string): TypeError {
	return new TypeError(`Response.prototype.${member} can only be called on a Response`);
}

/** `initialize a response` from a `ResponseInit`. */
function initialize(response: ResponseInternal, init: Dynamic): void {
	if (init === undefined || init === null) return;
	if (typeof init !== "object" && typeof init !== "function") {
		throw codedError("ERR_INVALID_ARG_TYPE", "Failed to construct 'Response': The provided body value is not of type 'ResponseInit'", TypeError);
	}
	if (init.status !== undefined) {
		const status = Math.trunc(Number(init.status));
		if (!(status === 101 || (status >= 200 && status <= 599))) {
			throw new RangeError(`The status provided (${status}) must be 101 or in the range of [200, 599]`);
		}
		response.status = status;
	}
	if (init.statusText !== undefined) response.statusText = String(init.statusText);
	fillHeaders(response.headerList, init.headers);
}

function newResponse(internal: ResponseInternal): Response {
	return new Response(CREATE, internal);
}

export class Response {
	#r: ResponseInternal;

	static {
		responseOf = (value) => (isObject(value) && #r in value ? value.#r : undefined);
	}

	constructor(body: Dynamic = undefined, init: Dynamic = undefined) {
		if (body === CREATE) {
			this.#r = init as ResponseInternal;
			return;
		}
		const response = new ResponseInternal();
		initialize(response, init);
		if (body !== undefined && body !== null) response.body = extractBody(body);
		this.#r = response;
	}

	static error(): Response {
		const response = new ResponseInternal();
		response.type = "error";
		response.status = 0;
		return newResponse(response);
	}

	static redirect(url: unknown = undefined, init: Dynamic = undefined): Response {
		const response = new ResponseInternal();
		let status = 302;
		if (typeof init === "number") {
			status = init;
		} else if (init !== undefined && init !== null && typeof init === "object") {
			if (init.status !== undefined) status = Math.trunc(Number(init.status));
			if (init.statusText !== undefined) response.statusText = String(init.statusText);
			fillHeaders(response.headerList, init.headers);
		}
		if (status !== 301 && status !== 302 && status !== 303 && status !== 307 && status !== 308) {
			throw new RangeError("Failed to execute 'redirect' on 'Response': Invalid status code");
		}
		response.status = status;
		let location = String(url);
		try {
			location = new URL(location).href;
		} catch {
			// Bun keeps a relative location as given.
		}
		response.headerList.set("location", location);
		return newResponse(response);
	}

	get type(): string {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("type");
		return response.type;
	}

	get url(): string {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("url");
		return response.url;
	}

	get redirected(): boolean {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("redirected");
		return response.redirected;
	}

	get status(): number {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("status");
		return response.status;
	}

	get ok(): boolean {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("ok");
		return response.status >= 200 && response.status <= 299;
	}

	get statusText(): string {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("statusText");
		return response.statusText;
	}

	get headers(): Headers {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("headers");
		if (response.headers === null) {
			const body = response.body;
			if (body !== null && body.headerType !== null && !isBodyUsed(body) && !response.headerList.has("content-type")) {
				response.headerList.set("content-type", body.headerType);
			}
			response.headers = headersFromList(response.headerList);
		}
		return response.headers;
	}

	get body(): Dynamic {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("body");
		return response.body === null ? null : bodyStream(response.body).object;
	}

	get bodyUsed(): boolean {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("bodyUsed");
		return isBodyUsed(response.body);
	}

	clone(): Response {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("clone");
		const copy = new ResponseInternal();
		copy.type = response.type;
		copy.status = response.status;
		copy.statusText = response.statusText;
		copy.url = response.url;
		copy.redirected = response.redirected;
		copy.body = cloneBody(response.body);
		copy.headerList = response.headerList.copy();
		return newResponse(copy);
	}

	text(): Promise<string> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("text"));
		return bodyText(response.body);
	}

	json(): Promise<unknown> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("json"));
		return bodyJson(response.body);
	}

	arrayBuffer(): Promise<ArrayBuffer> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("arrayBuffer"));
		return bodyArrayBuffer(response.body);
	}

	bytes(): Promise<Uint8Array> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("bytes"));
		return bodyBytes(response.body);
	}

	blob(): Promise<unknown> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("blob"));
		return bodyBlob(response.body, response.headerList);
	}

	formData(): Promise<unknown> {
		const response = responseOf(this);
		if (response === undefined) return Promise.reject(receiverError("formData"));
		return bodyFormData(response.body, response.headerList);
	}

	textStream(): Dynamic {
		const response = responseOf(this);
		if (response === undefined) throw receiverError("textStream");
		return bodyTextStream(response.body).object;
	}
}

/** `Response.json(data, init)`: installed on the class below (not a static member, so it does not share a slot with `Response.prototype.json`). */
function json(data: unknown = undefined, init: Dynamic = undefined): Response {
	const response = new ResponseInternal();
	initialize(response, init);
	let text = "";
	if (arguments.length > 0) {
		const json = JSON.stringify(data);
		if (json === undefined) throw new TypeError("Value is not JSON serializable");
		text = json;
	}
	if (!response.headerList.has("content-type")) response.headerList.set("content-type", "application/json;charset=utf-8");
	response.body = textBody(text, "application/json;charset=utf-8");
	return newResponse(response);
}

registerBodyOwner((value) => responseOf(value)?.body);

// Bun's Response members are enumerable and non-configurable, listed alphabetically before
// `constructor`; the statics are enumerable too.
{
	const proto = Response.prototype;
	setLength(proto.clone, 1);
	const members = ["arrayBuffer", "blob", "body", "bodyUsed", "bytes", "clone", "formData", "headers", "json", "ok", "redirected", "status", "statusText", "text", "textStream", "type", "url"];
	redefineInOrder(proto, members, (descriptor) => {
		descriptor.enumerable = true;
		descriptor.configurable = false;
	});
	redefineInOrder(proto, ["constructor"], () => {});
	ObjectDefineProperty(proto, Symbol.toStringTag, { value: "Response", writable: false, enumerable: false, configurable: true });
	const statics: Record<string, unknown> = { error: Response.error, json, redirect: Response.redirect };
	for (const key in statics) {
		delete (Response as Dynamic)[key];
		ObjectDefineProperty(Response, key, { value: statics[key], writable: true, enumerable: true, configurable: false });
		setLength(statics[key], 0);
	}
}
