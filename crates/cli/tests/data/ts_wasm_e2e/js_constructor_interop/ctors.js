export class Packet { constructor(x) { this.x = x; } }
export class Alternate { constructor(x) { this.x = x + 10; } }
export function make(C, x) { return new C(x); }
export function total(C, n) {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += new C(i).x;
    return sum;
}
