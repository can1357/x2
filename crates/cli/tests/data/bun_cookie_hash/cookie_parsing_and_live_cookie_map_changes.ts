// RUN: %s

import { Cookie, CookieMap } from 'bun';
import assert from 'node:assert/strict';

const cookie = Cookie.parse('session=value; Max-Age=+8 ignored; Domain=EXAMPLE.COM; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Path=/old; Path=/api; Secure; HttpOnly; Partitioned; SameSite=STRICT');
const serialized = 'session=value; Domain=example.com; Path=/api; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=8; Secure; HttpOnly; Partitioned; SameSite=Strict';
assert.equal(cookie.serialize(), serialized);
assert.equal(Cookie.from(cookie.name, cookie.value, cookie.toJSON()).toString(), serialized);
assert.equal(cookie.isExpired(), false);
assert.equal(cookie.expires.getTime(), 0);
cookie.maxAge = 0;
assert.equal(cookie.isExpired(), true);
assert.throws(() => Cookie.parse('session=value\nPath=/'), /not a valid HTTP header value/);
assert.throws(() => Cookie.from('x', 'v', { path: '/x;y' }), /Invalid cookie path/);
assert.throws(() => new Cookie('x', 'v', { expires: NaN }), RangeError);

const map = new CookieMap('__%48ost-theme=raw; __Host-theme=light; item=first; item=second; visible=m%C3%BCnchen%E2%82; empty=');
assert.equal(map.get('__%48ost-theme'), 'raw');
assert.equal(map.get('__Host-theme'), 'light');
assert.equal(map.get('item'), 'first');
assert.equal(map.get('visible'), 'münchen�');
assert.equal(map.has('empty'), true);
map.set(cookie);
cookie.value = 'snow ☃';
map.delete('__Host-theme', { path: '' });
assert.equal(map.get('__Host-theme'), null);
assert.equal(map.get('session'), 'snow ☃');
assert.deepEqual(map.toSetCookieHeaders(), [
    'session=snow%20%E2%98%83; Domain=example.com; Path=/api; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Max-Age=0; Secure; HttpOnly; Partitioned; SameSite=Strict',
    '__Host-theme=; Expires=Thu, 01 Jan 1970 00:00:00 GMT; Secure; SameSite=Lax',
]);
assert.deepEqual([...map], [
    ['session', 'snow ☃'], ['__%48ost-theme', 'raw'], ['item', 'first'], ['item', 'second'],
    ['visible', 'münchen�'], ['empty', ''],
]);
assert.equal(map.toJSON().item, 'first');
