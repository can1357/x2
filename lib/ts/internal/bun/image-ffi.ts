import type * as Ffi from "bun:ffi";
import { builtin } from "internal:modules";

let ffiModule: typeof Ffi | undefined;
function ffi(): typeof Ffi {
	return ffiModule ??= builtin("bun:ffi");
}

export type Pointer = number | null;
export type Address = number | null | ArrayBufferView;
export type NativeLibrary<T> = { symbols: T };

type CType = "ptr" | "cstring" | "i32" | "u32" | "u8" | "u64_fast" | "i64_fast" | "f32" | "f64" | "void";
type Declaration = { args: CType[]; returns: CType };
export function symbol(returns: CType, ...args: CType[]): Declaration {
	return { args, returns };
}

export function loadImageLibrary<T>(paths: string[], declarations: Record<string, Declaration>): NativeLibrary<T> | null {
	for (const path of paths) {
		try { return ffi().dlopen(path, declarations); }
		catch (error) {
			if (!(error instanceof Error)) throw error;
			// A missing dylib or a different ABI may be available under the next name.
			if (!("code" in error && error.code === "ERR_DLOPEN_FAILED") && !error.message.startsWith("Symbol ")) throw error;
		}
	}
	return null;
}

export function codecPaths(darwinPackage: string, name: string, ...versions: number[]): string[] {
	if (process.platform === "darwin") {
		const file = `lib${name}.dylib`;
		return [`/opt/homebrew/opt/${darwinPackage}/lib/${file}`, `/usr/local/opt/${darwinPackage}/lib/${file}`, `/opt/local/lib/${file}`, `/usr/local/lib/${file}`, `/usr/lib/${file}`];
	}
	const triplet = process.arch === "arm64" ? "aarch64-linux-gnu" : "x86_64-linux-gnu";
	const dirs = [`/usr/lib/${triplet}`, `/lib/${triplet}`, "/usr/lib64", "/usr/lib", "/lib64", "/lib", "/usr/local/lib"];
	const files = [...versions.map((version) => `lib${name}.so.${version}`), `lib${name}.so`];
	return dirs.flatMap((dir) => files.map((file) => `${dir}/${file}`));
}

export function addressOf(view: ArrayBufferView): number {
	return ffi().ptr(view);
}

export function readPointer(address: number): Pointer {
	return ffi().read.ptr(address);
}

/** Consume the borrowed span synchronously; the owning native object can then be released. */
export function foreignBytes(pointer: number, length: number): Uint8Array {
	return new Uint8Array(ffi().toArrayBuffer(pointer, 0, length));
}
