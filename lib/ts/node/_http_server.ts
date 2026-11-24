// node:_http_server — Node's internal module of `http.Server` (lib/_http_server.js).

import { STATUS_CODES, Server, ServerResponse } from "node:http";
import * as native from "internal:node/http";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const { _connectionListener, httpServerPreClose, kConnectionsCheckingInterval, kServerResponse, setupConnectionsTracking, storeHTTPOptions }: Dynamic = native;

export default {
	STATUS_CODES,
	Server,
	ServerResponse,
	setupConnectionsTracking,
	storeHTTPOptions,
	_connectionListener,
	kServerResponse,
	httpServerPreClose,
	kConnectionsCheckingInterval,
};
