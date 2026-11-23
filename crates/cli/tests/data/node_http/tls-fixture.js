// Reuse the PSF TLS fixtures exercised by the OpenSSL corpus (long-lived localhost-ecc certificate).
const fs = require('node:fs');
const source = fs.readFileSync(`${__dirname}/../../../../../corpus/t6/ssl_mod/_certs.py`, 'utf8');
const [ca, cert] = source.match(/-----BEGIN CERTIFICATE-----[\s\S]*?-----END CERTIFICATE-----/g);
const [key] = source.match(/-----BEGIN ([ A-Z]*KEY)-----[\s\S]*?-----END \1-----/);
module.exports = { ca, cert, key };
