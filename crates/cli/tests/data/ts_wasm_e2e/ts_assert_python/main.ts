// RUN: %s
// STDOUT: true false false
// STDOUT: ValueError: ambiguous

import assert from "node:assert";
import { isDeepStrictEqual } from "node:util";
import { Vec } from "./helper.py";

console.log(isDeepStrictEqual(Vec(1), Vec(1)), isDeepStrictEqual(Vec(1), Vec(2)), isDeepStrictEqual({ v: Vec(1) }, { v: Vec(2) }));
try {
    assert.deepStrictEqual(Vec(1, 2), Vec(3, 4));
} catch (error) {
    console.log(String(error));
}
