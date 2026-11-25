use super::*;

const OFFSET: u64 = 14_695_981_039_346_656_037;

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash = (*hash ^ u64::from(byte)).wrapping_mul(1_099_511_628_211);
    }
}

struct Row<'a> {
    hashes: &'a mut [u64],
    cursor: usize,
}

impl Row<'_> {
    fn bytes(&mut self, bytes: &[u8]) {
        hash_bytes(&mut self.hashes[self.cursor], bytes);
        self.cursor += 1;
    }

    fn text(&mut self, text: &str) {
        hash_bytes(&mut self.hashes[self.cursor], text.as_bytes());
        hash_bytes(&mut self.hashes[self.cursor], &[0]);
        self.cursor += 1;
    }

    fn mapping(&mut self, points: &[u32]) {
        hash_bytes(&mut self.hashes[self.cursor], &[points.len() as u8]);
        for &cp in points {
            hash_bytes(&mut self.hashes[self.cursor], &cp.to_le_bytes());
        }
        self.cursor += 1;
    }
}

#[test]
fn every_code_point_matches_cpython() {
    let mut actual = [OFFSET; tables::CHECKSUMS.len()];
    let mut reverse = OFFSET;
    for cp in 0..=0x10_FFFF {
        let mut row = Row {
            hashes: &mut actual,
            cursor: 0,
        };
        row.bytes(&[category(cp) as u8]);
        row.bytes(&[BIDI
            .iter()
            .position(|&value| value == bidirectional(cp))
            .expect("known bidi") as u8]);
        row.bytes(&[combining(cp)]);
        row.bytes(&[WIDTH
            .iter()
            .position(|&value| value == east_asian_width(cp))
            .expect("known width") as u8]);
        row.bytes(&[u8::from(mirrored(cp))]);
        row.text(decomposition(cp));
        for predicate in [
            isalpha,
            isdecimal,
            isdigit,
            isnumeric,
            isalnum,
            isspace,
            isprintable,
            islower,
            isupper,
            istitle,
            is_cased,
            is_case_ignorable,
            is_linebreak,
            is_whitespace,
            is_titlecase,
        ] {
            row.bytes(&[u8::from(predicate(cp))]);
        }
        row.bytes(&[decimal(cp).unwrap_or(255)]);
        row.bytes(&[digit(cp).unwrap_or(255)]);
        let fraction = numeric(cp).unwrap_or(Rational {
            numerator: 0,
            denominator: 0,
        });
        let mut encoded = [0; 16];
        encoded[..8].copy_from_slice(&fraction.numerator.to_le_bytes());
        encoded[8..].copy_from_slice(&fraction.denominator.to_le_bytes());
        row.bytes(&encoded);
        for convert in [lower, upper, title, casefold] {
            row.mapping(convert(cp).as_slice());
        }
        if let Some(character_name) = name(cp) {
            let canonical = character_name.as_str();
            row.text(canonical);
            assert_eq!(lookup(canonical), Some(cp), "{canonical}");
            assert_eq!(
                lookup(&canonical.to_ascii_lowercase()),
                Some(cp),
                "{canonical}"
            );
            assert!(named_sequence(canonical).is_none());
            hash_bytes(
                &mut reverse,
                &lookup(canonical).expect("canonical name").to_le_bytes(),
            );
        } else {
            row.text("");
        }
        assert_eq!(row.cursor, row.hashes.len());
    }
    for (&actual, &(property, expected)) in actual.iter().zip(tables::CHECKSUMS) {
        assert_eq!(
            actual, expected,
            "CPython full-range checksum for {property}"
        );
    }
    for &(alias, expected) in tables::ALIASES {
        assert_eq!(lookup(alias), Some(expected), "{alias}");
        assert_eq!(
            lookup(&alias.to_ascii_lowercase()),
            Some(expected),
            "{alias}"
        );
        hash_bytes(&mut reverse, &lookup(alias).expect("alias").to_le_bytes());
    }
    assert_eq!(reverse, tables::REVERSE_CHECKSUM);
}

#[test]
fn every_algorithmic_lookup_and_sequence_matches_cpython() {
    let mut algorithms = OFFSET;
    for &(start, end, prefix, emits_name) in tables::ALGORITHMS {
        for cp in start..=end {
            let canonical = format!("{prefix}{cp:04X}");
            assert_eq!(lookup(&canonical), Some(cp));
            assert_eq!(lookup(&canonical.to_ascii_lowercase()), Some(cp));
            assert_eq!(name(cp).is_some(), emits_name);
            hash_bytes(
                &mut algorithms,
                &lookup(&canonical).expect("derived name").to_le_bytes(),
            );
        }
    }
    assert_eq!(algorithms, tables::ALGORITHM_CHECKSUM);
    let mut sequences = OFFSET;
    for &(sequence_name, expected) in tables::SEQUENCES {
        let sequence = named_sequence(sequence_name).expect("known named sequence");
        assert_eq!(sequence, expected);
        assert_eq!(
            named_sequence(&sequence_name.to_ascii_lowercase()),
            Some(expected)
        );
        assert_eq!(lookup(sequence_name), None);
        hash_bytes(&mut sequences, &[sequence.len() as u8]);
        for &cp in sequence {
            hash_bytes(&mut sequences, &cp.to_le_bytes());
        }
    }
    assert_eq!(sequences, tables::SEQUENCE_CHECKSUM);
}

#[test]
fn record_runs_share_every_record_property() {
    let props = |cp: u32| {
        let flags = [isalpha, isdecimal, isdigit, isnumeric, isalnum, isspace, isprintable, islower, isupper, istitle];
        let more = [is_cased, is_case_ignorable, is_linebreak, is_whitespace, mirrored];
        (category(cp), bidirectional(cp), east_asian_width(cp), combining(cp), flags.map(|f| f(cp)), more.map(|f| f(cp)))
    };
    let mut next = 0;
    record_runs(|first, last| {
        assert_eq!(first, next, "runs are consecutive");
        assert!(first <= last);
        let expected = props(first);
        for cp in first..=last {
            assert_eq!(props(cp), expected, "U+{cp:04X} in run U+{first:04X}..=U+{last:04X}");
        }
        next = last + 1;
    });
    assert_eq!(next, 0x11_0000);
}

#[test]
fn edge_cases() {
    assert_eq!(UNICODE_VERSION, "17.0.0");
    assert_eq!(category(0), Category::Control);
    assert_eq!(name(0), None);
    assert_eq!(lookup("null"), Some(0));
    assert_eq!(lookup("LATIN CAPITAL LETTER A\0"), None);
    assert!(!isprintable(0));
    assert_eq!(upper(0xDF).as_slice(), &[0x53, 0x53]);
    assert_eq!(title(0xDF).as_slice(), &[0x53, 0x73]);
    assert_eq!(casefold(0xDF).as_slice(), &[0x73, 0x73]);
    assert_eq!(lower(0x130).as_slice(), &[0x69, 0x307]);
    assert_eq!(lower(0x3A3).as_slice(), &[0x3C3]);
    assert!(is_cased(0x3A3));
    assert!(is_case_ignorable(0x301));
    assert!(is_cased(0x345));
    assert!(is_case_ignorable(0x345));
    assert!(!is_cased(0x301));
    assert!(!is_case_ignorable(u32::from('A')));
    assert!(istitle(u32::from('A')));
    assert!(!is_titlecase(u32::from('A')));
    assert!(is_titlecase(0x1C5));
    for cp in [0x2028, 0x2029] {
        assert!(isspace(cp));
        assert!(is_whitespace(cp));
        assert!(is_linebreak(cp));
        assert!(!isprintable(cp));
    }
    for cp in [0xD800, 0xDBFF, 0xDC00, 0xDFFF] {
        assert_eq!(category(cp), Category::Surrogate);
        assert!(!isprintable(cp));
        assert_eq!(name(cp), None);
        assert_eq!(lower(cp).as_slice(), &[cp]);
        assert_eq!(numeric(cp), None);
    }
    for cp in [0x378, 0x10_FFFF] {
        assert_eq!(category(cp), Category::Unassigned);
        assert_eq!(name(cp), None);
        assert!(!isprintable(cp));
    }
    assert_eq!(
        name(0x4E00).expect("CJK name").as_str(),
        "CJK UNIFIED IDEOGRAPH-4E00"
    );
    assert_eq!(lookup("cjk unified ideograph-4e00"), Some(0x4E00));
    assert_eq!(lookup("CJK UNIFIED IDEOGRAPH-04E00"), None);
    assert_eq!(
        name(0xAC00).expect("Hangul name").as_str(),
        "HANGUL SYLLABLE GA"
    );
    assert_eq!(lookup("hangul syllable ga"), Some(0xAC00));
    assert_eq!(
        name(0x17000).expect("Tangut name").as_str(),
        "TANGUT IDEOGRAPH-17000"
    );
    assert_eq!(lookup("TANGUT IDEOGRAPH-17000"), Some(0x17000));
    assert_eq!(
        named_sequence("KEYCAP NUMBER SIGN"),
        Some([0x23, 0xFE0F, 0x20E3].as_slice())
    );
    assert_eq!(lookup("KEYCAP NUMBER SIGN"), None);
    assert_eq!(
        numeric(0xF33),
        Some(Rational {
            numerator: -1,
            denominator: 2
        })
    );
    assert_eq!(
        numeric(0x2153),
        Some(Rational {
            numerator: 1,
            denominator: 3
        })
    );
    assert_eq!(decimal(0xB2), None);
    assert_eq!(digit(0xB2), Some(2));
    assert_eq!(decomposition(0xC0), "0041 0300");
}

#[test]
fn every_code_point_matches_cpython_3_2_0() {
    let mut actual = [OFFSET; tables::CHECKSUMS_3_2_0.len()];
    for cp in 0..=0x10_FFFF {
        let mut row = Row {
            hashes: &mut actual,
            cursor: 0,
        };
        row.bytes(&[ucd_3_2_0::category(cp) as u8]);
        row.bytes(&[BIDI
            .iter()
            .position(|&value| value == ucd_3_2_0::bidirectional(cp))
            .expect("known bidi") as u8]);
        row.bytes(&[ucd_3_2_0::combining(cp)]);
        row.bytes(&[WIDTH
            .iter()
            .position(|&value| value == ucd_3_2_0::east_asian_width(cp))
            .expect("known width") as u8]);
        row.bytes(&[u8::from(ucd_3_2_0::mirrored(cp))]);
        row.text(ucd_3_2_0::decomposition(cp));
        row.bytes(&[ucd_3_2_0::decimal(cp).unwrap_or(255)]);
        row.bytes(&[ucd_3_2_0::digit(cp).unwrap_or(255)]);
        row.bytes(&ucd_3_2_0::numeric(cp).map_or([255; 8], f64::to_le_bytes));
        match ucd_3_2_0::name(cp) {
            Some(character_name) => row.text(character_name.as_str()),
            None => row.text(""),
        }
        assert_eq!(row.cursor, row.hashes.len());
    }
    for (&actual, &(property, expected)) in actual.iter().zip(tables::CHECKSUMS_3_2_0) {
        assert_eq!(
            actual, expected,
            "CPython ucd_3_2_0 checksum for {property}"
        );
    }
}

const FORMS: [normalization::Form; 4] = [
    normalization::Form::Nfc,
    normalization::Form::Nfd,
    normalization::Form::Nfkc,
    normalization::Form::Nfkd,
];
const VERSIONS: [normalization::Version; 2] = [
    normalization::Version::Current,
    normalization::Version::Unicode3_2_0,
];

/// `unicodedata.normalize`, including `CPython`'s quick-check shortcut.
fn cpython_normalize(
    form: normalization::Form,
    version: normalization::Version,
    input: &[u32],
    output: &mut Vec<u32>,
) {
    if version == normalization::Version::Current
        && normalization::quick_check(form, input, true) == normalization::QuickCheck::Yes
    {
        output.clear();
        output.extend_from_slice(input);
    } else {
        normalization::normalize(form, version, input, output);
    }
}

/// `unicodedata.is_normalized`, including `CPython`'s quick check.
fn cpython_is_normalized(
    form: normalization::Form,
    version: normalization::Version,
    input: &[u32],
    scratch: &mut Vec<u32>,
) -> bool {
    if input.is_empty() {
        return true;
    }
    let answer = match version {
        normalization::Version::Current => normalization::quick_check(form, input, false),
        normalization::Version::Unicode3_2_0 => normalization::QuickCheck::Maybe,
    };
    match answer {
        normalization::QuickCheck::Yes => true,
        normalization::QuickCheck::No => false,
        normalization::QuickCheck::Maybe => {
            normalization::normalize(form, version, input, scratch);
            scratch.as_slice() == input
        }
    }
}

fn hash_normalizations(hashes: &mut [[(u64, u64); 4]; 2], input: &[u32], scratch: &mut Vec<u32>) {
    for (version_hashes, version) in hashes.iter_mut().zip(VERSIONS) {
        for ((normalized, is_normalized), form) in version_hashes.iter_mut().zip(FORMS) {
            cpython_normalize(form, version, input, scratch);
            for &cp in scratch.iter() {
                hash_bytes(normalized, &cp.to_le_bytes());
            }
            hash_bytes(normalized, &[255; 4]);
            let answer = cpython_is_normalized(form, version, input, scratch);
            hash_bytes(is_normalized, &[u8::from(answer)]);
        }
    }
}

#[test]
fn every_code_point_normalizes_like_cpython() {
    let mut hashes = [[(OFFSET, OFFSET); 4]; 2];
    let mut scratch = Vec::new();
    for cp in 0..=0x10_FFFF {
        hash_normalizations(&mut hashes, &[cp], &mut scratch);
    }
    assert_eq!(hashes, tables::NORMALIZATION_CHECKSUMS);
}

#[test]
fn interacting_sequences_normalize_like_cpython() {
    // The generator's pool: composition participants, non-starters, conjoining jamo,
    // fixed Hangul/ASCII characters and the 3.2.0 corrected ideographs.
    let compositions = include_bytes!("tables/composition.bin");
    let mut pool: Vec<u32> = compositions
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&bytes| u32::from_le_bytes(bytes))
        .collect();
    pool.extend((0..=0x10_FFFF).filter(|&cp| combining(cp) != 0));
    pool.extend(0x1100..0x1114);
    pool.extend(0x1160..0x1177);
    pool.extend(0x11A7..0x11C4);
    pool.extend([0x20, 0x41, 0x61, 0xAC00, 0xAC01, 0xAC1C, 0xD7A3]);
    pool.extend(tables::NORMALIZATION_3_2_0.iter().map(|&(cp, _)| cp));
    pool.sort_unstable();
    pool.dedup();
    let mut state: u64 = 0;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let mut hashes = [[(OFFSET, OFFSET); 4]; 2];
    let mut scratch = Vec::new();
    let mut sequence = Vec::new();
    for _ in 0..tables::SEQUENCE_COUNT {
        let length = 1 + next() % 8;
        sequence.clear();
        for _ in 0..length {
            sequence.push(pool[(next() % pool.len() as u64) as usize]);
        }
        hash_normalizations(&mut hashes, &sequence, &mut scratch);
    }
    assert_eq!(hashes, tables::SEQUENCE_CHECKSUMS);
}

#[test]
fn normalization_and_legacy_edge_cases() {
    use normalization::{Form, QuickCheck, Version, normalize, quick_check};
    let mut output = Vec::new();
    normalize(Form::Nfc, Version::Current, &[0x41, 0x30A], &mut output);
    assert_eq!(output, [0xC5]);
    normalize(Form::Nfd, Version::Current, &[0xAC01], &mut output);
    assert_eq!(output, [0x1100, 0x1161, 0x11A8]);
    normalize(Form::Nfkc, Version::Current, &[0xFB01], &mut output);
    assert_eq!(output, [0x66, 0x69]);
    normalize(Form::Nfd, Version::Unicode3_2_0, &[0x2F868], &mut output);
    assert_eq!(output, [0x2136A]);
    normalize(Form::Nfd, Version::Current, &[0x2F868], &mut output);
    assert_eq!(output, [0x36FC]);
    assert_eq!(
        quick_check(Form::Nfc, &[0x61, 0x301], true),
        QuickCheck::Maybe
    );
    assert_eq!(quick_check(Form::Nfd, &[0xC5], false), QuickCheck::No);
    assert_eq!(
        quick_check(Form::Nfd, &[0x301, 0x316], false),
        QuickCheck::No
    );
    assert_eq!(Form::from_name("NFKD"), Some(Form::Nfkd));
    assert_eq!(Form::from_name("nfc"), None);
    assert_eq!(ucd_3_2_0::UNICODE_VERSION, "3.2.0");
    assert_eq!(ucd_3_2_0::category(0x221), Category::Unassigned);
    assert_eq!(ucd_3_2_0::name(0x221), None);
    assert_eq!(ucd_3_2_0::numeric(0x9F4), Some(1.0));
    assert_eq!(numeric(0x9F4).map(Rational::to_f64), Some(0.0625));
    assert_eq!(
        lookup_canonical("LATIN SMALL LETTER D WITH CURL"),
        Some(0x221)
    );
    assert_eq!(lookup_canonical("LATIN CAPITAL LETTER GHA"), None);
    assert_eq!(lookup("LATIN CAPITAL LETTER GHA"), Some(0x1A2));
    assert_eq!(lookup_canonical("null"), None);
    assert_eq!(lookup_canonical("hangul syllable gag"), Some(0xAC01));
    assert_eq!(lookup_canonical("TANGUT IDEOGRAPH-17000"), Some(0x17000));
}

#[test]
fn every_code_point_segments_like_cpython() {
    let mut actual = [OFFSET; tables::SEGMENTATION_CHECKSUMS.len()];
    for cp in 0..=0x10_FFFF {
        let mut row = Row {
            hashes: &mut actual,
            cursor: 0,
        };
        row.text(block(cp));
        row.bytes(&[grapheme_cluster_break(cp) as u8]);
        row.bytes(&[indic_conjunct_break(cp) as u8]);
        row.bytes(&[u8::from(extended_pictographic(cp))]);
        row.bytes(&[u8::from(is_xid_start(cp))]);
        row.bytes(&[u8::from(is_xid_continue(cp))]);
        assert_eq!(row.cursor, row.hashes.len());
    }
    for (&actual, &(property, expected)) in actual.iter().zip(tables::SEGMENTATION_CHECKSUMS) {
        assert_eq!(
            actual, expected,
            "CPython full-range checksum for {property}"
        );
    }
}

#[test]
fn grapheme_sequences_segment_like_cpython() {
    let mut state: u64 = 0;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        state >> 33
    };
    let pool = tables::GRAPHEME_POOL;
    let mut hash = OFFSET;
    let mut sequence = Vec::new();
    for _ in 0..tables::SEQUENCE_COUNT {
        let length = 1 + next() % 8;
        sequence.clear();
        for _ in 0..length {
            sequence.push(pool[(next() % pool.len() as u64) as usize]);
        }
        let mut start = 0;
        while start < sequence.len() {
            start = grapheme::next_boundary(|i| sequence[i], start, sequence.len());
            hash_bytes(&mut hash, &(start as u32).to_le_bytes());
        }
        hash_bytes(&mut hash, &[0xFF; 4]);
    }
    assert_eq!(hash, tables::GRAPHEME_CHECKSUM);
}

#[test]
fn segmentation_edge_cases() {
    assert_eq!(block(0x61), "Basic Latin");
    assert_eq!(block(0x10_FFFF), "Supplementary Private Use Area-B");
    assert_eq!(block(0xE0080), "No_Block");
    assert_eq!(grapheme_cluster_break(0x0D).as_str(), "CR");
    assert_eq!(
        grapheme_cluster_break(0x1F1E6).as_str(),
        "Regional_Indicator"
    );
    assert_eq!(indic_conjunct_break(0x94D).as_str(), "Linker");
    assert_eq!(indic_conjunct_break(0x61).as_str(), "None");
    assert!(extended_pictographic(0x1F600));
    assert!(is_xid_start(0x61) && !is_xid_start(0x5F) && is_xid_continue(0x5F));
    assert!(!is_xid_start(0xD800) && !is_xid_continue(0xD800));
    let ends = |text: &[u32], start: usize| {
        let mut out = Vec::new();
        let mut at = start;
        while at < text.len() {
            at = grapheme::next_boundary(|i| text[i], at, text.len());
            out.push(at);
        }
        out
    };
    // CR LF, e + acute, thumbs up + skin tone, a flag pair and a lone indicator.
    let text = [
        0x0D, 0x0A, 0x65, 0x301, 0x1F44D, 0x1F3FD, 0x1F1E6, 0x1F1E8, 0x1F1E6,
    ];
    assert_eq!(ends(&text, 0), [2, 4, 6, 8, 9]);
    // No context before `start`: the acute alone is a cluster.
    assert_eq!(ends(&text, 3), [4, 6, 8, 9]);
    // GB9c: KA VIRAMA SSA is one conjunct cluster.
    assert_eq!(ends(&[0x915, 0x94D, 0x937], 0), [3]);
}
