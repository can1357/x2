# tier: 6
# features: threading, io, tempfile
# expect: stdout
# Four threads writing through one line-buffered text file: every line is flushed, so each
# write releases the GIL in the raw write while holding the text and buffered locks; the
# other writers wait for those locks and every line arrives whole and in its thread's order.
import os
import tempfile
import threading

with tempfile.TemporaryDirectory() as directory:
    path = os.path.join(directory, "lines.txt")
    with open(path, "w", buffering=1) as f:

        def writer(n):
            for j in range(200):
                f.write(f"t{n} line {j}\n")
            print(f"t{n} done", file=f)

        ts = [threading.Thread(target=writer, args=(n,)) for n in range(4)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
    with open(path) as f:
        written = f.read().splitlines()
    with open(path, "rb", buffering=0) as raw:
        chunks = []
        readers = [threading.Thread(target=lambda: chunks.append(raw.read(1000))) for _ in range(8)]
        for t in readers:
            t.start()
        for t in readers:
            t.join()
expected = sorted([f"t{n} line {j}" for n in range(4) for j in range(200)] +
                  [f"t{n} done" for n in range(4)])
print(len(written), sorted(written) == expected)
for n in range(4):
    mine = [line for line in written if line.startswith(f"t{n} ")]
    print(n, mine == [f"t{n} line {j}" for j in range(200)] + [f"t{n} done"])
print(sum(map(len, chunks)), sorted(map(len, chunks))[-1])
