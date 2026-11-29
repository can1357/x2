// RUN: %tiers %s
// STDOUT-FILE: shell.out
// ONLY: macos
// CWD: %t

import { $ } from "bun";

// pi's native/vcs.js sets the cwd and ignores git's nonzero status for absent keys.
const cwd = process.cwd();
console.log("git", (await $`git -c core.hooksPath=${"some hooks"} config --path --get core.hooksPath`.cwd(cwd).quiet().nothrow().text()).trim());
const pid = await $`ps -p ${process.pid} -o pid=`.quiet().nothrow();
console.log("ps", pid.exitCode, Number(pid.text().trim()) === process.pid);
const missingKey = await $`git config --file /dev/null --get core.hooksPath`.cwd(cwd).quiet().nothrow();
console.log("missing", missingKey.exitCode, missingKey.stdout.length, missingKey.stderr.length);

const word = "a b'\"\\$HOME; $(printf BAD) `pwd` *\nnext";
console.log("literal", (await $`printf '%s' ${word} | cat`.text()) === word);
console.log("quoted", JSON.stringify(await $`printf '<%s>' "${word}" '${word}'`.text()));
console.log("array", await $`printf '<%s>' pre${["a b", ["", "*", "ok"]]}post`.text());
console.log("quoted array", await $`printf '<%s>' "${["a b", "c"]}"`.text());
console.log("raw", await $`printf hi ${ {raw: "| tr a-z A-Z"} }`.text());
console.log("substitution", await $`printf '%s' "$(printf '%s' ${word})"`.text() === word);
console.log("env", await $`printf '<%s>' "$X2_SHELL_WORD" "$X2_MISSING"`.env({ PATH: process.env.PATH, X2_SHELL_WORD: word }).text() === `<${word}><>`);
console.log("cwd", (await $`pwd`.cwd("/").text()).trim());
console.log("json", (await $`printf %s ${'{"answer":42}'}`.json()).answer);
const lines = [];
for await (const line of $`printf %s ${"a\n\nb\n"}`.lines()) lines.push(line);
console.log("lines", JSON.stringify(lines));
console.log("pipeline", (await $`false | true`.quiet()).exitCode);
console.log("stderr", (await $`/bin/sh -c 'printf out; printf err >&2; exit 7'`.quiet().nothrow()).stderr.toString());
try {
	await $`/bin/sh -c 'printf out; printf err >&2; exit 7'`.quiet().nothrow().throws(true);
} catch (e) {
	console.log(e.name, e.message, e.exitCode, e.text(), e.info.stderr.toString());
}
const notFound = await $`x2-no-such-shell-command`.quiet().nothrow();
console.log("not found", notFound.exitCode, JSON.stringify(notFound.stderr.toString()));
const literalsOnly = await $`${["eval", "echo NOT_LITERAL"]}`.quiet().nothrow();
console.log("no eval", literalsOnly.exitCode, literalsOnly.stdout.length);
