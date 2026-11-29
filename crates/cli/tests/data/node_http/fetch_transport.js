// RUN: %tiers %s
// STDOUT-FILE: fetch_transport.out
// ONLY: macos linux

const assert = require('node:assert/strict');
const http = require('node:http');
const https = require('node:https');
const { ca, cert, key } = require('./tls-fixture.js');

async function listen(server) {
	const ready = Promise.withResolvers();
	server.once('error', ready.reject);
	server.listen(0, '127.0.0.1', ready.resolve);
	await ready.promise;
	return `127.0.0.1:${server.address().port}`;
}

async function main() {
	const firstUpload = Promise.withResolvers();
	const waitingHeaders = Promise.withResolvers();
	const droppedStream = Promise.withResolvers();
	const droppedCancel = Promise.withResolvers();
	const other = http.createServer((req, res) => {
		res.end(JSON.stringify([req.method, req.headers.authorization, req.headers.cookie, req.headers['x-api-key'], req.headers.host]));
	});
	const otherHost = await listen(other);
	const server = http.createServer((req, res) => {
		switch (req.url) {
		case '/echo': case '/upload': {
			let text = '';
			req.on('data', chunk => { text += chunk; if (req.url === '/upload') firstUpload.resolve(); });
			req.on('end', () => res.end(JSON.stringify([req.method, text, req.headers['content-type']])));
			break;
		}
		case '/gzip': res.writeHead(200, { 'Content-Encoding': 'gzip' }); res.end(require('node:zlib').gzipSync('compressed')); break;
		case '/stacked': {
			const { gzipSync, deflateSync } = require('node:zlib');
			res.writeHead(200, { 'Content-Encoding': 'x-gzip, deflate' });
			res.end(deflateSync(Buffer.concat([gzipSync('first'), gzipSync('second')])));
			break;
		}
		case '/invalid': res.writeHead(200, { 'Content-Encoding': 'gzip' }); res.end('broken'); break;
		case '/form':
			res.writeHead(200, { 'Content-Type': 'multipart/form-data; boundary=parts' });
			res.end('--parts\r\nContent-Disposition: form-data; name="data"; filename="example"\r\n\r\nabc\r\n--parts--\r\n');
			break;
		case '/pending': res.write('partial'); break;
		case '/same': res.writeHead(307, { Location: '/echo' }); res.end(); break;
		case '/cross': res.writeHead(302, { Location: `http://${otherHost}/landed` }); res.end(); break;
		case '/headers': waitingHeaders.resolve(); break;
		case '/stream': case '/cancel':
			req.socket.once('close', req.url === '/stream' ? droppedStream.resolve : droppedCancel.resolve);
			res.write('first'); // The client must see this without waiting for the response to end.
			break;
		default: res.writeHead(200, { 'Set-Cookie': ['a=1', 'b=2'] }); res.end('hello');
		}
	});
	const base = `http://${await listen(server)}`;
	const secure = https.createServer({ key, cert }, (req, res) => res.end('secure'));
	const tlsURL = `https://${await listen(secure)}`;
	try {
		const get = await fetch(base + '/get#fragment');
		assert.equal(get.url, base + '/get#fragment');
		assert.equal(get.type, 'default');
		assert.deepEqual(get.headers.getSetCookie(), ['a=1', 'b=2']);
		assert.equal(await get.text(), 'hello');
		assert.equal(await (await fetch(base + '/gzip')).text(), 'compressed');
		assert.equal(await (await fetch(base + '/stacked')).text(), 'firstsecond');
		await assert.rejects((await fetch(base + '/invalid')).text(), TypeError);
		const original = await fetch(base + '/gzip');
		const copy = original.clone();
		assert.deepEqual(await Promise.all([original.text(), copy.text()]), ['compressed', 'compressed']);
		const bytes = await (await fetch(base)).bytes();
		assert.equal(bytes.buffer.byteLength, bytes.byteLength); // never expose the parser slab
		const file = (await (await fetch(base + '/form')).formData()).get('data');
		const fileBytes = await file.bytes();
		assert.equal(fileBytes.buffer.byteLength, 3);
		fileBytes[0] = 0;
		assert.equal(await file.text(), 'abc');
		await assert.rejects(fetch(base, { method: 'GET', body: 'not empty' }));
		const req = new Request(base + '/same', { method: 'POST', headers: { 'content-type': 'text/example' }, body: 'data' });
		const post = await fetch(req);
		assert.equal(req.bodyUsed, true);
		assert.equal(post.redirected, true);
		assert.deepEqual(await post.json(), ['POST', 'data', 'text/example']);
		const cross = await fetch(base + '/cross', { method: 'POST', body: 'data', headers: { authorization: 'loopback', cookie: 'a=1', 'x-api-key': 'loopback' } });
		assert.deepEqual(await cross.json(), ['GET', null, null, null, otherHost]);
		assert.equal(cross.url, `http://${otherHost}/landed`);
		const manual = await fetch(base + '/same', { redirect: 'manual' });
		assert.equal(manual.status, 307);
		await manual.body.cancel();
		await assert.rejects(fetch(base + '/same', { redirect: 'error' }));

		const encoder = new TextEncoder();
		let source;
		const body = new ReadableStream({ start(c) { source = c; c.enqueue(encoder.encode('one')); } });
		const upload = fetch(base + '/upload', { method: 'POST', body, duplex: 'half' });
		await firstUpload.promise;
		source.enqueue(encoder.encode('two'));
		source.close();
		assert.deepEqual(await (await upload).json(), ['POST', 'onetwo', null]);

		const oneShot = new ReadableStream({ start(c) { c.enqueue(encoder.encode('body')); c.close(); } });
		await assert.rejects(fetch(base + '/same', { method: 'POST', body: oneShot, duplex: 'half' }));

		const before = new AbortController();
		const reason = new Error('cancel');
		const waiting = fetch(base + '/headers', { signal: before.signal });
		await waitingHeaders.promise;
		before.abort(reason);
		await assert.rejects(waiting, error => error === reason);
		const after = new AbortController();
		const reader = (await fetch(base + '/stream', { signal: after.signal })).body.getReader();
		assert.equal(new TextDecoder().decode((await reader.read()).value), 'first');
		const next = reader.read();
		after.abort(reason);
		await assert.rejects(next, error => error === reason);
		await droppedStream.promise;
		for (const delayed of [false, true]) {
			const ac = new AbortController();
			const res = await fetch(base + '/pending', { signal: ac.signal });
			if (delayed) ac.abort(reason);
			const pending = res.text();
			assert.equal(res.bodyUsed, true);
			assert.equal(res.body.locked, true);
			assert.throws(() => res.clone(), TypeError);
			if (!delayed) ac.abort(reason);
			await assert.rejects(pending, error => error === reason);
			await assert.rejects(res.arrayBuffer(), TypeError);
		}
		const canceled = await fetch(base + '/cancel');
		await canceled.body.cancel();
		await droppedCancel.promise;

		const trusted = await fetch(tlsURL, { tls: { ca: [ca], serverName: 'localhost-ecc' } });
		assert.equal(await trusted.text(), 'secure');
		await assert.rejects(fetch(tlsURL, { tls: { serverName: 'localhost-ecc' } }));
		await assert.rejects(fetch(tlsURL, { tls: { ca, serverName: 'wrong.invalid' } }));
		await assert.rejects(fetch(base, { proxy: 'http://127.0.0.1:1' }));
		console.log('fetch transport ok');
	} finally {
		for (const s of [server, secure, other]) s.close();
	}
}
const watchdog = setTimeout(() => { console.error('fetch transport timed out'); process.exit(1); }, 15000);
main().then(() => clearTimeout(watchdog), err => { console.error(err); process.exit(1); });
