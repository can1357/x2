//! Tests core string behavior.

mod support;

use abi::Value;
use objects::{BuiltinType, Gc, HeapObject, MethodDef, NativeFn, PyResult, Rt, Type};
use objects::{call, container, descr, dict, intern, repr, slice, string, tuple, typeops};
use string::Str;

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("string allocation")
}

/// The allocation of an inline string: the fixed fields, the units and terminator, and for a
/// four-byte string its 16-byte `UTF-16` index at the next 8-byte boundary.
const fn inline_size(length: usize, width: usize) -> usize {
    let units = (length + 1) * width;
    size_of::<Str>() + if width == 4 { units.next_multiple_of(8) + 16 } else { units }
}

fn method(rt: &mut Rt, this: Value, name: &str, args: &[Value]) -> PyResult<Value> {
    let name = text(rt, name);
    let method = objects::attribute::getattr(rt, this, name)?;
    call::call(rt, method, args, Value::NONE)
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "Native callbacks use the fallible object-call ABI."
)]
fn return_bound_after_collection(rt: &mut Rt, bound: Value) -> PyResult<Value> {
    rt.collect();
    Ok(bound)
}
static CUSTOM_STR: MethodDef =
    MethodDef::method("__str__", NativeFn::NoArgs(return_bound_after_collection));

#[test]
fn raw_buffer_hash_matches_bytes_and_cpython() {
    let mut runtime = support::Runtime::new();
    runtime.shared_mut().hash_key = [0, 0];
    for (data, expected) in [
        (&b""[..], 0),
        (&b"abc"[..], -4_594_863_902_769_663_758),
        (&b"\0\xff"[..], -2_713_640_983_873_221_217),
        (&b"abcdefgh"[..], 4_574_395_652_268_504_554),
    ] {
        let bytes = objects::bytes::from_bytes(&mut runtime, data).expect("bytes");
        let raw_hash = objects::hashing::hash_bytes(&runtime, data);
        assert_eq!(raw_hash, expected);
        assert_eq!(
            objects::hashing::hash(&mut runtime, bytes).expect("bytes hash"),
            raw_hash
        );
    }
}

#[test]
fn repeated_concat_allocates_linearly_and_preserves_published_prefixes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, slots| {
        let string = |value| Gc::<Str>::exact(value).expect("exact str");
        slots.set(0, text(rt, "abc"));
        slots.set(1, text(rt, "\0XYZ"));
        slots.set(2, rt.shared().consts.empty_str);
        let before = rt.heap().stats().bytes_allocated;
        for i in 0..640 {
            slots.set(
                2,
                string::concat(rt, string(slots[2]), string(slots[i & 1])).expect("append"),
            );
            if i == 31 {
                slots.set(3, slots[2]);
                string::hash(rt, string(slots[3]));
            } else if i == 32 {
                slots.set(6, slots[2]);
            }
        }
        // Fixed-size snapshots plus geometrically larger buffers, not a copy of every
        // growing prefix. The inline-copy baseline allocates over 700 KiB here.
        assert!(rt.heap().stats().bytes_allocated - before < 256 * 1024);
        let snapshot = "abc\0XYZ".repeat(16);
        let original = string(slots[3]);
        assert!(!original.has_inline_units());
        let hash = string::cached_hash(original).expect("snapshot was hashed before extension");
        // Fork at the old length without overwriting the next snapshot's "abc".
        slots.set(
            7,
            string::concat(rt, original, string(slots[1])).expect("same-width branch"),
        );
        // Widen two other branches to UCS-2, then just one to UCS-4.
        slots.set(0, text(rt, "Ω"));
        slots.set(1, text(rt, "語"));
        slots.set(
            4,
            string::concat(rt, original, string(slots[0])).expect("first branch"),
        );
        slots.set(
            5,
            string::concat(rt, original, string(slots[1])).expect("second branch"),
        );
        slots.set(0, text(rt, "😀"));
        slots.set(
            4,
            string::concat(rt, string(slots[4]), string(slots[0])).expect("widen"),
        );
        support::collect(rt);
        assert_eq!(support::text(slots[2]), "abc\0XYZ".repeat(320));
        assert_eq!(support::text(slots[3]), snapshot);
        assert_eq!(string::cached_hash(string(slots[3])), Some(hash));
        assert_eq!(support::text(slots[4]), format!("{snapshot}Ω😀"));
        assert_eq!(support::text(slots[5]), format!("{snapshot}語"));
        assert_eq!(support::text(slots[6]), format!("{snapshot}abc"));
        assert_eq!(support::text(slots[7]), format!("{snapshot}\0XYZ"));
    });
    runtime.verify_heap();
}

/// 1 KiB of ASCII: the piece the large-accumulation tests append.
fn kib_piece() -> String {
    (0..1024).map(|i| char::from(b'a' + (i % 26) as u8)).collect()
}

/// Where an out-of-line str's units live.
fn units_address(value: Value) -> usize {
    let text = Gc::<Str>::exact(value).expect("exact str");
    assert!(!text.has_inline_units(), "an out-of-line str");
    // SAFETY: an out-of-line str's prefix descriptor starts at `DATA_OFFSET` and holds the
    // pointer to its first unit at `PREFIX_UNITS_OFFSET`.
    unsafe {
        text.as_ptr()
            .cast::<u8>()
            .add(Str::DATA_OFFSET + Str::PREFIX_UNITS_OFFSET)
            .cast::<usize>()
            .read()
    }
}

/// `slots[to] = slots[left] + slots[right]`, out of line so no stale native reference to
/// the operands or the result outlives the call.
#[inline(never)]
fn append_into(rt: &mut Rt, slots: &mut abi::RootSlots<'_>, to: usize, left: usize, right: usize) {
    let string = |value| Gc::<Str>::exact(value).expect("exact str");
    let joined = string::concat(rt, string(slots[left]), string(slots[right])).expect("append");
    slots.set(to, joined);
}

/// An accumulation past the pool size keeps appending into the same buffer, grown in place,
/// so the strings published along the way and slices of them keep their text, and the
/// latest string still appends in place after an older one forked.
#[test]
fn a_large_accumulation_grows_in_place_and_keeps_its_prefixes() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 7, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        slots.set(1, rt.shared().consts.empty_str);
        let mut start = 0;
        for i in 0..1024 {
            append_into(rt, slots, 1, 1, 0);
            match i {
                63 => slots.set(2, slots[1]),
                399 => {
                    slots.set(3, slots[1]);
                    start = units_address(slots[1]);
                }
                499 => {
                    let latest = Gc::<Str>::exact(slots[1]).expect("exact str");
                    slots.set(5, string::substring(rt, latest, 5, 300_000).expect("slice of the latest"));
                }
                // A major while the latest string lives keeps the buffer's room.
                699 => support::collect(rt),
                _ => {}
            }
        }
        assert_eq!(units_address(slots[1]), start, "the buffer grew in place from 400 KiB to 1 MiB");
        assert_eq!(units_address(slots[3]), start);
        // An older string appends into a fork; the latest still appends in place.
        append_into(rt, slots, 4, 3, 0);
        assert_ne!(units_address(slots[4]), start);
        append_into(rt, slots, 1, 1, 0);
        assert_eq!(units_address(slots[1]), start);
        support::collect(rt);
        assert_eq!(support::text(slots[1]), piece.repeat(1025));
        assert_eq!(support::text(slots[2]), piece.repeat(64));
        assert_eq!(support::text(slots[3]), piece.repeat(400));
        assert_eq!(support::text(slots[4]), piece.repeat(401));
        assert_eq!(support::text(slots[5]), piece.repeat(500)[5..300_000]);
    });
    runtime.verify_heap();
}

/// Once the latest string of a large accumulation dies, a major collection gives back the
/// buffer's pages past the longest string still alive: a short prefix, kept directly and
/// through a shared slice, keeps only its own units. Appending to it then forks.
#[test]
fn a_major_trims_an_accumulation_only_a_short_prefix_keeps() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        slots.set(1, rt.shared().consts.empty_str);
        // One buffer from 400 KiB on (it grows in place to at least 1 MiB).
        for i in 0..1024 {
            append_into(rt, slots, 1, 1, 0);
            if i == 399 {
                slots.set(2, slots[1]);
            }
        }
        assert_eq!(units_address(slots[1]), units_address(slots[2]));
        let prefix = Gc::<Str>::exact(slots[2]).expect("exact str");
        slots.set(3, string::substring(rt, prefix, 10, 100_000).expect("slice of the prefix"));
        assert!(Gc::<Str>::exact(slots[3]).expect("exact str").is_slice());
        support::collect(rt);
        let kept = rt.heap().stats().live_bytes;
        slots.set(1, Value::NONE);
        support::collect(rt);
        let trimmed = rt.heap().stats().live_bytes;
        assert!(kept - trimmed >= 512 << 10, "a 1 MiB accumulation kept by a 400 KiB prefix: {kept} -> {trimmed}");
        assert_eq!(support::text(slots[2]), piece.repeat(400));
        assert_eq!(support::text(slots[3]), piece.repeat(400)[10..100_000]);
        let units = units_address(slots[2]);
        append_into(rt, slots, 4, 2, 0);
        assert_ne!(units_address(slots[4]), units, "a trimmed buffer's older string forks");
        support::collect(rt);
        assert_eq!(support::text(slots[4]), piece.repeat(401));
        assert_eq!(support::text(slots[2]), piece.repeat(400));
        assert_eq!(support::text(slots[3]), piece.repeat(400)[10..100_000]);
    });
    runtime.verify_heap();
}

/// A major while only a slice of an accumulation's latest string is alive trims nothing the
/// slice reads, and the slice's text survives.
#[test]
fn a_slice_of_the_latest_string_keeps_what_it_reads() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 4, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        slots.set(1, rt.shared().consts.empty_str);
        for _ in 0..1024 {
            append_into(rt, slots, 1, 1, 0);
        }
        let latest = Gc::<Str>::exact(slots[1]).expect("exact str");
        slots.set(2, string::substring(rt, latest, 1_000, 1_040_000).expect("slice"));
        slots.set(1, Value::NONE);
        support::collect(rt);
        assert_eq!(support::text(slots[2]), piece.repeat(1024)[1_000..1_040_000]);
    });
    runtime.verify_heap();
}

/// `slots[to] = slots[left] + slots[right]` as JavaScript joins them.
#[inline(never)]
fn join_into(rt: &mut Rt, slots: &mut abi::RootSlots<'_>, to: usize, left: usize, right: usize) {
    let string = |value| Gc::<Str>::exact(value).expect("exact str");
    let joined = string::concat_utf16(rt, string(slots[left]), string(slots[right])).expect("join");
    slots.set(to, joined);
}

/// `slots[to]` = the JavaScript template of `slots[parts]`.
#[inline(never)]
fn template_into(rt: &mut Rt, slots: &mut abi::RootSlots<'_>, to: usize, parts: [usize; 3]) {
    let parts = parts.map(|at| Gc::<Str>::exact(slots[at]).expect("exact str"));
    let joined = objects::format::js_template(rt, parts).expect("template");
    slots.set(to, joined);
}

/// `slots[1]` = `slots[0]` appended to itself, then `slots[piece]` `count` times.
#[inline(never)]
fn accumulate_into(rt: &mut Rt, slots: &mut abi::RootSlots<'_>, piece: usize, count: usize) {
    slots.set(1, slots[0]);
    for _ in 0..count {
        append_into(rt, slots, 1, 1, piece);
    }
}

/// A short string joined in front of a long accumulation is written just before it, in its
/// buffer; the result appends in place too. Only one string can take the room in front of
/// a given string: a second join in front of it copies. Every string keeps its text.
#[test]
fn joining_in_front_of_a_long_accumulation_writes_into_its_buffer() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        accumulate_into(rt, slots, 0, 400);
        slots.set(2, text(rt, "\x1b[?7l"));
        append_into(rt, slots, 3, 2, 1);
        assert_eq!(units_address(slots[3]) + 5, units_address(slots[1]), "written just before");
        append_into(rt, slots, 4, 3, 2);
        assert_eq!(units_address(slots[4]), units_address(slots[3]), "and appended after");
        append_into(rt, slots, 5, 2, 1);
        assert_ne!(units_address(slots[5]) + 5, units_address(slots[1]), "the room is taken");
        for round in 0..2 {
            let body = piece.repeat(401);
            assert_eq!(support::text(slots[1]), body, "round {round}");
            assert_eq!(support::text(slots[3]), format!("\x1b[?7l{body}"));
            assert_eq!(support::text(slots[4]), format!("\x1b[?7l{body}\x1b[?7l"));
            assert_eq!(support::text(slots[5]), format!("\x1b[?7l{body}"));
            support::collect(rt);
        }
    });
    runtime.verify_heap();
}

/// A JS template wrapping the latest string of a long accumulation copies none of it, and
/// a short string joined in front of the result, or after it, extends the same buffer.
#[test]
fn a_template_around_a_long_accumulation_copies_nothing() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        accumulate_into(rt, slots, 0, 400);
        let start = units_address(slots[1]);
        slots.set(2, text(rt, "\x1b[?7l"));
        slots.set(3, text(rt, "\x1b[?7h"));
        slots.set(5, text(rt, "\x1b[?2026h"));
        template_into(rt, slots, 4, [2, 1, 3]);
        assert_eq!(units_address(slots[4]) + 5, start);
        join_into(rt, slots, 4, 5, 4);
        assert_eq!(units_address(slots[4]) + 13, start);
        join_into(rt, slots, 4, 4, 3);
        assert_eq!(units_address(slots[4]) + 13, start);
        let body = piece.repeat(401);
        assert_eq!(support::text(slots[4]), format!("\x1b[?2026h\x1b[?7l{body}\x1b[?7h\x1b[?7h"));
        assert_eq!(support::text(slots[1]), body);
    });
    runtime.verify_heap();
}

/// A long join that has to copy (its parts are not an accumulation it can extend) lands in
/// a new buffer that later joins in front and after extend in place.
#[test]
fn a_long_copied_join_extends_in_place_afterwards() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 7, |rt, slots| {
        let long = kib_piece().repeat(300);
        slots.set(0, text(rt, &long));
        slots.set(1, text(rt, "ab"));
        append_into(rt, slots, 2, 1, 0);
        let start = units_address(slots[2]);
        append_into(rt, slots, 3, 1, 2);
        assert_eq!(units_address(slots[3]) + 2, start);
        append_into(rt, slots, 4, 3, 1);
        assert_eq!(units_address(slots[4]) + 2, start, "grew in place");
        template_into(rt, slots, 5, [1, 0, 1]);
        let wrapped = units_address(slots[5]);
        join_into(rt, slots, 6, 1, 5);
        assert_eq!(units_address(slots[6]) + 2, wrapped);
        support::collect(rt);
        assert_eq!(support::text(slots[2]), format!("ab{long}"));
        assert_eq!(support::text(slots[3]), format!("abab{long}"));
        assert_eq!(support::text(slots[4]), format!("abab{long}ab"));
        assert_eq!(support::text(slots[6]), format!("abab{long}ab"));
        assert_eq!(support::text(slots[0]), long);
    });
    runtime.verify_heap();
}

/// Joining in front of a two-byte accumulation widens a narrower head into the buffer; a
/// wider head copies; a lone high surrogate before the accumulation's lone low one joins
/// into one astral code point, as a copying JS join does.
#[test]
fn joins_in_front_of_a_wide_accumulation_keep_code_points() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 9, |rt, slots| {
        let mut first = vec![0xDE00_u32];
        first.extend([0x142_u32; 1023]);
        slots.set(0, string::from_code_points(rt, &first).expect("first piece"));
        slots.set(2, text(rt, &"ł".repeat(1024)));
        accumulate_into(rt, slots, 2, 200);
        let rest = "ł".repeat(1023 + 200 * 1024);
        slots.set(3, string::from_code_points(rt, &[0x61, 0xD83D]).expect("lone high"));
        template_into(rt, slots, 4, [3, 1, 2]);
        assert_eq!(support::text(slots[4]), format!("a\u{1F600}{rest}{}", "ł".repeat(1024)));
        join_into(rt, slots, 5, 3, 1);
        assert_eq!(support::text(slots[5]), format!("a\u{1F600}{rest}"));
        slots.set(6, text(rt, "ab"));
        join_into(rt, slots, 7, 6, 1);
        assert_eq!(units_address(slots[7]) + 4, units_address(slots[1]), "widened in front");
        slots.set(6, text(rt, "\u{1F600}"));
        join_into(rt, slots, 8, 6, 7);
        assert_ne!(units_address(slots[8]) + 2, units_address(slots[7]), "a wider head copies");
        support::collect(rt);
        let piece = |rt: &mut Rt, at: usize, start: usize, end: usize| {
            let text = Gc::<Str>::exact(slots[at]).expect("exact str");
            support::text(string::substring(rt, text, start, end).expect("slice"))
        };
        let n = 1024 + 200 * 1024;
        assert_eq!(piece(rt, 7, 0, 2), "ab");
        assert_eq!(piece(rt, 7, 3, n + 2), rest);
        assert_eq!(piece(rt, 8, 0, 3), "\u{1F600}ab");
        assert_eq!(piece(rt, 8, 4, n + 3), rest);
    });
    runtime.verify_heap();
}

/// Slices that start at the same unit of one text compare by their lengths alone (equality,
/// order, `startsWith`/`endsWith`), and like copies of their text.
#[test]
fn slices_sharing_their_start_compare_like_copies() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 8, |rt, slots| {
        let piece = kib_piece();
        slots.set(0, text(rt, &piece));
        accumulate_into(rt, slots, 0, 200);
        let whole = piece.repeat(201);
        let latest = Gc::<Str>::exact(slots[1]).expect("exact str");
        for (at, (start, end)) in [(2, (0, 100_000)), (3, (0, 100_000)), (4, (0, 100_001)), (5, (1, 100_001))] {
            slots.set(at, string::substring(rt, latest, start, end).expect("slice"));
        }
        slots.set(6, text(rt, &whole[..100_000]));
        let at = |index: usize| Gc::<Str>::exact(slots[index]).expect("exact str");
        assert_eq!(units_address(slots[2]), units_address(slots[4]), "the slices share their start");
        assert!(string::eq(at(2), at(3)) && string::eq(at(2), at(6)));
        assert!(!string::eq(at(2), at(4)) && !string::eq(at(2), at(5)));
        assert_eq!(string::compare(at(2), at(4)), core::cmp::Ordering::Less);
        assert_eq!(string::compare(at(4), at(2)), core::cmp::Ordering::Greater);
        assert_eq!(string::compare(at(2), at(3)), core::cmp::Ordering::Equal);
        assert_eq!(string::compare(at(4), at(5)), whole[..100_001].cmp(&whole[1..100_001]));
        assert!(string::utf16_affix(at(4), at(2), 0, false), "a longer slice starts with the shorter");
        assert!(!string::utf16_affix(at(2), at(4), 0, false));
        assert!(string::utf16_affix(at(1), at(5), 100_001, true));
        assert!(string::utf16_affix(at(1), at(2), 0, false) && string::utf16_affix(at(1), at(6), 0, false));
        assert_eq!(string::hash(rt, at(2)), string::hash(rt, at(6)));
    });
    runtime.verify_heap();
}

#[test]
fn keyed_source_hash_matches_cpython() {
    // CPython 3.14.6 MAGIC_NUMBER 2b0e0d0a, interpreted little-endian.
    let key = 0x0A0D0E2B;
    for (source, expected) in [
        (&b"abc"[..], 0x4A7BE9A5F61B466E_u64),
        (&b""[..], 0xA46A3A65CBB7F561),
        (&b"abcdefgh"[..], 0xDAED25CC2B3FF877),
        (&b"abcdefghi"[..], 0x2F8379A43F41635C),
    ] {
        assert_eq!(objects::hashing::keyed_hash(source, key), expected);
    }
}

#[test]
fn repeat_preserves_capi_width_and_decodes_pairs_only_for_utf16() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    // A C extension can request four-byte storage for text containing only BMP units.
    let points = [0xDC00_u32, 0xD800, 0xDC00, 0xD800];
    let source = string::new_zeroed(rt, points.len(), 0x10_FFFF).expect("over-wide str");
    // SAFETY: the fresh four-byte payload holds exactly these four code points.
    unsafe {
        string::fresh_data_ptr(source)
            .cast::<u32>()
            .copy_from_nonoverlapping(points.as_ptr(), points.len());
    }

    let value = source.value(rt);
    let python = objects::number::sequence_repeat(rt, value, 3).expect("Python repeat");
    let python = Gc::<Str>::exact(python).expect("exact str");
    assert_eq!(string::unit_width(python), 4);
    assert_eq!(string::code_points(python).collect::<Vec<_>>(), points.repeat(3));

    // UTF-16 joins the pair within each copy as well as across both boundaries.
    let js = string::repeat_utf16(rt, source, 3).expect("JS repeat");
    let js = Gc::<Str>::exact(js).expect("exact str");
    assert_eq!(
        string::code_points(js).collect::<Vec<_>>(),
        [0xDC00, 0x1_0000, 0x1_0000, 0x1_0000, 0x1_0000, 0x1_0000, 0xD800]
    );
    runtime.verify_heap();
}

#[test]
fn substring_reuses_full_ranges_and_copies_once_with_canonical_width() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let source = string::from_code_points(rt, &[0x1F600, 65, 233, 937, 0xD800, 0x10_FFFF])
        .expect("mixed-width source");
    let owner = Gc::<Str>::downcast(source).expect("str");
    let before = rt.heap().stats().objects_allocated;
    assert_eq!(
        string::substring(rt, owner, 0, 6).expect("full range"),
        source
    );
    assert_eq!(
        string::substring(rt, owner, 6, 6).expect("empty range"),
        rt.shared().consts.empty_str
    );
    assert_eq!(rt.heap().stats().objects_allocated, before);

    for (start, end, expected, width) in [
        (1, 3, &[65, 233][..], 1),
        (3, 5, &[937, 0xD800][..], 2),
        (0, 1, &[0x1F600][..], 4),
    ] {
        let before = rt.heap().stats().objects_allocated;
        let value = string::substring(rt, owner, start, end).expect("proper range");
        assert_eq!(rt.heap().stats().objects_allocated, before + 1);
        let value = Gc::<Str>::downcast(value).expect("substring");
        assert_eq!(string::code_points(value).collect::<Vec<_>>(), expected);
        assert_eq!(value.size(), inline_size(expected.len(), width));
    }
    assert_eq!(
        string::substring(rt, owner, 1, 2).expect("cached character"),
        rt.shared().consts.latin1_chars[65]
    );
    runtime.verify_heap();
}

#[test]
fn utf16_append_matches_materialized_ranges_without_the_extra_object() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let exact = |v| Gc::<Str>::exact(v).expect("exact string");
    for points in [
        &[65, 0, 233, 66][..],
        &[0x100, 65, 0xd800, 0xdc00, 66],
        &[0x1f600, 65, 233, 0xd800, 0xdc00, 0x1f680],
    ] {
        let source = exact(string::from_code_points(rt, points).expect("source"));
        let size = string::utf16_len(source);
        for prefix in [&[][..], &[65], &[0xdc00, 0xd800], &[0xd800, 0xdc00, 0xd800]] {
            let left = exact(string::from_code_points(rt, prefix).expect("prefix"));
            for start in 0..=size {
                for end in start..=size {
                    let slice = exact(string::utf16_substring(rt, source, start, end).expect("slice"));
                    let expected = exact(string::concat_utf16(rt, left, slice).expect("concat"));
                    let before = rt.heap().stats().objects_allocated;
                    let got = exact(string::append_utf16_substring(rt, left, source, start as i64, end as i64)
                        .expect("append"));
                    assert!(rt.heap().stats().objects_allocated - before <= 1, "temporary slice allocated");
                    assert!(string::eq(got, expected), "prefix={prefix:x?} points={points:x?} range={start}..{end}");
                    assert_eq!(string::unit_width(got), string::unit_width(expected));
                    assert_eq!(string::is_ascii(got), string::is_ascii(expected));
                }
            }
        }
    }
    runtime.verify_heap();
}

#[test]
fn getnewargs_and_sizeof_cover_all_string_representations() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    // CPython 3.14.6 __getnewargs__ is (an exact copy of the payload,).
    // __sizeof__ intentionally reports X2's allocation, not CPython's different headers.
    for input in ["", "abc", "é", "Ω", "😀"] {
        let source = text(rt, input);
        let arguments = method(rt, source, "__getnewargs__", &[]).expect("new arguments");
        assert_eq!(container::len(rt, arguments).expect("tuple length"), 1);
        let argument =
            container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
        assert!(argument.is_str());
        assert_eq!(support::text(argument), input);
        let expected = typeops::allocation_size(rt, source);
        let size = method(rt, source, "__sizeof__", &[]).expect("size");
        assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    }
    let source = string::from_code_points(rt, &[0xD800]).expect("surrogate");
    let arguments = method(rt, source, "__getnewargs__", &[]).expect("surrogate args");
    let argument =
        container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
    assert!(argument.is_str());
    assert_eq!(
        string::code_point_at(Gc::downcast(argument).expect("str"), 0),
        0xD800
    );
    let expected = typeops::allocation_size(rt, source);
    let size = method(rt, source, "__sizeof__", &[]).expect("surrogate size");
    assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    runtime.verify_heap();
}

#[test]
fn unchanged_subclass_operations_match_cpython_result_types() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let name = text(rt, "UnchangedString");
    let str_type = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[str_type]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("str subclass");
    let class = Gc::<Type>::downcast(class).expect("class");
    let zero = [Value::int(0).expect("small")];
    let absent = text(rt, "not-present");
    let replacement = text(rt, "x");
    let needle = text(rt, "a");
    let replace_miss = [absent, replacement];
    let replace_zero = [needle, replacement, zero[0]];
    let empty_spec = [text(rt, "")];
    let mapping = [dict::new(rt).expect("empty mapping")];

    // CPython 3.14.6 returns exact str for these unchanged operations,
    // independently of whether the subclass payload is ASCII, wide, or empty.
    for input in ["abc", "éΩ😀", ""] {
        let source = text(rt, input);
        let instance = typeops::call_type(rt, class, &[source], Value::NONE).expect("instance");
        let full = string::substring(
            rt,
            Gc::downcast(instance).expect("str"),
            0,
            input.chars().count(),
        )
        .expect("full substring");
        assert!(full.is_str());
        assert_ne!(full, instance);
        assert_eq!(support::text(full), input);
        for (name, args) in [
            ("strip", &[][..]),
            ("lstrip", &[][..]),
            ("rstrip", &[][..]),
            ("ljust", &zero[..]),
            ("rjust", &zero[..]),
            ("center", &zero[..]),
            ("zfill", &zero[..]),
            ("replace", &replace_miss[..]),
            ("replace", &replace_zero[..]),
            ("expandtabs", &[][..]),
            ("__format__", &empty_spec[..]),
        ] {
            let result = method(rt, instance, name, args).expect("unchanged method");
            assert!(result.is_str(), "{name}");
            assert_eq!(support::text(result), input, "{name}");
        }

        // The no-op nonempty format cases deliberately differ: CPython
        // preserves a nonempty subclass, but normalizes an empty result.
        for spec in ["s", "0", ".10s"] {
            let spec = text(rt, spec);
            let result = method(rt, instance, "__format__", &[spec]).expect("no-op format spec");
            if input.is_empty() {
                assert!(result.is_str());
            } else {
                assert_eq!(result, instance);
            }
            assert_eq!(support::text(result), input);
        }
        for (name, args) in [("format", &[][..]), ("format_map", &mapping[..])] {
            let result = method(rt, instance, name, args).expect("literal format");
            if input.is_empty() {
                assert!(result.is_str());
            } else {
                assert_eq!(result, instance);
            }
            assert_eq!(support::text(result), input);
        }
    }
    runtime.verify_heap();
}

#[test]
fn ascii_writer_fills_once_validates_and_preserves_singletons() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let calls = core::cell::Cell::new(0);
    let before = rt.heap().stats().objects_allocated;
    let value = string::from_ascii_fn(rt, 16, |units| {
        calls.set(calls.get() + 1);
        assert!(units.iter().all(|&unit| unit == 0));
        units.copy_from_slice(b"0123456789abcdef");
    })
    .expect("filled ASCII");
    assert_eq!(calls.get(), 1);
    assert_eq!(rt.heap().stats().objects_allocated, before + 1);
    let owner = Gc::<Str>::downcast(value).expect("str");
    assert_eq!(support::text(value), "0123456789abcdef");
    assert!(string::is_ascii(owner));
    assert!(!string::is_interned(owner));
    assert_eq!(string::cached_hash(owner), None);
    assert_eq!(owner.size(), size_of::<Str>() + 17);

    let empty = string::from_ascii_fn(rt, 0, |units| {
        calls.set(calls.get() + 1);
        assert!(units.is_empty());
    })
    .expect("empty ASCII");
    assert_eq!(empty, rt.shared().consts.empty_str);
    let single = string::from_ascii_fn(rt, 1, |units| {
        assert_eq!(units, &[0]);
        units[0] = b'A';
    })
    .expect("single ASCII");
    assert_eq!(single, rt.shared().consts.latin1_chars[65]);
    assert_eq!(calls.get(), 2);

    for length in [1, 17] {
        let invalid = string::from_ascii_fn(rt, length, |units| {
            units.fill(b'a');
            units[length - 1] = 0x80;
        });
        assert!(invalid.is_err());
        assert_eq!(
            support::describe_pending(rt),
            "SystemError: from_ascii_fn() fill produced non-ASCII bytes"
        );
        assert!(rt.catch(objects::Exc::SystemError));
    }
    let impossible = string::from_ascii_fn(rt, usize::MAX, |_| {
        panic!("an impossible allocation must not call fill");
    });
    assert!(impossible.is_err());
    assert!(rt.catch(objects::Exc::MemoryError));
    runtime.verify_heap();
}

#[test]
fn canonical_storage_surrogates_and_oracle_hashes() {
    let mut runtime = support::Runtime::new();
    runtime.shared_mut().hash_key = [0, 0];
    let rt = &mut *runtime;
    // CPython 3.14.6 with PYTHONHASHSEED=0, whose SipHash-1-3 key is all zero.
    for (points, expected_hash, width) in [
        (&[][..], 0, 1),
        (&[97, 98, 99][..], -4_594_863_902_769_663_758, 1),
        (&[0xE9][..], 6_047_309_291_227_476_195, 1),
        (&[0x3A9][..], -4_435_444_875_665_441_047, 2),
        (&[0x1F600][..], -3_536_540_696_076_613_844, 4),
        (&[0xD800][..], 5_926_611_903_945_376_553, 2),
        (&[97, 0xDCFF][..], -3_792_299_916_258_280_469, 2),
    ] {
        let value = string::from_code_points(rt, points).expect("code points");
        let owner = Gc::<Str>::downcast(value).expect("str");
        assert_eq!(string::len(owner), points.len());
        assert_eq!(owner.size(), inline_size(points.len(), width));
        assert_eq!(string::code_points(owner).collect::<Vec<_>>(), points);
        assert_eq!(string::hash(rt, owner), expected_hash);
        assert_eq!(string::cached_hash(owner), Some(expected_hash));
    }
    let invalid = string::from_code_points(rt, &[0x11_0000]);
    assert!(invalid.is_err());
    assert!(rt.catch(objects::Exc::ValueError));
    runtime.verify_heap();
}

#[test]
fn repr_quote_choice_nonprintables_and_ascii() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    for (points, expected, ascii) in [
        (&[39][..], "\"'\"", "\"'\""),
        (&[39, 34][..], "'\\'\"'", "'\\'\"'"),
        (
            &[0, 9, 10, 13, 92, 127][..],
            "'\\x00\\t\\n\\r\\\\\\x7f'",
            "'\\x00\\t\\n\\r\\\\\\x7f'",
        ),
        (
            &[0xE9, 0x3A9, 0x1F600][..],
            "'éΩ😀'",
            "'\\xe9\\u03a9\\U0001f600'",
        ),
        (
            &[0xD800, 0x2028, 0x2029, 0x10_FFFF][..],
            "'\\ud800\\u2028\\u2029\\U0010ffff'",
            "'\\ud800\\u2028\\u2029\\U0010ffff'",
        ),
    ] {
        let value = string::from_code_points(rt, points).expect("code points");
        assert_eq!(
            support::text(repr::repr(rt, value).expect("repr")),
            expected
        );
        assert_eq!(support::text(repr::ascii(rt, value).expect("ascii")), ascii);
    }
}

#[test]
fn weak_interning_hashes_and_canonical_sequence_results() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let a = text(rt, "not automatically interned Ω😀");
    let b = text(rt, "not automatically interned Ω😀");
    let a = intern::intern(rt, Gc::downcast(a).expect("str")).expect("intern");
    let b = intern::intern(rt, Gc::downcast(b).expect("str")).expect("intern");
    assert_eq!(a, b);
    let count = string::interned_count(rt);
    assert_ne!(count, 0);
    let duplicate = intern::intern(rt, Gc::downcast(a).expect("str")).expect("duplicate intern");
    assert_eq!(duplicate, a);
    assert_eq!(string::interned_count(rt), count);
    assert!(string::cached_hash(Gc::downcast(a).expect("str")).is_some());
    rt.collect();
    let c = text(rt, "not automatically interned Ω😀");
    assert_eq!(
        intern::intern(rt, Gc::downcast(c).expect("str")).expect("intern"),
        a
    );
    let item = container::getitem(rt, a, Value::int(-1).expect("small int")).expect("index");
    assert_eq!(support::text(item), "😀");
    let iterator = container::iter(rt, item).expect("iterator");
    assert_eq!(
        support::text(container::next(rt, iterator).expect("next").expect("item")),
        "😀"
    );
    assert_eq!(container::next(rt, iterator).expect("exhaustion"), None);
    let source = text(rt, "😀aΩb");
    let class = rt.ty(BuiltinType::Slice);
    let part = typeops::call_type(
        rt,
        class,
        &[Value::NONE, Value::NONE, Value::int(-1).expect("small int")],
        Value::NONE,
    )
    .expect("slice");
    assert!(Gc::<slice::Slice>::downcast(part).is_some());
    assert_eq!(
        support::text(container::getitem(rt, source, part).expect("slice result")),
        "bΩa😀"
    );
    let narrow = typeops::call_type(
        rt,
        class,
        &[Value::int(1).expect("small"), Value::int(2).expect("small")],
        Value::NONE,
    )
    .expect("slice");
    let narrow = container::getitem(rt, source, narrow).expect("narrow slice");
    assert_eq!(narrow, rt.shared().consts.latin1_chars[97]);
    runtime.verify_heap();
}

#[test]
fn str_subclasses_keep_storage_but_methods_return_exact_strings() {
    let mut runtime = support::Runtime::new();
    let rt = &mut *runtime;
    let name = text(rt, "S");
    let base = rt.ty(BuiltinType::Str).value(rt);
    let bases = tuple::from_slice(rt, &[base]).expect("bases");
    let namespace = dict::new(rt).expect("namespace");
    let metaclass = rt.ty(BuiltinType::Type);
    let class = typeops::call_type(rt, metaclass, &[name, bases, namespace], Value::NONE)
        .expect("subclass");
    let class = Gc::<Type>::downcast(class).expect("type");
    let source = text(rt, "é😀");
    let instance = typeops::call_type(rt, class, &[source], Value::NONE).expect("str subclass");
    assert!(!instance.is_str());
    assert!(Gc::<Str>::downcast(instance).is_some());
    for name in ["__str__", "lower", "upper", "strip"] {
        let value = method(rt, instance, name, &[]).expect("method");
        assert!(value.is_str());
    }
    let empty = text(rt, "");
    let result = method(rt, instance, "__add__", &[empty]).expect("concat");
    assert!(result.is_str());
    assert_eq!(support::text(result), "é😀");
    let missing = text(rt, "missing");
    let partition = method(rt, instance, "partition", &[missing]).expect("partition miss");
    assert_eq!(
        container::getitem(rt, partition, Value::int(0).expect("small")).expect("first"),
        instance
    );
    let partition = method(rt, source, "partition", &[instance]).expect("subclass separator");
    assert_eq!(
        container::getitem(rt, partition, Value::int(1).expect("small")).expect("separator"),
        instance
    );
    let custom = descr::new_native_function(rt, &CUSTOM_STR, instance).expect("native __str__");
    let name = text(rt, "__str__");
    typeops::type_setattr(rt, class, name, Some(custom)).expect("override __str__");
    let builtin = rt.ty(BuiltinType::Str);
    let custom_result =
        typeops::call_type(rt, builtin, &[instance], Value::NONE).expect("custom str result");
    assert_eq!(custom_result, instance);
    let replacement = text(rt, "replacement");
    let custom =
        descr::new_native_function(rt, &CUSTOM_STR, replacement).expect("replacement __str__");
    typeops::type_setattr(rt, class, name, Some(custom)).expect("replace __str__");
    let arguments = method(rt, instance, "__getnewargs__", &[]).expect("subclass new arguments");
    let argument =
        container::getitem(rt, arguments, Value::int(0).expect("small")).expect("argument");
    assert!(argument.is_str());
    assert_eq!(support::text(argument), "é😀");
    let expected = typeops::allocation_size(rt, instance);
    let size = method(rt, instance, "__sizeof__", &[]).expect("subclass size");
    assert_eq!(objects::int::to_i64(size), Some(expected as i64));
    let before = rt.heap().stats().objects_allocated;
    let full = string::substring(rt, Gc::downcast(instance).expect("str"), 0, 2)
        .expect("subclass full range");
    assert_eq!(rt.heap().stats().objects_allocated, before + 1);
    assert!(full.is_str());
    assert_ne!(full, instance);
    assert_eq!(support::text(full), "é😀");
    runtime.verify_heap();
}

/// A long proper range of a string's own canonical width shares its units; short ranges,
/// small fractions of the owner and ranges of a narrower canonical width are copied. Every
/// kind reads, hashes, compares, concatenates and exports like an inline copy.
#[test]
fn long_slices_share_units_of_every_width() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 6, |rt, slots| {
        let string = |value| Gc::<Str>::exact(value).expect("exact str");
        let points = |value| string::code_points(string(value)).collect::<Vec<u32>>();
        for (sample, width, ascii) in [
            ("ascii text, ", 1, true),
            ("caf\u{e9} cr\u{e8}me, ", 1, false),
            ("\u{8a9e}\u{6587} mixed, ", 2, false),
            ("rocket \u{1f680} launch, ", 4, false),
        ] {
            let base: String = sample.repeat(512 / sample.chars().count() + 1).chars().take(512).collect();
            let expected: Vec<u32> = base.chars().map(u32::from).collect();
            slots.set(0, text(rt, &base));
            let owner = string(slots[0]);
            assert_eq!(string::unit_width(owner), width);

            // A long range of the owner's width shares; its content and flags are canonical.
            slots.set(1, string::substring(rt, owner, 3, 400).expect("slice"));
            let slice = string(slots[1]);
            assert!(slice.is_slice() && !slice.has_inline_units(), "{sample:?}");
            assert_eq!(string::unit_width(slice), width);
            assert_eq!(points(slots[1]), expected[3..400]);
            assert_eq!(string::is_ascii(slice), ascii);

            // A slice of a slice shares the same owner's units.
            slots.set(2, string::substring(rt, slice, 10, 300).expect("slice of slice"));
            assert!(string(slots[2]).is_slice());
            assert_eq!(points(slots[2]), expected[13..303]);

            // Equal content in every storage kind: equality and the hash agree.
            let copy = string::from_code_points(rt, &expected[13..303]).expect("inline copy");
            slots.set(3, copy);
            assert!(string(slots[3]).has_inline_units());
            assert!(string::eq(string(slots[2]), string(slots[3])));
            assert_eq!(string::hash(rt, string(slots[2])), string::hash(rt, string(slots[3])));

            // Short ranges and small fractions of the owner are inline copies.
            slots.set(4, string::substring(rt, slice, 0, 63).expect("short"));
            assert!(string(slots[4]).has_inline_units());
            assert_eq!(points(slots[4]), expected[3..66]);
            slots.set(4, text(rt, &"x".repeat(1024)));
            slots.set(4, string::substring(rt, string(slots[4]), 0, 100).expect("small fraction"));
            assert!(string(slots[4]).has_inline_units());

            // Appending to a slice never writes into its owner.
            slots.set(4, text(rt, "!"));
            slots.set(5, string::concat(rt, slice, string(slots[4])).expect("append"));
            let mut appended = expected[3..400].to_vec();
            appended.push(u32::from('!'));
            assert_eq!(points(slots[5]), appended);
            assert_eq!(points(slots[0]), expected);
            assert_eq!(points(slots[1]), expected[3..400]);

            // C export is a terminated copy of exactly the slice's units.
            let data = string::data_ptr(rt, string(slots[2])).expect("export");
            let units = 290;
            // SAFETY: an exported str holds `units` units of its width and one zero unit.
            let exported: Vec<u32> = unsafe {
                (0..=units).map(|i| match width {
                    1 => u32::from(*data.add(i)),
                    2 => u32::from(*data.cast::<u16>().add(i)),
                    _ => *data.cast::<u32>().add(i),
                }).collect()
            };
            assert_eq!(exported[..units], expected[13..303]);
            assert_eq!(exported[units], 0);
        }

        // A range of a narrower canonical width is a narrower copy.
        let wide = format!("{}\u{8a9e}", "a".repeat(200));
        slots.set(0, text(rt, &wide));
        slots.set(1, string::substring(rt, string(slots[0]), 0, 150).expect("narrow range"));
        assert!(string(slots[1]).has_inline_units());
        assert_eq!(string::unit_width(string(slots[1])), 1);
        assert!(string::is_ascii(string(slots[1])));

        // A slice of an accumulation prefix shares the prefix's published units, and later
        // appends to the prefix's buffer leave it unchanged.
        slots.set(0, rt.shared().consts.empty_str);
        slots.set(1, text(rt, "abcdefgh"));
        for _ in 0..64 {
            slots.set(0, string::concat(rt, string(slots[0]), string(slots[1])).expect("append"));
        }
        assert!(!string(slots[0]).has_inline_units() && !string(slots[0]).is_slice());
        slots.set(2, string::substring(rt, string(slots[0]), 4, 500).expect("prefix slice"));
        assert!(string(slots[2]).is_slice());
        for _ in 0..64 {
            slots.set(0, string::concat(rt, string(slots[0]), string(slots[1])).expect("append"));
        }
        support::collect(rt);
        assert_eq!(support::text(slots[2]), "abcdefgh".repeat(64)[4..500]);
    });
    runtime.verify_heap();
}

#[inline(never)]
fn large_owner(rt: &mut Rt, size: usize) -> Value {
    text(rt, &"0123456789abcdef".repeat(size / 16))
}

/// A shared quarter of `owner` from offset 16. Out of line so that no stale native
/// reference to either string outlives the call.
#[inline(never)]
fn shared_quarter(rt: &mut Rt, owner: Value, size: usize) -> Value {
    let owner = Gc::<Str>::exact(owner).expect("exact str");
    let slice = string::substring(rt, owner, 16, 16 + size / 4).expect("slice");
    assert!(Gc::<Str>::exact(slice).expect("exact str").is_slice());
    slice
}

/// A shared slice keeps its owner alive, and the owner dies with the last slice.
#[test]
fn shared_slice_keeps_its_owner_alive_until_it_dies() {
    const SIZE: usize = 1 << 20;
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 2, |rt, slots| {
        slots.set(0, large_owner(rt, SIZE));
        slots.set(1, shared_quarter(rt, slots[0], SIZE));
        slots.set(0, Value::NONE);
        support::collect(rt);
        let pinned = rt.heap().stats().live_bytes;
        assert!(pinned >= SIZE, "owner reclaimed under a live slice: {pinned} live bytes");
        let expected = "0123456789abcdef".repeat(SIZE / 16)[16..16 + SIZE / 4].to_owned();
        assert_eq!(support::text(slots[1]), expected);
        slots.set(1, Value::NONE);
        support::collect(rt);
        let released = rt.heap().stats().live_bytes;
        assert!(pinned - released >= SIZE, "owner outlived its slice: {pinned} -> {released}");
    });
    runtime.verify_heap();
}

/// A JavaScript slice of four-byte text shares its units with its astral count already
/// known, and reads UTF-16 offsets like a copy, from before, inside and after each pair.
#[test]
fn utf16_slices_of_astral_text_share_and_index_like_copies() {
    let mut runtime = support::Runtime::new();
    abi::rooted(&mut *runtime, 3, |rt, slots| {
        let string = |value| Gc::<Str>::exact(value).expect("exact str");
        let source: String = (0..40).map(|i| if i % 7 == 3 { "\u{1f680}x".to_owned() } else { format!("ab{i}") }).collect();
        let units: Vec<u16> = source.encode_utf16().collect();
        slots.set(0, text(rt, &source));
        for (start, end) in [(0, units.len()), (5, units.len()), (10, 140), (11, units.len() - 1)] {
            let slice = string::utf16_slice(rt, string(slots[0]), start as i64, end as i64).expect("slice");
            slots.set(1, slice);
            let slice = string(slots[1]);
            let expected = &units[start..end];
            assert_eq!(string::utf16_len(slice), expected.len(), "{start}..{end}");
            for (i, &unit) in expected.iter().enumerate() {
                assert_eq!(string::utf16_unit_at(slice, i), Some(unit), "{start}..{end} at {i}");
            }
            assert_eq!(string::utf16_unit_at(slice, expected.len()), None);
            // A slice of the slice reads the same units again.
            let inner = string::utf16_slice(rt, slice, 3, i64::MAX).expect("slice of slice");
            slots.set(2, inner);
            let inner = string(slots[2]);
            assert_eq!(string::utf16_len(inner), expected.len() - 3);
            assert!((0..expected.len() - 3).all(|i| string::utf16_unit_at(inner, i) == Some(expected[i + 3])));
        }
        let shared = string::utf16_slice(rt, string(slots[0]), 4, i64::MAX).expect("suffix");
        assert!(string(shared).is_slice());
    });
    runtime.verify_heap();
}
