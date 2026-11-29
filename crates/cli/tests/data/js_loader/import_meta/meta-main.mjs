// RUN: %s
// STDOUT: file://{root}/sub/meta.mjs {root}/sub/meta.mjs {root}/sub {root}/sub {root}/sub/meta.mjs meta.mjs false
// STDOUT: [] true true false
// STDOUT: file://{root}/sub/x.js file://{root}/sub/meta.mjs node:fs node:path bun
// STDOUT: {root}/sub/meta.mjs node:fs
// STDOUT: true function false string {root}/sub object object
// STDOUT: ["custom","url"] 1 changed
// STDOUT: ResolveMessage ERR_MODULE_NOT_FOUND Cannot find module './missing.js' imported from {root}/sub/meta.mjs true import-statement ./missing.js
// STDOUT: ResolveMessage ERR_MODULE_NOT_FOUND Cannot find package 'no-such-pkg' imported from {root}/sub/meta.mjs
// UNSET: NODE_ENV
import "./sub/meta.mjs";
