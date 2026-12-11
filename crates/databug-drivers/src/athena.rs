//! Amazon Athena through the AWS SDK. A statement is started, polled until it
//! finishes, and its results paged in. Schemas are the data catalog's
//! databases; tables carry their partition keys (as an index named
//! `partitions`) so the inspections can warn about full scans, which Athena
//! bills by the byte.

use crate::{collect, now_secs, Batcher, Canceller, DbConnection, ExecOptions, Sink};
use async_trait::async_trait;
use aws_sdk_athena::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_athena::types::{QueryExecutionContext, QueryExecutionState, ResultConfiguration, StatementType};
use aws_sdk_athena::Client;
use databug_core::{Capabilities, Catalog, ColumnInfo, ColumnMeta, ConnectionConfig, IndexInfo, ObjectKind, Plan, QueryEvent, SchemaInfo, TableInfo};
use futures_util::StreamExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CATALOG: &str = "AwsDataCatalog";

pub struct AthenaConn {
    client: Client,
    workgroup: String,
    /// S3 folder for results; empty when the workgroup sets one.
    output: String,
    /// The database unqualified names resolve in (`USE` changes it).
    database: String,
    /// The running query, for Cancel.
    running: Arc<Mutex<Option<String>>>,
    rt: tokio::runtime::Handle,
}

fn err<E: ProvideErrorMetadata + std::error::Error + 'static, R: std::fmt::Debug>(e: SdkError<E, R>) -> anyhow::Error {
    match (e.code(), e.message()) {
        (Some(code), Some(msg)) => anyhow::anyhow!("{code}: {msg}"),
        _ => anyhow::anyhow!("{}", DisplayErrorContext(e)),
    }
}

/// `USE db` / `USE "db"`: Athena's API takes the database with each query.
fn use_database(stmt: &str) -> Option<String> {
    let s = stmt.trim().trim_end_matches(';').trim();
    let rest = s.get(..4).filter(|w| w.eq_ignore_ascii_case("USE "))?;
    let _ = rest;
    let name = s[4..].trim();
    let name = name.strip_prefix('"').and_then(|n| n.strip_suffix('"')).map(|n| n.replace("\"\"", "\"")).unwrap_or_else(|| name.to_string());
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
}

pub(crate) fn human_bytes(b: i64) -> String {
    let b = b as f64;
    match b {
        b if b >= 1e12 => format!("{:.2} TB", b / 1e12),
        b if b >= 1e9 => format!("{:.2} GB", b / 1e9),
        b if b >= 1e6 => format!("{:.1} MB", b / 1e6),
        b if b >= 1e3 => format!("{:.1} KB", b / 1e3),
        b => format!("{b} bytes"),
    }
}

impl AthenaConn {
    /// `cfg.region`, `cfg.user` (AWS profile), `cfg.workgroup`, `cfg.uri`
    /// (S3 output location) and `cfg.database` (default database).
    pub async fn connect(cfg: &ConnectionConfig) -> anyhow::Result<Self> {
        let aws = crate::aws::load(&cfg.user, &cfg.region, "").await?;
        if !aws.has_creds {
            anyhow::bail!(crate::aws::NO_CREDENTIALS);
        }
        let client = Client::new(&aws.conf);
        let workgroup = if cfg.workgroup.trim().is_empty() { "primary".to_string() } else { cfg.workgroup.trim().to_string() };
        // checks the credentials and the workgroup, and whether it has a result location
        let wg = client.get_work_group().work_group(&workgroup).send().await.map_err(err)?;
        let has_location = wg.work_group.as_ref().and_then(|w| w.configuration.as_ref()).and_then(|c| c.result_configuration.as_ref()).and_then(|r| r.output_location.as_ref()).is_some_and(|l| !l.is_empty());
        let managed = wg.work_group.as_ref().and_then(|w| w.configuration.as_ref()).and_then(|c| c.managed_query_results_configuration.as_ref()).is_some_and(|m| m.enabled);
        let output = cfg.uri.trim().to_string();
        if output.is_empty() && !has_location && !managed {
            anyhow::bail!("Workgroup {workgroup} has no query result location: enter an S3 output location such as s3://my-bucket/athena-results/");
        }
        Ok(AthenaConn { client, workgroup, output, database: cfg.effective_database(), running: Arc::default(), rt: tokio::runtime::Handle::current() })
    }

    /// Start a statement and wait for it; returns its id and statement type.
    async fn run(&mut self, sql: &str, sink: &Sink) -> anyhow::Result<(String, Option<StatementType>)> {
        let mut req = self
            .client
            .start_query_execution()
            .query_string(sql)
            .work_group(&self.workgroup)
            .query_execution_context(QueryExecutionContext::builder().catalog(CATALOG).database(&self.database).build());
        if !self.output.is_empty() {
            req = req.result_configuration(ResultConfiguration::builder().output_location(&self.output).build());
        }
        let id = req.send().await.map_err(err)?.query_execution_id.ok_or_else(|| anyhow::anyhow!("Athena returned no query id"))?;
        *self.running.lock().unwrap() = Some(id.clone());
        let mut wait = Duration::from_millis(150);
        let done = loop {
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(1));
            let Some(q) = self.client.get_query_execution().query_execution_id(&id).send().await.map_err(err)?.query_execution else { continue };
            match q.status.as_ref().and_then(|s| s.state.clone()) {
                Some(QueryExecutionState::Queued | QueryExecutionState::Running) | None => continue,
                _ => break q,
            }
        };
        *self.running.lock().unwrap() = None;
        let (state, reason) = done.status.as_ref().map(|s| (s.state.clone(), s.state_change_reason.clone())).unwrap_or_default();
        if let Some(st) = done.statistics.as_ref() {
            let scanned = st.data_scanned_in_bytes.unwrap_or(0);
            let secs = st.engine_execution_time_in_millis.unwrap_or(0) as f64 / 1000.0;
            sink(QueryEvent::Message(format!("Scanned {} in {secs:.1} s (Athena bills by data scanned)", human_bytes(scanned))));
        }
        match state {
            Some(QueryExecutionState::Succeeded) => Ok((id, done.statement_type)),
            Some(QueryExecutionState::Cancelled) => anyhow::bail!("Query cancelled"),
            _ => anyhow::bail!("{}", reason.unwrap_or_else(|| "Query failed".into())),
        }
    }
}

#[async_trait]
impl DbConnection for AthenaConn {
    fn capabilities(&self) -> Capabilities {
        Capabilities { schemas: true, transactions: false, explain: true, explain_analyze: true, server_cancel: true, sql: true }
    }

    fn canceller(&self) -> Option<Canceller> {
        let (client, running, rt) = (self.client.clone(), self.running.clone(), self.rt.clone());
        Some(Arc::new(move || {
            if let Some(id) = running.lock().unwrap().clone() {
                let c = client.clone();
                rt.spawn(async move {
                    let _ = c.stop_query_execution().query_execution_id(id).send().await;
                });
            }
        }))
    }

    async fn execute(&mut self, stmt: &str, opts: &ExecOptions, sink: &Sink) -> anyhow::Result<()> {
        if let Some(db) = use_database(stmt) {
            self.database = db;
            sink(QueryEvent::Message(format!("Database is now {}", self.database)));
            return Ok(());
        }
        let sql = stmt.trim().trim_end_matches(';');
        let (id, kind) = self.run(sql, sink).await?;
        let mut token: Option<String> = None;
        let mut batcher: Option<Batcher<'_>> = None;
        let mut names: Vec<String> = Vec::new();
        let mut first_page = true;
        'pages: loop {
            let page = self.client.get_query_results().query_execution_id(&id).max_results(1000).set_next_token(token.take()).send().await.map_err(err)?;
            let Some(rs) = page.result_set else { break };
            if batcher.is_none() {
                let cols = rs.result_set_metadata.as_ref().map(|m| m.column_info().to_vec()).unwrap_or_default();
                if cols.is_empty() {
                    sink(QueryEvent::Affected(0));
                    return Ok(());
                }
                names = cols.iter().map(|c| c.name.clone()).collect();
                batcher = Some(Batcher::new(sink, cols.iter().map(|c| ColumnMeta::new(c.name.clone(), c.r#type.clone())).collect(), opts.row_limit));
            }
            let b = batcher.as_mut().unwrap();
            for (i, row) in rs.rows().iter().enumerate() {
                let cells: Vec<Option<&str>> = row.data().iter().map(|d| d.var_char_value.as_deref()).collect();
                // a SELECT's first row repeats the column names
                if first_page && i == 0 && kind == Some(StatementType::Dml) && cells.iter().map(|c| c.unwrap_or("")).eq(names.iter().map(String::as_str)) {
                    continue;
                }
                for c in 0..names.len() {
                    b.cells().push(cells.get(c).copied().flatten());
                }
                if !b.row_done() {
                    break 'pages;
                }
            }
            first_page = false;
            match page.next_token {
                Some(t) => token = Some(t),
                None => break,
            }
        }
        Ok(())
    }

    async fn introspect(&mut self) -> anyhow::Result<Catalog> {
        let mut dbs = Vec::new();
        let mut pages = self.client.list_databases().catalog_name(CATALOG).into_paginator().send();
        while let Some(p) = pages.next().await {
            dbs.extend(p.map_err(err)?.database_list().iter().map(|d| d.name.clone()));
        }
        let client = self.client.clone();
        let loaded: Vec<anyhow::Result<SchemaInfo>> = futures_util::stream::iter(dbs)
            .map(|db| {
                let client = client.clone();
                async move {
                    let mut tables = Vec::new();
                    let mut pages = client.list_table_metadata().catalog_name(CATALOG).database_name(&db).into_paginator().send();
                    while let Some(p) = pages.next().await {
                        tables.extend(p.map_err(err)?.table_metadata_list().iter().map(table_info));
                    }
                    Ok(SchemaInfo { name: db, tables, ..Default::default() })
                }
            })
            .buffer_unordered(6)
            .collect()
            .await;
        let mut schemas = loaded.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
        let default = self.database.clone();
        schemas.sort_by(|a, b| (a.name != default).cmp(&(b.name != default)).then(a.name.cmp(&b.name)));
        for s in &mut schemas {
            s.tables.sort_by_cached_key(|t| t.name.to_lowercase());
        }
        Ok(Catalog { schemas, default_schema: default, introspected_at: now_secs(), vocabulary: None })
    }

    async fn object_source(&mut self, schema: &str, obj: &crate::SourceRef) -> anyhow::Result<String> {
        if obj.kind != ObjectKind::View {
            anyhow::bail!("Athena shows the source of views only");
        }
        let q = |s: &str| databug_core::Dialect::Athena.quote_ident(s);
        let rows = collect(self, &format!("SHOW CREATE VIEW {}.{}", q(schema), q(&obj.name))).await?;
        Ok(rows.into_iter().filter_map(|r| r.into_iter().next().flatten()).collect::<Vec<_>>().join("\n"))
    }

    async fn explain(&mut self, stmt: &str, analyze: bool) -> anyhow::Result<Plan> {
        let sql = format!("EXPLAIN {}{}", if analyze { "ANALYZE " } else { "" }, stmt.trim().trim_end_matches(';'));
        let rows = collect(self, &sql).await?;
        Ok(Plan { root: None, raw: rows.into_iter().filter_map(|r| r.into_iter().next().flatten()).collect::<Vec<_>>().join("\n"), format: "text" })
    }
}

/// Columns, then partition keys (also listed as the `partitions` index).
pub(crate) fn table_info(t: &aws_sdk_athena::types::TableMetadata) -> TableInfo {
    let kind = if t.table_type.as_deref() == Some("VIRTUAL_VIEW") { ObjectKind::View } else { ObjectKind::Table };
    let mut info = TableInfo::new(t.name.clone(), kind);
    let col = |c: &aws_sdk_athena::types::Column| ColumnInfo { name: c.name.clone(), data_type: c.r#type.clone().unwrap_or_default(), nullable: true, primary_key: false, default: None };
    info.columns.extend(t.columns().iter().map(col));
    info.columns.extend(t.partition_keys().iter().map(col));
    if !t.partition_keys().is_empty() {
        info.indexes.push(IndexInfo { name: "partitions".into(), columns: t.partition_keys().iter().map(|c| c.name.clone()).collect(), unique: false, primary: false, detail: "partition keys: filter on them to scan less".into() });
    }
    info
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_athena::types::{Column, TableMetadata};

    #[test]
    fn use_switches_database() {
        assert_eq!(use_database("USE sales;").as_deref(), Some("sales"));
        assert_eq!(use_database("use \"My DB\"").as_deref(), None);
        assert_eq!(use_database("use \"web_logs\"").as_deref(), Some("web_logs"));
        assert_eq!(use_database("USER_TABLES"), None);
        assert_eq!(use_database("SELECT 1"), None);
    }

    #[test]
    fn partition_keys_become_an_index() {
        let c = |n: &str, t: &str| Column::builder().name(n).r#type(t).build().unwrap();
        let t = TableMetadata::builder().name("events").table_type("EXTERNAL_TABLE").columns(c("user_id", "string")).partition_keys(c("dt", "string")).build().unwrap();
        let info = table_info(&t);
        assert_eq!(info.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["user_id", "dt"]);
        assert_eq!(info.indexes[0].columns, ["dt"]);
        assert_eq!(human_bytes(1_500_000_000), "1.50 GB");
    }
}
