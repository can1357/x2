import assert from 'node:assert/strict';
import { connect, listen } from 'bun';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

function deadline() {
	return setTimeout(() => { throw new Error('socket fixture stalled'); }, 4000);
}

async function traffic(endpoint) {
	const closed = Promise.withResolvers();
	const reply = Promise.withResolvers();
	const lifecycle = [];
	const initial = { visits: 0 };
	const listener = listen({
		...endpoint,
		data: initial,
		allowHalfOpen: true,
		socket: {
			open(socket) {
				assert.equal(this, socket);
				assert.equal(socket.listener, listener);
				assert.equal(socket.data, initial);
				socket.data.visits++;
				socket.reload({ socket: {
					binaryType: 'arraybuffer',
					data(peer, data) {
						assert.equal(data.constructor, ArrayBuffer);
						assert.equal(Buffer.from(data).toString(), 'ping');
						assert.equal(peer.write('pong'), 4);
					},
					end(peer) {
						lifecycle.push('end');
						peer.end();
					},
					close(peer, error) {
						assert.equal(error, undefined);
						assert.equal(peer.listener, undefined);
						assert.equal(peer.readyState, -1);
						lifecycle.push('close');
						closed.resolve();
					},
					error(_peer, error) { closed.reject(error); },
				} });
			},
			data() { throw new Error('old handler still attached'); },
		},
	});
	const target = 'unix' in endpoint ? endpoint : { ...endpoint, port: listener.port };
	try {
		const client = await connect({ ...target, socket: {
			open(socket) { assert.equal(socket.write(Buffer.from('!ping?'), 1, 4), 4); },
			data(socket, bytes) {
				assert.ok(Buffer.isBuffer(bytes));
				reply.resolve(bytes.toString());
				socket.shutdown();
			},
			error(_socket, error) { reply.reject(error); },
		} });
		assert.equal(client.listener, undefined);
		assert.equal(client.bytesWritten, 4);
		if ('hostname' in target) {
			assert.equal(client.remotePort, listener.port);
			assert.equal(client.localFamily, 'IPv4');
		}
		assert.equal(await reply.promise, 'pong');
		await closed.promise;
		assert.equal(initial.visits, 1);
		assert.deepEqual(lifecycle, ['end', 'close']);
	} finally { listener.stop(true); }
	if ('hostname' in target) {
		const order = [];
		await assert.rejects(connect({ ...target, socket: {
			data() {},
			connectError(socket, error) {
				assert.equal(socket.readyState, -1);
				assert.equal(error.code, 'ECONNREFUSED');
				order.push(error);
			},
		} }), (error) => error !== order[0] && error.code === 'ECONNREFUSED' && error.syscall === 'connect');
		assert.equal(order.length, 1);
	}
}

async function backpressure() {
	const total = 8 * 1024 * 1024;
	const payload = Buffer.alloc(total, 0x35);
	const done = Promise.withResolvers();
	let received = 0;
	let accepted = 0;
	let partial = false;
	let drains = 0;
	const listener = listen({ hostname: '127.0.0.1', port: 0, socket: {
		open(socket) { socket.pause(); setTimeout(() => socket.resume(), 40); },
		data(_socket, bytes) {
			assert.equal(bytes[0], 0x35);
			assert.equal(bytes[bytes.length - 1], 0x35);
			received += bytes.length;
		},
		end() { done.resolve(); },
		error(_socket, error) { done.reject(error); },
	} });
	function send(socket) {
		const count = socket.write(payload.subarray(accepted));
		assert.ok(count >= 0 && count <= total - accepted);
		accepted += count;
		if (accepted !== total) partial = true;
		else socket.end();
	}
	try {
		await connect({ hostname: '127.0.0.1', port: listener.port, socket: {
			open: send,
			drain(socket) { drains++; send(socket); },
			error(_socket, error) { done.reject(error); },
		} });
		await done.promise;
		assert.equal(received, total);
		if (partial) assert.ok(drains > 0);
	} finally { listener.stop(true); }
}

async function tlsTraffic(endpoint) {
	const { ca, cert, key } = require('./node_http/tls-fixture.js');
	const reply = Promise.withResolvers();
	const listener = listen({ ...endpoint, tls: { cert, key }, socket: {
		data(socket, bytes) { socket.end(bytes); },
		error(_socket, error) { reply.reject(error); },
	} });
	const target = 'unix' in endpoint ? endpoint : { ...endpoint, port: listener.port };
	try {
		const events = [];
		await connect({ ...target, tls: { ca, serverName: 'localhost-ecc' }, socket: {
			open(socket) {
				assert.equal(socket.authorized, false);
				events.push('open');
			},
			handshake(socket, success, error) {
				assert.equal(success, true);
				assert.equal(error, null);
				assert.equal(socket.authorized, true);
				assert.match(socket.getTLSVersion(), /^TLSv1\.[23]$/);
				assert.ok(socket.getPeerCertificate().raw.byteLength > 0);
				events.push('handshake');
				assert.equal(socket.write('secure ping'), 11);
			},
			data(_socket, bytes) { reply.resolve(bytes.toString()); },
			error(_socket, error) { reply.reject(error); },
		} });
		assert.equal(await reply.promise, 'secure ping');
		assert.deepEqual(events, ['open', 'handshake']);
	} finally { listener.stop(true); }
}

async function sameEndpoints(exchange) {
	await exchange({ hostname: '127.0.0.1', port: 0 });
	if (process.platform !== 'win32') {
		const folder = mkdtempSync(join(tmpdir(), 'x2-sock-'));
		try { await exchange({ unix: join(folder, 'socket') }); }
		finally { rmSync(folder, { recursive: true, force: true }); }
	}
}

if (process.argv.at(-1) === 'liveness') {
	deadline().unref();
	const listener = listen({ hostname: '127.0.0.1', port: 0, socket: {
		open(socket) { socket.unref(); },
		data() {},
	} });
	listener.unref();
	// Unawaited connects are referenced until they settle. None of the three
	// handles should hold the loop after this callback.
	connect({ hostname: listener.hostname, port: listener.port, socket: {
		open(socket) { socket.unref(); console.log('connected'); },
		data() {},
	} });
} else {
	const timeout = deadline();
	try {
		if (process.argv.at(-1) === 'tls') {
			await sameEndpoints(tlsTraffic);
			console.log('socket TLS complete');
		} else {
			await sameEndpoints(traffic);
			await backpressure();
			console.log('socket traffic complete');
		}
	} finally { clearTimeout(timeout); }
}
