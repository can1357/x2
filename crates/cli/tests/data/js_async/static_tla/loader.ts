export async function load(): Promise<number> { const m = await import("./mid.ts"); return m.next; }
