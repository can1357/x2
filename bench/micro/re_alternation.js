const N = 600000;

const VARIANTS = [
    /agggtaaa|tttaccct/g,
    /[cgt]gggtaaa|tttaccc[acg]/g,
    /a[act]ggtaaa|tttacc[agt]t/g,
    /ag[act]gtaaa|tttac[agt]ct/g,
    /agg[act]taaa|ttta[agt]cct/g,
    /aggg[acg]aaa|ttt[cgt]ccct/g,
    /agggt[cgt]aa|tt[acg]accct/g,
    /agggta[cgt]a|t[acg]taccct/g,
    /agggtaa[cgt]|[acg]ttaccct/g,
];

const SUBST = [
    [/tHa[Nt]/g, "<4>"],
    [/aND|caN|Ha[DS]|WaS/g, "<3>"],
    [/a[NSt]|BY/g, "<2>"],
    [/<[^>]*>/g, "|"],
    [/\|[^|][^|]*\|/g, "-"],
];

function block() {
    const alphabet = "aaaaattttttccccggggGGCCAATRHWDSYMVKNB";
    let x = 42;
    const out = [];
    for (let i = 0; i < 6007; i++) {
        x = (Math.imul(x, 1103515245) + 12345) & 0x7fffffff;
        out.push(alphabet[x % alphabet.length]);
        if (x % 211 === 0) {
            out.push(x & 1 ? "agggtaaa" : "tttaccct");
        }
        if (i % 60 === 59) {
            out.push("\n");
        }
    }
    return out.join("");
}

function main() {
    const b = block();
    const text = ">ONE generated\n" + b.repeat(Math.floor(N / b.length));
    let seq = text.replace(/>.*\n|\n/g, "");
    let found = 0;
    for (const v of VARIANTS) {
        found += (seq.match(v) ?? []).length;
    }
    for (const [f, r] of SUBST) {
        seq = seq.replace(f, r);
    }
    console.log(found, text.length, seq.length);
}

main();
