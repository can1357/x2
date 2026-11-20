//! Oracle-derived streaming hash tests and their `hashlib`/`hmac` integration.

mod support;

use objects::dict::Dict;
use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};

fn execute(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<stdlib hash test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::exact(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let name = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let func = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, func, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

// Per-target budget by design: two Match interpreters, no driver/reentry matrix.
// The full stdlib/vector fixture has no stress: 14 million-byte digests use 1,000
// updates apiece, and boundary vectors cover each algorithm's block and padding sizes.
// The native-only stress fixture creates five hashes and two copies, with no stdlib imports.
#[test]
fn vectors_native_apis_and_stdlib_integration() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let source = [VECTORS, INTEGRATION].concat();
    execute(vm, &source);
}

#[test]
fn native_hash_roots_under_gc_stress() {
    let mut interp = support::start(support::config(vm::Driver::Match, false, true));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    execute(vm, STRESS);
}

const INTEGRATION: &str = r#"
import _sha2, _sha1, _md5, _sha3, _blake2, warnings
assert sorted(vars(_sha2)) == ['SHA224Type', 'SHA256Type', 'SHA384Type', 'SHA512Type', '_GIL_MINSIZE', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'sha224', 'sha256', 'sha384', 'sha512'], '_sha2 surface'
assert sorted(vars(_sha1)) == ['SHA1Type', '_GIL_MINSIZE', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'sha1'], '_sha1 surface'
assert sorted(vars(_md5)) == ['MD5Type', '_GIL_MINSIZE', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'md5'], '_md5 surface'
assert sorted(vars(_sha3)) == ['_GIL_MINSIZE', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'implementation', 'sha3_224', 'sha3_256', 'sha3_384', 'sha3_512', 'shake_128', 'shake_256'], '_sha3 surface'
assert sorted(vars(_blake2)) == ['BLAKE2B_MAX_DIGEST_SIZE', 'BLAKE2B_MAX_KEY_SIZE', 'BLAKE2B_PERSON_SIZE', 'BLAKE2B_SALT_SIZE', 'BLAKE2S_MAX_DIGEST_SIZE', 'BLAKE2S_MAX_KEY_SIZE', 'BLAKE2S_PERSON_SIZE', 'BLAKE2S_SALT_SIZE', '_GIL_MINSIZE', '__doc__', '__loader__', '__name__', '__package__', '__spec__', 'blake2b', 'blake2s'], '_blake2 surface'
for module in (_sha2, _sha1, _md5, _sha3, _blake2):
    assert module._GIL_MINSIZE == 2048, ('GIL threshold metadata', module.__name__)
for constructor in (_sha2.sha224, _sha2.sha256, _sha2.sha384, _sha2.sha512, _sha1.sha1, _md5.md5, _sha3.sha3_224, _sha3.sha3_256, _sha3.sha3_384, _sha3.sha3_512, _sha3.shake_128, _sha3.shake_256, _blake2.blake2b, _blake2.blake2s):
    h = constructor(data=b'abc', usedforsecurity=False)
    expected_type = {'sha224': 'SHA224Type', 'sha256': 'SHA256Type', 'sha384': 'SHA384Type', 'sha512': 'SHA512Type'}.get(h.name, h.name)
    assert type(h).__name__ == expected_type, ('native type name', h.name)
    assert repr(h).startswith('<' + type(h).__module__ + '.' + expected_type + ' object at 0x'), ('native repr', h.name)
    assert h.block_size == block_sizes[h.name], ('native block size', h.name)
    length_args = (47,) if h.name.startswith('shake_') else ()
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter('always')
        assert h.hexdigest(*length_args) == constructor(string=b'abc').hexdigest(*length_args), ('legacy string keyword', h.name)
    assert [(w.category, str(w.message)) for w in caught] == [(DeprecationWarning, "the 'string' keyword parameter is deprecated since Python 3.15 and slated for removal in Python 3.19; use the 'data' keyword parameter or pass the data to hash as a positional argument instead")], ('string keyword warning', h.name)
    copy = h.copy()
    h.update(memoryview(bytearray(b'def')))
    assert copy.hexdigest(*length_args) == constructor(b'abc').hexdigest(*length_args), ('independent copy', h.name)
    assert h.hexdigest(*length_args) == constructor(b'abcdef').hexdigest(*length_args), ('incremental update after digest', h.name)
    assert h.digest(*length_args).hex() == h.hexdigest(*length_args), ('digest versus hex', h.name)
    for value, exception, message in [('abc', TypeError, 'Strings must be encoded before hashing'), (1, TypeError, 'object supporting the buffer API required'), (memoryview(b'abc')[::2], BufferError, 'memoryview: underlying buffer is not C-contiguous')]:
        try:
            h.update(value)
        except exception as error:
            assert str(error) == message, ('update buffer error', h.name, str(error))
        else:
            raise AssertionError(('expected buffer rejection', h.name))
    try:
        constructor(b'abc', string=b'x')
    except TypeError as error:
        assert str(error) == "'data' and 'string' are mutually exclusive and support for 'string' keyword parameter is slated for removal in a future version.", ('legacy keyword conflict', h.name)
    else:
        raise AssertionError(('expected keyword conflict', h.name))
    try:
        h.__reduce_ex__(4)
    except TypeError as error:
        assert str(error) == "cannot pickle '" + type(h).__module__ + '.' + expected_type + "' object", ('not picklable', h.name)
    else:
        raise AssertionError(('expected pickle rejection', h.name))
for cls in (_sha2.SHA224Type, _sha2.SHA256Type, _sha2.SHA384Type, _sha2.SHA512Type, _sha1.SHA1Type, _md5.MD5Type):
    try:
        cls()
    except TypeError as error:
        assert str(error) == "cannot create '" + cls.__module__ + '.' + cls.__name__ + "' instances", ('private hash construction', cls.__name__)
    else:
        raise AssertionError(('expected private construction rejection', cls.__name__))
for constructor in (_sha3.sha3_256, _sha3.shake_256):
    try:
        constructor(b'a', b'b')
    except TypeError as error:
        assert str(error) == 'sha3_224() takes at most 1 positional argument (2 given)', 'shared SHA3 argument parser name'
    else:
        raise AssertionError('expected SHA3 argument rejection')
shake = _sha3.shake_128(b'abc')
assert shake.digest(length=0) == b'' and shake.hexdigest(length=0) == '', 'zero-length XOF output'
assert shake._capacity_bits == 256 and shake._rate_bits == 1344 and shake._suffix == b'\x1f', 'SHAKE sponge metadata'
assert _sha3.sha3_256()._capacity_bits == 512 and _sha3.sha3_256()._suffix == b'\x06', 'SHA3 sponge metadata'
for value, exception, message in [(-1, ValueError, 'length cannot be negative'), (1 << 29, OverflowError, 'digest length is too large'), (1 << 64, OverflowError, 'Python int too large to convert to C ssize_t'), (-(1 << 64), OverflowError, 'Python int too large to convert to C ssize_t'), (1.2, TypeError, "'float' object cannot be interpreted as an integer")]:
    try:
        shake.digest(value)
    except exception as error:
        assert str(error) == message, ('SHAKE length error', value, str(error))
    else:
        raise AssertionError(('expected XOF length rejection', value))
for constructor, maximum, parameter_size in ((_blake2.blake2b, 64, 16), (_blake2.blake2s, 32, 8)):
    for keyword, value, exception, message in [('digest_size', 0, ValueError, 'digest_size for ' + constructor.__name__ + ' must be between 1 and ' + str(maximum) + ' bytes, got 0'), ('key', b'x' * (maximum + 1), ValueError, 'maximum key length is ' + str(maximum) + ' bytes, got ' + str(maximum + 1)), ('salt', b'x' * (parameter_size + 1), ValueError, 'maximum salt length is ' + str(parameter_size) + ' bytes, got ' + str(parameter_size + 1)), ('person', b'x' * (parameter_size + 1), ValueError, 'maximum person length is ' + str(parameter_size) + ' bytes, got ' + str(parameter_size + 1)), ('fanout', 256, ValueError, "'fanout' must be between 0 and 255"), ('depth', 0, ValueError, "'depth' must be between 1 and 255"), ('leaf_size', 1 << 32, OverflowError, "'leaf_size' is too large"), ('node_depth', 256, ValueError, "'node_depth' must be between 0 and 255"), ('inner_size', maximum + 1, ValueError, "'inner_size' must be between 0 and " + str(maximum))]:
        try:
            constructor(**{keyword: value})
        except exception as error:
            assert str(error) == message, ('BLAKE parameter validation', constructor.__name__, keyword, str(error))
        else:
            raise AssertionError(('expected BLAKE parameter rejection', keyword))
    assert constructor.MAX_DIGEST_SIZE == constructor.MAX_KEY_SIZE == maximum, 'BLAKE size constants'
    assert constructor.PERSON_SIZE == constructor.SALT_SIZE == parameter_size, 'BLAKE salt/person constants'
    assert constructor(salt=b's', person=b'p').digest() == constructor(salt=b's' + bytes(parameter_size - 1), person=b'p' + bytes(parameter_size - 1)).digest(), 'BLAKE salt/person zero padding'
import hashlib, hmac, io, random
import _hashlib
assert hashlib.algorithms_guaranteed == set(official), 'guaranteed algorithms'
assert sorted(hashlib.algorithms_available) == ['blake2b', 'blake2s', 'md5', 'md5-sha1', 'ripemd160', 'sha1', 'sha224', 'sha256', 'sha384', 'sha3_224', 'sha3_256', 'sha3_384', 'sha3_512', 'sha512', 'sha512_224', 'sha512_256', 'shake_128', 'shake_256', 'sm3'], 'OpenSSL-backed algorithm availability'
assert hashlib.sha256 is _hashlib.openssl_sha256 and type(hashlib.sha256(b'')).__name__ == 'HASH', 'hashlib prefers _hashlib constructors'
assert type(hashlib.new('ripemd160')).__name__ == 'HASH' and type(hashlib.blake2b()).__module__ == '_blake2', 'hashlib.new routing'
assert hashlib.pbkdf2_hmac('sha256', b'pw', b'salt', 100).hex() == '2abfac6a729e5abcc10c42850d51f912edf82c8cfb33d09a7e983c271d54d993', 'PBKDF2 through _hashlib'
assert hasattr(hashlib, 'scrypt'), 'scrypt through _hashlib'
assert hashlib.new('SHA256', b'abc').hexdigest() == official['sha256'][1], 'hashlib.new legacy uppercase alias'
try:
    hashlib.new('not-a-hash')
except ValueError as error:
    assert str(error) == 'unsupported hash algorithm not-a-hash', 'hashlib.new unsupported name'
else:
    raise AssertionError('expected unsupported algorithm rejection')
assert hashlib.file_digest(io.BytesIO(b'abc'), 'sha256').hexdigest() == official['sha256'][1], 'file_digest BytesIO buffer'
class Reader:
    def __init__(self): self.done = False
    def readable(self): return True
    def readinto(self, buffer):
        if self.done: return 0
        self.done = True
        buffer[:3] = b'abc'
        return 3
assert hashlib.file_digest(Reader(), hashlib.sha256, _bufsize=5).hexdigest() == official['sha256'][1], 'file_digest readinto loop'
assert hmac.new(b'key', b'message', 'sha256').hexdigest() == '6e9ef29b75fffc5b7abae527d58fdadb2fe42e7219011976917343065f58ed4a', 'HMAC SHA256'
assert hmac.digest(b'key', b'message', 'sha256') == hmac.new(b'key', b'message', 'sha256').digest(), 'one-shot HMAC'
r = random.Random()
r.seed('text')
assert [r.random() for _ in range(5)] == [0.8711565613554825, 0.9895832005373244, 0.8072215152643788, 0.798361722208967, 0.5669578065063943], 'text random seed SHA512 integration'
"#;

const STRESS: &str = r"
import _sha2, _sha3, _blake2, _sha1, _md5
h = _sha2.sha256(b'a')
class Exporter:
    def __buffer__(self, flags):
        h.update(b'b')
        return memoryview(b'c')
h.update(Exporter())
copy = h.copy()
h.update(memoryview(bytearray(b'd')))
assert copy.hexdigest() == 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad', 'stress reentrant buffer exporter and hash copy'
assert h.digest() != copy.digest(), 'stress independently rooted digest bytes'
shake = _sha3.shake_128(b'abc')
assert shake.digest(32).hex() == '5881092dd818bf5cf8a3ddb793fbcba74097d5c526a6d35f97b83351940f2cc8', 'stress XOF output allocation'
blake = _blake2.blake2b(b'abc', digest_size=16, key=b'key')
other = blake.copy()
blake.update(b'd')
assert other.hexdigest() == '2cf02ae16ac225ee731f9d359d8a1c38', 'stress keyed BLAKE state copy'
assert _sha1.sha1(b'abc').hexdigest() == 'a9993e364706816aba3e25717850c26c9cd0d89d', 'stress SHA1 output'
assert _md5.md5(b'abc').hexdigest() == '900150983cd24fb0d6963f7d28e17f72', 'stress MD5 output'
";

// Generated from the pinned CPython 3.14.6 native modules; no OpenSSL needed.
const VECTORS: &str = r##"
import _md5, _sha1, _sha2, _sha3, _blake2
constructors = {'md5': _md5.md5, 'sha1': _sha1.sha1, 'sha224': _sha2.sha224, 'sha256': _sha2.sha256, 'sha384': _sha2.sha384, 'sha512': _sha2.sha512, 'sha3_224': _sha3.sha3_224, 'sha3_256': _sha3.sha3_256, 'sha3_384': _sha3.sha3_384, 'sha3_512': _sha3.sha3_512, 'shake_128': _sha3.shake_128, 'shake_256': _sha3.shake_256, 'blake2b': _blake2.blake2b, 'blake2s': _blake2.blake2s}
official = {'md5': ['d41d8cd98f00b204e9800998ecf8427e',
         '900150983cd24fb0d6963f7d28e17f72',
         '8215ef0796a20bcaaae116d3876c664a',
         '03dd8807a93175fb062dfb55dc7d359c',
         '7707d6ae4e027c70eea2a935c2296f21'],
 'sha1': ['da39a3ee5e6b4b0d3255bfef95601890afd80709',
          'a9993e364706816aba3e25717850c26c9cd0d89d',
          '84983e441c3bd26ebaae4aa1f95129e5e54670f1',
          'a49b2446a02c645bf419f995b67091253a04a259',
          '34aa973cd4c4daa4f61eeb2bdbad27316534016f'],
 'sha224': ['d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f',
            '23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7',
            '75388b16512776cc5dba5da1fd890150b0c6455cb4f58b1952522525',
            'c97ca9a559850ce97a04a96def6d99a9e0e0e2ab14e6b8df265fc0b3',
            '20794655980c91d8bbb4c1ea97618a4bf03f42581948b2ee4ee7ad67'],
 'sha256': ['e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855',
            'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad',
            '248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1',
            'cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1',
            'cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0'],
 'sha384': ['38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b',
            'cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7',
            '3391fdddfc8dc7393707a65b1b4709397cf8b1d162af05abfe8f450de5f36bc6b0455a8520bc4e6f5fe95b1fe3c8452b',
            '09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039',
            '9d0e1809716474cb086e834e310a4a1ced149e9c00f248527972cec5704c2a5b07b8b3dc38ecc4ebae97ddd87f3d8985'],
 'sha512': ['cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e',
            'ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f',
            '204a8fc6dda82f0a0ced7beb8e08a41657c16ef468b228a8279be331a703c33596fd15c13b1b07f9aa1d3bea57789ca031ad85c7a71dd70354ec631238ca3445',
            '8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909',
            'e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973ebde0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b'],
 'sha3_224': ['6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7',
              'e642824c3f8cf24ad09234ee7d3c766fc9a3a5168d0c94ad73b46fdf',
              '8a24108b154ada21c9fd5574494479ba5c7e7ab76ef264ead0fcce33',
              '543e6868e1666c1a643630df77367ae5a62a85070a51c14cbf665cbc',
              'd69335b93325192e516a912e6d19a15cb51c6ed5c15243e7a7fd653c'],
 'sha3_256': ['a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a',
              '3a985da74fe225b2045c172d6bd390bd855f086e3e9d525b46bfe24511431532',
              '41c0dba2a9d6240849100376a8235e2c82e1b9998a999e21db32dd97496d3376',
              '916f6061fe879741ca6469b43971dfdb28b1a32dc36cb3254e812be27aad1d18',
              '5c8875ae474a3634ba4fd55ec85bffd661f32aca75c6d699d0cdcb6c115891c1'],
 'sha3_384': ['0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac3713831264adb47fb6bd1e058d5f004',
              'ec01498288516fc926459f58e2c6ad8df9b473cb0fc08c2596da7cf0e49be4b298d88cea927ac7f539f1edf228376d25',
              '991c665755eb3a4b6bbdfb75c78a492e8c56a22c5c4d7e429bfdbc32b9d4ad5aa04a1f076e62fea19eef51acd0657c22',
              '79407d3b5916b59c3e30b09822974791c313fb9ecc849e406f23592d04f625dc8c709b98b43b3852b337216179aa7fc7',
              'eee9e24d78c1855337983451df97c8ad9eedf256c6334f8e948d252d5e0e76847aa0774ddb90a842190d2c558b4b8340'],
 'sha3_512': ['a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26',
              'b751850b1a57168a5693cd924b6b096e08f621827444f70d884f5d0240d2712e10e116e9192af3c91a7ec57647e3934057340b4cf408d5a56592f8274eec53f0',
              '04a371e84ecfb5b8b77cb48610fca8182dd457ce6f326a0fd3d7ec2f1e91636dee691fbe0c985302ba1b0d8dc78c086346b533b49c030d99a27daf1139d6e75e',
              'afebb2ef542e6579c50cad06d2e578f9f8dd6881d7dc824d26360feebf18a4fa73e3261122948efcfd492e74e82e2189ed0fb440d187f382270cb455f21dd185',
              '3c3a876da14034ab60627c077bb98f7e120a2a5370212dffb3385a18d4f38859ed311d0a9d5141ce9cc5c66ee689b266a8aa18ace8282a0e0db596c90b0a7b87'],
 'shake_128': ['7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef263cb1eea988004b93103cfb0aeefd2a686e01fa4a58e8a3639ca8a1e3f9ae57e2',
               '5881092dd818bf5cf8a3ddb793fbcba74097d5c526a6d35f97b83351940f2cc844c50af32acd3f2cdd066568706f509bc1bdde58295dae3f891a9a0fca578378',
               '1a96182b50fb8c7e74e0a707788f55e98209b8d91fade8f32f8dd5cff7bf21f54ee5f19550825a6e070030519e944263ac1c6765287065621f9fcb3201723e32',
               '7b6df6ff181173b6d7898d7ff63fb07b7c237daf471a5ae5602adbccef9ccf4b37e06b4a3543164ffbe0d0557c02f9b25ad434005526d88ca04a6094b93ee57a',
               '9d222c79c4ff9d092cf6ca86143aa411e369973808ef97093255826c5572ef58424c4b5c28475ffdcf981663867fec6321c1262e387bccf8ca676884c4a9d0c1'],
 'shake_256': ['46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762fd75dc4ddd8c0f200cb05019d67b592f6fc821c49479ab48640292eacb3b7c4be',
               '483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739d5a15bef186a5386c75744c0527e1faa9f8726e462a12a4feb06bd8801e751e4',
               '4d8c2dd2435a0128eefbb8c36f6f87133a7911e18d979ee1ae6be5d4fd2e332940d8688a4e6a59aa8060f1f9bc996c05aca3c696a8b66279dc672c740bb224ec',
               '98be04516c04cc73593fef3ed0352ea9f6443942d6950e29a372a681c3deaf4535423709b02843948684e029010badcc0acd8303fc85fdad3eabf4f78cae1656',
               '3578a7a4ca9137569cdf76ed617d31bb994fca9c1bbf8b184013de8234dfd13a3fd124d4df76c0a539ee7dd2f6e1ec346124c815d9410e145eb561bcd97b18ab'],
 'blake2b': ['786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce',
             'ba80a53f981c4d0d6a2797b69f12f6e94c212f14685ac4b74b12bb6fdbffa2d17d87c5392aab792dc252d5de4533cc9518d38aa8dbf1925ab92386edd4009923',
             '7285ff3e8bd768d69be62b3bf18765a325917fa9744ac2f582a20850bc2b1141ed1b3e4528595acc90772bdf2d37dc8a47130b44f33a02e8730e5ad8e166e888',
             'ce741ac5930fe346811175c5227bb7bfcd47f42612fae46c0809514f9e0e3a11ee1773287147cdeaeedff50709aa716341fe65240f4ad6777d6bfaf9726e5e52',
             '98fb3efb7206fd19ebf69b6f312cf7b64e3b94dbe1a17107913975a793f177e1d077609d7fba363cbba00d05f7aa4e4fa8715d6428104c0a75643b0ff3fd3eaf'],
 'blake2s': ['69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9',
             '508c5e8c327c14e2e1a72ba34eeb452f37458b209ed63a294d999b4c86675982',
             '6f4df5116a6f332edab1d9e10ee87df6557beab6259d7663f3bcd5722c13f189',
             '358dd2ed0780d4054e76cb6f3a5bce2841e8e2f547431d4d09db21b66d941fc7',
             'bec0c0e6cde5b67acb73b81f79a67a4079ae1c60dac9d2661af18e9f8b50dfa5']}
block_sizes = {'md5': 64, 'sha1': 64, 'sha224': 64, 'sha256': 64, 'sha384': 128, 'sha512': 128, 'sha3_224': 144, 'sha3_256': 136, 'sha3_384': 104, 'sha3_512': 72, 'shake_128': 168, 'shake_256': 136, 'blake2b': 128, 'blake2s': 64}
messages = [b'', b'abc', b'abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq', b'abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu']
random_data = bytes.fromhex('8e9d7255540d4a05444f00fe835b848fb09f028850df1633b3e334c04dfa5200fc9185f00f4c14ecf6a4322027d422082beecd2ad0d3b41be28ab40d354875666b1b5e98c4fa726d147b40dbf4a76dc86b547ea252423793f08cfd4ffcdfe8a825fda69af33e877b1312abe3a7c6971769007f0e9fa5f0f3c2cb080ca64d09723533b027542179647639bb0070975c10c475ba8938261c2707b4865295de41cfaf068eef0a5c50a1cb5a2ee4dbea4f368e2845e4943523207bd1b5925fad4dcfa8ded1862e2a84a3d908c20da23577590de4764dac600a95cca8aa5f8cff1d1c586161cce0e96ac6afecdaf949de5a8992860d2b340127d9ceabb6ee199399d773516cf444359f569f8ed05b488be2abac4ff572d785685f69bf68d124585eb4738f6c5802526ce7a539f9198e13db066ba04a42be642f1877839aa5f2fec646bcfcc76870801889be728504d8dc8d81c5')
boundaries = [('md5', 0, 'd41d8cd98f00b204e9800998ecf8427e'),
 ('md5', 1, 'f1663aba9ffae5338b6382a24b2e5377'),
 ('md5', 55, 'ffb9dc532d3ce59db56dad1e1b55c35c'),
 ('md5', 56, '7a172fe526330f54d4ffacfddd2b4cb8'),
 ('md5', 57, 'f582bfbae441cbb9adcc79d9f02527f2'),
 ('md5', 63, 'ccd91b37778fdbd50d7f4b5927ef6945'),
 ('md5', 64, '184ccb14cd581b479f8a977b2e3bb00d'),
 ('md5', 65, '21ed9008bf3e9ed5711b4f5327e8bf2c'),
 ('md5', 127, '16a4edbf8bda411184fb26c2fa638b44'),
 ('md5', 128, '460b71b6049fdf5f0b309af91ec9312a'),
 ('md5', 129, '42cda4028fb3ffeeabe00c6902f29434'),
 ('sha1', 0, 'da39a3ee5e6b4b0d3255bfef95601890afd80709'),
 ('sha1', 1, '66b8c256f4b4f6ce36ec1abededf1826f91b05d2'),
 ('sha1', 55, '9f63fa432ee222ceec79cdcd5abd459ffb1c7c5f'),
 ('sha1', 56, '915d97653cb65350376c98091d982a00f608e0bc'),
 ('sha1', 57, '204731d152f03b07cef0d004012a87e1fbe8e072'),
 ('sha1', 63, 'bb0d8d15e3d7c5a0ba04e7190b96fbd4d4c5db4f'),
 ('sha1', 64, 'd179b0471053de495eaf1103d193f0867caac628'),
 ('sha1', 65, 'cafa854f69f87807e3d98800b85dd330655db5a5'),
 ('sha1', 127, '3a3ea3f45683aea63d5222d2899c4ca0d45642d0'),
 ('sha1', 128, '509c20c45a77620fd9b43a987eecc9386a6a30af'),
 ('sha1', 129, '595373dfc092f4f870ec07e3b7cea96c2fd94711'),
 ('sha224', 0, 'd14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f'),
 ('sha224', 1, '7f6515e995aea8009112708d1d450c1d3b9cb37261fcd5e35a8a014d'),
 ('sha224', 55, '67117e35b158f3a092774503ebffbece8cab7ddf7e348048bb344ee8'),
 ('sha224', 56, 'd75462bfc10354ba4961cf462c42e5f501e37d6e363f17613f8da9ef'),
 ('sha224', 57, 'e6350edeb617a5c114f972eabac1a3768518a76d204680579d3ff7c0'),
 ('sha224', 63, '0424cf8088448124b1eaee258f89f44c65a56bb6711a0ff61523e20d'),
 ('sha224', 64, 'c107bd98a850f5c2bb9f95eaf0c33219347a86ab72df5f123dc5e5a8'),
 ('sha224', 65, '1097305376fe08fc321a329899bf16e3c2b417c7b92ff4a2465a15cd'),
 ('sha224', 127, '9206ffa72f35f123b9d0e1e1990bb0ccb892fac30c7a901ba0a1aae6'),
 ('sha224', 128, '49ee4b20bcb8bd3f9ca40e2af71391c0c5a9e82b668ec20bdf676402'),
 ('sha224', 129, 'ad769e06c009e946c917918344e77eb49ccc49c6aca480979eb38ed3'),
 ('sha256', 0, 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'),
 ('sha256', 1, '949f94d858ef6ad1333164d796a0d777fd82f9155ece7d6fad68c0b992f0e7af'),
 ('sha256', 55, '69132c2e6040beb346e50068b70554d5461fdcd782c4af9561c63e1c7f05ea86'),
 ('sha256', 56, '0cad59c0059604e90b7d99164beb4007ff7904e0849e595bfc77f756e3d37230'),
 ('sha256', 57, 'a7d2bbe88a5d1f9f0b15ff497259cb8d3942fb387c4bb2b72d1b20c979ce3690'),
 ('sha256', 63, '3f375e469d67db9816227208b83011a2646712ff0689db5a980992b0fba6d5e4'),
 ('sha256', 64, '3fb7853b5a1c91e3e98bc5a615e7492e32e328261e560bbd9f257226a6e69aeb'),
 ('sha256', 65, 'dafa19a502d027170fbc0fd05ec6e75d7e85de3848a7e77b353856d736c1dbf9'),
 ('sha256', 127, 'f32ef963d551cd2a11c5a2fe00915913033b1843cedc84e1d7e582cdbebfce74'),
 ('sha256', 128, 'ca7d018fa33559f23997f7421f2d2e7690eacd7fbba108aa46b3e9ebea91e979'),
 ('sha256', 129, '5034f3e77228271069ca45bd6bed387402c4f9d75c241cde26c58821b32c4f45'),
 ('sha384', 0, '38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b'),
 ('sha384', 1, '5c636e3951ea32bf1f9d0595e7f36cfcc3b2695b5bf663bc7ebf1bde702efb0f14f9a34985ee4d27c9a7fabac9ca636d'),
 ('sha384', 111, '3a35da399eb978567b28387ced52f2d76dbee37c0906f57a8b60ac3bda25cea391b6891028ab7ebf33b8f26719607303'),
 ('sha384', 112, '747c509986a2ce29d9b2c82cb597f84af21207ef073047b6d9fb7b7c222f745ada38bc430678fdb57b8a2803413552b6'),
 ('sha384', 113, 'df79e48d0e39f8bd682c0eda489b1b84c2af4706480ef21fabd9c391ee695e3a9b4d0c1160113b676ab1691c8a930f5f'),
 ('sha384', 127, 'fb082d26947b50adf3db29cd05e22b21c710a7cc5671994535382de31e65c02336583ffbb080632d6cd146f8b1fbc6c8'),
 ('sha384', 128, '9354d66a109c92a05797ad5deb97bf4844cc0e4a29d11531ff9e3a82169f105fa16115606de0e6ca215877f04b418548'),
 ('sha384', 129, 'c0b45be5c6e11bfc020fcc5129affe6cd0c2fcfbfab5f8ee1826ab59d334666a1106994d319dac4a19943e969da61d2b'),
 ('sha384', 255, '9f82dd9fdbd1ac243c823ce220834620a4ed5d7a92fe84156381d808e0b7177d78d895347230a28b04219c04cb392d5c'),
 ('sha384', 256, 'f87004fc14e20dc0d8300158232ef49a2c37fdd3a88d4b2c5dc0ef25e0c224ad4b11de93d46c56d01d89edf0b494e748'),
 ('sha384', 257, 'e38da18cbfbfc7f37c5192c3c255df95866331afa7442101745560c38ad1706774187127467c7e752dcb00f4ac26d00a'),
 ('sha512',
  0,
  'cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e'),
 ('sha512',
  1,
  'b8bc14723efddaf7df04b8e292594505d54c0b696e31fece1ebbc659069fe5439b0ce2d29e58dc8e9a0fa980bc9e0f16a6147c9915d769c881e75000e0082a4d'),
 ('sha512',
  111,
  'a3ed5c620883522643e8c37270e346198860b4808cbc99f3c13229ff49574ca7a747182dacd6b4ee89834780cd8b3d16c381954be7817597feea72b1345ba6ff'),
 ('sha512',
  112,
  '0ab5dd9b7078dd795e1e08b163d34ab088f0101fb011bee084ff70ddfd62de00fd6ccf2421e8f6ab08d43385290f06415b8d86164d655713a98f6d93e9d7ad86'),
 ('sha512',
  113,
  '3cf1d3ed18063c9c18c6bac6bb0dca7ede9a82e766a6003767c3789fce4f1b8b765b74a045b72ec91a3c9a92960733f32ee500273c1bf56870805b4ccc13e513'),
 ('sha512',
  127,
  '8ec042cc84b14b60b16085fa9adb2b2a0f834859e1b13fd1c2667d30f3a55bfc53919b02511fff6ea542e81486bbc4eb6856afa679df9bc7ced915ed613c92b0'),
 ('sha512',
  128,
  '0cf1e06133f68cb742bc58d129023abb64ea85ab3d7e740ad22fb4f63643dca744ecd932093995d76ed74b87f95f1b9655469c4cef1b08a1cf1c45d1af4c1d77'),
 ('sha512',
  129,
  'accf43b1950210e580bb4e7e88a96fff787edba5c464d0aee113ab920013bb1f4a0583678dffb5d9500bf2449e1cd9897e7ae3dacd3284fd3cc185f91b782228'),
 ('sha512',
  255,
  'b990bab99536f9d7bb1705ef847411071149f456ae4aa6f74def42f2b411d1bb41f4df679adb0d8553720d8d5cc3d64482b8b5911bc819e15b10a3d8bb00d6f7'),
 ('sha512',
  256,
  'e792c321b6338f61e0375777c0a564c26ff894c819d5536858cd0c7687ad08e643baf4a2c2416cf160a31a3743eb891a121bffbc300b33dfa5b3cacc87ea1f89'),
 ('sha512',
  257,
  '09a05362eed8bb67ef3300b3cac89066d22e7ad44b766c1174b29f05954983c96c1e1f77a68b6577bda8d2891fb9e5217a2d55e59d8078eb607ff9198d827ff8'),
 ('sha3_224', 0, '6b4e03423667dbb73b6e15454f0eb1abd4597f9a1b078e3f5b5a6bc7'),
 ('sha3_224', 1, '136556f47838ab408ee07d9d03087af9ec92af01f2965b20bee0858e'),
 ('sha3_224', 143, '5d81170e73acc76dacc425d2953d7b6738d29b6bde35d0b7f3397860'),
 ('sha3_224', 144, '83a6701472def1a5ea52344fe05b061641e1ff269882ab43c99ae877'),
 ('sha3_224', 145, 'a7ebf237e0cbcf01704e5f601fdd048f9af683bab717a891480845fb'),
 ('sha3_224', 287, '6023ce6da20b124a0e4f30b40f83db6ad2b1e7e407046223702708ae'),
 ('sha3_224', 288, '69657ab6ec09391d2060064ed0d55a250479179bd772826f79b8c112'),
 ('sha3_224', 289, '82b08e0bffb61dffb68f5cc9d02e4cb7aba6a9f5f48891decf7f7e44'),
 ('sha3_256', 0, 'a7ffc6f8bf1ed76651c14756a061d662f580ff4de43b49fa82d80a4b80f8434a'),
 ('sha3_256', 1, 'a75e7c3151b59d086e1aa92ea7423fc90470614b997f4d1a5e465591992a0871'),
 ('sha3_256', 135, 'd70d71b2ff0593bf89f968cc055ff22a5ea5f83c5cfdf8be97e8f436ed92bb24'),
 ('sha3_256', 136, '39d3fab8d9a0abfcbc29d9c09b2177057a1654efb3b4cf9cd8c7499fb7c8aa6d'),
 ('sha3_256', 137, '2a79bf0041b8d2a123a952b824dcbfa9649bf318b2b218b7e8df66f6e37c8ac5'),
 ('sha3_256', 271, 'e2536cc5b0ab585be1d715b6759dc51263cffdfb3f2903522e5d4b7d3359513a'),
 ('sha3_256', 272, 'f97954f712001ea5a43eee74338b8db3b50d4d9e266de583d8a6c0bdb6a05e1a'),
 ('sha3_256', 273, '468150288004aafd3629ba7ed094b7ca7a7720bf5dc73532b635ad34ce4d5362'),
 ('sha3_384', 0, '0c63a75b845e4f7d01107d852e4c2485c51a50aaaa94fc61995e71bbee983a2ac3713831264adb47fb6bd1e058d5f004'),
 ('sha3_384', 1, '15a40b7c1456b0a228ac33c5387d47ba9d18cb81b3e68c30c6b98792df0dcc684b26e1c88be9f89286151211b751a54f'),
 ('sha3_384', 103, 'd335f465fcb80624be1c64a2faf0d54b06b9352db0ee768c320dd537760d6149c4309531b0df8e6bf61875c56c7c7103'),
 ('sha3_384', 104, 'ae29c03c9f76723ef86b5d2395d6e1bc7cecc8106104c49a4810019f75e810bb1a765dc71d04b16d9a07cb5289ac8a31'),
 ('sha3_384', 105, 'dce867b1609b97b68f6bb92345b8f071083ed83930a9f8657441c10d1478034145ce3ec3b4dddd8f332b1810c3b33f00'),
 ('sha3_384', 207, '869968d1025ecf450dcc38845f65985362bad3eaeb7ff58ef0999232bc9d408937b9e99e0d157a66258f78e0b0a63c71'),
 ('sha3_384', 208, '8340ffdc060a8598421ba934b43d4b93833d352b5210506ea4b554e44bb89f244b1bac23d82c3be7a713053d0852cd3e'),
 ('sha3_384', 209, '96530204852d38e63de81383879b070fa7d202f4884be2587d975907c698258abca9934a9143fd2dcf40fc90307eba59'),
 ('sha3_512',
  0,
  'a69f73cca23a9ac5c8b567dc185a756e97c982164fe25859e0d1dcc1475c80a615b2123af1f5f94c11e3e9402c3ac558f500199d95b6d3e301758586281dcd26'),
 ('sha3_512',
  1,
  '252f2a84bfec03c021205921192d61646a684f7d0399dd2c7ceaf1381d97983c14345bcd56a51d5e5e1f3e42c05b9396dbebac245bff1fdc428328b744230edd'),
 ('sha3_512',
  71,
  '84ed2c8cb377516593d6a348920104921214fc523383e4b3a146273fc51f4263ac6af2c4cdf31a101c3eda4ff2274b367b98b02cd5a7d22288b244ba62bef92c'),
 ('sha3_512',
  72,
  'f22758b1b8ece517c5fc09e6abe16ee7a6a30dc2afe681cf6247512ed3683346afa5eeb10d5902ad3d1238d891b4a477dd72d268e9a03ddb3500709a4f5a69b4'),
 ('sha3_512',
  73,
  'c4e0c6ab1bc7be347974fda5c0732995d0c0389d7eec71cc6ba7c4ac03fa898520753d149e10fef9f80a5f5590c4fae980b05f68457db600535cc0d2a3da4e57'),
 ('sha3_512',
  143,
  '0e542f3567f3677b025e8faf5afa910d0e386058360869be4a3eac5814ac6fd9dba2ec29399bdea3283b6363af3b05cfc9acd9b8e6536af193134b34613d1c7f'),
 ('sha3_512',
  144,
  'b5257e5c902b70b0a3874344eef50ae5a4ad91fa5f62a56b620ddecd9e97183d84728341ae0fdda4df0b2dd63ec1aa30055718d810e9c378658395e17d45fcd4'),
 ('sha3_512',
  145,
  'aea5424d8b5d13dff01fd5c0f789e66b0445fd3e41b3aed89d6008414600fbfe75b045bf09e961cf542d40f5bbabbc32227860f87246dfeae4e2483347d63bda'),
 ('shake_128',
  0,
  '7f9c2ba4e88f827d616045507605853ed73b8093f6efbc88eb1a6eacfa66ef263cb1eea988004b93103cfb0aeefd2a686e01fa4a58e8a3639ca8a1e3f9ae57e235b8cc873c23dc62b8d260169afa2f75ab916a58d974918835d25e6a435085b2badfd6dfaac359a5efbb7bcc4b59d538df9a04302e10c8bc1cbf1a0b3a5120ea17cda7cfad765f5623474d368ccca8af0007cd9f5e4c849f167a580b14aabdefaee7eef47cb0fca9767be1fda69419dfb927e9df07348b1966'),
 ('shake_128',
  1,
  '55bca1a549a498e898a1f665fb68b929b8fe0c2503d084f2be895b432a252b2c178fa261ae07eec186580af366b9eb58e2d27db55be3b558dc16d98cb412e5b6709430f6f0c278de32e178663f78654885abfa6818a0c772c40e8140fb701695f463d6977c42c6692118bfc401807b12f9d875fa4e4adf6d24d4f474fa1c94838b7cddea7563ba5f7688c4eaf505e47088c0d04d33905a2414181e986db66f3a20fc517287f62514e549003139cffdd1c121944a9c3c889a7f'),
 ('shake_128',
  167,
  '5c91f46b2f2d2b601558607cdb8668728689ca54ad2e91df139aa144e6c13d149804e0d911a78b959e3ea8768e3b7b9412179d97df71939cf74dcdc2d41ee142e42bd6ed30584378a01d51f6463a33f6e48b9fbbe316444981208a044a916d8d1de4f1f0aced416fb1495d8b72ca62e39cf45a4bac6142ab1aa912035ad73a63a95ccda2ef5d2ebf1c4b8a3935c25a0c653bc8ef5a26b94ea66700cd6091a7304f1321e1fd7ee4599c673363a8caf01641131014cf3447dc7a'),
 ('shake_128',
  168,
  '335b86dadd1529ab24be211d7978b4600effc25b9853e35e48b81cbb35582b24345b40beab383c35b384896a372292f1ae41c80b4f14775ead1328f174cf35c0c55ce61acacca9a4abe1bb4c487ab1987a4b8a00411c79432d9960a5aca82ec167eaf8c3d0ef5f574890d24ff8e8a88fc3a27ea0a08eb494f255a83bbdf1c0bc365bbe95a4fc8f24607297c1da8b61fbff5c513263b73023cdb425847dbaf4eeb3aa8501e0182084c3dc110fc15741da0c390f5c2e07aa0fdf'),
 ('shake_128',
  169,
  'bbb5f6bcdba6a15e5bdbaee08c9b4d2ff3e9d6ac41269ec783847f2d4a9e7a70d4058fba2c9600e203d5aeb44418e4257fb8a522a24c8fb5bb685318e13db95962f9c2b5b4bdb432b366e9e226c40da4de8015134fadad631898d8227b2797990da27513bed2c3ec99949fde80c78bc8f0ca6b325109e728235e1466a54baeb9a2adf2720e0b1b1a5f8e4588bcc1f9a76e3ef709741d22955a41d5decdc0ed08ae55633cfc5842b2ddfcaf2b901a5a1a35bf37e68e324c4de2'),
 ('shake_128',
  335,
  'f7799a13804a03badb54bd8f7cfc5f6379d7b496b092262d7f775f729ce1e94e6ce3efdcd2a70fc683f835b31787ba4d46968a9cce84027250a1f9ae1674f1cec24fefe914c603c437728d4121ca1141035b67b021fd768cb9665c97cf41b91c4a5f004dfd9f11e807a6a3fc48d632a2ce2bdffb07a65b6dfe8bdafd78e8f1f7f947e5306ab73194e5c975b48dabcf55c210b598aed606d7601106174af882678026dc16ebedd7cc432decb7a3a0ed8fc933088b892731e42f'),
 ('shake_128',
  336,
  '535d28f879ee1a08a5c62fb6fbd38f68df6818c8ecef0be52705c4ac7b77faf1183b47825d5545c4e7fcf5c9f1e04ae287ecf89cc569b25235bbeada47b34cf676f551e9d8e399759344505fef20d4c4a06158430d134ce677db77a0afdd25a727504e77f6818b07f0b865ebeec9d1f39c06cf716ff7c23944a8ba6e26e9930eeafb6963d5a0fc52fd7a53735d816e271d75996c0fd651efd4a3a3fd9060ae4ef6b58df6ffee4d0a05ccada60cfcce00cac0c634c12c2e55ef'),
 ('shake_128',
  337,
  '26b3c4aba8b1fc44c2b3ca24016e3bd3e17722af81e946355fe23eb85d7be04cb683e416a7a4f7400aa7bcb806cc84b6ead00d5b7f3a23afc11e3682c209273d916f3f137260b8a541e4eab74e19202560bc8d6f0f75193404f706775592e69aaa249b74a238447286d5d18a077502a82e5789128bdca12ac8d72b01365555a83b08b27cf1bab9ee58b780b0aa7688a402fc0003043b3a4067fb51266d2b108be7dd9a79cb4e830a1df76e58178a6e4fe59881865df177d5ea'),
 ('shake_256',
  0,
  '46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762fd75dc4ddd8c0f200cb05019d67b592f6fc821c49479ab48640292eacb3b7c4be141e96616fb13957692cc7edd0b45ae3dc07223c8e92937bef84bc0eab862853349ec75546f58fb7c2775c38462c5010d846c185c15111e595522a6bcd16cf86f3d122109e3b1fdd943b6aec468a2d621a7c06c6a957c62b54'),
 ('shake_256',
  1,
  'cb60644067135ad64bb6ad2c1f403943f25df90c24c83d5aaf04d538cafd473d989270d772ae80b371f2bd694910a0c52d7cdeb7c2ae58fe0b5097733794370814befddeccd12dc37445c44c52b8263d033018dca3f72509736cffd8a490ea049c6d62ee453a4021f8cfe3c788fbf2eadf17d035866ea12eb372bec718fa9cea2790ec087f6d662b0b1314d377bf3a266b844574ddfdac0091'),
 ('shake_256',
  135,
  '51a9443560a270953592bdaee5430d857a976ef0febf94c90bd7f60c143ed427cd42e64c5cf08429dc69e7ef319441bf55ff5dafcbec905a67223bcc56271e1e4faaf775c52a6c24ba9e33aef1b6982352254f04ca0c1a39be375ac3f7f7fdf58020fe22b97f02c9baf7dbecb067922a7da82bbfeeb99ccda9312e72370a36fb0c12b7a9f6d5418158b9ff893de091e4ea5c9c5f4439177441'),
 ('shake_256',
  136,
  'd43bc6721bf6e219029ea8c589e153e81cfe2665dfcf86bc6b794938d5c200b15b11c890fb0d8194bda88eedef668205662201d81bc3b33953f7d3544e37e3f94aa54cc2fe6901c0cf30ca966835e5b63e07c0132d7d611e147d7fc7a71163d2d1cc632cf91bfdfde6c2f199740d91dabeb91ca1b644fbc2eaea09040ca64983958a1184232407d747f823406f44c940065a489ad085509f82'),
 ('shake_256',
  137,
  '5b5b379928d367257cc11bcd2886bf1aecf479ebfcc3dee5261d01e632f6ac92ed0af4120fb14b9e7745916dc4af0b9000e3901665ba25bd5aa8f5b6045e784426a87893e404eab3d0029b7baf6782658b9fe2af98f047b1994b518dfd9995d86bba269a54641854dde79898a798c2876973a7e351ead2da0a64a5b529217d6312f421d44fb0fb68718478a944838f4a64ce3dab88c040e80a'),
 ('shake_256',
  271,
  '2ce9922503af44fb8dd48b0739914420433eb9d25f3f22d7a82714c4d4cce9571a2667cc168ef2daf29ba7918bf111de2cc1a7ffb6a674ff033ca00244ab41173d9f2e31a7fcc0f16975659aad9e375ceb4661a2d68f144a4e9753a453ba66b91afad8eb0119d8213384176ae1329b4109afcc22ca1bf98223e1f6912be97a097a52e9038b48ee454b589138c9e90992c9d91eabc50589f71a'),
 ('shake_256',
  272,
  '3a66adf81982ff2bdecdc970fca2ad84d225833f15a83bdadba6d2f95da27308f13f8ee9af0d1c0f3099f24b4dfe0795b3941d2d5ae120f5fc9ef7c18ece27c5a8e60d23d080aa0e27119136f5febf043995f679ecfdac17086d3c6df28855b0724293e5f09cee109fc6b9eb807b17c3fc233fc58c84fae3b3b143ee7b8257500ac27a44ca7e4ebbffd6a60b88506fb67acd9db03c97019ca7'),
 ('shake_256',
  273,
  '6e9ed1eaa465e4ad62f184ac54905d2bb6fcaae3a4a34f949f6a0800cb6ff79cf290f0867bc21fd37bece6474499bbbd4538ddbce017bbe5c86546e16b5e0e72e949d15a8847c3c8f36b7ffdc5a5ba0bf4fedd8a72b1b25edd0b03ff5a160004b365de253bd0a0c80adcdb5600c9205be0979a814cd5840991b21d59e3ad7c19913e436c32bc0293a58961104dce0f483f4d70da76336884f6'),
 ('blake2b',
  0,
  '786a02f742015903c6c6fd852552d272912f4740e15847618a86e217f71f5419d25e1031afee585313896444934eb04b903a685b1448b755d56f701afe9be2ce'),
 ('blake2b',
  1,
  'dc9adc5916ef8c8053ae0a78954d9efc3cad756cce1ba1429ead4db7128cf853b4d49a2be9a55b80b8903f29224af80f11f111f7e573549ffdf9bfa39984936c'),
 ('blake2b',
  127,
  'e1984414cef459a03c0f23ce3ce86b589388eb2741433637efd60c2ea8cabafd95e834b3b5d0ae1efa0406577da4595bfe83b10b55bffed2066620fab0d3ad6e'),
 ('blake2b',
  128,
  'b2467d2486275a02c232951db97d164b6a8569c969ef89adda057c439e7b2905266d4d3e9167c0491bea712a345db39e50c687614521b798c10fe7eb05117eaf'),
 ('blake2b',
  129,
  '0bef8f86e653fb92b079669bbe5a58707b792088c5c13d5e00e40134447067a63cb12da7cc2cfbe22e3074ac186a8a81624b8085816d377a5ef66e1b27c4d080'),
 ('blake2b',
  255,
  '08d053a1da7cea05b2127043462ac7435837b5ea7712875f68b1ebce1fd5e66df5ff360417ca9dc2e65c9854507ccac8ee816a2c3ae1e9675ef71951f0c11dbb'),
 ('blake2b',
  256,
  '0347339b99580347c9abd1492880d0f2994e127976c37d94f68d07baf268caebfbda509ddd8ebdc7671f544fa632aada92b4c7311dd9ba18c44757fae24ecbaa'),
 ('blake2b',
  257,
  'efe6c8d7a992334466942d3c4a34dbc78cd27f1f35eb3d9e76f1fe1722386144c8489008a1019d528d772eccf696ed6c437919d50356c6aeeea7813253b2bf1e'),
 ('blake2s', 0, '69217a3079908094e11121d042354a7c1f55b6482ca1a51e1b250dfd1ed0eef9'),
 ('blake2s', 1, 'f1dc82bc09e41006ea53b96533120742b1cc9fc1b9d981c36c75d57e07a99e62'),
 ('blake2s', 63, '3f16804a7de4b1975cf7e5a4f2573904f078ac724237d895cc5209eb0bb0a389'),
 ('blake2s', 64, 'e70faebcbecf21aca8aa5f06390096efb6ad3e6bead43f1537f862aba54985b9'),
 ('blake2s', 65, 'e8c33bd7077705c80eb82f0efb77ce89679e74b68112516bb02b67c8e0568660'),
 ('blake2s', 127, '0bddeeb2ccb41b5d52f76a237c84a6ac5f0ffa6fd947931546daceca8be5de1b'),
 ('blake2s', 128, '6939931f92d42ba7377a5450d6ac58e7e954e3dff7d607043fe505fdb3bd6625'),
 ('blake2s', 129, 'a1b13a383460bc1d040dd43734bf28eb144a99c800f771b4edf00646ab25c69a')]
blake_vectors = [('blake2b',
  0,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?"},
  '10ebb67700b1868efb4417987acf4690ae9d972fb7a590c2f02871799aaa4786b5e996e8f0f4eb981fc214b005f42d2ff4233499391653df7aefcbc13fc51568'),
 ('blake2b',
  127,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?"},
  'd8ef4952ff0c66cf7a1fc6e6a2da66898d92ab88e3b187ee1daf8b425f9f9b3b703df7a315e01b8f890ae89cebe6da3c569bb2badc93cf7b87ab0fcb532f76cf'),
 ('blake2b',
  128,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?"},
  'ee35939fb3f6da6ffb0c7c73f8f3483095e6c055447f683e6653e5a481d48e29fae42e2de8317c7d4204db85d0b434832fceed2003f4730c43d3c3b6167fe74c'),
 ('blake2b',
  129,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?"},
  '7991aff3df269c32a7dc0d9fe8c18f16e23c3b7ddb9ecc5b04d4ae3c446a79d2ae88125f22ab7697b207bf264452066e5c6a9a8e5d01b76ea7a09c3265a81521'),
 ('blake2b',
  257,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?"},
  '479f32fe771f50498e0dfca0e38eb3ab41f7b15b5f393c6af419d4ac45b51078f0e6216b0b7a30cad0ec12f37fa5007cb08e862732ee524f73dc7374a7cff939'),
 ('blake2b', 0, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '27'),
 ('blake2b', 127, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '1a'),
 ('blake2b', 128, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, 'a1'),
 ('blake2b', 129, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '1e'),
 ('blake2b', 257, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, 'f8'),
 ('blake2b',
  0,
  {'digest_size': 63,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?",
   'person': b'\x0f\x0e\r\x0c\x0b\n\t\x08\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f'},
  '4496848274b928c3ecc377dd1e14d1adb63cc503c01bbbc31ed898d9ef7b9e9b74a5ce2dfe44e6ff0a021a04283bc8eae11b713561bd9f61ce65b5e09c106a'),
 ('blake2b',
  127,
  {'digest_size': 63,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?",
   'person': b'\x0f\x0e\r\x0c\x0b\n\t\x08\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f'},
  'ec09c057a639c3ccd0cb9a3a92c16c16fd36d8b5b19732ed872c4147a8f722184653fabe3991c228ae3ce2b66387540c17c258b49e3601ee5ec45bcc3ff0a5'),
 ('blake2b',
  128,
  {'digest_size': 63,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?",
   'person': b'\x0f\x0e\r\x0c\x0b\n\t\x08\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f'},
  'e76d634f8088a1fb70c083afdc9a590186a2b444c5ac5df5bb4910177b91d5f69cbf96cefff09c13823402b661d7bca0311b6a7588850c15d535887a8024db'),
 ('blake2b',
  129,
  {'digest_size': 63,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?",
   'person': b'\x0f\x0e\r\x0c\x0b\n\t\x08\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f'},
  '45cd968c1dfe842149fe89c1667f3bae73cab0db034d1582c916595038bf0c10f96ddb8f51a144881da031f668ba808a6b1b5cbbeef262fed8b81f893d4299'),
 ('blake2b',
  257,
  {'digest_size': 63,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f !"#'
          b"$%&'()*+,-./0123456789:;<=>?",
   'person': b'\x0f\x0e\r\x0c\x0b\n\t\x08\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f'},
  '4d671af0debe416045ff208b237d8417f069dda0b69fcd57ebc1db81f81b7316cd2ecc366768a55c5c67f46c0cda097b36fd6f34b0b57e266c30c02b081d7c'),
 ('blake2b',
  0,
  {'depth': 3, 'fanout': 2, 'inner_size': 64, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'ff7a5b31bbbbac866601ee271bf29116771c2ba16c81ebc35f59efbdda5b7299b8ed117e342f18985daf322f2b2e5a43575b6ebb0b3bc84617fc92b95be256e0'),
 ('blake2b',
  127,
  {'depth': 3, 'fanout': 2, 'inner_size': 64, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  '447d23b95492c6caae656e258fb02bc0f933866fcc6acb1e91b75cd5514b760a05183773cf60f82960e428ab87c0f5f96a7d9caecb742102ed8b54ef77dfff6d'),
 ('blake2b',
  128,
  {'depth': 3, 'fanout': 2, 'inner_size': 64, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  '516e432e39b5b64165be5b6458075f3d8fe62c77aded23e2318acecd01a26f1c62fe5d315711e5cd46e8a88e82f48cc657e245eae968e3d9a0adcc2c0b481104'),
 ('blake2b',
  129,
  {'depth': 3, 'fanout': 2, 'inner_size': 64, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'd83c83ba272b0da52399cf3bee61253f92b8809905a667cfa6ddb7c3511f3a84a9e6812ed3834a0e88f371a4a78e60dfad73d0054610cab330f7edbeb546712b'),
 ('blake2b',
  257,
  {'depth': 3, 'fanout': 2, 'inner_size': 64, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'c0aad398d9b368b9bb3dfac5d4b164d79b8603cbc02a2ea87a64ec800ec8be6e682fb51677b6de7a9a4649534f3d1e6347c322a78f722e2be8e81fcbbc7e6f5a'),
 ('blake2b',
  0,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 18446744073709551615},
  'a8591fd8110df0d22b45847de0df2443c4'),
 ('blake2b',
  127,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 18446744073709551615},
  '92ae8c80a0795c1aee0a2accdfaf04b535'),
 ('blake2b',
  128,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 18446744073709551615},
  '6801b8d22e5054cda8d9a769465bb71674'),
 ('blake2b',
  129,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 18446744073709551615},
  '7011f52542db02c22ea1784932082e88a9'),
 ('blake2b',
  257,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 18446744073709551615},
  'f1e45f4046724b42ae105eb6d21dd0c125'),
 ('blake2b',
  0,
  {'last_node': True},
  '05cc8cc53183c6fb48571cf02ad1984d562bdff1ef31e3db83725fe4a71b276a3e1206e2904286ceb87f292bca618fff58ee2cb65399d3e197dff83a45602d99'),
 ('blake2b',
  127,
  {'last_node': True},
  '2eeaa07f09a9632603c58ca06aa525ad32b4ffdc2df2444dda744488dc87a4e83f0e6d4de3037caeef7b2a769cfa030100216b868b017c4bd74f35aee2de50dc'),
 ('blake2b',
  128,
  {'last_node': True},
  'a446e2f74efdd40fdc7afd0450522ac2bd1008021f53f172681b4aecd71e7ee85f19d8fc1e34991c701159f16d0997e6909d503dadcbe2ef7c674a2650fd277e'),
 ('blake2b',
  129,
  {'last_node': True},
  'c578d615d15f5ab8caae21d46ac3e8f431516a24b4ca95ed61068e44a0bcfc8a67f709c84858d632f41343d09171071917a46498625f16ef7a786751bbb4c643'),
 ('blake2b',
  257,
  {'last_node': True},
  '40c43577c6fb3f9520689972aa44fd3cedcaba1581f157a32a68110e47cc90372b58f1021ccd4359602e0a7d17f19b4815a67ce92e1f1e0960c149306583afc5'),
 ('blake2s',
  0,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f'},
  '48a8997da407876b3d79c0d92325ad3b89cbb754d86ab71aee047ad345fd2c49'),
 ('blake2s',
  63,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f'},
  'f81b854dffe03e5d6acf89a4dc248efb5b4050f29f599e0e31b5c84bbba448b3'),
 ('blake2s',
  64,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f'},
  '9d56e1dbcbeb81b5e02a96a321ba719bd71ebb3330f650d88860ff454baa8970'),
 ('blake2s',
  65,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f'},
  'd6435a696afcd3551c8101f29f86c5970f622ff66de8f4d28a2e1e49ee8716d0'),
 ('blake2s',
  129,
  {'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f'},
  'd09d0a32f88e3960b5cfd39e27321bc91c0d9e9fe76a43793f34e6f2e0f9e355'),
 ('blake2s', 0, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '1b'),
 ('blake2s', 63, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '46'),
 ('blake2s', 64, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '69'),
 ('blake2s', 65, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '48'),
 ('blake2s', 129, {'digest_size': 1, 'key': b'k', 'person': b'p', 'salt': b's'}, '29'),
 ('blake2s',
  0,
  {'digest_size': 31,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f',
   'person': b'\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07'},
  '6296a4c1e33a3d2ac6c2243f57176e994e1f7dc65bca22462f29a4795372d7'),
 ('blake2s',
  63,
  {'digest_size': 31,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f',
   'person': b'\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07'},
  'e111d5047b4fa21381ef6fae453eee778fee9c4c13a6b1c080c1242925a882'),
 ('blake2s',
  64,
  {'digest_size': 31,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f',
   'person': b'\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07'},
  '171de65d6ecbdc8d2195c0fc35a0c0d16d0999f8bd2cee95f84eaeb159d6aa'),
 ('blake2s',
  65,
  {'digest_size': 31,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f',
   'person': b'\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07'},
  'edc22f525cf04a5b685a734b67001e9c2bb2274046af68fec87994b0c38cae'),
 ('blake2s',
  129,
  {'digest_size': 31,
   'key': b'\x00\x01\x02\x03\x04\x05\x06\x07\x08\t\n\x0b\x0c\r\x0e\x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\x1a\x1b\x1c\x1d\x1e\x1f',
   'person': b'\x07\x06\x05\x04\x03\x02\x01\x00',
   'salt': b'\x00\x01\x02\x03\x04\x05\x06\x07'},
  '206109e4c6b8009cc0248fb72b29ef41b87f632f34b0cbe3f9f9adc2c14056'),
 ('blake2s',
  0,
  {'depth': 3, 'fanout': 2, 'inner_size': 32, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'a6cee0bcde67256e45cb676a7733e507d1adc55e03c83ab4393344603359f2eb'),
 ('blake2s',
  63,
  {'depth': 3, 'fanout': 2, 'inner_size': 32, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'b60722365646f6984c12066ded73975481678edda15de7838e37d0024bb30f0e'),
 ('blake2s',
  64,
  {'depth': 3, 'fanout': 2, 'inner_size': 32, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'a3932b4bc20f9c7713c092a5bfc038a5fabd65521314ae39dbd1f64de8a83c67'),
 ('blake2s',
  65,
  {'depth': 3, 'fanout': 2, 'inner_size': 32, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  '3bdef0369f0a6caabeb9b81b2bb00f37e800730f4d0963f296cc2435009612fd'),
 ('blake2s',
  129,
  {'depth': 3, 'fanout': 2, 'inner_size': 32, 'last_node': True, 'leaf_size': 4096, 'node_depth': 1, 'node_offset': 1108152157446},
  'dbc6f4c3a556933093ee6b4517c3e1e1c1b99e8d2dfa724fa8a63130d1fbf06f'),
 ('blake2s',
  0,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 281474976710655},
  '88f698c97b714140f03d60fe8dc3496f04'),
 ('blake2s',
  63,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 281474976710655},
  '06f37dcafc6b3bf05967cf88b8645b558b'),
 ('blake2s',
  64,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 281474976710655},
  '0c9a013eb8452cdfbdf91aa62dee376171'),
 ('blake2s',
  65,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 281474976710655},
  '9082084a261a9f5124408410f7a9c7baa2'),
 ('blake2s',
  129,
  {'depth': 255,
   'digest_size': 17,
   'fanout': 0,
   'inner_size': 0,
   'last_node': False,
   'leaf_size': 4294967295,
   'node_depth': 255,
   'node_offset': 281474976710655},
  '6fb7c717d0ea5d2ff22a6edc16cc608251'),
 ('blake2s', 0, {'last_node': True}, '24fc113c3dbe8c84493c7040aeaf0d68cc3b7bab0dcdae49dbbb4a70259d5c36'),
 ('blake2s', 63, {'last_node': True}, '36ebdebb9b3f31ac0564509791d799277beccdb47cbdc4b371e1fb1597bddcb2'),
 ('blake2s', 64, {'last_node': True}, '15c7f94f833d4734e4a092d72e18a5744be42db83173025882d42342126870c3'),
 ('blake2s', 65, {'last_node': True}, '039f3448b1bf85f445a8f08de451b9b13f45fae83c659b7d2398925e1f200ac0'),
 ('blake2s', 129, {'last_node': True}, 'e07652d60d42c383c7f7d3c7829ece934fdda688f6be5337545abfffc7ff803d')]

for name, expected in official.items():
    constructor = constructors[name]
    length_args = (64,) if name.startswith('shake_') else ()
    for message, digest in zip(messages, expected):
        h = constructor(message)
        assert h.hexdigest(*length_args) == digest, ('official message vector', name, message)
        assert h.digest(*length_args).hex() == digest, ('official raw digest vector', name, message)
    h = constructor()
    chunk = b'a' * 1000
    for _ in range(1000):
        h.update(chunk)
    assert h.hexdigest(*length_args) == expected[4], ('million a incremental vector', name)
for name, size, expected in boundaries:
    data = random_data[:size]
    length_args = (block_sizes[name] + 17,) if name.startswith('shake_') else ()
    constructor = constructors[name]
    assert constructor(data).hexdigest(*length_args) == expected, ('random boundary one-shot', name, size)
    h = constructor(data[:size // 2])
    h = h.copy()
    h.update(b'')
    h.update(data[size // 2:])
    assert h.hexdigest(*length_args) == expected, ('random boundary streamed copy', name, size)
    assert h.hexdigest(*length_args) == expected, ('repeated nondestructive digest', name, size)
for name, size, parameters, expected in blake_vectors:
    data = random_data[:size]
    constructor = constructors[name]
    h = constructor(**parameters)
    h.update(data[:size // 2])
    copy = h.copy()
    copy.update(data[size // 2:])
    assert copy.hexdigest() == expected, ('keyed salted personalized tree BLAKE vector', name, size, parameters)
"##;
