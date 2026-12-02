export const bytes = new Uint8Array(4);
export const words = new BigUint64Array(2);
export function readWord() {
    const n = words[0];
    if (typeof n !== "bigint" || !words.includes(n) || words.includes(42)) {
        throw new Error("64-bit loads must be BigInt");
    }
    return n;
}
new DataView(words.buffer).setBigUint64(8, 0xffffffffffffffffn, true);
export function unwrap(owner: unknown): Uint8Array {
    return new Uint8Array(ArrayBuffer.fromBuffer(owner));
}
export function readLast(): number { return bytes[3]; }
export function setFirst(value: number): void { bytes[0] = value; }
export function publishBytes(): ArrayBuffer { return bytes.buffer; }
export function transferBytes(): ArrayBuffer { return bytes.buffer.transfer(); }
