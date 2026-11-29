import * as math from "math";
import * as py_helper from "./py_helper";

export const obj = { a: 1, b: 2 };
export function pair(a: number, b: number) { return { a, b }; }
export const arr = [1, 2, 3];
export const proto_obj = Object.create({ p: 9 });
export function add(a: number, b: number): number { return a + b; }
export class Counter {
    constructor(public start: number) {}
    bump(by: number): number { this.start += by; return this.start; }
}

export const sqrt9 = math.sqrt(9);
export const helped = py_helper.double(21);
const box = new py_helper.Box(5);
export const boxed = box.get() + 1;
let caught = "";
try { py_helper.fail("bad"); } catch (e) { caught = String(e); }
export const caught_msg = caught;
export const proto_p = proto_obj.p;
