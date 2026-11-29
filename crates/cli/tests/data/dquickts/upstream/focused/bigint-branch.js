// RUN: --jit=off --baseline=always %s
// STDOUT: ../../../ok.out
function adjacent(a, b) {
    if (b === a + 1n) return true;
    return false;
}

function distinct(a, b) {
    if (a !== b) return true;
    return false;
}

if (!adjacent(BigInt(10), BigInt(11)) || adjacent(BigInt(10), BigInt(12))) {
    throw Error("BigInt branch equality must compare integer values");
}
if (distinct(BigInt(11), BigInt(11)) || !distinct(BigInt(11), 11)) {
    throw Error("BigInt branch inequality must preserve numeric types");
}
console.log("ok");
