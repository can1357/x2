class Entry {
    key; parent; extra;
    constructor() {
        this.key = 7;
        this.parent = null;
        this.extra = undefined;
    }
}

class Partial {
    constructor(fail) {
        this.first = 1;
        if (fail) throw this;
        this.last = 3;
    }
}

export function run(n) {
    const keep = [];
    let sum = 0;
    for (let i = 0; i < n; i++) {
        const a = new Entry(), b = new Entry();
        if (a === b || a.key !== 7 || a.parent !== null || a.extra !== undefined) return -1;
        a.key = i;
        a.parent = b;
        keep.push(a);
        try { sum += new Partial(i % 5 === 2).last; }
        catch (e) { if (e.first !== 1 || 'last' in e) return -2; sum += 9; }
    }
    for (let i = 0; i < n; i++) sum += keep[i].key + keep[i].parent.key;
    return sum;
}
