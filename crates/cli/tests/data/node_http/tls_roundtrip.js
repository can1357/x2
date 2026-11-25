const tls = require('node:tls');
const net = require('node:net');
const { ca, cert, key } = require('./tls-fixture.js');

async function main() {
	const server = tls.createServer({ cert, key, ALPNProtocols: ['h2', 'http/1.1'] }, socket => {
		socket.on('error', () => {}); // a client may reject our name after the handshake
		socket.once('data', chunk => socket.end(Buffer.concat([Buffer.from('reply:'), chunk])));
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
			socket.on('secureConnect', () => socket.write('ping'));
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
