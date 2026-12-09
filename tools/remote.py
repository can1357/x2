#!/usr/bin/env python3
"""Mirror this checkout's source to a build box and run commands there.

    tools/remote.py [options] [CMD ...]

Each call first syncs the checkout holding the current directory (git's tracked and untracked,
unignored files, plus --with paths) to the same absolute path on the host (paths under $HOME land
under the remote $HOME), then runs CMD there in the directory mirroring the local one, so absolute
paths such as <checkout>/bench/fib.py mean the same file on both machines.

Only content the host has never seen crosses the network: it keeps every file it receives in a
content-addressed store shared by all trees, so syncing a fresh ovnfs checkout costs its edits, not
the tree. Remote trees persist between calls, so cargo stays incremental there; a new tree starts as
a copy-on-write clone, target/ included, of the same repository's tree whose source is closest to
it (once no build is writing that one), so its first build recompiles only what differs.

CMD of several arguments runs as that exact argv; a single argument runs as a bash script. CMD gets
this process's stdin, stdout and stderr, and its exit status becomes this one's (255: ssh failed).
Killing this process kills CMD's process group on the host.

    tools/remote.py cargo build --release -p cli
    tools/remote.py 'cargo build --release -p cli && cargo x bench fib nbody'
    tools/remote.py --with target/hw.py python3 target/hw.py -n 3
    tools/remote.py --pull perf.data perf record -o perf.data target/release/x2 bench/fib.py
    tools/remote.py                     # sync only
    tools/remote.py --prune             # delete remote trees whose local checkout is gone

The next sync overwrites remote edits to synced files; files only the host has (target/, results,
--with paths after their call) stay until removed there. Host: -H, else $X2_REMOTE_HOST.
"""

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import select
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import time
import zlib

STATE = os.path.expanduser("~/.cache/x2-remote")  # host side: blobs/, trees/
MAX_FILE = 100 << 20  # larger files are skipped with a warning


# ---- framing: 8-byte big-endian length, then a zlib-compressed payload ----------------------------


def send(w, data):
    data = zlib.compress(data, 1)
    w.write(len(data).to_bytes(8, "big"))
    w.write(data)


def recv(r):
    n = int.from_bytes(read_exact(r, 8), "big")
    return zlib.decompress(read_exact(r, n))


def read_exact(r, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = r.read(n - len(buf))
        if not chunk:
            raise EOFError("connection closed mid-message")
        buf += chunk
    return bytes(buf)


def send_json(w, obj):
    send(w, json.dumps(obj, separators=(",", ":")).encode())
    w.flush()


def recv_json(r):
    return json.loads(recv(r))


def sha256(data):
    return hashlib.sha256(data).hexdigest()


def die(msg):
    print(f"remote: {msg}", file=sys.stderr)
    sys.exit(2)


# ---- host side ---------------------------------------------------------------------------------


def blob_path(h):
    return os.path.join(STATE, "blobs", h[:2], h[2:])


def tree_path(root):
    return os.path.join(STATE, "trees", sha256(root.encode())[:16])


def file_kind(st):
    if stat.S_ISLNK(st.st_mode):
        return "l"
    if stat.S_ISREG(st.st_mode):
        return "x" if st.st_mode & 0o100 else "f"
    return None


@contextlib.contextmanager
def flocked(path):
    with open(path, "a") as f:
        fcntl.flock(f, fcntl.LOCK_EX)
        yield


def hold_cargo(root, wait):
    """Take every cargo lock under root/target, so no build writes it while it is copied. Returns
    the open lock files (closing them releases the locks), or None when a build holds one and not
    wait."""
    paths = []
    for d, subdirs, names in os.walk(os.path.join(root, "target")):
        paths += [os.path.join(d, n) for n in names if n.startswith(".cargo") and n.endswith("lock")]
        if d.count(os.sep) - root.count(os.sep) >= 3:
            subdirs.clear()
    files = [open(p, "a") for p in paths]
    # Cargo takes several of these in its own order; trying them all without blocking and backing
    # off cannot deadlock against it.
    while True:
        held = []
        for f in files:
            try:
                fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                break
            held.append(f)
        if len(held) == len(files):
            return files
        for f in held:
            fcntl.flock(f, fcntl.LOCK_UN)
        if not wait:
            for f in files:
                f.close()
            return None
        time.sleep(0.5)


def load_tree(path):
    try:
        with open(path + ".json") as f:
            return json.load(f)
    except FileNotFoundError:
        return None


def save_tree(path, tree):
    with open(path + ".tmp", "w") as f:
        json.dump(tree, f, separators=(",", ":"))
    os.replace(path + ".tmp", path + ".json")


def new_tree(path, root, project, source, manifest):
    """Start the tree at root as a clone of the tree of the same project whose source differs from
    manifest in the fewest files (so the first build recompiles the fewest crates), waiting for a
    build running there; empty when the project has no tree yet."""
    tree = {"root": root, "source": source, "project": project, "digest": None, "used": 0, "files": {}}
    old = load_tree(path)
    if old and old.get("partial"):  # an interrupted clone; target/ may be half copied
        shutil.rmtree(root, ignore_errors=True)
    elif os.path.lexists(root) and not (os.path.isdir(root) and not os.listdir(root)):
        die(f"refusing to sync into {root}: it exists and tools/remote.py did not create it")
    os.makedirs(root, exist_ok=True)
    save_tree(path, {**tree, "partial": True})
    trees_dir = os.path.join(STATE, "trees")
    seeds = []
    for name in os.listdir(trees_dir):
        if name.endswith(".json"):
            with open(os.path.join(trees_dir, name)) as f:
                t = json.load(f)
            if t["project"] == project and t["root"] != root and not t.get("partial") and os.path.isdir(t["root"]):
                seeds.append(t)
    if not seeds:
        return tree

    def distance(t):
        files = t["files"]
        differ = sum(1 for rel, e in manifest.items() if (f := files.get(rel)) is None or f[:2] != e[:2])
        return differ + sum(1 for rel in files if rel not in manifest), -t["used"]

    seed = min(seeds, key=distance)
    if (locks := hold_cargo(seed["root"], wait=False)) is None:
        print(f"remote: waiting for the build in {seed['root']} to clone it", file=sys.stderr)
        locks = hold_cargo(seed["root"], wait=True)
    print(f"remote: cloning {seed['root']} into {root}", file=sys.stderr)
    try:
        subprocess.run(["cp", "-a", "--reflink=auto", seed["root"] + "/.", root], check=True)
    finally:
        for f in locks:
            f.close()
    # Read after the copy: a file the seed rewrote meanwhile no longer matches its entry's stat,
    # so the sync rewrites it from the store.
    tree["files"] = (load_tree(tree_path(seed["root"])) or tree)["files"]
    return tree


def materialize(root, rel, kind, h):
    dst = os.path.join(root, rel)
    if os.path.isdir(dst) and not os.path.islink(dst):
        shutil.rmtree(dst)
    os.makedirs(os.path.dirname(dst), exist_ok=True)
    tmp = dst + ".remote-tmp"
    with contextlib.suppress(FileNotFoundError):
        os.unlink(tmp)
    if kind == "l":
        with open(blob_path(h), "rb") as f:
            os.symlink(f.read(), tmp)
    else:
        shutil.copyfile(blob_path(h), tmp)
        os.chmod(tmp, 0o755 if kind == "x" else 0o644)
    # A fresh inode: processes still running the old file keep it, and the new mtime makes cargo
    # rebuild whatever depends on it.
    os.replace(tmp, dst)
    return os.lstat(dst)


def unlink(root, rel):
    """Remove root/rel, then the directories it leaves empty below root."""
    dst = os.path.join(root, rel)
    with contextlib.suppress(FileNotFoundError):
        os.unlink(dst)
    d = os.path.dirname(dst)
    with contextlib.suppress(OSError):  # the first non-empty directory ends it
        while d != root:
            os.rmdir(d)
            d = os.path.dirname(d)


def agent_sync():
    rd, wr = sys.stdin.buffer, sys.stdout.buffer
    req = recv_json(rd)
    root = os.path.expanduser(req["root"])
    for d in ("blobs", "trees"):
        os.makedirs(os.path.join(STATE, d), exist_ok=True)
    path = tree_path(root)
    with flocked(path + ".lock"):
        tree = load_tree(path)
        fresh = tree is None or tree.get("partial")
        manifest = req.get("manifest")
        if manifest is None and (fresh or req["digest"] != tree["digest"]):
            send_json(wr, {"need": "manifest"})
            manifest = recv_json(rd)["manifest"]
        if fresh:
            tree = new_tree(path, root, req["project"], req["source"], manifest)
        files = tree["files"]
        stale = set()
        for rel, (kind, _, _, size, mtime) in files.items():
            try:
                st = os.lstat(os.path.join(root, rel))
            except FileNotFoundError:
                stale.add(rel)
                continue
            if (file_kind(st), st.st_size, st.st_mtime_ns) != (kind, size, mtime):
                stale.add(rel)

        if req["digest"] == tree["digest"]:
            want = {rel: e[:3] for rel, e in files.items()}
        else:
            want = manifest
        changed = [r for r, e in want.items() if r in stale or r not in files or files[r][:2] != e[:2]]
        # A --with path is the host's once written: no later sync restores or deletes it (records
        # from before this rule still list some; they are dropped below, not unlinked).
        removed = [r for r in files if r not in want and not files[r][2]]
        missing = sorted({h for h in (want[r][1] for r in changed) if not os.path.exists(blob_path(h))})
        send_json(wr, {"missing": missing})

        received = 0
        for h in missing:
            data = recv(rd)
            if sha256(data) != h:
                die(f"blob {h} arrived corrupted")
            received += len(data)
            dst = blob_path(h)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            with open(dst + ".tmp", "wb") as f:
                f.write(data)
            os.replace(dst + ".tmp", dst)

        for rel in removed:
            unlink(root, rel)
            del files[rel]
        for rel in changed:
            kind, h, extra = want[rel]
            st = materialize(root, rel, kind, h)
            files[rel] = [kind, h, extra, st.st_size, st.st_mtime_ns]
        handed_over = [rel for rel, e in files.items() if e[2]]
        for rel in handed_over:
            del files[rel]
        # The record no longer holds the --with paths, so it no longer matches this digest; the
        # same request again rewrites them.
        digest = None if handed_over else req["digest"]
        tree["digest"], tree["used"], tree["source"] = digest, time.time(), req["source"]
        save_tree(path, tree)
    send_json(wr, {"changed": len(changed), "removed": len(removed), "blobs": len(missing), "bytes": received})


def agent_run(spec):
    cwd = os.path.expanduser(spec["cwd"])
    os.makedirs(cwd, exist_ok=True)  # the local cwd may be an unsynced (ignored) directory
    # Both forms keep the environment `ssh HOST CMD` gives (the login shell's, which ran this
    # agent): x2's build scripts rerun when PATH changes, so it must not depend on the form or
    # differ from plain ssh. A plain `bash -c` sources ~/.bashrc when stdin is a socket and
    # $BASH_ENV always, which prepend PATH again; a login bash adds /etc/profile.d, whose ccache
    # directory then sat between two copies of kache's compiler shims, and each shim ran the
    # other until kache gave up. The script's own children still get $BASH_ENV.
    env = dict(os.environ)
    if "script" in spec:
        bash_env = env.pop("BASH_ENV", None)
        restore = "" if bash_env is None else f"export BASH_ENV={shlex.quote(bash_env)}; "
        cmd = ["bash", "--norc", "--noprofile", "-c", restore + spec["script"]]
    else:
        cmd = spec["argv"]
    tty = spec["tty"]
    try:
        proc = subprocess.Popen(cmd, cwd=cwd, env=env, start_new_session=not tty)
    except OSError as e:
        print(f"remote: {e}", file=sys.stderr)
        return 127
    if not tty:
        # Without a pty nothing signals CMD when the client goes away, and a benchmark left running
        # skews every later one. Our stdout is the ssh channel: it reports an error once sshd
        # closes it, and then CMD's process group goes.
        poll = select.poll()
        poll.register(os.pidfd_open(proc.pid), select.POLLIN)
        poll.register(1, 0)
        while proc.poll() is None:
            if any(fd == 1 for fd, _ in poll.poll()):
                os.killpg(proc.pid, signal.SIGTERM)
                try:
                    proc.wait(5)
                except subprocess.TimeoutExpired:
                    os.killpg(proc.pid, signal.SIGKILL)
                break
    rc = proc.wait()
    return rc if rc >= 0 else 128 - rc


def agent_trees():
    trees_dir = os.path.join(STATE, "trees")
    out = []
    for name in sorted(os.listdir(trees_dir)) if os.path.isdir(trees_dir) else []:
        if name.endswith(".json"):
            with open(os.path.join(trees_dir, name)) as f:
                t = json.load(f)
            out.append({"root": t["root"], "source": t["source"], "used": t["used"]})
    json.dump(out, sys.stdout)


def agent_drop(roots):
    for root in roots:
        path = tree_path(root)
        with flocked(path + ".lock"):
            shutil.rmtree(root, ignore_errors=True)
            os.unlink(path + ".json")
        os.unlink(path + ".lock")


def agent(args):
    verb = args[0]
    if verb == "sync":
        try:
            agent_sync()
        except EOFError:  # the client gave up mid-sync; the next sync redoes what is left
            sys.exit(1)
    elif verb == "run":
        sys.exit(agent_run(json.loads(args[1])))
    elif verb == "pull":
        os.execvp("tar", ["tar", "-C", os.path.expanduser(args[1]), "-cf", "-", "--", *args[2:]])
    elif verb == "trees":
        agent_trees()
    elif verb == "drop":
        agent_drop(args[1:])


# ---- client side -------------------------------------------------------------------------------


def git(root, *args):
    return subprocess.run(["git", "-C", root, *args], capture_output=True, check=True).stdout


def checkout():
    """(root, cache file) of the git checkout holding the cwd."""
    try:
        out = git(".", "rev-parse", "--show-toplevel", "--path-format=absolute", "--git-path", "x2-remote.json")
    except subprocess.CalledProcessError:
        die("not inside a git checkout")
    root, cache = out.decode().splitlines()
    return root, cache


def remote_path(local):
    """The host path mirroring a local absolute path."""
    home = os.path.expanduser("~")
    if local == home or local.startswith(home + "/"):
        return "~" + local[len(home):]
    if local.startswith("/private/"):  # macOS's /tmp and /var
        return local[len("/private"):]
    return local


def load_cache(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (FileNotFoundError, ValueError):
        return {}


def save_cache(path, cache):
    with open(path + ".tmp", "w") as f:
        json.dump(cache, f, separators=(",", ":"))
    os.replace(path + ".tmp", path)


def scan(root, extras, cache):
    """Hash the source tree: ({rel: [kind, sha256, extra]}, {sha256: path}), reusing cached hashes of
    files whose size, mtime and kind are unchanged."""
    out = git(root, "ls-files", "-z", "-co", "--exclude-standard")
    paths = [(p, 0) for p in os.fsdecode(out).split("\0") if p]
    for extra in extras:
        rel = os.path.relpath(os.path.abspath(extra), root)
        if rel.startswith(".."):
            die(f"--with {extra}: outside {root}")
        if os.path.isdir(os.path.join(root, rel)):
            for d, _, names in os.walk(os.path.join(root, rel)):
                paths += [(os.path.relpath(os.path.join(d, n), root), 1) for n in names]
        elif os.path.lexists(os.path.join(root, rel)):
            paths.append((rel, 1))
        else:
            die(f"--with {extra}: no such file")
    old, files, manifest, sources = cache.get("files", {}), {}, {}, {}
    for rel, extra in paths:
        if rel in manifest:
            continue
        full = os.path.join(root, rel)
        try:
            st = os.lstat(full)
        except FileNotFoundError:  # deleted, still in the index
            continue
        kind = file_kind(st)
        if kind is None:
            continue
        if st.st_size > MAX_FILE:
            print(f"remote: skipping {rel} ({st.st_size >> 20} MB)", file=sys.stderr)
            continue
        key = [st.st_size, st.st_mtime_ns, kind]
        hit = old.get(rel)
        if hit and hit[:3] == key:
            h = hit[3]
        elif kind == "l":
            h = sha256(os.fsencode(os.readlink(full)))
        else:
            with open(full, "rb") as f:
                h = hashlib.file_digest(f, "sha256").hexdigest()
        files[rel] = [*key, h]
        manifest[rel] = [kind, h, extra]
        sources[h] = full
    cache["files"] = files
    return manifest, sources


def ssh(host, args, long=False, tty=False, **popen):
    """Start this script's agent on host. Short exchanges share a connection of their own; long
    ones get a fresh one, since sshd caps the sessions on one connection (MaxSessions, 10) and
    a dozen agents building at once would hit it."""
    with open(__file__) as f:
        source = f.read()
    cmd = f"python3 -c {shlex.quote(source)} --agent {shlex.join(args)}"
    if long:
        mux = ["-o", "ControlPath=none"]
    else:
        mux = ["-o", "ControlMaster=auto", "-o", "ControlPath=~/.ssh/x2-remote-%C", "-o", "ControlPersist=10m"]
    tty = ["-t", "-o", "LogLevel=ERROR"] if tty else []  # without "Connection to … closed."
    return subprocess.Popen(["ssh", "-o", "BatchMode=yes", *mux, *tty, host, cmd], **popen)


class Changed(Exception):
    """A file changed between hashing and sending."""


def sync(host, root, cache_path, extras, quiet):
    t0 = time.monotonic()
    cache = load_cache(cache_path)
    if "project" not in cache:
        cache["project"] = git(root, "rev-list", "--max-parents=0", "HEAD").split()[-1].decode()
    rroot = remote_path(root)
    acked = cache.setdefault("acked", {})
    target = f"{host}:{rroot}"
    for _ in range(5):  # others keep editing the checkout; each rescan rehashes only their edits
        manifest, sources = scan(root, extras, cache)
        digest = sha256(json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode())
        req = {"root": rroot, "source": root, "project": cache["project"], "digest": digest}
        if acked.get(target) != digest:
            req["manifest"] = manifest
        try:
            done, sent = push(host, target, req, manifest, sources)
            break
        except Changed:
            continue
    else:
        die(f"{root} kept changing during the sync")
    acked[target] = digest
    save_cache(cache_path, cache)
    if not quiet:
        took = time.monotonic() - t0
        if done["changed"] or done["removed"]:
            print(f"remote: {target}: {done['changed']} written, {done['removed']} removed, "
                  f"{done['blobs']} new blobs ({sent >> 10} KiB) in {took:.2f}s", file=sys.stderr)
        else:
            print(f"remote: {target} up to date ({took:.2f}s)", file=sys.stderr)


def push(host, target, req, manifest, sources):
    """Run one sync exchange: (the host's summary, bytes sent)."""
    proc = ssh(host, ["sync"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    try:
        send_json(proc.stdin, req)
        reply = recv_json(proc.stdout)
        if reply.get("need") == "manifest":
            send_json(proc.stdin, {"manifest": manifest})
            reply = recv_json(proc.stdout)
        sent = 0
        for h in reply["missing"]:
            try:
                if os.path.islink(sources[h]):
                    data = os.fsencode(os.readlink(sources[h]))
                else:
                    with open(sources[h], "rb") as f:
                        data = f.read()
            except OSError:  # deleted, or replaced by a directory
                data = b""
            if sha256(data) != h:
                proc.kill()
                proc.wait()
                raise Changed
            send(proc.stdin, data)
            sent += len(data)
        proc.stdin.close()
        done = recv_json(proc.stdout)
    except (EOFError, BrokenPipeError):
        proc.wait()
        die(f"sync to {target} failed (ssh exit {proc.returncode})")
    proc.wait()
    return done, sent


def forwarding(proc):
    """Wait for proc, passing on the signals that would end this process."""
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, lambda s, _: proc.send_signal(s))
    return proc.wait()


def pull(host, rcwd, paths):
    src = ssh(host, ["pull", rcwd, *paths], long=True, stdout=subprocess.PIPE)
    dst = subprocess.Popen(["tar", "-xf", "-"], stdin=src.stdout)
    src.stdout.close()
    rc = forwarding(src)
    return dst.wait() or rc


def prune(host):
    proc = ssh(host, ["trees"], stdout=subprocess.PIPE)
    trees = json.loads(proc.communicate()[0] or "[]")
    if proc.returncode:
        return proc.returncode
    gone = [t["root"] for t in trees if not os.path.isdir(t["source"])]
    for root in gone:
        print(f"remote: dropping {host}:{root}", file=sys.stderr)
    return ssh(host, ["drop", *gone]).wait() if gone else 0


def main():
    if sys.argv[1:2] == ["--agent"]:
        return agent(sys.argv[2:])
    ap = argparse.ArgumentParser(prog="tools/remote.py", description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("-H", "--host", default=os.environ.get("X2_REMOTE_HOST"))
    ap.add_argument("--with", dest="extras", action="append", default=[], metavar="PATH",
                    help="also write this ignored file or directory to the host; afterwards the "
                         "host's copy is its own: later syncs neither restore nor delete it")
    ap.add_argument("--pull", action="append", default=[], metavar="PATH",
                    help="after CMD, copy PATH (relative to the cwd) back from the host, overwriting it here")
    ap.add_argument("--no-sync", action="store_true", help="run against the source the host already has")
    ap.add_argument("--prune", action="store_true", help="delete host trees whose local checkout is gone")
    ap.add_argument("-q", "--quiet", action="store_true", help="no sync summary on stderr")
    ap.add_argument("cmd", nargs=argparse.REMAINDER)
    o = ap.parse_args()
    if not o.host:
        ap.error("no host: pass -H HOST or set X2_REMOTE_HOST")
    if o.cmd[:1] == ["--"]:
        o.cmd = o.cmd[1:]
    if o.prune:
        return prune(o.host)

    root, cache_path = checkout()
    cwd = os.getcwd()
    rel = os.path.relpath(cwd, root)
    rcwd = remote_path(root) + ("" if rel == "." or rel.startswith("..") else "/" + rel)
    if not o.no_sync:
        sync(o.host, root, cache_path, o.extras, o.quiet)
    rc = 0
    if o.cmd:
        tty = sys.stdin.isatty() and sys.stdout.isatty()
        spec = {"cwd": rcwd, "tty": tty}
        spec.update({"script": o.cmd[0]} if len(o.cmd) == 1 else {"argv": o.cmd})
        rc = forwarding(ssh(o.host, ["run", json.dumps(spec)], long=True, tty=tty))
    if o.pull:  # also after a failure: its logs are often the point
        pulled = pull(o.host, rcwd, o.pull)
        rc = rc or pulled
    return rc


if __name__ == "__main__":
    sys.exit(main())
