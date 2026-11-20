//! `_hashlib` and `_hmac` against CPython 3.14.6 (OpenSSL build): every digest, key and
//! message below was recorded by running the same program under the oracle.

#[path = "../../vm/tests/support/mod.rs"]
mod support;

use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{Gc, call, dict, intern, string};

// Installing builtins claims the process-global signal bridge: serialize every VM.
static PROCESS: Mutex<()> = Mutex::new(());

// Budget by design: two serialized Match/non-reentry interpreters; only the small native
// program stresses GC.
fn execute(source: &str) {
    execute_configured(source, support::config(vm::Driver::Match, false, false));
}

fn execute_configured(source: &str, config: vm::VmConfig) {
    let _process = PROCESS.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = support::start(config);
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    vm::import::register_native(vm, "_hashlib", builtins::stdlib::hashlib::init);
    vm::import::register_native(vm, "_hmac", builtins::stdlib::hmac::init);
    let key = intern::intern_static(&mut vm.rt, "exec").expect("exec name");
    let builtins = Gc::<dict::Dict>::exact(vm.builtins()).expect("builtins namespace");
    let exec = dict::getitem(&mut vm.rt, builtins, key).expect("exec builtin");
    let source = string::from_str(&mut vm.rt, source).expect("Python source");
    let namespace = dict::new(&mut vm.rt).expect("globals");
    call::call(&mut vm.rt, exec, &[source, namespace], Value::NONE)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

#[test]
fn native_digests_under_gc_stress() {
    execute_configured(
        r"
import _hashlib, _hmac
def message(f):
    try:
        f()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
# Before any failed OpenSSL fetch: CPython words a later refusal with a stale library name.
assert message(lambda: _hashlib.hmac_new(b'k', b'm', 'shake_128')) == 'UnsupportedDigestmodError: unsupported hash algorithm shake_128'
assert message(lambda: _hashlib.hmac_digest(b'k', b'm', 1)) == 'UnsupportedDigestmodError: unsupported hash algorithm 1'
assert message(lambda: _hashlib.hmac_new(b'k', b'm', None)) == 'UnsupportedDigestmodError: unsupported hash algorithm None'
assert _hashlib.new('sha256', b'abc').hexdigest() == 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'
assert _hashlib.pbkdf2_hmac('sha1', b'password', b'salt', 2, 20).hex() == 'ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957'
assert _hmac.compute_md5(b'k', b'm').hex() == 'ed7e724d3a91554aaa2043041d9c5305'
",
        support::config(vm::Driver::Match, false, true),
    );
}

#[test]
fn digests_hmac_kdfs_and_errors() {
    execute(
        r#"
import hashlib, hmac, _hashlib, _hmac
assert _hashlib.new('blake2b', b'').hexdigest() == '786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce', 'blake2b'
assert _hashlib.new('blake2b', b'abc').hexdigest() == 'ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923', 'blake2b'
assert _hashlib.new('blake2b', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '932355851d75f09c18646a9da87c25e055bc57f113121ad1ec63d45e7a1d62ab9133f8b7d1d7de9e0afa784eb6a8a11d78683013d0a672611f17668d9577d209', 'blake2b'
assert (_hashlib.new('blake2b').name, _hashlib.new('blake2b').digest_size, _hashlib.new('blake2b').block_size) == ('blake2b', 64, 128)
assert _hashlib.new('blake2s', b'').hexdigest() == '69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9', 'blake2s'
assert _hashlib.new('blake2s', b'abc').hexdigest() == '508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982', 'blake2s'
assert _hashlib.new('blake2s', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '2b033f9f5ba9cf20671da79e492f41545e673b562603945ffed09662fd92321a', 'blake2s'
assert (_hashlib.new('blake2s').name, _hashlib.new('blake2s').digest_size, _hashlib.new('blake2s').block_size) == ('blake2s', 32, 64)
assert _hashlib.new('md5', b'').hexdigest() == 'd41d8cd98f00b204e9800998ecf8427e', 'md5'
assert _hashlib.new('md5', b'abc').hexdigest() == '900150983cd24fb0d6963f7d28e17f72', 'md5'
assert _hashlib.new('md5', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '887f30b43b2867f4a9accceee7d16e6c', 'md5'
assert (_hashlib.new('md5').name, _hashlib.new('md5').digest_size, _hashlib.new('md5').block_size) == ('md5', 16, 64)
assert _hashlib.new('md5-sha1', b'').hexdigest() == 'd41d8cd98f00b204e9800998ecf8427eda39a3ee5e6b4b0d3255bfef95601890afd80709', 'md5-sha1'
assert _hashlib.new('md5-sha1', b'abc').hexdigest() == '900150983cd24fb0d6963f7d28e17f72a9993e364706816aba3e25717850c26c9cd0d89d', 'md5-sha1'
assert _hashlib.new('md5-sha1', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '887f30b43b2867f4a9accceee7d16e6ce61cfffe0d9195a525fc6cf06ca2d77119c24a40', 'md5-sha1'
assert (_hashlib.new('md5-sha1').name, _hashlib.new('md5-sha1').digest_size, _hashlib.new('md5-sha1').block_size) == ('md5-sha1', 36, 64)
assert _hashlib.new('ripemd160', b'').hexdigest() == '9c1185a5c5e9fc54612808977ee8f548b2258d31', 'ripemd160'
assert _hashlib.new('ripemd160', b'abc').hexdigest() == '8eb208f7e05d987a9b044a8e98c6b087f15a0bfc', 'ripemd160'
assert _hashlib.new('ripemd160', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '2a5b424394c0fce2665d4e0b077e998d2d62160a', 'ripemd160'
assert (_hashlib.new('ripemd160').name, _hashlib.new('ripemd160').digest_size, _hashlib.new('ripemd160').block_size) == ('ripemd160', 20, 64)
assert _hashlib.new('sha1', b'').hexdigest() == 'da39a3ee5e6b4b0d3255bfef95601890afd80709', 'sha1'
assert _hashlib.new('sha1', b'abc').hexdigest() == 'a9993e364706816aba3e25717850c26c9cd0d89d', 'sha1'
assert _hashlib.new('sha1', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'e61cfffe0d9195a525fc6cf06ca2d77119c24a40', 'sha1'
assert (_hashlib.new('sha1').name, _hashlib.new('sha1').digest_size, _hashlib.new('sha1').block_size) == ('sha1', 20, 64)
assert _hashlib.new('sha224', b'').hexdigest() == 'd14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f', 'sha224'
assert _hashlib.new('sha224', b'abc').hexdigest() == '23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7', 'sha224'
assert _hashlib.new('sha224', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '2559984fd15e055f0d84c346483508242f02653ab7956401e551511c', 'sha224'
assert (_hashlib.new('sha224').name, _hashlib.new('sha224').digest_size, _hashlib.new('sha224').block_size) == ('sha224', 28, 64)
assert _hashlib.new('sha256', b'').hexdigest() == 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855', 'sha256'
assert _hashlib.new('sha256', b'abc').hexdigest() == 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad', 'sha256'
assert _hashlib.new('sha256', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'c2a908d98f5df987ade41b5fce213067efbcc21ef2240212a41e54b5e7c28ae5', 'sha256'
assert (_hashlib.new('sha256').name, _hashlib.new('sha256').digest_size, _hashlib.new('sha256').block_size) == ('sha256', 32, 64)
assert _hashlib.new('sha384', b'').hexdigest() == '38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b', 'sha384'
assert _hashlib.new('sha384', b'abc').hexdigest() == 'cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7', 'sha384'
assert _hashlib.new('sha384', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '0691b6e978614b67d60557b2a2cddd53406508522efa21c624dbbfa8ab6e726d5c586b489c7c09f24109a64c10211d48', 'sha384'
assert (_hashlib.new('sha384').name, _hashlib.new('sha384').digest_size, _hashlib.new('sha384').block_size) == ('sha384', 48, 128)
assert _hashlib.new('sha3_224', b'').hexdigest() == '6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7', 'sha3_224'
assert _hashlib.new('sha3_224', b'abc').hexdigest() == 'e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf', 'sha3_224'
assert _hashlib.new('sha3_224', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '455e0ccfc6010738ed93a793dffd79aff36debbd1a7eb6621bd6c722', 'sha3_224'
assert (_hashlib.new('sha3_224').name, _hashlib.new('sha3_224').digest_size, _hashlib.new('sha3_224').block_size) == ('sha3_224', 28, 144)
assert _hashlib.new('sha3_256', b'').hexdigest() == 'a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a', 'sha3_256'
assert _hashlib.new('sha3_256', b'abc').hexdigest() == '3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532', 'sha3_256'
assert _hashlib.new('sha3_256', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'cce34485baf2bf2aca99b94833892a4f52896d3d153f7b840cc4f9fe695f1387', 'sha3_256'
assert (_hashlib.new('sha3_256').name, _hashlib.new('sha3_256').digest_size, _hashlib.new('sha3_256').block_size) == ('sha3_256', 32, 136)
assert _hashlib.new('sha3_384', b'').hexdigest() == '0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac3713831264adb47fb6bd1e058d5f004', 'sha3_384'
assert _hashlib.new('sha3_384', b'abc').hexdigest() == 'ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25', 'sha3_384'
assert _hashlib.new('sha3_384', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'f97756776c1874724c94a8008f7f155553b4bf00fbf8fbeac246624ad59c258a3c0977d9f2543d7cbd75b9ac8fdc0d40', 'sha3_384'
assert (_hashlib.new('sha3_384').name, _hashlib.new('sha3_384').digest_size, _hashlib.new('sha3_384').block_size) == ('sha3_384', 48, 104)
assert _hashlib.new('sha3_512', b'').hexdigest() == 'a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26', 'sha3_512'
assert _hashlib.new('sha3_512', b'abc').hexdigest() == 'b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0', 'sha3_512'
assert _hashlib.new('sha3_512', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'eae6c85c6904f11075de9f9d5e1064371d000510fa3d2d79d40cf9be34892fb01859d0a0234e138bcb0ad5c84f6c0dca226a414b0c9a2897cb695f5185fe36ec', 'sha3_512'
assert (_hashlib.new('sha3_512').name, _hashlib.new('sha3_512').digest_size, _hashlib.new('sha3_512').block_size) == ('sha3_512', 64, 72)
assert _hashlib.new('sha512', b'').hexdigest() == 'cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e', 'sha512'
assert _hashlib.new('sha512', b'abc').hexdigest() == 'ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f', 'sha512'
assert _hashlib.new('sha512', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '4b11459c33f52a22ee8236782714c150a3b2c60994e9acee17fe68947a3e6789f31e7668394592da7bef827cddca88c4e6f86e4df7ed1ae6cba71f3e98faee9f', 'sha512'
assert (_hashlib.new('sha512').name, _hashlib.new('sha512').digest_size, _hashlib.new('sha512').block_size) == ('sha512', 64, 128)
assert _hashlib.new('sha512_224', b'').hexdigest() == '6ed0dd02806fa89e25de060c19d3ac86cabb87d6a0ddd05c333b84f4', 'sha512_224'
assert _hashlib.new('sha512_224', b'abc').hexdigest() == '4634270f707b6a54daae7530460842e20e37ed265ceee9a43e8924aa', 'sha512_224'
assert _hashlib.new('sha512_224', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '230fd37b82564b0c3b19d2cf19f91b297a4aca0124b4b691ccee1870', 'sha512_224'
assert (_hashlib.new('sha512_224').name, _hashlib.new('sha512_224').digest_size, _hashlib.new('sha512_224').block_size) == ('sha512_224', 28, 128)
assert _hashlib.new('sha512_256', b'').hexdigest() == 'c672b8d1ef56ed28ab87c3622c5114069bdd3ad7b8f9737498d0c01ecef0967a', 'sha512_256'
assert _hashlib.new('sha512_256', b'abc').hexdigest() == '53048e2681941ef99b2e29b76b4c7dabe4c2d0c634fc6d46e0e2f13107e7af23', 'sha512_256'
assert _hashlib.new('sha512_256', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == '19b1e37317d7fd3d7651f397005e31f154ef4912d1345743d2d5889aaca28996', 'sha512_256'
assert (_hashlib.new('sha512_256').name, _hashlib.new('sha512_256').digest_size, _hashlib.new('sha512_256').block_size) == ('sha512_256', 32, 128)
assert _hashlib.new('shake_128', b'').hexdigest(20) == '7f9c2ba4e88f827d616045507605853ed73b8093', 'shake_128'
assert _hashlib.new('shake_128', b'abc').hexdigest(20) == '5881092dd818bf5cf8a3ddb793fbcba74097d5c5', 'shake_128'
assert _hashlib.new('shake_128', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest(20) == '70ac9b97e891be583e08929ce4cce50d346b05f9', 'shake_128'
assert (_hashlib.new('shake_128').name, _hashlib.new('shake_128').digest_size, _hashlib.new('shake_128').block_size) == ('shake_128', 0, 168)
assert _hashlib.new('shake_256', b'').hexdigest(20) == '46b9dd2b0ba88d13233b3feb743eeb243fcd52ea', 'shake_256'
assert _hashlib.new('shake_256', b'abc').hexdigest(20) == '483366601360a8771c6863080cc4114d8db44530', 'shake_256'
assert _hashlib.new('shake_256', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest(20) == 'e49647491c9d12d125a2f75826c96f6307d2fabe', 'shake_256'
assert (_hashlib.new('shake_256').name, _hashlib.new('shake_256').digest_size, _hashlib.new('shake_256').block_size) == ('shake_256', 0, 136)
assert _hashlib.new('sm3', b'').hexdigest() == '1ab21d8355cfa17f8e61194831e81a8f22bec8c728fefb747ed035eb5082aa2b', 'sm3'
assert _hashlib.new('sm3', b'abc').hexdigest() == '66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0', 'sm3'
assert _hashlib.new('sm3', b'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa').hexdigest() == 'a8da99c801bbd65ec00992ed5cbef851f275e98da9fb2d4f5be184f81473d5dd', 'sm3'
assert (_hashlib.new('sm3').name, _hashlib.new('sm3').digest_size, _hashlib.new('sm3').block_size) == ('sm3', 32, 64)
assert hmac.new(b'key'*30, b'message', 'md5').hexdigest() == '9f0ae765245e0ab58c9c79d289c88fbb'
assert hmac.new(b'key'*30, b'message', 'sha1').hexdigest() == '2a11056a48714ea1f7d110f9a85ae0db1625a93b'
assert hmac.new(b'key'*30, b'message', 'sha256').hexdigest() == 'd4ab808349208fecf785983425ff617abaa348d2bcc33fca70f36a27826ccfce'
assert hmac.new(b'key'*30, b'message', 'sha512').hexdigest() == '65fc627764200f0f2ae0a92975d141d31f7c36a91b5afe8db667f753f459111ead121e3f050e16445a41f43aaaa524734eb3d625f0dca03d0209b01c389946ec'
assert hmac.new(b'key'*30, b'message', 'sha3_256').hexdigest() == '15939621152f6b72ccb37f04c178a6defceb1289809c44c1f45c688e35ee9d4b'
assert hmac.new(b'key'*30, b'message', 'sha512_256').hexdigest() == 'f664db5575f4c18d26c95fdb88c0e3188cd16392db6450a21d440be42de64560'
assert hmac.new(b'key'*30, b'message', 'ripemd160').hexdigest() == 'f2001171e5efafff483c28fd0bb24511b83d38d3'
assert hmac.new(b'key'*30, b'message', 'sm3').hexdigest() == '15243b77c3f789b9c8fd781846726b34359c80780a68bc3d77ed48f8433504ec'
assert hmac.new(b'key'*30, b'message', 'blake2b').hexdigest() == '3fef84f9101a81bdddeae752b8e301ed5597f58dfaf046e5ac9cb9fbd1a65d60cbaef598504a18d7775ff5a0bbb20e47b50250116859e9158b0abe8b8c833ade'
assert _hmac.new(b'k', b'm', 'md5').hexdigest() == 'ed7e724d3a91554aaa2043041d9c5305'
assert _hmac.compute_digest(b'k', b'm', 'md5') == b'\xed~rM:\x91UJ\xaa C\x04\x1d\x9cS\x05'
assert _hmac.new(b'k', b'm', 'sha256').hexdigest() == 'b60090e3052297aeb5a080889ce2fc4bca957e756faeb4df7d31800ca1e771ec'
assert _hmac.compute_digest(b'k', b'm', 'sha256') == b'\xb6\x00\x90\xe3\x05"\x97\xae\xb5\xa0\x80\x88\x9c\xe2\xfcK\xca\x95~uo\xae\xb4\xdf}1\x80\x0c\xa1\xe7q\xec'
assert _hmac.new(b'k', b'm', 'sha3_512').hexdigest() == 'f5466becfd5399c75f8a45ff14678769529b22c036a1bdca835c12ab30de681870e0e56c5ea8ffcc274872e83f8a6a90f4fa7c30c29e5e58f48817d49adc7ff7'
assert _hmac.compute_digest(b'k', b'm', 'sha3_512') == b'\xf5Fk\xec\xfdS\x99\xc7_\x8aE\xff\x14g\x87iR\x9b"\xc06\xa1\xbd\xca\x83\\\x12\xab0\xdeh\x18p\xe0\xe5l^\xa8\xff\xcc\'Hr\xe8?\x8aj\x90\xf4\xfa|0\xc2\x9e^X\xf4\x88\x17\xd4\x9a\xdc\x7f\xf7'
assert _hmac.new(b'k', b'm', 'blake2s').hexdigest() == '998d5d39acad301fad7d906adb391c363c726fd6eec3a7f25627ed04d66aff37'
assert _hmac.compute_digest(b'k', b'm', 'blake2s') == b"\x99\x8d]9\xac\xad0\x1f\xad}\x90j\xdb9\x1c6<ro\xd6\xee\xc3\xa7\xf2V'\xed\x04\xd6j\xff7"
assert hashlib.pbkdf2_hmac(*('sha1', b'password', b'salt', 1, 20)).hex() == '0c60c80f961f0e71f3a9b524af6012062fe037a6'
assert hashlib.pbkdf2_hmac(*('sha1', b'password', b'salt', 4096, 20)).hex() == '4b007901b765489abead49d926f721d065a429c1'
assert hashlib.pbkdf2_hmac(*('sha256', b'passwordPASSWORDpassword', b'saltSALTsaltSALTsaltSALTsaltSALTsalt', 4096, 40)).hex() == '348c89dbcbd32b2f32d814b8116e84cf2b17347ebc1800181c4e2a1fb8dd53e1c635518c7dac47e9'
assert hashlib.pbkdf2_hmac(*('sha512', b'p', b's', 3, None)).hex() == 'f03104b7e5cd219659352c9311245f41ff1101f5263fc6bd5f251eb185074aff5d10219513114ad16e2a5f2d6d33a1502200ff7d735c6af7a2557fbdc7183811'
assert hashlib.scrypt(b'', salt=b'', n=16, r=1, p=1, dklen=64).hex() == '77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906'
assert hashlib.scrypt(b'password', salt=b'NaCl', n=64, r=2, p=3, dklen=32).hex() == 'e787f6524a97b79614a30218208f5b60b4049b4b8de558c236335475d8ae7c54'

import io
assert hashlib.file_digest(io.BytesIO(b'x' * 100000), 'sha256').hexdigest() == hashlib.sha256(b'x' * 100000).hexdigest()
assert hmac.compare_digest(b'abc', bytearray(b'abc')) and not hmac.compare_digest('abc', 'abd')
assert hmac.digest(b'k', b'm', 'sha256') == hmac.new(b'k', b'm', 'sha256').digest()
assert hashlib.md5 is _hashlib.openssl_md5 and _hashlib._constructors[_hashlib.openssl_sha256] == 'sha256'
assert sorted(hashlib.algorithms_available) == ['blake2b', 'blake2s', 'md5', 'md5-sha1', 'ripemd160', 'sha1', 'sha224', 'sha256', 'sha384', 'sha3_224', 'sha3_256', 'sha3_384', 'sha3_512', 'sha512', 'sha512_224', 'sha512_256', 'shake_128', 'shake_256', 'sm3']
def message(f):
    try:
        f()
    except Exception as error:
        return type(error).__name__ + ': ' + str(error)
assert message(lambda: _hashlib.new('nope')) == 'UnsupportedDigestmodError: [digital envelope routines] unsupported hash algorithm nope'
assert message(lambda: hashlib.new('nope')) == 'ValueError: unsupported hash algorithm nope'
assert message(lambda: hashlib.new(1)) == "TypeError: new() argument 'name' must be str, not int"
assert message(lambda: _hashlib.hmac_new(b'k', b'm', 'nope')) == 'UnsupportedDigestmodError: [digital envelope routines] unsupported hash algorithm nope'
assert message(lambda: _hashlib.hmac_new(b'k', b'm', [])) == "TypeError: cannot use 'list' as a dict key (unhashable type: 'list')"
assert message(lambda: _hashlib.hmac_new(b'k', b'm')) == "TypeError: Missing required parameter 'digestmod'."
assert message(lambda: _hashlib.pbkdf2_hmac('nope', b'p', b's', 0)) == 'UnsupportedDigestmodError: [digital envelope routines] unsupported hash algorithm nope'
assert message(lambda: _hashlib.pbkdf2_hmac('shake_128', b'p', b's', 1)) == 'ValueError: key length must be greater than 0.'
assert message(lambda: _hashlib.pbkdf2_hmac('shake_128', b'p', b's', 1, 16)) == 'ValueError: [Provider routines] xof digests not allowed'
assert message(lambda: _hashlib.openssl_shake_128(b'x').digest(-1)) == 'ValueError: length cannot be negative'
assert message(lambda: _hashlib.openssl_shake_128(b'x').hexdigest(-1)) == 'ValueError: length cannot be negative'
assert message(lambda: _hashlib.new('sha256', b'x', string=b'y')) == "TypeError: 'data' and 'string' are mutually exclusive and support for 'string' keyword parameter is slated for removal in a future version."
import warnings
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter('always')
    assert _hashlib.new('sha256', string=b'y').hexdigest() == hashlib.sha256(b'y').hexdigest()
    assert _hashlib.openssl_sha256(string=b'y').hexdigest() == hashlib.sha256(b'y').hexdigest()
    assert message(lambda: _hashlib.new('sha256', string=None)) == 'TypeError: object supporting the buffer API required'
assert [(w.category, str(w.message)) for w in caught] == [(DeprecationWarning, "the 'string' keyword parameter is deprecated since Python 3.15 and slated for removal in Python 3.19; use the 'data' keyword parameter or pass the data to hash as a positional argument instead")] * 3
assert message(lambda: hashlib.sha256('text')) == 'TypeError: Strings must be encoded before hashing'
assert message(lambda: hashlib.sha256(1)) == 'TypeError: object supporting the buffer API required'
assert message(lambda: hashlib.pbkdf2_hmac('sha256', b'p', b's', 0)) == 'ValueError: iteration value must be greater than 0.'
assert message(lambda: hashlib.scrypt(b'p', salt=b's', n=3, r=1, p=1)) == 'ValueError: n must be a power of 2'
assert message(lambda: hashlib.scrypt(b'p', salt=b's', n=2, r=0, p=1)) == 'ValueError: invalid parameter combination for n, r, p, and maxmem'
assert message(lambda: hashlib.scrypt(b'p', salt=b's', n=2, r=1, p=1, maxmem=-1)) == 'ValueError: maxmem must be positive and at most 2147483647'
assert message(lambda: hashlib.scrypt(b'p', salt=b's', n=2, r=1, p=1, dklen=0)) == 'ValueError: dklen must be at least 1 and at most 2147483647'
assert message(lambda: hashlib.scrypt(b'p', salt=b's', n=1024, r=8, p=1, maxmem=1)) == 'ValueError: [digital envelope routines] memory limit exceeded'
assert message(lambda: _hmac.new(b'k', b'm', 'foo')) == 'UnknownHashError: unsupported hash algorithm foo'
assert message(lambda: _hmac.new(b'k', b'm', None)) == 'UnknownHashError: unsupported hash algorithm None'
assert message(lambda: hmac.compare_digest('\xe9', '\xe9')) == 'TypeError: comparing strings with non-ASCII characters is not supported'
h = hashlib.sha256(b'a'); c = h.copy(); c.update(b'b')
assert h.hexdigest() == hashlib.sha256(b'a').hexdigest() and c.hexdigest() == hashlib.sha256(b'ab').hexdigest()
assert repr(h).startswith('<sha256 _hashlib.HASH object @ 0x')
assert hashlib.shake_256(b'x').hexdigest(5) == 'c851121abe'

"#,
    );
}
