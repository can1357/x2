# tier: 6
# features: str, join, generators
# expect: stdout
# `str.join` over a generator expression whose parts are freshly concatenated strings, in a
# loop: the join collects the parts in a private list while the generator runs, and builds
# the result after the generator's frame is gone. The parts must stay alive through the
# allocation of the result (Nov 18: `deliver_join` held only the list's items pointer there,
# and a collection in that allocation freed the parts; `--gc-stress --gc-verify` makes that
# collection happen at every join).
results = []
for round_ in range(40):
    text = "|".join(str(i) + "-" + str(round_) + "." + "x" * (i % 7) for i in range(round_ + 3))
    results.append(text)
    wide = "/".join(chr(0x3b1 + (i % 5)) + str(i * round_) for i in range(round_ % 9 + 1))
    results.append(wide)

digest = 0
for text in results:
    for ch in text:
        digest = (digest * 31 + ord(ch)) % 1000000007
print(len(results), sum(map(len, results)), digest)
print(results[-2][-60:])
print(results[-1])
