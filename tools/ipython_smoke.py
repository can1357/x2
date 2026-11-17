"""Run IPython sessions under x2 and under the oracle and compare their output.

Usage: python3 tools/ipython_smoke.py [--x2 X2] [--venv DIR] [--keep] [SESSION ...]

The sessions are `tools/ipython/NN-name.in`: lines piped into
`-m IPython --colors=nocolor --no-banner --simple-prompt --HistoryManager.enabled=False`, run
in name order, each interpreter with its own working directory and `IPYTHONDIR`. IPython's
persistent history saves through a thread, which x2 does not have (docs/ipython-status.md),
so both interpreters keep history in memory: within a session it works the same. IPython and
its dependencies are installed for the oracle into `--venv` (created with uv on first use;
network access required) and put on x2's path with `PYTHONPATH`. Outputs are compared after
masking addresses, timings, `<ipython-input-…>` hashes and the working directories. Exit
status 1 when a session differs. See docs/ipython-status.md.
"""

import argparse
import difflib
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SESSIONS = ROOT / "tools" / "ipython"
IPYTHON_VERSION = "9.18.1"
TIMEOUT = 300


def oracle_version() -> str:
    return (ROOT / "corpus" / "ORACLE").read_text().strip()


def ensure_venv(venv: Path) -> Path:
    """The venv's Python, creating the venv and installing IPython when missing."""
    python = venv / "bin" / "python"
    if not python.exists():
        subprocess.run(["uv", "venv", "--python", oracle_version(), str(venv)], check=True)
    probe = subprocess.run(
        [str(python), "-c", "import IPython; print(IPython.__version__)"],
        capture_output=True,
        text=True,
    )
    if probe.stdout.strip() != IPYTHON_VERSION:
        subprocess.run(
            ["uv", "pip", "install", f"ipython=={IPYTHON_VERSION}"],
            check=True,
            env={**os.environ, "VIRTUAL_ENV": str(venv)},
        )
    return python


def site_packages(python: Path) -> str:
    return subprocess.run(
        [str(python), "-c", "import sysconfig; print(sysconfig.get_path('purelib'))"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


def normalize(text: str, cwd: Path) -> str:
    # The resolved path (`/private/var/…` on macOS) contains the given one: replace it first.
    for directory in sorted({str(cwd), str(cwd.resolve())}, key=len, reverse=True):
        text = text.replace(directory, "<CWD>")
    text = re.sub(r"0x[0-9a-f]+", "0xADDR", text)
    text = re.sub(r"\b\d+(\.\d+)?(e[+-]?\d+)? ?(ns|μs|us|ms|s)\b", "T", text)
    text = re.sub(r"<ipython-input-\d+-[0-9a-f]+>", "<ipython-input>", text)
    return text


def run_sessions(command: list[str], env: dict, sessions: list[Path], work: Path) -> dict:
    """Runs every session in order under `command`; returns normalized outputs by name."""
    cwd = work / "cwd"
    cwd.mkdir(parents=True)
    env = {**env, "IPYTHONDIR": str(work / "ipython"), "HOME": str(work), "TERM": "dumb"}
    outputs = {}
    for session in sessions:
        args = [
            *command,
            "-m",
            "IPython",
            "--colors=nocolor",
            "--no-banner",
            "--simple-prompt",
            "--HistoryManager.enabled=False",
        ]
        with session.open("rb") as stdin:
            try:
                done = subprocess.run(
                    args, stdin=stdin, capture_output=True, cwd=cwd, env=env, timeout=TIMEOUT
                )
                text = (done.stdout + done.stderr).decode("utf-8", "replace")
                text += f"\n[exit status {done.returncode}]\n"
            except subprocess.TimeoutExpired:
                text = f"[timed out after {TIMEOUT} s]\n"
        outputs[session.name] = normalize(text, cwd)
    return outputs


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--x2", default=str(ROOT / "target" / "release" / "x2"))
    parser.add_argument("--venv", default=str(ROOT / "target" / "ipython" / "venv"))
    parser.add_argument("--keep", action="store_true", help="keep the working directories")
    parser.add_argument("sessions", nargs="*", help="session names (default: all)")
    options = parser.parse_args()
    python = ensure_venv(Path(options.venv).resolve())
    sessions = sorted(SESSIONS.glob("*.in"))
    if options.sessions:
        sessions = [s for s in sessions if s.stem in options.sessions or s.name in options.sessions]
    base_env = {k: v for k, v in os.environ.items() if not k.startswith("PYTHON")}
    base_env.pop("NO_COLOR", None)
    work = Path(tempfile.mkdtemp(prefix="x2-ipython-"))
    try:
        oracle = run_sessions([str(python)], base_env, sessions, work / "oracle")
        x2_env = {**base_env, "PYTHONPATH": site_packages(python)}
        x2 = run_sessions([str(Path(options.x2).resolve())], x2_env, sessions, work / "x2")
    finally:
        if options.keep:
            print(f"working directories kept in {work}")
        else:
            shutil.rmtree(work, ignore_errors=True)
    differing = 0
    for session in sessions:
        expected, actual = oracle[session.name], x2[session.name]
        if expected == actual:
            print(f"same     {session.name}")
            continue
        differing += 1
        print(f"DIFFERS  {session.name}")
        sys.stdout.writelines(
            difflib.unified_diff(
                expected.splitlines(keepends=True),
                actual.splitlines(keepends=True),
                f"oracle/{session.name}",
                f"x2/{session.name}",
            )
        )
    print(f"ipython-smoke sessions={len(sessions)} differing={differing}")
    return 1 if differing else 0


if __name__ == "__main__":
    sys.exit(main())
