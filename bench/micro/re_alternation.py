import re

N = 600000

VARIANTS = (
    "agggtaaa|tttaccct",
    "[cgt]gggtaaa|tttaccc[acg]",
    "a[act]ggtaaa|tttacc[agt]t",
    "ag[act]gtaaa|tttac[agt]ct",
    "agg[act]taaa|ttta[agt]cct",
    "aggg[acg]aaa|ttt[cgt]ccct",
    "agggt[cgt]aa|tt[acg]accct",
    "agggta[cgt]a|t[acg]taccct",
    "agggtaa[cgt]|[acg]ttaccct",
)

SUBST = (
    ("tHa[Nt]", "<4>"),
    ("aND|caN|Ha[DS]|WaS", "<3>"),
    ("a[NSt]|BY", "<2>"),
    ("<[^>]*>", "|"),
    ("\\|[^|][^|]*\\|", "-"),
)


def block():
    alphabet = "aaaaattttttccccggggGGCCAATRHWDSYMVKNB"
    x = 42
    out = []
    for i in range(6007):
        x = (x * 1103515245 + 12345) & 0x7FFFFFFF
        out.append(alphabet[x % len(alphabet)])
        if x % 211 == 0:
            out.append("agggtaaa" if x & 1 else "tttaccct")
        if i % 60 == 59:
            out.append("\n")
    return "".join(out)


def main():
    b = block()
    text = ">ONE generated\n" + b * (N // len(b))
    seq = re.sub(">.*\n|\n", "", text)
    found = 0
    for v in VARIANTS:
        found += len(re.findall(v, seq))
    for f, r in SUBST:
        seq = re.sub(f, r, seq)
    print(found, len(text), len(seq))


main()
