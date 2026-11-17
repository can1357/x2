"""Helpers for the marshal tests: compare two code objects field by field."""
import marshal

FIELDS = ('co_name', 'co_qualname', 'co_filename', 'co_firstlineno', 'co_flags',
          'co_argcount', 'co_posonlyargcount', 'co_kwonlyargcount', 'co_nlocals',
          'co_varnames', 'co_cellvars', 'co_freevars', 'co_names', 'co_code',
          'co_stacksize', 'co_linetable', 'co_exceptiontable')
CODE = type(compile('', '', 'exec'))


def same(left, right, path='<module>'):
    """Prints every field where the two trees differ; returns the number of code objects."""
    assert left is not right
    for field in FIELDS:
        if getattr(left, field) != getattr(right, field):
            print('differs', path, field)
    if list(left.co_positions()) != list(right.co_positions()):
        print('differs', path, 'positions')
    if len(left.co_consts) != len(right.co_consts):
        print('differs', path, 'co_consts length')
    count = 1
    for a, b in zip(left.co_consts, right.co_consts):
        if type(a) is CODE:
            count += same(a, b, path + '/' + a.co_name)
        elif type(a) is not type(b) or repr(a) != repr(b):
            print('constant differs', path, repr(a), repr(b))
    return count


def roundtrip(code, version=marshal.version):
    return marshal.loads(marshal.dumps(code, version))


def run(code):
    namespace = {'__name__': 'probe'}
    exec(code, namespace)
    return namespace
