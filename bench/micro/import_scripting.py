# Cold import: The modules an ordinary script starts with.
# A cold-start row (corpus/tools/micro.py): each run is a fresh process.
import os, sys, re, json, collections, functools, itertools, typing, dataclasses, enum, pathlib, subprocess, logging, argparse, datetime

print(pathlib.PurePosixPath('a', 'b'), enum.Enum.__name__, datetime.date(2024, 1, 2).isoformat())
