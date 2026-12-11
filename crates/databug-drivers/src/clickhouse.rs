//! ClickHouse over its HTTP interface (port 8123, or 8443 with TLS as on
//! ClickHouse Cloud). Each statement is one POST; results stream back as
//! `JSONCompactEachRowWithNamesAndTypes`, one JSON array per line, so rows
//! reach the grid while the query is still running. An HTTP session keeps
//! `SET` settings between statements, and `USE db` switches the database
//! the next statements run in.

use crate::http::check;
use crate::{build_catalog, cell, collect, split_list, Batcher, Canceller, DbConnection, ExecOptions, Extras, Sink, SourceRef};
use async_trait::async_trait;
use databug_core::{Capabilities, Catalog, ColumnMeta, ConnectionConfig, Dialect, IndexInfo, ObjectKind, Plan, QueryEvent, Vocabulary, Word};
use serde_json::Value;
use std::sync::{Arc, Mutex};

const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";
/// Where completion's words come from, list by list. `clickhouse_words.txt`
/// in databug-sql (the built-in lists, used before these load and for any
/// the server can't answer) is generated with the same queries.
const FUNCTION_DETAIL: &str = "replaceRegexpAll(if(alias_to != '', concat('alias of ', alias_to), splitByChar('\\n', trimBoth(syntax))[1]), '[\\t\\r]', ' ')";
const VOCABULARY: [(&str, &str); 10] = [
    ("keywords", "SELECT keyword FROM system.keywords ORDER BY keyword"),
    ("functions", "SELECT name, {detail} FROM system.functions WHERE NOT is_aggregate AND NOT startsWith(name, '_') ORDER BY name"),
    ("aggregate_functions", "SELECT name, {detail} FROM system.functions WHERE is_aggregate AND NOT startsWith(name, '_') ORDER BY name"),
    ("table_functions", "SELECT name FROM system.table_functions ORDER BY name"),
    ("combinators", "SELECT name FROM system.aggregate_function_combinators ORDER BY name"),
    ("types", "SELECT name FROM system.data_type_families WHERE NOT startsWith(name, '_') ORDER BY name"),
    ("table_engines", "SELECT name FROM system.table_engines ORDER BY name"),
    ("database_engines", "SELECT name FROM system.database_engines ORDER BY name"),
    ("formats", "SELECT name FROM system.formats ORDER BY name"),
    ("settings", "SELECT name FROM system.settings WHERE NOT is_obsolete ORDER BY name"),
];
const SYSTEM_DBS: &str = "('system','INFORMATION_SCHEMA','information_schema')";

pub struct ClickHouseConn {
    http: reqwest::Client,
    base: String,
    user: String,
    secret: String,
    /// The database statements run in: the connection's, then whatever
    /// `USE` last switched to.
    database: String,
    /// `None` when the user's profile is read-only (`readonly = 1`), which
    /// allows no sessions or settings in the request.
    session: Option<String>,
    read_only: bool,
    /// The running statement's `query_id`, for *Cancel*.
    running: Arc<Mutex<Option<String>>>,
}

/// `USE db` → the database it switches to.
pub(crate) fn use_target(stmt: &str) -> Option<String> {
    let s = stmt.trim().trim_end_matches(';').trim();
    let rest = s.get(..4).filter(|p| p.eq_ignore_ascii_case("use ")).map(|_| s[4..].trim())?;
    for q in ['`', '"'] {
        if rest.len() >= 2 && rest.starts_with(q) && rest.ends_with(q) {
            return Some(rest[1..rest.len() - 1].replace(&format!("{q}{q}"), &q.to_string()));
        }
    }
    (!rest.is_empty() && !rest.contains(char::is_whitespace)).then(|| rest.to_string())
}

/// `written_rows` from the `X-ClickHouse-Summary` header.
pub(crate) fn written_rows(summary: &str) -> u64 {
    serde_json::from_str::<Value>(summary)
        .ok()
        .and_then(|v| v.get("written_rows").and_then(|w| w.as_str().and_then(|s| s.parse().ok()).or_else(|| w.as_u64())))
        .unwrap_or(0)
}

/// The error in a line of the stream, when the query failed after rows
/// started arriving: plain `Code: …` text, or an `{"exception": …}` row.
pub(crate) fn stream_error(line: &str) -> Option<String> {
    let t = line.trim();
    if t.starts_with('{') {
        return serde_json::from_str::<Value>(t).ok().and_then(|v| v.get("exception").and_then(|e| e.as_str()).map(str::to_string));
    }
    (t.starts_with("Code: ") || !t.starts_with('[') && t.contains("DB::Exception")).then(|| t.to_string())
}

/// The message in the block ClickHouse 24.11+ ends a failed stream with,
/// given what follows its first `__exception__` line:
/// `<tag>`, the message, `<length> <tag>`, `__exception__`.
pub(crate) fn exception_block(rest: &str) -> String {
    let mut lines = rest.lines().map(|l| l.trim_end_matches('\r'));
    let tag = lines.next().unwrap_or("").trim().to_string();
    let end = format!(" {tag}");
    let msg: Vec<&str> = lines.take_while(|l| tag.is_empty() || !l.ends_with(&end)).filter(|l| *l != "__exception__").collect();
    let msg = msg.join("\n").trim().to_string();
    if msg.is_empty() { "The query failed while sending its rows".into() } else { msg }
}

/// A server error without its trailing `(version …)`.
fn tidy(msg: String) -> String {
    match msg.rfind(" (version ") {
        Some(i) if msg.trim_end().ends_with(')') => msg[..i].to_string(),
        _ => msg,
    }
}

fn kill_request(http: &reqwest::Client, base: &str, user: &str, secret: &str, query_id: &str, mode: &str) -> reqwest::RequestBuilder {
    http.post(format!("{base}/")).header("X-ClickHouse-User", user).header("X-ClickHouse-Key", secret).body(format!("KILL QUERY WHERE query_id = {} {mode}", Dialect::MySql.quote_literal(query_id)))
}

/// Why the first request failed, with the cause reqwest keeps underneath
/// ("error sending request" alone says nothing), and a hint when TLS was
/// tried against a server that doesn't use it.
fn unreachable(base: &str, e: &reqwest::Error) -> anyhow::Error {
    let mut causes: Vec<String> = Vec::new();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(s) = src {
        let t = s.to_string();
        if !causes.iter().any(|c| c.contains(&t)) {
            causes.push(t);
        }
        src = s.source();
    }
    let cause = causes.last().cloned().unwrap_or_else(|| e.to_string());
    let tls = base.starts_with("https://") && !e.is_timeout() && causes.iter().any(|c| {
        let c = c.to_ascii_lowercase();
        c.contains("tls") || c.contains("ssl") || c.contains("certificate") || c.contains("handshake") || c.contains("corrupt message") || c.contains("eof")
    });
    if tls {
        anyhow::anyhow!("Couldn't connect to ClickHouse at {base} over TLS ({cause}). This port may not use TLS: set SSL / TLS to Off (port 8123), or use the TLS port (8443).")
    } else {
        anyhow::anyhow!("Couldn't reach ClickHouse at {base}: {cause}")
    }
}

fn session_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("databug-{}-{nanos:x}", std::process::id())
}

impl ClickHouseConn {
    pub async fn connect(cfg: &ConnectionConfig, password: &str) -> anyhow::Result<Self> {
        let http = crate::http::client()?;
        let mut conn = ClickHouseConn {
            http,
            base: crate::http::base_url(cfg),
            user: if cfg.user.trim().is_empty() { "default".into() } else { cfg.user.trim().to_string() },
            secret: password.to_string(),
            database: cfg.database.trim().to_string(),
            session: None,
            read_only: cfg.read_only,
            running: Arc::default(),
        };
        // One signed-in request, with no settings, since a read-only profile
        // refuses them; it also checks the database exists.
        let resp = check(conn.post("SELECT getSetting('readonly') FORMAT TabSeparated", &[]).send().await.map_err(|e| unreachable(&conn.base, &e))?)
            .await
            .map_err(|e| anyhow::anyhow!(tidy(e.to_string())))?;
        let readonly = resp.text().await?.trim().to_string();
        if readonly != "1" {
            conn.session = Some(session_id());
        }
        Ok(conn)
    }

    /// A POST of `sql` signed in as the connection's user, in its database.
    fn post(&self, sql: &str, params: &[(&str, &str)]) -> reqwest::RequestBuilder {
        let mut q: Vec<(&str, &str)> = Vec::new();
        if !self.database.is_empty() {
            q.push(("database", &self.database));
        }
        q.extend_from_slice(params);
        self.http
            .post(format!("{}/", self.base))
            .query(&q)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.secret)
            .body(sql.trim().trim_end_matches(';').to_string())
    }

    async fn run(&mut self, stmt: &str, limit: usize, sink: &Sink) -> anyhow::Result<()> {
        let query_id = format!("{}-{:x}", self.session.as_deref().unwrap_or("databug"), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let mut params: Vec<(&str, &str)> = vec![("query_id", &query_id), ("default_format", FORMAT)];
        if let Some(s) = &self.session {
            params.extend_from_slice(&[
                ("session_id", s.as_str()),
                ("session_timeout", "1800"),
                // NaN and ±inf as text, not null
                ("output_format_json_quote_denormals", "1"),
                // stop a SELECT when DataBug stops reading (row limit, cancel)
                ("cancel_http_readonly_queries_on_client_close", "1"),
            ]);
            if self.read_only {
                // reads and SET only
                params.push(("readonly", "2"));
            }
        }
        *self.running.lock().unwrap() = Some(query_id.clone());
        let mut res = self.stream(stmt, &query_id, &params, limit, sink).await;
        // the session is busy until the server sees the last query stop
        // (after a row limit or Cancel): wait for it, up to 3 seconds
        for _ in 0..15 {
            match &res {
                Err(e) if e.to_string().contains("SESSION_IS_LOCKED") => {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    res = self.stream(stmt, &query_id, &params, limit, sink).await;
                }
                _ => break,
            }
        }
        *self.running.lock().unwrap() = None;
        res.map_err(|e| anyhow::anyhow!(tidy(e.to_string())))?;
        if let Some(db) = use_target(stmt) {
            self.database = db;
        }
        Ok(())
    }

    async fn stream<'s>(&self, stmt: &str, query_id: &str, params: &[(&str, &str)], limit: usize, sink: &'s Sink) -> anyhow::Result<()> {
        let mut resp = check(self.post(stmt, params).send().await?).await?;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let ours = header("X-ClickHouse-Format") == FORMAT;
        let written = written_rows(&header("X-ClickHouse-Summary"));
        let mut buf: Vec<u8> = Vec::new();
        let mut names: Option<Vec<String>> = None;
        let mut batch: Option<Batcher<'s>> = None;
        let mut any = false;
        let mut stopped = false;
        let mut width = 0;
        // a line per row: the names, the types, then the values
        let mut on_line = |line: &str, batch: &mut Option<Batcher<'s>>| -> anyhow::Result<bool> {
            if line.trim().is_empty() {
                return Ok(true);
            }
            any = true;
            if let Some(b) = batch.as_mut() {
                if ours {
                    if let Some(e) = stream_error(line) {
                        anyhow::bail!("{e}");
                    }
                    let row: Vec<Value> = serde_json::from_str(line).map_err(|_| anyhow::anyhow!("Unexpected reply from ClickHouse: {}", line.chars().take(300).collect::<String>()))?;
                    for i in 0..width {
                        b.cells().push(row.get(i).and_then(crate::http::json_text).as_deref());
                    }
                } else {
                    b.cells().push(Some(line));
                }
                return Ok(b.row_done());
            }
            if !ours {
                // a statement with its own FORMAT: its text, line by line
                let mut b = Batcher::new(sink, vec![ColumnMeta::new("result", "String")], limit);
                b.cells().push(Some(line));
                let more = b.row_done();
                *batch = Some(b);
                return Ok(more);
            }
            if let Some(e) = stream_error(line) {
                anyhow::bail!("{e}");
            }
            let row: Vec<String> = serde_json::from_str(line).map_err(|_| anyhow::anyhow!("Unexpected reply from ClickHouse: {}", line.chars().take(300).collect::<String>()))?;
            match names.take() {
                None => names = Some(row),
                Some(n) => {
                    width = n.len();
                    let cols = n.into_iter().enumerate().map(|(i, name)| ColumnMeta::new(name, row.get(i).cloned().unwrap_or_default())).collect();
                    *batch = Some(Batcher::new(sink, cols, limit));
                }
            }
            Ok(true)
        };
        'read: while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            while let Some(nl) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=nl).collect();
                let line = String::from_utf8_lossy(&line[..line.len() - 1]);
                let line = line.trim_end_matches('\r');
                if line == "__exception__" {
                    // the rest of the body is the error
                    while buf.len() < 1 << 20 {
                        match resp.chunk().await {
                            Ok(Some(c)) => buf.extend_from_slice(&c),
                            _ => break,
                        }
                    }
                    anyhow::bail!("{}", exception_block(&String::from_utf8_lossy(&buf)));
                }
                if !on_line(line, &mut batch)? {
                    // the row limit: stop reading, which stops the query
                    buf.clear();
                    stopped = true;
                    break 'read;
                }
            }
        }
        if !buf.is_empty() {
            on_line(&String::from_utf8_lossy(&buf), &mut batch)?;
        }
        drop(resp);
        if stopped {
            // end it now, so the session is free for the next statement
            let _ = self.kill(query_id, "SYNC").send().await;
        }
        // names but no types line can't happen; names and types but no rows
        // is an empty result, which the batcher sends when dropped
        if batch.is_none() && !any {
            sink(QueryEvent::Affected(written));
        }
        Ok(())
    }

    /// `KILL QUERY` for one of this connection's queries, outside the session.
    fn kill(&self, query_id: &str, mode: &str) -> reqwest::RequestBuilder {
        kill_request(&self.http, &self.base, &self.user, &self.secret, query_id, mode)
    }

    /// The server's keywords, functions, types, engines, formats and
    /// settings; a list the server can't give (an older version without
    /// that system table or column) is the built-in one.
    async fn vocabulary(&mut self) -> Vocabulary {
        let builtin = databug_sql::clickhouse::builtin();
        let mut v = Vocabulary::default();
        for (list, sql) in VOCABULARY {
            let sql = sql.replace("{detail}", FUNCTION_DETAIL);
            let rows = collect(self, &sql).await.ok().filter(|r| !r.is_empty());
            let names = |rows: &Vec<Vec<Option<String>>>| rows.iter().map(|r| cell(r, 0)).collect::<Vec<_>>();
            let words = |rows: &Vec<Vec<Option<String>>>| rows.iter().map(|r| Word { name: cell(r, 0), detail: cell(r, 1) }).collect::<Vec<_>>();
            match (list, rows) {
                ("keywords", Some(r)) => v.keywords = names(&r),
                ("functions", Some(r)) => v.functions = words(&r),
                ("aggregate_functions", Some(r)) => v.aggregate_functions = words(&r),
                ("table_functions", Some(r)) => v.table_functions = words(&r),
                ("combinators", Some(r)) => v.combinators = names(&r),
                ("types", Some(r)) => v.types = names(&r),
                ("table_engines", Some(r)) => v.table_engines = names(&r),
                ("database_engines", Some(r)) => v.database_engines = names(&r),
                ("formats", Some(r)) => v.formats = names(&r),
                ("settings", Some(r)) => v.settings = words(&r),
                ("keywords", None) => v.keywords = builtin.keywords.clone(),
                ("functions", None) => v.functions = builtin.functions.clone(),
                ("aggregate_functions", None) => v.aggregate_functions = builtin.aggregate_functions.clone(),
                ("table_functions", None) => v.table_functions = builtin.table_functions.clone(),
                ("combinators", None) => v.combinators = builtin.combinators.clone(),
                ("types", None) => v.types = builtin.types.clone(),
                ("table_engines", None) => v.table_engines = builtin.table_engines.clone(),
                ("database_engines", None) => v.database_engines = builtin.database_engines.clone(),
                ("formats", None) => v.formats = builtin.formats.clone(),
                ("settings", None) => v.settings = builtin.settings.clone(),
                _ => {}
            }
        }
        v
    }

    fn quote(s: &str) -> String {
        Dialect::MySql.quote_literal(s)
    }
}

#[async_trait]
impl DbConnection for ClickHouseConn {
    fn capabilities(&self) -> Capabilities {
        Capabilities { schemas: true, transactions: false, explain: true, explain_analyze: false, server_cancel: true, sql: true }
    }

    fn canceller(&self) -> Option<Canceller> {
        let running = self.running.clone();
        let (http, base, user, secret) = (self.http.clone(), self.base.clone(), self.user.clone(), self.secret.clone());
        let rt = tokio::runtime::Handle::current();
        Some(Arc::new(move || {
            let Some(id) = running.lock().unwrap().clone() else { return };
            let req = kill_request(&http, &base, &user, &secret, &id, "ASYNC");
            rt.spawn(async move {
                let _ = req.send().await;
            });
        }))
    }

    async fn execute(&mut self, stmt: &str, opts: &ExecOptions, sink: &Sink) -> anyhow::Result<()> {
        self.run(stmt, opts.row_limit, sink).await
    }

    async fn list_databases(&mut self) -> anyhow::Result<(Vec<String>, String)> {
        let rows = collect(self, &format!("SELECT name FROM system.databases WHERE name NOT IN {SYSTEM_DBS} ORDER BY name")).await?;
        let current = if self.database.is_empty() { "default".to_string() } else { self.database.clone() };
        Ok((rows.iter().map(|r| cell(r, 0)).collect(), current))
    }

    async fn introspect(&mut self) -> anyhow::Result<Catalog> {
        let rows = collect(
            self,
            &format!(
                "SELECT c.database, c.table, t.engine, c.name, c.type, startsWith(c.type, 'Nullable('), c.default_expression, c.is_in_primary_key \
                 FROM system.columns AS c INNER JOIN system.tables AS t ON t.database = c.database AND t.name = c.table \
                 WHERE c.database NOT IN {SYSTEM_DBS} AND NOT t.is_temporary \
                 ORDER BY c.database, c.table, c.position"
            ),
        )
        .await?;
        let rows = rows
            .into_iter()
            .map(|mut r| {
                // engine → TABLE, VIEW or MATVIEW
                r[2] = Some(match r[2].as_deref() {
                    Some("View" | "LiveView" | "WindowView") => "VIEW".into(),
                    Some("MaterializedView") => "MATVIEW".into(),
                    _ => "TABLE".into(),
                });
                if r[6].as_deref() == Some("") {
                    r[6] = None;
                }
                r
            })
            .collect();
        let schemas = collect(self, &format!("SELECT name FROM system.databases WHERE name NOT IN {SYSTEM_DBS} ORDER BY name")).await?;
        let mut extras = Extras::default();
        // the sorting key is the primary index (the primary key is a prefix of it)
        for r in collect(self, &format!("SELECT database, name, primary_key, sorting_key FROM system.tables WHERE database NOT IN {SYSTEM_DBS} AND (primary_key != '' OR sorting_key != '')")).await.unwrap_or_default() {
            let key = if cell(&r, 3).is_empty() { r[2].as_ref() } else { r[3].as_ref() };
            extras.indexes.push((cell(&r, 0), cell(&r, 1), IndexInfo { detail: String::new(), name: "PRIMARY".into(), columns: split_list(key), unique: false, primary: true }));
        }
        for r in collect(self, &format!("SELECT database, table, name, type, expr FROM system.data_skipping_indices WHERE database NOT IN {SYSTEM_DBS}")).await.unwrap_or_default() {
            extras.indexes.push((cell(&r, 0), cell(&r, 1), IndexInfo { detail: String::new(), name: format!("{} ({})", cell(&r, 2), cell(&r, 3)), columns: split_list(r[4].as_ref()), unique: false, primary: false }));
        }
        let default = if self.database.is_empty() { "default".to_string() } else { self.database.clone() };
        let mut cat = build_catalog(rows, default, schemas.iter().map(|r| cell(r, 0)).collect(), extras);
        cat.vocabulary = Some(Box::new(self.vocabulary().await));
        Ok(cat)
    }

    async fn object_source(&mut self, schema: &str, obj: &SourceRef) -> anyhow::Result<String> {
        if !matches!(obj.kind, ObjectKind::View | ObjectKind::MaterializedView) {
            anyhow::bail!("ClickHouse has no {} definitions", obj.kind.label());
        }
        let rows = collect(self, &format!("SELECT create_table_query FROM system.tables WHERE database = {} AND name = {}", Self::quote(schema), Self::quote(&obj.name))).await?;
        let def = rows.first().map(|r| cell(r, 0)).filter(|d| !d.is_empty()).ok_or_else(|| anyhow::anyhow!("You don't have permission to see this definition"))?;
        // views can be replaced in place; a materialized view can't, and
        // dropping it may drop its data, so it's shown as it is
        let def = match def.strip_prefix("CREATE VIEW ") {
            Some(rest) if obj.kind == ObjectKind::View => format!("CREATE OR REPLACE VIEW {rest}"),
            _ => def,
        };
        Ok(format!("{};\n", def.trim_end().trim_end_matches(';')))
    }

    async fn explain(&mut self, stmt: &str, _analyze: bool) -> anyhow::Result<Plan> {
        let stmt = stmt.trim().trim_end_matches(';');
        let rows = collect(self, &format!("EXPLAIN indexes = 1 {stmt}")).await?;
        let raw = rows.iter().map(|r| cell(r, 0)).collect::<Vec<_>>().join("\n");
        Ok(Plan { root: None, raw, format: "text" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_switches_database() {
        assert_eq!(use_target("USE analytics;"), Some("analytics".into()));
        assert_eq!(use_target("use `web logs`"), Some("web logs".into()));
        assert_eq!(use_target("USE \"a\"\"b\""), Some("a\"b".into()));
        assert_eq!(use_target("SELECT 1"), None);
        assert_eq!(use_target("USER"), None);
    }

    #[test]
    fn summary_rows() {
        assert_eq!(written_rows(r#"{"read_rows":"0","written_rows":"3","written_bytes":"60"}"#), 3);
        assert_eq!(written_rows(""), 0);
    }

    #[test]
    fn errors_mid_stream() {
        assert!(stream_error("Code: 395. DB::Exception: Value passed to 'throwIf' function is non-zero").is_some());
        assert_eq!(stream_error(r#"{"exception": "Code: 241. DB::Exception: Memory limit"}"#).as_deref(), Some("Code: 241. DB::Exception: Memory limit"));
        assert!(stream_error(r#"["Code: 1", 2]"#).is_none());
        assert!(stream_error(r#"["has DB::Exception in a string"]"#).is_none());
    }

    #[test]
    fn exception_blocks() {
        let rest = "gdjazkkrzbfcaidp\r\nCode: 395. DB::Exception: stop here. (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)\n300 gdjazkkrzbfcaidp\r\n__exception__\r\n";
        assert_eq!(exception_block(rest), "Code: 395. DB::Exception: stop here. (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO)");
        assert_eq!(exception_block(""), "The query failed while sending its rows");
    }

    #[test]
    fn tidies_errors() {
        assert_eq!(tidy("Code: 60. DB::Exception: Unknown table. (UNKNOWN_TABLE) (version 24.8.4.13 (official build))".into()), "Code: 60. DB::Exception: Unknown table. (UNKNOWN_TABLE)");
    }
}
