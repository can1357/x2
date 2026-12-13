// Driven by tests/js_stdio_direct.rs. `order`: Python's buffered print, console.log,
// process.stdout.write and fs.writeSync(1) interleave in call order. `immediate`: each JS
// write reaches its descriptor before the call returns, so the reader sees these lines
// while the program still blocks reading stdin.
import * as builtins from "py:builtins";
import * as fs from "node:fs";

if (process.argv[2] === "order") {
	builtins.print("py 1");
	console.log("js 2");
	builtins.print("py 3");
	process.stdout.write("js 4\n");
	builtins.print("py 5");
	fs.writeSync(1, "js 6\n");
	builtins.print("py 7");
	process.stdout.write(new TextEncoder().encode("js 8\n"));
	console.log("%s %d", "js", 9);
	process.stdout.write("lone \ud800 surrogate\n");
} else {
	console.log("out 1");
	process.stdout.write("out 2\n");
	console.error("err 1");
	process.stderr.write("err 2\n");
	fs.readFileSync(0);
	console.log("done");
}
