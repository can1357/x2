
import { value } from "./dep.ts";
const log: string[] = (globalThis as any).log ??= [];
log.push("mid " + value);
await null;
export const next = value + 1;
