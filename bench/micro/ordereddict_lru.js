const N = 300000;

// A Map iterates in insertion order: re-inserting a key moves it to the end.
function main() {
    const cache = new Map();
    const size = 100;
    let seed = 0;
    let hit = 0;
    for (let i = 0; i < N; i++) {
        seed = (Math.imul(1103515245, seed) + 12345) & 0x7fffffff;
        const key = seed % 1000;
        if (cache.has(key)) {
            cache.delete(key);
            hit += 1;
        } else if (cache.size === size) {
            cache.delete(cache.keys().next().value);
        }
        cache.set(key, i);
    }
    console.log(hit, cache.size, cache.keys().next().value);
}

main();
