//! The Protocol Buffers wire format, writing only: what the crash's JIT record
//! (`x2-crash-PID.jit.pb`, schema `crash.proto`) is made of.
//!
//! Fields follow proto3: a scalar equal to its default (0, `false`, empty) is not written.
//! Nested messages are written in place and their length prefix inserted afterwards.

/// A message being written.
#[derive(Debug, Default)]
pub struct Writer {
    out: Vec<u8>,
}

/// Wire type of varints.
const VARINT: u64 = 0;
/// Wire type of length-delimited fields (strings, bytes, messages, packed repeats).
const LEN: u64 = 2;

impl Writer {
    /// An empty message.
    pub const fn new() -> Self {
        Self { out: Vec::new() }
    }

    /// The encoded message.
    pub fn into_bytes(self) -> Vec<u8> {
        self.out
    }

    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.out.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.out.push(value as u8);
    }

    fn key(&mut self, field: u32, wire: u64) {
        self.varint(u64::from(field) << 3 | wire);
    }

    /// An unsigned integer (`uint32`, `uint64`).
    pub fn uint(&mut self, field: u32, value: u64) {
        if value != 0 {
            self.key(field, VARINT);
            self.varint(value);
        }
    }

    /// A signed integer (`sint32`, `sint64`: zigzag).
    pub fn sint(&mut self, field: u32, value: i64) {
        self.uint(field, ((value << 1) ^ (value >> 63)) as u64);
    }

    /// A `bool`.
    pub fn flag(&mut self, field: u32, value: bool) {
        self.uint(field, u64::from(value));
    }

    /// A `string`.
    pub fn string(&mut self, field: u32, text: &str) {
        self.bytes(field, text.as_bytes());
    }

    /// A `bytes` field.
    pub fn bytes(&mut self, field: u32, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.key(field, LEN);
            self.varint(bytes.len() as u64);
            self.out.extend_from_slice(bytes);
        }
    }

    /// A packed `repeated uint32`/`uint64`.
    pub fn packed(&mut self, field: u32, values: impl IntoIterator<Item = u64>) {
        let start = self.out.len();
        for value in values {
            self.varint(value);
        }
        if self.out.len() > start {
            self.prefix(field, start);
        }
    }

    /// A nested message (always written, even when empty: its presence can mean something).
    pub fn message(&mut self, field: u32, body: impl FnOnce(&mut Self)) {
        let start = self.out.len();
        body(self);
        self.prefix(field, start);
    }

    /// Inserts the key and length of the length-delimited field whose payload starts at
    /// `start` and runs to the end.
    fn prefix(&mut self, field: u32, start: usize) {
        let len = (self.out.len() - start) as u64;
        let mut head = Self::new();
        head.key(field, LEN);
        head.varint(len);
        self.out.splice(start..start, head.out);
    }
}

#[cfg(test)]
mod tests {
    use super::Writer;

    #[test]
    fn nested_messages_and_defaults_encode_as_protoc_does() {
        let mut out = Writer::new();
        out.uint(1, 150);
        out.uint(2, 0);
        out.sint(3, -2);
        out.message(4, |inner| {
            inner.string(1, "hi");
            inner.packed(2, [3, 270]);
        });
        out.message(5, |_| {});
        assert_eq!(
            out.into_bytes(),
            [
                0x08, 0x96, 0x01, // 1: 150
                0x18, 0x03, // 3: zigzag(-2)
                0x22, 0x09, // 4: 9 bytes
                0x0a, 0x02, b'h', b'i', // 4.1: "hi"
                0x12, 0x03, 0x03, 0x8e, 0x02, // 4.2: packed [3, 270]
                0x2a, 0x00, // 5: empty message
            ]
        );
    }

    #[test]
    fn a_long_nested_payload_gets_a_multi_byte_length() {
        let mut out = Writer::new();
        out.message(1, |inner| inner.bytes(1, &[7; 200]));
        let bytes = out.into_bytes();
        assert_eq!(&bytes[..5], [0x0a, 0xcb, 0x01, 0x0a, 0xc8]);
        assert_eq!(bytes.len(), 2 + 1 + 203);
    }
}
