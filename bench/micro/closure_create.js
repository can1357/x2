// Creating small capturing closures that escape (kept in a ring), as callbacks and thunks are.
const N = 6000000;

function thunk(value, scale) {
    return () => value * scale;
}

function main() {
    const ring = new Array(16).fill(null);
    for (let i = 0; i < N; i++) {
        ring[i & 15] = thunk(i, 3);
    }
    let sum = 0;
    for (const f of ring) sum += f();
    console.log(sum);
}

main();
