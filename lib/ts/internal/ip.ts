// internal:ip — literal IP address classification shared by `node:net` (`isIP` & co.) and
// `node:dns` (`lookup` answers literals without the resolver), as Node's lib/internal/net.js.

function isIPv4Text(input: string): boolean {
	const parts = input.split(".");
	if (parts.length !== 4) return false;
	for (const part of parts) {
		if (part.length === 0 || part.length > 3) return false;
		for (let i = 0; i < part.length; i++) {
			const c = part.charCodeAt(i);
			if (c < 48 || c > 57) return false;
		}
		if (part.length > 1 && part[0] === "0") return false;
		if (Number(part) > 255) return false;
	}
	return true;
}

function isIPv6Text(input: string): boolean {
	let text = input;
	const zone = text.indexOf("%");
	if (zone !== -1) {
		if (zone === text.length - 1) return false;
		text = text.slice(0, zone);
	}
	if (text.length < 2) return false;
	let groups = text.split(":");
	let words = 0;
	const last = groups[groups.length - 1];
	if (last.includes(".")) {
		if (!isIPv4Text(last)) return false;
		groups = groups.slice(0, -1);
		groups.push("0", "0");
	}
	const doubleColon = text.indexOf("::");
	if (doubleColon !== -1 && text.indexOf("::", doubleColon + 1) !== -1) return false;
	for (let i = 0; i < groups.length; i++) {
		const group = groups[i];
		if (group.length === 0) {
			if (doubleColon === -1) return false;
			continue;
		}
		if (group.length > 4) return false;
		for (let j = 0; j < group.length; j++) {
			const c = group.charCodeAt(j) | 0x20;
			if (!((c >= 48 && c <= 57) || (c >= 97 && c <= 102))) return false;
		}
		words++;
	}
	if (doubleColon === -1) return words === 8 && groups.length === 8;
	if (text.startsWith(":") && !text.startsWith("::")) return false;
	if (text.endsWith(":") && !text.endsWith("::")) return false;
	return words < 8;
}

/** Whether `String(input)` is a dotted-quad IPv4 address (no leading zeros). */
export function isIPv4(input: unknown): boolean {
	return isIPv4Text(String(input));
}

/** Whether `String(input)` is an IPv6 address, optionally with a `%zone` suffix. */
export function isIPv6(input: unknown): boolean {
	return isIPv6Text(String(input));
}

/** 4, 6 or 0 (not an IP address). */
export function isIP(input: unknown): number {
	const text = String(input);
	if (isIPv4Text(text)) return 4;
	if (isIPv6Text(text)) return 6;
	return 0;
}

export default { isIP, isIPv4, isIPv6 };
