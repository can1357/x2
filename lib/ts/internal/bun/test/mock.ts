// internal:bun/test/mock — Bun's mock functions (`mock`/`jest.fn`/`vi.fn`), `spyOn`, the
// `*AllMocks` functions and `mock.module` (src/jsc/bindings/JSMockFunction.cpp and the module
// mocks of src/jsc/bindings/BunPlugin.cpp).
//
// A mock is a callable object of Bun's internal `Mock` class: `typeof` is "function", its
// prototype is `Mock.prototype` (whose prototype is `Function.prototype`) and its only own
// properties are the ones Bun gives it (`name`, and `length` when copied from an
// implementation). Here a mock is a `Proxy` over a constructible function whose traps forward
// every property operation to a plain object holding those own properties, with
// `Mock.prototype` as its prototype; calls and `new` run Bun's `jsMockFunctionCall`.
//
// `mock.module(specifier, factory)` registers a virtual module under the specifier resolved
// from the caller's file. Module loading consults the registry before resolving: an ES `import`
// through the hook `internal:bun-mock-native` installs in the VM's `import` (setHook), a
// `require` through `internal:cjs` (setModuleMocks). A module already loaded when it is mocked
// is patched in place: its exports (and, through re-exports, the exports they forward to) take
// the factory's values, and a CommonJS entry's `module.exports` becomes the factory's object.

import * as builtins from "py:builtins";
import * as os from "py:os";
import * as sys from "py:sys";
import * as types from "py:types";
import { Module, isBuiltin, setModuleMocks } from "internal:cjs";
import { codedError, determineSpecificType } from "internal:errors";
import { isProxy } from "internal:types";
import { promiseState } from "internal:bun-test-native";
import { reexports, setHook } from "internal:bun-mock-native";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

// ───────────────────────────── implementations ─────────────────────────────

/** `JSMockImplementation::Kind`. */
const CALL = 0;
const RETURN_VALUE = 1;
const RETURN_THIS = 2;
const REJECTED_VALUE = 3;

/**
 * One queued implementation (`JSMockImplementation`): a function to call or the value to
 * return, depending on `kind`. `next` is `undefined` for the one non-once implementation; a
 * once implementation has `1` (nothing follows) or the implementation that runs after it.
 */
interface Impl {
    kind: number;
    value: unknown;
    next: Impl | 1 | undefined;
}

function isOnce(impl: Impl): boolean {
    return impl.next !== undefined;
}

/** The property attributes Bun records and restores (`PropertyAttribute`). */
interface Attributes {
    writable: boolean;
    enumerable: boolean;
    configurable: boolean;
}

/** Attributes `0`: a plain writable, enumerable, configurable property. */
const NO_ATTRIBUTES: Attributes = { writable: true, enumerable: true, configurable: true };

/** The internal state of one mock (`JSMockFunction`). */
interface MockState {
    /** The mock itself (the proxy). */
    fn: Dynamic;
    /** The mock's own properties. */
    props: Dynamic;
    /** `m_originalName`: what `getMockName()` returns. */
    name: string;
    /** The implementation that runs next (or `1` after the last once implementation). */
    implementation: Impl | 1 | undefined;
    /** The non-once implementation; there is only ever one. */
    fallback: Impl | undefined;
    /** The last once implementation. */
    tail: Impl | undefined;
    calls: unknown[][] | undefined;
    contexts: unknown[] | undefined;
    instances: unknown[] | undefined;
    returnValues: MockResult[] | undefined;
    invocationCallOrder: number[] | undefined;
    /** The `.mock` object, created on first read and dropped by `mockClear()`. */
    mockObject: Dynamic;
    /** What `spyOn` replaced, put back by `mockRestore()`. */
    spyTarget: Dynamic;
    spyKey: PropertyKey;
    spyAttributes: Attributes;
    spyOriginal: unknown;
    /** The spied object is a module namespace: restoring overrides the export. */
    spyOnNamespace: boolean;
}

/** One entry of `mock.results`. */
interface MockResult {
    type: "return" | "throw" | "incomplete";
    value: unknown;
}

/** Mock → state. A mock's own keys must be exactly Bun's (no symbol of ours may show in
 * `Reflect.ownKeys(mock)`), so its state cannot be a property of it. */
const mockStates = new WeakMap<object, MockState>();
/** The state of a mock, on the function its proxy wraps (never exposed). */
const kState = Symbol("mock.state");
/** Every mock, for `clearAllMocks`/`resetAllMocks` (Bun's `activeMocks`). Bun holds them
 * weakly; x2 has no weak references to proxies, so these live as long as the process. */
const activeMocks = new Set<MockState>();
/** Every spy, for `restoreAllMocks` (Bun's `activeSpies`). */
const activeSpies = new Set<MockState>();

/** `JSMockModule::s_nextInvocationId`: one counter for every mock. */
let lastInvocationId = 0;

function isObject(value: unknown): value is Dynamic {
    return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** Whether `value` is a module object (an ES module of this runtime). */
function isModuleObject(value: unknown): boolean {
    return isObject(value) && builtins.isinstance(value, types.ModuleType);
}

/** `Bun::throwInvalidThisError(…, "Mock")`. */
function invalidThis(thisValue: unknown): Error {
    if (thisValue === undefined) {
        return codedError("ERR_INVALID_THIS", "Expected this to be instanceof Mock", TypeError);
    }
    return codedError(
        "ERR_INVALID_THIS",
        `Expected this to be instanceof Mock, but received ${determineSpecificType(thisValue)}`,
        TypeError,
    );
}

/** The state of the mock `thisValue` a prototype method was called on. */
function thisMock(thisValue: unknown): MockState {
    const state = isObject(thisValue) ? mockStates.get(thisValue) : undefined;
    if (state === undefined) throw invalidThis(thisValue);
    return state;
}

/** `pushImpl`: replaces the non-once implementation (appended after the once queue). */
function pushImpl(state: MockState, kind: number, value: unknown): void {
    const current = state.fallback;
    if (current !== undefined) {
        current.value = value;
        current.kind = kind;
        return;
    }
    const impl: Impl = { kind, value, next: undefined };
    state.fallback = impl;
    if (state.tail !== undefined) {
        state.tail.next = impl;
    } else {
        state.implementation = impl;
    }
}

/** `pushImplOnce`: queues a once implementation. */
function pushImplOnce(state: MockState, kind: number, value: unknown): void {
    const impl: Impl = { kind, value, next: 1 };
    if (!state.implementation) state.implementation = impl;
    if (state.tail !== undefined) {
        state.tail.next = impl;
    } else {
        state.implementation = impl;
    }
    if (state.fallback !== undefined) impl.next = state.fallback;
    state.tail = impl;
}

function defineValue(target: Dynamic, key: PropertyKey, value: unknown, attributes: Attributes): void {
    Object.defineProperty(target, key, {
        value,
        writable: attributes.writable,
        enumerable: attributes.enumerable,
        configurable: attributes.configurable,
    });
}

/** `setName`: the mock's name and its own `name` property. */
function setName(state: MockState, name: string): void {
    state.name = name;
    defineValue(state.props, "name", name, { writable: false, enumerable: false, configurable: true });
}

/** The name JSC's `JSFunction::name` reads: the declared name, not the `name` property. */
function intrinsicName(fn: Dynamic): string {
    const declared = fn.__name__;
    const property = fn.name;
    if (typeof property === "string") return property;
    return typeof declared === "string" ? declared : "";
}

/** `copyNameAndLength`: a mock takes the name (and a function's `length`) of what it wraps. */
function copyNameAndLength(state: MockState, value: Dynamic): void {
    let name: string;
    const other = mockStates.get(value);
    if (other !== undefined) {
        name = String(value.name);
    } else if (typeof value === "function" && !isProxy(value)) {
        name = intrinsicName(value);
        const length = value.length;
        if (typeof length === "number") {
            defineValue(state.props, "length", length, { writable: false, enumerable: false, configurable: true });
        }
    } else {
        name = "mockConstructor";
    }
    setName(state, name);
}

/** `clear()`: drops the recorded calls; the next `.mock` read is a new object. */
function clearMock(state: MockState): void {
    state.calls = undefined;
    state.instances = undefined;
    state.returnValues = undefined;
    state.contexts = undefined;
    state.invocationCallOrder = undefined;
    state.mockObject = undefined;
}

/** `reset()`: `clear()` and drops every implementation. */
function resetMock(state: MockState): void {
    clearMock(state);
    state.implementation = undefined;
    state.fallback = undefined;
    state.tail = undefined;
}

/** `clearSpy()`: `reset()`, then puts the spied original back on its object. */
function clearSpy(state: MockState): void {
    resetMock(state);
    const target = state.spyTarget;
    const original = state.spyOriginal;
    const key = state.spyKey;
    const attributes = state.spyAttributes;
    const onNamespace = state.spyOnNamespace;
    state.spyTarget = undefined;
    state.spyKey = "";
    state.spyAttributes = NO_ATTRIBUTES;
    state.spyOriginal = undefined;
    state.spyOnNamespace = false;
    if (target === undefined) return;
    if (onNamespace) {
        overrideExportValue(target, key, original);
    } else {
        defineValue(target, key, original, attributes);
    }
}

function getCalls(state: MockState): unknown[][] {
    if (state.calls === undefined) state.calls = [];
    return state.calls;
}

function getContexts(state: MockState): unknown[] {
    if (state.contexts === undefined) state.contexts = [];
    return state.contexts;
}

function getInstances(state: MockState): unknown[] {
    if (state.instances === undefined) state.instances = [];
    return state.instances;
}

function getReturnValues(state: MockState): MockResult[] {
    if (state.returnValues === undefined) state.returnValues = [];
    return state.returnValues;
}

function getInvocationCallOrder(state: MockState): number[] {
    if (state.invocationCallOrder === undefined) state.invocationCallOrder = [];
    return state.invocationCallOrder;
}

/** `jsMockFunctionCall`: records the call and runs the next implementation. A `new` call runs
 * with `new.target` as `this`, as Bun's construct does. */
function callMock(state: MockState, thisValue: unknown, args: unknown[]): unknown {
    getCalls(state).push(args);
    getContexts(state).push(thisValue);
    getInvocationCallOrder(state).push(++lastInvocationId);

    let index = 0;
    const setReturnValue = (result: MockResult): void => {
        const results = state.returnValues;
        if (results !== undefined) {
            results.push(result);
            index = results.length - 1;
        } else {
            state.returnValues = [result];
        }
    };

    const impl = state.implementation;
    if (impl !== undefined && impl !== 1) {
        if (isOnce(impl)) {
            const next = impl.next as Impl | 1;
            state.implementation = next;
            if (next === 1 || !isOnce(next)) state.tail = undefined;
        }
        switch (impl.kind) {
            case CALL: {
                const implementation = impl.value;
                if (typeof implementation !== "function") {
                    throw new TypeError("Expected mock implementation to be callable");
                }
                setReturnValue({ type: "incomplete", value: undefined });
                let returnValue: unknown;
                try {
                    returnValue = Reflect.apply(implementation, thisValue, args);
                } catch (error) {
                    const results = state.returnValues;
                    if (results !== undefined) results[index] = { type: "throw", value: error };
                    throw error;
                }
                const results = state.returnValues;
                if (results !== undefined) results[index] = { type: "return", value: returnValue };
                return returnValue;
            }
            case RETURN_VALUE:
                setReturnValue({ type: "return", value: impl.value });
                return impl.value;
            case RETURN_THIS:
                setReturnValue({ type: "return", value: thisValue });
                return thisValue;
            default: {
                const rejected = Promise.reject(impl.value);
                setReturnValue({ type: "return", value: rejected });
                return rejected;
            }
        }
    }
    setReturnValue({ type: "return", value: undefined });
    return undefined;
}

// ───────────────────────────── Mock.prototype ─────────────────────────────

/** The prototype of every `.mock` object: its `lastCall` getter. */
const mockObjectPrototype: Dynamic = {};
Object.defineProperty(mockObjectPrototype, "lastCall", {
    get: function lastCall(this: unknown): unknown {
        const self: Dynamic = this;
        if (!isObject(self)) return undefined;
        const calls = self.calls;
        if (Array.isArray(calls) && calls.length > 0) return calls[calls.length - 1];
        return undefined;
    },
    set: undefined,
    enumerable: true,
    configurable: false,
});

/** The `.mock` object of `state`, created on first read. */
function mockObjectOf(state: MockState): Dynamic {
    if (state.mockObject !== undefined) return state.mockObject;
    const object = Object.create(mockObjectPrototype);
    const field = (key: string, value: unknown): void => {
        Object.defineProperty(object, key, { value, writable: false, enumerable: true, configurable: false });
    };
    field("calls", getCalls(state));
    field("contexts", getContexts(state));
    field("instances", getInstances(state));
    field("results", getReturnValues(state));
    field("invocationCallOrder", getInvocationCallOrder(state));
    state.mockObject = object;
    return object;
}

/** `Mock.prototype`. */
const mockPrototype: Dynamic = Object.create(Function.prototype);

function prototypeGetter(name: string, read: (state: MockState) => unknown): void {
    Object.defineProperty(mockPrototype, name, {
        get(this: unknown): unknown {
            const state = isObject(this) ? mockStates.get(this) : undefined;
            if (state === undefined) {
                throw new TypeError(`The Mock.${name} getter can only be used on instances of Mock`);
            }
            return read(state);
        },
        set: undefined,
        enumerable: true,
        configurable: false,
    });
}

function prototypeMethod(fn: (this: unknown, ...args: Dynamic[]) => unknown): void {
    Object.defineProperty(mockPrototype, fn.name, {
        value: fn,
        writable: false,
        enumerable: true,
        configurable: false,
    });
}

prototypeGetter("mock", mockObjectOf);
prototypeGetter("_protoImpl", (state) => {
    const impl = state.implementation;
    if (impl !== undefined && impl !== 1 && impl.kind === CALL && impl.value !== undefined) return impl.value;
    return undefined;
});
prototypeMethod(function getMockImplementation(this: unknown): unknown {
    const impl = thisMock(this).implementation;
    if (impl !== undefined && impl !== 1 && impl.kind === CALL) return impl.value;
    return undefined;
});
prototypeMethod(function getMockName(this: unknown): unknown {
    return thisMock(this).name;
});
prototypeMethod(function mockClear(this: unknown): unknown {
    clearMock(thisMock(this));
    return this;
});
prototypeMethod(function mockReset(this: unknown): unknown {
    resetMock(thisMock(this));
    return this;
});
const mockRestore = function mockRestore(this: unknown): unknown {
    clearSpy(thisMock(this));
    return this;
};
prototypeMethod(mockRestore);
prototypeMethod(function mockImplementation(this: unknown, implementation: unknown): unknown {
    const state = thisMock(this);
    // A truthy non-function fails when the mock is called; a falsy value returns undefined.
    if (implementation) {
        pushImpl(state, CALL, implementation);
    } else {
        pushImpl(state, RETURN_VALUE, undefined);
    }
    return this;
});
prototypeMethod(function mockImplementationOnce(this: unknown, implementation: unknown): unknown {
    const state = thisMock(this);
    if (implementation) {
        pushImplOnce(state, CALL, implementation);
    } else {
        pushImplOnce(state, RETURN_VALUE, undefined);
    }
    return this;
});
prototypeMethod(function withImplementation(this: unknown, implementation: unknown, ...rest: unknown[]): unknown {
    const state = thisMock(this);
    const callback = rest[0];
    if (typeof callback !== "function") throw new TypeError("Expected mock implementation to be callable");
    const lastImpl = state.implementation;
    const lastTail = state.tail;
    const lastFallback = state.fallback;
    state.implementation = { kind: CALL, value: implementation, next: undefined };
    state.fallback = undefined;
    state.tail = undefined;
    const restore = (): void => {
        state.implementation = lastImpl;
        state.tail = lastTail;
        state.fallback = lastFallback;
    };
    const result = Reflect.apply(callback, undefined, []);
    if (result instanceof Promise) {
        Promise.prototype.then.call(result, restore, restore);
        return result;
    }
    restore();
    return undefined;
});
prototypeMethod(function mockName(this: unknown, name: unknown): unknown {
    const state = thisMock(this);
    if (name) setName(state, String(name));
    return this;
});
prototypeMethod(function mockReturnThis(this: unknown, _unused?: unknown): unknown {
    pushImpl(thisMock(this), RETURN_THIS, undefined);
    return this;
});
prototypeMethod(function mockReturnValue(this: unknown, value: unknown): unknown {
    pushImpl(thisMock(this), RETURN_VALUE, value);
    return this;
});
prototypeMethod(function mockReturnValueOnce(this: unknown, value: unknown): unknown {
    pushImplOnce(thisMock(this), RETURN_VALUE, value);
    return this;
});
prototypeMethod(function mockResolvedValue(this: unknown, value: unknown): unknown {
    const state = thisMock(this);
    pushImpl(state, RETURN_VALUE, Promise.resolve(value));
    return this;
});
prototypeMethod(function mockResolvedValueOnce(this: unknown, value: unknown): unknown {
    const state = thisMock(this);
    pushImplOnce(state, RETURN_VALUE, Promise.resolve(value));
    return this;
});
prototypeMethod(function mockRejectedValue(this: unknown, value: unknown): unknown {
    pushImpl(thisMock(this), REJECTED_VALUE, value);
    return this;
});
prototypeMethod(function mockRejectedValueOnce(this: unknown, value: unknown): unknown {
    pushImplOnce(thisMock(this), REJECTED_VALUE, value);
    return this;
});
Object.defineProperty(mockPrototype, Symbol.toStringTag, {
    value: "Mock",
    writable: false,
    enumerable: false,
    configurable: true,
});
mockPrototype._isMockFunction = true;
// `using spy = spyOn(…)` restores the spy when the scope ends.
Object.defineProperty(mockPrototype, Symbol.dispose, {
    value: mockRestore,
    writable: true,
    enumerable: false,
    configurable: true,
});

// ───────────────────────────── the callable façade ─────────────────────────────

/**
 * Traps that make a proxy over a function behave as the object `props` (its own properties
 * and prototype) while calls go to the function. `props` is found through `propsOf`.
 */
function facadeHandler(propsOf: (target: object) => Dynamic): ProxyHandler<Dynamic> {
    return {
        get: (target, key, receiver) => Reflect.get(propsOf(target), key, receiver),
        set: (target, key, value, receiver) => {
            const props = propsOf(target);
            return Reflect.set(props, key, value, isProxy(receiver) ? props : receiver);
        },
        has: (target, key) => Reflect.has(propsOf(target), key),
        ownKeys: (target) => Reflect.ownKeys(propsOf(target)),
        getOwnPropertyDescriptor: (target, key) => Reflect.getOwnPropertyDescriptor(propsOf(target), key),
        defineProperty: (target, key, descriptor) => Reflect.defineProperty(propsOf(target), key, descriptor),
        deleteProperty: (target, key) => Reflect.deleteProperty(propsOf(target), key),
        getPrototypeOf: (target) => Reflect.getPrototypeOf(propsOf(target)),
        setPrototypeOf: (target, prototype) => Reflect.setPrototypeOf(propsOf(target), prototype),
        isExtensible: (target) => Reflect.isExtensible(propsOf(target)),
        preventExtensions: (target) => Reflect.preventExtensions(propsOf(target)),
    };
}

const mockHandler: ProxyHandler<Dynamic> = {
    ...facadeHandler((target) => target[kState].props),
    apply: (target, thisArg, args) => callMock(target[kState], thisArg, args),
    // Bun runs the implementation with `new.target` as `this` and returns what it returns; a
    // construct result must be an object here, so a non-object result gives that `this`.
    construct: (target, args, newTarget) => {
        const result = callMock(target[kState], newTarget, args);
        return isObject(result) ? result : newTarget;
    },
};

/** `JSMockFunction::create`: a mock with no implementation and no own properties. */
function createMock(): MockState {
    const target: Dynamic = function () {};
    const state: MockState = {
        fn: undefined,
        props: Object.create(mockPrototype),
        name: "mockedFunction",
        implementation: undefined,
        fallback: undefined,
        tail: undefined,
        calls: undefined,
        contexts: undefined,
        instances: undefined,
        returnValues: undefined,
        invocationCallOrder: undefined,
        mockObject: undefined,
        spyTarget: undefined,
        spyKey: "",
        spyAttributes: NO_ATTRIBUTES,
        spyOriginal: undefined,
        spyOnNamespace: false,
    };
    const fn = new Proxy(target, mockHandler);
    state.fn = fn;
    target[kState] = state;
    mockStates.set(fn, state);
    return state;
}

/** Whether `value` is a mock function (`mock()`, `jest.fn()`, `spyOn()`). */
export function isMockFunction(value: unknown): boolean {
    return isObject(value) && mockStates.has(value);
}

/** The live `mock.calls` array of the mock `value` (Bun's `JSMockFunction__getCalls`), or
 * `undefined` when `value` is not a mock. */
export function getMockCalls(value: unknown): unknown[][] | undefined {
    const state = isObject(value) ? mockStates.get(value) : undefined;
    return state === undefined ? undefined : getCalls(state);
}

/** The live `mock.results` array of the mock `value` (Bun's `JSMockFunction__getReturns`),
 * or `undefined` when `value` is not a mock. */
export function getMockResults(value: unknown): MockResult[] | undefined {
    const state = isObject(value) ? mockStates.get(value) : undefined;
    return state === undefined ? undefined : getReturnValues(state);
}

// ───────────────────────────── jest.fn, spyOn, *AllMocks ─────────────────────────────

/** `JSMock__jsMockFn`: `mock(implementation?)`. A function becomes the implementation (and
 * lends its name and length); any other value is returned by every call. */
function mockFn(implementation?: unknown): Dynamic {
    const state = createMock();
    if (arguments.length > 0) {
        if (typeof implementation === "function") {
            copyNameAndLength(state, implementation);
            pushImpl(state, CALL, implementation);
        } else {
            pushImpl(state, RETURN_VALUE, implementation);
            setName(state, "mockConstructor");
        }
    } else {
        setName(state, "mockConstructor");
    }
    activeMocks.add(state);
    return state.fn;
}

/** The descriptor `spyOn` finds for `key`: own or inherited (`getPropertySlot`). */
function findProperty(object: Dynamic, key: PropertyKey): PropertyDescriptor | undefined {
    for (let current = object; isObject(current); current = Reflect.getPrototypeOf(current)) {
        if (isProxy(current)) {
            return Reflect.has(current, key) ? { value: current[key], ...NO_ATTRIBUTES } : undefined;
        }
        const descriptor = Reflect.getOwnPropertyDescriptor(current, key);
        if (descriptor !== undefined) return descriptor;
    }
    return undefined;
}

/** Whether `object` is a function JSC would serve `prototype` of from storage (a `JSFunction`):
 * any function but a runtime-native one. */
function isScriptFunction(object: Dynamic): boolean {
    if (typeof object !== "function" || isMockFunction(object)) return false;
    return !/\{\s*\[native code\]\s*\}\s*$/.test(Function.prototype.toString.call(object));
}

/**
 * `spyOn(object, key)`: replaces `object[key]` with a mock that runs the original. A method
 * (own or inherited) becomes an own data property holding the mock; any other value (or a
 * missing one) becomes an accessor whose getter and setter are the mock, returning the
 * original value. A property that already holds a mock returns that mock.
 */
export function spyOn(object: Dynamic, propertyKey: unknown): Dynamic {
    if (arguments.length < 2 || !isObject(object)) {
        throw new Error("spyOn(target, prop) expects a target object and a property key");
    }
    const key: PropertyKey = typeof propertyKey === "symbol" ? propertyKey : String(propertyKey);
    const found = findProperty(object, key);
    if (found !== undefined && !("value" in found)) {
        throw new Error("spyOn(target, prop) does not support accessor properties yet");
    }
    const hasValue = found !== undefined;
    let value: unknown;
    if (hasValue) {
        value = isModuleObject(object) || virtualNamespaces.has(object) ? object[key] : found.value;
        if (isMockFunction(value)) return value;
    }
    const onNamespace = isModuleObject(object) || virtualNamespaces.has(object);
    const attributes: Attributes = hasValue
        ? { writable: !!found.writable, enumerable: !!found.enumerable, configurable: !!found.configurable }
        : NO_ATTRIBUTES;
    const state = createMock();
    state.spyTarget = object;
    state.spyKey = key;
    state.spyAttributes = attributes;
    if (hasValue && typeof value === "function") {
        copyNameAndLength(state, value);
        if (onNamespace) {
            overrideExportValue(object, key, state.fn);
            state.spyOnNamespace = true;
        } else {
            defineValue(object, key, state.fn, attributes);
        }
        pushImpl(state, CALL, value);
    } else {
        if (key === "prototype" && isScriptFunction(object)) {
            throw new Error("Cannot spy on the `prototype` property because it is not a function");
        }
        if (onNamespace) {
            overrideExportValue(object, key, state.fn);
            state.spyOnNamespace = true;
        } else {
            Object.defineProperty(object, key, {
                get: state.fn,
                set: state.fn,
                enumerable: attributes.enumerable,
                configurable: attributes.configurable,
            });
        }
        pushImpl(state, RETURN_VALUE, value);
    }
    state.spyOriginal = value;
    activeSpies.add(state);
    activeMocks.add(state);
    return state.fn;
}

/** `restoreAllMocks()` (`mock.restore()`): `mockRestore()` on every spy. */
export function restoreAllMocks(_a?: unknown, _b?: unknown): void {
    for (const state of [...activeSpies]) clearSpy(state);
    activeSpies.clear();
}

/** `clearAllMocks()`: `mockClear()` on every mock. */
export function clearAllMocks(_a?: unknown, _b?: unknown): void {
    for (const state of activeMocks) clearMock(state);
}

/** `resetAllMocks()`: `mockReset()` on every mock, without restoring spies. */
export function resetAllMocks(_a?: unknown, _b?: unknown): void {
    for (const state of activeMocks) resetMock(state);
}

// ───────────────────────────── mock.module ─────────────────────────────

/** A registered module mock (`JSModuleMock`). */
interface ModuleMock {
    /** The factory until it ran, then its result (`callbackFunctionOrCachedResult`). */
    factoryOrResult: Dynamic;
    called: boolean;
    /** The registry key. */
    key: string;
    /** The factory's promise is pending and patches the already-loaded module when it settles. */
    pendingPatch: boolean;
    /** An `import` waiting for the factory's promise: the namespace it fills. */
    loading: { namespace: Dynamic; evaluation: Promise<unknown> } | undefined;
}

/** The registry (Bun's `onLoadPlugins.virtualModules`), by resolved specifier. */
const moduleMocks = new Map<string, ModuleMock>();
/** Namespaces of virtual modules loaded so far, by key (their entries in the module registry). */
const loadedVirtual = new Map<string, Dynamic>();
/** Every namespace object of a virtual module (non-extensible, and its own keys are exactly its
 * exports, so it cannot carry a tag). */
const virtualNamespaces = new WeakSet<object>();
/** `mustDoExpensiveRelativeLookup`: a mock was registered under a path joined from a relative
 * specifier that did not resolve, so relative imports are joined before the lookup. */
let relativeLookup = false;
/** Whether the import and require hooks are installed. */
let hooked = false;

const FACTORY_RESULT_ERROR = "mock(module, fn) requires a function that returns an object";

/** `JSModuleMock::executeOnce`: runs the factory the first time; later calls return what it
 * left (its result, or the factory itself when it threw or returned a non-object). */
function executeOnce(mock: ModuleMock): Dynamic {
    if (mock.called) return mock.factoryOrResult;
    mock.called = true;
    const result = Reflect.apply(mock.factoryOrResult, undefined, []);
    if (!isObject(result)) throw new TypeError(FACTORY_RESULT_ERROR);
    mock.factoryOrResult = result;
    return result;
}

/** Python module attributes that are not exports. */
function isDunder(name: string): boolean {
    return name.length > 4 && name.startsWith("__") && name.endsWith("__");
}

/** The names an object exports when it stands for a module: its own enumerable string keys
 * (a module object's exports). */
function exportNames(exports: Dynamic): string[] {
    const names = Object.keys(exports);
    return isModuleObject(exports) ? names.filter((name) => !isDunder(name)) : names;
}

/** Whether the module namespace `namespace` exports `name`. */
function exportsName(namespace: Dynamic, name: PropertyKey): boolean {
    if (typeof name !== "string") return false;
    if (isModuleObject(namespace)) return !isDunder(name) && Object.hasOwn(namespace, name);
    return Object.hasOwn(namespace, name);
}

/** A namespace object for a virtual module, filled by `fillNamespace`. */
function newNamespace(): Dynamic {
    const namespace = Object.create(null);
    Object.defineProperty(namespace, Symbol.toStringTag, {
        value: "Module",
        writable: false,
        enumerable: false,
        configurable: false,
    });
    virtualNamespaces.add(namespace);
    return namespace;
}

/** Fills `namespace` with the exports of `exports` (each read once, in order), sorted by name
 * as a module namespace lists them. */
function fillNamespace(namespace: Dynamic, exports: Dynamic): void {
    const names = exportNames(exports);
    const values = names.map((name) => exports[name]);
    const order = names.map((_, index) => index).sort((a, b) => (names[a] < names[b] ? -1 : names[a] > names[b] ? 1 : 0));
    for (const index of order) {
        Object.defineProperty(namespace, names[index], {
            value: values[index],
            writable: true,
            enumerable: true,
            configurable: false,
        });
    }
    Object.preventExtensions(namespace);
}

/** A path as a `file:` URL. */
function fileURL(path: string): URL {
    return new URL(`file://${path.split("/").map(encodeURIComponent).join("/")}`);
}

/** WebKit's `URL::fileSystemPath`: the decoded path of a `file:` URL, `undefined` when a
 * percent escape does not decode to UTF-8. */
function fileSystemPath(url: URL): string | undefined {
    try {
        return decodeURIComponent(url.pathname);
    } catch {
        return undefined;
    }
}

/** `relativeSpecifierToFileSystemPath`: `specifier` joined to the file URL `base`; a `%`
 * that is not a UTF-8 escape is taken literally. */
function relativeToPath(base: URL, specifier: string): string {
    return (
        fileSystemPath(new URL(specifier, base)) ??
        (fileSystemPath(new URL(specifier.replaceAll("%", "%25"), base)) as string)
    );
}

/** The suffixes the runtime's `import` tries for a relative specifier (js_import). */
const RELATIVE_CANDIDATES = [".ts", ".mts", ".js", ".mjs", ".py", "/index.ts", "/index.js", "/__init__.py", "/index.mjs"];
const TS_EXTENSIONS: Record<string, string> = { ".js": ".ts", ".mjs": ".mts", ".cjs": ".cts" };

/** The file a relative `import` of `specifier` from `from` loads, as the runtime's `import`
 * finds it, else as `require` does. */
function resolveRelative(specifier: string, from: string | undefined): string | undefined {
    const base = from === undefined ? "." : os.path.dirname(from);
    const joined: string = os.path.join(base, specifier);
    const candidates = [joined];
    const extension: string = os.path.splitext(joined)[1];
    const swapped = TS_EXTENSIONS[extension];
    if (swapped !== undefined) candidates.push(joined.slice(0, joined.length - extension.length) + swapped);
    for (const suffix of RELATIVE_CANDIDATES) candidates.push(joined + suffix);
    for (const candidate of candidates) {
        if (os.path.isfile(candidate)) return os.path.realpath(candidate);
    }
    return resolveRequire(specifier, from);
}

/** Set while this module resolves a request through `require`'s resolver, which must not
 * consult the mocks again. */
let resolving = false;

/** What `require.resolve(specifier)` from the file `from` gives, or `undefined`. */
function resolveRequire(specifier: string, from: string | undefined): string | undefined {
    const outer = resolving;
    resolving = true;
    try {
        const parent = new Module(from ?? os.path.join(os.getcwd(), "[eval]"), null);
        parent.filename = parent.id;
        parent.paths = (Module as Dynamic)._nodeModulePaths(os.path.dirname(parent.id));
        return (Module as Dynamic)._resolveFilename(specifier, parent);
    } catch {
        return undefined;
    } finally {
        resolving = outer;
    }
}

/** Bun's own `bun:` modules. */
const BUN_MODULES: Record<string, true> = {
    "bun:test": true,
    "bun:jsc": true,
    "bun:ffi": true,
    "bun:sqlite": true,
    "bun:wrap": true,
};

/** `Bun__resolveSyncWithSourceIfExists`: what `specifier` resolves to from the file `from`
 * (`node:<id>` for a built-in module), or `undefined` when it does not resolve. */
function resolveIfExists(specifier: string, from: string | undefined): string | undefined {
    // The runtime's own modules: library modules and Python modules.
    if (specifier.startsWith("internal:") || specifier.startsWith("py:")) return undefined;
    if (specifier.startsWith("bun:")) return Object.hasOwn(BUN_MODULES, specifier) ? specifier : undefined;
    if (isBuiltin(specifier)) return specifier.startsWith("node:") ? specifier : `node:${specifier}`;
    if (specifier.startsWith("node:")) return undefined;
    if (specifier.startsWith("./") || specifier.startsWith("../") || specifier.startsWith("/")) {
        return resolveRelative(specifier, from);
    }
    return resolveRequire(specifier, from);
}

/** The file this module runs from, as stack frames name it. */
let ownFile: string | undefined;

/** The file of a stack frame line (`    at name (file:line:column)` or `    at file:line:column`). */
function frameFile(line: string): string | undefined {
    const match = /\((.*):\d+:\d+\)$/.exec(line) ?? /^\s*at (.*):\d+:\d+$/.exec(line);
    return match === null ? undefined : match[1];
}

/** The file of the innermost frame outside this module (`callerSourceOrigin`), if it is a
 * file. */
function callerFile(): string | undefined {
    const stack = String(new Error().stack ?? "");
    const files: (string | undefined)[] = stack
        .split("\n")
        .filter((line) => /^\s*at /.test(line))
        .map(frameFile);
    if (ownFile === undefined) ownFile = files[0];
    for (const file of files) {
        if (file !== undefined && file !== ownFile) return file.startsWith("/") ? file : undefined;
    }
    return undefined;
}

/** `resolveVirtualModule`: the registry key a load of `specifier` from `from` hits without
 * resolving, if any. */
function virtualKey(specifier: string, from: string | undefined): string | undefined {
    let key = specifier;
    if (relativeLookup && (specifier.startsWith("./") || specifier.startsWith("..")) && from !== undefined) {
        key = relativeToPath(fileURL(from), specifier);
    }
    return moduleMocks.has(key) ? key : undefined;
}

/** The registry key a load of `specifier` from the file `from` hits: before resolution, else
 * the resolved specifier. */
function mockedKey(specifier: string, from: string | undefined): string | undefined {
    if (moduleMocks.size === 0) return undefined;
    const key = virtualKey(specifier, from);
    if (key !== undefined) return key;
    const resolved = resolveIfExists(specifier, from);
    return resolved !== undefined && moduleMocks.has(resolved) ? resolved : undefined;
}

/** The module registry's entry for `key`: a loaded virtual module, else the ES module the
 * runtime loaded from that file. */
function loadedNamespace(key: string): Dynamic {
    const virtual = loadedVirtual.get(key);
    if (virtual !== undefined) return virtual;
    if (!key.startsWith("/")) return undefined;
    const module = (sys.modules as Dynamic)[key];
    return isModuleObject(module) ? module : undefined;
}

/** The `require` cache entry of `key`, if any. */
function loadedCommonJS(key: string): Dynamic {
    return (Module as Dynamic)._cache[key];
}

/** `runVirtualModule`: evaluates the mock `key` as a module. The namespace, and while the
 * factory's promise is not fulfilled, the evaluation that fills it. */
function loadVirtual(mock: ModuleMock): [Dynamic, Promise<unknown> | undefined] {
    if (mock.loading !== undefined) return [mock.loading.namespace, mock.loading.evaluation];
    let result = executeOnce(mock);
    if (result instanceof Promise) {
        const [status, value] = promiseState(result);
        if (status === 1) {
            result = value;
        } else {
            const namespace = newNamespace();
            const evaluation = result.then(
                (exports: unknown) => {
                    mock.loading = undefined;
                    if (!isObject(exports)) throw new TypeError(FACTORY_RESULT_ERROR);
                    fillNamespace(namespace, exports);
                    loadedVirtual.set(mock.key, namespace);
                },
                (reason: unknown) => {
                    mock.loading = undefined;
                    throw reason;
                },
            );
            mock.loading = { namespace, evaluation };
            return [namespace, evaluation];
        }
    }
    if (!isObject(result)) throw new TypeError("virtual module expects an object returned");
    const namespace = newNamespace();
    fillNamespace(namespace, result);
    loadedVirtual.set(mock.key, namespace);
    return [namespace, undefined];
}

/** The VM's `import` hook: `undefined` when `specifier` (imported from `from`) is not mocked,
 * else the module and the evaluation the import waits for. */
function importHook(specifier: string, from: string): [Dynamic, Promise<unknown> | undefined] | undefined {
    const key = mockedKey(specifier, from || undefined);
    if (key === undefined) return undefined;
    const loaded = loadedNamespace(key);
    if (loaded !== undefined) return [loaded, undefined];
    return loadVirtual(moduleMocks.get(key) as ModuleMock);
}

/** The `require` hook: the exports `require(request)` from the file `from` gets when the
 * request is mocked. */
function requireHook(request: string, from: string | undefined): Dynamic {
    if (resolving) return undefined;
    const key = mockedKey(request, from);
    if (key === undefined) return undefined;
    const cached = loadedCommonJS(key);
    if (cached !== undefined) return cached.exports;
    const loaded = loadedNamespace(key);
    if (loaded !== undefined) return loaded;
    const [namespace, evaluation] = loadVirtual(moduleMocks.get(key) as ModuleMock);
    if (evaluation !== undefined) {
        throw new TypeError(`require() async module "${key}" is unsupported. use "await import()" instead.`);
    }
    return namespace;
}

/** The `require.resolve` hook: the registry key of a mocked request. */
function resolveHook(request: string, from: string | undefined): string | undefined {
    return resolving ? undefined : mockedKey(request, from);
}

// Re-exports: an override of an export that a module forwards from another module changes the
// binding in the module that declares it, and every module forwarding it sees the new value.

/** `[exported, specifier, imported]` of each re-export of a source file (`imported` `*` for
 * `export * from`), by file. */
const linkCache = new Map<string, [string, string, string][]>();

function linksOf(module: Dynamic): [string, string, string][] {
    const file = module.__file__;
    if (typeof file !== "string" || !file.startsWith("/")) return [];
    let links = linkCache.get(file);
    if (links === undefined) {
        try {
            links = reexports(file) as [string, string, string][];
        } catch {
            links = [];
        }
        linkCache.set(file, links);
    }
    return links;
}

/** The loaded ES module the specifier of a re-export in `module` names. */
function linkedModule(module: Dynamic, specifier: string): Dynamic {
    const file = module.__file__ as string;
    const key = mockedKey(specifier, file) ?? resolveIfExists(specifier, file);
    return key === undefined ? undefined : loadedNamespace(key);
}

/** The module and export name that `name` of `namespace` is bound to: through named
 * re-exports and `export *`, the module declaring it. */
function bindingOf(namespace: Dynamic, name: string, depth = 0): [Dynamic, string] {
    if (depth > 64 || !isModuleObject(namespace)) return [namespace, name];
    const links = linksOf(namespace);
    for (const [exported, specifier, imported] of links) {
        if (exported !== name || imported === "*") continue;
        const target = linkedModule(namespace, specifier);
        return target !== undefined && exportsName(target, imported) ? bindingOf(target, imported, depth + 1) : [namespace, name];
    }
    if (name !== "default") {
        for (const [, specifier, imported] of links) {
            if (imported !== "*") continue;
            const target = linkedModule(namespace, specifier);
            // A local export of the same name shadows the star export.
            if (target !== undefined && exportsName(target, name) && target[name] === namespace[name]) {
                return bindingOf(target, name, depth + 1);
            }
        }
    }
    return [namespace, name];
}

/** The loaded ES modules of source files. */
function loadedModules(): Dynamic[] {
    const modules: Dynamic[] = [];
    const registry = sys.modules as Dynamic;
    for (const key of Object.keys(registry)) {
        const module = registry[key];
        if (key.startsWith("/") && isModuleObject(module)) modules.push(module);
    }
    return modules;
}

/** `JSModuleNamespaceObject::overrideExportValue`: sets export `name` of `namespace`, where it
 * is declared, and in every module re-exporting it. A name the namespace does not export is
 * ignored. */
function overrideExportValue(namespace: Dynamic, name: PropertyKey, value: unknown): void {
    if (!exportsName(namespace, name)) return;
    const [origin, originName] = bindingOf(namespace, name as string);
    const previous = origin[originName];
    origin[originName] = value;
    if (!isModuleObject(origin)) return;
    // Every (module, name) bound to the origin: named re-exports, and `export *` copies.
    const bound: [Dynamic, string][] = [[origin, originName]];
    const isBound = (module: Dynamic, exported: string): boolean =>
        bound.some(([m, n]) => m === module && n === exported);
    const modules = loadedModules();
    let changed = true;
    while (changed) {
        changed = false;
        for (const module of modules) {
            for (const [exported, specifier, imported] of linksOf(module)) {
                const target = linkedModule(module, specifier);
                if (target === undefined) continue;
                if (imported === "*") {
                    for (const [boundModule, boundName] of bound) {
                        if (boundModule !== target || boundName === "default" || isBound(module, boundName)) continue;
                        if (exportsName(module, boundName) && module[boundName] === previous) {
                            bound.push([module, boundName]);
                            changed = true;
                        }
                    }
                } else if (isBound(target, imported) && !isBound(module, exported) && exportsName(module, exported)) {
                    bound.push([module, exported]);
                    changed = true;
                }
            }
        }
    }
    for (const [module, exported] of bound) module[exported] = value;
}

interface LoadedModule {
    namespace: Dynamic;
    commonJS: Dynamic;
}

/** `findLoadedModule`: the module registry's and the `require` cache's entries for `key`. */
function findLoadedModule(key: string): LoadedModule {
    return { namespace: loadedNamespace(key), commonJS: loadedCommonJS(key) };
}

/** `overrideLoadedModuleExports`: patches the loaded module with the factory's exports, every
 * export read before any is overridden. */
function overrideLoadedModuleExports(loaded: LoadedModule, exports: Dynamic): void {
    if (loaded.namespace !== undefined) {
        const names = exportNames(exports);
        const values = names.map((name) => exports[name]);
        for (let index = 0; index < names.length; index++) {
            overrideExportValue(loaded.namespace, names[index], values[index]);
        }
    }
    if (loaded.commonJS !== undefined) {
        loaded.commonJS.exports = exports;
        loaded.commonJS.loaded = true;
    }
}

/** `isRegisteredModuleMock`. */
function isRegistered(mock: ModuleMock): boolean {
    return moduleMocks.get(mock.key) === mock;
}

/** Installs the `import` and `require` hooks on first use. */
function installHooks(): void {
    if (hooked) return;
    hooked = true;
    setHook(importHook);
    setModuleMocks({ load: requireHook, resolve: resolveHook });
}

/**
 * `mock.module(specifier, factory)` (`JSMock__jsModuleMock`): from now on, loading
 * `specifier` (resolved from the caller's file) gives the object `factory` returns. A module
 * already loaded is patched in place right away. When the factory returns a promise that is
 * still pending, the patch happens when it settles and the returned promise reports it.
 */
function module(specifier: unknown, factory: unknown): Promise<void> | undefined {
    if (arguments.length < 1) throw new TypeError("mock(module, fn) requires a module and function");
    if (typeof specifier !== "string") throw new TypeError("mock(module, fn) requires a module name string");
    if (specifier === "") throw new TypeError("mock(module, fn) requires a module and function");
    if (typeof factory !== "function") throw new TypeError("mock(module, fn) requires a function");

    let key = specifier;
    const caller = callerFile();
    if (caller !== undefined) {
        const url = fileURL(caller);
        if (specifier.startsWith("file:")) {
            const path = fileSystemPath(new URL(specifier, url));
            if (path === undefined) throw new TypeError('Invalid "file:" URL');
            key = path;
            relativeLookup = true;
        } else {
            const resolved = resolveIfExists(specifier, caller);
            if (resolved !== undefined && resolved.length > 0) {
                key = resolved;
            } else if (specifier.startsWith("./") || specifier.startsWith("..")) {
                relativeLookup = true;
                key = relativeToPath(url, specifier);
            }
        }
    }

    const mock: ModuleMock = { factoryOrResult: factory, called: false, key, pendingPatch: false, loading: undefined };
    const loaded = findLoadedModule(key);
    let pendingFactory: Promise<unknown> | undefined;
    if (loaded.namespace !== undefined || loaded.commonJS !== undefined) {
        let exports = executeOnce(mock);
        if (exports instanceof Promise) {
            const [status, value] = promiseState(exports);
            if (status === 2) throw value;
            if (status === 1) {
                exports = value;
            } else {
                pendingFactory = exports;
            }
        }
        // The factory may have require()d the module itself: `() => ({ ...require("./m"), extra })`.
        loaded.commonJS = loadedCommonJS(key);
        if (pendingFactory === undefined) {
            if (!isObject(exports)) throw new TypeError(FACTORY_RESULT_ERROR);
            overrideLoadedModuleExports(loaded, exports);
        }
    }

    installHooks();
    moduleMocks.set(key, mock);
    if (pendingFactory === undefined) return undefined;

    mock.pendingPatch = true;
    return pendingFactory.then(
        (exports: unknown) => {
            mock.pendingPatch = false;
            if (!isRegistered(mock)) return undefined;
            try {
                if (!isObject(exports)) throw new TypeError(FACTORY_RESULT_ERROR);
                overrideLoadedModuleExports(findLoadedModule(key), exports);
            } catch (error) {
                if (isRegistered(mock)) moduleMocks.delete(key);
                throw error;
            }
            return undefined;
        },
        (reason: unknown) => {
            mock.pendingPatch = false;
            if (!isRegistered(mock)) return undefined;
            moduleMocks.delete(key);
            throw reason;
        },
    );
}

/** `mock.module` (also `jest.mock` and `vi.mock`). */
export const moduleMock = module;

/** Whether a `mock.module()` patch waits for its factory's promise (`JSMock__hasPendingModulePatches`):
 * the runner starts a file's tests once none does. */
export function hasPendingModulePatches(): boolean {
    for (const mock of moduleMocks.values()) {
        if (mock.pendingPatch) return true;
    }
    return false;
}

/** Called by the runner after each file: a patch still pending does not hold up the next file
 * (`JSMock__forgetPendingModulePatches`). Mocks and spies themselves persist across files, as in Bun. */
export function endFile(): void {
    for (const mock of moduleMocks.values()) mock.pendingPatch = false;
}

/** Drops every module mock (`Bun.plugin.clearAll()` clears them with the other plugins).
 * Modules already loaded keep what they were patched with. */
export function clearModuleMocks(): void {
    moduleMocks.clear();
    relativeLookup = false;
}

// ───────────────────────────── mock ─────────────────────────────

/** `mock`'s own properties: `length`, `name`, then `module`, `restore`, `clearAllMocks`. */
const mockProps: Dynamic = Object.create(Function.prototype);
defineValue(mockProps, "length", 1, { writable: false, enumerable: false, configurable: true });
defineValue(mockProps, "name", "fn", { writable: false, enumerable: false, configurable: true });
mockProps.module = module;
mockProps.restore = restoreAllMocks;
mockProps.clearAllMocks = clearAllMocks;

const mockTarget = (..._args: unknown[]): unknown => undefined;

/**
 * `mock(implementation?)` — also `jest.fn` and `vi.fn`: a new mock function. Own properties
 * `module` (`mock.module`), `restore` (`restoreAllMocks`) and `clearAllMocks`.
 */
export const mock: Dynamic = new Proxy(mockTarget, {
    ...facadeHandler(() => mockProps),
    apply: (_target, thisArg, args) => Reflect.apply(mockFn, thisArg, args),
});

/** `jest.fn`/`vi.fn`: the same function as `mock`. */
export const fn = mock;
