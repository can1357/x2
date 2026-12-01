//! Loaded code objects as bytecode listings: [`CodeListing`] feeds
//! [`compiler::write_listing`] for `_x2.dis` and the JIT's trace and baseline listings.

use core::fmt::{self, Write as _};

use abi::{Ins, Op, Role, SiteKind, Value};
use compiler::disasm::{write_name_operand, write_site_operand};
use compiler::{Listing, PositionEntry, Text};
use fast_hash::{FastMap, FastSet};
use objects::Gc;
use objects::string::Str;
use objects::tuple;

use super::{Code, SiteState};
use crate::quicken::{DISABLED, SPECIALISED};

/// The text of a str value; empty for anything else.
pub fn text_of(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// A loaded code object prepared for [`compiler::write_listing`]: its symbolic names as text.
pub struct CodeListing {
    code: Gc<Code>,
    names: Vec<String>,
    attr: Vec<String>,
    global: Vec<String>,
    cells: Vec<String>,
    positions: Vec<PositionEntry>,
    repeated_names: FastSet<usize>,
    repeated_attr: FastSet<usize>,
    repeated_global: FastSet<usize>,
    adaptive: bool,
}

impl CodeListing {
    /// The listing of `code`; `adaptive` adds each site's quickening state
    /// ([`Listing::annotate`]).
    pub fn new(code: Gc<Code>, adaptive: bool) -> Self {
        let names: Vec<_> = Gc::<tuple::Tuple>::downcast(code.names()).map_or_else(Vec::new, |names| {
            (0..tuple::len(names))
                .map(|i| text_of(tuple::item(names, i)))
                .collect()
        });
        let attr: Vec<_> = (0..code.attr_site_count()).map(|site| text_of(code.attr_name(site))).collect();
        let global: Vec<_> = (0..code.global_site_count()).map(|site| text_of(code.global_name(site))).collect();
        Self {
            repeated_names: repeated_indices(&names),
            repeated_attr: repeated_indices(&attr),
            repeated_global: repeated_indices(&global),
            names,
            attr,
            global,
            cells: code
                .cells()
                .iter()
                .map(|cell| text_of(code.name_at(cell.name)))
                .collect(),
            positions: code.positions().to_vec(),
            code,
            adaptive,
        }
    }

    /// The code object listed.
    pub const fn code(&self) -> Gc<Code> {
        self.code
    }

    /// `co_names` as text.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// The cell names as text, by cell index.
    pub fn cells(&self) -> &[String] {
        &self.cells
    }

    /// The attribute sites' names as text, by site.
    pub fn attr_sites(&self) -> &[String] {
        &self.attr
    }

    /// The global sites' names as text, by site.
    pub fn global_sites(&self) -> &[String] {
        &self.global
    }

    /// The quickening state of site `index` of `kind` (cold for code that has not run).
    fn state(&self, kind: SiteKind, index: usize) -> Option<SiteState> {
        self.code.site_state(kind, index)
    }
}

fn repeated_indices(names: &[String]) -> FastSet<usize> {
    let mut first = FastMap::default();
    let mut repeats = FastSet::default();
    for (index, name) in names.iter().enumerate() {
        let origin = *first.entry(name.as_str()).or_insert(index);
        if origin != index {
            repeats.insert(origin);
            repeats.insert(index);
        }
    }
    repeats
}

impl Listing for CodeListing {
    fn words(&self) -> &[Ins] {
        self.code.canon()
    }

    fn positions(&self) -> &[PositionEntry] {
        &self.positions
    }

    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result {
        fn at(names: &[String], index: usize) -> &str {
            names.get(index).map_or("", String::as_str)
        }
        match role {
            Role::Name => write_name_operand(f, at(&self.names, index), index, self.repeated_names.contains(&index)),
            Role::Cell => write!(f, "U{index} {}", Text(at(&self.cells, index))),
            Role::Site(SiteKind::Attr) => {
                write_site_operand(f, at(&self.attr, index), index, self.repeated_attr.contains(&index))
            }
            Role::Site(SiteKind::Global) => {
                write_site_operand(f, at(&self.global, index), index, self.repeated_global.contains(&index))
            }
            _ => Ok(()),
        }
    }

    /// With `adaptive`, `  | EXEC_OPNAME state` after every site-bearing instruction: the
    /// execution copy's opcode (the quickened form, or the canonical one) and the site's
    /// state (`specialised`, `disabled`, or `warming N` executions before the next attempt),
    /// with its miss and respecialisation counts.
    fn annotate(
        &self,
        out: &mut String,
        pc: usize,
        site: Option<(SiteKind, usize)>,
    ) -> fmt::Result {
        if !self.adaptive {
            return Ok(());
        }
        let canon = self.code.canon();
        let core = pc + canon[pc].prefix_words();
        let op = canon[core].op();
        let binary = if op == Some(Op::JS_BINOP)
            && compiler::opflags::js_numeric_operator(canon[core + 1].bits())
        {
            // SAFETY: `pc` is a verified binary instruction and `self.code` roots its
            // side table. The collector never moves its load block.
            unsafe { self.code.js_bin_site(pc as u32).as_ref() }
        } else {
            None
        };
        let state = if let Some((kind, index)) = site {
            self.state(kind, index)
        } else if let Some(binary) = binary {
            Some(binary.state)
        } else {
            return Ok(());
        };
        let name = self.code.execution_op(core as u32).map_or("?", Op::name);
        write!(out, "  | {name}")?;
        if let Some(state) = state {
            match state.counter {
                SPECIALISED => out.push_str(" specialised"),
                DISABLED => out.push_str(" disabled"),
                counter => write!(out, " warming {counter}")?,
            }
            write!(out, " misses={} respecs={}", state.misses, state.respecs)?;
            if state.counter == SPECIALISED {
                let storage = match (op, site) {
                    (Some(Op::JS_GET_PROP | Op::JS_SET_PROP | Op::JS_LOAD_METHOD), Some((_, index))) => {
                        self.code.attr_sites().get(index).map(|site| site.js)
                    }
                    (Some(Op::JS_GET_ELEM | Op::JS_SET_ELEM), Some((_, index))) => {
                        self.code.item_sites().get(index).map(|site| site.js)
                    }
                    _ => None,
                };
                if let Some(storage) = storage {
                    write!(out, " ways={}", crate::ops::js_cache::ways(storage))?;
                } else if let Some(binary) = binary {
                    write!(out, " numbers={}", binary.action.label())?;
                }
            }
        }
        Ok(())
    }
}
