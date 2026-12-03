
export function delay(ms: number, v: any): Promise<any> { return new Promise(r => setTimeout(() => r(v), ms)); }
export async function jsAsync(): Promise<number> { const v = await delay(10, 41); return v + 1; }
export function neverResolves(): Promise<void> { return new Promise(() => {}); }
export async function jsThrows(): Promise<void> { await null; throw new Error("js boom"); }
export async function* jsGen() { yield 1; await delay(1, 0); yield 2; }
export async function add(a = 10, b = 20) { return a + b; }
