import * as builtins from "py:builtins";
import { callKw, importModule } from "internal:py";

// biome-ignore lint/suspicious/noExplicitAny: a Python text stream
type Dynamic = any;

export { callKw };

/** Imports a Python module the first time the returned function is called. */
export function lazyModule(name: string): () => unknown {
    let loaded: unknown;
    return () => (loaded ??= importModule(name));
}

/** Writes the bytes of `view` to the Python text stream `stream`, after its pending text:
 * `process.stdout`/`stderr` and `tty.WriteStream` write through `sys.stdout`/`sys.stderr`. */
export function writeBytes(stream: Dynamic, view: ArrayBufferView): void {
    const data = builtins.bytes(new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
    const binary = builtins.getattr(stream, "buffer", null);
    if (binary === null) {
        stream.write(data.decode("utf-8", "replace"));
        return;
    }
    stream.flush();
    binary.write(data);
}

/** Maps a missing JavaScript value to Python's None. */
export function py(value: unknown): unknown {
    return value === undefined ? null : value;
}
