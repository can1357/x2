//! In-process structured clone for ordinary data. The queue owns the snapshot; no
//! heap pointer, property access, or transfer-list action survives capture. Other values
//! go through the full serializer, which may run guest code and move resources.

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
    Latin1(Range<usize>),
    Unicode(Range<usize>),
    Object(Range<usize>),
    Array(Range<usize>),
    Ref(usize),
}

#[derive(Default)]
pub(super) struct Data {
    nodes: Vec<Node>,
    latin1: Vec<u8>,
    unicode: Vec<u32>,
}

impl Data {
    /// Neither allocate on the guest heap nor execute guest code. In particular, a
    /// failed attempt cannot invoke an accessor twice when the full serializer retries.
    pub(super) fn capture(root: Value) -> Option<Self> {
        let mut data = Self::default();
        let mut pending = vec![root];
        let mut seen = HashMap::new();
        while data.nodes.len() < pending.len() {
            let i = data.nodes.len();
            let value = pending[i];
            let node = if value.is_int_or_bool() || value.is_float() || value.is_none() || value.is_undefined() {
                Node::Immediate(value.to_bits())
            } else if let Some(&prior) = seen.get(&value.to_bits()) {
                Node::Ref(prior)
            } else {
                seen.insert(value.to_bits(), i);
                let start = pending.len();
                if let Some(text) = Gc::<Str>::exact(value) {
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
                    // SAFETY: capture runs no guest code and does not mutate the list.
                    pending.extend_from_slice(unsafe { list::items_slice(&items) });
                    Node::Array(start..pending.len())
                } else if let Some(object) = Gc::<Dict>::exact(value) {
                    if dict::metadata(object).is_some() { return None; }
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
