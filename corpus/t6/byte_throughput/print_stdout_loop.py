# tier: 6
# features: io, print
# expect: stdout
import io
import sys

# print() of every common shape in loops the tracing tiers compile: to a StringIO bound to
# sys.stdout (replaced and restored each round), and to the real stdout.
saved = sys.stdout
for round_ in range(3):
    sink = io.StringIO()
    sys.stdout = sink
    for i in range(200):
        print(i, "row", -i, i / 4, i % 2 == 0, None if i % 3 else "three", sep=",")
        print(i, end=" ")
        print("plain")
    sys.stdout = saved
    print(round_, len(sink.getvalue()))
    print(sink.getvalue()[:80].replace("\n", "|"))
    print(sink.getvalue()[-80:].replace("\n", "|"))

for i in range(100):
    print(i, "line", i * 1.25, i > 50, None, sep="\t")
    print("only")
    print(i, -i, sep="", end="\n")
    print()
    if i == 70:
        sys.stdout.flush()
        sys.stdout = io.StringIO()
        print("hidden", i)
        sys.stdout = saved
print(2**64, -(2**64), 1e22, 0.1 + 0.2, sep="|")
