# tier: 6
# features: list_methods, list, sort_key_error
# expect: stdout
x = [3, 1, 2]
def key(v):
    print("key", v)
    if v == 1:
        raise RuntimeError("stop")
    return v
try:
    x.sort(key=key)
except RuntimeError as e:
    print(type(e).__name__)
print(x)
