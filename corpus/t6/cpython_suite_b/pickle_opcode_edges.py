# tier: 6
# features: pickle, cpython_suite
# expect: stdout
# _pickle's INT opcode gives a bool only for the exact spellings 00/01 (gh-135241), and
# APPENDS/ADDITEMS look up extend/append/add even with no items (test_pickle.test_bad_types).
import pickle

for data in [b'I00\n.', b'I01\n.', b'I+0\n.', b'I 0\n.', b'I010\n.', b'I-01\n.', b'I1\n.']:
    value = pickle.loads(data)
    print(data, type(value).__name__, value)

for data in [b']Na.', b'NNa.', b'](Ne.', b'N(Ne.', b'N(e.', b'\x8f(N\x90.', b'N(N\x90.',
             b'N(\x90.', b'}NNs.', b'NNNs.', b'N(u.', b'}(]Nu.']:
    try:
        print(data, pickle.loads(data))
    except Exception as e:
        print(data, type(e).__name__)

# BINFLOAT after an empty MARK can append straight to an exact list; a prior
# integer or a nested fence changes the target. A small tuple can't cross MARK.
f = b'G?\xf4\0\0\0\0\0\0'
assert pickle.loads(b'](' + f * 3 + b'e.') == [1.25] * 3
assert pickle.loads(b'](K\x03' + f + b'e.') == [3, 1.25]
for malformed in (b']((' + f + b'e.', b'K\x01(K\x02\x86.'):
    try:
        pickle.loads(malformed)
    except pickle.UnpicklingError as exc:
        assert str(exc) == 'unexpected MARK found'
    else:
        raise AssertionError(malformed)
twins = pickle.loads(b'K\x01K\x02\x86\x94h\x00\x86.')
assert twins[0] == (1, 2) and twins[0] is twins[1]
# Mixed widths, a tuple narrower than the run (the first atom remains live),
# and a tuple wider than the run (a prior memoized object supplies its prefix).
assert pickle.loads(b'K\x02M\x00\x01J\xff\xff\xff\xff\x87.') == (2, 256, -1)
assert pickle.loads(b'K\x02\x88N\x86\x86.') == (2, (True, None))
assert pickle.loads(b']\x94h\x00K\x07\x87.')[0:2] == ([], [])
