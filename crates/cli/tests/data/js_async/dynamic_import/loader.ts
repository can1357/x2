export async function load(): Promise<boolean> { const m = await import("./slow.ts"); return m.done; }
