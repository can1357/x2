# tier: 3
# features: py315, frozendict, uncaught
# expect: error: TypeError
# Item assignment on a frozendict is a TypeError.
config = frozendict(debug=False, level=1)
print(config)
config["debug"] = True
