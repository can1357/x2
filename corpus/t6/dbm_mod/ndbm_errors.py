# tier: 6
# features: dbm, exceptions
# expect: stdout
# _dbm argument checks, closed databases and read-only stores, with CPython's messages.
import _dbm
import os
import tempfile


def attempt(label, action):
    try:
        result = action()
    except Exception as error:
        print(label, type(error).__name__, error, getattr(error, 'errno', None), getattr(error, 'filename', None))
    else:
        print(label, 'ok', result if isinstance(result, (bytes, int, bool, str, type(None), list)) else type(result).__name__)


with tempfile.TemporaryDirectory() as directory:
    os.chdir(directory)
    attempt('missing', lambda: _dbm.open('nosuch', 'r'))
    attempt('bad flag', lambda: _dbm.open('x', 'q'))
    attempt('int flag', lambda: _dbm.open('x', 1))
    attempt('int name', lambda: _dbm.open(1))
    attempt('nul flag', lambda: _dbm.open('x', 'r\0'))
    attempt('keyword', lambda: _dbm.open(filename='x'))
    attempt('arity', lambda: _dbm.open('x', 'r', 1, 2))
    attempt('bytes name', lambda: _dbm.open(b'bx', 'c').close())
    db = _dbm.open('x', 'c')
    attempt('new', lambda: type(db)())
    attempt('int key', lambda: db.__setitem__(1, 'b'))
    attempt('int value', lambda: db.__setitem__('a', 1))
    attempt('bytearray key', lambda: db.__setitem__(bytearray(b'q'), b'1'))
    db['a'] = 'b'
    attempt('get int', lambda: db[1])
    attempt('get bytearray', lambda: db[bytearray(b'a')])
    attempt('missing key', lambda: db['zz'])
    attempt('surrogate', lambda: db['\udc80'])
    attempt('contains int', lambda: 1 in db)
    attempt('get()', lambda: db.get())
    attempt('get keyword', lambda: db.get('a', default=1))
    attempt('get 3', lambda: db.setdefault('a', 'b', 'c'))
    attempt('setdefault int', lambda: db.setdefault('k', 5))
    attempt('keys arg', lambda: db.keys(1))
    attempt('clear arg', lambda: db.clear(1))
    attempt('iter', lambda: iter(db))
    attempt('del missing', lambda: db.__delitem__('nope'))
    attempt('exit', lambda: db.__exit__(1, 2, 3))
    for name, action in [('len', len), ('bool', bool), ('get', lambda d: d['a']),
                         ('set', lambda d: d.__setitem__('a', 'b')), ('keys', lambda d: d.keys()),
                         ('in', lambda d: 'a' in d), ('close', lambda d: d.close())]:
        attempt('closed ' + name, lambda: action(db))
    ro = _dbm.open('x', 'r')
    attempt('read-only set', lambda: ro.__setitem__('a', 'b'))
    attempt('read-only del', lambda: ro.__delitem__('a'))
    ro.close()
    os.chdir('/')
