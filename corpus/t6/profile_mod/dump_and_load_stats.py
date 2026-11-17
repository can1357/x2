# tier: 6
# features: profile, pstats, marshal
# expect: stdout
import io, marshal, os, profile, pstats, tempfile
def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)
def work():
    return [fib(n) for n in range(6)]
profiler = profile.Profile()
print(profiler.runcall(work))
with tempfile.TemporaryDirectory() as root:
    path = os.path.join(root, 'out.pstats')
    profiler.dump_stats(path)
    with open(path, 'rb') as file:
        raw = marshal.load(file)
    stats = pstats.Stats(path, stream=io.StringIO())
mine = sorted((name, counts[0], counts[1]) for (file, line, name), counts in stats.stats.items()
              if file == __file__)
print(mine)
print(len(raw) == len(stats.stats), all(len(key) == 3 for key in raw))
print(stats.total_calls >= 26, stats.prim_calls >= 7)
callers = stats.stats[(__file__, fib.__code__.co_firstlineno, 'fib')][4]
print(sorted((name, counts) for (file, line, name), counts in callers.items()))
script = profile.Profile()
script.runctx(compile('total = sum(fib(n) for n in range(4))', 'script.py', 'exec'),
              {'fib': fib}, None)
with tempfile.TemporaryDirectory() as root:
    path = os.path.join(root, 'script.pstats')
    script.dump_stats(path)
    loaded = pstats.Stats(path, stream=io.StringIO())
codes = [name for (file, line, name) in loaded.stats if not isinstance(name, str)]
print([(type(code).__name__, code.co_name, code.co_filename) for code in codes])
print(sorted(name for (file, line, name) in loaded.stats if file == 'script.py'))
loaded.sort_stats('calls').print_stats(0)
