
const log: string[] = (globalThis as any).log ??= [];
log.push("dep start");
await new Promise(r => setTimeout(r, 5));
log.push("dep end");
export const value = 1;
