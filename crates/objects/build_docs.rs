//! Pack the readable oracle tables into relocation-free data for the target executable.
//! The Linux overrides are merged here rather than searched before the default table at run time.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

#[path = "src/typeops/builtin_docs.rs"]
mod primary;
#[path = "src/typeops/builtin_docs_linux.rs"]
mod linux;

#[derive(Default)]
struct Text {
    utf8: String,
    ends: Vec<u32>,
    ids: HashMap<&'static str, u32>,
}

impl Text {
    fn id(&mut self, text: &'static str) -> u32 {
        *self.ids.entry(text).or_insert_with(|| {
            let id = u32::try_from(self.ends.len()).expect("doc string index");
            self.utf8.push_str(text);
            self.ends.push(u32::try_from(self.utf8.len()).expect("doc string offset"));
            id
        })
    }
}

pub fn pack(out: &Path) {
    println!("cargo:rerun-if-changed=src/typeops/builtin_docs.rs");
    println!("cargo:rerun-if-changed=src/typeops/builtin_docs_linux.rs");
    let linux = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux");
    let mut text = Text::default();
    let mut tables = String::new();
    let mut types: BTreeMap<_, _> = primary::UNDOCUMENTED_TYPES.iter().map(|&key| (key, None)).collect();
    for &(key, doc) in primary::TYPES.iter().chain(if linux { linux::TYPES } else { &[] }) {
        types.insert(key, Some(doc));
    }
    tables.push_str("static TYPES: &[[u32; 2]] = &[\n");
    for (key, doc) in types {
        writeln!(tables, "[{}, {}],", text.id(key), doc.map_or(u32::MAX, |s| text.id(s))).unwrap();
    }
    tables.push_str("];\n");
    for (name, rows, overrides) in [
        ("ATTRIBUTES", primary::ATTRIBUTES, linux::ATTRIBUTES),
        ("FUNCTIONS", primary::FUNCTIONS, linux::FUNCTIONS),
    ] {
        let mut sorted = BTreeMap::new();
        for &(owner, key, doc) in rows.iter().chain(if linux { overrides } else { &[] }) {
            sorted.insert((owner, key), doc);
        }
        writeln!(tables, "static {name}: &[[u32; 3]] = &[").unwrap();
        for ((owner, key), doc) in sorted {
            writeln!(tables, "[{}, {}, {}],", text.id(owner), text.id(key), text.id(doc)).unwrap();
        }
        tables.push_str("];\n");
    }
    writeln!(tables, "static ENDS: &[u32] = &{:?};", text.ends).unwrap();
    fs::write(out.join("builtin_doc_index.rs"), tables).expect("write builtin doc index");
    fs::write(out.join("builtin_doc_text"), text.utf8).expect("write builtin doc text");
}
