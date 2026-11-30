// Iterable byte-stream pipelines, conversions and consumers.
import { toStreamable, toAsyncStreamable, drainableProtocol } from "internal:streams/iter/types";
import { from, fromSync } from "internal:streams/iter/from";
import { pull, pullSync, pipeTo, pipeToSync } from "internal:streams/iter/pull";
import { array, arraySync, arrayBuffer, arrayBufferSync, bytes, bytesSync, text, textSync, merge, ondrain, tap, tapSync } from "internal:streams/iter/consumers";
import { ObjectFreeze } from "internal:primordials";

process.emitWarning("stream/iter is an experimental feature and might change at any time", "ExperimentalWarning");

export { toStreamable, toAsyncStreamable, drainableProtocol, from, fromSync, pull, pullSync, pipeTo, pipeToSync, array, arraySync, arrayBuffer, arrayBufferSync, bytes, bytesSync, text, textSync, merge, ondrain, tap, tapSync };
export const Stream = ObjectFreeze({ toStreamable, toAsyncStreamable, drainableProtocol, from, fromSync, pull, pullSync, pipeTo, pipeToSync, array, arraySync, arrayBuffer, arrayBufferSync, bytes, bytesSync, text, textSync, merge, ondrain, tap, tapSync });
export default { Stream, ...Stream };
