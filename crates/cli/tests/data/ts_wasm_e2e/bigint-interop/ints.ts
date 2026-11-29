export function add(x) { return x + 1n; }
export function n(bits) { return (1n << BigInt(bits)) + 1n; }
export function div(a, b) { return [a / b, a % b]; }
