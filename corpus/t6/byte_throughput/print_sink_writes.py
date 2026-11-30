# tier: 6
# features: io, print
# expect: stdout
import io

# print() formats exact str, int, float, bool and None arguments without str(): each piece
# must still reach a sink with a Python write as its own call, in CPython's order.
class Recorder:
    def __init__(self):
        self.calls = []
    def write(self, text):
        self.calls.append(text)
        return len(text)
    def flush(self):
        self.calls.append("<flush>")

class Name(str):
    __str__ = lambda self: "name:" + str.__str__(self)
class Count(int):
    __str__ = lambda self: "count"

class Noisy:
    def __init__(self, log):
        self.log = log
    def __str__(self):
        self.log.append("<str>")
        return "noisy"

VALUES = [0, -7, 2**60 - 1, -(2**60), 2**70, -(2**70), 1.5, -0.0, 1e16, 1e-5, 1e300,
          -2.2250738585072014e-308, float("inf"), float("-inf"), float("nan"), True, False,
          None, "", "text", "tab\tline\nend\r", "caf\xe9"]
rec = Recorder()
for value in VALUES:
    print(value, file=rec)
    print(value, value, sep="|", end=";", file=rec)
print(file=rec)
print(sep="x", end="", file=rec)
print(1, "a", 2.5, None, True, sep="", file=rec)
print(1, "a", sep="\t", end="\n\n", file=rec, flush=True)
print(Noisy(rec.calls), 1, Noisy(rec.calls), file=rec)
print(Name("n"), Count(3), file=rec)
print(len(rec.calls), rec.calls)

# StringIO sinks: the default newline, translating ones, after a seek, a shadowing write.
for newline in ("\n", None, "", "\r\n"):
    sio = io.StringIO(newline=newline)
    for value in VALUES:
        print("v", value, value, sep="\r\n" if newline == "" else ",", file=sio)
    print(repr(sio.getvalue()))
sio = io.StringIO("0123456789")
print(1, 2, file=sio)
sio.seek(2)
print(3, file=sio, end="")
print(repr(sio.getvalue()), sio.tell())
sio = io.StringIO()
seen = []
sio.write = seen.append
print(4, "x", None, file=sio)
print(seen, repr(sio.getvalue()))
