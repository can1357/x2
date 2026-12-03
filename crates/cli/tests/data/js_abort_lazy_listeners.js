// RUN: %tiers %s
// STDOUT-FILE: js_abort_lazy_listeners.js.out
// Signals made in a hot loop: most never get a listener or a dependent signal, some get
// every kind (once, duplicate, removed, `onabort`, `AbortSignal.any`, a listener `signal`).
const log = [];
for (let i = 0; i < 400; i++) {
  const make = () => new AbortController();
  const controller = make();
  const signal = controller.signal;
  if (i % 50 === 0) {
    signal.addEventListener("abort", (event) => log.push(`a${i}:${event.type}:${signal.reason?.name ?? signal.reason}`), { once: true });
    const twice = () => log.push(`b${i}`);
    signal.addEventListener("abort", twice);
    signal.addEventListener("abort", twice);
    if (i % 100 === 0) signal.removeEventListener("abort", twice);
    signal.onabort = () => log.push(`on${i}`);
    const other = new AbortController();
    const any = AbortSignal.any([signal, other.signal]);
    any.addEventListener("abort", () => log.push(`any${i}:${any.reason === signal.reason}`));
    controller.abort(i % 100 === 0 ? undefined : `r${i}`);
    controller.abort("again");
    other.abort("late");
    log.push(`${signal.aborted}:${any.aborted}:${other.signal.reason}`);
    try { signal.throwIfAborted(); } catch (error) { log.push(`t:${error?.name ?? error}`); }
  }
  if (i % 77 === 0) {
    signal.removeEventListener("abort", () => {});
    signal.dispatchEvent(new Event("abort"));
    log.push(`d${signal.aborted}`);
  }
}
const controller = new AbortController();
const dependent = AbortSignal.any([controller.signal]);
const chained = AbortSignal.any([dependent]);
const target = new EventTarget();
let calls = 0;
target.addEventListener("x", () => calls++, { signal: controller.signal });
target.dispatchEvent(new Event("x"));
controller.abort();
target.dispatchEvent(new Event("x"));
target.addEventListener("x", () => calls++, { signal: controller.signal });
target.dispatchEvent(new Event("x"));
log.push(calls, dependent.aborted, chained.aborted, chained.reason === controller.signal.reason, dependent.reason.name);
log.push(AbortSignal.abort("z").reason, AbortSignal.abort().reason.name, AbortSignal.any([]).aborted, AbortSignal.any([AbortSignal.abort(1)]).reason);
try { new AbortSignal(); } catch (error) { log.push(error.constructor.name); }
try { AbortSignal.any([{}]); } catch (error) { log.push(error.constructor.name); }
console.log(log.join(" "));
