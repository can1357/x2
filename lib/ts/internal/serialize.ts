// internal:serialize — the structured serializer behind `bun:jsc`'s `serialize`/`deserialize`
// and the "advanced" IPC serialization: values to bytes and back, in the wire format of
// JavaScriptCore's SerializedScriptValue (version 14), so bytes written by Bun read here and
// the other way round for the types both have.
//
// Layout: `<version:uint32>` then one value. All integers are little-endian. Each value
// starts with a one-byte tag:
//   Array      1 <length:u32> (<index:u32> value)* [0xFFFFFFFD (name value)*] 0xFFFFFFFF
//   Object     2 (name value)* 0xFFFFFFFF
//   undefined 3, null 4, Int 5 <i32>, 0 → 6, 1 → 7, false 8, true 9, Double 10 <f64>
//   Date       11 <time:f64>
//   String     16 StringData, "" → 17
//   RegExp     18 <source:StringData> <flags:StringData>
//   reference  19 <object pool index>            (an object written before: aliases, cycles)
//   MessagePort reference 20 <index:u32>         (an index into Transfers.ports, never pooled)
//   ArrayBuffer 21 <byteLength:u64> <bytes>; resizable 54 <byteLength:u64> <max:u64> <bytes>
//   transferred ArrayBuffer 23 <index:u32>, SharedArrayBuffer 34 <index:u32>  (with Transfers)
//   view       22 <subtag:u8> <byteOffset:u64> <byteLength:u64> (ArrayBuffer | reference)
//   boxed      true 24, false 25, String 26 StringData, "" 27, Number 28 <f64>, BigInt 48
//   Set        29 value* 32 (name value)* 0xFFFFFFFF
//   Map        30 (key value)* 31 (name value)* 0xFFFFFFFF
//   BigInt     47 <sign:u8> <words:u32> <magnitude:u64*words>
//   DOMException 51 <message:StringData> <name:StringData>
//   Error      55 <kind:u8> <message?> <line:u32> <column:u32> <sourceURL?> <stack?>
//              (`?` = <present:u8> StringData)
// StringData is `0xFFFFFFFE <string pool index>` for a string written before, else
// `<length:u31 | latin1 flag 0x80000000>` and the latin-1 bytes or UTF-16 units. Pool indexes
// are u8, u16 or u32 by the pool's size at that point. Objects enter the object pool in the
// order they start (a view after its buffer).
//
// With `Transfers` (`node:worker_threads` messages, ADR 0194), a SharedArrayBuffer is written
// as an index into `shared` (the receiver gets a buffer over the same store) and an
// ArrayBuffer listed in `transfer` as an index into that list (the receiver gets the moved
// storage). A MessagePort must be in `ports`, and the receiver supplies the corresponding
// entangled port at that index. The bytes alone cannot rebuild any of these.
//
// Serializable: primitives other than symbols, plain objects (ordinary objects and instances
// of JS classes: own enumerable string-keyed properties, read with [[Get]]), arrays (holes
// and extra named properties kept), Map, Set, Date, RegExp, ArrayBuffer (a SharedArrayBuffer
// is copied as one without Transfers), typed arrays, DataView, the Error family and
// DOMException. Anything else
// throws a `DataCloneError` DOMException. Nesting deeper than 40000 objects throws a
// RangeError; malformed bytes throw `TypeError: Unable to deserialize data.`.

import { isOrdinaryObject } from "internal:jsc";

/** A JS or Python value whose shape is only known at run time. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const VERSION = 14;
const MAX_DEPTH = 40000;

const ARRAY = 1;
const OBJECT = 2;
const UNDEFINED = 3;
const NULL = 4;
const INT = 5;
const ZERO = 6;
const ONE = 7;
const FALSE = 8;
const TRUE = 9;
const DOUBLE = 10;
const DATE = 11;
const STRING = 16;
const EMPTY_STRING = 17;
const REGEXP = 18;
const OBJECT_REFERENCE = 19;
const MESSAGE_PORT_REFERENCE = 20;
const ARRAY_BUFFER = 21;
const ARRAY_BUFFER_VIEW = 22;
const ARRAY_BUFFER_TRANSFER = 23;
const TRUE_OBJECT = 24;
const FALSE_OBJECT = 25;
const STRING_OBJECT = 26;
const EMPTY_STRING_OBJECT = 27;
const NUMBER_OBJECT = 28;
const SET = 29;
const MAP = 30;
const NON_MAP_PROPERTIES = 31;
const NON_SET_PROPERTIES = 32;
const SHARED_ARRAY_BUFFER = 34;
const BIGINT = 47;
const BIGINT_OBJECT = 48;
const DOM_EXCEPTION = 51;
const RESIZABLE_ARRAY_BUFFER = 54;
const ERROR_INSTANCE = 55;

const TERMINATOR = 0xffffffff;
const STRING_POOL = 0xfffffffe;
const NON_INDEX_PROPERTIES = 0xfffffffd;
const LATIN1 = 0x80000000;
/** A view's byte length when it tracks its resizable buffer's length. */
const AUTO_LENGTH = 0xffffffffffffffffn;

/** The view classes by subtag; 0 is `DataView`. */
const VIEWS: Dynamic[] = [
  DataView,
  Int8Array,
  Uint8Array,
  Uint8ClampedArray,
  Int16Array,
  Uint16Array,
  Int32Array,
  Uint32Array,
  Float32Array,
  Float64Array,
  BigInt64Array,
  BigUint64Array,
  (globalThis as Dynamic).Float16Array,
];

/** The error constructors by kind. */
const ERRORS: Dynamic[] = [Error, EvalError, RangeError, ReferenceError, SyntaxError, TypeError, URIError];
const ERROR_NAMES = ["error", "evalerror", "rangeerror", "referenceerror", "syntaxerror", "typeerror", "urierror"];

function cloneError(): Error {
  return new DOMException("The object can not be cloned.", "DataCloneError");
}

/** Installed once by the MessagePort module. A prototype or a property is not a port brand. */
let messagePortBrand: ((value: unknown) => boolean) | undefined;

export function setMessagePortBrand(check: (value: unknown) => boolean): void {
  if (typeof check !== "function" || messagePortBrand !== undefined) throw new TypeError("Invalid MessagePort brand registration");
  messagePortBrand = check;
}

/** The resources carried beside a message's bytes. */
export interface Transfers {
  /** The SharedArrayBuffers the value reaches, by index. */
  shared: Dynamic[];
  /** The ArrayBuffers moved with the value, by index (the transfer list). */
  transfer: Dynamic[];
  /** The MessagePorts moved with the value, in transfer-list order (not payload order). */
  ports?: Dynamic[];
}

/** Bytes written so far, grown by doubling. */
class Writer {
  bytes = new Uint8Array(64);
  view = new DataView(this.bytes.buffer);
  length = 0;
  strings = new Map<string, number>();
  objects = new Map<object, number>();
  transfers: Transfers | null = null;

  reserve(extra: number): void {
    const needed = this.length + extra;
    if (needed <= this.bytes.length) return;
    let size = this.bytes.length * 2;
    while (size < needed) size *= 2;
    const bytes = new Uint8Array(size);
    bytes.set(this.bytes.subarray(0, this.length));
    this.bytes = bytes;
    this.view = new DataView(bytes.buffer);
  }

  u8(value: number): void {
    this.reserve(1);
    this.bytes[this.length++] = value;
  }

  u16(value: number): void {
    this.reserve(2);
    this.view.setUint16(this.length, value, true);
    this.length += 2;
  }

  u32(value: number): void {
    this.reserve(4);
    this.view.setUint32(this.length, value >>> 0, true);
    this.length += 4;
  }

  u64(value: bigint | number): void {
    this.reserve(8);
    this.view.setBigUint64(this.length, BigInt(value), true);
    this.length += 8;
  }

  f64(value: number): void {
    this.reserve(8);
    this.view.setFloat64(this.length, value, true);
    this.length += 8;
  }

  raw(bytes: Uint8Array): void {
    this.reserve(bytes.length);
    this.bytes.set(bytes, this.length);
    this.length += bytes.length;
  }

  /** A pool index, sized by the pool's current size. */
  index(size: number, index: number): void {
    if (size <= 0xff) this.u8(index);
    else if (size <= 0xffff) this.u16(index);
    else this.u32(index);
  }

  /** StringData: a pool reference, or the string's length and code units. */
  string(text: string): void {
    const known = this.strings.get(text);
    if (known !== undefined) {
      this.u32(STRING_POOL);
      this.index(this.strings.size, known);
      return;
    }
    this.strings.set(text, this.strings.size);
    let latin1 = true;
    for (let i = 0; i < text.length; i++) {
      if (text.charCodeAt(i) > 0xff) {
        latin1 = false;
        break;
      }
    }
    if (latin1) {
      this.u32(text.length | LATIN1);
      this.reserve(text.length);
      for (let i = 0; i < text.length; i++) this.bytes[this.length++] = text.charCodeAt(i);
    } else {
      this.u32(text.length);
      this.reserve(text.length * 2);
      for (let i = 0; i < text.length; i++) {
        this.view.setUint16(this.length, text.charCodeAt(i), true);
        this.length += 2;
      }
    }
  }

  nullableString(text: string | undefined): void {
    this.u8(text === undefined ? 1 : 0);
    if (text !== undefined) this.string(text);
  }

  /** Writes a reference and returns true when `object` was written before; else pools it. */
  seen(object: object): boolean {
    const known = this.objects.get(object);
    if (known !== undefined) {
      this.u8(OBJECT_REFERENCE);
      this.index(this.objects.size, known);
      return true;
    }
    this.objects.set(object, this.objects.size);
    return false;
  }

  bigint(value: bigint): void {
    let magnitude = value < 0n ? -value : value;
    const words: bigint[] = [];
    while (magnitude > 0n) {
      words.push(magnitude & 0xffffffffffffffffn);
      magnitude >>= 64n;
    }
    this.u8(value < 0n ? 1 : 0);
    this.u32(words.length);
    for (const word of words) this.u64(word);
  }
}

/** An object being written: its remaining members. */
interface WriteFrame {
  object: Dynamic;
  /** Named properties still to write. */
  keys: string[];
  key: number;
  /** For an array: the next index and the length. */
  index: number;
  length: number;
  /** For a Map or Set: its entries, read up front, and the next one. */
  entries: Dynamic[] | null;
  entry: number;
  kind: number;
}

function isArrayIndex(key: string): boolean {
  if (key.length === 0 || key.length > 10) return false;
  const n = Number(key);
  return Number.isInteger(n) && n >= 0 && n < TERMINATOR && String(n) === key;
}

/** Writes a value that has no members; false for an array, plain object, Map or Set. */
function writeTerminal(w: Writer, value: Dynamic): boolean {
  switch (typeof value) {
    case "undefined":
      w.u8(UNDEFINED);
      return true;
    case "boolean":
      w.u8(value ? TRUE : FALSE);
      return true;
    case "number":
      if (Number.isInteger(value) && value >= -0x80000000 && value <= 0x7fffffff && !Object.is(value, -0)) {
        if (value === 0) w.u8(ZERO);
        else if (value === 1) w.u8(ONE);
        else {
          w.u8(INT);
          w.u32(value);
        }
      } else {
        w.u8(DOUBLE);
        w.f64(value);
      }
      return true;
    case "string":
      if (value.length === 0) w.u8(EMPTY_STRING);
      else {
        w.u8(STRING);
        w.string(value);
      }
      return true;
    case "bigint":
      w.u8(BIGINT);
      w.bigint(value);
      return true;
    case "symbol":
    case "function":
      throw cloneError();
  }
  if (value === null) {
    w.u8(NULL);
    return true;
  }
  if (messagePortBrand !== undefined && messagePortBrand(value)) {
    const index = w.transfers?.ports?.indexOf(value) ?? -1;
    if (index < 0) throw cloneError();
    w.u8(MESSAGE_PORT_REFERENCE);
    w.u32(index);
    return true;
  }
  if (Array.isArray(value)) return false;
  if (value instanceof Date) {
    if (!w.seen(value)) {
      w.u8(DATE);
      w.f64(value.getTime());
    }
    return true;
  }
  if (value instanceof RegExp) {
    if (!w.seen(value)) {
      w.u8(REGEXP);
      w.string(value.source);
      w.string(value.flags);
    }
    return true;
  }
  if (value instanceof DOMException) {
    if (!w.seen(value)) {
      w.u8(DOM_EXCEPTION);
      w.string(String(value.message));
      w.string(String(value.name));
    }
    return true;
  }
  if (value instanceof Error) {
    if (!w.seen(value)) writeError(w, value);
    return true;
  }
  if (value instanceof ArrayBuffer || value instanceof SharedArrayBuffer) {
    writeBuffer(w, value);
    return true;
  }
  if (ArrayBuffer.isView(value)) {
    const known = w.objects.get(value);
    if (known !== undefined) {
      w.u8(OBJECT_REFERENCE);
      w.index(w.objects.size, known);
      return true;
    }
    const subtag = VIEWS.findIndex((type) => type !== undefined && value instanceof type);
    if (subtag < 0) throw cloneError();
    const buffer: Dynamic = (value as Dynamic).buffer;
    if (buffer.detached === true) throw cloneError();
    w.u8(ARRAY_BUFFER_VIEW);
    w.u8(subtag);
    w.u64(value.byteOffset);
    const tracking = (buffer.resizable === true || buffer.growable === true) && (value as Dynamic).length === undefined;
    w.u64(tracking ? AUTO_LENGTH : value.byteLength);
    writeBuffer(w, buffer);
    w.objects.set(value, w.objects.size);
    return true;
  }
  if (value instanceof Map || value instanceof Set) return false;
  if (isOrdinaryObject(value)) return false;
  throw cloneError();
}

function writeBuffer(w: Writer, buffer: Dynamic): void {
  if (buffer.detached === true) throw cloneError();
  if (w.seen(buffer)) return;
  const transfers = w.transfers;
  if (transfers !== null) {
    if (buffer instanceof SharedArrayBuffer) {
      w.u8(SHARED_ARRAY_BUFFER);
      w.u32(transfers.shared.push(buffer) - 1);
      return;
    }
    const moved = transfers.transfer.indexOf(buffer);
    if (moved >= 0) {
      w.u8(ARRAY_BUFFER_TRANSFER);
      w.u32(moved);
      return;
    }
  }
  const bytes = new Uint8Array(buffer, 0, buffer.byteLength);
  if (buffer.resizable === true || buffer.growable === true) {
    w.u8(RESIZABLE_ARRAY_BUFFER);
    w.u64(buffer.byteLength);
    w.u64(buffer.maxByteLength);
  } else {
    w.u8(ARRAY_BUFFER);
    w.u64(buffer.byteLength);
  }
  w.raw(bytes);
}

function ownDataString(error: Dynamic, key: string, coerce: boolean): string | undefined {
  const descriptor = Object.getOwnPropertyDescriptor(error, key);
  if (descriptor === undefined || !("value" in descriptor)) return undefined;
  if (coerce) return String(descriptor.value);
  return typeof descriptor.value === "string" ? descriptor.value : undefined;
}

function ownDataNumber(error: Dynamic, key: string): number {
  const descriptor = Object.getOwnPropertyDescriptor(error, key);
  return descriptor !== undefined && typeof descriptor.value === "number" ? descriptor.value >>> 0 : 0;
}

function writeError(w: Writer, error: Dynamic): void {
  const name = String(error.name).toLowerCase();
  const kind = Math.max(0, ERROR_NAMES.indexOf(name));
  const message = ownDataString(error, "message", true);
  const line = ownDataNumber(error, "line");
  const column = ownDataNumber(error, "column");
  const sourceURL = ownDataString(error, "sourceURL", false);
  const stack = error.stack;
  w.u8(ERROR_INSTANCE);
  w.u8(kind);
  w.nullableString(message);
  w.u32(line);
  w.u32(column);
  w.nullableString(sourceURL);
  w.nullableString(typeof stack === "string" ? stack : undefined);
}

/** Opens `object` (an array, plain object, Map or Set): its frame, or null when it was a reference. */
function open(w: Writer, object: Dynamic, depth: number): WriteFrame | null {
  if (depth > MAX_DEPTH) throw new RangeError("Maximum call stack size exceeded.");
  if (w.seen(object)) return null;
  const frame: WriteFrame = {
    object,
    keys: [],
    key: 0,
    index: 0,
    length: 0,
    entries: null,
    entry: 0,
    kind: OBJECT,
  };
  if (Array.isArray(object)) {
    frame.kind = ARRAY;
    frame.length = object.length;
    w.u8(ARRAY);
    w.u32(frame.length);
  } else if (object instanceof Map) {
    frame.kind = MAP;
    frame.entries = [];
    for (const [key, value] of object) frame.entries.push(key, value);
    w.u8(MAP);
  } else if (object instanceof Set) {
    frame.kind = SET;
    frame.entries = [...object];
    w.u8(SET);
  } else {
    frame.keys = Object.keys(object);
    w.u8(OBJECT);
  }
  return frame;
}

/** The value's bytes, without the version header. */
function writeValue(w: Writer, root: unknown): void {
  if (writeTerminal(w, root)) return;
  const stack: WriteFrame[] = [];
  const first = open(w, root, 0);
  if (first !== null) stack.push(first);
  while (stack.length > 0) {
    const frame = stack[stack.length - 1];
    let next: Dynamic;
    let found = false;
    if (frame.kind === ARRAY) {
      while (frame.index < frame.length && !(frame.index in frame.object)) frame.index++;
      if (frame.index < frame.length) {
        w.u32(frame.index);
        next = frame.object[frame.index];
        frame.index++;
        found = true;
      } else {
        frame.keys = Object.keys(frame.object).filter((key) => !isArrayIndex(key));
        if (frame.keys.length > 0) w.u32(NON_INDEX_PROPERTIES);
        frame.kind = OBJECT;
      }
    } else if (frame.entries !== null) {
      if (frame.entry < frame.entries.length) {
        next = frame.entries[frame.entry++];
        found = true;
      } else {
        w.u8(frame.kind === MAP ? NON_MAP_PROPERTIES : NON_SET_PROPERTIES);
        frame.entries = null;
        frame.keys = Object.keys(frame.object);
        frame.kind = OBJECT;
      }
    }
    if (!found && frame.kind === OBJECT) {
      while (frame.key < frame.keys.length && !Object.hasOwn(frame.object, frame.keys[frame.key])) frame.key++;
      if (frame.key < frame.keys.length) {
        const key = frame.keys[frame.key++];
        next = frame.object[key];
        w.string(key);
        found = true;
      } else {
        w.u32(TERMINATOR);
        stack.pop();
        continue;
      }
    }
    if (!found) continue;
    if (writeTerminal(w, next)) continue;
    const child = open(w, next, stack.length);
    if (child !== null) stack.push(child);
  }
}

/** `value` as structured-clone bytes (the version header first); with `transfers`, shared
 * buffers and listed ports go by index ([`Transfers`]). */
export function serialize(value: unknown, transfers?: Transfers): Uint8Array {
  const w = new Writer();
  w.transfers = transfers ?? null;
  w.u32(VERSION);
  writeValue(w, value);
  return w.bytes.slice(0, w.length);
}

// ---------------------------------------------------------------------------------------
// Reading.
// ---------------------------------------------------------------------------------------

/** Thrown inside the reader for malformed input; becomes the public TypeError. */
class Malformed extends Error {}

function malformed(): never {
  throw new Malformed();
}

class Reader {
  bytes: Uint8Array;
  view: DataView;
  at = 0;
  strings: string[] = [];
  objects: Dynamic[] = [];
  transfers: Transfers | null;

  constructor(bytes: Uint8Array, transfers: Transfers | null) {
    this.bytes = bytes;
    this.transfers = transfers;
    this.view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }

  need(count: number): void {
    if (this.at + count > this.bytes.length) malformed();
  }

  u8(): number {
    this.need(1);
    return this.bytes[this.at++];
  }

  peek(): number {
    this.need(1);
    return this.bytes[this.at];
  }

  u16(): number {
    this.need(2);
    const value = this.view.getUint16(this.at, true);
    this.at += 2;
    return value;
  }

  u32(): number {
    this.need(4);
    const value = this.view.getUint32(this.at, true);
    this.at += 4;
    return value;
  }

  u64(): bigint {
    this.need(8);
    const value = this.view.getBigUint64(this.at, true);
    this.at += 8;
    return value;
  }

  /** A u64 that must be a safe integer (a length or offset). */
  size(): number {
    const value = this.u64();
    if (value > BigInt(Number.MAX_SAFE_INTEGER)) malformed();
    return Number(value);
  }

  f64(): number {
    this.need(8);
    const value = this.view.getFloat64(this.at, true);
    this.at += 8;
    return value;
  }

  index(size: number): number {
    if (size <= 0xff) return this.u8();
    if (size <= 0xffff) return this.u16();
    return this.u32();
  }

  /** StringData whose first word `word` was read already. */
  stringFrom(word: number): string {
    if (word === STRING_POOL) {
      const index = this.index(this.strings.length);
      if (index >= this.strings.length) malformed();
      return this.strings[index];
    }
    if (word === TERMINATOR) malformed();
    const length = word & ~LATIN1 & 0x7fffffff;
    let text = "";
    if (word & LATIN1) {
      this.need(length);
      for (let i = 0; i < length; i += 4096) {
        text += String.fromCharCode(...this.bytes.subarray(this.at + i, this.at + Math.min(length, i + 4096)));
      }
      this.at += length;
    } else {
      this.need(length * 2);
      const units: number[] = [];
      for (let i = 0; i < length; i++) {
        units.push(this.view.getUint16(this.at, true));
        this.at += 2;
        if (units.length === 4096) {
          text += String.fromCharCode(...units);
          units.length = 0;
        }
      }
      text += String.fromCharCode(...units);
    }
    this.strings.push(text);
    return text;
  }

  string(): string {
    return this.stringFrom(this.u32());
  }

  nullableString(): string | undefined {
    const absent = this.u8();
    if (absent > 1) malformed();
    return absent === 1 ? undefined : this.string();
  }

  bigint(): bigint {
    const sign = this.u8();
    if (sign > 1) malformed();
    const words = this.u32();
    this.need(words * 8);
    let value = 0n;
    for (let i = 0; i < words; i++) value |= this.u64() << BigInt(64 * i);
    return sign === 1 ? -value : value;
  }

  object(): Dynamic {
    const index = this.index(this.objects.length);
    if (index >= this.objects.length) malformed();
    return this.objects[index];
  }

  pool<T>(object: T): T {
    this.objects.push(object);
    return object;
  }
}

/** A container being filled. */
interface ReadFrame {
  target: Dynamic;
  /** ARRAY (index, value pairs), OBJECT (name, value pairs), MAP or SET entries. */
  kind: number;
  /** The pending array index or property name, or the pending Map key. */
  key: Dynamic;
  hasKey: boolean;
}

/** Marks that `readOne` opened a container rather than producing a value. */
const OPENED = Symbol("opened");

/** A buffer that came beside the bytes: shared or transferred, by index. */
function readCarried(r: Reader, tag: number): Dynamic {
  if (r.transfers === null) malformed();
  const list = tag === SHARED_ARRAY_BUFFER ? r.transfers.shared : r.transfers.transfer;
  const index = r.u32();
  if (!Array.isArray(list) || index >= list.length || !Object.hasOwn(list, index)) malformed();
  const buffer = list[index];
  if (!(tag === SHARED_ARRAY_BUFFER ? buffer instanceof SharedArrayBuffer : buffer instanceof ArrayBuffer)) malformed();
  return r.pool(buffer);
}

function readBuffer(r: Reader, tag: number): Dynamic {
  if (tag === SHARED_ARRAY_BUFFER || tag === ARRAY_BUFFER_TRANSFER) return readCarried(r, tag);
  if (tag === ARRAY_BUFFER) {
    const length = r.size();
    r.need(length);
    const buffer = new ArrayBuffer(length);
    new Uint8Array(buffer).set(r.bytes.subarray(r.at, r.at + length));
    r.at += length;
    return r.pool(buffer);
  }
  const length = r.size();
  const maximum = r.size();
  if (length > maximum) malformed();
  r.need(length);
  const buffer = new (ArrayBuffer as Dynamic)(length, { maxByteLength: maximum });
  new Uint8Array(buffer).set(r.bytes.subarray(r.at, r.at + length));
  r.at += length;
  return r.pool(buffer);
}

function readView(r: Reader): Dynamic {
  const subtag = r.u8();
  const type = VIEWS[subtag];
  if (type === undefined) malformed();
  const offset = r.size();
  const rawLength = r.u64();
  const tag = r.u8();
  let buffer: Dynamic;
  if (tag === ARRAY_BUFFER || tag === RESIZABLE_ARRAY_BUFFER || tag === SHARED_ARRAY_BUFFER || tag === ARRAY_BUFFER_TRANSFER) {
    buffer = readBuffer(r, tag);
  } else if (tag === OBJECT_REFERENCE) {
    buffer = r.object();
    if (!(buffer instanceof ArrayBuffer) && !(buffer instanceof SharedArrayBuffer)) malformed();
  } else malformed();
  const tracking = rawLength === AUTO_LENGTH;
  if (tracking && buffer.resizable !== true && buffer.growable !== true) malformed();
  if (!tracking && rawLength > BigInt(Number.MAX_SAFE_INTEGER)) malformed();
  const byteLength = tracking ? 0 : Number(rawLength);
  if (offset > buffer.byteLength || (!tracking && offset + byteLength > buffer.byteLength)) malformed();
  let view: Dynamic;
  if (subtag === 0) view = tracking ? new DataView(buffer, offset) : new DataView(buffer, offset, byteLength);
  else {
    const size = type.BYTES_PER_ELEMENT;
    if (offset % size !== 0 || byteLength % size !== 0) malformed();
    view = tracking ? new type(buffer, offset) : new type(buffer, offset, byteLength / size);
  }
  return r.pool(view);
}

function readError(r: Reader): Dynamic {
  const kind = r.u8();
  if (kind >= ERRORS.length) malformed();
  const message = r.nullableString();
  const line = r.u32();
  const column = r.u32();
  const sourceURL = r.nullableString();
  const stack = r.nullableString();
  const error = message === undefined ? new ERRORS[kind]() : new ERRORS[kind](message);
  const define = (key: string, value: unknown) =>
    Object.defineProperty(error, key, { value, writable: true, enumerable: false, configurable: true });
  if (line !== 0) define("line", line);
  if (column !== 0) define("column", column);
  if (sourceURL !== undefined) define("sourceURL", sourceURL);
  if (stack !== undefined) error.stack = stack;
  return r.pool(error);
}

/** Reads one value: a terminal, or `OPENED` after pushing a container's frame. */
function readOne(r: Reader, stack: ReadFrame[]): Dynamic {
  const tag = r.u8();
  const container = (target: Dynamic, kind: number) => {
    if (stack.length >= MAX_DEPTH) malformed();
    r.pool(target);
    stack.push({ target, kind, key: undefined, hasKey: false });
    return OPENED;
  };
  switch (tag) {
    case ARRAY: {
      const length = r.u32();
      const array: Dynamic[] = [];
      array.length = length;
      return container(array, ARRAY);
    }
    case OBJECT:
      return container({}, OBJECT);
    case MAP:
      return container(new Map(), MAP);
    case SET:
      return container(new Set(), SET);
    case UNDEFINED:
      return undefined;
    case NULL:
      return null;
    case INT:
      return r.u32() | 0;
    case ZERO:
      return 0;
    case ONE:
      return 1;
    case FALSE:
      return false;
    case TRUE:
      return true;
    case DOUBLE:
      return r.f64();
    case DATE:
      return r.pool(new Date(r.f64()));
    case STRING:
      return r.string();
    case EMPTY_STRING:
      return "";
    case REGEXP: {
      const source = r.string();
      const flags = r.string();
      let regexp: RegExp;
      try {
        regexp = new RegExp(source, flags);
      } catch {
        malformed();
      }
      return r.pool(regexp);
    }
    case OBJECT_REFERENCE:
      return r.object();
    case MESSAGE_PORT_REFERENCE: {
      const index = r.u32();
      const ports = r.transfers?.ports;
      if (!Array.isArray(ports) || index >= ports.length || !Object.hasOwn(ports, index)) malformed();
      const port = ports[index];
      if (messagePortBrand === undefined || !messagePortBrand(port)) malformed();
      return port;
    }
    case ARRAY_BUFFER:
    case RESIZABLE_ARRAY_BUFFER:
    case SHARED_ARRAY_BUFFER:
    case ARRAY_BUFFER_TRANSFER:
      return readBuffer(r, tag);
    case ARRAY_BUFFER_VIEW:
      return readView(r);
    case TRUE_OBJECT:
      return r.pool(Object(true));
    case FALSE_OBJECT:
      return r.pool(Object(false));
    case STRING_OBJECT:
      return r.pool(Object(r.string()));
    case EMPTY_STRING_OBJECT:
      return r.pool(Object(""));
    case NUMBER_OBJECT:
      return r.pool(Object(r.f64()));
    case BIGINT:
      return r.bigint();
    case BIGINT_OBJECT:
      return r.pool(Object(r.bigint()));
    case DOM_EXCEPTION: {
      const message = r.string();
      const name = r.string();
      return r.pool(new DOMException(message, name));
    }
    case ERROR_INSTANCE:
      return readError(r);
    default:
      return malformed();
  }
}

function define(target: Dynamic, key: string | number, value: unknown): void {
  Object.defineProperty(target, key, { value, writable: true, enumerable: true, configurable: true });
}

/** Reads the frame's next member into `value` (or `OPENED`); false when the frame closed. */
function advance(r: Reader, stack: ReadFrame[], frame: ReadFrame): { more: boolean; value: Dynamic } {
  if (frame.kind === ARRAY) {
    const index = r.u32();
    if (index === TERMINATOR) return { more: false, value: undefined };
    if (index === NON_INDEX_PROPERTIES) {
      frame.kind = OBJECT;
      return advance(r, stack, frame);
    }
    frame.key = index;
    frame.hasKey = true;
    return { more: true, value: readOne(r, stack) };
  }
  if (frame.kind === OBJECT) {
    const word = r.u32();
    if (word === TERMINATOR) return { more: false, value: undefined };
    frame.key = r.stringFrom(word);
    frame.hasKey = true;
    return { more: true, value: readOne(r, stack) };
  }
  // A Map or Set: its entries, then its named properties.
  if (!frame.hasKey && r.peek() === (frame.kind === MAP ? NON_MAP_PROPERTIES : NON_SET_PROPERTIES)) {
    r.u8();
    frame.kind = OBJECT;
    return advance(r, stack, frame);
  }
  return { more: true, value: readOne(r, stack) };
}

/** Stores a finished member value into its frame. */
function deliver(frame: ReadFrame, value: Dynamic): void {
  switch (frame.kind) {
    case ARRAY:
    case OBJECT:
      define(frame.target, frame.key, value);
      frame.hasKey = false;
      return;
    case MAP:
      if (frame.hasKey) {
        frame.target.set(frame.key, value);
        frame.hasKey = false;
      } else {
        frame.key = value;
        frame.hasKey = true;
      }
      return;
    case SET:
      frame.target.add(value);
      return;
  }
}

function readValue(r: Reader): unknown {
  const stack: ReadFrame[] = [];
  let value = readOne(r, stack);
  for (;;) {
    if (value !== OPENED) {
      if (stack.length === 0) return value;
      deliver(stack[stack.length - 1], value);
    }
    const frame = stack[stack.length - 1];
    const step = advance(r, stack, frame);
    if (step.more) {
      value = step.value;
      continue;
    }
    stack.pop();
    value = frame.target;
  }
}

/** The bytes of an ArrayBuffer, SharedArrayBuffer or view; throws a TypeError otherwise. */
export function bytesOf(data: unknown): Uint8Array {
  if (data instanceof ArrayBuffer || data instanceof SharedArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  throw new TypeError("First argument must be an ArrayBuffer");
}

/** The value `bytes` hold, with the resources that came beside them (`transfers`);
 * `TypeError: Unable to deserialize data.` when they are malformed. */
export function deserialize(data: unknown, transfers?: Transfers): unknown {
  const r = new Reader(bytesOf(data), transfers ?? null);
  try {
    const version = r.u32();
    if (version > VERSION) malformed();
    return readValue(r);
  } catch (error) {
    if (error instanceof Malformed || error instanceof RangeError) throw new TypeError("Unable to deserialize data.");
    throw error;
  }
}

export default { serialize, deserialize, bytesOf };
