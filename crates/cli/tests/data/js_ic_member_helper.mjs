// Helper module of js_ic_statics_namespace.mjs (no RUN line: not a test of its own).
export let counter = 0;
export function bump() {
    counter += 1;
    return counter;
}
export function plus(x) {
    return x + 1;
}
function hidden(x) {
    return x * 2;
}
export { hidden as doubled };
export const table = { a: 1 };
export * from "./js_ic_member_reexport.mjs";
