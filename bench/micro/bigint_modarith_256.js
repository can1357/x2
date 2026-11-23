const N = 45000;

function main() {
    const p = 2n ** 256n - 2n ** 32n - 977n;
    // BigInt % keeps the dividend's sign; Python's % returns the residue in [0, p).
    const mod = (v) => {
        const r = v % p;
        return r < 0n ? r + p : r;
    };
    let x = 55066263022277343669578718895168534326250603453777594175500187360389116729240n;
    let y = 32670510020758816978083085130507043184471273380659243275938904335757337482424n;
    let z = 1n;
    for (let i = 0; i < N; i++) {
        const a = x * x % p;
        const b = y * y % p;
        const c = b * b % p;
        const d = mod(2n * ((x + b) ** 2n % p - a - c));
        const e = 3n * a % p;
        const f = e * e % p;
        const x3 = mod(f - 2n * d);
        const y3 = mod(e * (d - x3) - 8n * c);
        z = 2n * y * z % p;
        x = x3;
        y = y3;
    }
    console.log(`${x % 1000003n} ${y % 1000003n} ${z % 1000003n}`);
}

main();
