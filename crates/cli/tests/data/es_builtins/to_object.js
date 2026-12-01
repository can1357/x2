// RUN: %tiers %s
// STDOUT-FILE: to_object.bun.out
// `Object(value)` and `new Object(value)` wrap primitives (ToObject), and the wrappers convert
// back through their prototypes: as `String`, `Number` and `Boolean` objects do.
for (const value of [12, -0.5, NaN, "s", "", true, false]) {
  for (const object of [Object(value), new Object(value)]) {
    console.log(
      typeof object, Object.prototype.toString.call(object), String(object), `${object}`,
      Object.is(object.valueOf(), value), object instanceof Object,
      object instanceof Number, object instanceof String, object instanceof Boolean,
      Object.getPrototypeOf(object) === value.constructor.prototype,
    );
  }
}
console.log(JSON.stringify(/\d+/.exec(Object(12))), JSON.stringify("x12".match(Object(/\d/))));
const object = {};
console.log(Object(object) === object, typeof Object(null), typeof Object(undefined), typeof Object());
