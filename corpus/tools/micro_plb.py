"""Prepare the Programming Language Benchmarks Python and JavaScript suites for the micro runner."""

import hashlib
import subprocess
import sys
import tempfile
from http.client import HTTPException
from pathlib import Path
from urllib.request import urlopen

import oracle
from micro_worker import LANGS, Program

REV = "ad18b203dd1769724f4eea94fc3ac1e99f6593e0"
SOURCE = f"https://raw.githubusercontent.com/hanabi1224/Programming-Language-Benchmarks/{REV}/bench/algorithm"
CACHE = oracle.ROOT / "target" / "corpus-cache" / "plb" / REV
FASTA_SIZE = "250000"
FASTA_INPUT = f"{FASTA_SIZE}_in"
# The first timing input of each problem in bench.yaml.
INPUTS = {
    "binarytrees": "15",
    "coro-prime-sieve": "1000",
    "edigits": "100000",
    "fasta": FASTA_SIZE,
    "helloworld": "QwQ",
    "http-server": "500",
    "json-serde": "sample 5000",
    "knucleotide": FASTA_INPUT,
    "lru": "100 500000",
    "merkletrees": "15",
    "nbody": "500000",
    "nsieve": "10",
    "pidigits": "4000",
    "regex-redux": FASTA_INPUT,
    "secp256k1": "500",
    "spectral-norm": "2000",
}
# Each language's source stems per problem, from bench_python.yaml and bench_javascript.yaml (run
# by node there; PLB's TypeScript programs target deno).
SOURCES = {
    "py": {
        "binarytrees": ("1",),
        "coro-prime-sieve": ("1",),
        "edigits": ("1",),
        "fasta": ("1", "5-m"),
        "helloworld": ("1",),
        "http-server": ("1",),
        "json-serde": ("1",),
        "knucleotide": ("3",),
        "lru": ("1", "2"),
        "merkletrees": ("1",),
        "nbody": ("1", "2"),
        "nsieve": ("1", "2"),
        "pidigits": ("4",),
        "regex-redux": ("1",),
        "secp256k1": ("1",),
        "spectral-norm": ("8",),
    },
    "js": {
        "binarytrees": ("1",),
        "coro-prime-sieve": ("1",),
        "edigits": ("1",),
        "helloworld": ("1",),
        "http-server": ("1",),
        "json-serde": ("1",),
        "lru": ("1", "2"),
        "merkletrees": ("1",),
        "nbody": ("6",),
        "pidigits": ("3",),
        "secp256k1": ("1",),
        "spectral-norm": ("6",),
    },
}
# Match upstream's Linux fork behavior: knucleotide's pool inherits an in-memory sequence.
FORK = {("fasta", "5-m"), ("knucleotide", "3"), ("spectral-norm", "8")}


def _save(path: Path, data: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as staging:
        temporary = Path(staging) / path.name
        temporary.write_bytes(data)
        temporary.replace(path)


def _fetch(relative: str) -> Path:
    path = CACHE / relative
    if not path.is_file():
        url = f"{SOURCE}/{relative}"
        try:
            with urlopen(url, timeout=30) as response:
                _save(path, response.read())
        except (OSError, HTTPException) as error:
            oracle.die(f"cannot prepare {url}: {error}")
    return path


def _fasta_input() -> Path:
    path = CACHE / FASTA_INPUT
    if not path.is_file():
        # The upstream generator reproduces this member of the 75 MiB knucleotide/in.zip.
        generator = _fetch("fasta/1.py")
        try:
            data = subprocess.check_output([sys.executable, str(generator), FASTA_SIZE],
                                           env=oracle.child_env(), timeout=30)
            if hashlib.sha256(data).hexdigest() != "c79f4de8054a37bd3f114db149fdd548d25dbeeebe91bdf26049b08b68dbcafe":
                oracle.die(f"generated {FASTA_INPUT} does not match the upstream fixture")
            _save(path, data)
        except (OSError, subprocess.SubprocessError) as error:
            oracle.die(f"cannot prepare {FASTA_INPUT}: {error}")
    return path


def programs(names: list[str], langs: list[str]) -> list[Program]:
    """Select problems (or problem/variant) in each of ``langs`` that has them, all of them when
    ``names`` is empty, preparing only their sources and inputs."""
    if missing := [lang for lang in langs if lang not in SOURCES]:
        oracle.die(f"--plb has no {', '.join(missing)} programs; it has {', '.join(SOURCES)}")
    requests = [] if names else [(lang, problem, stems) for lang in langs for problem, stems in SOURCES[lang].items()]
    for name in names:
        found = []
        for lang in langs:
            problem, slash, variant = name.removesuffix(LANGS[lang][0]).partition("/")
            stems = tuple(stem for stem in SOURCES[lang].get(problem, ()) if not slash or stem == variant)
            if stems:
                found.append((lang, problem, stems))
        if not found:
            known = sorted({problem for lang in langs for problem in SOURCES[lang]})
            oracle.die(f"unknown --plb program {name!r}; choose from {', '.join(known)}")
        requests += found

    selected = []
    for lang, problem, stems in requests:
        arguments = INPUTS[problem]
        args = tuple(arguments.split())
        if arguments == FASTA_INPUT:
            args = (str(_fasta_input()),)
        elif problem == "json-serde":
            _fetch(f"{problem}/{args[0]}.json")
        env = {}
        if problem == "edigits":
            env["PYTHONINTMAXSTRDIGITS"] = "0"
        elif problem == "http-server":
            env["no_proxy"] = "localhost"
        several = len(SOURCES[lang][problem]) > 1
        for stem in stems:
            path = _fetch(f"{problem}/{stem}{LANGS[lang][0]}")
            label = f"{problem}/{stem}" if several else problem
            selected.append(Program(label, path, args=args, cwd=path.parent, env=env,
                                    fork_workers=(problem, stem) in FORK,
                                    fresh_worker=problem == "http-server"))
    return selected
