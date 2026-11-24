// Only the value, key and collection escape to guest code. step reads the live table
// directly and fills both own slots; no iteration protocol or prototype lookup is needed.
export function collectionForEach(
    collection: unknown,
    callback: (value: unknown, key: unknown, owner: unknown) => unknown,
    cursor: unknown,
    step: (cursor: unknown, entry: unknown[]) => boolean,
): undefined {
    const entry: unknown[] = [null, null];
    while (step(cursor, entry)) {
        callback(entry[1], entry[0], collection);
    }
    return undefined;
}
