let release;

export async function worker(gate, capture, wide) {
    let keep = { value: 31 };
    if (capture) capture();
    await gate;
    if (wide) capture(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23);
    return [keep, 11];
}

export async function replacement(gate, capture, wide) {
    let keep = { value: 31 };
    if (capture) capture();
    await gate;
    return [keep, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, await 11];
}

export function start(capture) {
    return worker(new Promise(r => release = r), capture, false);
}
export function resume() { release(); }
