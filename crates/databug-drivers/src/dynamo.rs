//! DynamoDB through the AWS SDK. Queries are PartiQL, sent with
//! ExecuteStatement. The catalog lists each table's key, its global and local
//! secondary indexes, and the attributes seen in a small sample of items, so
//! completion and the inspections can steer queries onto a key.

use crate::{now_secs, Batcher, Canceller, DbConnection, ExecOptions, Sink};
use async_trait::async_trait;
use aws_sdk_dynamodb::config::Credentials;
use aws_sdk_dynamodb::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_dynamodb::types::{AttributeValue, KeyType, Projection, ProjectionType, ReturnConsumedCapacity, TableDescription};
use aws_sdk_dynamodb::Client;
use base64::Engine as _;
use databug_core::{Capabilities, Catalog, ColumnInfo, ColumnMeta, ConnectionConfig, Dialect, IndexInfo, ObjectKind, Plan, QueryEvent, SchemaInfo, TableInfo};
use futures_util::StreamExt;
use std::collections::{BTreeSet, HashMap};

type Item = HashMap<String, AttributeValue>;

/// Items read from each table during introspection, to learn its attribute
/// names. Kept small because every item read is billed.
const SAMPLE_ITEMS: i32 = 10;

pub struct DynConn {
    client: Client,
    region: String,
    /// Each table's key attributes (partition key, then sort key), to put
    /// them first in results.
    keys: HashMap<String, Vec<String>>,
}

/// `Code: message` from DynamoDB, or the whole chain for errors that never
/// reached it (no credentials, no network).
fn err<E: ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(e: SdkError<E, R>) -> anyhow::Error {
    match (e.code(), e.message()) {
        (Some(code), Some(msg)) => anyhow::anyhow!("{code}: {msg}"),
        _ => anyhow::anyhow!("{}", DisplayErrorContext(e)),
    }
}

impl DynConn {
    /// `cfg.database` is the region, `cfg.user` the AWS profile and `cfg.uri`
    /// an optional endpoint (DynamoDB Local). Credentials come from the
    /// standard AWS chain; DataBug stores none.
    pub async fn connect(cfg: &ConnectionConfig) -> anyhow::Result<Self> {
        let endpoint = cfg.uri.trim();
        let crate::aws::Aws { conf, region, has_creds } = crate::aws::load(&cfg.user, &cfg.database, endpoint).await?;
        let mut b = aws_sdk_dynamodb::config::Builder::from(&conf);
        if !has_creds {
            if endpoint.is_empty() {
                anyhow::bail!(crate::aws::NO_CREDENTIALS);
            }
            // DynamoDB Local accepts any keys but still wants signed requests
            b = b.credentials_provider(Credentials::new("local", "local", None, None, "databug-local"));
        }
        let client = Client::from_conf(b.build());
        // check the credentials and region now, not on the first query
        client.list_tables().limit(1).send().await.map_err(err)?;
        Ok(DynConn { client, region, keys: HashMap::new() })
    }

    async fn describe(&self, name: String) -> anyhow::Result<(TableDescription, Vec<Item>)> {
        let d = self.client.describe_table().table_name(&name).send().await.map_err(err)?;
        let t = d.table.ok_or_else(|| anyhow::anyhow!("DynamoDB returned no description for {name}"))?;
        // a sample is only for attribute names: no access to it is fine
        let sample = self.client.scan().table_name(&name).limit(SAMPLE_ITEMS).send().await.map(|s| s.items.unwrap_or_default()).unwrap_or_default();
        Ok((t, sample))
    }

    /// The table a statement reads or writes: `"t"` or `"t"."index"`.
    fn target_table(&self, stmt: &str) -> Option<String> {
        let r = databug_sql::table_refs(stmt, Dialect::PartiQl).into_iter().next()?;
        match r.schema {
            Some(s) if self.keys.contains_key(&s) => Some(s),
            _ => Some(r.name),
        }
    }
}

/// PartiQL has no `LIMIT`; DataBug accepts a trailing `LIMIT n` (what it
/// writes for "open table") and stops after `n` items instead.
pub(crate) fn split_limit(sql: &str) -> (String, Option<usize>) {
    let s = sql.trim().trim_end_matches(';');
    let toks: Vec<_> = databug_sql::tokenize(s, Dialect::PartiQl).into_iter().filter(|t| !t.is_trivia()).collect();
    let n = toks.len();
    if n >= 3 && toks[n - 2].text(s).eq_ignore_ascii_case("LIMIT") {
        if let Ok(v) = toks[n - 1].text(s).parse::<usize>() {
            return (s[..toks[n - 2].start].trim_end().to_string(), Some(v));
        }
    }
    (s.to_string(), None)
}

fn type_name(v: &AttributeValue) -> &'static str {
    match v {
        AttributeValue::S(_) => "string",
        AttributeValue::N(_) => "number",
        AttributeValue::B(_) => "binary",
        AttributeValue::Bool(_) => "bool",
        AttributeValue::Null(_) => "null",
        AttributeValue::M(_) => "map",
        AttributeValue::L(_) => "list",
        AttributeValue::Ss(_) => "string set",
        AttributeValue::Ns(_) => "number set",
        AttributeValue::Bs(_) => "binary set",
        _ => "unknown",
    }
}

fn json(v: &AttributeValue) -> serde_json::Value {
    use serde_json::Value;
    let b64 = |b: &[u8]| Value::String(base64::engine::general_purpose::STANDARD.encode(b));
    let num = |n: &str| n.parse::<serde_json::Number>().map(Value::Number).unwrap_or_else(|_| Value::String(n.to_string()));
    match v {
        AttributeValue::S(s) => Value::String(s.clone()),
        AttributeValue::N(n) => num(n),
        AttributeValue::B(b) => b64(b.as_ref()),
        AttributeValue::Bool(b) => Value::Bool(*b),
        AttributeValue::M(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), json(v))).collect()),
        AttributeValue::L(l) => Value::Array(l.iter().map(json).collect()),
        AttributeValue::Ss(s) => Value::Array(s.iter().cloned().map(Value::String).collect()),
        AttributeValue::Ns(s) => Value::Array(s.iter().map(|n| num(n)).collect()),
        AttributeValue::Bs(s) => Value::Array(s.iter().map(|b| b64(b.as_ref())).collect()),
        _ => Value::Null,
    }
}

/// A cell: scalars as text, documents and sets as JSON, NULL as no value.
fn cell_text(v: &AttributeValue) -> Option<String> {
    match v {
        AttributeValue::S(s) => Some(s.clone()),
        AttributeValue::N(n) => Some(n.clone()),
        AttributeValue::Bool(b) => Some(b.to_string()),
        AttributeValue::Null(_) => None,
        AttributeValue::B(b) => Some(base64::engine::general_purpose::STANDARD.encode(b.as_ref())),
        other => Some(json(other).to_string()),
    }
}

fn scalar_type(t: &aws_sdk_dynamodb::types::ScalarAttributeType) -> &'static str {
    match t.as_str() {
        "S" => "string",
        "N" => "number",
        "B" => "binary",
        _ => "unknown",
    }
}

/// Partition key, then sort key (if any).
fn key_names(ks: &[aws_sdk_dynamodb::types::KeySchemaElement]) -> Vec<String> {
    let mut v: Vec<_> = ks.iter().collect();
    v.sort_by_key(|k| k.key_type != KeyType::Hash);
    v.into_iter().map(|k| k.attribute_name.clone()).collect()
}

fn projection(p: Option<&Projection>) -> String {
    match p {
        Some(p) if p.projection_type == Some(ProjectionType::Include) => format!("projection INCLUDE ({})", p.non_key_attributes().join(", ")),
        Some(p) => format!("projection {}", p.projection_type.as_ref().map(|t| t.as_str()).unwrap_or("ALL")),
        None => "projection ALL".into(),
    }
}

/// The catalog entry of one table: key attributes first, then other index
/// keys, then attributes seen in the sample; the table key and every GSI and
/// LSI as indexes.
pub(crate) fn table_info(t: &TableDescription, sample: &[Item]) -> TableInfo {
    let name = t.table_name.clone().unwrap_or_default();
    let mut info = TableInfo::new(name, ObjectKind::Table);
    let defs: HashMap<&str, &'static str> = t.attribute_definitions().iter().map(|d| (d.attribute_name.as_str(), scalar_type(&d.attribute_type))).collect();
    let key = key_names(t.key_schema());
    let add = |info: &mut TableInfo, col: &str, ty: &str, pk: bool| {
        if info.column(col).is_none() {
            info.columns.push(ColumnInfo { name: col.to_string(), data_type: ty.to_string(), nullable: !pk, primary_key: pk, default: None });
        }
    };
    for k in &key {
        add(&mut info, k, defs.get(k.as_str()).copied().unwrap_or("string"), true);
    }
    for d in t.attribute_definitions() {
        add(&mut info, &d.attribute_name, scalar_type(&d.attribute_type), false);
    }
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for item in sample {
        for (k, v) in item {
            seen.insert((k.as_str(), type_name(v)));
        }
    }
    for (k, ty) in seen {
        add(&mut info, k, ty, false);
    }
    let detail = |cols: &[String]| match cols {
        [pk] => format!("partition key {pk}"),
        [pk, sk] => format!("partition key {pk}, sort key {sk}"),
        _ => String::new(),
    };
    info.indexes.push(IndexInfo { detail: format!("table key · {}", detail(&key)), name: "PRIMARY".into(), columns: key, unique: true, primary: true });
    for g in t.global_secondary_indexes() {
        let cols = key_names(g.key_schema());
        info.indexes.push(IndexInfo { detail: format!("GSI · {} · {}", detail(&cols), projection(g.projection())), name: g.index_name.clone().unwrap_or_default(), columns: cols, unique: false, primary: false });
    }
    for l in t.local_secondary_indexes() {
        let cols = key_names(l.key_schema());
        info.indexes.push(IndexInfo { detail: format!("LSI · {} · {}", detail(&cols), projection(l.projection())), name: l.index_name.clone().unwrap_or_default(), columns: cols, unique: false, primary: false });
    }
    info
}

#[async_trait]
impl DbConnection for DynConn {
    fn capabilities(&self) -> Capabilities {
        Capabilities { schemas: false, transactions: false, explain: false, explain_analyze: false, server_cancel: false, sql: true }
    }

    fn canceller(&self) -> Option<Canceller> {
        None
    }

    async fn execute(&mut self, stmt: &str, opts: &ExecOptions, sink: &Sink) -> anyhow::Result<()> {
        let (sql, limit) = split_limit(stmt);
        let cap = limit.unwrap_or(usize::MAX).min(opts.row_limit);
        let read = sql.trim_start().get(..6).is_some_and(|w| w.eq_ignore_ascii_case("SELECT"));
        let mut items: Vec<Item> = Vec::new();
        let mut token: Option<String> = None;
        let mut units = 0.0;
        let mut truncated = false;
        loop {
            let mut req = self.client.execute_statement().statement(&sql).return_consumed_capacity(ReturnConsumedCapacity::Total).set_next_token(token.take());
            if read {
                // Limit caps the items DynamoDB reads per page (and bills), not
                // just those it returns, so a preview reads about what it shows
                req = req.limit((cap - items.len()).saturating_add(1).min(1000) as i32);
            }
            let out = req.send().await.map_err(err)?;
            units += out.consumed_capacity.as_ref().and_then(|c| c.capacity_units).unwrap_or(0.0);
            items.extend(out.items.unwrap_or_default());
            if items.len() > cap {
                items.truncate(cap);
                truncated = true;
                break;
            }
            match out.next_token {
                Some(t) if read => token = Some(t),
                _ => break,
            }
        }
        if units > 0.0 {
            sink(QueryEvent::Message(format!("Consumed {units:.1} capacity units")));
        }
        if !read {
            sink(QueryEvent::Affected(1));
            return Ok(());
        }
        // shortcut: columns are only known once every item is in, so rows are
        // sent after the last page instead of streaming; fine up to the row limit
        let keys = self.target_table(&sql).and_then(|t| self.keys.get(&t).cloned()).unwrap_or_default();
        let mut cols: Vec<String> = keys.into_iter().filter(|k| items.iter().any(|i| i.contains_key(k))).collect();
        let mut rest = BTreeSet::new();
        for i in &items {
            rest.extend(i.keys().filter(|k| !cols.contains(k)).cloned());
        }
        cols.extend(rest);
        let metas = cols.iter().map(|c| ColumnMeta::new(c.clone(), items.iter().find_map(|i| i.get(c)).map(type_name).unwrap_or(""))).collect();
        let mut b = Batcher::new(sink, metas, usize::MAX);
        for i in &items {
            for c in &cols {
                b.cells().push(i.get(c).and_then(cell_text).as_deref());
            }
            b.row_done();
        }
        drop(b);
        if truncated {
            sink(QueryEvent::Truncated);
        }
        Ok(())
    }

    async fn introspect(&mut self) -> anyhow::Result<Catalog> {
        let names: Vec<String> = self.client.list_tables().into_paginator().items().send().collect::<Vec<_>>().await.into_iter().collect::<Result<_, _>>().map_err(err)?;
        let this = &*self;
        let described: Vec<_> = futures_util::stream::iter(names).map(|n| this.describe(n)).buffer_unordered(8).collect().await;
        let mut tables = Vec::new();
        for d in described {
            let (t, sample) = d?;
            tables.push(table_info(&t, &sample));
        }
        tables.sort_by_cached_key(|t| t.name.to_lowercase());
        self.keys = tables.iter().map(|t| (t.name.clone(), t.primary_index().map(|i| i.columns.clone()).unwrap_or_default())).collect();
        Ok(Catalog { schemas: vec![SchemaInfo { name: self.region.clone(), tables, ..Default::default() }], default_schema: self.region.clone(), introspected_at: now_secs(), vocabulary: None })
    }

    async fn explain(&mut self, _stmt: &str, _analyze: bool) -> anyhow::Result<Plan> {
        anyhow::bail!("DynamoDB has no EXPLAIN. A SELECT is a cheap key lookup when its WHERE has = or IN on the partition key of the table or index it names; otherwise it scans every item")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::types::{AttributeDefinition, GlobalSecondaryIndexDescription, KeySchemaElement, ScalarAttributeType};

    #[test]
    fn limit_is_taken_off() {
        assert_eq!(split_limit("SELECT * FROM \"Orders\" LIMIT 100;"), ("SELECT * FROM \"Orders\"".into(), Some(100)));
        assert_eq!(split_limit("SELECT * FROM \"Orders\" WHERE note = 'LIMIT 5'"), ("SELECT * FROM \"Orders\" WHERE note = 'LIMIT 5'".into(), None));
    }

    #[test]
    fn table_lists_keys_and_indexes() {
        let ks = |n: &str, t: KeyType| KeySchemaElement::builder().attribute_name(n).key_type(t).build().unwrap();
        let ad = |n: &str| AttributeDefinition::builder().attribute_name(n).attribute_type(ScalarAttributeType::S).build().unwrap();
        let t = TableDescription::builder()
            .table_name("Orders")
            .key_schema(ks("orderId", KeyType::Range))
            .key_schema(ks("customerId", KeyType::Hash))
            .attribute_definitions(ad("customerId"))
            .attribute_definitions(ad("orderId"))
            .attribute_definitions(ad("status"))
            .global_secondary_indexes(
                GlobalSecondaryIndexDescription::builder()
                    .index_name("byStatus")
                    .key_schema(ks("status", KeyType::Hash))
                    .projection(Projection::builder().projection_type(ProjectionType::KeysOnly).build())
                    .build(),
            )
            .build();
        let sample = vec![HashMap::from([("total".to_string(), AttributeValue::N("9.5".into()))])];
        let info = table_info(&t, &sample);
        let cols: Vec<_> = info.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str(), c.primary_key)).collect();
        assert_eq!(cols, [("customerId", "string", true), ("orderId", "string", true), ("status", "string", false), ("total", "number", false)]);
        assert_eq!(info.indexes[0].columns, ["customerId", "orderId"]);
        assert_eq!(info.indexes[1].name, "byStatus");
        assert_eq!(info.indexes[1].detail, "GSI · partition key status · projection KEYS_ONLY");
    }

    #[test]
    fn cells_render_documents_as_json() {
        let m = AttributeValue::M(HashMap::from([("n".to_string(), AttributeValue::N("2".into()))]));
        assert_eq!(cell_text(&m).as_deref(), Some("{\"n\":2}"));
        assert_eq!(cell_text(&AttributeValue::Null(true)), None);
    }
}
