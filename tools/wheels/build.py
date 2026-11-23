#!/usr/bin/env python3
"""Build x2 wheels for the packages pinned in tools/wheels/packages.toml and publish the ones that
pass their smoke test into a static PEP 503 index.

    python3.15 tools/wheels/build.py [--only NAME ...] [--force] [--jobs N] [--no-oracle]
                                     [--x2 PATH] [--keep-work]

Runs under the host Python (the oracle, python3.15); x2 does the builds. For each package:

 1. a clean x2 venv runs `pip wheel --no-deps --no-binary NAME NAME==VERSION` (build isolation on,
    the wheelhouse as an extra index so build dependencies such as numpy come from it,
    MACOSX_DEPLOYMENT_TARGET=11.0, the package's config settings and environment);
 2. `delocate-wheel` (host tools venv) copies the non-system dylibs it links into the wheel. The
    platform tag rises to what those dylibs need, and a wheel whose tag ends up above the build's
    deployment target fails: Homebrew's dylibs need the running macOS, so the libraries a wheel
    carries are built from source first (`deps`, into target/wheelhouse/deps, for macOS 11.0);
 3. a fresh x2 venv installs the repaired wheel (dependencies from PyPI or the wheelhouse) and
    runs the package's smoke snippet; unless --no-oracle, the oracle runs the same snippet with
    the PyPI wheel in a host venv and the two outputs must match (the diff goes to
    target/wheelhouse/logs/<project>.oracle.diff);
 4. a passing wheel is published into target/wheelhouse/simple/<normalized-name>/, and the index
    (simple/index.html, simple/<project>/index.html with #sha256= and data-requires-python) and
    target/wheelhouse/report.json are rewritten.

Packages whose pinned version is already published are skipped unless --force; a package whose
`needs` are not published fails without building. Packages built with PyO3 (`rust = true`) need
the patched PyO3 in target/scratch/pyo3-x2/cargo-config.toml: the snippet is the config.toml of
the builds' own CARGO_HOME (target/wheelhouse/cargo-home, so the user's ~/.cargo/config.toml does
not apply), the wheel is checked to contain the patched PyO3 (see pyo3_problem), and without the
snippet the package is reported `blocked: pyo3-x2`; such packages are built after all others.

Work directories live outside the repository (cargo would otherwise take x2's own Cargo.toml
for the workspace of every Rust sdist): $TMPDIR/x2-wheelhouse/<project>/, removed after a
published build unless --keep-work; logs in target/wheelhouse/logs/<project>.log.
"""

import argparse
import concurrent.futures
import hashlib
import html
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import tomllib
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent.parent
PACKAGES = Path(__file__).resolve().parent / "packages.toml"
PATCHES = Path(__file__).resolve().parent / "patches"
WHEELHOUSE = ROOT / "target" / "wheelhouse"
SIMPLE = WHEELHOUSE / "simple"
REPORT = WHEELHOUSE / "report.json"
WORK = Path(tempfile.gettempdir()) / "x2-wheelhouse"
PYO3_PATCH = ROOT / "target" / "scratch" / "pyo3-x2" / "cargo-config.toml"
DEPS = WHEELHOUSE / "deps"
BREW = Path("/opt/homebrew")
DEPLOYMENT_TARGET = "11.0"
DELOCATE_VERSION = "0.13.0"
RUST_TOOLCHAIN = "stable"
LOCK = threading.Lock()
DEPS_LOCK = threading.Lock()
# the crates the patch replaces (pyo3-async-runtimes and the like only use their API)
PYO3_CRATES = "pyo3(?:-ffi|-build-config|-macros-backend|-macros)?"


def normalize(name):
    return re.sub(r"[-_.]+", "-", name).lower()


def load_packages():
    """The packages, and the source-built libraries (`[[dep]]`) by name."""
    with open(PACKAGES, "rb") as f:
        data = tomllib.load(f)
    return data["package"], {dep["name"]: dep for dep in data.get("dep", [])}


def run(cmd, log, env=None, cwd=None, timeout=None):
    """Run cmd with its output appended to the log; return (exit status, that output)."""
    with open(log, "a") as f:
        f.write(f"\n$ {' '.join(str(c) for c in cmd)}\n")
        f.flush()
        start = f.tell()
        try:
            status = subprocess.run(cmd, stdout=f, stderr=subprocess.STDOUT, env=env, cwd=cwd,
                                    timeout=timeout).returncode
        except subprocess.TimeoutExpired:
            status = "timeout"
    with open(log, errors="replace") as f:
        f.seek(start)
        return status, f.read()


def base_env(work):
    """The caller's environment minus Python, pip, cargo and rustc settings; temporary files in
    the work directory."""
    env = {k: v for k, v in os.environ.items()
           if not k.startswith(("PIP_", "VIRTUAL_ENV", "PYTHON", "CONDA", "MACOSX_", "CARGO_",
                                "RUSTC", "RUSTFLAGS", "RUSTDOCFLAGS"))}
    env["PATH"] = f"{BREW}/bin:{env.get('PATH', '/usr/bin:/bin')}"
    env["TMPDIR"] = str(work / "tmp")
    env["PIP_DISABLE_PIP_VERSION_CHECK"] = "1"
    env["CARGO_HOME"] = str(cargo_home())
    # build tools a setup.py `cargo install`s (ddtrace's dedup_headers)
    env["PATH"] = f"{cargo_home() / 'bin'}:{env['PATH']}"
    # stable Rust, also over a rust-toolchain.toml pin (the default toolchain may be a nightly,
    # which ddtrace's dependencies do not compile with)
    env["RUSTUP_TOOLCHAIN"] = RUST_TOOLCHAIN
    return env


def cargo_home():
    """The builds' CARGO_HOME: its config.toml is the PyO3 patch (when there is one) and nothing
    of the user's ~/.cargo/config.toml (rustc wrappers, nightly-only flags) applies."""
    home = WHEELHOUSE / "cargo-home"
    config = home / "config.toml"
    with LOCK:
        home.mkdir(parents=True, exist_ok=True)
        text = PYO3_PATCH.read_text() if PYO3_PATCH.exists() else ""
        if not config.exists() or config.read_text() != text:
            config.write_text(text)
    return home


def x2_env(work, pkg):
    env = base_env(work)
    env["MACOSX_DEPLOYMENT_TARGET"] = DEPLOYMENT_TARGET
    env["PIP_EXTRA_INDEX_URL"] = SIMPLE.as_uri()
    env["PIP_PREFER_BINARY"] = "1"
    fields = {"brew": str(BREW), "work": str(work), "root": str(ROOT), "deps": str(DEPS)}
    if pkg.get("deps"):
        env.update(deps_search_env())
    for key, value in pkg.get("env", {}).items():
        env[key] = value.format_map(fields)
    path = [entry.format_map(fields) for entry in pkg.get("path", [])]
    if pkg.get("cargo_unlocked"):
        path.insert(0, str(unlocked_cargo(work, env)))
    env["PATH"] = os.pathsep.join([*path, env["PATH"]])
    return env


def unlocked_cargo(work, env):
    """A directory holding a `cargo` that drops --locked: the PyO3 [patch] changes Cargo.lock,
    which `cargo build --locked` refuses. It runs the toolchain's cargo itself (`rustup which`),
    not the first other `cargo` on PATH, which may be a shim that finds this one again."""
    shim = work / "cargo-unlocked"
    shim.mkdir(exist_ok=True)
    real = subprocess.run(["rustup", "which", "cargo"], env=env, capture_output=True, text=True,
                          check=True).stdout.strip()
    cargo = shim / "cargo"
    cargo.write_text("#!/bin/sh\n"
                     'for a do shift; [ "$a" = --locked ] || set -- "$@" "$a"; done\n'
                     f'exec "{real}" "$@"\n')
    cargo.chmod(0o755)
    return shim


def ensure_brew(formulas, log):
    with LOCK:
        for formula in formulas:
            if subprocess.run([BREW / "bin/brew", "list", "--versions", formula],
                              capture_output=True).returncode != 0:
                run([BREW / "bin/brew", "install", formula], log)


def deps_search_env():
    """Builds that use source-built libraries find them in DEPS, and Homebrew's copies not at
    all: those are built for the running macOS and would raise the wheel's platform tag."""
    return {"PKG_CONFIG_LIBDIR": f"{DEPS}/lib/pkgconfig", "CMAKE_PREFIX_PATH": str(DEPS),
            "CMAKE_IGNORE_PREFIX_PATH": str(BREW)}


def ensure_deps(names, deps, log):
    """Build the named `[[dep]]` libraries (and theirs, first) into DEPS unless already there."""
    order = []

    def visit(name):
        if name not in order:
            for need in deps[name].get("needs", []):
                visit(need)
            order.append(name)

    for name in names:
        visit(name)
    if not order:
        return
    with DEPS_LOCK:
        for name in order:
            dep = deps[name]
            stamp = DEPS / ".stamps" / f"{name}-{dep['version']}"
            if not stamp.exists():
                build_dep(dep, log)
                stamp.parent.mkdir(parents=True, exist_ok=True)
                stamp.touch()


def build_dep(dep, log):
    """Build one library from its source release with the wheels' deployment target, as shared
    libraries with absolute install names (delocate copies them into the wheels)."""
    work = WORK / "_deps" / f"{dep['name']}-{dep['version']}"
    shutil.rmtree(work, ignore_errors=True)
    (work / "tmp").mkdir(parents=True)
    archive = fetch(dep["url"], dep["sha256"], work / Path(dep["url"]).name)
    source = extract(archive, work / "src")
    if "patches" in dep:
        patches = dep["patches"]
        found = fetch(patches["url"], patches["sha256"], work / Path(patches["url"]).name)
        root = extract(found, work / "patches")
        for name in patches["apply"]:
            status, output = run(["patch", "-p1", "-i", root / name], log, cwd=source)
            if status != 0:
                raise Failure("deps", f"{dep['name']}: {name}: {diagnose(output)}")
    source = source / dep.get("source_subdir", "")
    env = base_env(work)
    env.update(deps_search_env(), MACOSX_DEPLOYMENT_TARGET=DEPLOYMENT_TARGET,
               CPPFLAGS=f"-I{DEPS}/include", LDFLAGS=f"-L{DEPS}/lib")
    jobs = str(os.cpu_count())
    if dep["build"] == "cmake":
        steps = [["cmake", "-S", source, "-B", work / "build", "-DCMAKE_BUILD_TYPE=Release",
                  f"-DCMAKE_INSTALL_PREFIX={DEPS}", f"-DCMAKE_INSTALL_NAME_DIR={DEPS}/lib",
                  f"-DCMAKE_OSX_DEPLOYMENT_TARGET={DEPLOYMENT_TARGET}",
                  "-DCMAKE_POLICY_VERSION_MINIMUM=3.5", "-DBUILD_SHARED_LIBS=ON",
                  *dep.get("args", [])],
                 ["cmake", "--build", work / "build", "-j", jobs],
                 ["cmake", "--install", work / "build"]]
    else:
        steps = [[f"./{dep.get('configure', 'configure')}", f"--prefix={DEPS}",
                  *dep.get("args", [])],
                 ["make", "-j", jobs],
                 ["make", dep.get("install_target", "install")]]
    for step in steps:
        status, output = run(step, log, env=env, cwd=source)
        if status != 0:
            raise Failure("deps", f"{dep['name']} {dep['version']}: {diagnose(output)}")
    shutil.rmtree(work, ignore_errors=True)


def fetch(url, digest, dest):
    with urllib.request.urlopen(url) as response:
        data = response.read()
    if hashlib.sha256(data).hexdigest() != digest:
        raise Failure("fetch", f"{url}: sha256 mismatch")
    dest.write_bytes(data)
    return dest


def extract(archive, dest):
    """Unpack a source archive; return its single top-level directory."""
    if archive.suffix == ".zip":
        with zipfile.ZipFile(archive) as z:
            z.extractall(dest)
    else:
        with tarfile.open(archive) as t:
            t.extractall(dest, filter="data")
    (top,) = dest.iterdir()
    return top


def source_tree(pkg, work, log, env):
    """The package's sdist, unpacked, with its `patches` (unified diffs below
    tools/wheels/patches, applied with `patch -p1`) and, for a `rust` package, every Cargo.lock
    that pins an older release of a patched PyO3 line moved to the patched release (cargo keeps
    a locked registry version over a [patch] of a newer one: snowflake-connector-python locks
    pyo3 0.29.0, the patch is 0.29.3)."""
    name, version = pkg["name"], pkg["version"]
    with urllib.request.urlopen(f"https://pypi.org/pypi/{name}/{version}/json") as response:
        sdist = next(u for u in json.load(response)["urls"] if u["packagetype"] == "sdist")
    archive = fetch(sdist["url"], sdist["digests"]["sha256"], work / sdist["filename"])
    source = extract(archive, work / "src")
    for patch in pkg.get("patches", []):
        status, output = run(["patch", "-p1", "--forward", "--input", PATCHES / patch], log,
                             cwd=source)
        if status != 0:
            raise Failure("build", f"patch {patch} does not apply: {diagnose(output)}")
    if pkg.get("rust"):
        update_pyo3_locks(source, log, env)
    return source


def update_pyo3_locks(source, log, env):
    """Moves every Cargo.lock below `source` that pins an older release of a patched PyO3 line
    to the patched release (see source_tree)."""
    patched = patched_versions()
    for lock in source.rglob("Cargo.lock"):
        if "target" in lock.relative_to(source).parts or not (lock.parent / "Cargo.toml").exists():
            continue
        with open(lock, "rb") as f:
            locked = tomllib.load(f).get("package", [])
        stale = [f"{crate['name']}@{crate['version']}" for crate in locked
                 if crate.get("source", "").startswith("registry+")
                 and any(v != crate["version"] and v.split(".")[:2] ==
                         crate["version"].split(".")[:2] for v in patched.get(crate["name"], ()))]
        if stale:
            # unlocked, cargo resolves them to the [patch] (CARGO_HOME's config)
            cmd = ["cargo", "update", "--manifest-path", lock.parent / "Cargo.toml"]
            status, output = run([*cmd, *(a for spec in stale for a in ("-p", spec))], log,
                                 env=env, cwd=lock.parent)
            if status != 0:
                raise Failure("build", f"cargo update {' '.join(stale)}: {diagnose(output)}")


def patched_versions():
    """Crate name -> the versions the PyO3 patch provides."""
    with open(PYO3_PATCH, "rb") as f:
        patch = tomllib.load(f).get("patch", {}).get("crates-io", {})
    versions = {}
    for key, entry in patch.items():
        with open(Path(entry["path"]) / "Cargo.toml", "rb") as f:
            version = tomllib.load(f)["package"]["version"]
        versions.setdefault(entry.get("package", key), []).append(version)
    return versions


def tools_python():
    """The host venv holding delocate."""
    venv = WHEELHOUSE / "tools"
    python = venv / "bin" / "python"
    if not (venv / "bin" / "delocate-wheel").exists():
        subprocess.run([sys.executable, "-m", "venv", "--clear", venv], check=True)
        subprocess.run([python, "-m", "pip", "install", "-q", f"delocate=={DELOCATE_VERSION}"],
                       check=True)
    return venv / "bin"


def diagnose(output):
    """A one-line cause for a failed stage, from its output."""
    patterns = [
        (r"symbol not found in flat namespace '_?(\w+)'", "x2 C-API gap: missing symbol {}"),
        (r"Symbol not found: _?(\w+)", "x2 C-API gap: missing symbol {}"),
        (r"(?:implicit declaration of function|use of undeclared identifier) '(\w+)'",
         "x2 C-API gap: {} not declared by capi/include"),
        (r"no member named '(\w+)' in '([^']+)'", "x2 C-API gap: no member {} in {}"),
        (r"fatal error: '((?:internal/)?pycore_[^']+)' file not found",
         "x2 C-API gap: CPython internal header {} (not in capi/include)"),
        (r"fatal error: '([^']+)' file not found", "missing header {} (system library?)"),
        (r"(pg_config executable not found)", "missing system library: libpq ({})"),
        (r"Dependency \"?([\w.+-]+)\"? not found", "missing system library: {}"),
        (r"Could NOT find (\w+)", "missing system library: {}"),
        (r"ld: library '([^']+)' not found", "missing system library: {}"),
        (r"(\S+ v[\d.]+ does not support X2)", "{} (its build script accepts CPython and PyPy only)"),
        (r"(panicked at .*)", "{}"),
        (r"Fatal Python error: (.*)", "x2 crash: {}"),
        (r"(has overflowed its stack)", "x2 crash: stack overflow"),
        (r"(cannot update the lock file) .* because --locked was passed",
         "{}: cargo --locked refuses the PyO3 [patch] (set cargo_unlocked)"),
        (r"(Segmentation fault|Abort trap|Bus error|signal \d+)", "x2 crash: {}"),
        (r"^\s*(\w*Error: .*)$", "{}"),
        (r"^(error: .*)$", "{}"),
    ]
    for pattern, text in patterns:
        found = re.findall(pattern, output, re.M)
        if found:
            groups = found[-1] if pattern.startswith(r"^\s*(\w*Error") else found[0]
            groups = groups if isinstance(groups, tuple) else (groups,)
            return text.format(*(g.strip()[:200] for g in groups))
    lines = [line for line in output.strip().splitlines() if line.strip()]
    return lines[-1][:200] if lines else "no output"


def pyo3_problem(output, wheel=None, rust=False):
    """Why a build's PyO3 crates are not the patched ones, or None if they are (or it has none).

    Two witnesses: cargo's `Compiling pyo3* vX (SOURCE)` lines (a path source is the patch; some
    backends swallow cargo's output) and the source paths rustc embeds in the extensions' panic
    locations (registry/src/…/pyo3-X versus pyo3-x2/pyo3-X). Either showing an unpatched PyO3
    is a failure; a `rust` package also needs one of them to show the patched one. The patch
    covers two PyO3 lines, so cargo always reports one of them unused: that is not a failure."""
    crates = re.findall(rf"Compiling ({PYO3_CRATES}) v([\w.+-]+)(?: \(([^)]*)\))?", output)
    unpatched = {f"{name} {version}" for name, version, source in crates
                 if not source.startswith("/")}
    patched = any(source.startswith("/") for _, _, source in crates)
    if wheel is not None:
        with zipfile.ZipFile(wheel) as z:
            for member in z.namelist():
                if member.endswith((".so", ".dylib")):
                    data = z.read(member)
                    unpatched.update(m[0].decode() for m in re.findall(
                        rf"registry/src/[^/\x00]+/(({PYO3_CRATES})-\d+\.\d+\.\d+)".encode(), data))
                    patched = patched or b"/pyo3-x2/pyo3-" in data
    if unpatched:
        return f"blocked: pyo3-x2 (built unpatched {', '.join(sorted(unpatched))})"
    if rust and not patched:
        return "blocked: pyo3-x2 (neither cargo's output nor the binary shows the patched PyO3)"
    return None


def requires_python(wheel):
    """The wheel's Requires-Python metadata, or None."""
    with zipfile.ZipFile(wheel) as z:
        name = next(n for n in z.namelist() if n.endswith(".dist-info/METADATA"))
        headers = z.read(name).decode().split("\n\n", 1)[0]
    found = re.search(r"^Requires-Python: (.*)$", headers, re.M)
    return found.group(1).strip() if found else None


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_index():
    SIMPLE.mkdir(parents=True, exist_ok=True)
    projects = sorted(p for p in SIMPLE.iterdir() if p.is_dir() and any(p.glob("*.whl")))
    links = [f'    <a href="{p.name}/">{p.name}</a><br/>' for p in projects]
    (SIMPLE / "index.html").write_text(page("Simple index", links))
    for project in projects:
        links = []
        for wheel in sorted(project.glob("*.whl")):
            requires = requires_python(wheel)
            attr = f' data-requires-python="{html.escape(requires)}"' if requires else ""
            links.append(f'    <a href="{wheel.name}#sha256={sha256(wheel)}"{attr}>'
                         f"{wheel.name}</a><br/>")
        (project / "index.html").write_text(page(f"Links for {project.name}", links))


def page(title, links):
    return ("<!DOCTYPE html>\n<html>\n  <head>\n    <meta name=\"pypi:repository-version\" "
            f"content=\"1.0\">\n    <title>{title}</title>\n  </head>\n  <body>\n"
            f"    <h1>{title}</h1>\n" + "\n".join(links) + "\n  </body>\n</html>\n")


def load_report():
    return json.loads(REPORT.read_text()) if REPORT.exists() else {}


def record(name, entry):
    with LOCK:
        report = load_report()
        report[name] = entry
        REPORT.write_text(json.dumps(dict(sorted(report.items())), indent=2) + "\n")


def publish(wheel, name, version):
    """Copy the wheel into the index, replacing any earlier wheel of this version."""
    project = SIMPLE / normalize(name)
    with LOCK:
        project.mkdir(parents=True, exist_ok=True)
        remove_version(project, name, version)
        shutil.copy2(wheel, project / wheel.name)
        write_index()
    return project / wheel.name


def withdraw(name, version):
    """Remove the index's wheels of this version (a rebuild of it failed)."""
    project = SIMPLE / normalize(name)
    with LOCK:
        if project.is_dir() and remove_version(project, name, version):
            if not any(project.glob("*.whl")):
                shutil.rmtree(project)
            write_index()


def remove_version(project, name, version):
    prefix = f"{re.sub(r'[-_.]+', '_', name).lower()}-{version}-"
    old = [w for w in project.glob("*.whl") if w.name.lower().startswith(prefix)]
    for wheel in old:
        wheel.unlink()
    return old


def is_published(name, version=None):
    """Whether the report shows the wheel of this version (or of any, if None) in the index."""
    entry = load_report().get(normalize(name), {})
    return (entry.get("status") == "published"
            and (version is None or entry.get("version") == version)
            and (SIMPLE / normalize(name) / (entry.get("wheel") or "-")).exists())


def make_venv(python, path, log, env):
    status, output = run([python, "-m", "venv", "--clear", path], log, env=env)
    if status != 0:
        raise Failure("venv", diagnose(output))
    return path / "bin" / "python"


class Failure(Exception):
    def __init__(self, stage, cause):
        super().__init__(f"{stage}: {cause}")
        self.stage = stage
        self.cause = cause


def build_wheel(pkg, work, log, x2):
    name, version = pkg["name"], pkg["version"]
    env = x2_env(work, pkg)
    # the patch (CARGO_HOME's config.toml) also covers PyO3 build or runtime dependencies built
    # from source, such as pyarrow's libcst
    if pkg.get("rust") and not PYO3_PATCH.exists():
        raise Failure("build", "blocked: pyo3-x2 (no target/scratch/pyo3-x2/cargo-config.toml)")
    from_source = pkg.get("rust") or pkg.get("patches")
    target = source_tree(pkg, work, log, env) if from_source else f"{name}=={version}"
    python = make_venv(x2, work / "build-venv", log, env)
    cmd = [python, "-m", "pip", "wheel", "-v", "--no-deps", "--no-cache-dir", "--no-binary", name,
           "-w", work / "dist", target]
    for setting in pkg.get("config_settings", []):
        cmd += ["--config-settings", setting]
    status, output = run(cmd, log, env=env, cwd=work, timeout=pkg.get("timeout", 4 * 3600))
    if status != 0:
        raise Failure("build", diagnose(output) if status != "timeout" else "build timed out")
    wheels = list((work / "dist").glob("*.whl"))
    if len(wheels) != 1:
        raise Failure("build", f"expected one wheel, found {[w.name for w in wheels]}")
    if "-x2315-" not in wheels[0].name:
        raise Failure("build", f"wheel is not tagged for x2: {wheels[0].name}")
    # a non-PyO3 package's log may show PyO3 build dependencies (pyarrow's libcst): only its
    # binaries count
    rust = pkg.get("rust", False)
    problem = pyo3_problem(output if rust else "", wheels[0], rust)
    if problem:
        raise Failure("build", problem)
    return wheels[0]


def repair(wheel, work, log, target):
    """delocate-wheel; the bundled libraries must not need a newer macOS than the build's
    deployment target (delocate raises the platform tag to what they need)."""
    env = base_env(work)
    out = work / "repaired"
    status, output = run([tools_python() / "delocate-wheel", "-v", "--require-archs", "arm64",
                          "-w", out, wheel], log, env=env)
    if status != 0:
        raise Failure("repair", diagnose(output))
    wheels = list(out.glob("*.whl"))
    if len(wheels) != 1:
        raise Failure("repair", f"expected one wheel, found {[w.name for w in wheels]}")
    needed = re.search(r"macosx_(\d+)_(\d+)_", wheels[0].name)
    if tuple(map(int, needed.groups())) > tuple(map(int, target.split("."))):
        raise Failure("repair", f"bundled libraries need macOS {'.'.join(needed.groups())}, "
                                f"not {target}: {wheels[0].name}")
    return wheels[0]


def smoke(pkg, wheel, work, log, x2):
    """Install the wheel into a fresh x2 venv and run the snippet there; return its stdout."""
    env = x2_env(work, pkg)
    python = make_venv(x2, work / "smoke-venv", log, env)
    cmd = [python, "-m", "pip", "install", "-v", "--prefer-binary", wheel,
           *pkg.get("smoke_requires", [])]
    status, output = run(cmd, log, env=env, cwd=work)
    if status != 0:
        raise Failure("install", diagnose(output))
    problem = pyo3_problem(output)
    if problem:
        raise Failure("install", problem)
    return run_snippet(python, pkg, work / "smoke-x2", log, env)


def run_snippet(python, pkg, cwd, log, env):
    cwd.mkdir(exist_ok=True)
    (cwd / "smoke.py").write_text(pkg["smoke"])
    env = dict(env, PYTHONHASHSEED="0", MPLBACKEND="Agg")
    with open(log, "a") as f:
        f.write(f"\n$ {python} smoke.py   (in {cwd})\n")
    try:
        result = subprocess.run([python, "smoke.py"], cwd=cwd, env=env, capture_output=True,
                                text=True, errors="replace", timeout=pkg.get("smoke_timeout", 900))
    except subprocess.TimeoutExpired:
        raise Failure("smoke", "smoke test timed out")
    with open(log, "a") as f:
        f.write(result.stdout + result.stderr + f"[exit {result.returncode}]\n")
    if result.returncode != 0:
        cause = diagnose(result.stderr + result.stdout)
        if result.returncode < 0 and not cause.startswith("x2 crash"):
            cause = f"x2 crash: signal {-result.returncode} ({cause})"
        raise Failure("smoke", cause)
    return result.stdout


def oracle(pkg, work, log):
    """The snippet's stdout on the oracle with the PyPI wheel, or None if that cannot run."""
    env = base_env(work)
    python = work / "oracle-venv" / "bin" / "python"
    if run([sys.executable, "-m", "venv", "--clear", python.parent.parent], log, env=env)[0] != 0:
        return None
    cmd = [python, "-m", "pip", "install", "--only-binary", pkg["name"],
           f"{pkg['name']}=={pkg['version']}", *pkg.get("smoke_requires", [])]
    if run(cmd, log, env=env)[0] != 0:
        return None
    try:
        return run_snippet(python, pkg, work / "smoke-oracle", log, env)
    except Failure:
        return None


def build_package(pkg, args):
    name, version = pkg["name"], pkg["version"]
    project = normalize(name)
    work = WORK / project
    log = WHEELHOUSE / "logs" / f"{project}.log"
    shutil.rmtree(work, ignore_errors=True)
    (work / "tmp").mkdir(parents=True)
    log.parent.mkdir(parents=True, exist_ok=True)
    log.write_text(f"{name}=={version}  {time.strftime('%Y-%m-%d %H:%M:%S')}\n")
    entry = {"name": name, "version": version, "wheel": None, "sha256": None,
             "build_seconds": None, "smoke": "not run", "oracle": "not run", "status": "failed",
             "cause": None, "log": str(log.relative_to(WHEELHOUSE))}
    if pkg.get("brew"):
        entry["brew"] = pkg["brew"]
    start = time.monotonic()
    try:
        missing = [n for n in pkg.get("needs", []) if not is_published(n)]
        if missing:
            raise Failure("build", f"needs {', '.join(missing)}: not published")
        ensure_brew(pkg.get("brew", []), log)
        ensure_deps(pkg.get("deps", []), args.deps, log)
        wheel = build_wheel(pkg, work, log, args.x2)
        entry["build_seconds"] = round(time.monotonic() - start)
        wheel = repair(wheel, work, log, x2_env(work, pkg)["MACOSX_DEPLOYMENT_TARGET"])
        entry["smoke"] = "failed"
        output = smoke(pkg, wheel, work, log, args.x2)
        entry["smoke"] = "passed"
        if not args.no_oracle:
            expected = oracle(pkg, work, log)
            entry["oracle"] = ("unavailable" if expected is None
                               else "match" if expected == output else "mismatch")
            diff = log.parent / f"{project}.oracle.diff"
            diff.unlink(missing_ok=True)
            if expected is not None and expected != output:
                diff.write_text(f"--- oracle\n{expected}\n--- x2\n{output}")
                entry["smoke"] = "failed"
                raise Failure("smoke", f"output differs from the oracle's (logs/{diff.name})")
        published = publish(wheel, name, version)
        entry.update(status="published", wheel=published.name, sha256=sha256(published))
    except Failure as failure:
        entry["cause"] = f"{failure.stage}: {failure.cause}"
        if failure.cause.startswith("blocked:"):
            entry.update(status="blocked", cause=failure.cause)
        if entry["build_seconds"] is None:
            entry["build_seconds"] = round(time.monotonic() - start)
    except Exception as error:  # a builder bug or an OS error: report it, keep building the rest
        entry["cause"] = f"builder error: {error!r}"
    if entry["status"] != "published":
        withdraw(name, version)
    record(project, entry)
    if entry["status"] == "published" and not args.keep_work:
        shutil.rmtree(work, ignore_errors=True)
    print(f"{name}=={version}: {entry['status']}"
          f"{' (' + entry['cause'] + ')' if entry['cause'] else ''}"
          f" [{entry['build_seconds']}s, smoke {entry['smoke']}, oracle {entry['oracle']}]",
          flush=True)
    return entry


def schedule(packages, args):
    """Build the packages, at most args.jobs at a time, each after the packages it needs."""
    names = {normalize(p["name"]) for p in packages}
    done = set()
    pending = list(packages)
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        running = {}
        while pending or running:
            for pkg in list(pending):
                if len(running) >= args.jobs:
                    break
                needs = {normalize(n) for n in pkg.get("needs", [])} & names
                if needs <= done:
                    pending.remove(pkg)
                    running[pool.submit(build_package, pkg, args)] = normalize(pkg["name"])
            finished, _ = concurrent.futures.wait(
                running, return_when=concurrent.futures.FIRST_COMPLETED)
            for future in finished:
                done.add(running.pop(future))
                future.result()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--only", nargs="+", metavar="NAME", help="build only these packages")
    parser.add_argument("--force", action="store_true", help="rebuild published versions")
    parser.add_argument("--jobs", type=int, default=1, help="packages built at once (default 1)")
    parser.add_argument("--no-oracle", action="store_true",
                        help="skip running the smoke snippets on the oracle")
    parser.add_argument("--keep-work", action="store_true",
                        help="keep the work directories of published builds")
    parser.add_argument("--x2", type=Path, default=ROOT / "target" / "release" / "x2")
    args = parser.parse_args()
    packages, args.deps = load_packages()
    if args.only:
        wanted = {normalize(n) for n in args.only}
        unknown = wanted - {normalize(p["name"]) for p in packages}
        if unknown:
            parser.error(f"not in packages.toml: {', '.join(sorted(unknown))}")
        packages = [p for p in packages if normalize(p["name"]) in wanted]
    if not args.force:
        for pkg in packages:
            if is_published(pkg["name"], pkg["version"]):
                print(f"{pkg['name']}=={pkg['version']}: already published", flush=True)
        packages = [p for p in packages if not is_published(p["name"], p["version"])]
    # PyO3 packages last, so the patched PyO3 has as long as possible to appear
    packages.sort(key=lambda p: bool(p.get("rust")))
    write_index()
    tools_python()
    start = time.monotonic()
    schedule(packages, args)
    print(f"total: {round(time.monotonic() - start)}s", flush=True)


if __name__ == "__main__":
    main()
