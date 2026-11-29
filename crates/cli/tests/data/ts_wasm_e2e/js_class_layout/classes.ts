export class Base {
    base = 1;
}
export class Child extends Base {
    field = 2;
    ["known"] = 3;
    #privateField = 4;
    static ignored = 5;
    constructor(public parameter: number, name: string) {
        super();
        this.direct = 6;
        this[name] = 7;
    }
    method() {
        this.field += 1;
        const arrow = () => { this.arrow = 8; };
        arrow();
        function separate() { this.unrelated = 9; }
    }
    static touch() { this.alsoIgnored = 10; }
    getPrivate() { return this.#privateField; }
}
