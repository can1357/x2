#!/usr/bin/env python3
"""Builds and runs Bun 1.4.4's Node-API fixtures against x2, Node and Bun.

    python3 napi/tools/fixtures.py build [--dest DIR]
    python3 napi/tools/fixtures.py run [--dest DIR] [--x2 PATH] [--only SUBSTRING]

`build` fetches `test/napi` (and the libuv headers its uv tests compile against) from Bun's
`bun-v1.4.4` tag into `target/napi-tests/bun`, then builds, as Bun's own harness does:

- every `node-napi-tests` addon whose `binding.gyp` is a plain target list with one
  compiler invocation against the Node headers (`node-napi-tests/harness.ts`
  `tryBuildFast`), the others with `node-gyp configure build --debug`;
- `napi-app` with `bun install` (its install script runs `node-gyp rebuild --debug`);
- the uv fixtures (`uv-stub-stuff/uv_impl.c`) against Bun's vendored libuv headers.

`run` runs each fixture under every available runtime and reports, per probe, whether x2
behaves as Node does:

- each `node-napi-tests` `*.js` test, from its suite directory (`bun run test_x/test.js`
  in Bun's harness): passing means exit code 0;
- each `checkSameOutput(name, args)` probe of `napi.test.ts`: `main.js name args` must
  print the same as under Node, with nothing on stderr and exit code 0.

The exit status is nonzero when any probe Node passes fails under x2.
"""

import argparse
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parents[2]
REF = "bun-v1.4.4"
PREFIXES = ("test/napi/", "src/jsc/bindings/libuv/", "src/runtime/napi/")
BUN = shutil.which("bun") or str(pathlib.Path.home() / ".bun" / "bin" / "bun")
NODE = shutil.which("node")


def fetch(dest: pathlib.Path) -> pathlib.Path:
    """Downloads the files under PREFIXES at REF into dest/bun (kept between runs)."""
    tree_path = dest / "tree.json"
    if not tree_path.exists():
        url = f"https://api.github.com/repos/oven-sh/bun/git/trees/{REF}?recursive=1"
        with urllib.request.urlopen(url) as response:
            tree_path.parent.mkdir(parents=True, exist_ok=True)
            tree_path.write_bytes(response.read())
    tree = json.loads(tree_path.read_text())
    base = dest / "bun"
    for entry in tree["tree"]:
        path = entry["path"]
        if entry["type"] != "blob" or not path.startswith(PREFIXES):
            continue
        target = base / path
        if target.exists():
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        url = f"https://raw.githubusercontent.com/oven-sh/bun/{REF}/{path}"
        with urllib.request.urlopen(url) as response:
            target.write_bytes(response.read())
    return base


def node_headers() -> pathlib.Path:
    """The Node headers: the running Node's own, else node-gyp's cache."""
    if NODE:
        include = pathlib.Path(os.path.realpath(NODE)).parent.parent / "include" / "node"
        if (include / "node_api.h").exists():
            return include
    caches = [pathlib.Path.home() / "Library" / "Caches" / "node-gyp", pathlib.Path.home() / ".cache" / "node-gyp"]
    for cache in caches:
        for version in sorted(cache.glob("*"), reverse=True):
            include = version / "include" / "node"
            if (include / "node_api.h").exists():
                return include
    sys.exit("no Node headers: install Node or run node-gyp once")


def simple_gyp(text: str):
    """The targets of a binding.gyp that is a plain target list (harness.ts's rule)."""
    lines = [line for line in text.splitlines() if not re.match(r"^\s*#", line)]
    source = "\n".join(lines).replace("'", '"')
    source = re.sub(r",(\s*[\]}])", r"\1", source)
    try:
        parsed = json.loads(source)
    except json.JSONDecodeError:
        return None
    if list(parsed) != ["targets"] or not parsed["targets"]:
        return None
    for target in parsed["targets"]:
        if set(target) - {"target_name", "sources", "defines"}:
            return None
        sources = target.get("sources", [])
        if not sources or not (all(s.endswith(".c") for s in sources) or all(s.endswith(".cc") for s in sources)):
            return None
    return parsed["targets"]


def link_flags():
    return ["-shared", "-fPIC"] + (["-undefined", "dynamic_lookup"] if sys.platform == "darwin" else [])


def compile_target(directory: pathlib.Path, target, include: pathlib.Path, out_dir: str = "Debug", extra=()):
    cxx = target["sources"][0].endswith(".cc")
    compiler = os.environ.get("CXX", "c++") if cxx else os.environ.get("CC", "cc")
    output = directory / "build" / out_dir / f"{target['target_name']}.node"
    output.parent.mkdir(parents=True, exist_ok=True)
    command = [
        compiler,
        *(["-std=gnu++20"] if cxx else []),
        *link_flags(),
        "-g",
        "-O0",
        f"-I{include}",
        f"-DNODE_GYP_MODULE_NAME={target['target_name']}",
        "-DBUILDING_NODE_EXTENSION",
        "-DDEBUG",
        "-D_DEBUG",
        *[f"-D{define}" for define in target.get("defines", [])],
        *extra,
        *target["sources"],
        "-o",
        str(output),
    ]
    subprocess.run(command, cwd=directory, check=True)


def node_gyp(directory: pathlib.Path):
    subprocess.run([BUN, "--bun", "x", "node-gyp@11", "configure", "build", "--debug"], cwd=directory, check=True)


def build(dest: pathlib.Path):
    base = fetch(dest)
    include = node_headers()
    suites = base / "test" / "napi" / "node-napi-tests" / "test"
    failures = []
    for gyp in sorted(suites.glob("*/*/binding.gyp")):
        directory = gyp.parent
        targets = simple_gyp(gyp.read_text())
        try:
            if targets is None:
                node_gyp(directory)
            else:
                for target in targets:
                    compile_target(directory, target, include)
        except subprocess.CalledProcessError:
            failures.append(str(directory.relative_to(base)))
    app = base / "test" / "napi" / "napi-app"
    try:
        subprocess.run([BUN, "install"], cwd=app, check=True)
    except subprocess.CalledProcessError:
        failures.append("napi-app")
    uv = base / "test" / "napi" / "uv-stub-stuff"
    libuv = base / "src" / "jsc" / "bindings" / "libuv"
    try:
        compile_target(uv, {"target_name": "uv_test", "sources": ["uv_impl.c"]}, include, "Release", [f"-I{libuv}", "-I."])
    except subprocess.CalledProcessError:
        failures.append("uv-stub-stuff")
    if failures:
        print("build failures:", *failures, sep="\n  ")
        sys.exit(1)


def run_one(command, cwd, timeout=120):
    try:
        done = subprocess.run(command, cwd=cwd, capture_output=True, text=True, timeout=timeout)
        return done.returncode, done.stdout, done.stderr
    except subprocess.TimeoutExpired:
        return "timeout", "", ""


def run(dest: pathlib.Path, x2: str, only: str):
    base = dest / "bun"
    runtimes = {"x2": [x2], "node": [NODE, "--expose-gc"] if NODE else None, "bun": [BUN] if os.path.exists(BUN) else None}
    runtimes = {name: command for name, command in runtimes.items() if command}
    regressions = []
    suites = base / "test" / "napi" / "node-napi-tests" / "test"
    print("node-napi-tests (exit code per runtime):")
    for test in sorted(suites.glob("*/*/*.js")):
        if not (test.parent / "binding.gyp").exists():
            continue
        name = f"{test.parent.parent.name}/{test.parent.name}/{test.name}"
        if only and only not in name:
            continue
        codes = {runtime: run_one([*command, f"{test.parent.name}/{test.name}"], test.parent.parent)[0] for runtime, command in runtimes.items()}
        print(f"  {name}: " + " ".join(f"{runtime}={code}" for runtime, code in codes.items()))
        if codes.get("node") == 0 and codes["x2"] != 0:
            regressions.append(name)
    app = base / "test" / "napi" / "napi-app"
    probes = re.findall(r'checkSameOutput\(\s*"([^"]+)"\s*,\s*(\[[^\]]*\]|"[^"]*"|`[^`]*`)', (base / "test" / "napi" / "napi.test.ts").read_text())
    print("napi.test.ts probes (x2 output vs node):")
    for test, args in probes:
        if only and only not in test:
            continue
        args = args.strip('"`') if args[0] in "\"`" else json.dumps(json.loads(args.replace("'", '"'))) if args.strip() != "[]" else "[]"
        results = {runtime: run_one([*command, str(app / "main.js"), test, args], app) for runtime, command in runtimes.items()}
        node = results.get("node")
        mine = results["x2"]
        same = node is not None and mine[0] == 0 and mine[2] == "" and mine[1].strip() == node[1].strip()
        print(f"  {test} {args}: {'same' if same else 'DIFFERENT'}")
        if not same and node is not None and node[0] == 0:
            regressions.append(f"napi-app {test} {args}")
            print("    node:", node[1].strip().replace("\n", "\n          "))
            print("    x2: ", mine[1].strip().replace("\n", "\n          "), mine[2].strip()[-2000:])
    if regressions:
        print(f"{len(regressions)} probes differ from Node:", *regressions, sep="\n  ")
        sys.exit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["build", "run"])
    parser.add_argument("--dest", type=pathlib.Path, default=ROOT / "target" / "napi-tests")
    parser.add_argument("--x2", default=str(ROOT / "target" / "release" / "x2"))
    parser.add_argument("--only", default="")
    options = parser.parse_args()
    if options.action == "build":
        build(options.dest)
    else:
        run(options.dest, options.x2, options.only)


if __name__ == "__main__":
    main()
