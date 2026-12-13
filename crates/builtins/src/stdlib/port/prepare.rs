//! Prepares a port's precompiled members (`src/stdlib/<dir>/members.py`, ADR 0217) for
//! loading: shared by the build script, which embeds every port's members (and, through
//! [`embed`], the subinterpreter modules' Python layer), and `members::compile`, which
//! prepares members at run time.
//!
//! A members file starts with the line `# port: <module>`, the dotted name of the upstream
//! module. Its top-level statements are `def`, `async def` and `class` statements (with their
//! decorators), `type` statements, `name = lambda ...` and `name.attribute = lambda ...`
//! assignments (definitions by expression), `import` and
//! `from ... import` statements (lazy ones included: a lazy import's placeholder must come
//! from the module's own frame) and `if` statements whose branches hold only such statements
//! (upstream's conditional definitions, with upstream's conditions and indentation); nothing
//! else. The unconditional definitions' names are
//! distinct. A line `# line N` puts the line after it at line `N` of the
//! compiled text, so code objects carry the upstream file's line numbers and tracebacks and
//! `inspect.getsource` show the upstream lines; the directives must go forward.

use frontend::ast::{Ast, Expr, ExprId, Mod, Mode, Stmt, StmtId};

/// A members file ready to load.
pub struct Prepared {
    /// The upstream module's dotted name.
    pub module: String,
    /// The compiled text: the file with its directives applied.
    pub text: String,
    /// The verified, indexed image of the module unit (`compiler::cache::encode_embedded`);
    /// its code objects are named `<members MODULE>` until the loader names them after the
    /// module's file.
    pub image: Vec<u8>,
}

/// The file name the image's code objects carry.
fn placeholder(module: &str) -> String {
    format!("<members {module}>")
}

/// Applies the directives of `source`, checks its statements, and compiles and verifies it
/// at the default optimization level.
///
/// # Errors
/// What is wrong with the file: a missing header, a directive going backwards, a statement
/// that is not a member, a syntax error, a compiler warning, a `\N{...}` escape (which needs
/// `unicodedata` at compile time).
pub fn prepare(source: &str) -> Result<Prepared, String> {
    let mut lines = source.lines();
    let module = lines
        .next()
        .and_then(|line| line.strip_prefix("# port: "))
        .map(str::trim)
        .filter(|module| !module.is_empty())
        .ok_or("the first line must be `# port: <module>`")?
        .to_owned();
    // The header stays line 1, empty.
    let mut text = String::from("\n");
    let mut written = 1_u32;
    for (index, line) in (2_u32..).zip(lines) {
        if let Some(target) = line.strip_prefix("# line ") {
            let target: u32 = target
                .trim()
                .parse()
                .map_err(|_| format!("line {index}: `# line` needs a line number"))?;
            if target <= written {
                return Err(format!(
                    "line {index}: `# line {target}` goes back (line {written} is written)"
                ));
            }
            while written + 1 < target {
                text.push('\n');
                written += 1;
            }
            continue;
        }
        text.push_str(line);
        text.push('\n');
        written += 1;
    }
    let ast = frontend::parse::parse(&text, Mode::Module)
        .map_err(|error| format!("{module} members: {error}"))?;
    let Mod::Module { body } = ast.root() else {
        unreachable!("a module parse has a module root");
    };
    let mut names: Vec<&str> = Vec::new();
    for &statement in &ast[body] {
        let name = match ast[statement] {
            Stmt::FunctionDef { name, .. }
            | Stmt::AsyncFunctionDef { name, .. }
            | Stmt::ClassDef { name, .. } => &ast[name],
            Stmt::TypeAlias { name, .. } => alias_name(&ast, name).ok_or_else(|| not_a_member(&ast, statement))?,
            Stmt::Assign { targets, value } => match lambda_target(&ast, &ast[targets], value) {
                Some(LambdaTarget::Name(name)) => name,
                Some(LambdaTarget::Attribute) => continue,
                None => return Err(not_a_member(&ast, statement)),
            },
            Stmt::If { body, orelse, .. } => {
                conditional(&ast, &ast[body])?;
                conditional(&ast, &ast[orelse])?;
                continue;
            }
            Stmt::Import { .. } | Stmt::ImportFrom { .. } => continue,
            _ => return Err(not_a_member(&ast, statement)),
        };
        if names.contains(&name) {
            return Err(format!("{module} members: {name} is defined twice"));
        }
        names.push(name);
    }
    let image = embed(&text, &placeholder(&module))?;
    Ok(Prepared { module, text, image })
}

/// Checks a branch of a members file's `if`: definitions, imports and nested `if`s only.
fn conditional(ast: &Ast, branch: &[StmtId]) -> Result<(), String> {
    for &statement in branch {
        match ast[statement] {
            Stmt::FunctionDef { .. }
            | Stmt::AsyncFunctionDef { .. }
            | Stmt::ClassDef { .. }
            | Stmt::Import { .. }
            | Stmt::ImportFrom { .. } => {}
            Stmt::Assign { targets, value } if lambda_target(ast, &ast[targets], value).is_some() => {}
            Stmt::TypeAlias { name, .. } if alias_name(ast, name).is_some() => {}
            Stmt::If { body, orelse, .. } => {
                conditional(ast, &ast[body])?;
                conditional(ast, &ast[orelse])?;
            }
            _ => return Err(not_a_member(ast, statement)),
        }
    }
    Ok(())
}

/// What a lambda assignment of a members file binds.
enum LambdaTarget<'a> {
    /// `name = lambda ...`: a definition by expression.
    Name(&'a str),
    /// `Name.attribute = lambda ...` (`TypedDict.__mro_entries__`): a lambda stored on a
    /// member, which binds no module name.
    Attribute,
}

/// The target of `target = lambda ...` with one plain name target, or one attribute of a
/// plain name; `None` for any other assignment.
fn lambda_target<'a>(ast: &'a Ast, targets: &[ExprId], value: ExprId) -> Option<LambdaTarget<'a>> {
    let [target] = targets else { return None };
    if !matches!(ast[value], Expr::Lambda { .. }) {
        return None;
    }
    match ast[*target] {
        Expr::Name { id, .. } => Some(LambdaTarget::Name(&ast[id])),
        Expr::Attribute { value: object, .. } if matches!(ast[object], Expr::Name { .. }) => Some(LambdaTarget::Attribute),
        _ => None,
    }
}

/// The name a `type name = value` statement binds (its value is evaluated lazily, as upstream
/// evaluates it).
fn alias_name(ast: &Ast, name: ExprId) -> Option<&str> {
    match ast[name] {
        Expr::Name { id, .. } => Some(&ast[id]),
        _ => None,
    }
}

/// The error for `statement`, which a members file may not hold.
fn not_a_member(ast: &Ast, statement: StmtId) -> String {
    let line = ast.line(ast.span(statement).lo);
    format!("line {line}: a members file holds only def, class, type, lambda assignment, import and if statements")
}

/// Compiles module source `text` at the default optimization level, naming its code objects
/// `filename`, and returns the verified, indexed image `compiler::cache::Blob::from_embedded`
/// opens. Also builds the subinterpreter modules' Python layer (`src/stdlib/interp_glue`).
///
/// # Errors
/// A syntax error, a compiler warning, or a `\N{...}` escape (which needs `unicodedata` at
/// compile time).
pub fn embed(text: &str, filename: &str) -> Result<Vec<u8>, String> {
    // The literals must compile at every legal int_max_str_digits setting.
    let (unit, warnings) = frontend::with_int_max_str_digits(640, || {
        compiler::compile_source(text, Mode::Module, filename, compiler::Options::default())
    });
    let unit = unit.map_err(|error| format!("{filename}: {error}"))?;
    if !warnings.is_empty() {
        return Err(format!("{filename}: {warnings:?}"));
    }
    if frontend::parse::take_named_escape().is_some() {
        return Err(format!("{filename}: named Unicode escapes require a run-time import"));
    }
    compiler::cache::encode_embedded(&unit).map_err(|error| format!("{filename}: {error}"))
}
