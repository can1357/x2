# Word counting and lookups with str keys: get with a default, setdefault, `in`, pop and
# items() iteration over a few thousand distinct words.
N = 600000

def main():
    vocab = [f"w{i * 7919 % 10007}" for i in range(4000)]
    counts = {}
    for i in range(N):
        w = vocab[(i * 31) % 4000]
        counts[w] = counts.get(w, 0) + 1
    groups = {}
    for w in vocab:
        groups.setdefault(w[:3], []).append(w)
    hits = 0
    for i in range(N // 4):
        if vocab[i % 4000] + "x" in counts or vocab[i % 3999] in counts:
            hits += 1
    for w in vocab[::3]:
        counts.pop(w)
    total = 0
    for w, c in counts.items():
        total += c * len(w)
    print(len(counts), len(groups), hits, total)

main()
