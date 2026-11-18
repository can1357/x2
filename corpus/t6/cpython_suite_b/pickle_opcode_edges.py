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
