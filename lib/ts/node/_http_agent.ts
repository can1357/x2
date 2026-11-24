// node:_http_agent — Node's internal module of `http.Agent` (lib/_http_agent.js).

import http from "node:http";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const exported: Dynamic = { Agent: http.Agent };
Object.defineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => http.Agent.globalAgent,
});
export default exported;
