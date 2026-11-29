// RUN: %tiers %s
// STDOUT-FILE: strict.node.out
// Oracle: node --no-warnings strict.mjs (Node 26.2): an assignment to a name no scope
// declares throws `ReferenceError` in strict (ES module) code.

export const marker = 'm';

function attempt(label, fn) {
  try {
    fn();
    return `${label}: no error`;
  } catch (e) {
    return `${label}: ${e.name}: ${e.message}`;
  }
}

function attemptName(label, fn) {
  try {
    fn();
    return `${label}: no error`;
  } catch (e) {
    return `${label}: ${e.name}`;
  }
}

console.log(attempt('plain', () => { undeclaredPlain = 1; }));
console.log(attempt('compound', () => { undeclaredCompound += 1; }));
console.log(attempt('update', () => { undeclaredUpdate++; }));
console.log(attempt('destructure', () => { [undeclaredElement] = [1]; }));
console.log(attempt('object-pattern', () => { ({ undeclaredProp } = { undeclaredProp: 1 }); }));
console.log(attempt('for-of', () => { for (undeclaredHead of [1]) {} }));
console.log(attempt('for-in', () => { for (undeclaredKey in { a: 1 }) {} }));
console.log('typeof', typeof undeclaredPlain, typeof undeclaredCompound);

// A name the global object holds is resolvable, so the assignment writes it.
globalThis.settable = 1;
settable = 2;
console.log('settable', globalThis.settable, settable);

Object.defineProperty(globalThis, 'accessor', {
  configurable: true,
  get() { return 'g'; },
  set(v) { console.log('set accessor', v); },
});
accessor = 3;
console.log('accessor', accessor, globalThis.accessor);

// A refused store is the TypeError a strict assignment raises.
Object.defineProperty(globalThis, 'frozen', { value: 1, writable: false, configurable: true });
console.log(attemptName('read-only', () => { frozen = 2; }));
console.log('frozen', globalThis.frozen);

// A nested function in the module is strict too.
function nested() { undeclaredNested = 1; }
console.log(attempt('nested-function', nested));
