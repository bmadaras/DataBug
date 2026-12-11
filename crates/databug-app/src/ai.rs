//! Ask Claude: writes a query from a description, using the user's installed
//! Claude Code (`claude -p`) with the console's schema as context. Only names
//! and types are sent, never row data.

use crate::theme::{bold, Palette};
use databug_core::{Catalog, DbKind, Dialect, ObjectKind};
use eframe::egui::{self, Color32, FontId, RichText};
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const SYSTEM_PROMPT: &str = "You write queries for the DataBug database client. Reply with exactly one fenced code block containing only the query/commands, then at most 3 short lines of notes. Use only tables/columns/keys present in the schema. Never invent names; if something needed is missing, say so in the notes.";

/// Schema text sent to Claude is cut here, so huge catalogs stay a sensible prompt.
const MAX_SCHEMA_BYTES: usize = 60_000;
const MAX_EDITOR_BYTES: usize = 20_000;
const TIMEOUT: Duration = Duration::from_secs(120);

/// The `claude` executable. GUI apps on macOS start with a minimal PATH, so
/// the installer's usual folders are checked too.
pub fn claude_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let exe = if cfg!(windows) { "claude.exe" } else { "claude" };
        let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from);
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).map(|d| d.join(exe)).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .chain(home.iter().flat_map(|h| [h.join(".local/bin").join(exe), h.join(".claude/local").join(exe)]))
            .find(|p| p.is_file())
    })
    .clone()
}

/// Guidance for the engine's language, added to the prompt.
fn engine_notes(kind: DbKind) -> &'static str {
    match kind {
        DbKind::Postgres | DbKind::TimescaleDb | DbKind::CockroachDb => {
            "Write PostgreSQL. Use its idioms where they help: CTEs, window functions, FILTER, DISTINCT ON, jsonb operators, date_trunc. Qualify tables with their schema when it isn't the console's schema. End each statement with a semicolon."
        }
        DbKind::Redis => {
            "Write Redis commands (Valkey accepts the same), one per line, exactly as typed in redis-cli; # starts a comment. Prefer SCAN with MATCH over KEYS. Don't use MULTI/EXEC or Lua unless asked. Key names below are a sample of the database's keys; infer key patterns from them."
        }
        DbKind::DynamoDb => {
            "Write DynamoDB PartiQL (ExecuteStatement). Double-quote table, index and attribute names; strings use single quotes; items are {'attr': value}. Read an index with FROM \"Table\".\"Index\". There is no JOIN, GROUP BY, ORDER BY without a key condition, aggregate function or LIMIT. Every SELECT must use = or IN on the partition key of the table or index it reads (pick the index whose partition key fits the request); otherwise it scans and bills the whole table, so say so in the notes if no key fits. Sort key conditions: =, <, <=, >, >=, BETWEEN, begins_with(). UPDATE and DELETE need = on the full primary key. An index with a KEYS_ONLY or INCLUDE projection only returns those attributes."
        }
        _ => "",
    }
}

/// Plain-text description of the catalog: the console's schema first, then
/// the others while they fit in `MAX_SCHEMA_BYTES`.
pub fn schema_context(cat: &Catalog, schema: &str, kind: DbKind) -> String {
    let mut order: Vec<_> = cat.schemas.iter().collect();
    order.sort_by_key(|s| !s.name.eq_ignore_ascii_case(schema));
    let mut out = String::new();
    for (i, s) in order.iter().enumerate() {
        let mut part = String::new();
        let _ = writeln!(part, "schema {}{}", s.name, if s.name.eq_ignore_ascii_case(schema) { "  (console's schema)" } else { "" });
        for t in &s.tables {
            if kind.dialect() == Dialect::Redis {
                // Redis keys: columns are type, ttl, then sampled hash fields
                let ty = t.columns.first().map(|c| c.data_type.as_str()).unwrap_or("");
                let ttl = t.columns.get(1).map(|c| c.data_type.as_str()).unwrap_or("");
                let _ = write!(part, "  key {} {ty} ({ttl})", t.name);
                let fields: Vec<&str> = t.columns.iter().skip(2).map(|c| c.name.as_str()).collect();
                if !fields.is_empty() {
                    let _ = write!(part, " fields: {}", fields.join(", "));
                }
                part.push('\n');
                continue;
            }
            let kind_label = if t.kind == ObjectKind::Table { "table" } else { t.kind.label() };
            let cols: Vec<String> = t
                .columns
                .iter()
                .map(|c| format!("{} {}{}{}", c.name, c.data_type, if c.primary_key { " PK" } else { "" }, if c.nullable || c.primary_key { "" } else { " NOT NULL" }))
                .collect();
            let _ = writeln!(part, "  {kind_label} {}({})", t.name, cols.join(", "));
            // DynamoDB's table key is the index that matters most
            for ix in t.indexes.iter().filter(|ix| !ix.primary || kind.dialect() == Dialect::PartiQl) {
                let detail = if ix.detail.is_empty() { String::new() } else { format!(" · {}", ix.detail) };
                let _ = writeln!(part, "    index {} ({}){}{detail}", ix.name, ix.columns.join(", "), if ix.unique { " unique" } else { "" });
            }
            for fk in &t.foreign_keys {
                let _ = writeln!(part, "    fk ({}) -> {}.{}({})", fk.columns.join(", "), fk.ref_schema, fk.ref_table, fk.ref_columns.join(", "));
            }
        }
        for o in &s.objects {
            let _ = writeln!(part, "  {} {}{}", o.kind.label().to_lowercase(), o.name, if o.detail.is_empty() { String::new() } else { format!("({})", o.detail) });
        }
        if out.len() + part.len() > MAX_SCHEMA_BYTES {
            if i == 0 {
                out.push_str(truncate(&part, MAX_SCHEMA_BYTES));
                out.push_str("\n… (cut: schema too large)\n");
            }
            let left = order.len() - i - usize::from(i == 0);
            if left > 0 {
                let _ = writeln!(out, "… ({left} more schemas not listed)");
            }
            break;
        }
        out.push_str(&part);
    }
    out
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn build_prompt(request: &str, kind: DbKind, schema_ctx: &str, editor_text: &str) -> String {
    let mut p = format!("Database engine: {}\n", kind.label());
    let notes = engine_notes(kind);
    if !notes.is_empty() {
        let _ = writeln!(p, "{notes}");
    }
    let _ = write!(p, "\nSchema:\n{schema_ctx}\n");
    if !editor_text.trim().is_empty() {
        let _ = write!(p, "\nCurrent query console text (for context; rewrite or extend it if the request refers to it):\n```\n{}\n```\n", truncate(editor_text, MAX_EDITOR_BYTES));
    }
    let _ = write!(p, "\nRequest: {}\n", request.trim());
    p
}

const MAX_PLAN_BYTES: usize = 40_000;

/// The catalog cut down to the tables whose names appear in `texts` (the
/// query and its plan), so the prompt carries only what the plan touches.
pub fn tables_in(cat: &Catalog, texts: &[&String]) -> Catalog {
    let words: std::collections::HashSet<String> = texts.iter().flat_map(|t| t.split(|c: char| !(c.is_alphanumeric() || c == '_')).map(str::to_lowercase)).collect();
    let mut out = Catalog { default_schema: cat.default_schema.clone(), ..Default::default() };
    for s in &cat.schemas {
        let tables: Vec<_> = s.tables.iter().filter(|t| words.contains(&t.name.to_lowercase())).cloned().collect();
        if !tables.is_empty() {
            out.schemas.push(databug_core::SchemaInfo { name: s.name.clone(), tables, ..Default::default() });
        }
    }
    out
}

/// A prompt to speed up an explained query: the query, its plan in the
/// engine's own format, and the metadata of the tables in it.
pub fn build_plan_prompt(request: &str, kind: DbKind, schema_ctx: &str, sql: &str, raw_plan: &str) -> String {
    let mut p = build_prompt(request, kind, schema_ctx, "");
    let _ = write!(
        p,
        "\nThe query:\n```\n{}\n```\n\nIts plan (EXPLAIN output, as the database returned it):\n```\n{}\n```\n\nPut the faster query in the code block. If an index would help, put its CREATE INDEX statement before the query, each statement ending with a semicolon, with a comment saying why. Keep the results identical. In the notes, name the costly plan step and why the change helps.\n",
        truncate(sql, MAX_EDITOR_BYTES),
        truncate(raw_plan, MAX_PLAN_BYTES)
    );
    p
}

/// A failed statement Claude is asked (or can be asked) to fix.
pub struct Fix {
    pub stmt: String,
    /// Where the statement was in the editor when it ran.
    pub range: std::ops::Range<usize>,
    pub error: String,
    /// Waiting to be sent (automatic mode sends it on the next frame).
    pub pending: bool,
    pub rx: Option<Receiver<Result<String, String>>>,
    /// The corrected statement and Claude's notes, or why it failed.
    pub result: Option<Result<(String, String), String>>,
}

impl Fix {
    pub fn new(stmt: String, range: std::ops::Range<usize>, error: String, auto: bool) -> Self {
        Fix { stmt, range, error, pending: auto, rx: None, result: None }
    }

    pub fn poll(&mut self) {
        if let Some(r) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.result = Some(r.map(|reply| extract_query(&reply)));
            self.rx = None;
        }
    }
}

/// Errors that come from the statement, not from signing in, the network or
/// a cancel: only those are worth asking Claude about.
pub fn worth_fixing(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    let not = [
        "couldn't connect", "connection refused", "connection reset", "connection closed", "connection lost", "broken pipe", "timed out", "timeout",
        "password authentication failed", "login failed", "access denied for user", "no aws credentials", "expiredtoken", "unrecognizedclient",
        "canceling statement due to user request", "query cancelled", "cancelled", "blocked:", "read-only",
    ];
    !e.trim().is_empty() && !not.iter().any(|n| e.contains(n))
}

/// A prompt to fix a failed statement: the statement, the error and the
/// schema it should have used.
pub fn build_fix_prompt(kind: DbKind, schema_ctx: &str, stmt: &str, error: &str) -> String {
    let request = "This statement failed with the error below. Fix it so it does what it was evidently meant to do. Change only what the error needs; keep the rest as written.";
    let mut p = build_prompt(request, kind, schema_ctx, "");
    let _ = write!(p, "\nThe statement:\n```\n{}\n```\n\nThe error the database returned:\n```\n{}\n```\n\nPut only the corrected statement in the code block. In the notes, say in one line what was wrong.\n", truncate(stmt, MAX_EDITOR_BYTES), truncate(error, 4_000));
    p
}

/// Run `claude -p` on a thread; the reply (or the error) arrives on the receiver.
/// No tools and no MCP servers: Claude only writes text.
pub fn start(prompt: String, ctx: egui::Context) -> Receiver<Result<String, String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(run(&prompt));
        ctx.request_repaint();
    });
    rx
}

fn run(prompt: &str) -> Result<String, String> {
    let exe = claude_path().ok_or("Claude Code (claude) isn't installed")?;
    let mut child = Command::new(exe)
        .args(["-p", "--output-format", "text", "--tools", "", "--strict-mcp-config", "--no-session-persistence", "--system-prompt", SYSTEM_PROMPT])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Couldn't run claude: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let input = prompt.to_string();
    std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let reader = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = r.read_to_string(&mut s);
            s
        })
    };
    let out = reader(Box::new(child.stdout.take().unwrap()));
    let err = reader(Box::new(child.stderr.take().unwrap()));
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Claude didn't answer within {} seconds", TIMEOUT.as_secs()));
            }
            Err(e) => return Err(format!("Couldn't run claude: {e}")),
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if status.success() {
        return Ok(with_signin_warning(&out, &err));
    }
    let msg = if err.trim().is_empty() { out } else { err };
    let lines: Vec<&str> = msg.trim().lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    Err(format!("{}claude exited with {status}:\n{tail}", signin_hint(&tail)))
}

/// Claude Code warns on stderr when its sign-in is about to end; put that
/// warning first in the notes (before the code block), where it's seen.
fn with_signin_warning(out: &str, err: &str) -> String {
    let warning: Vec<&str> = err.lines().map(str::trim).filter(|l| l.contains("sign-in ends") || l.contains("auth login")).collect();
    if warning.is_empty() || !out.contains("```") {
        return out.to_string();
    }
    format!("Claude Code: {}\n{out}", warning.join(" "))
}

/// What to do when the failure looks like a stale or missing sign-in.
fn signin_hint(error: &str) -> &'static str {
    let e = error.to_ascii_lowercase();
    let auth = ["not logged in", "log in", "login", "sign in", "sign-in", "authenticat", "expired", "401", "unauthorized", "oauth"].iter().any(|k| e.contains(k));
    if auth { "Claude Code isn't signed in, or its sign-in expired: run `claude auth login` in a terminal, then try again.\n\n" } else { "" }
}

/// The first fenced code block's body and the text around it as notes; a
/// reply without a fence is all code.
pub fn extract_query(reply: &str) -> (String, String) {
    let Some(open) = reply.find("```") else { return (reply.trim().to_string(), String::new()) };
    let body_start = reply[open..].find('\n').map(|i| open + i + 1).unwrap_or(reply.len());
    let (code, after) = match reply[body_start..].find("```") {
        Some(close) => (&reply[body_start..body_start + close], &reply[body_start + close + 3..]),
        None => (&reply[body_start..], ""),
    };
    let notes = format!("{}\n{}", reply[..open].trim(), after.trim());
    (code.trim_end().to_string(), notes.trim().to_string())
}

pub struct AskDialog {
    pub tab_id: u64,
    /// The explained statement and its native plan, when asked from a plan.
    pub plan: Option<(String, String)>,
    request: String,
    rx: Option<Receiver<Result<String, String>>>,
    result: Option<Result<(String, String), String>>,
    focused: bool,
}

pub enum AskOutcome {
    Open,
    Cancel,
    Ask,
    Insert(String),
    /// The answer arrived with auto-insert on: the query and Claude's notes.
    AutoInsert(String, String),
}

impl AskDialog {
    pub fn new(tab_id: u64) -> Self {
        AskDialog { tab_id, plan: None, request: String::new(), rx: None, result: None, focused: false }
    }

    /// Prefilled to speed up an explained query.
    pub fn for_plan(tab_id: u64, sql: String, raw_plan: String) -> Self {
        let request = "Make this query faster. Find the most expensive step in the plan and fix it.".to_string();
        AskDialog { plan: Some((sql, raw_plan)), request, ..AskDialog::new(tab_id) }
    }

    pub fn request(&self) -> &str {
        &self.request
    }

    pub fn begin(&mut self, rx: Receiver<Result<String, String>>) {
        self.rx = Some(rx);
        self.result = None;
    }

    pub fn show(&mut self, ctx: &egui::Context, p: &Palette, loading_schema: bool, auto_insert: bool) -> AskOutcome {
        if let Some(r) = self.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.result = Some(r.map(|reply| extract_query(&reply)));
            self.rx = None;
            if let Some(Ok((code, notes))) = self.result.as_ref().filter(|_| auto_insert) {
                return AskOutcome::AutoInsert(code.clone(), notes.clone());
            }
        }
        let running = self.rx.is_some();
        let mut outcome = AskOutcome::Open;
        let mut open = true;
        egui::Window::new(RichText::new("Ask Claude").font(bold(15.0)))
            .id(egui::Id::new("ask-claude"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([560.0, 0.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -60.0])
            .show(ctx, |ui| {
                let r = ui.add_sized(
                    [ui.available_width(), 70.0],
                    egui::TextEdit::multiline(&mut self.request).hint_text("Describe the query, e.g. top 10 customers by revenue last month").interactive(!running),
                );
                if !self.focused {
                    r.request_focus();
                    self.focused = true;
                }
                let submit = r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && i.modifiers.command);
                ui.label(RichText::new("Sends this schema's names and types (no row data) and the selected text to Claude.").size(11.5).color(p.faint));
                if loading_schema {
                    ui.label(RichText::new("Loading the schema…").size(11.5).color(p.muted));
                }
                ui.add_space(6.0);
                if running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Writing…").color(p.muted));
                    });
                }
                match &self.result {
                    Some(Ok((code, notes))) => {
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            ui.add(egui::TextEdit::multiline(&mut code.as_str()).font(FontId::monospace(12.5)).desired_width(f32::INFINITY));
                        });
                        if !notes.is_empty() {
                            ui.label(RichText::new(notes).size(12.0).color(p.muted));
                        }
                    }
                    Some(Err(e)) => crate::theme::error_text(ui, p, e, 12.0),
                    None => {}
                }
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(Ok((code, _))) = &self.result {
                        if ui.add(egui::Button::new(RichText::new("Insert").color(Color32::WHITE)).fill(p.accent)).on_hover_text("Insert at the cursor, replacing the selection").clicked() {
                            outcome = AskOutcome::Insert(code.clone());
                        }
                        if ui.button("Copy").clicked() {
                            ui.ctx().copy_text(code.clone());
                        }
                    }
                    let ask_label = if self.result.is_some() { "Ask again" } else { "Ask" };
                    let can_ask = !running && !self.request.trim().is_empty();
                    if ui.add_enabled(can_ask, egui::Button::new(ask_label)).on_hover_text("Ctrl/⌘ + Enter").clicked() || (submit && can_ask) {
                        outcome = AskOutcome::Ask;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = AskOutcome::Cancel;
                    }
                });
            });
        if !open || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            outcome = AskOutcome::Cancel;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use databug_core::{ColumnInfo, ForeignKey, IndexInfo, SchemaInfo, TableInfo};

    fn col(n: &str, ty: &str, pk: bool, nullable: bool) -> ColumnInfo {
        ColumnInfo { name: n.into(), data_type: ty.into(), nullable, primary_key: pk, default: None }
    }

    #[test]
    fn fenced_reply() {
        let (code, notes) = extract_query("Here you go:\n```sql\nSELECT 1;\n```\nUses the orders index.");
        assert_eq!(code, "SELECT 1;");
        assert_eq!(notes, "Here you go:\nUses the orders index.");
        let (code, notes) = extract_query("GET user:1\n");
        assert_eq!((code.as_str(), notes.as_str()), ("GET user:1", ""));
        // unclosed fence: the rest is code
        assert_eq!(extract_query("```\nHGETALL a\n").0, "HGETALL a");
    }

    #[test]
    fn sql_schema_lists_columns_keys_and_current_schema_first() {
        let mut orders = TableInfo::new("orders", ObjectKind::Table);
        orders.columns = vec![col("id", "int4", true, false), col("customer_id", "int4", false, false), col("note", "text", false, true)];
        orders.indexes = vec![IndexInfo { detail: String::new(), name: "orders_pkey".into(), columns: vec!["id".into()], unique: true, primary: true }, IndexInfo { detail: String::new(), name: "orders_customer".into(), columns: vec!["customer_id".into()], unique: false, primary: false }];
        orders.foreign_keys = vec![ForeignKey { name: "fk".into(), columns: vec!["customer_id".into()], ref_schema: "public".into(), ref_table: "customers".into(), ref_columns: vec!["id".into()], on_delete: String::new() }];
        let cat = Catalog {
            schemas: vec![SchemaInfo { name: "audit".into(), tables: vec![], objects: vec![] }, SchemaInfo { name: "public".into(), tables: vec![orders], objects: vec![] }],
            default_schema: "public".into(),
            ..Default::default()
        };
        let s = schema_context(&cat, "public", DbKind::Postgres);
        assert!(s.starts_with("schema public  (console's schema)\n"), "{s}");
        assert!(s.contains("table orders(id int4 PK, customer_id int4 NOT NULL, note text)"), "{s}");
        assert!(s.contains("index orders_customer (customer_id)") && !s.contains("orders_pkey"), "{s}");
        assert!(s.contains("fk (customer_id) -> public.customers(id)"), "{s}");
        assert!(s.contains("schema audit"));
    }

    #[test]
    fn redis_keys_show_type_ttl_and_fields() {
        let mut k = TableInfo::new("user:1", ObjectKind::Key);
        k.columns = vec![col("type", "hash", false, false), col("ttl", "no expiry", false, false), col("name", "field", false, true)];
        let cat = Catalog { schemas: vec![SchemaInfo { name: "db0".into(), tables: vec![k], objects: vec![] }], default_schema: "db0".into(), ..Default::default() };
        assert!(schema_context(&cat, "db0", DbKind::Redis).contains("key user:1 hash (no expiry) fields: name"));
    }

    #[test]
    fn plan_prompt_carries_only_the_tables_in_the_plan() {
        let t = |n: &str| TableInfo { columns: vec![col("id", "int", true, false)], ..TableInfo::new(n, ObjectKind::Table) };
        let cat = Catalog { schemas: vec![SchemaInfo { name: "public".into(), tables: vec![t("orders"), t("customers"), t("audit_log")], objects: vec![] }], default_schema: "public".into(), ..Default::default() };
        let sql = "SELECT * FROM orders o JOIN customers c ON c.id = o.customer_id".to_string();
        let plan = r#"[{"Plan": {"Node Type": "Seq Scan", "Relation Name": "orders"}}]"#.to_string();
        let ctx = schema_context(&tables_in(&cat, &[&sql, &plan]), "public", DbKind::Postgres);
        assert!(ctx.contains("orders(") && ctx.contains("customers("), "{ctx}");
        assert!(!ctx.contains("audit_log"), "{ctx}");
        let p = build_plan_prompt("Make it faster", DbKind::Postgres, &ctx, &sql, &plan);
        assert!(p.contains("Seq Scan") && p.contains("JOIN customers") && p.contains("Request: Make it faster"), "{p}");
    }

    #[test]
    fn signin_problems_reach_the_user() {
        let warn = "Warning: this sign-in ends between 2026-12-16 and 2026-12-19 (in 5 days at the earliest). Run claude auth login before then.";
        let reply = with_signin_warning("```sql\nselect 1\n```\nfine", warn);
        let (code, notes) = extract_query(&reply);
        assert_eq!(code, "select 1");
        assert!(notes.starts_with("Claude Code: Warning: this sign-in ends"), "{notes}");
        assert_eq!(with_signin_warning("```\nx\n```", ""), "```\nx\n```");
        assert!(signin_hint("Invalid API key · Please run /login").contains("claude auth login"));
        assert!(signin_hint("OAuth token has expired").contains("claude auth login"));
        assert_eq!(signin_hint("Overloaded"), "");
    }

    #[test]
    fn only_statement_errors_are_sent() {
        assert!(worth_fixing("ERROR: column \"totl\" does not exist"));
        assert!(worth_fixing("WRONGTYPE Operation against a key holding the wrong kind of value"));
        assert!(!worth_fixing("Couldn't connect: connection refused"));
        assert!(!worth_fixing("canceling statement due to user request"));
        assert!(!worth_fixing("password authentication failed for user \"app\""));
        let p = build_fix_prompt(DbKind::Redis, "", "HGET user:1", "ERR wrong number of arguments for 'hget' command");
        assert!(p.contains("redis-cli") && p.contains("HGET user:1") && p.contains("wrong number of arguments"), "{p}");
    }

    #[test]
    fn huge_catalog_is_cut() {
        let tables = (0..5000).map(|i| {
            let mut t = TableInfo::new(format!("table_{i}"), ObjectKind::Table);
            t.columns = vec![col("id", "int4", true, false)];
            t
        });
        let cat = Catalog { schemas: vec![SchemaInfo { name: "a".into(), tables: tables.collect(), objects: vec![] }, SchemaInfo { name: "b".into(), tables: vec![], objects: vec![] }], ..Default::default() };
        let s = schema_context(&cat, "a", DbKind::Postgres);
        assert!(s.len() < MAX_SCHEMA_BYTES + 200 && s.contains("cut: schema too large") && s.contains("1 more schemas"), "{}", s.len());
    }
}
