/** @jsxRuntime classic @jsx dom.el @jsxFrag dom.frag */
const dom = { el: (type, props, ...children) => [type, props, children.length], frag: "F" };
console.log(JSON.stringify([<p id="1" />, <>{1}{2}</>]));
