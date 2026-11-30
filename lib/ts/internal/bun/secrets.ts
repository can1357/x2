// Bun's credential API validates synchronously, before queuing an OS request.
import { init, submit } from "internal:bun-secrets";
import { NodeError, NodeRangeError, NodeTypeError } from "internal:errors";
import { invalidArguments, invalidArgValue } from "internal:bun/errors";
import { isProxy } from "internal:types";
import { ObjectDefineProperties } from "internal:primordials";

init(NodeError, NodeTypeError, NodeRangeError);

const objectPrototype = Object.prototype;
const getOwn = Object.getOwnPropertyDescriptor;
const hasOwn = Object.hasOwn;
const getPrototype = Object.getPrototypeOf;
const get = Reflect.get;
const apply = Reflect.apply;
const includes = String.prototype.includes;
const nul = ["\0"];

function containsNull(value: string): boolean {
	return apply(includes, value, nul);
}

function option(options: object, key: string): unknown {
	// Read custom prototypes with the original receiver, but do not inherit options from
	// Object.prototype: an unrelated prototype mutation must not select a credential.
	let current: object | null = options;
	do {
		if (isProxy(current)) return get(current, key, options);
		const descriptor = getOwn(current, key);
		if (descriptor !== undefined) {
			if (hasOwn(descriptor, "value")) return descriptor.value;
			const getter = descriptor.get;
			return getter === undefined ? undefined : apply(getter, options, []);
		}
		current = getPrototype(current);
	} while (current !== null && current !== objectPrototype);
	return undefined;
}

const GET = 0;
const SET = 1;
const DELETE = 2;
type Operation = typeof GET | typeof SET | typeof DELETE;

function request(operation: Operation, options: unknown, name: unknown, value: unknown) {
	let service: string;
	let account: string;
	let unrestricted = false;
	let local = false;
	if (typeof options === "string" && typeof name === "string" &&
		(operation === GET || typeof value === "string")) {
		service = options;
		account = name;
	} else {
		if (options === null || (typeof options !== "object" && typeof options !== "function")) {
			throw invalidArguments("Expected options to be an object");
		}
		const serviceOption = option(options, "service");
		const nameOption = option(options, "name");
		if (typeof serviceOption !== "string" || typeof nameOption !== "string") {
			throw invalidArguments("Expected service and name to be strings");
		}
		service = serviceOption;
		account = nameOption;
		value = undefined;
		if (operation === SET) {
			value = option(options, "value");
			if (typeof value !== "string") {
				throw invalidArguments(value === undefined || value === null
					? "Expected 'value' to be a string. To delete the secret, call secrets.delete instead."
					: "Expected 'value' to be a string");
			}
			unrestricted = !!option(options, "allowUnrestrictedAccess");
			const persist = option(options, "persist");
			if (persist !== undefined && persist !== "local" && persist !== "enterprise") {
				throw invalidArgValue("The property 'options.persist' must be one of: `local`, `enterprise`");
			}
			local = persist === "local";
		}
	}
	if (service === "" || account === "") {
		throw invalidArguments("Expected service and name to not be empty");
	}
	if (containsNull(service) || containsNull(account) ||
		(typeof value === "string" && containsNull(value))) {
		throw invalidArgValue("Expected service, name, and value to be strings without null bytes");
	}
	return submit(operation, service, account, value, unrestricted, local);
}

type CredentialKey = { service: string; name: string };
type StoreOptions = CredentialKey & {
	value: string;
	allowUnrestrictedAccess?: boolean;
	persist?: "local" | "enterprise";
};

interface Secrets {
	get(options: CredentialKey): Promise<string | null>;
	set(options: StoreOptions): Promise<void>;
	delete(options: CredentialKey): Promise<boolean>;
}

export const secrets: Secrets = {
	get(options: unknown, name: unknown = undefined): Promise<string | null> {
		if (arguments.length === 0) throw invalidArguments("secrets.get requires an options object");
		return request(GET, options, name, undefined);
	},
	set(options: unknown, name?: unknown, value: unknown = undefined): Promise<void> {
		return request(SET, options, name, value);
	},
	delete(options: unknown, name: unknown = undefined, value: unknown = undefined): Promise<boolean> {
		if (arguments.length === 0) throw invalidArguments("secrets.delete requires an options object");
		return request(DELETE, options, name, value);
	},
};
ObjectDefineProperties(secrets, {
	get: { writable: false, configurable: false },
	set: { writable: false, configurable: false },
	delete: { writable: false, configurable: false },
});
