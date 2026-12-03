// RUN: %s
// STDOUT: 1 original
import { methodcaller } from 'py:operator';

const settle = methodcaller('__init__', resolve => resolve(1));
const reasons = [];
process.on('unhandledRejection', reason => reasons.push(reason));
const target = Promise.reject('original').finally(() => { settle(target); return 0; });
await Bun.sleep(0);
console.log(await target, reasons.join(','));
