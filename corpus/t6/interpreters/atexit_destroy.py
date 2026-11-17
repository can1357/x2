# tier: 6
# features: py315, interpreters
# expect: stdout
import sys

import _interpreters as I

interp = I.create()
I.exec(interp, '''
import atexit, sys
def goodbye():
    sys.stdout.write('sub atexit\\n')
    sys.stdout.flush()
atexit.register(goodbye)
sys.stdout.write('sub ran\\n')
sys.stdout.flush()
''')
print('before destroy')
sys.stdout.flush()
I.destroy(interp)
print('after destroy')
sys.stdout.flush()
nested = I.create()
I.exec(nested, '''
import _interpreters as J, sys
inner = J.create()
J.exec(inner, "import sys; sys.stdout.write('inner\\\\n'); sys.stdout.flush()")
J.destroy(inner)
sys.stdout.write(str(len(J.list_all())) + '\\n')
sys.stdout.flush()
''')
I.destroy(nested)
print(I.list_all())
