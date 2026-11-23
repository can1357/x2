// dquickts tests/test_closure.js at 6a051e88d97c: its assert, exported; see ../LICENSE.
// qjs's optional __loadScript("test_assert.js") hook (a host API) is not used.
export function assert(actual, expected, message) {
    if (arguments.length == 1)
        expected = true;

    if (actual === expected)
        return;

    if (actual !== null && expected !== null
    &&  typeof actual == 'object' && typeof expected == 'object'
    &&  actual.toString() === expected.toString())
        return;

    throw Error("assertion failed: got |" + actual + "|" +
                ", expected |" + expected + "|" +
                (message ? " (" + message + ")" : ""));
}
