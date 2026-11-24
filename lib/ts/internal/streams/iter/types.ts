// Adapted from Bun 38afee6c (src/js/internal/streams/iter), MIT; based on Node.js.
export const toStreamable = Symbol.for("Stream.toStreamable");
export const toAsyncStreamable = Symbol.for("Stream.toAsyncStreamable");
export const drainableProtocol = Symbol.for("Stream.drainableProtocol");
export const kSyncWriteAcceptedOnFalse = Symbol("kSyncWriteAcceptedOnFalse");
export const kValidatedSource = Symbol("kValidatedSource");
export const kValidatedTransform = Symbol("kValidatedTransform");
