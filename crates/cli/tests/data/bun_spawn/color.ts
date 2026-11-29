// RUN: %tiers %s
// STDOUT-FILE: color.out
// ONLY: macos
// CWD: %t

const color = Bun.color;
for (const input of ["#f5e0ac", "hsl(225.5 86% 69%)", "#abc8", "#020101", "#080808", "#808080", "#5f8700"]) {
  console.log(JSON.stringify([color(input, "hex"), color(input, "ansi-16m"), color(input, "ansi-256"), color(input, "ansi-16")]));
}
for (const format of ["css", "hex", "HEX", "rgb", "rgba", "hsl", "lab", "number", "[rgb]", "[rgba]", "[r,g,b,a]", "{rgb}", "{r,g,b}", "{rgba}", "ansi_256", "ansi256", "ansi_16", "ansi_16m", "ansi-24bit", "ansi-truecolor"]) {
  console.log(format, JSON.stringify(color("#aabbcc80", format)));
}
for (const input of [0x11223344, 0x123, -1, 0x100001234, [350, -15, 7.8, 80], { r: 2, g: 3, b: 4, a: .5 }, new Uint8Array([1, 5, 10]), "red", "transparent", "rgb(0, 0, 255)", "currentColor", "light-dark(red, blue)", "color(display-p3 .5 0 1)", "lab(29.5683% 68.2874 -112.0297)", "oklab(45.2% -0.032 -0.312)", "#abcde", null, true]) {
  console.log(JSON.stringify([color(input), color(input, "hex"), color(input, "[rgba]")]));
}
for (const [input, format] of [[undefined, "hex"], ["red", 1], ["red", "unknown"], [[], "hex"], [{ r: 1, g: 2 }, "[rgb]"], [[1, "2", 3], "rgb"]]) {
  try { color(input, format); } catch (e) { console.log(e.name, e.code || "-", e.message); }
}
