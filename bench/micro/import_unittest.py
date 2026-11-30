# Cold import: `unittest`.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import unittest

print(unittest.TestCase.__name__)
