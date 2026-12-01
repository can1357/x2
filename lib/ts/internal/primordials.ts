// internal:primordials — the realm's own intrinsics, captured when the runtime installs,
// before any program code runs (Node's `primordials`). Library modules that load on first use
// may first run after a program replaced `Object.defineProperty`, `Symbol.for`, a prototype
// method or the array iterator; what they run while they load, and the helpers they share,
// take these instead of the globals. Prototype methods are uncurried:
// `StringPrototypeStartsWith(text, prefix)`. Collections built from literals go through
// `SafeSetOf`/`SafeMapOf`, which never iterate (a `Map`/`Set` constructor given an array
// consults the array iterator and the prototype's `set`/`add`).

const { apply } = Reflect;
/** `fn` as a function of its receiver and arguments. An arrow over the captured `apply` costs
 * ~15 ns to make, where `Function.prototype.call.bind(fn)` costs ~0.4 µs, and every library
 * module's start-up makes these. */
const uncurryThis = <A extends unknown[], R>(fn: (...args: A) => R) =>
	(self: unknown, ...args: A): R => apply(fn, self, args) as R;

export const ObjectAssign = Object.assign;
export const ObjectCreate = Object.create;
export const ObjectDefineProperties = Object.defineProperties;
export const ObjectDefineProperty = Object.defineProperty;
export const ObjectEntries = Object.entries;
export const ObjectFreeze = Object.freeze;
export const ObjectGetOwnPropertyDescriptor = Object.getOwnPropertyDescriptor;
export const ObjectGetOwnPropertyNames = Object.getOwnPropertyNames;
export const ObjectGetPrototypeOf = Object.getPrototypeOf;
export const ObjectHasOwn = Object.hasOwn;
export const ObjectKeys = Object.keys;
export const ObjectPrototype = Object.prototype;
export const ObjectSetPrototypeOf = Object.setPrototypeOf;
export const ReflectApply = apply;
export const ReflectDeleteProperty = Reflect.deleteProperty;
export const NumberIsInteger = Number.isInteger;
export const MathFloor = Math.floor;
export const ArrayIsArray = Array.isArray;
const arrayFrom = Array.from;
const ArrayCtor = Array;
/** `Array.from(items, mapFn)` of an array-like (`{ length }`) or iterable, called on `Array`. */
export const ArrayFrom = <T, U>(items: ArrayLike<T> | Iterable<T>, mapFn: (value: T, index: number) => U): U[] =>
	apply(arrayFrom, ArrayCtor, [items, mapFn]) as U[];
const promiseResolve = Promise.resolve;
const PromiseCtor = Promise;
/** `Promise.resolve(value)`, called on `Promise`. */
export const PromiseResolve = <T>(value?: T): Promise<T> => apply(promiseResolve, PromiseCtor, [value]) as Promise<T>;

// `Symbol` is absent only while the language itself installs; nothing then asks for these.
const SymbolGlobal: SymbolConstructor | undefined = typeof Symbol === "function" ? Symbol : undefined;
export const SymbolCtor = SymbolGlobal as SymbolConstructor;
export const SymbolFor = SymbolGlobal?.for as SymbolConstructor["for"];

export const ArrayPrototypeConcat = uncurryThis(Array.prototype.concat);
export const ArrayPrototypeFilter = uncurryThis(Array.prototype.filter);
export const ArrayPrototypeJoin = uncurryThis(Array.prototype.join);
export const ArrayPrototypeMap = uncurryThis(Array.prototype.map);
export const ArrayPrototypePop = uncurryThis(Array.prototype.pop);
export const ArrayPrototypePush = uncurryThis(Array.prototype.push);
export const ArrayPrototypeSort = uncurryThis(Array.prototype.sort);
export const FunctionPrototypeBind = uncurryThis(Function.prototype.bind);
export const MapPrototypeGet = uncurryThis(Map.prototype.get);
export const MapPrototypeHas = uncurryThis(Map.prototype.has);
export const MapPrototypeSet = uncurryThis(Map.prototype.set);
export const SetPrototypeAdd = uncurryThis(Set.prototype.add);
export const SetPrototypeForEach = uncurryThis(Set.prototype.forEach);
export const SetPrototypeHas = uncurryThis(Set.prototype.has);
export const StringPrototypeCodePointAt = uncurryThis(String.prototype.codePointAt);
export const StringPrototypeEndsWith = uncurryThis(String.prototype.endsWith);
export const StringPrototypeIncludes = uncurryThis(String.prototype.includes);
export const StringPrototypePadStart = uncurryThis(String.prototype.padStart);
export const StringPrototypeReplace = uncurryThis(String.prototype.replace);
export const StringPrototypeSlice = uncurryThis(String.prototype.slice);
export const StringPrototypeSplit = uncurryThis(String.prototype.split);
export const StringPrototypeStartsWith = uncurryThis(String.prototype.startsWith);
export const StringPrototypeToLowerCase = uncurryThis(String.prototype.toLowerCase);
export const StringPrototypeToUpperCase = uncurryThis(String.prototype.toUpperCase);

const MapCtor = Map;
const SetCtor = Set;
/** `new Set(values)` for an array, without the array iterator or `Set.prototype.add`. */
export function SafeSetOf<T>(values: readonly T[]): Set<T> {
	const set = new SetCtor<T>();
	for (let i = 0; i < values.length; i++) SetPrototypeAdd(set, values[i]);
	return set;
}
/** `new Map(entries)` for an array of pairs, without the array iterator or `Map.prototype.set`. */
export function SafeMapOf<K, V>(entries: readonly (readonly [K, V])[]): Map<K, V> {
	const map = new MapCtor<K, V>();
	for (let i = 0; i < entries.length; i++) MapPrototypeSet(map, entries[i][0], entries[i][1]);
	return map;
}
/** A set's values in insertion order, as `[...set]` gives them without the set iterator. */
export function SetValues<T>(set: Set<T>): T[] {
	const values: T[] = [];
	SetPrototypeForEach(set, (value: T) => ArrayPrototypePush(values, value));
	return values;
}
