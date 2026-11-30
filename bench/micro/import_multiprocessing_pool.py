# Cold import: What `multiprocessing.Pool(1)` imports under `fork` (PLB's knucleotide, spectral-norm),
# without starting the pool.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import multiprocessing, multiprocessing.pool, multiprocessing.popen_fork, multiprocessing.resource_tracker, multiprocessing.synchronize

print(multiprocessing.pool.Pool.__name__, multiprocessing.popen_fork.Popen.method)
