# tier: 6
# features: sys_misc, sys, exit, print, repr, type
# expect: stdout
import sys
for code in [None, 0, 3, "stop"]:
    try:
        sys.exit(code)
    except SystemExit as e:
        print(type(e).__name__, repr(e.code))
