// internal:assert/myers-diff — the Myers line diff behind assert messages and `util.diff`.
//
// Ported from Node.js lib/internal/assert/myers_diff.js. The result lists
// `[operation, value]` entries from the end of the inputs backwards.
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

import { outOfRange } from "internal:errors";

export const DELETE = -1;
export const NOP = 0;
export const INSERT = 1;

export type DiffEntry = [number, string];

function areLinesEqual(actual: string, expected: string, checkCommaDisparity: boolean): boolean {
	if (actual === expected) return true;
	if (checkCommaDisparity) return `${actual},` === expected || actual === `${expected},`;
	return false;
}

export function myersDiff(actual: string[], expected: string[], checkCommaDisparity = false): DiffEntry[] {
	const actualLength = actual.length;
	const expectedLength = expected.length;
	const max = actualLength + expectedLength;
	if (max > 2 ** 31 - 1) throw outOfRange("myersDiff input size", "< 2^31", max);
	const v: number[] = new Array(2 * max + 1).fill(0);
	const trace: number[][] = [];
	for (let diffLevel = 0; diffLevel <= max; diffLevel++) {
		trace.push(v.slice());
		for (let diagonalIndex = -diffLevel; diagonalIndex <= diffLevel; diagonalIndex += 2) {
			const offset = diagonalIndex + max;
			const previousOffset = v[offset - 1];
			const nextOffset = v[offset + 1];
			let x = diagonalIndex === -diffLevel || (diagonalIndex !== diffLevel && previousOffset < nextOffset) ? nextOffset : previousOffset + 1;
			let y = x - diagonalIndex;
			while (x < actualLength && y < expectedLength && areLinesEqual(actual[x], expected[y], checkCommaDisparity)) {
				x++;
				y++;
			}
			v[offset] = x;
			if (x >= actualLength && y >= expectedLength) return backtrack(trace, actual, expected, checkCommaDisparity);
		}
	}
	return [];
}

function backtrack(trace: number[][], actual: string[], expected: string[], checkCommaDisparity: boolean): DiffEntry[] {
	const max = actual.length + expected.length;
	let x = actual.length;
	let y = expected.length;
	const result: DiffEntry[] = [];
	for (let diffLevel = trace.length - 1; diffLevel >= 0; diffLevel--) {
		const v = trace[diffLevel];
		const diagonalIndex = x - y;
		const offset = diagonalIndex + max;
		const prevDiagonalIndex =
			diagonalIndex === -diffLevel || (diagonalIndex !== diffLevel && v[offset - 1] < v[offset + 1]) ? diagonalIndex + 1 : diagonalIndex - 1;
		const prevX = v[prevDiagonalIndex + max];
		const prevY = prevX - prevDiagonalIndex;
		while (x > prevX && y > prevY) {
			const actualItem = actual[x - 1];
			const value = checkCommaDisparity && !actualItem.endsWith(",") ? expected[y - 1] : actualItem;
			result.push([NOP, value]);
			x--;
			y--;
		}
		if (diffLevel > 0) {
			if (x > prevX) result.push([INSERT, actual[--x]]);
			else result.push([DELETE, expected[--y]]);
		}
	}
	return result;
}
