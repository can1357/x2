//! Shared two-level rows, sparse overlays, and linear GB18030 ranges.

const PAGES: &[u8] = include_bytes!("tables/pages.bin");

pub(super) fn u32_at(b: &[u8], i: usize) -> usize {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("generated u32")) as usize
}
fn dense(b: &[u8], offset: usize, key: usize) -> u16 {
    let index = offset + key / 256 * 2;
    let page = u16::from_le_bytes(b[index..index + 2].try_into().expect("page")) as usize;
    let offset = page * 512 + key % 256 * 2;
    u16::from_le_bytes(PAGES[offset..offset + 2].try_into().expect("entry"))
}
fn sections(b: &[u8]) -> (usize, usize, usize) {
    let mut p = 1033 + 13 * u32_at(b, 1029);
    let decode = p;
    p += 4;
    for _ in 0..u32_at(b, decode) {
        p += 1 + b[p] as usize;
        p += 1 + b[p] as usize * 4;
    }
    let ranges = p;
    p += 4 + u32_at(b, p) * 12;
    (decode, ranges, p)
}
#[derive(Clone, Copy)]
pub(super) struct Encoded {
    pub bytes: [u8; 8],
    pub len: usize,
}
impl Encoded {
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
    fn new(data: &[u8]) -> Self {
        let mut bytes = [0; 8];
        bytes[..data.len()].copy_from_slice(data);
        Self {
            bytes,
            len: data.len(),
        }
    }
}
pub(super) fn encode(n: usize, cp: u32) -> Option<Encoded> {
    let b = super::MAPS[n];
    if cp <= 65535 {
        let value = dense(b, 5, cp as usize);
        if value != 0 {
            return Some(if value == 65535 {
                Encoded::new(&[0])
            } else if value < 256 {
                Encoded::new(&[value as u8])
            } else {
                Encoded::new(&value.to_be_bytes())
            });
        }
    }
    let count = u32_at(b, 1029);
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = usize::midpoint(lo, hi);
        if u32_at(b, 1033 + mid * 13) < cp as usize {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo < count && u32_at(b, 1033 + lo * 13) == cp as usize {
        let p = 1033 + lo * 13;
        let width = b[p + 4] as usize;
        return (width != 0).then(|| Encoded::new(&b[p + 5..p + 5 + width]));
    }
    if n != 12 {
        return (b[4] != 0).then(|| encode(b[4] as usize - 1, cp)).flatten();
    }
    let (_, ranges, _) = sections(b);
    for i in 0..u32_at(b, ranges) {
        let p = ranges + 4 + i * 12;
        if (u32_at(b, p)..=u32_at(b, p + 4)).contains(&(cp as usize)) {
            let value = u32_at(b, p + 8) + cp as usize - u32_at(b, p);
            return Some(Encoded::new(&[
                (129 + value / 12600) as u8,
                (48 + value / 1260 % 10) as u8,
                (129 + value / 10 % 126) as u8,
                (48 + value % 10) as u8,
            ]));
        }
    }
    if b[4] != 0 {
        encode(b[4] as usize - 1, cp)
    } else {
        None
    }
}
pub(super) fn pair(n: usize, first: u32, second: Option<u32>) -> Option<Encoded> {
    let b = super::MAPS[n];
    let (_, _, mut p) = sections(b);
    let count = u32_at(b, p);
    p += 4;
    for _ in 0..count {
        let a = u32_at(b, p) as u32;
        let c = u32_at(b, p + 4) as u32;
        let width = b[p + 8] as usize;
        p += 9;
        if a == first && second.is_none_or(|v| v == c) {
            return Some(Encoded::new(&b[p..p + width]));
        }
        p += width;
    }
    None
}
pub(super) fn decode(n: usize, data: &[u8]) -> Option<([u32; 2], usize)> {
    let b = super::MAPS[n];
    if data.len() <= 2 {
        let key = data
            .iter()
            .fold(0, |value, b| value * 256 + usize::from(*b));
        let value = dense(b, 517, key);
        if value != 0 {
            return Some(([u32::from(value) - 1, 0], 1));
        }
    }
    let (decode, ranges, _) = sections(b);
    let mut p = decode + 4;
    for _ in 0..u32_at(b, decode) {
        let width = b[p] as usize;
        p += 1;
        let same = &b[p..p + width] == data;
        p += width;
        let count = b[p] as usize;
        p += 1;
        if same {
            return (count != 0).then(|| {
                (
                    [
                        u32_at(b, p) as u32,
                        if count == 2 {
                            u32_at(b, p + 4) as u32
                        } else {
                            0
                        },
                    ],
                    count,
                )
            });
        }
        p += count * 4;
    }
    // The generator removes long inverse rows only after checking their decode spelling.
    if data.len() > 4 {
        let mut p = 1033;
        for _ in 0..u32_at(b, 1029) {
            let cp = u32_at(b, p);
            let width = b[p + 4] as usize;
            p += 5;
            if &b[p..p + width] == data {
                return Some(([cp as u32, 0], 1));
            }
            p += 8;
        }
    }
    if data.len() == 4
        && (129..=254).contains(&data[0])
        && (48..=57).contains(&data[1])
        && (129..=254).contains(&data[2])
        && (48..=57).contains(&data[3])
    {
        let value = ((usize::from(data[0]) - 129) * 10 + usize::from(data[1]) - 48) * 1260
            + (usize::from(data[2]) - 129) * 10
            + usize::from(data[3])
            - 48;
        for i in 0..u32_at(b, ranges) {
            let p = ranges + 4 + i * 12;
            let start = u32_at(b, p + 8);
            if (start..=start + u32_at(b, p + 4) - u32_at(b, p)).contains(&value) {
                return Some(([(value - start + u32_at(b, p)) as u32, 0], 1));
            }
        }
    }
    if b[4] != 0 && data.len() <= 4 {
        self::decode(b[4] as usize - 1, data)
    } else {
        None
    }
}
