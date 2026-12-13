// RUN: %tiers %s
// STDOUT: next true TypeError Generator is executing
// STDOUT: throw true TypeError Generator is executing
// STDOUT: return true TypeError Generator is executing
// STDOUT: for-of true TypeError Generator is executing
// STDOUT: 42 false
// STDOUT: 43 true

function* g() {
    for (const op of ['next', 'throw', 'return', 'for-of']) {
        try {
            if (op === 'for-of') {
                for (const value of it) console.log(value);
            } else {
                it[op](1);
            }
        } catch (e) {
            console.log(op, e instanceof TypeError, e.name, e.message);
        }
    }
    return (yield 42) + 1;
}

const it = g();
const first = it.next();
console.log(first.value, first.done);
const last = it.next(42);
console.log(last.value, last.done);
