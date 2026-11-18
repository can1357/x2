# tier: 6
# features: py315, interpreters, imp
# expect: stdout
# _imp._override_multi_interp_extensions_check in a subinterpreter: returns the previous
# override; 1 refuses incompatible extensions even in a legacy interpreter, -1 allows them
# in an isolated one, 0 follows the interpreter's configuration.
import _imp
import _interpreters
script = '''
import _imp, sys
print([_imp._override_multi_interp_extensions_check(value) for value in (1, -1, 0, 0)])
def attempt(name, override):
    previous = _imp._override_multi_interp_extensions_check(override)
    try:
        __import__(name)
        outcome = 'loaded'
    except ImportError as e:
        outcome = 'ImportError: %s' % e
    finally:
        _imp._override_multi_interp_extensions_check(previous)
        sys.modules.pop(name, None)
    print(' ', name, override, outcome)
for name in ('_suggestions', 'faulthandler', '_tracemalloc'):
    for override in (0, 1, -1, 0):
        attempt(name, override)
sys.stdout.flush()
'''
for kind in ('legacy', 'isolated'):
    interp = _interpreters.create(kind)
    print(kind, flush=True)
    print(kind, _interpreters.exec(interp, script), flush=True)
    _interpreters.destroy(interp)
for value in (1, 0):
    try:
        _imp._override_multi_interp_extensions_check(value)
    except RuntimeError as e:
        print('RuntimeError', e)
