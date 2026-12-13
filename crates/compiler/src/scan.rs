//! AST scans for annotated assignments and virtual tuple locals.

mod tuples;

pub(crate) use tuples::{index, virtual_tuples};

use frontend::ast::{Ast, List, Stmt, StmtId};

/// The annotated assignments of a module or class body whose target is a simple name, in
/// source (pre-order) order: their positions are the indices `__conditional_annotations__`
/// records and the scope's `__annotate__` tests. Nested `def`/`class` bodies are skipped.
pub fn annotations(ast: &Ast, body: List<StmtId>) -> Vec<StmtId> {
    let mut found = Vec::new();
    collect_annotations(ast, body, &mut found);
    found
}

fn collect_annotations(ast: &Ast, body: List<StmtId>, found: &mut Vec<StmtId>) {
    for &stmt in &ast[body] {
        match ast[stmt] {
            Stmt::AnnAssign { simple: true, .. } => found.push(stmt),
            Stmt::For { body, orelse, .. }
            | Stmt::AsyncFor { body, orelse, .. }
            | Stmt::While { body, orelse, .. }
            | Stmt::If { body, orelse, .. } => {
                collect_annotations(ast, body, found);
                collect_annotations(ast, orelse, found);
            }
            Stmt::With { body, .. } | Stmt::AsyncWith { body, .. } => {
                collect_annotations(ast, body, found);
            }
            Stmt::Try {
                body,
                handlers,
                orelse,
                finalbody,
            }
            | Stmt::TryStar {
                body,
                handlers,
                orelse,
                finalbody,
            } => {
                collect_annotations(ast, body, found);
                for handler in &ast[handlers] {
                    collect_annotations(ast, handler.body, found);
                }
                collect_annotations(ast, orelse, found);
                collect_annotations(ast, finalbody, found);
            }
            Stmt::Match { cases, .. } => {
                for case in &ast[cases] {
                    collect_annotations(ast, case.body, found);
                }
            }
            _ => {}
        }
    }
}
