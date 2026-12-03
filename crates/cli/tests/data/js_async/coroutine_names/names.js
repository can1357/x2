let resume;

export async function worker(capture) {
  capture();
  await new Promise((resolve) => {
    resume = resolve;
  });
  return 7;
}

export function start(capture) {
  return worker(capture);
}

export function finish() {
  resume();
}
