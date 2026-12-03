// RUN: %s
// RUN: --jit=off %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-stress %s
// Runs of closures and literals made back to back share one allocation-observer guard up to
// the next call that runs guest code. An observer armed by such a call in the middle of a
// run still sees every allocation after it, attributed to its line, whether the allocations
// are made or elided by a trace: per line, the counts match a run armed from the start.

import { disable, enable } from "py:gc";
import { start, stop, _get_traces } from "py:_tracemalloc";

function check(ok, message) { if (!ok) throw new Error(message); }
const keep = [0, 0, 0, 0, 0, 0, 0, 0];
let armAt = -1;
function arm(i) { if (i === armAt) start(8); }
function pair(i) {
  let a = i, b = i + 1;
  const first = { f: () => a, g: () => b, h: () => a - b };
  arm(i);
  const second = { f: () => a + b, g: () => b - a, h: () => a * 2, k: [a, b] };
  keep[i & 7] = second.h;
  return first.f() + first.g() + first.h() + second.f() + second.g() + second.k[1];
}
function hot(n) {
  let sum = 0;
  for (let i = 0; i < n; i++) sum += pair(i);
  return sum;
}
// A compiled tier may attribute an allocation of `pair` to the line of its call in `hot`,
// never to the other side of `arm(i)`: lines 22-24 are made before it, 26-32 after it.
function observe(at, n) {
  disable();
  armAt = at;
  const sum = hot(n);
  const traces = JSON.parse(JSON.stringify(_get_traces()));
  stop();
  armAt = -1;
  enable();
  let before = 0, after = 0;
  for (const trace of traces) {
    const line = trace[2][0][1];
    if (line >= 22 && line <= 24) before++;
    else if (line >= 26 && line <= 32) after++;
  }
  return { sum, before, after };
}
// Armed and disarmed by calls the loop's own trace makes: what follows `start` in an
// iteration is observed in that iteration, what precedes it is not.
function toggled(n) {
  let seen = 0, sum = 0;
  for (let i = 0; i < n; i++) {
    let a = i, b = i + 1;
    const first = { f: () => a, g: () => b };
    start(8);
    const second = { f: () => a + b, g: () => b - a, h: () => a * 2 };
    seen += _get_traces().length;
    stop();
    keep[i & 7] = second.h;
    sum += first.f() + first.g() + second.f() + second.g();
  }
  return `${sum} ${seen / n}`;
}
// Warm the loop, so the default tier has its trace installed before any observer exists.
const N = 400;
check(hot(4000) === hot(4000), "warm");
const whole = observe(0, N);
const late = observe(150, N);
check(whole.sum === late.sum, "values under observation");
// Armed inside iteration 0: everything after `arm` in each iteration, and everything before
// it in each iteration but the first.
check(whole.after % N === 0 && whole.after >= 5 * N, `after arm, armed at once: ${whole.after}`);
check(whole.before % (N - 1) === 0 && whole.before >= 6 * (N - 1), `before arm, armed at once: ${whole.before}`);
const perAfter = whole.after / N, perBefore = whole.before / (N - 1);
// Armed inside iteration 150: the same counts an iteration for the iterations left.
check(late.after === perAfter * (N - 150), `after arm, armed mid-run: ${late.after} of ${perAfter * (N - 150)}`);
check(late.before === perBefore * (N - 151), `before arm, armed mid-run: ${late.before} of ${perBefore * (N - 151)}`);
console.log(whole.sum, perBefore, perAfter);
disable();
check(toggled(3000) === toggled(3000), "toggled, warm against hot");
console.log(toggled(N));
enable();
