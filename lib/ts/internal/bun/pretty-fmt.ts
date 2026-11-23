// internal:bun/pretty-fmt — Bun's `<tag>` colour template language (`Output.prettyFmt`): `<red>`,
// `<green>`, `<d>`, `<b>`, `<r>`, … rewritten to ANSI escapes or stripped.
//
// Ported from Bun src/bun_core/output.rs (`pretty_fmt_runtime`) and src/bun_output_tags/lib.rs.

const RESET = "\x1b[0m";

/** Bun's `<tag>` → ANSI table (`bun_output_tags::COLOR_TABLE`). */
const COLOR_TABLE: Record<string, string> = {
    b: "\x1b[1m",
    d: "\x1b[2m",
    i: "\x1b[3m",
    u: "\x1b[4m",
    black: "\x1b[30m",
    red: "\x1b[31m",
    green: "\x1b[32m",
    yellow: "\x1b[33m",
    blue: "\x1b[34m",
    magenta: "\x1b[35m",
    cyan: "\x1b[36m",
    white: "\x1b[37m",
    bgred: "\x1b[41m",
    bggreen: "\x1b[42m",
};

/** Named ANSI escapes (`bun_output_tags::ansi`) for output written without the tag language. */
export const ansi = {
    reset: RESET,
    bold: "\x1b[1m",
    dim: "\x1b[2m",
    invert: "\x1b[7m",
    red: "\x1b[31m",
    green: "\x1b[32m",
    yellow: "\x1b[33m",
    blue: "\x1b[34m",
    magenta: "\x1b[35m",
    cyan: "\x1b[36m",
    brightWhite: "\x1b[97m",
} as const;

const prettyCache = [new Map<string, string>(), new Map<string, string>()];

/**
 * Bun's `Output.prettyFmt`: rewrites the `<tag>` colour language of `template` to ANSI escapes
 * (`colors`) or strips it. `<r>` and `</tag>` reset, unknown tags vanish, a lone `>` is dropped,
 * `\<`/`\>` are literal and `{…}` spans are copied verbatim. Apply it to the template before
 * substituting values, as Bun's `pretty_fmt!` does.
 */
export function prettyFmt(template: string, colors: boolean): string {
    const cache = prettyCache[colors ? 1 : 0];
    const cached = cache.get(template);
    if (cached !== undefined) return cached;
    let out = "";
    let i = 0;
    const n = template.length;
    while (i < n) {
        const c = template[i];
        if (c === "\\") {
            i += 1;
            if (i < n) {
                const next = template[i];
                out += next === "<" || next === ">" ? next : `\\${next}`;
                i += 1;
            }
        } else if (c === ">") {
            i += 1;
        } else if (c === "{") {
            while (i < n && template[i] !== "}") {
                out += template[i];
                i += 1;
            }
        } else if (c === "<") {
            i += 1;
            let isReset = i < n && template[i] === "/";
            if (isReset) i += 1;
            const start = i;
            while (i < n && template[i] !== ">") i += 1;
            const name = template.slice(start, i);
            let color = COLOR_TABLE[name];
            if (color === undefined) {
                if (name === "r") isReset = true;
                color = "";
            }
            if (colors) out += isReset ? RESET : color;
        } else {
            out += c;
            i += 1;
        }
    }
    cache.set(template, out);
    return out;
}
