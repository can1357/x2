//! A stopped interpreter's live managed heap, in DevTools or human-readable form.

use core::fmt;
use core::ops::Range;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::io::{self, Write};

use abi::{GcHeader, ObjKind};
use objects::{Gc, json, object_of, weakref};

use crate::VmThread;
use crate::js_runtime::{weak_collections, weak_refs};

// The initial strings occupy fixed indices in the V8 string table. Actual type names
// follow them. Types with the same name in different modules still have separate types.
const LABELS: &[&str] = &[
    "",
    "(GC roots)",
    "GC root",
    "type",
    "reference",
    "weak target",
    "ephemeron key",
    "ephemeron value",
];

#[repr(u8)]
#[derive(Clone, Copy)]
enum EdgeKind {
    Roots = 1,
    Root,
    Type,
    Reference,
    Weak,
    Key,
    Value,
}

impl EdgeKind {
    const fn v8(self) -> usize {
        match self {
            Self::Weak | Self::Key => 6, // weak
            _ => 3,                     // internal
        }
    }
}

struct Edge {
    kind: EdgeKind,
    to: usize,
}

struct Node {
    name: usize,
    kind: u8,
    size: usize,
    edges: Range<usize>,
}

impl Node {
    const fn synthetic(name: usize) -> Self {
        Self {
            name,
            kind: 9,
            size: 0,
            edges: 0..0,
        }
    }
}

// Numeric indices refer to node_types[0] in META, not ObjKind's discriminants.
const fn v8_kind(kind: ObjKind) -> u8 {
    match kind {
        ObjKind::List | ObjKind::Tuple => 1,
        ObjKind::Str => 2,
        ObjKind::Code => 4,
        ObjKind::Function | ObjKind::NativeFunction | ObjKind::BoundMethod => 5,
        ObjKind::Buffer | ObjKind::Native | ObjKind::CObject => 8,
        ObjKind::BigInt => 13,
        _ => 3,
    }
}

/// A single collection's graph. Contains no managed pointers; it can be written even
/// after the interpreter is gone. IDs identify nodes within this capture, not across runs.
pub struct HeapProfile {
    names: Vec<String>,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
}

impl HeapProfile {
    /// Takes a full collection and copies the survivors' shallow sizes and references.
    /// Call on the GIL-owning thread at a safepoint, before interpreter teardown clears
    /// the program's roots. No guest code, formatting hooks or finalizers are executed.
    pub fn capture(vm: &mut VmThread) -> Self {
        let mut roots = vm.rt.heap_mut().collect_snapshot_roots();
        let rt = &vm.rt;
        for (reference, callback) in weakref::pending_callbacks(rt) {
            roots.push(reference.header_ptr());
            roots.extend(object_of(callback));
        }
        roots.sort_unstable();
        roots.dedup();

        let heap = rt.heap();
        let live = heap.stats().live_objects;
        let mut indices = HashMap::with_capacity(live);
        let mut type_names = HashMap::new();
        let mut profile = Self {
            names: Vec::new(),
            nodes: Vec::with_capacity(live + 2),
            edges: Vec::with_capacity(live),
        };
        profile.nodes.extend([Node::synthetic(0), Node::synthetic(1)]);
        heap.visit_objects(|object| {
            // SAFETY: the heap is borrowed for the entire walk; every header is initialized.
            let header = unsafe { object.as_ref() };
            let name = *type_names.entry(header.ty()).or_insert_with(|| {
                let id = profile.names.len() + LABELS.len();
                let name = if header.ty().is_null() {
                    "(GC buffer)".to_owned()
                } else {
                    // SAFETY: a typed, allocated object; type_name reads its type metadata
                    // without running the object or its metaclass.
                    rt.type_name(unsafe { rt.box_object(object) }).to_string()
                };
                profile.names.push(name);
                id
            });
            indices.insert(object, profile.nodes.len());
            profile.nodes.push(Node {
                name,
                kind: v8_kind(header.kind()),
                size: heap.allocated_size(object).expect("visited allocation"),
                edges: 0..0,
            });
        });

        profile.edges.push(Edge { kind: EdgeKind::Roots, to: 1 });
        profile.nodes[0].edges = 0..1;
        profile.edges.extend(roots.into_iter().filter_map(|root| {
            indices.get(&root).map(|&to| Edge { kind: EdgeKind::Root, to })
        }));
        profile.nodes[1].edges = 1..profile.edges.len();

        heap.visit_graph(|object, fields| {
            let start = profile.edges.len();
            let mut edge = |kind, target| {
                if let Some(&to) = indices.get(&target) {
                    profile.edges.push(Edge { kind, to });
                }
            };
            // SAFETY: visit_graph holds the stopped heap and yields only allocated objects.
            let header = unsafe { object.as_ref() };
            if let Some(ty) = NonNull::new(header.ty().cast::<GcHeader>()) {
                edge(EdgeKind::Type, ty);
            }
            for &field in fields {
                edge(EdgeKind::Reference, field);
            }
            if matches!(header.kind(), ObjKind::WeakRef | ObjKind::Native) {
                // SAFETY: these families are typed objects, never internal buffers.
                let value = unsafe { rt.box_object(object) };
                let mut value_edge = |kind, target| {
                    if let Some(target) = object_of(target) {
                        edge(kind, target);
                    }
                };
                if let Some(reference) = Gc::<weakref::WeakRef>::downcast(value) {
                    if let Some(target) = reference.target() {
                        value_edge(EdgeKind::Weak, target);
                    }
                } else {
                    weak_collections::visit_profile_entries(value, |key, value| {
                        value_edge(EdgeKind::Key, key);
                        value_edge(EdgeKind::Value, value);
                    });
                    weak_refs::visit_profile_targets(value, |target| {
                        value_edge(EdgeKind::Weak, target);
                    });
                }
            }
            profile.nodes[indices[&object]].edges = start..profile.edges.len();
        });
        profile
    }

    /// Streams Chrome DevTools' flattened V8 heap snapshot format. Node offsets in
    /// edges index the *number array*, not the node array. Weak-map values are shown as
    /// retained by their table for its surviving keys; V8 has no conditional edge type.
    ///
    /// # Errors
    /// Returns the first error from the writer.
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        const META: &[u8] = br#"{"snapshot":{"meta":{
"node_fields":["type","name","id","self_size","edge_count","trace_node_id","detachedness"],
"node_types":[["hidden","array","string","object","code","closure","regexp","number","native","synthetic","concatenated string","sliced string","symbol","bigint"],"string","number","number","number","number","number"],
"edge_fields":["type","name_or_index","to_node"],
"edge_types":[["context","element","property","internal","hidden","shortcut","weak"],"string_or_number","node"],
"trace_function_info_fields":["function_id","name","script_name","script_id","line","column"],
"trace_node_fields":["id","function_info_index","count","size","children"],
"sample_fields":["timestamp_us","last_assigned_id"],
"location_fields":["object_index","script_id","line","column"]}"#;
        const NODE_FIELDS: usize = 7;
        out.write_all(META)?;
        write!(out, ",\"node_count\":{},\"edge_count\":{},\"trace_function_count\":0}},\"nodes\":[", self.nodes.len(), self.edges.len())?;
        for (index, node) in self.nodes.iter().enumerate() {
            if index != 0 {
                out.write_all(b",")?;
            }
            write!(out, "{},{},{},{},{},0,0", node.kind, node.name, node_id(index), node.size, node.edges.len())?;
        }
        out.write_all(b"],\"edges\":[")?;
        let mut first = true;
        for node in &self.nodes {
            for edge in &self.edges[node.edges.clone()] {
                if !first {
                    out.write_all(b",")?;
                }
                first = false;
                write!(out, "{},{},{}", edge.kind.v8(), edge.kind as usize, edge.to * NODE_FIELDS)?;
            }
        }
        out.write_all(br#"],"trace_function_infos":[],"trace_tree":[],"samples":[],"locations":[],"strings":["#)?;
        for (i, text) in LABELS.iter().copied().chain(self.names.iter().map(String::as_str)).enumerate() {
            if i != 0 {
                out.write_all(b",")?;
            }
            json::write_quoted(&mut out, text)?;
        }
        out.write_all(b"]}\n")
    }

    fn name(&self, node: &Node) -> &str {
        if node.name < LABELS.len() {
            LABELS[node.name]
        } else {
            &self.names[node.name - LABELS.len()]
        }
    }

    /// Streams a shallow-size census and cross-referenced node and edge tables. Counts
    /// refer to managed allocations, including separate backing buffers but not malloc
    /// or mmap memory owned outside the managed heap. Roots and edges refer to the same
    /// IDs as the JSON representation. No dominator tree or retained sizes are inferred.
    ///
    /// # Errors
    /// Returns the first error from the writer.
    pub fn write_markdown(&self, mut out: impl Write) -> io::Result<()> {
        let mut groups = HashMap::<&str, (usize, usize)>::new();
        let mut bytes = 0;
        for node in &self.nodes[2..] {
            let row = groups.entry(self.name(node)).or_default();
            row.0 += 1;
            row.1 += node.size;
            bytes += node.size;
        }
        let mut rows: Vec<_> = groups.into_iter().collect();
        rows.sort_unstable_by(|(a, (_, a_bytes)), (b, (_, b_bytes))| b_bytes.cmp(a_bytes).then(a.cmp(b)));
        writeln!(out, "# Heap Profile\n\nLive managed allocations: {}  \nShallow bytes: {bytes}  \nGC roots: {}  \nEdges (including roots): {}\n", self.nodes.len() - 2, self.nodes[1].edges.len(), self.edges.len())?;
        writeln!(out, "## Types\n\n| Type | Count | Shallow bytes |\n| --- | ---: | ---: |")?;
        for (name, (count, size)) in rows {
            writeln!(out, "| {} | {count} | {size} |", MarkdownCell(name))?;
        }
        writeln!(out, "\n## Nodes\n\n| ID | Type | Shallow bytes | Outgoing edges |\n| ---: | --- | ---: | ---: |")?;
        for (index, node) in self.nodes.iter().enumerate() {
            let id = node_id(index);
            let name = if index == 0 { "(snapshot root)" } else { self.name(node) };
            writeln!(out, "| <a id=\"node-{id}\"></a>{id} | {} | {} | {} |", MarkdownCell(name), node.size, node.edges.len())?;
        }
        writeln!(out, "\n## Edges\n\n| From | Reference | To |\n| ---: | --- | ---: |")?;
        for (index, node) in self.nodes.iter().enumerate() {
            let from = node_id(index);
            for edge in &self.edges[node.edges.clone()] {
                let to = node_id(edge.to);
                writeln!(out, "| [{from}](#node-{from}) | {} | [{to}](#node-{to}) |", LABELS[edge.kind as usize])?;
            }
        }
        Ok(())
    }
}

const fn node_id(index: usize) -> usize {
    2 * index + 1
}

/// Protect table boundaries and anchors from user-controlled class names. Escape into
/// the output formatter rather than constructing an escaped copy per node.
struct MarkdownCell<'a>(&'a str);

impl fmt::Display for MarkdownCell<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut start = 0;
        for (i, c) in self.0.char_indices() {
            let escape = match c {
                '&' => "&amp;", '<' => "&lt;", '>' => "&gt;", '|' => "&#124;",
                '\\' => "&#92;", '`' => "&#96;", '*' => "&#42;", '_' => "&#95;",
                '[' => "&#91;", ']' => "&#93;", '\n' => "&#10;", '\r' => "&#13;",
                _ => continue,
            };
            f.write_str(&self.0[start..i])?;
            f.write_str(escape)?;
            start = i + c.len_utf8();
        }
        f.write_str(&self.0[start..])
    }
}
