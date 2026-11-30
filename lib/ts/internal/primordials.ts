// internal:primordials — the realm's own intrinsics, captured when the runtime installs,
// before any program code runs (Node's `primordials`). Library modules that load on first use
// may first run after a program replaced `Object.defineProperty`, `Symbol.for` or a prototype
// method; what they call while they load, and the helpers they share, take these instead of
// the globals. Prototype methods are uncurried: `StringPrototypeStartsWith(text, prefix)`.

const call = Function.prototype.call;
/** `fn` as a function of its receiver and arguments, through the captured `call`. */
const uncurryThis = <T extends (...args: never[]) => unknown>(fn: T) =>
	call.bind(fn) as unknown as (self: unknown, ...args: Parameters<T>) => ReturnType<T>;

export const ObjectCreate = Object.create;
export const ObjectDefineProperty = Object.defineProperty;
export const ObjectGetOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
export const ObjectGetPrototypeOf = Object.getPrototypeOf;
export const ObjectHasOwn = Object.hasOwn;
export const ObjectPrototype = Object.prototype;
export const ObjectSetPrototypeOf = Object.setPrototypeOf;
export const NumberIsInteger = Number.isInteger;
// `Symbol` is absent only while the language itself installs; nothing then asks for these.
const SymbolGlobal: SymbolConstructor | undefined = (globalThis as { Symbol?: SymbolConstructor }).Symbol;
export const SymbolCtor = SymbolGlobal as SymbolConstructor;
export const SymbolFor = SymbolGlobal?.for as SymbolConstructor["for"];
export const ArrayPrototypePush = uncurryThis(Array.prototype.push);
export const StringPrototypeIncludes = uncurryThis(String.prototype.includes);
export const StringPrototypeReplace = uncurryThis(String.prototype.replace);
export const StringPrototypeStartsWith = uncurryThis(String.prototype.startsWith);
