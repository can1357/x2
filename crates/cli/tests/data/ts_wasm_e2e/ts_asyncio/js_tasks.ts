import { sleep } from "py:asyncio";

export async function fetch_value(n: number): Promise<number> {
    const settled = await sleep(0.001, n);
    return settled + 1;
}
