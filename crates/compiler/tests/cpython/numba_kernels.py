import math


# Stand-in for `numba.njit`, so the module imports without numba; `np`, `prange`,
# `literal_unroll` and `objmode` stay plain globals (the bytecode is the same `LOAD_GLOBAL`).
def njit(*args, **kwargs):
    if args and callable(args[0]):
        return args[0]
    return lambda function: function


@njit
def array_sum(a):
    total = 0.0
    for i in range(a.shape[0]):
        total += a[i]
    return total


@njit(cache=True)
def dot(a, b):
    acc = 0.0
    for i in range(len(a)):
        acc += a[i] * b[i]
    return acc


def matmul(a, b, out):
    n, k = a.shape
    m = b.shape[1]
    for i in range(n):
        for j in range(m):
            s = 0.0
            for p in range(k):
                s += a[i, p] * b[p, j]
            out[i, j] = s
    return out


@njit(parallel=True)
def parallel_scale(a, factor):
    out = np.empty_like(a)
    for i in prange(a.shape[0]):
        out[i] = a[i] * factor
    return out


def mean_std(a):
    n = a.size
    mean = a.sum() / n
    var = 0.0
    for x in a.flat:
        var += (x - mean) ** 2
    return mean, math.sqrt(var / n)


def clip_inplace(a, lo, hi):
    for i in range(a.shape[0]):
        if a[i] < lo:
            a[i] = lo
        elif a[i] > hi:
            a[i] = hi


def find_first(a, value):
    for i, x in enumerate(a):
        if x == value:
            return i
    return -1


def count_while(n):
    i = 0
    steps = 0
    while i < n:
        if i % 2 == 0:
            i += 3
        else:
            i += 1
        steps += 1
    return steps


def mandelbrot(x, y, max_iters):
    c = complex(x, y)
    z = 0.0j
    for i in range(max_iters):
        z = z * z + c
        if (z.real * z.real + z.imag * z.imag) >= 4:
            return i
    return 255


def stencil_2d(a, out):
    rows, cols = a.shape
    for i in range(1, rows - 1):
        for j in range(1, cols - 1):
            out[i, j] = 0.25 * (a[i - 1, j] + a[i + 1, j] + a[i, j - 1] + a[i, j + 1])
    return out


def cumulative(a):
    out = np.zeros(a.shape[0] + 1, dtype=np.float64)
    for i in range(a.shape[0]):
        out[i + 1] = out[i] + a[i]
    return out[1:]


def histogram(a, bins, lo, hi):
    counts = np.zeros(bins, np.int64)
    width = (hi - lo) / bins
    for x in a:
        if lo <= x < hi:
            counts[int((x - lo) / width)] += 1
    return counts


def tuple_return(a):
    lo = a[0]
    hi = a[0]
    for x in a[1:]:
        lo = min(lo, x)
        hi = max(hi, x)
    return lo, hi, hi - lo


def unroll_tuple(tup):
    acc = 0
    for item in literal_unroll(tup):
        acc += item
    return acc


def apply_closure(a, k):
    def scale(x):
        return x * k
    out = np.empty_like(a)
    for i in range(len(a)):
        out[i] = scale(a[i])
    return out


def call_helper(f, a):
    return f(a) + f(a[::-1])


def objmode_block(x):
    with objmode(y='float64'):
        y = float(np.median(x))
    return y + 1.0


def try_except_fallback(a, i):
    try:
        return a[i]
    except IndexError:
        return 0.0


def bubble_sort(a):
    n = len(a)
    for i in range(n):
        swapped = False
        for j in range(n - i - 1):
            if a[j] > a[j + 1]:
                a[j], a[j + 1] = a[j + 1], a[j]
                swapped = True
        if not swapped:
            break
    return a


def euclid_distance(p, q):
    s = 0.0
    for i in range(len(p)):
        d = p[i] - q[i]
        s += d * d
    return math.sqrt(s)


def boolean_mask(a, threshold):
    mask = a > threshold
    return a[mask], np.count_nonzero(mask)


def fibonacci(n):
    a, b = 0, 1
    for _ in range(n):
        a, b = b, a + b
    return a


def is_prime(n):
    if n < 2:
        return False
    i = 2
    while i * i <= n:
        if n % i == 0:
            return False
        i += 1
    return True


def gcd(a, b):
    while b:
        a, b = b, a % b
    return abs(a)


def softmax(x):
    m = np.max(x)
    e = np.exp(x - m)
    return e / e.sum()


def reduce_rows(a):
    out = np.empty(a.shape[0])
    for i in range(a.shape[0]):
        row = a[i]
        out[i] = row.sum() if row.size else np.nan
    return out


def kernel_with_defaults(a, scale=1.0, offset=0, *, clip=None):
    out = a * scale + offset
    if clip is not None:
        out = np.minimum(out, clip)
    return out


def string_format_error(a, n):
    if a.shape[0] != n:
        raise ValueError("expected %d elements, got %d" % (n, a.shape[0]))
    return a


def nested_loop_break(a, target):
    found = (-1, -1)
    for i in range(a.shape[0]):
        for j in range(a.shape[1]):
            if a[i, j] == target:
                found = (i, j)
                break
        else:
            continue
        break
    return found


def complex_math(z):
    return abs(z), z.conjugate(), math.atan2(z.imag, z.real), z ** 2


def random_walk(n, seed):
    np.random.seed(seed)
    pos = 0
    path = np.empty(n, np.int64)
    for i in range(n):
        pos += 1 if np.random.random() < 0.5 else -1
        path[i] = pos
    return path


def list_building(n):
    out = []
    for i in range(n):
        if i % 3:
            out.append(i * i)
    return out
