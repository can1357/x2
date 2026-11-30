// node:_http_agent — Node's internal module of `http.Agent` (lib/_http_agent.js).

import http from "node:http";
import { ObjectDefineProperty } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const exported: Dynamic = { Agent: http.Agent };
ObjectDefineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => http.Agent.globalAgent,
});
export default exported;
