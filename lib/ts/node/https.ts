// node:https — HTTP/1.1 on a TLS socket; the HTTP parser and Agent scheduler are shared with node:http.
import { Agent as HttpAgent, ClientRequest, _httpServer } from "node:http";
import * as tls from "node:tls";

// biome-ignore lint/suspicious/noExplicitAny: the public request and TLS option bags are dynamic.
type Dynamic = any;

export class Server extends _httpServer(tls.Server, "secureConnection") {
	constructor(options?: Dynamic, listener?: Dynamic) {
		if (typeof options === "function") {
			listener = options;
			options = undefined;
		}
		if (options == null || (typeof options === "object" && !options.ALPNProtocols && !options.ALPNCallback)) {
			options = { ...options, ALPNProtocols: ["http/1.1"] };
		}
		super(options, listener);
		this.on("tlsClientError", (err: Error, socket: tls.TLSSocket) => {
			if (!this.emit("clientError", err, socket)) socket.destroy(err);
		});
	}
}

export function createServer(options?: Dynamic, listener?: Dynamic): Server {
	return new Server(options, listener);
}

// Match the order of the TLS fields in Node's https.Agent.getName(). In particular, a socket
// accepted without verification must never satisfy a request which requires verification.
const poolFields = ["ca", "cert", "clientCertEngine", "ciphers", "key", "pfx", "rejectUnauthorized", "servername", "minVersion", "maxVersion", "secureProtocol", "crl", "honorCipherOrder", "ecdhCurve", "dhparam", "secureOptions", "sessionIdContext", "sigalgs", "privateKeyIdentifier", "privateKeyEngine"];
const policyIds = new WeakMap<object, number>();
let nextPolicyId = 0;
function policyId(value: object): number {
	let id = policyIds.get(value);
	if (id === undefined) {
		id = ++nextPolicyId;
		policyIds.set(value, id);
	}
	return id;
}

export class Agent extends HttpAgent {
	defaultPort = 443;
	protocol = "https:";

	createConnection(...args: Dynamic[]): tls.TLSSocket {
		return tls.connect(...args);
	}

	getName(options: Dynamic = {}): string {
		let name = super.getName(options);
		for (const field of poolFields) {
			name += ":";
			const value = options[field];
			if (value == null || (field === "servername" && value === options.host)) continue;
			name += field === "sigalgs" ? JSON.stringify(value) : String(value);
		}
		if (options.ALPNProtocols) name += `:alpn=${JSON.stringify(options.ALPNProtocols)}`;
		if (options.checkServerIdentity) name += `:verify=${policyId(options.checkServerIdentity)}`;
		if (options.secureContext) name += `:context=${policyId(options.secureContext)}`;
		return name;
	}
}

export let globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

export function request(input: Dynamic, options?: Dynamic, callback?: Dynamic): ClientRequest {
	return new ClientRequest(input, options, callback, globalAgent);
}

export function get(input: Dynamic, options?: Dynamic, callback?: Dynamic): ClientRequest {
	const req = request(input, options, callback);
	req.end();
	return req;
}

const exported = { Agent, Server, createServer, request, get, globalAgent };
Object.defineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => globalAgent,
	set: (value: Agent) => { globalAgent = value; },
});
export default exported;
