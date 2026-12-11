//! Database drivers behind one async trait. Each engine is a cargo feature,
//! so builds can leave out drivers they don't need.

use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use databug_core::{Capabilities, Catalog, ColumnInfo, ColumnMeta, ConnectionConfig, DbKind, DbObject, ForeignKey, IndexInfo, ObjectKind, Plan, QueryEvent, ResultSet, SchemaInfo, TableInfo};

pub mod plan;

#[cfg(feature = "mongodb")]
mod mongo;
#[cfg(feature = "mssql")]
mod mssql;
#[cfg(feature = "mssql")]
mod mssql_info;
#[cfg(feature = "mysql")]
mod mysql;
#[cfg(feature = "postgres")]
mod pg;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "postgres")]
mod pgwire;
#[cfg(feature = "duckdb")]
mod duck;
#[cfg(feature = "duckdb")]
mod duck_lib;
#[cfg(feature = "cassandra")]
mod cassandra;
#[cfg(feature = "couchdb")]
mod couch;
#[cfg(feature = "couchdb")]
mod couch_update;
#[cfg(feature = "influxdb")]
mod influx;
#[cfg(feature = "clickhouse")]
mod clickhouse;
#[cfg(feature = "redis")]
mod redis_conn;
#[cfg(feature = "dynamodb")]
mod dynamo;
#[cfg(feature = "athena")]
mod athena;
#[cfg(any(feature = "dynamodb", feature = "athena"))]
mod aws;
#[cfg(feature = "aws")]
pub use aws::{arn_region, discover, list_secrets, Found, SecretEntry, REGIONS};
#[cfg(feature = "ssh")]
mod ssh;
#[cfg(feature = "ssh")]
pub use ssh::set_known_hosts_file;
#[cfg(feature = "oracle")]
mod oracle;
#[cfg(any(feature = "db2", feature = "spark"))]
mod odbc;
#[cfg(any(feature = "couchdb", feature = "influxdb", feature = "duckdb", feature = "clickhouse"))]
mod http;
#[cfg(feature = "tls")]
mod tls;
#[cfg(any(feature = "postgres", feature = "duckdb", feature = "oracle", feature = "db2", feature = "spark"))]
mod infoschema;

/// Receives streamed events from a running statement.
pub type Sink = Arc<dyn Fn(QueryEvent) + Send + Sync>;

/// Asks the server to cancel the statement currently running on a connection.
pub type Canceller = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct ExecOptions {
    /// Stop fetching after this many rows per result set.
    pub row_limit: usize,
}

impl Default for ExecOptions {
    fn default() -> Self {
        ExecOptions { row_limit: 10_000 }
    }
}

#[async_trait]
pub trait DbConnection: Send {
    fn capabilities(&self) -> Capabilities;

    /// A handle that cancels server-side, if the engine supports it. When this
    /// is `None`, the caller aborts the request and reconnects instead.
    fn canceller(&self) -> Option<Canceller>;

    /// Whether the server side of the connection is known to be gone.
    /// Engines that can't tell return false; the session also checks error
    /// messages for lost connections.
    fn is_closed(&self) -> bool {
        false
    }

    /// Run one statement (or one batch), streaming results into `sink`.
    async fn execute(&mut self, stmt: &str, opts: &ExecOptions, sink: &Sink) -> anyhow::Result<()>;

    async fn introspect(&mut self) -> anyhow::Result<Catalog>;

    /// Databases on the same server, and the one this connection uses.
    /// Engines without separate databases return an empty list.
    async fn list_databases(&mut self) -> anyhow::Result<(Vec<String>, String)> {
        Ok((Vec::new(), String::new()))
    }

    async fn explain(&mut self, stmt: &str, analyze: bool) -> anyhow::Result<Plan>;

    /// Editable DDL for a view, routine, trigger, sequence or other object:
    /// `CREATE OR REPLACE …` (or the engine's equivalent), ready to run.
    async fn object_source(&mut self, schema: &str, obj: &SourceRef) -> anyhow::Result<String> {
        let _ = schema;
        anyhow::bail!("Viewing the source of a {} isn't supported for this database", obj.kind.label())
    }

    /// The bytes of a document's attachment (CouchDB): `collection` is the
    /// database, `doc_id` the document and `name` the attachment.
    async fn attachment(&mut self, collection: &str, doc_id: &str, name: &str) -> anyhow::Result<Vec<u8>> {
        let _ = (collection, doc_id, name);
        anyhow::bail!("This database doesn't store attachments")
    }
}

/// Largest attachment DataBug downloads, so a huge file can't exhaust memory.
pub const MAX_ATTACHMENT_BYTES: u64 = 200 * 1024 * 1024;

/// The HTTP address of a CouchDB attachment (without credentials), for
/// copying or opening elsewhere. `None` for other engines.
pub fn attachment_url(cfg: &databug_core::ConnectionConfig, collection: &str, doc_id: &str, name: &str) -> Option<String> {
    #[cfg(feature = "couchdb")]
    if cfg.kind == databug_core::DbKind::CouchDb {
        return Some(couch::attachment_url(cfg, collection, doc_id, name));
    }
    let _ = (cfg, collection, doc_id, name);
    None
}

/// Identifies an object whose definition should be fetched.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceRef {
    pub name: String,
    pub kind: ObjectKind,
    pub ident: String,
    pub table: Option<String>,
    /// Argument list for overloaded routines (matches `DbObject::detail`).
    pub detail: String,
}

impl SourceRef {
    pub fn from_object(o: &DbObject) -> Self {
        SourceRef { name: o.name.clone(), kind: o.kind, ident: o.ident.clone(), table: o.table.clone(), detail: o.detail.clone() }
    }

    pub fn relation(name: &str, kind: ObjectKind) -> Self {
        SourceRef { name: name.to_string(), kind, ident: String::new(), table: None, detail: String::new() }
    }
}

/// Extra structure gathered during introspection, attached by `build_catalog`.
#[derive(Default)]
pub(crate) struct Extras {
    pub indexes: Vec<(String, String, IndexInfo)>,
    pub foreign_keys: Vec<(String, String, ForeignKey)>,
    pub objects: Vec<(String, DbObject)>,
}

pub(crate) fn split_list(v: Option<&String>) -> Vec<String> {
    v.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

pub(crate) fn cell(row: &[Option<String>], i: usize) -> String {
    row.get(i).cloned().flatten().unwrap_or_default()
}

/// Whether Windows authentication for SQL Server works in this build: on
/// Windows always (SSPI); on macOS/Linux only with the `kerberos` feature.
pub fn windows_auth_available() -> bool {
    #[cfg(feature = "mssql")]
    {
        mssql::integrated_auth_available()
    }
    #[cfg(not(feature = "mssql"))]
    {
        false
    }
}

#[cfg(feature = "mssql")]
pub use mssql::kerberos_principal;

/// Progress of an on-demand engine download (DuckDB's library).
#[derive(Debug, Clone, Default)]
pub struct InstallState {
    pub running: bool,
    pub downloaded: u64,
    pub total: u64,
    pub error: Option<String>,
}

/// What the connection dialog shows for an engine that's downloaded on demand.
#[derive(Debug, Clone)]
pub struct Download {
    pub version: &'static str,
    /// Size of the download in bytes.
    pub size: u64,
    pub url: String,
    pub installed: bool,
    pub state: InstallState,
}

/// Where downloaded engine libraries are kept; the app passes its data folder at startup.
pub fn set_runtime_dir(dir: std::path::PathBuf) {
    #[cfg(feature = "duckdb")]
    duck_lib::set_runtime_dir(dir);
    #[cfg(not(feature = "duckdb"))]
    let _ = dir;
}

/// The DuckDB download for this platform, or `None` when this build has no
/// DuckDB driver or DuckDB publishes no library for this platform.
pub fn duckdb_download() -> Option<Download> {
    #[cfg(feature = "duckdb")]
    {
        let a = duck_lib::asset()?;
        Some(Download { version: duck_lib::DUCKDB_VERSION, size: a.size, url: duck_lib::download_url(&a), installed: duck_lib::installed(), state: duck_lib::install_state() })
    }
    #[cfg(not(feature = "duckdb"))]
    None
}

/// Download DuckDB's library in the background; `notify` runs on progress.
pub fn start_duckdb_download(rt: &tokio::runtime::Handle, notify: Arc<dyn Fn() + Send + Sync>) {
    #[cfg(feature = "duckdb")]
    duck_lib::start_install(rt, notify);
    #[cfg(not(feature = "duckdb"))]
    let _ = (rt, notify);
}

/// Drivers compiled into this build.
pub fn available() -> Vec<DbKind> {
    [
        (cfg!(feature = "postgres"), DbKind::Postgres),
        (cfg!(feature = "mysql"), DbKind::MySql),
        (cfg!(feature = "mssql"), DbKind::MsSql),
        (cfg!(feature = "sqlite"), DbKind::Sqlite),
        (cfg!(feature = "mongodb"), DbKind::MongoDb),
        (cfg!(feature = "oracle"), DbKind::Oracle),
        (cfg!(feature = "db2"), DbKind::Db2),
        (cfg!(feature = "duckdb"), DbKind::DuckDb),
        (cfg!(feature = "clickhouse"), DbKind::ClickHouse),
        (cfg!(feature = "cassandra"), DbKind::Cassandra),
        (cfg!(feature = "couchdb"), DbKind::CouchDb),
        (cfg!(feature = "cockroachdb"), DbKind::CockroachDb),
        (cfg!(feature = "timescaledb"), DbKind::TimescaleDb),
        (cfg!(feature = "questdb"), DbKind::QuestDb),
        (cfg!(feature = "influxdb"), DbKind::InfluxDb),
        (cfg!(feature = "spark"), DbKind::Spark),
        (cfg!(feature = "h2"), DbKind::H2),
        (cfg!(feature = "redis"), DbKind::Redis),
        (cfg!(feature = "dynamodb"), DbKind::DynamoDb),
        (cfg!(feature = "athena"), DbKind::Athena),
    ]
    .into_iter()
    .filter_map(|(compiled, kind)| compiled.then_some(kind))
    .collect()
}

/// Open a connection, through its SSH tunnel when it has one: `ssh_secret`
/// is the SSH password or key passphrase. Must be called inside a Tokio
/// runtime.
pub async fn connect_with(cfg: &ConnectionConfig, password: Option<&str>, ssh_secret: Option<&str>) -> anyhow::Result<Box<dyn DbConnection>> {
    let (resolved, secret_pw) = resolve_login(cfg).await?;
    let (cfg, password) = match &resolved {
        Some(c) => (c, secret_pw.as_deref()),
        None => (cfg, password),
    };
    #[cfg(feature = "ssh")]
    if cfg.ssh.is_some() && !cfg.kind.is_file_based() {
        if cfg.kind == DbKind::MongoDb && !cfg.uri.trim().is_empty() {
            anyhow::bail!("A MongoDB connection string can't go through an SSH tunnel: enter the host and port instead");
        }
        let tunnel = ssh::open(cfg, ssh_secret).await?;
        let mut local = cfg.clone();
        local.host = "127.0.0.1".into();
        local.port = tunnel.port;
        let inner = connect(&local, password).await?;
        return Ok(Box::new(ssh::Tunneled { inner, _tunnel: tunnel }));
    }
    #[cfg(not(feature = "ssh"))]
    if cfg.ssh.is_some() && !cfg.kind.is_file_based() {
        let _ = ssh_secret;
        anyhow::bail!("SSH tunnel support isn't included in this build");
    }
    connect(cfg, password).await
}

/// Open the connection's SSH tunnel for an external tool such as
/// `pg_restore`: it forwards to the database while the guard lives. `None`
/// when the connection has no tunnel.
pub async fn open_tunnel(cfg: &ConnectionConfig, ssh_secret: Option<&str>) -> anyhow::Result<Option<(Arc<dyn std::any::Any + Send + Sync>, u16)>> {
    if cfg.ssh.is_none() || cfg.kind.is_file_based() {
        return Ok(None);
    }
    #[cfg(feature = "ssh")]
    {
        init_crypto();
        let t = ssh::open(cfg, ssh_secret).await?;
        let port = t.port;
        Ok(Some((t, port)))
    }
    #[cfg(not(feature = "ssh"))]
    {
        let _ = ssh_secret;
        anyhow::bail!("SSH tunnel support isn't included in this build")
    }
}

/// Engines whose sign-in can come from an AWS Secrets Manager secret
/// (DynamoDB and Athena sign in with AWS credentials themselves).
pub fn uses_secret(cfg: &ConnectionConfig) -> bool {
    !cfg.password_secret.trim().is_empty() && !matches!(cfg.kind, DbKind::DynamoDb | DbKind::Athena | DbKind::Sqlite | DbKind::DuckDb)
}

/// For a connection whose sign-in is in a secret: the config with the
/// secret's user (and its host, port and database where the connection
/// leaves them empty or maps them), and the password. `None` when the
/// connection doesn't use a secret. The password is never stored.
pub async fn resolve_login(cfg: &ConnectionConfig) -> anyhow::Result<(Option<ConnectionConfig>, Option<String>)> {
    if !uses_secret(cfg) {
        return Ok((None, None));
    }
    #[cfg(feature = "aws")]
    {
        let id = cfg.password_secret.trim();
        let text = aws::read_secret(&cfg.aws_profile, &cfg.region, id).await?;
        let l = databug_core::secret::interpret(&text, &cfg.secret_map);
        let pw = l.password.ok_or_else(|| anyhow::anyhow!("Couldn't find a password in secret {id}: edit the connection and use Check secret to choose its field"))?;
        let mut c = cfg.clone();
        let mapped = |f: &str| cfg.secret_map.get(f).is_some_and(|p| !p.is_empty());
        if let Some(u) = l.user {
            c.user = u;
        }
        if let Some(h) = l.host.filter(|_| mapped("host") || cfg.host.trim().is_empty()) {
            c.host = h;
        }
        if let Some(port) = l.port.filter(|_| mapped("port") || cfg.port == 0) {
            c.port = port;
        }
        if let Some(d) = l.database.filter(|_| mapped("database") || cfg.database.trim().is_empty()) {
            c.database = d;
        }
        Ok((Some(c), Some(pw)))
    }
    #[cfg(not(feature = "aws"))]
    anyhow::bail!("AWS Secrets Manager support isn't included in this build")
}

/// The region an AWS profile is set to (empty profile: the default one).
pub async fn profile_region(profile: &str) -> Option<String> {
    #[cfg(any(feature = "dynamodb", feature = "athena"))]
    {
        aws::load(profile, "", "").await.ok().map(|a| a.region)
    }
    #[cfg(not(any(feature = "dynamodb", feature = "athena")))]
    {
        let _ = profile;
        None
    }
}

/// What a secret holds, for the connection dialog: its key paths and where
/// each field was found, with the password reduced to its length.
#[derive(Debug, Clone, Default)]
pub struct SecretCheck {
    pub paths: Vec<String>,
    pub found_at: std::collections::BTreeMap<String, String>,
    pub user: Option<String>,
    pub host: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub password_len: Option<usize>,
}

pub async fn check_secret(cfg: &ConnectionConfig) -> anyhow::Result<SecretCheck> {
    #[cfg(feature = "aws")]
    {
        let text = aws::read_secret(&cfg.aws_profile, &cfg.region, cfg.password_secret.trim()).await?;
        let l = databug_core::secret::interpret(&text, &cfg.secret_map);
        Ok(SecretCheck { paths: databug_core::secret::paths(&text), found_at: l.found_at, user: l.user, host: l.host, port: l.port, database: l.database, password_len: l.password.map(|p| p.chars().count()) })
    }
    #[cfg(not(feature = "aws"))]
    {
        let _ = cfg;
        anyhow::bail!("AWS Secrets Manager support isn't included in this build")
    }
}

/// Open a connection directly (ignoring any SSH tunnel). Must be called
/// inside a Tokio runtime.
pub async fn connect(cfg: &ConnectionConfig, password: Option<&str>) -> anyhow::Result<Box<dyn DbConnection>> {
    init_crypto();
    let pw = password.unwrap_or("");
    let fut = async {
        match cfg.kind {
            #[cfg(feature = "postgres")]
            DbKind::Postgres => Ok(Box::new(pg::PgConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "mysql")]
            DbKind::MySql => Ok(Box::new(mysql::MyConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "mssql")]
            DbKind::MsSql => Ok(Box::new(mssql::MsConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "sqlite")]
            DbKind::Sqlite => Ok(Box::new(sqlite::LiteConn::connect(cfg).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "mongodb")]
            DbKind::MongoDb => Ok(Box::new(mongo::MongoConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "cockroachdb")]
            DbKind::CockroachDb => Ok(Box::new(pg::PgConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "timescaledb")]
            DbKind::TimescaleDb => Ok(Box::new(pg::PgConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "questdb")]
            DbKind::QuestDb => Ok(Box::new(pg::PgConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "h2")]
            DbKind::H2 => Ok(Box::new(pg::PgConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "duckdb")]
            DbKind::DuckDb => Ok(Box::new(duck::DuckConn::connect(cfg).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "cassandra")]
            DbKind::Cassandra => Ok(Box::new(cassandra::CassConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "couchdb")]
            DbKind::CouchDb => Ok(Box::new(couch::CouchConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "influxdb")]
            DbKind::InfluxDb => Ok(Box::new(influx::InfluxConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "clickhouse")]
            DbKind::ClickHouse => Ok(Box::new(clickhouse::ClickHouseConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "redis")]
            DbKind::Redis => Ok(Box::new(redis_conn::RedisConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "dynamodb")]
            DbKind::DynamoDb => Ok(Box::new(dynamo::DynConn::connect(cfg).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "athena")]
            DbKind::Athena => Ok(Box::new(athena::AthenaConn::connect(cfg).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "oracle")]
            DbKind::Oracle => Ok(Box::new(oracle::OraConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "db2")]
            DbKind::Db2 => Ok(Box::new(odbc::OdbcConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[cfg(feature = "spark")]
            DbKind::Spark => Ok(Box::new(odbc::OdbcConn::connect(cfg, pw).await?) as Box<dyn DbConnection>),
            #[allow(unreachable_patterns)]
            other => anyhow::bail!("{} support isn't included in this build", other.label()),
        }
    };
    match tokio::time::timeout(Duration::from_secs(20), fut).await {
        Ok(r) => r,
        Err(_) => anyhow::bail!("Connection timed out after 20 seconds"),
    }
}

/// Several dependencies enable different rustls crypto backends; pick one
/// process-wide so none of them panic: DataBug's (aws-lc-rs, post-quantum
/// key exchange first; see tls.rs), so drivers that build their own TLS
/// config (MySQL, SQL Server, MongoDB) use it too.
fn init_crypto() {
    #[cfg(feature = "tls")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let _ = Arc::unwrap_or_clone(crate::tls::provider()).install_default();
        });
    }
}

/// Accumulates rows and flushes them to the sink in batches, so the UI sees
/// the first rows quickly without a channel message per row.
pub(crate) struct Batcher<'a> {
    sink: &'a Sink,
    width: usize,
    buf: ResultSet,
    total: usize,
    limit: usize,
    last_flush: Instant,
}

impl<'a> Batcher<'a> {
    pub fn new(sink: &'a Sink, columns: Vec<ColumnMeta>, limit: usize) -> Self {
        let width = columns.len();
        sink(QueryEvent::Columns(columns));
        Batcher { sink, width, buf: ResultSet::with_capacity(width, 64), total: 0, limit, last_flush: Instant::now() }
    }

    pub fn cells(&mut self) -> &mut ResultSet {
        &mut self.buf
    }

    /// Call after pushing one full row. Returns false when the row limit is reached.
    pub fn row_done(&mut self) -> bool {
        self.total += 1;
        if self.total > self.limit {
            // one row past the limit: drop it and report the cut
            self.buf.pop_row();
            self.flush();
            (self.sink)(QueryEvent::Truncated);
            return false;
        }
        let n = self.buf.rows();
        if n >= 2000 || (n >= 50 && self.last_flush.elapsed() > Duration::from_millis(80)) {
            self.flush();
        }
        true
    }

    pub fn flush(&mut self) {
        if !self.buf.is_empty() {
            let mut chunk = std::mem::replace(&mut self.buf, ResultSet::with_capacity(self.width, 256));
            chunk.shrink_to_fit();
            (self.sink)(QueryEvent::Rows(chunk));
        }
        self.last_flush = Instant::now();
    }
}

impl Drop for Batcher<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Run a query and collect every row (used for introspection).
pub async fn collect<C: DbConnection + ?Sized>(conn: &mut C, sql: &str) -> anyhow::Result<Vec<Vec<Option<String>>>> {
    let rows: Arc<Mutex<Vec<Vec<Option<String>>>>> = Arc::default();
    let r2 = rows.clone();
    let sink: Sink = Arc::new(move |ev| {
        if let QueryEvent::Rows(rs) = ev {
            let mut out = r2.lock().unwrap();
            for r in 0..rs.rows() {
                out.push((0..rs.width()).map(|c| rs.cell(r, c).map(str::to_string)).collect());
            }
        }
    });
    conn.execute(sql, &ExecOptions { row_limit: usize::MAX }, &sink).await?;
    drop(sink);
    let out = std::mem::take(&mut *rows.lock().unwrap());
    Ok(out)
}

pub(crate) fn truthy(v: Option<&str>) -> bool {
    matches!(v.map(|s| s.to_ascii_lowercase()).as_deref(), Some("1" | "t" | "true" | "yes" | "pri"))
}

/// Build a catalog from rows of
/// `schema, table, kind, column, type, nullable, default, is_pk`
/// where kind is `TABLE`, `VIEW` or `MATVIEW`.
pub(crate) fn build_catalog(rows: Vec<Vec<Option<String>>>, default_schema: String, extra_schemas: Vec<String>, extras: Extras) -> Catalog {
    let mut cat = Catalog { vocabulary: None, default_schema, introspected_at: now_secs(), schemas: Vec::new() };
    fn schema_idx(cat: &mut Catalog, name: &str) -> usize {
        match cat.schemas.iter().position(|s| s.name == name) {
            Some(i) => i,
            None => {
                cat.schemas.push(SchemaInfo { name: name.to_string(), ..Default::default() });
                cat.schemas.len() - 1
            }
        }
    }
    for s in extra_schemas {
        schema_idx(&mut cat, &s);
    }
    for row in rows {
        let (schema, table, kind) = (cell(&row, 0), cell(&row, 1), cell(&row, 2).to_ascii_uppercase());
        let si = schema_idx(&mut cat, &schema);
        let s = &mut cat.schemas[si];
        if s.tables.last().map(|t| t.name != table).unwrap_or(true) {
            let kind = if kind.contains("MAT") {
                ObjectKind::MaterializedView
            } else if kind.contains("VIEW") {
                ObjectKind::View
            } else {
                ObjectKind::Table
            };
            s.tables.push(TableInfo::new(table, kind));
        }
        let t = s.tables.last_mut().unwrap();
        let col = cell(&row, 3);
        if !col.is_empty() {
            t.columns.push(ColumnInfo {
                name: col,
                data_type: cell(&row, 4),
                nullable: truthy(row.get(5).and_then(|v| v.as_deref())),
                primary_key: truthy(row.get(7).and_then(|v| v.as_deref())),
                default: row.get(6).cloned().flatten(),
            });
        }
    }
    for (schema, table, idx) in extras.indexes {
        if let Some(t) = cat.schemas.iter_mut().find(|s| s.name == schema).and_then(|s| s.tables.iter_mut().find(|t| t.name == table)) {
            if !t.indexes.iter().any(|i| i.name == idx.name) {
                t.indexes.push(idx);
            }
        }
    }
    for (schema, table, fk) in extras.foreign_keys {
        if let Some(t) = cat.schemas.iter_mut().find(|s| s.name == schema).and_then(|s| s.tables.iter_mut().find(|t| t.name == table)) {
            t.foreign_keys.push(fk);
        }
    }
    for (schema, obj) in extras.objects {
        let si = schema_idx(&mut cat, &schema);
        cat.schemas[si].objects.push(obj);
    }
    let default = cat.default_schema.clone();
    cat.schemas.sort_by(|a, b| (a.name != default).cmp(&(b.name != default)).then(a.name.cmp(&b.name)));
    for s in &mut cat.schemas {
        s.tables.sort_by_cached_key(|t| t.name.to_lowercase());
        s.objects.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())).then(a.detail.cmp(&b.detail)));
        s.objects.dedup_by(|a, b| a.kind == b.kind && a.name == b.name && a.detail == b.detail && a.table == b.table);
        for t in &mut s.tables {
            t.indexes.sort_by(|a, b| b.primary.cmp(&a.primary).then(a.name.cmp(&b.name)));
        }
    }
    cat
}

/// Run a query and collect every row together with the column names.
pub(crate) async fn collect_named<C: DbConnection + ?Sized>(conn: &mut C, sql: &str) -> anyhow::Result<(Vec<String>, Vec<Vec<Option<String>>>)> {
    let cols: Arc<Mutex<Vec<String>>> = Arc::default();
    let c2 = cols.clone();
    let rows: Arc<Mutex<Vec<Vec<Option<String>>>>> = Arc::default();
    let r2 = rows.clone();
    let sink: Sink = Arc::new(move |ev| match ev {
        QueryEvent::Columns(c) => *c2.lock().unwrap() = c.into_iter().map(|c| c.name).collect(),
        QueryEvent::Rows(rs) => {
            let mut out = r2.lock().unwrap();
            for r in 0..rs.rows() {
                out.push((0..rs.width()).map(|c| rs.cell(r, c).map(str::to_string)).collect());
            }
        }
        _ => {}
    });
    conn.execute(sql, &ExecOptions { row_limit: usize::MAX }, &sink).await?;
    drop(sink);
    let c = std::mem::take(&mut *cols.lock().unwrap());
    let r = std::mem::take(&mut *rows.lock().unwrap());
    Ok((c, r))
}

/// First cell of the first row.
pub(crate) async fn scalar<C: DbConnection + ?Sized>(conn: &mut C, sql: &str) -> anyhow::Result<Option<String>> {
    Ok(collect(conn, sql).await?.into_iter().next().and_then(|r| r.into_iter().next()).flatten())
}

/// Replace the first `CREATE` keyword in a definition with `replacement`
/// (e.g. `CREATE OR ALTER`), leaving comments before it alone.
pub fn replace_create(def: &str, dialect: databug_core::Dialect, replacement: &str) -> String {
    for t in databug_sql::tokenize(def, dialect) {
        if t.is_trivia() {
            continue;
        }
        if t.text(def).eq_ignore_ascii_case("CREATE") {
            let rest = &def[t.end..];
            // already `CREATE OR ...`
            if rest.trim_start().to_ascii_uppercase().starts_with("OR ") {
                return def.to_string();
            }
            return format!("{}{}{}", &def[..t.start], replacement, rest);
        }
        break;
    }
    def.to_string()
}

/// Transaction control the app sends as SQL, for engines that do it
/// through their driver API instead (Oracle has no `BEGIN`; ODBC uses
/// autocommit).
#[cfg(any(feature = "oracle", feature = "db2", feature = "spark"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxCommand {
    Begin,
    Commit,
    Rollback,
}

#[cfg(any(feature = "oracle", feature = "db2", feature = "spark"))]
pub(crate) fn tx_command(stmt: &str) -> Option<TxCommand> {
    let s = stmt.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    let words: Vec<&str> = s.split_whitespace().collect();
    match words.as_slice() {
        ["BEGIN"] | ["BEGIN", "TRANSACTION" | "WORK" | "TRAN"] | ["START", "TRANSACTION"] => Some(TxCommand::Begin),
        ["COMMIT"] | ["COMMIT", "WORK" | "TRANSACTION"] => Some(TxCommand::Commit),
        ["ROLLBACK"] | ["ROLLBACK", "WORK" | "TRANSACTION"] => Some(TxCommand::Rollback),
        _ => None,
    }
}

/// A text plan (one line per row) for engines without a parsed plan format.
#[cfg(any(feature = "oracle", feature = "db2", feature = "spark"))]
pub(crate) fn plan_text_rows(lines: Vec<String>) -> Plan {
    Plan { root: None, raw: lines.join("\n"), format: "text" }
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(any(feature = "oracle", feature = "db2", feature = "spark"))]
    fn transaction_statements() {
        assert_eq!(tx_command("BEGIN"), Some(TxCommand::Begin));
        assert_eq!(tx_command("start transaction;"), Some(TxCommand::Begin));
        assert_eq!(tx_command(" commit "), Some(TxCommand::Commit));
        assert_eq!(tx_command("ROLLBACK WORK"), Some(TxCommand::Rollback));
        // a PL/SQL block is not a transaction start
        assert_eq!(tx_command("BEGIN NULL; END;"), None);
        assert_eq!(tx_command("ROLLBACK TO SAVEPOINT a"), None);
    }

    #[test]
    fn default_build_has_the_pure_rust_engines() {
        let a = available();
        #[cfg(feature = "cockroachdb")]
        assert!(a.contains(&DbKind::CockroachDb));
        #[cfg(feature = "duckdb")]
        assert!(a.contains(&DbKind::DuckDb));
        #[cfg(not(feature = "oracle"))]
        assert!(!a.contains(&DbKind::Oracle));
        let _ = a;
    }
}
