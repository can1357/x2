//! In-process structured clone for ordinary data. The queue owns the snapshot; no
//! heap pointer, property access, or transfer-list action survives capture. Other values
//! go through the full serializer, which may run guest code and move resources.

use core::hash::{BuildHasherDefault, Hasher};
use core::ops::Range;
use std::collections::HashMap;

use abi::Value;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::runtime::try_rooted;
use objects::string::{self, Str};
use objects::{Gc, PyResult, Rt};

/// Ranges index the packet's own storage, not the sender's. Container ranges name
/// their immediate children in `nodes` (alternating key/value for an object).
enum Node {
    Immediate(u64),
    ImmediateArray(Range<usize>),
    Latin1(Range<usize>),
    Unicode(Range<usize>),
    Object(Range<usize>),
    Array(Range<usize>),
    Ref(usize),
}

/// Hashes a container's value bits (its address): heap addresses are 16-byte aligned, so the
/// low bits carry nothing.
#[derive(Default)]
struct BitsHasher(u64);

impl Hasher for BitsHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn write_u64(&mut self, bits: u64) {
        let mixed = (bits >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ (mixed >> 29);
    }
}

/// Containers in a capture this size or smaller are found by a linear search.
const FEW: usize = 16;

/// Strings at least this long (in code points) are kept in [`Seen`]: a repeated one is
/// captured once (an array filled with one large string). Shorter ones, keys mostly, are
/// copied again: their identity is not observable, and looking them up costs more.
const LONG_TEXT: usize = 64;

/// The containers and long strings captured so far, by value bits, with their node: aliases
/// and cycles become [`Node::Ref`]s. A short list searched in order, a table once it outgrows
/// [`FEW`]: most messages hold a handful of objects.
#[derive(Default)]
struct Seen {
    few: Vec<(u64, usize)>,
    many: Option<HashMap<u64, usize, BuildHasherDefault<BitsHasher>>>,
}

impl Seen {
    fn get(&self, bits: u64) -> Option<usize> {
        match &self.many {
            Some(many) => many.get(&bits).copied(),
            None => self.few.iter().find(|&&(seen, _)| seen == bits).map(|&(_, node)| node),
        }
    }

    fn insert(&mut self, bits: u64, node: usize) {
        if let Some(many) = &mut self.many {
            many.insert(bits, node);
        } else if self.few.len() < FEW {
            self.few.push((bits, node));
        } else {
            let mut many: HashMap<u64, usize, BuildHasherDefault<BitsHasher>> = self.few.drain(..).collect();
            many.insert(bits, node);
            self.many = Some(many);
        }
    }
}

#[derive(Default)]
pub(super) struct Data {
    nodes: Vec<Node>,
    immediates: Vec<u64>,
    latin1: Vec<u8>,
    unicode: Vec<u32>,
}

#[inline]
fn is_immediate(value: Value) -> bool {
    value.is_int_or_bool() || value.is_float() || value.is_none() || value.is_undefined()
}

impl Data {
    /// Neither allocate on the guest heap nor execute guest code. In particular, a
    /// failed attempt cannot invoke an accessor twice when the full serializer retries.
    pub(super) fn capture(root: Value) -> Option<Self> {
        // Room for a small message (`{name, data: {vec1, vec2}}`) without growing.
        let mut data = Self {
            nodes: Vec::with_capacity(16),
            immediates: Vec::new(),
            latin1: Vec::with_capacity(64),
            unicode: Vec::new(),
        };
        let mut pending = Vec::with_capacity(16);
        pending.push(root);
        let mut seen = Seen::default();
        while data.nodes.len() < pending.len() {
            let i = data.nodes.len();
            let value = pending[i];
            let node = if is_immediate(value) {
                Node::Immediate(value.to_bits())
            } else if let Some(prior) = seen.get(value.to_bits()) {
                Node::Ref(prior)
            } else {
                let start = pending.len();
                if let Some(text) = Gc::<Str>::exact(value) {
                    if string::len(text) >= LONG_TEXT {
                        seen.insert(value.to_bits(), i);
                    }
                    if let Some(units) = string::narrow_units(&text) {
                        let at = data.latin1.len();
                        data.latin1.extend_from_slice(units);
                        Node::Latin1(at..data.latin1.len())
                    } else {
                        let at = data.unicode.len();
                        data.unicode.extend(string::code_points(text));
                        Node::Unicode(at..data.unicode.len())
                    }
                } else if let Some(items) = Gc::<List>::exact(value) {
                    if list::js_properties(items).is_some() || list::has_holes(items) { return None; }
                    seen.insert(value.to_bits(), i);
                    // SAFETY: capture runs no guest code and does not mutate the list.
                    let slice = unsafe { list::items_slice(&items) };
                    if !slice.is_empty() && slice.iter().all(|&v| is_immediate(v)) {
                        let at = data.immediates.len();
                        data.immediates.extend(slice.iter().map(|v| v.to_bits()));
                        Node::ImmediateArray(at..data.immediates.len())
                    } else {
                        pending.extend_from_slice(slice);
                        Node::Array(start..pending.len())
                    }
                } else if let Some(object) = Gc::<Dict>::exact(value) {
                    if dict::metadata(object).is_some() { return None; }
                    seen.insert(value.to_bits(), i);
                    let mut cursor = 0;
                    while let Some((key, item)) = dict::next_item(object, &mut cursor) {
                        if !key.is_str() { return None; }
                        pending.extend([key, item]);
                    }
                    Node::Object(start..pending.len())
                } else {
                    return None;
                }
            };
            data.nodes.push(node);
        }
        Some(data)
    }

    /// Reserve the shells first, then install their data properties. Back-edges and
    /// aliases are ordinary indices; neither pass uses the native call stack for depth.
    pub(super) fn restore(&self, rt: &mut Rt) -> PyResult<Value> {
        try_rooted(rt, self.nodes.len(), |rt, roots| {
            for (i, node) in self.nodes.iter().enumerate() {
                let value = match node {
                    Node::Immediate(bits) => Value::from_bits(*bits),
                    Node::ImmediateArray(span) => {
                        let slice = &self.immediates[span.clone()];
                        let items = list::with_capacity(rt, slice.len())?;
                        for &bits in slice {
                            list::append(rt, items, Value::from_bits(bits))?;
                        }
                        items.value(rt)
                    }
                    Node::Latin1(span) => string::from_latin1(rt, &self.latin1[span.clone()])?,
                    Node::Unicode(span) => string::from_code_points(rt, &self.unicode[span.clone()])?,
                    Node::Object(children) => dict::with_capacity(rt, children.len() / 2)?.value(rt),
                    Node::Array(children) => list::with_capacity(rt, children.len())?.value(rt),
                    Node::Ref(earlier) => roots[*earlier],
                };
                roots.set(i, value);
            }
            for (i, node) in self.nodes.iter().enumerate() {
                match node {
                    Node::Object(children) => {
                        let object = Gc::<Dict>::exact(roots[i]).expect("object shell");
                        for key in children.clone().step_by(2) {
                            // Create an own data property even for `__proto__` or an inherited setter.
                            dict::set_js_property(rt, object, roots[key], roots[key + 1])?;
                        }
                    }
                    Node::Array(children) => {
                        let items = Gc::<List>::exact(roots[i]).expect("array shell");
                        for child in children.clone() { list::append(rt, items, roots[child])?; }
                    }
                    _ => {}
                }
            }
            Ok(roots[0])
        })
    }
}
