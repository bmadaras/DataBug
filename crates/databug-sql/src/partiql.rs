//! DynamoDB's PartiQL: which table and index a statement names, and whether
//! it can use a key. A SELECT without `=` or `IN` on the partition key of the
//! table or index it names reads (and bills) every item.

use crate::analyze::{significant, table_refs, unquote, Diagnostic, Severity, TableRef};
use crate::lexer::tokenize;
use databug_core::{Catalog, Dialect, IndexInfo, TableInfo};

/// The table and index a reference names: `"t"` or `"t"."index"`.
pub fn target<'a>(cat: &'a Catalog, r: &TableRef) -> Option<(&'a TableInfo, Option<&'a IndexInfo>)> {
    if let Some(t) = r.schema.as_deref().and_then(|s| cat.find_table(None, s)) {
        return Some((t, t.indexes.iter().find(|i| !i.primary && i.name == r.name)));
    }
    cat.find_table(r.schema.as_deref(), &r.name).map(|t| (t, None))
}

/// Key attributes of what a reference reads: the index's, or the table's.
pub fn key_of<'a>(t: &'a TableInfo, ix: Option<&'a IndexInfo>) -> &'a [String] {
    ix.or_else(|| t.primary_index()).map(|i| i.columns.as_slice()).unwrap_or(&[])
}

/// Attributes compared with `=` or `IN` in the statement's WHERE clause.
fn equality_attributes(stmt: &str) -> Vec<String> {
    let toks = significant(&tokenize(stmt, Dialect::PartiQl));
    let Some(w) = toks.iter().position(|t| t.is_kw(stmt, "WHERE")) else { return Vec::new() };
    toks[w + 1..].windows(2).filter(|p| p[0].is_name() && (p[1].text(stmt) == "=" || p[1].is_kw(stmt, "IN"))).map(|p| unquote(p[0].text(stmt))).collect()
}

/// Warnings and errors for one statement (`base` is its offset in the script).
pub fn inspect_statement(stmt: &str, base: usize, cat: &Catalog, out: &mut Vec<Diagnostic>) {
    let first = significant(&tokenize(stmt, Dialect::PartiQl)).first().map(|t| t.text(stmt).to_ascii_uppercase()).unwrap_or_default();
    let Some(r) = table_refs(stmt, Dialect::PartiQl).into_iter().next() else { return };
    let range = base + r.span.start..base + r.span.end;
    let Some((t, ix)) = target(cat, &r) else {
        if r.schema.is_none() {
            out.push(Diagnostic { range, message: format!("Unknown table '{}'", r.name), severity: Severity::Error });
        }
        return;
    };
    if r.schema.is_some() && ix.is_none() {
        out.push(Diagnostic { range, message: format!("Table '{}' has no index '{}'", t.name, r.name), severity: Severity::Error });
        return;
    }
    let eq = equality_attributes(stmt);
    let key = key_of(t, ix);
    let Some(pk) = key.first() else { return };
    match first.as_str() {
        "SELECT" if !eq.contains(pk) => {
            let what = ix.map(|i| format!("index '{}'", i.name)).unwrap_or_else(|| format!("'{}'", t.name));
            let mut message = format!("Reads every item in {what} (a full scan, billed per item read). Filter with = or IN on its partition key '{pk}'");
            // an index whose partition key the WHERE already pins
            if let Some(better) = t.indexes.iter().filter(|i| Some(i.name.as_str()) != ix.map(|x| x.name.as_str())).find(|i| i.columns.first().is_some_and(|c| eq.contains(c))) {
                let from = if better.primary { format!("\"{}\"", t.name) } else { format!("\"{}\".\"{}\"", t.name, better.name) };
                message.push_str(&format!(", or read FROM {from}, whose partition key '{}' this WHERE already uses", better.columns[0]));
            }
            out.push(Diagnostic { range, message, severity: Severity::Warning });
        }
        "UPDATE" | "DELETE" if !key.iter().all(|k| eq.contains(k)) => {
            let keys = key.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(" and ");
            out.push(Diagnostic { range, message: format!("DynamoDB changes one item at a time: the WHERE needs = on {keys}"), severity: Severity::Warning });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use databug_core::{ColumnInfo, ObjectKind, SchemaInfo};

    pub(crate) fn cat() -> Catalog {
        let mut t = TableInfo::new("Orders", ObjectKind::Table);
        for (c, pk) in [("customerId", true), ("orderId", true), ("status", false), ("total", false)] {
            t.columns.push(ColumnInfo { name: c.into(), data_type: "string".into(), nullable: !pk, primary_key: pk, default: None });
        }
        t.indexes.push(IndexInfo { name: "PRIMARY".into(), columns: vec!["customerId".into(), "orderId".into()], unique: true, primary: true, detail: "table key".into() });
        t.indexes.push(IndexInfo { name: "byStatus".into(), columns: vec!["status".into()], unique: false, primary: false, detail: "GSI".into() });
        Catalog { schemas: vec![SchemaInfo { name: "us-east-1".into(), tables: vec![t], ..Default::default() }], default_schema: "us-east-1".into(), ..Default::default() }
    }

    fn messages(sql: &str) -> Vec<String> {
        let mut out = Vec::new();
        inspect_statement(sql, 0, &cat(), &mut out);
        out.into_iter().map(|d| d.message).collect()
    }

    #[test]
    fn key_lookups_pass() {
        assert!(messages("SELECT * FROM \"Orders\" WHERE \"customerId\" = 'c1'").is_empty());
        assert!(messages("SELECT * FROM \"Orders\".\"byStatus\" WHERE status IN ['open', 'paid']").is_empty());
        assert!(messages("DELETE FROM \"Orders\" WHERE customerId = 'c1' AND orderId = 'o1'").is_empty());
    }

    #[test]
    fn scans_are_flagged_with_a_better_index() {
        let m = messages("SELECT * FROM \"Orders\" WHERE status = 'open'");
        assert_eq!(m.len(), 1);
        assert!(m[0].contains("partition key 'customerId'"), "{}", m[0]);
        assert!(m[0].contains("FROM \"Orders\".\"byStatus\""), "{}", m[0]);
        assert!(messages("SELECT * FROM \"Orders\"")[0].contains("full scan"));
    }

    #[test]
    fn writes_need_the_whole_key_and_indexes_must_exist() {
        assert!(messages("UPDATE \"Orders\" SET total = 1 WHERE customerId = 'c1'")[0].contains("'customerId' and 'orderId'"));
        assert_eq!(messages("SELECT * FROM \"Orders\".\"nope\" WHERE x = 1"), ["Table 'Orders' has no index 'nope'"]);
    }
}

#[cfg(test)]
mod completion_tests {
    use crate::complete::complete;
    use databug_core::Dialect;

    fn top(src: &str) -> Vec<(String, String)> {
        let c = complete(src, src.len(), Some(&super::tests::cat()), Dialect::PartiQl);
        c.items.into_iter().take(2).map(|i| (i.label, i.detail)).collect()
    }

    #[test]
    fn indexes_after_the_table_and_keys_first() {
        assert_eq!(top("SELECT * FROM \"Orders\"."), [("byStatus".to_string(), "GSI".to_string())]);
        assert_eq!(top("SELECT * FROM \"Orders\" WHERE ")[0], ("customerId".into(), "partition key · table key".into()));
        assert_eq!(top("SELECT * FROM \"Orders\".\"byStatus\" WHERE ")[0], ("status".into(), "partition key · index byStatus".into()));
    }
}
