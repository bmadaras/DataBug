//! DROP statements for the explorer's *Drop…* command: one object, every
//! object in a folder (all the tables of a schema, say), or a whole schema.
//!
//! Tables are dropped referencing tables first, so a foreign key between two
//! of them never blocks the drop. Where the engine drops several relations in
//! one statement (PostgreSQL, MySQL, SQL Server), they go in one statement;
//! on PostgreSQL that statement is all-or-nothing.

use crate::ddl::{self, Stmt};
use databug_core::{DbObject, Dialect, ObjectKind, TableInfo};

/// Whether *Drop…* is offered for objects of this kind on this dialect.
pub fn droppable(d: Dialect, kind: ObjectKind) -> bool {
    use ObjectKind::*;
    // Athena's DDL is Hive's (backtick names), not its SQL
    if matches!(d, Dialect::Mongo | Dialect::Redis | Dialect::PartiQl | Dialect::Athena) {
        return false;
    }
    match kind {
        Table | View | Procedure | Function | Trigger => true,
        MaterializedView => matches!(d, Dialect::Postgres | Dialect::ClickHouse),
        Aggregate => d == Dialect::Postgres,
        TableFunction | Sequence => matches!(d, Dialect::Postgres | Dialect::MsSql),
        Synonym | Assembly | ClrProcedure | ClrFunction | ClrTableFunction | ClrAggregate | ClrTrigger => d == Dialect::MsSql,
        Event => d == Dialect::MySql,
        Collection | Key => false,
    }
}

/// Whether the dialect has a `CASCADE` option worth offering.
pub fn has_cascade(d: Dialect) -> bool {
    d == Dialect::Postgres
}

/// What dropping a schema is called: MySQL's schemas are databases.
pub fn schema_word(d: Dialect) -> &'static str {
    if matches!(d, Dialect::MySql | Dialect::ClickHouse) {
        "database"
    } else {
        "schema"
    }
}

/// `DROP SCHEMA` (or MySQL's `DROP DATABASE`), where the engine has one.
pub fn drop_schema(d: Dialect, schema: &str, cascade: bool) -> Option<Stmt> {
    let q = d.quote_ident(schema);
    match d {
        Dialect::Postgres => Some(Stmt::new(format!("DROP SCHEMA {q}{}", if cascade { " CASCADE" } else { "" }))),
        Dialect::MsSql => Some(Stmt::new(format!("DROP SCHEMA {q}"))),
        Dialect::MySql | Dialect::ClickHouse => Some(Stmt::new(format!("DROP DATABASE {q}"))),
        _ => None,
    }
}

/// Order `names` so that a table comes before the tables it references.
/// `tables` is the schema's tables (for their foreign keys); names not in it
/// keep their place. Cycles fall back to the given order.
pub fn order_for_drop(names: &[String], schema: &str, tables: &[TableInfo]) -> Vec<String> {
    let refs = |n: &str| -> Vec<String> {
        tables
            .iter()
            .find(|t| t.name == n)
            .map(|t| t.foreign_keys.iter().filter(|fk| fk.ref_schema.is_empty() || fk.ref_schema == schema).map(|fk| fk.ref_table.clone()).filter(|r| r != n).collect())
            .unwrap_or_default()
    };
    let mut left: Vec<String> = names.to_vec();
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        // a table nothing left references can go now
        let i = left.iter().position(|n| !left.iter().any(|o| o != n && refs(o).iter().any(|r| r == n)));
        out.push(left.remove(i.unwrap_or(0)));
    }
    out
}

/// Tables outside `names` whose foreign keys point at one of `names`, as
/// "orders → customers". PostgreSQL refuses the drop without CASCADE;
/// MySQL and SQL Server refuse it outright.
pub fn outside_references(names: &[String], schema: &str, tables: &[TableInfo]) -> Vec<String> {
    let mut out = Vec::new();
    for t in tables.iter().filter(|t| !names.contains(&t.name)) {
        for fk in &t.foreign_keys {
            if (fk.ref_schema.is_empty() || fk.ref_schema == schema) && names.contains(&fk.ref_table) {
                let line = format!("{} → {}", t.name, fk.ref_table);
                if !out.contains(&line) {
                    out.push(line);
                }
            }
        }
    }
    out
}

/// Statements that drop `objs` from `schema`, in the given order (put tables
/// through `order_for_drop` first). `cascade` only applies on PostgreSQL.
pub fn drop_statements(d: Dialect, schema: &str, objs: &[DbObject], cascade: bool) -> Vec<Stmt> {
    let cascade = if cascade && has_cascade(d) { " CASCADE" } else { "" };
    let combine = matches!(d, Dialect::Postgres | Dialect::MySql | Dialect::MsSql);
    let mut out = Vec::new();
    let mut done = vec![false; objs.len()];
    for (i, o) in objs.iter().enumerate() {
        if done[i] {
            continue;
        }
        if o.kind.is_relation() && combine {
            // every relation of this kind in one statement
            let mut names = Vec::new();
            for (j, x) in objs.iter().enumerate() {
                if !done[j] && x.kind == o.kind {
                    done[j] = true;
                    names.push(ddl::qualified(d, schema, &x.name));
                }
            }
            let what = match o.kind {
                ObjectKind::View => "VIEW",
                ObjectKind::MaterializedView => "MATERIALIZED VIEW",
                _ => "TABLE",
            };
            out.push(Stmt::new(format!("DROP {what} {}{cascade}", names.join(", "))));
            continue;
        }
        done[i] = true;
        let mut s = if o.kind.is_relation() { ddl::drop_relation(d, schema, &o.name, o.kind) } else { crate::diff::drop_object(d, schema, o) };
        if !s.sql.is_empty() {
            s.sql.push_str(cascade);
        }
        out.push(s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use databug_core::ForeignKey;

    fn table(name: &str, refs: &[&str]) -> TableInfo {
        let mut t = TableInfo::new(name, ObjectKind::Table);
        t.foreign_keys = refs.iter().map(|r| ForeignKey { name: format!("fk_{name}_{r}"), columns: vec!["x".into()], ref_schema: "s".into(), ref_table: (*r).into(), ref_columns: vec!["id".into()], on_delete: String::new() }).collect();
        t
    }

    fn rel(name: &str, kind: ObjectKind) -> DbObject {
        DbObject { name: name.into(), kind, detail: String::new(), ident: String::new(), table: None }
    }

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn referencing_tables_go_first() {
        let tables = vec![table("customers", &[]), table("orders", &["customers"]), table("order_items", &["orders", "products"]), table("products", &[])];
        let order = order_for_drop(&names(&["customers", "orders", "order_items", "products"]), "s", &tables);
        let pos = |n: &str| order.iter().position(|x| x == n).unwrap();
        assert!(pos("order_items") < pos("orders"));
        assert!(pos("orders") < pos("customers"));
        assert!(pos("order_items") < pos("products"));
        // a cycle still drops everything
        let cyc = vec![table("a", &["b"]), table("b", &["a"])];
        assert_eq!(order_for_drop(&names(&["a", "b"]), "s", &cyc).len(), 2);
    }

    #[test]
    fn references_from_tables_that_stay() {
        let tables = vec![table("customers", &[]), table("orders", &["customers"])];
        assert_eq!(outside_references(&names(&["customers"]), "s", &tables), vec!["orders → customers"]);
        assert!(outside_references(&names(&["customers", "orders"]), "s", &tables).is_empty());
    }

    #[test]
    fn one_statement_per_kind_where_supported() {
        let objs = [rel("order_items", ObjectKind::Table), rel("orders", ObjectKind::Table)];
        let pg = drop_statements(Dialect::Postgres, "sales", &objs, true);
        assert_eq!(pg, vec![Stmt::new("DROP TABLE sales.order_items, sales.orders CASCADE")]);
        let ms = drop_statements(Dialect::MsSql, "dbo", &objs, true);
        assert_eq!(ms, vec![Stmt::new("DROP TABLE dbo.order_items, dbo.orders")]);
        // SQLite drops one table per statement, in order
        let lite = drop_statements(Dialect::Sqlite, "main", &objs, false);
        assert_eq!(lite.iter().map(|s| s.sql.as_str()).collect::<Vec<_>>(), ["DROP TABLE order_items", "DROP TABLE orders"]);
    }

    #[test]
    fn routines_keep_their_signatures() {
        let f = DbObject { name: "total".into(), kind: ObjectKind::Function, detail: "integer".into(), ident: String::new(), table: None };
        assert_eq!(drop_statements(Dialect::Postgres, "public", &[f], true)[0].sql, "DROP FUNCTION public.total(integer) CASCADE");
    }

    #[test]
    fn schemas() {
        assert_eq!(drop_schema(Dialect::Postgres, "sales", true).unwrap().sql, "DROP SCHEMA sales CASCADE");
        assert_eq!(drop_schema(Dialect::MsSql, "sales", true).unwrap().sql, "DROP SCHEMA sales");
        assert_eq!(drop_schema(Dialect::MySql, "store", false).unwrap().sql, "DROP DATABASE store");
        assert!(drop_schema(Dialect::Sqlite, "main", false).is_none());
        assert!(!droppable(Dialect::Mongo, ObjectKind::Collection));
        assert!(!droppable(Dialect::MySql, ObjectKind::Sequence));
    }
}
