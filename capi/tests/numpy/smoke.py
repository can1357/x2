"""numpy smoke test: run under x2 and under CPython with a PyPI numpy; outputs must match."""
import gc
import numpy as np

def show(label, func):
    try:
        value = func()
    except Exception as e:
        print(f"{label} !! {type(e).__name__}: {e}")
    else:
        print(f"{label} -> {value!r}")

a = np.arange(10)
show("version", lambda: np.__version__)
show("sum", lambda: a.sum())
show("double", lambda: (a * 2).tolist())
show("T shape", lambda: a.reshape(2, 5).T.shape)
show("dot", lambda: np.dot(a, a))
show("norm", lambda: np.linalg.norm(a))
show("dtype", lambda: (a.dtype, a.astype(np.float32).dtype, np.dtype("i2").str))
show("repr", lambda: repr(np.linspace(0, 1, 5)))
show("str2d", lambda: str(np.arange(6).reshape(2, 3)))
show("bool index", lambda: a[a % 3 == 0].tolist())
show("fancy", lambda: a[[1, 3, 5]].tolist())
show("slicing", lambda: a[::-3].tolist())
show("broadcast", lambda: (np.ones((2, 1)) + np.arange(3)).tolist())
show("ufunc", lambda: np.sqrt(np.array([4.0, 9.0])).tolist())
show("reduce", lambda: (np.add.reduce(a), np.maximum.accumulate([1, 3, 2]).tolist()))
show("matmul", lambda: (np.eye(2) @ np.array([[1, 2], [3, 4]])).tolist())
show("inv", lambda: np.round(np.linalg.inv(np.array([[2.0, 0], [0, 4]])), 6).tolist())
show("solve", lambda: np.linalg.solve(np.array([[3.0, 1], [1, 2]]), np.array([9.0, 8])).tolist())
show("eig", lambda: sorted(np.round(np.linalg.eigvals(np.array([[2.0, 0], [0, 3]])).real, 6).tolist()))
show("sort", lambda: np.sort(np.array([3, 1, 2])).tolist())
show("argsort", lambda: np.argsort(np.array([3.5, -1, 2])).tolist())
show("unique", lambda: np.unique([3, 1, 3, 2]).tolist())
show("where", lambda: np.where(a > 6, a, -1).tolist())
show("concat", lambda: np.concatenate([a[:2], a[-2:]]).tolist())
show("stack", lambda: np.stack([a[:2], a[2:4]]).shape)
show("mean/std", lambda: (np.mean(a), round(float(np.std(a)), 10)))
show("cumsum", lambda: np.cumsum(a).tolist())
show("float repr", lambda: (np.float64(0.1) + np.float64(0.2), np.float32(1.5)))
show("int scalar", lambda: (np.int64(7) // 2, type(np.int64(7) + 1).__name__))
show("complex", lambda: (np.array([1 + 2j]) * 2).tolist())
show("strings", lambda: np.array(["ab", "c"]).dtype.str)
show("object", lambda: np.array([1, "x", None], dtype=object).tolist())
show("structured", lambda: np.zeros(2, dtype=[("x", "i4"), ("y", "f8")]).tolist())
show("datetime", lambda: str(np.datetime64("2024-02-29") + np.timedelta64(1, "D")))
show("datetime item", lambda: np.datetime64("2024-02-29T10:00").item())
show("random", lambda: np.random.default_rng(42).integers(0, 100, 5).tolist())
show("random legacy", lambda: (np.random.seed(1), np.random.randint(0, 10, 3).tolist())[1])
show("fft", lambda: np.round(np.fft.fft([1.0, 0, 0, 0]).real, 6).tolist())
show("polyfit", lambda: np.round(np.polyfit([0, 1, 2], [1, 3, 5], 1), 6).tolist())
show("errors", lambda: np.array([1, 2]) + np.array([1, 2, 3]))
show("seterr", lambda: (np.seterr(divide="ignore"), (np.array([1.0]) / 0).tolist())[1])
show("buffer", lambda: memoryview(np.arange(3, dtype=np.int16)).tolist())
show("frombuffer", lambda: np.frombuffer(b"\x01\x00\x02\x00", dtype="<u2").tolist())
show("tobytes", lambda: np.array([1, 2], dtype="<i2").tobytes())
show("pickle", lambda: __import__("pickle").loads(__import__("pickle").dumps(a)).tolist())
show("copy", lambda: a.copy().flags["C_CONTIGUOUS"])
show("iter", lambda: [int(x) for x in np.nditer(np.arange(3))])
show("vectorize", lambda: np.vectorize(lambda x: x * 3)(np.arange(3)).tolist())
show("array_function", lambda: np.sum([1, 2, 3], keepdims=True).tolist())
show("subclass", lambda: type(np.ma.masked_array([1, 2], mask=[0, 1]).sum()).__name__)
show("printoptions", lambda: np.array2string(np.array([1.123456789]), precision=3))


def subinterpreter():
    """numpy refuses isolated subinterpreters (Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED)."""
    from concurrent import interpreters

    interp = interpreters.create()
    try:
        interp.exec("import numpy")
    except interpreters.ExecutionFailed as error:
        return error.excinfo.type.__name__, error.excinfo.msg.splitlines()[-1]
    finally:
        interp.close()
    return "imported"


show("subinterpreter", subinterpreter)


def scalar_identity(dtype, value):
    # These NumPy scalars have the same C layout as their Python base type.
    # The object array then owns their C references, even after Python drops
    # its locals. Reading an object slot must return the same scalar, not a copy.
    native = np.array([value, value], dtype=dtype)
    first, second = native[0], native[1]
    owned = np.empty(2, dtype=object)
    owned[0] = first
    owned[1] = second
    assert owned[0] is first and owned[1] is second
    identities = (id(first), id(second))
    del first, second
    gc.collect()
    first, second = owned[0], owned[1]
    assert type(first) is type(second) is dtype
    assert first == second and first is not second
    assert (id(first), id(second)) == identities
    assert owned[0] is first and owned[1] is second


scalar_identity(np.float64, 1.25)
scalar_identity(np.complex128, 1.25 + 2j)
print("scalar identity -> preserved")
