# tier: 6
# features: dbm, ndbm-oracle-library
# expect: stdout
# What the ndbm library itself decides (ndbm_basic.py covers the module): its name and the
# files it creates. run.py skips this test when x2's ndbm library differs from the oracle's.
import dbm
import dbm.ndbm
import os
import tempfile

with tempfile.TemporaryDirectory() as directory:
    os.chdir(directory)
    print(dbm.ndbm.library)
    with dbm.ndbm.open('db', 'c', 0o600) as db:
        db[b'key'] = b'value'
    print(sorted(os.listdir('.')), dbm.whichdb('db'))
    os.chdir('/')
