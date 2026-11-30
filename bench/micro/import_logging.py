# Cold import: `logging`, which libraries import for paths a program may never take.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import logging

print(logging.getLevelName(logging.WARNING))
