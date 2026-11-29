// RUN: %tiers %s
// STDOUT-FILE: spawn_errors.out
// ONLY: macos
// CWD: %t

// Argument validation and spawn failures of Bun.spawn / Bun.spawnSync.
const show = (label: string, f: () => any) => {
	try {
		const r = f();
		console.log(label, "ok", r && typeof r === "object" ? Object.prototype.toString.call(r) : r);
		if (r && typeof r.kill === "function") r.kill();
	} catch (e: any) {
		console.log(label, "ERR", e?.name, e?.code, JSON.stringify(e?.message), e?.errno, e?.syscall, e?.path);
	}
};
const S = Bun.spawn as any;
const SS = Bun.spawnSync as any;
show("no args", () => S());
show("null", () => S(null));
show("empty", () => S([]));
show("string", () => S("ls"));
show("object no cmd", () => S({}));
show("cmd string", () => S({ cmd: "ls" }));
show("cmd numbers", () => S([5, 6]));
show("not found", () => S(["definitely-not-here-xyz"]));
show("not found sync", () => SS(["definitely-not-here-xyz"]));
show("missing abs", () => S(["/nonexistent/x"]));
show("dir", () => S(["/etc"]));
show("not exec", () => S(["/etc/passwd"]));
show("bad cwd", () => S(["ls"], { cwd: "/nonexistent" }));
show("bad cwd sync", () => SS(["ls"], { cwd: "/nonexistent" }));
show("argv0 nul", () => S(["ls"], { argv0: "a\0" }));
show("cmd nul", () => S(["ls\0x"]));
show("arg nul", () => S(["ls", "a\0b"]));
show("cwd nul", () => S(["ls"], { cwd: "a\0b" }));
show("env nul", () => S(["ls"], { env: { A: "a\0b" } }));
show("env 5", () => S(["ls"], { env: 5 }));
show("env no PATH", () => S(["ls"], { env: {} }));
show("stdio bogus", () => S(["ls"], { stdio: ["pipe", "bogus"] }));
show("stdout bogus", () => S(["ls"], { stdout: "bogus" }));
show("stdio string", () => S(["ls"], { stdio: "pipe" }));
show("stdio 5", () => S(["ls"], { stdio: 5 }));
show("stdout object", () => S(["ls"], { stdout: {} }));
show("stdout -1", () => S(["ls"], { stdout: -1 }));
show("stdout 0", () => S(["ls"], { stdout: 0 }));
show("stdin 1", () => S(["ls"], { stdin: 1 }));
show("stdout bytes", () => S(["ls"], { stdout: new Uint8Array(3) }));
show("socket-fd low", () => S(["ls"], { stdio: ["socket-fd"] }));
show("socket-fd sync", () => SS(["ls"], { stdio: [null, null, null, "socket-fd"] }));
show("onExit 5", () => S(["ls"], { onExit: 5 }));
show("onDisconnect 5", () => S(["ls"], { onDisconnect: 5 }));
show("timeout -1", () => S(["ls"], { timeout: -1 }));
show("timeout NaN", () => S(["ls"], { timeout: NaN }));
show("timeout 1.5", () => S(["ls"], { timeout: 1.5 }));
show("timeout str", () => S(["ls"], { timeout: "5" }));
show("killSignal bogus", () => S(["ls"], { killSignal: "SIGFOO" }));
show("killSignal 0", () => S(["ls"], { killSignal: 0 }));
show("killSignal 99", () => S(["ls"], { killSignal: 99 }));
show("killSignal -1", () => S(["ls"], { killSignal: -1 }));
show("killSignal 1.5", () => S(["ls"], { killSignal: 1.5 }));
show("killSignal obj", () => S(["ls"], { killSignal: {} }));
show("uid str", () => S(["ls"], { uid: "x" }));
show("uid frac", () => S(["ls"], { uid: 1.5 }));
show("gid big", () => S(["ls"], { gid: 2 ** 40 }));
show("signal 5", () => S(["ls"], { signal: 5 }));
show("signal aborted", () => S(["ls"], { signal: AbortSignal.abort("why") }));
show("serialization bad", () => S(["ls"], { ipc() {}, serialization: "foo" }));
show("serialization 5", () => S(["ls"], { ipc() {}, serialization: 5 }));
show("terminal sync", () => SS(["ls"], { terminal: {} }));
show("terminal 5", () => S(["ls"], { terminal: 5 }));
show("options 5", () => S(["true"], 5));
show("lazy detached junk", () => S(["true"], { lazy: 5, detached: 5 }));
