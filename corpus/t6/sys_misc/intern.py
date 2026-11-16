# tier: 6
# features: sys_misc, sys, intern, print, type
# expect: stdout
import sys
s = "α" + "β"
t = sys.intern(s)
print(s == t, t == "αβ")
try:
    sys.intern(b"abc")
except TypeError as e:
    print(type(e).__name__)
