// RUN: %s
// STDOUT: ok/a/7,ok/b/7,ok/c/7,ok/late/7
// STDOUT: err/a/7,err/b/7,err/c/7,err/late/7
import { AsyncLocalStorage } from 'node:async_hooks';

const context = new AsyncLocalStorage();
for (const reject of [false, true]) {
    const cap = Promise.withResolvers();
    const calls = [];
    function attach() {
        const record = (kind, result) => {
            calls.push(`${kind}/${context.getStore()}/${result[0]}`);
            if (context.getStore() === 'a') context.run('late', attach);
        };
        cap.promise.then(v => record('ok', v), e => record('err', e));
    }
    for (const id of ['a', 'b', 'c']) context.run(id, attach);
    Bun.gc(true);
    if (reject) cap.reject([7]);
    else cap.resolve([7]);
    await Promise.resolve();
    await Promise.resolve();
    console.log(calls.join(','));
}
