//! Loaded code objects as bytecode listings: [`CodeListing`] feeds
//! [`compiler::write_listing`] for `_x2.dis` and the JIT's trace and baseline listings.

use core::fmt::{self, Write as _};

use abi::{Ins, Op, Role, SiteKind, Value};
use compiler::{Listing, PositionEntry, Text};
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
    adaptive: bool,
}

impl CodeListing {
    /// The listing of `code`; `adaptive` adds each site's quickening state
    /// ([`Listing::annotate`]).
    pub fn new(code: Gc<Code>, adaptive: bool) -> Self {
        let names = Gc::<tuple::Tuple>::downcast(code.names()).map_or_else(Vec::new, |names| {
            (0..tuple::len(names))
                .map(|i| text_of(tuple::item(names, i)))
                .collect()
        });
        Self {
            names,
            attr: (0..code.attr_site_count())
                .map(|site| text_of(code.attr_name(site)))
                .collect(),
            global: (0..code.global_site_count())
                .map(|site| text_of(code.global_name(site)))
                .collect(),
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

impl Listing for CodeListing {
    fn words(&self) -> &[Ins] {
        self.code.canon()
    }

    fn positions(&self) -> &[PositionEntry] {
        &self.positions
    }

    fn write_symbol(&self, f: &mut fmt::Formatter<'_>, role: Role, index: usize) -> fmt::Result {
        let missing = String::new();
        match role {
            Role::Name => write!(f, "N'{}'", Text(self.names.get(index).unwrap_or(&missing))),
            Role::Cell => write!(
                f,
                "U{index} {}",
                Text(self.cells.get(index).unwrap_or(&missing))
            ),
            Role::Site(SiteKind::Attr) => {
                write!(f, "@{}", Text(self.attr.get(index).unwrap_or(&missing)))
            }
            Role::Site(SiteKind::Global) => {
                write!(f, "@{}", Text(self.global.get(index).unwrap_or(&missing)))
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
        let (true, Some((kind, index))) = (self.adaptive, site) else {
            return Ok(());
        };
        let canon = self.code.canon();
        let core = pc + usize::from(canon[pc].op() == Some(Op::WIDE));
        let name = self.code.execution_op(core as u32).map_or("?", Op::name);
        write!(out, "  | {name}")?;
        if let Some(state) = self.state(kind, index) {
            match state.counter {
                SPECIALISED => out.push_str(" specialised"),
                DISABLED => out.push_str(" disabled"),
                counter => write!(out, " warming {counter}")?,
            }
            write!(out, " misses={} respecs={}", state.misses, state.respecs)?;
        }
        Ok(())
    }
}
