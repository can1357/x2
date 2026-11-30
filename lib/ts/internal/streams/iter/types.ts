// Adapted from Bun 38afee6c (src/js/internal/streams/iter), MIT; based on Node.js.
import { SymbolFor } from "internal:primordials";

export const toStreamable = SymbolFor("Stream.toStreamable");
export const toAsyncStreamable = SymbolFor("Stream.toAsyncStreamable");
export const drainableProtocol = SymbolFor("Stream.drainableProtocol");
export const kSyncWriteAcceptedOnFalse = Symbol("kSyncWriteAcceptedOnFalse");
export const kValidatedSource = Symbol("kValidatedSource");
export const kValidatedTransform = Symbol("kValidatedTransform");
