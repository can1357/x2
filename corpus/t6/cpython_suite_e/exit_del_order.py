# tier: 6
# features: gc, sys, cpython_suite
# expect: stdout
# At exit CPython finalizes the objects bound to module globals in global-name order, a
# referrer before what it refers to; what `sys` reaches it finalizes only after it cleared
# `sys`, so their output and errors are lost (test_sys
# test_sys_ignores_cleaning_up_user_data).
import subprocess
import sys

ORDER = """
class D:
    def __init__(self, name):
        self.name = name
    def __del__(self):
        print("del", self.name)
x = D("x1")
y = D("y")
z = D("z")
b = D("b")
z.peer = b
x = D("x2")
a = D("a")
"""
SYS = """
import struct, sys
class C:
    def __init__(self):
        self.pack = struct.pack
    def __del__(self):
        print("lost")
        self.pack("I", -42)
class D:
    def __del__(self):
        print("main global")
sys.x = C()
d = D()
print("end")
"""
for code in (ORDER, SYS):
    done = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True)
    print(done.returncode, repr(done.stdout), repr(done.stderr))
