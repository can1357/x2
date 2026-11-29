// RUN: %s
// UNSET: NODE_ENV
import * as types from 'py:types';
import { inspect } from 'node:util';
// STDOUT: function function
console.log(typeof types.SimpleNamespace, typeof inspect);
