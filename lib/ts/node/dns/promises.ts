// node:dns/promises — the promise forms of node:dns (`lookup`) and its error codes.

import { promises } from "node:dns";

export const lookup = promises.lookup;
export const getDefaultResultOrder = promises.getDefaultResultOrder;
export const setDefaultResultOrder = promises.setDefaultResultOrder;

export {
	ADDRGETNETWORKPARAMS,
	BADFAMILY,
	BADFLAGS,
	BADHINTS,
	BADNAME,
	BADQUERY,
	BADRESP,
	BADSTR,
	CANCELLED,
	CONNREFUSED,
	DESTRUCTION,
	EOF,
	FILE,
	FORMERR,
	LOADIPHLPAPI,
	NODATA,
	NOMEM,
	NONAME,
	NOTFOUND,
	NOTIMP,
	NOTINITIALIZED,
	REFUSED,
	SERVFAIL,
	TIMEOUT,
} from "node:dns";

export default promises;
