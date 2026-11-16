# tier: 6
# features: math, math, domain_errors, print, type
# expect: stdout
import math
for f, args in [(math.sqrt, (-1,)), (math.log, (0,)), (math.acos, (2,)), (math.atanh, (1,)), (math.gamma, (0,)), (math.fmod, (1, 0)), (math.exp, (1000,))]:
    try:
        f(*args)
    except (ValueError, OverflowError) as e:
        print(f.__name__, type(e).__name__)
