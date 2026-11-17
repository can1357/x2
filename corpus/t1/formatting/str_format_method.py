# tier: 1
# features: formatting, format
# expect: stdout
print("{0}{1}{0}".format("a", "b"), "{}-{}".format(1, 2), "{x[1]}{y.real}".format(x=[0, 9], y=3j))
print("{:>{w}}".format("r", w=4), "{0!r:^7}".format("c"), "{:.{p}%}".format(0.25, p=1))
for fmt, args, kwargs in [("{}{1}", (1, 2), {}), ("{2}", (1,), {}), ("{a}", (), {}), ("{0.missing}", (1,), {}),
                          ("{0[5]}", ([1],), {}), ("{", (), {}), ("}", (), {}), ("{!x}", (1,), {})]:
    try:
        print(fmt.format(*args, **kwargs))
    except (ValueError, IndexError, KeyError, AttributeError) as error:
        print(repr(fmt), type(error).__name__ + ":", error)
print("{0:{1}}".format(3.5, "08.3f"), format(1234, "_x"), format(-0.0, "+.1f"))
print("{:c}".format(9731) == chr(9731), "{:n}".format(1234))
