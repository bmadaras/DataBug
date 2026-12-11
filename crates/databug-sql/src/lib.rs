//! SQL intelligence for DataBug: tolerant lexing, statement splitting,
//! schema-aware completion, inspections, safety checks and formatting.
//!
//! This crate has no UI or driver dependencies so it can also back a
//! language server (LSP) for other editors.

pub mod analyze;
pub mod assembly;
pub mod clickhouse;
pub mod complete;
pub mod ddl;
pub mod diff;
pub mod drop;
pub mod format;
pub mod lexer;
pub mod mongo;
pub mod mongo_docs;
pub mod params;
pub mod partiql;
pub mod redis;
pub mod rename;
pub mod roles;
pub mod split;

pub use analyze::{changes_schema, classify, dangers, inspect, name_at, single_table_source, table_refs, Danger, Diagnostic, Severity, StatementKind, TableRef};
pub use complete::{complete, complete_in, Completion, CompletionItem, ItemKind};
pub use format::format_sql;
pub use lexer::{tokenize, TokKind, Token};
pub use split::{split_batches, split_statements, statement_at, statement_parts};

#[cfg(test)]
mod tests {
    #[test]
    fn keywords_sorted() {
        let mut k = crate::lexer::KEYWORDS.to_vec();
        k.sort();
        assert_eq!(k, crate::lexer::KEYWORDS);
    }
}
