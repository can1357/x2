// Adapted from Bun 38afee6c (src/js/internal/streams/iter), MIT; based on Node.js.
import { invalidArgType, codedError } from "internal:errors";
import { isUint8Array, isNativeError } from "node:util/types";
import { Buffer } from "node:buffer";
const encoder = new TextEncoder();
const BufferPrototype = Buffer.prototype;
const kBufferPoolBypassThreshold = Buffer.poolSize >>> 1;
export function wrapError(error: unknown): unknown {
  return isNativeError(error) ? error : codedError("ERR_OPERATION_FAILED", String(error));
}

export function toUint8Array(chunk) {
  if (typeof chunk === "string") {
    return encoder.encode(chunk);
  }
  if (!isUint8Array(chunk)) {
    throw invalidArgType("chunk", ["string", "Uint8Array"], chunk);
  }
  return chunk;
}

export function concatBytes(chunks) {
  // Empty stream: return zero-length Uint8Array
  if (chunks.length === 0) {
    return new Uint8Array(0);
  }
  // Single chunk: return directly if it covers the entire backing buffer,
  // otherwise return a copy
  if (chunks.length === 1) {
    const chunk = chunks[0];
    // Bun's Buffer.from has no shared pool, so emulate Node's split: Buffers below the pool
    // threshold always copy; anything else covering its backing buffer is returned by identity.
    // https://github.com/nodejs/node/blob/main/lib/buffer.js (Buffer.poolSize >>> 1)
    if (chunk.byteOffset === 0) {
      const isSmallBuffer =
        chunk.byteLength < kBufferPoolBypassThreshold && Object.getPrototypeOf(chunk) === BufferPrototype;
      if (!isSmallBuffer && chunk.byteLength === chunk.buffer.byteLength) {
        // Works for both ArrayBuffer and SharedArrayBuffer backings.
        return chunk;
      }
    }
    return new Uint8Array(chunk);
  }
  // Multiple chunks: concatenate
  let totalByteLength = 0;
  for (let i = 0; i < chunks.length; i++) {
    totalByteLength += chunks[i].byteLength;
  }
  const concatenated = new Uint8Array(totalByteLength);
  let offset = 0;
  for (let i = 0; i < chunks.length; i++) {
    concatenated.set(chunks[i], offset);
    offset += chunks[i].byteLength;
  }
  return concatenated;
}

export function hasProtocol(value, symbol) {
  return value !== null && typeof value === "object" && symbol in value && typeof value[symbol] === "function";
}

export function isPullOptions(value) {
  return value !== null && typeof value === "object" && !("transform" in value) && !("write" in value);
}

export function isTransformObject(value) {
  return typeof value?.transform === "function";
}

export function isTransform(value) {
  return typeof value === "function" || isTransformObject(value);
}

export function parsePullArgs(args) {
  if (args.length === 0) {
    return { __proto__: null, transforms: [], options: undefined };
  }

  let transforms;
  let options;
  const last = args[args.length - 1];
  if (isPullOptions(last)) {
    transforms = args.slice(0, -1);
    options = last;
  } else {
    transforms = args;
    options = undefined;
  }

  for (let i = 0; i < transforms.length; i++) {
    if (!isTransform(transforms[i])) {
      throw invalidArgType(`transforms[${i}]`, ["Function", "Object with transform()"], transforms[i]);
    }
  }

  return { __proto__: null, transforms, options };
}
