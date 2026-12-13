// RUN: %s
// ENV: FORCE_COLOR=1
// STDOUT-FILE: console_log_colors.out
// With FORCE_COLOR the console colors numbers, booleans, null and undefined (strings and
// format-string text stay plain), whichever path prints the line.
console.log("plain", "text");
console.log(1);
console.log(-0, 2.5, true, null, undefined);
console.log("%s %d %o", 1, 2, 3);
console.log("%s", "x", 4);
for (let i = 0; i < 50; i++) console.log("n", i);
