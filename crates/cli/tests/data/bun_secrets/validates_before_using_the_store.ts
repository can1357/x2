// RUN: %s
// ONLY: macos linux windows

import { secrets } from 'bun';
import assert from 'node:assert/strict';

const type = 'ERR_INVALID_ARG_TYPE';
const value = 'ERR_INVALID_ARG_VALUE';
const id = 'x2-secrets-invalid-only-4f9968dbfd0041e0a80c666a413682bd';
const nul = 'Expected service, name, and value to be strings without null bytes';
const invalidPersist = "The property 'options.persist' must be one of: `local`, `enterprise`";
function invalid(fn, code, message) {
    assert.throws(fn, { name: 'TypeError', code, message });
}

invalid(() => secrets.get(), type, 'secrets.get requires an options object');
invalid(() => secrets.delete(), type, 'secrets.delete requires an options object');
invalid(() => secrets.set(), type, 'Expected options to be an object');
invalid(() => secrets.get(undefined), type, 'Expected options to be an object');
invalid(() => secrets.get({ service: id }), type, 'Expected service and name to be strings');
invalid(() => secrets.get(id, ''), type, 'Expected service and name to not be empty');
invalid(() => secrets.delete(id, id), type, 'Expected options to be an object');
invalid(() => secrets.delete(id, id, '\0'), value, nul);
invalid(() => secrets.set(id, id, '\0'), value, nul);
invalid(() => secrets.get({ service: id + '\0', name: id }), value, nul);
invalid(() => secrets.delete({ service: id, name: id + '\0' }), value, nul);
invalid(() => secrets.set({ service: id, name: id, value: null }), type,
    "Expected 'value' to be a string. To delete the secret, call secrets.delete instead.");
for (const persist of ['LOCAL', null, 2, {}]) {
    invalid(() => secrets.set({ service: id, name: id, value: 'validation', persist }), value, invalidPersist);
}

const getterError = new Error('inherited getter called');
const options = Object.create({ get service() {
    assert.equal(this, options);
    throw getterError;
} });
assert.throws(() => secrets.get(options), (error) => error === getterError);
Object.defineProperty(Object.prototype, 'service', {
    configurable: true,
    get() { throw new Error('must not read inherited Object.prototype options'); },
});
try {
    invalid(() => secrets.get({ name: id }), type, 'Expected service and name to be strings');
} finally {
    delete Object.prototype.service;
}
