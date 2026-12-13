// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: -26
// STDOUT: 4294967270

// Once the first iteration has truncated x, its next conversion is redundant.
// The back edge still needs a definition after the loop header.
function signed(x) {
  for (let i = 0; i < 16; i++) x = x | 0;
  return x;
}

function unsigned(x) {
  for (let i = 0; i < 16; i++) x = x >>> 0;
  return x;
}

console.log(signed(4294967270));
console.log(unsigned(-26));
