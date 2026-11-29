// RUN: %s
// ONLY: linux
// ENV: DBUS_SESSION_BUS_ADDRESS=unix:path=%t/no-socket
// ENV: XDG_RUNTIME_DIR=%t

import { secrets } from 'bun';
import assert from 'node:assert/strict';
const service = 'x2-secrets-no-bus-test-' + process.pid;
const name = 'no-credential';
const operations = [secrets.get({ service, name }), secrets.set({ service, name, value: 'isolated' }),
    secrets.delete({ service, name })];
for (const promise of operations) assert(promise instanceof Promise);
const results = await Promise.allSettled(operations);
for (const result of results) {
    assert.equal(result.status, 'rejected');
    assert(result.reason instanceof Error);
    assert.equal(result.reason.code, 'ERR_SECRETS_PLATFORM_ERROR');
}
