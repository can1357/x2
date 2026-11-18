# tier: 7
# features: program, jit, int
# expect: stdout
# More ints carried around a loop than a backend has registers (14 on x86-64, 30 on arm64),
# growing through the immediate range (2**46) into wide (`i64`) values and on into big ints
# (2**63). The side traces for the wide and the big-int sums link back to the loop: such a link
# range-checks each wide value of its last snapshot and leaves through that snapshot when one
# is beyond the immediates. Every check has to come before the link's first store, because
# the stores reload spilled values into registers whose value is already in its slot; an exit
# taken between two stores restored a slot from such a register, and a raw wide word (read back
# as a float) was carried on.
def rotate14(n, seed):
    v00 = v01 = v02 = v03 = v04 = v05 = v06 = v07 = v08 = v09 = v10 = v11 = v12 = v13 = seed
    for _ in range(n):
        v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13 = v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v00 + v01
    return [v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13]

def rotate30(n, seed):
    v00 = v01 = v02 = v03 = v04 = v05 = v06 = v07 = v08 = v09 = v10 = v11 = v12 = v13 = v14 = v15 = v16 = v17 = v18 = v19 = v20 = v21 = v22 = v23 = v24 = v25 = v26 = v27 = v28 = v29 = seed
    for _ in range(n):
        v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29 = v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29, v00 + v01
    return [v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29]

def rotate30_down(n, seed):
    v00 = v01 = v02 = v03 = v04 = v05 = v06 = v07 = v08 = v09 = v10 = v11 = v12 = v13 = v14 = v15 = v16 = v17 = v18 = v19 = v20 = v21 = v22 = v23 = v24 = v25 = v26 = v27 = v28 = v29 = seed
    for _ in range(n):
        v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29 = v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29, v00 + v29 - 1
    return [v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v20, v21, v22, v23, v24, v25, v26, v27, v28, v29]

def rotate20_mixed(n, seed):
    v00 = v01 = v02 = v03 = v04 = v05 = v06 = v07 = v08 = v09 = v10 = v11 = v12 = v13 = v14 = v15 = v16 = v17 = v18 = v19 = seed
    for _ in range(n):
        v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19 = v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19, v00 + v10 + v19
    return [v00, v01, v02, v03, v04, v05, v06, v07, v08, v09, v10, v11, v12, v13, v14, v15, v16, v17, v18, v19]


def show(tag, values):
    kinds = sorted({type(v).__name__ for v in values})
    print(tag, kinds, sum(values) % 1000003, min(values).bit_length(), max(values).bit_length())


for n in (100, 700, 860, 900, 1500, 3000):
    show(f"rotate14 {n}", rotate14(n, 1))
for n in (500, 1500, 1900, 2000, 2300, 3000):
    show(f"rotate30 {n}", rotate30(n, 1))
for n in (300, 900, 1200, 2000):
    show(f"rotate30_down {n}", rotate30_down(n, -(1 << 40)))
for n in (100, 300, 500, 800):
    show(f"rotate20_mixed {n}", rotate20_mixed(n, 3))
