// node:dns/promises — the promise forms of node:dns (`lookup`).

import { promises } from "node:dns";

export const lookup = promises.lookup;
export const getDefaultResultOrder = promises.getDefaultResultOrder;
export const setDefaultResultOrder = promises.setDefaultResultOrder;

export default promises;
