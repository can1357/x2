# tier: 6
# features: dbm
# expect: stdout
# dbm.ndbm over the C library's ndbm: store, fetch, keys, length, get/setdefault, reopen.
import dbm
import dbm.ndbm
import os
import tempfile

with tempfile.TemporaryDirectory() as directory:
    os.chdir(directory)
    print(dbm.ndbm.library, dbm.ndbm.error.__mro__[1].__name__)
    with dbm.ndbm.open('db', 'c', 0o600) as db:
        print(type(db).__module__, type(db).__name__, len(db), bool(db))
        db[b'alpha'] = b'1'
        db['beta'] = '2'
        db['\xe9t\xe9'] = b'\x00\xff'
        db[memoryview(b'gamma').tobytes()] = b''
        print(len(db), bool(db), sorted(db.keys()))
        print(db['alpha'], db[b'beta'], db['\xe9t\xe9'], db[b'gamma'])
        print('alpha' in db, b'beta' in db, 'delta' in db)
        print(db.get('alpha'), db.get('delta'), db.get('delta', 5), db.get(b'beta', 0))
        print(db.setdefault('delta'), db.setdefault('epsilon', 'v'), db['epsilon'], db.setdefault('alpha', 'x'))
        del db['beta']
        print(sorted(db.keys()), len(db))
    print(sorted(os.listdir('.')), dbm.whichdb('db'))
    db = dbm.open('db', 'r')
    print(type(db).__name__, sorted(db.keys()), db['alpha'])
    db.close()
    with dbm.ndbm.open('db', 'w') as db:
        db.clear()
        print(len(db), bool(db), db.keys())
    with dbm.ndbm.open('db', 'n') as db:
        db['k'] = 'v' * 1000
        print(len(db['k']))
    os.chdir('/')
