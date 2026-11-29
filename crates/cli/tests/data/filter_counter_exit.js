// RUN: --jit=on %s
// At the row-layout change the filter trace must resume at the correct input;
// the result length stops following the input cursor when IDs start repeating.
class Catalog {
    #seen = new Set();
    unique(rows) {
        return rows.filter(row => {
            const key = `${row.id.toLowerCase()}\u0000${row.int}\u0000${row.tps}`;
            if (this.#seen.has(key)) return false;
            this.#seen.add(key);
            return true;
        });
    }
}

const rows = [];
for (let i = 0; i < 4096; i++) {
    const id = 'model' + (i % 97);
    rows.push((i / 60 | 0) % 2 === 0 ? {id, int: 1, tps: 2} : {id, tps: 2, int: 1});
}
const unique = new Catalog().unique(rows);
if (unique.length !== 97) throw Error(`wrong filter length: ${unique.length}`);
for (let i = 0; i < unique.length; i++) {
    if (unique[i] !== rows[i]) throw Error(`wrong filter item: ${i}`);
}
