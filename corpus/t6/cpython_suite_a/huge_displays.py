# tier: 6
# features: compile, dict, list, set, tuple
# expect: stdout
# Displays with more elements than one register window still compile and keep
# order and last-value-wins semantics (test_compile.test_big_dict_literal).
size = 0xFFFF + 1
the_dict = "{" + ",".join(f"{x}:{x}" for x in range(size)) + "}"
print(len(eval(the_dict)))
x = 1
the_dict = "{" + ",".join(f"x+{i}:x*{i}" for i in range(size)) + "}"
d = eval(the_dict)
print(len(d), d[1], d[size], list(d)[:3], list(d)[-1])
dupes = eval("{" + ",".join(f"{i % 5000}:x+{i}" for i in range(9000)) + "}")
print(len(dupes), dupes[0], dupes[4999], list(dupes)[:2])
items = ",".join(f"x+{i}" for i in range(size))
for opener, closer in ("[]", "()", "{}"):
    value = eval(opener + items + closer)
    print(type(value).__name__, len(value), sum(value) % 1000003)
starred = eval("[" + items + ", *range(3)]")
print(len(starred), starred[-4:])
print(len(eval("{" + items + ", *range(3)}")), eval("(" + items + ", *'ab')")[-3:])
