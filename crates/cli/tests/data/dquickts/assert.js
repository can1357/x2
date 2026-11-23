// Assertion adapter for the upstream tests; qjs's __loadScript is not needed.
export function assert(actual, expected = true, message = "") {
    if (actual !== expected) {
        throw new Error(`assertion failed: ${actual} !== ${expected} ${message}`);
    }
}
