# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# all() and any() over generator expressions whose items are comparisons, in a function hot
# enough for its own trace and called with inputs in turn: the outcome is the comparison's at
# run time, not the one seen while recording (a component that is 24, then 0 and 1 in turn).


def zeros(comps):
    return all(c == 0 for c in comps)


def tail_zeros(comps):
    return all(c == 0 for c in comps[1:])


def nonzero(comps):
    return any(c != 0 for c in comps)


def hour_ok(comps):
    if comps[0] == 24:
        if all(c == 0 for c in comps[1:]):
            return "midnight"
        return "invalid"
    return "plain"


cases = [[0, 0, 0], [0, 0, 1], [1, 0, 0], [24, 0, 0, 0], [24, 0, 0, 1], [12, 30, 0, 0]]
counts = {}
for i in range(6000):
    case = cases[i % len(cases)]
    key = (zeros(case), tail_zeros(case), nonzero(case), hour_ok(case))
    counts[key] = counts.get(key, 0) + 1
for key in sorted(counts):
    print(key, counts[key])
