// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --gc-stress %s
// STDOUT-FILE: js_timer_ids.js.out

// Timers cleared before they fire, by handle and by numeric id: an id read with `+timer`,
// `Number(timer)` or `valueOf()` before or after the timer is armed, cleared twice, cleared
// after firing, refreshed, an interval cleared by id from its own callback, and timers
// armed and cleared in a hot loop while others stay pending. The expected output is node's.
"use strict";
const out = [];
const fired = [];
const mark = name => () => fired.push(name);
for (let i = 0; i < 400; i++) {
    const t = setTimeout(mark(`loop${i}`), 1);
    if (i % 4 === 0) clearTimeout(+t);
    else if (i % 4 === 1) clearTimeout(t);
    else if (i % 4 === 2) { const id = Number(t); clearTimeout(t); clearTimeout(id); }
    else { clearTimeout(t.valueOf()); clearTimeout(t); }
}
const a = setTimeout(mark("a"), 5);
const b = setTimeout(mark("b"), 5);
const c = setTimeout(mark("c"), 5);
const d = setTimeout(mark("d"), 5);
const idB = +b;
clearTimeout(idB);
clearTimeout(idB);
const idC = c[Symbol.toPrimitive]();
out.push(typeof idB, typeof idC, idB !== idC, `${c}` === String(idC));
c.refresh();
clearTimeout(idC);
d.refresh();
const idD = +d;
d.refresh();
clearTimeout(idD);
let ticks = 0;
const interval = setInterval(() => {
    ticks++;
    fired.push(`tick${ticks}`);
    if (ticks === 3) clearInterval(+interval);
}, 2);
const late = setTimeout(mark("late"), 20);
setTimeout(() => {
    clearTimeout(+a);
    clearTimeout(+late);
    clearTimeout(NaN); clearTimeout(-1); clearTimeout(1e9); clearTimeout("x"); clearTimeout({}); clearTimeout(null);
    const again = setTimeout(mark("again"), 1);
    const id = +again;
    setTimeout(() => {
        clearTimeout(id);
        out.push(fired.sort().join(","), ticks);
        console.log(out.join("\n"));
    }, 30);
}, 12);
