// internal:tty — terminal colour-depth detection (`tty.WriteStream#getColorDepth`)
// and the assert colour palette (`internal/util/colors`).
//
// Ported from Node.js lib/internal/tty.js and lib/internal/util/colors.js; the
// environment is Python's `os.environ`, TTY detection is `isatty()` of Python's
// standard streams.
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

import * as os from "py:os";
import * as sys from "py:sys";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const COLORS_2 = 1;
const COLORS_16 = 4;
const COLORS_256 = 8;
const COLORS_16m = 24;

const TERM_ENVS: { [term: string]: number } = {
	eterm: COLORS_16,
	cons25: COLORS_16,
	console: COLORS_16,
	cygwin: COLORS_16,
	dtterm: COLORS_16,
	gnome: COLORS_16,
	hurd: COLORS_16,
	jfbterm: COLORS_16,
	konsole: COLORS_16,
	kterm: COLORS_16,
	mlterm: COLORS_16,
	mosh: COLORS_16m,
	putty: COLORS_16,
	st: COLORS_16,
	"rxvt-unicode-24bit": COLORS_16m,
	terminator: COLORS_16m,
	"xterm-kitty": COLORS_16m,
};

const CI_ENVS: [string, number][] = [
	["APPVEYOR", COLORS_256],
	["BUILDKITE", COLORS_256],
	["CIRCLECI", COLORS_16m],
	["DRONE", COLORS_256],
	["GITEA_ACTIONS", COLORS_16m],
	["GITHUB_ACTIONS", COLORS_16m],
	["GITLAB_CI", COLORS_256],
	["TRAVIS", COLORS_256],
];

const TERM_ENVS_REG_EXP = [/ansi/, /color/, /linux/, /direct/, /^con[0-9]*x[0-9]/, /^rxvt/, /^screen/, /^xterm/, /^vt100/, /^vt220/];

/** An environment as a JS object: `os.environ` by default. */
type Env = { [name: string]: string | undefined };

/** A snapshot of Python's `os.environ`. */
function currentEnv(): Env {
	const env: Env = Object.create(null);
	for (const key of os.environ.keys()) env[key] = os.environ[key];
	return env;
}

function warnOnDeactivatedColors(env: Env): void {
	let name = "";
	if (env.NODE_DISABLE_COLORS !== undefined && env.NODE_DISABLE_COLORS !== "") name = "NODE_DISABLE_COLORS";
	if (env.NO_COLOR !== undefined && env.NO_COLOR !== "") {
		if (name !== "") name += "' and '";
		name += "NO_COLOR";
	}
	if (name !== "" && !warned) {
		warned = true;
		const proc = (globalThis as Dynamic).process;
		const text = `The '${name}' env is ignored due to the 'FORCE_COLOR' env being set.`;
		if (proc !== undefined && typeof proc.emitWarning === "function") proc.emitWarning(text, "Warning");
		else sys.stderr.write(`(node:${os.getpid()}) Warning: ${text}\n`);
	}
}
let warned = false;

/** Colour depth in bits (1, 4, 8 or 24) for `env` (default: the process environment). */
export function getColorDepth(env: Env = currentEnv()): number {
	if (env.FORCE_COLOR !== undefined) {
		switch (env.FORCE_COLOR) {
			case "":
			case "1":
			case "true":
				warnOnDeactivatedColors(env);
				return COLORS_16;
			case "2":
				warnOnDeactivatedColors(env);
				return COLORS_256;
			case "3":
				warnOnDeactivatedColors(env);
				return COLORS_16m;
			default:
				return COLORS_2;
		}
	}
	if ((env.NODE_DISABLE_COLORS !== undefined && env.NODE_DISABLE_COLORS !== "") || (env.NO_COLOR !== undefined && env.NO_COLOR !== "") || env.TERM === "dumb") {
		return COLORS_2;
	}
	if (sys.platform === "win32") {
		const version = sys.getwindowsversion();
		if (version.major >= 10) {
			if (version.build >= 14931) return COLORS_16m;
			if (version.build >= 10586) return COLORS_256;
		}
		return COLORS_16;
	}
	if (env.TMUX) return COLORS_16m;
	if (env.TF_BUILD !== undefined && env.AGENT_NAME !== undefined) return COLORS_16;
	if (env.CI !== undefined) {
		for (const [envName, colors] of CI_ENVS) {
			if (env[envName] !== undefined) return colors;
		}
		if (env.CI_NAME === "codeship") return COLORS_256;
		return COLORS_2;
	}
	if (env.TEAMCITY_VERSION !== undefined) {
		return /^(9\.(0*[1-9]\d*)\.|\d{2,}\.)/.test(env.TEAMCITY_VERSION) ? COLORS_16 : COLORS_2;
	}
	switch (env.TERM_PROGRAM) {
		case "iTerm.app":
			if (!env.TERM_PROGRAM_VERSION || /^[0-2]\./.test(env.TERM_PROGRAM_VERSION)) return COLORS_256;
			return COLORS_16m;
		case "HyperTerm":
		case "MacTerm":
			return COLORS_16m;
		case "Apple_Terminal":
			return COLORS_256;
	}
	if (env.COLORTERM === "truecolor" || env.COLORTERM === "24bit") return COLORS_16m;
	if (env.TERM) {
		if (/truecolor/.test(env.TERM)) return COLORS_16m;
		if (/^xterm-256/.test(env.TERM)) return COLORS_256;
		const termEnv = env.TERM.toLowerCase();
		if (TERM_ENVS[termEnv]) return TERM_ENVS[termEnv];
		if (TERM_ENVS_REG_EXP.some((term) => term.test(termEnv))) return COLORS_16;
	}
	if (env.COLORTERM) return COLORS_16;
	return COLORS_2;
}

/** Whether Python's `sys.stderr` is a terminal. */
export function stderrIsTTY(): boolean {
	try {
		return Boolean(sys.stderr.isatty());
	} catch {
		return false;
	}
}

/** Columns of the terminal behind stderr (80 when unknown). */
export function stderrColumns(): number {
	try {
		return Number(os.get_terminal_size(sys.stderr.fileno()).columns);
	} catch {
		return 80;
	}
}

/** The assert palette (`internal/util/colors`): escape codes when stderr should be colourized, else empty strings. */
export const colors = {
	blue: "",
	green: "",
	white: "",
	yellow: "",
	red: "",
	gray: "",
	clear: "",
	reset: "",
	hasColors: false,
	shouldColorize(): boolean {
		if (os.environ.get("FORCE_COLOR") !== null) return getColorDepth() > 2;
		return stderrIsTTY() && getColorDepth() > 2;
	},
	refresh(): void {
		const on = colors.shouldColorize();
		colors.blue = on ? "\u001b[34m" : "";
		colors.green = on ? "\u001b[32m" : "";
		colors.white = on ? "\u001b[39m" : "";
		colors.yellow = on ? "\u001b[33m" : "";
		colors.red = on ? "\u001b[31m" : "";
		colors.gray = on ? "\u001b[90m" : "";
		colors.clear = on ? "\u001bc" : "";
		colors.reset = on ? "\u001b[0m" : "";
		colors.hasColors = on;
	},
};
colors.refresh();

export default { getColorDepth, stderrIsTTY, stderrColumns, colors };
