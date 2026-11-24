// node:_http_common — Node's internal module of the HTTP parser and token checks
// (lib/_http_common.js). x2 differences: no `freeParser` or `prepareError`; the parser's
// callbacks run natively, and `parsers` only reports its `max`.

import { METHODS } from "node:http";
import * as native from "internal:node/http";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const { HTTPParser, _checkInvalidHeaderChar, _checkIsHttpToken, kIncomingMessage, kSkipPendingData, maxIdleHTTPParsers }: Dynamic = native;

/** The pool of freed parsers (`http.setMaxIdleHTTPParsers` sets its `max`). */
const parsers = {
	get max(): number {
		return maxIdleHTTPParsers();
	},
};

export default {
	_checkInvalidHeaderChar,
	_checkIsHttpToken,
	chunkExpression: /(?:^|\W)chunked(?:$|\W)/i,
	continueExpression: /(?:^|\W)100-continue(?:$|\W)/i,
	CRLF: "\r\n",
	methods: METHODS,
	parsers,
	kIncomingMessage,
	kSkipPendingData,
	HTTPParser,
	isLenient: (): boolean => false,
};
