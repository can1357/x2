// node:_http_outgoing — Node's internal module of `http.OutgoingMessage` (lib/_http_outgoing.js).

import { OutgoingMessage, validateHeaderName, validateHeaderValue } from "node:http";
import * as native from "internal:node/http";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const { kHighWaterMark, kUniqueHeaders }: Dynamic = native;

export default { kHighWaterMark, kUniqueHeaders, OutgoingMessage, validateHeaderName, validateHeaderValue };
