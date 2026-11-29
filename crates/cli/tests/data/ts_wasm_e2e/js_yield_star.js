// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: js_yield_star.out

function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}

function* entries() { yield* new Map([["a", 1], ["b", 2]]).entries(); }
check(JSON.stringify([...entries()]) === '[["a",1],["b",2]]', "native map iteration");

let nextReads = 0, returns = 0;
const source = {
    [Symbol.iterator]() { return this; },
    get next() {
        nextReads++;
        return value => value === undefined ? {value: 1, done: false} : {value, done: true};
    },
    throw(value) { return {value: "caught:" + value, done: false}; },
    return(value) { returns++; return {value: "return:" + value, done: true}; },
};
function* forward() { return "finished:" + (yield* source); }
const iterator = forward();
check(iterator.next().value === 1, "initial next");
check(iterator.throw("error").value === "caught:error", "forwarded throw");
check(iterator.next("sent").value === "finished:sent" && nextReads === 1, "cached next and completion");
const returning = forward();
returning.next();
check(returning.return("stop").value === "return:stop" && returns === 1, "forwarded return");

function* withFinally() { try { yield 1; } finally { yield 2; } }
const closing = withFinally();
closing.next();
check(closing.return(3).value === 2, "return may suspend in finally");
const end = closing.next();
check(end.done && end.value === 3, "pending return is preserved");
console.log("yield star ok");
