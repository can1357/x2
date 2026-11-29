function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}

function throwsClone(body, label) {
    try {
        body();
    } catch (error) {
        assert(error instanceof DOMException, label + ": a DOMException");
        assert(error.name === "DataCloneError", label + ": named " + error.name);
        assert(error.code === 25, label + ": DATA_CLONE_ERR");
        return;
    }
    throw new Error(label + ": no DataCloneError");
}

module.exports = { assert, throwsClone };
