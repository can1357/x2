def kind(value):
    return type(value).__name__

def items(d):
    return [key + ":" + kind(value) for key, value in d.items()]

def values(d):
    return [kind(value) for value in d.values()]

def raw(d, key):
    return kind(d[key])

def get(d, key):
    return kind(d.get(key))

def setv(d, key, value):
    d[key] = value

def update(d, key, value):
    d.update({key: value})

def setdefault(d, key, value):
    return kind(d.setdefault(key, value))

def pop(d, key):
    return kind(d.pop(key))

def popitem(d):
    key, value = d.popitem()
    return key + ":" + kind(value)

def delete(d, key):
    del d[key]

def copy(d):
    return d.copy()

def merged(d):
    return {**d, "extra": 1}

def built(d):
    return dict(d)

def same(a, b):
    return a == b
