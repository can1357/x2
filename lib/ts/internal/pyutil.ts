import { callKw, importModule } from "internal:py";

export { callKw };

/** Imports a Python module the first time the returned function is called. */
export function lazyModule(name: string): () => unknown {
    let loaded: unknown;
    return () => (loaded ??= importModule(name));
}

/** Maps a missing JavaScript value to Python's None. */
export function py(value: unknown): unknown {
    return value === undefined ? null : value;
}
