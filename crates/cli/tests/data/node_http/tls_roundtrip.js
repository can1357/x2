// RUN: %tiers %s
// STDOUT-FILE: tls_roundtrip.out
// ONLY: macos linux

const tls = require('node:tls');
const net = require('node:net');
const { ca, cert, key } = require('./tls-fixture.js');
const assert = require('node:assert/strict');

const exporterLabel = 'x2-tls-roundtrip';
const exporterContext = Buffer.from('loopback');

async function main() {
	let expected;
	const server = tls.createServer({ cert, key, ALPNProtocols: ['h2', 'http/1.1'] }, socket => {
		socket.on('error', () => {}); // a client may reject our name after the handshake
		socket.once('data', chunk => {
			assert.equal(socket.exportKeyingMaterial(32, exporterLabel, exporterContext).toString('hex'), expected.material);
			assert.equal(socket.getFinished().toString('hex'), expected.peerFinished);
			assert.equal(socket.getPeerFinished().toString('hex'), expected.finished);
			assert.equal(socket.getX509Certificate().raw.toString('hex'), expected.certificate);
			socket.end(Buffer.concat([Buffer.from('reply:'), chunk]));
		});
	});
	await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
	const address = { host: '127.0.0.1', port: server.address().port };
	async function attempt(options, upgrade = false) {
		let raw;
		if (upgrade) {
			raw = net.connect(address);
			await new Promise((resolve, reject) => raw.once('connect', resolve).once('error', reject));
		}
		return new Promise(resolve => {
			const socket = tls.connect({ ...address, ALPNProtocols: ['h2'], servername: 'localhost-ecc', ...options, socket: raw });
			let data = '';
			socket.on('secureConnect', () => {
				const x509 = socket.getPeerX509Certificate();
				const certificate = x509.raw.toString('hex');
				assert.equal(certificate, socket.getPeerCertificate().raw.toString('hex'));
				assert.ok(socket.getCipher().standardName.startsWith('TLS_'));
				expected = {
					material: socket.exportKeyingMaterial(32, exporterLabel, exporterContext).toString('hex'),
					finished: socket.getFinished().toString('hex'),
					peerFinished: socket.getPeerFinished().toString('hex'),
					certificate,
				};
				assert.equal(expected.material.length, 64);
				assert.ok(expected.finished.length && expected.peerFinished.length);
				socket.write('ping');
			});
			socket.on('data', chunk => data += chunk.toString());
			socket.once('end', () => resolve([socket.authorized, socket.alpnProtocol, data].join(' ')));
			socket.once('error', err => resolve(err.code === 'ERR_TLS_CERT_ALTNAME_INVALID' ? 'wrong hostname' : 'rejected'));
		});
	}
	console.log('trusted upgrade:', await attempt({ ca }, true));
	console.log('no CA:', await attempt({}));
	console.log('wrong name:', await attempt({ ca, servername: 'other.example' }));
	console.log('verification disabled:', await attempt({ rejectUnauthorized: false }));
	console.log('strict after permissive:', await attempt({}));
	console.log('different ALPN:', await attempt({ rejectUnauthorized: false, ALPNProtocols: ['http/1.1'] }));
	await new Promise(resolve => server.close(resolve));
}
main().catch(e => { console.error(e); process.exitCode = 1; });
