# tier: 2
# features: exceptions, oserror
# expect: stdout
for errno in [2, 13, 17, 21, 99999]:
    e = OSError(errno, "message")
    print(errno, type(e).__name__, e.errno, e.strerror, str(e))
e = OSError(2, "No such file", "path.txt")
print(type(e).__name__, e.filename, str(e))
class MyOS(OSError):
    pass
print(type(MyOS(2, "x")).__name__)
print(OSError("just one").errno, OSError().args)
print(type(FileNotFoundError(13, "x")).__name__)
