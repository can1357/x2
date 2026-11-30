"""Leaf declarations of hashlib (ADR 0223): short-message constructors, updates and digests in
hot loops; long messages and other arguments take the generic calls."""

import hashlib


def digests(n):
    messages = [b"message %d" % i for i in range(64)]
    total = 0
    for i in range(n):
        total += len(hashlib.md5(messages[i % 64]).hexdigest())
        total += hashlib.sha256(messages[i % 64]).digest()[i % 32]
    return total


def running(n):
    h = hashlib.sha1()
    for i in range(n):
        h.update(b"chunk")
        if i % 500 == 0:
            h = h.copy()
    return h.hexdigest()


def outside_the_kinds():
    out = [hashlib.md5(b"x" * 5000).hexdigest(), hashlib.sha1(bytearray(b"abc")).hexdigest()]
    try:
        hashlib.md5("text")
    except TypeError as error:
        out.append(str(error))
    return out


print(digests(3000))
print(running(3000))
print(outside_the_kinds())
