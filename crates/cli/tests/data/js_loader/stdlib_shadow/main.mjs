// RUN: %s
// STDOUT: main.out
// UNSET: NODE_ENV
import * as types from 'py:types';
import { inspect } from 'node:util';
console.log(typeof types.SimpleNamespace, typeof inspect);
