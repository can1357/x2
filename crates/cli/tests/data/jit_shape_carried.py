# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_shape_carried.py.out

# Twenty values carried around one loop, some into each other: more than an x86-64 trace
# keeps in registers (the assembler shuffles no spill slots, LuaJIT's NYIPHI).
def run(count):
    v0 = v1 = v2 = v3 = v4 = v5 = v6 = v7 = v8 = v9 = v10 = v11 = v12 = v13 = v14 = v15 = v16 = v17 = v18 = v19 = 1
    for _ in range(count):
        v11 = (v14 ^ (v8 + 0)) & 4095
        v5 = (v7 + v18) & 4095
        v17 = (v10 + v0) & 4095
        v19 = (v0 + v17) & 4095
        v9 = v12
        v0 = (v0 + v16) & 4095
        v16 = (v14 ^ (v15 + 6)) & 4095
        v1 = (v7 + v11) & 4095
        v15 = v7
        v6 = (v0 ^ (v13 + 9)) & 4095
        v10 = (v3 ^ (v5 + 10)) & 4095
        v13 = (v9 ^ (v3 + 11)) & 4095
        v14 = v10
        v12 = v16
        v7 = v9
        v3 = (v16 ^ (v12 + 15)) & 4095
        v8 = (v1 + v15) & 4095
        v2 = (v12 ^ (v13 + 17)) & 4095
        v18 = (v5 ^ (v11 + 18)) & 4095
        v4 = v11
    return v0 * 1 + v1 * 2 + v2 * 3 + v3 * 4 + v4 * 5 + v5 * 6 + v6 * 7 + v7 * 8 + v8 * 9 + v9 * 10 + v10 * 11 + v11 * 12 + v12 * 13 + v13 * 14 + v14 * 15 + v15 * 16 + v16 * 17 + v17 * 18 + v18 * 19 + v19 * 20
print(run(20000))
