//! Direct `eval` call sites and the scope of the code they compile at run time.
//!
//! A direct `eval(…)` (a call whose callee is the unshadowed identifier `eval`, not an
//! optional call) sees every binding visible at the call, the caller's `this`, its
//! `arguments` and the home object `super` uses. The analyzer models the call as a phantom
//! arrow function created at that point that uses all of them: the capture analysis turns
//! them into cells exactly as it would for a closure, and the phantom's `free` list fixes
//! the order of the cells the call passes ([`EvalSite`]). The code generator lowers the call
//! to `Intrinsic::JsDirectEval(callee, env, …args)`, where `env` is a tuple of a
//! [`describe`]d environment and those cells.
//!
//! The eval code itself is analyzed by [`analyze_eval`]: a synthetic outer scope (function
//! [`MODULE`]) owns one binding per described entry, all of them captured, and the eval body
//! is an arrow-like function nested in it (lexical `this`, `arguments`, `super`), whose own
//! `free` list selects the environment cells its closure receives.

use std::fmt::Write as _;
use std::rc::Rc;

use frontend::hash::FastMap;

use super::{
    Analyzer, BindKind, BindingId, ExportTarget, FnBody, FrameKey, FuncId, FuncKind,
    MODULE, ScopeTable,
};
use crate::CompileError;
use crate::ast::{Expr, Program};

/// A direct `eval(…)` call site, keyed in [`ScopeTable::direct_evals`] by the `span.start`
/// of its `eval` identifier.
#[derive(Clone, Debug)]
pub struct EvalSite {
    /// The phantom arrow scope standing for the eval code: its `free` list is the order of
    /// the environment cells the call passes.
    pub scope: FuncId,
    /// Every name visible at the call (the innermost declaration of each), sorted by name.
    pub names: Vec<BindingId>,
    /// The caller's `this` binding, when its nearest non-arrow function has one.
    pub this: Option<BindingId>,
    /// The caller's `arguments` (the implicit object or a declared binding).
    pub arguments: Option<BindingId>,
    /// The inner name binding of the innermost enclosing class (the home object of `super`).
    pub home: Option<BindingId>,
    /// The caller's `new.target` binding, when its nearest non-arrow function is
    /// constructible.
    pub new_target: Option<BindingId>,
    /// Whether the call is inside a non-arrow function, where `new.target` is allowed.
    pub in_function: bool,
}

/// The environment of code compiled for `eval`, decoded from a [`describe`]d string.
#[derive(Clone, Debug, Default)]
pub struct Outer {
    /// The bindings, in description order.
    pub entries: Vec<OuterEntry>,
    /// The entry holding `this`.
    pub this: Option<usize>,
    /// The entry holding `arguments`.
    pub arguments: Option<usize>,
    /// The entry holding the home object of `super`.
    pub home: Option<usize>,
    /// The entry holding the caller's `new.target`. Without one, `new.target` in the eval
    /// code is `undefined` inside a function ([`Self::in_function`]) and a syntax error
    /// outside.
    pub new_target: Option<usize>,
    /// Whether the caller is inside a non-arrow function.
    pub in_function: bool,
}

/// One binding of an [`Outer`] environment.
#[derive(Clone, Debug)]
pub struct OuterEntry {
    /// The name.
    pub name: Rc<str>,
    /// What declared it.
    pub kind: BindKind,
    /// The index of its cell among the environment cells; `None` for a namespace member.
    pub cell: Option<u32>,
    /// The entry holding the namespace or enum object whose property it is.
    pub ns: Option<usize>,
    /// The property a live import reads from the module in its cell.
    pub import: Option<Box<str>>,
    /// Whether code names it (`this`, the implicit `arguments`, a shadowed binding: not).
    pub visible: bool,
}

const fn kind_code(kind: BindKind) -> char {
    match kind {
        BindKind::Hidden => 'h',
        BindKind::Var => 'v',
        BindKind::Enum => 'e',
        BindKind::Namespace => 'n',
        BindKind::Function => 'f',
        BindKind::Param => 'p',
        BindKind::Let => 'l',
        BindKind::Const => 'c',
        BindKind::Class => 'k',
        BindKind::ClassInner => 'K',
        BindKind::FuncName => 'F',
        BindKind::Import => 'i',
        BindKind::This => 't',
    }
}

const fn code_kind(code: char) -> Option<BindKind> {
    Some(match code {
        'h' => BindKind::Hidden,
        'v' => BindKind::Var,
        'e' => BindKind::Enum,
        'n' => BindKind::Namespace,
        'f' => BindKind::Function,
        'p' => BindKind::Param,
        'l' => BindKind::Let,
        'c' => BindKind::Const,
        'k' => BindKind::Class,
        'K' => BindKind::ClassInner,
        'F' => BindKind::FuncName,
        'i' => BindKind::Import,
        't' => BindKind::This,
        _ => return None,
    })
}

/// The environment of direct eval `site` as text: one line of flags, then one line per
/// entry (`cell`, kind, namespace entry, import, visibility, name, tab separated). Entries
/// with cells come first, in the order of the call's cells.
pub fn describe(t: &ScopeTable, site: &EvalSite) -> String {
    let mut order: Vec<BindingId> = t.funcs[site.scope].free.clone();
    let cells = order.len();
    for &binding in &site.names {
        if t.bindings[binding].ns_mirror.is_some() && !order.contains(&binding) {
            order.push(binding);
        }
    }
    let index_of = |binding: Option<BindingId>| -> String {
        binding
            .and_then(|binding| order.iter().position(|&known| known == binding))
            .map_or_else(|| "-".to_owned(), |index| index.to_string())
    };
    let mut text = format!(
        "{}\t{}\t{}\t{}\t{}\n",
        u8::from(site.in_function),
        index_of(site.new_target),
        index_of(site.this),
        index_of(site.arguments),
        index_of(site.home),
    );
    for (index, &binding) in order.iter().enumerate() {
        let entry = &t.bindings[binding];
        let cell = if index < cells {
            index.to_string()
        } else {
            "-".to_owned()
        };
        let import = match t.import_values.get(&binding) {
            None => "-".to_owned(),
            Some(name) => format!("={name}"),
        };
        let visible = site.names.contains(&binding);
        let _ = writeln!(
            text,
            "{cell}\t{}\t{}\t{import}\t{}\t{}",
            kind_code(entry.kind),
            index_of(entry.ns_mirror),
            u8::from(visible),
            entry.name,
        );
    }
    text
}

/// Decodes a [`describe`]d environment; `None` for malformed text.
pub fn parse_outer(text: &str) -> Option<Outer> {
    fn index(field: &str) -> Option<Option<usize>> {
        if field == "-" {
            Some(None)
        } else {
            field.parse().ok().map(Some)
        }
    }
    let mut lines = text.lines();
    let mut flags = lines.next()?.split('\t');
    let in_function = flags.next()? == "1";
    let new_target = index(flags.next()?)?;
    let this = index(flags.next()?)?;
    let arguments = index(flags.next()?)?;
    let home = index(flags.next()?)?;
    let mut entries = Vec::new();
    for line in lines {
        let mut fields = line.splitn(6, '\t');
        let cell = index(fields.next()?)?.map(|cell| cell as u32);
        let kind = code_kind(fields.next()?.chars().next()?)?;
        let ns = index(fields.next()?)?;
        let import = match fields.next()? {
            "-" => None,
            named => Some(named.strip_prefix('=')?.into()),
        };
        let visible = fields.next()? == "1";
        let name = fields.next()?.into();
        entries.push(OuterEntry {
            name,
            kind,
            cell,
            ns,
            import,
            visible,
        });
    }
    let count = entries.len();
    let valid = |entry: Option<usize>| entry.is_none_or(|entry| entry < count);
    (valid(new_target)
        && valid(this)
        && valid(arguments)
        && valid(home)
        && entries.iter().all(|entry| valid(entry.ns)))
    .then_some(Outer {
        entries,
        this,
        arguments,
        home,
        new_target,
        in_function,
    })
}

/// The analysis of code compiled for `eval`.
pub struct EvalScope<'p> {
    /// The scope table.
    pub table: ScopeTable<'p>,
    /// The eval body's function scope.
    pub body: FuncId,
    /// For each closure entry of the body, the index of the environment cell it receives.
    pub cells: Vec<u32>,
    /// The home object binding, for the code generator's class stack.
    pub home: Option<BindingId>,
    /// The `var` and function names that are properties of the global object (global
    /// code that is not strict), for the caller to define before the body runs.
    pub global_vars: Vec<Rc<str>>,
    /// Script lexical bindings (name and immutability); these live across executions but
    /// are not properties of the context's global object.
    pub global_lexicals: Vec<(Rc<str>, bool)>,
}

/// Analyzes the `eval` code `program` in the environment `outer`. With `global_vars`, the
/// body's top-level `var` and function declarations are globals (non-strict global code).
pub fn analyze_eval<'p>(
    program: &Program<'p>,
    outer: &'p Outer,
    global_vars: bool,
    script_lexicals: bool,
) -> Result<EvalScope<'p>, CompileError> {
    let mut analyzer = Analyzer {
        t: ScopeTable::default(),
        frames: Vec::new(),
        names: FastMap::default(),
        shadows: Vec::new(),
        uses: Vec::new(),
        per_iter: Vec::new(),
        func: MODULE,
        script: false,
        deferred_const_uses: Vec::new(),
        error: None,
        ns_exports: FastMap::default(),
        enum_members: FastMap::default(),
        derived_ctors: Vec::new(),
        field_initializers: None,
        eval_in_function: outer.in_function,
    };
    let outer_kind = if outer.arguments.is_some() {
        FuncKind::Function
    } else if outer.this.is_some() {
        // Provides `this` but no implicit `arguments`.
        FuncKind::StaticInit
    } else {
        FuncKind::Module
    };
    let scope = analyzer.new_func(outer_kind, false, false);
    analyzer.func = scope;
    analyzer.push_frame(FrameKey::Func(scope), ExportTarget::None);
    let mut bindings = Vec::with_capacity(outer.entries.len());
    for entry in &outer.entries {
        let binding = analyzer.new_binding(&*entry.name, entry.kind, scope);
        if let Some(import) = &entry.import {
            analyzer.t.import_values.insert(binding, import.clone());
        }
        bindings.push(binding);
    }
    for (entry, &binding) in outer.entries.iter().zip(&bindings) {
        analyzer.t.bindings[binding].ns_mirror = entry.ns.map(|ns| bindings[ns]);
        if entry.visible {
            let at = analyzer.binding_entry(0, (&*entry.name).into(), binding);
            analyzer.shadows[at].binding = binding;
        }
    }
    analyzer.t.funcs[scope].this_binding = outer.this.map(|entry| bindings[entry]);
    analyzer.t.funcs[scope].new_target = outer.new_target.map(|entry| bindings[entry]);
    analyzer.t.funcs[scope].arguments = outer.arguments.map(|entry| bindings[entry]);
    let home = outer.home.map(|entry| bindings[entry]);
    analyzer.frames.last_mut().expect("the outer frame").class = home;

    let body = analyzer.new_func(FuncKind::Arrow, false, false);
    let saved = analyzer.enter_func(body, ExportTarget::None);
    analyzer.function_body(body, &[], FnBody::Stmts(&program.body));
    analyzer.leave_func(saved);
    analyzer.pop_frame();

    let mut names = Vec::new();
    let mut lexicals = Vec::new();
    if global_vars {
        let declared = std::mem::take(&mut analyzer.t.funcs[body].body_bindings);
        for binding in declared {
            let entry = &mut analyzer.t.bindings[binding];
            // Names starting with `.` are the compiler's own (the completion value).
            if matches!(entry.kind, BindKind::Var | BindKind::Function) && !entry.name.starts_with('.') {
                entry.global = true;
                names.push(Rc::from(&*entry.name));
                if entry.kind == BindKind::Function {
                    analyzer.t.funcs[body].body_bindings.push(binding);
                }
            } else if script_lexicals && matches!(entry.kind, BindKind::Let | BindKind::Const | BindKind::Class) {
                entry.global = true;
                lexicals.push((Rc::from(&*entry.name), entry.kind == BindKind::Const));
            } else {
                analyzer.t.funcs[body].body_bindings.push(binding);
            }
        }
    }
    // Module-scope hidden bindings the body created (tagged template caches) belong to the
    // eval body: the synthetic outer scope never runs.
    for binding in std::mem::take(&mut analyzer.t.funcs[scope].body_bindings) {
        analyzer.t.bindings[binding].owner = body;
        analyzer.t.funcs[body].body_bindings.push(binding);
    }
    if let Some(error) = analyzer.error.take() {
        return Err(error);
    }
    let table = analyzer.finish();
    let cells = table.funcs[body]
        .free
        .iter()
        .map(|binding| {
            let index = bindings
                .iter()
                .position(|known| known == binding)
                .and_then(|entry| outer.entries[entry].cell);
            index.ok_or_else(|| CompileError {
                message: format!(
                    "internal compiler error: eval code needs `{}` without a cell",
                    table.bindings[*binding].name
                )
                .into(),
                line: 1,
                column: 1,
            })
        })
        .collect::<Result<Vec<u32>, CompileError>>()?;
    Ok(EvalScope {
        table,
        body,
        cells,
        home,
        global_vars: names,
        global_lexicals: lexicals,
    })
}

impl Analyzer<'_> {
    /// Records `expr` when it is a direct `eval(…)` call (analyzed already): every binding
    /// visible here, `this`, `arguments` and the home object become cells it passes.
    pub(super) fn note_direct_eval(&mut self, expr: &Expr) {
        let Expr::Call {
            callee,
            optional: false,
            ..
        } = expr
        else {
            return;
        };
        let Expr::Ident(name, span) = &**callee else {
            return;
        };
        if &**name != "eval" || self.t.refs.contains_key(&span.start) {
            return;
        }
        let mut names: Vec<_> = self.names.values().map(|&at| self.shadows[at].binding).collect();
        names.sort_unstable_by_key(|&binding| &self.t.bindings[binding].name);
        // As `super` resolves: the innermost class, unless an object literal method
        // (whose home object `super` does not support) comes first.
        let mut home = None;
        for frame in self.frames.iter().rev() {
            if frame.class.is_some() {
                home = frame.class;
                break;
            }
            if let FrameKey::Func(func) = frame.key
                && self.t.funcs[func].kind == FuncKind::ObjectMethod
            {
                break;
            }
        }
        let this_func = self.lexical_this_func();
        let scope = self.new_func(FuncKind::Arrow, false, false);
        let saved = self.enter_func(scope, ExportTarget::None);
        let arguments = self.resolve_arguments();
        let this = this_func.map(|func| self.ensure_this(func));
        let new_target = this_func.and_then(|func| self.new_target_of(func));
        for binding in this
            .into_iter()
            .chain(new_target)
            .chain(arguments)
            .chain(names.iter().copied())
            .chain(home)
        {
            self.use_binding(binding);
        }
        self.leave_func(saved);
        self.t.direct_evals.insert(
            span.start,
            EvalSite {
                scope,
                names,
                this,
                arguments,
                home,
                new_target,
                in_function: this_func.is_some(),
            },
        );
    }

    /// The non-arrow function whose `this` code in the current function sees, unless that is
    /// the module or a namespace.
    fn lexical_this_func(&self) -> Option<FuncId> {
        let mut current = self.func;
        loop {
            let scope = &self.t.funcs[current];
            if scope.kind.is_transparent() {
                current = scope.parent?;
            } else if scope.kind.provides_this() {
                return Some(current);
            } else {
                return None;
            }
        }
    }
}
