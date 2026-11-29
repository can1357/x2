
const log: string[] = (globalThis as any).log ??= [];
log.push("slow start");
export let done = false;
await new Promise(r => setTimeout(r, 5));
done = true;
log.push("slow end");
