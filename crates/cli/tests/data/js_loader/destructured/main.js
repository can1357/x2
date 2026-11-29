// RUN: %s
// UNSET: NODE_ENV
function c({ sysLog: s }, [t, ...u]) {
  function a() { return [s, t, u]; }
  return a;
}
// STDOUT: [1,2,[3,4]]
console.log(JSON.stringify(c({ sysLog: 1 }, [2, 3, 4])()));
const d = ({ x = 5 }) => () => x;
// STDOUT: 5
console.log(d({})());
