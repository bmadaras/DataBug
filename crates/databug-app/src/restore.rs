//! Restore a binary (custom-format, `pg_dump -Fc`) dump into a PostgreSQL
//! database with the user's `pg_restore`. Connection details go in its
//! environment, the password only in `PGPASSWORD`, never on the command line.

use crate::theme::{bold, Palette};
use databug_core::{ConnectionConfig, SslMode};
use eframe::egui::{self, Color32, FontId, RichText};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};

/// The `pg_restore` executable: on the PATH, or where PostgreSQL's
/// installers put it (GUI apps on macOS start with a minimal PATH).
pub fn pg_restore_path() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let exe = if cfg!(windows) { "pg_restore.exe" } else { "pg_restore" };
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        for d in ["/opt/homebrew/opt/libpq/bin", "/usr/local/opt/libpq/bin", "/opt/homebrew/bin", "/usr/local/bin", "/Applications/Postgres.app/Contents/Versions/latest/bin"] {
            dirs.push(d.into());
        }
        // versioned folders, newest first
        for parent in ["/usr/lib/postgresql", r"C:\Program Files\PostgreSQL"] {
            let mut v: Vec<PathBuf> = std::fs::read_dir(parent).into_iter().flatten().flatten().map(|e| e.path().join("bin")).collect();
            v.sort_by_key(|p| std::cmp::Reverse(p.parent().and_then(|v| v.file_name()).and_then(|n| n.to_str()).and_then(|n| n.parse::<u32>().ok()).unwrap_or(0)));
            dirs.extend(v);
        }
        dirs.into_iter().map(|d| d.join(exe)).find(|p| p.is_file())
    })
    .clone()
}

pub const INSTALL_HINT: &str = "pg_restore wasn't found. Install the PostgreSQL client tools: on macOS `brew install libpq`, on Debian/Ubuntu `sudo apt install postgresql-client`, on Windows the PostgreSQL installer from postgresql.org.";

/// Custom-format dumps start with `PGDMP`.
pub fn is_custom_dump(path: &Path) -> std::io::Result<bool> {
    let mut magic = [0u8; 5];
    let mut f = std::fs::File::open(path)?;
    Ok(f.read_exact(&mut magic).is_ok() && &magic == b"PGDMP")
}

/// What `pg_restore -l` says a dump holds.
#[derive(Debug, Default, PartialEq)]
pub struct Toc {
    pub source_db: String,
    pub dump_version: String,
    pub server_version: String,
    /// Entries per type ("TABLE", "TABLE DATA", "INDEX"…).
    pub counts: BTreeMap<String, usize>,
    pub schemas: Vec<String>,
}

/// TOC entry types of more than one word; anything else is the first word.
const MULTI_WORD: &[&str] = &[
    "MATERIALIZED VIEW DATA", "MATERIALIZED VIEW", "TABLE DATA", "SEQUENCE SET", "SEQUENCE OWNED BY", "FK CONSTRAINT", "CHECK CONSTRAINT", "DEFAULT ACL",
    "TEXT SEARCH CONFIGURATION", "TEXT SEARCH DICTIONARY", "TEXT SEARCH PARSER", "TEXT SEARCH TEMPLATE", "FOREIGN TABLE", "FOREIGN DATA WRAPPER", "EVENT TRIGGER",
    "PUBLICATION TABLE", "PUBLICATION TABLES IN SCHEMA", "LARGE OBJECT", "USER MAPPING", "PROCEDURAL LANGUAGE", "SHELL TYPE", "OPERATOR CLASS", "OPERATOR FAMILY",
    "ACCESS METHOD", "ROW SECURITY", "BLOB METADATA",
];

pub fn parse_toc(text: &str) -> Toc {
    let mut toc = Toc::default();
    let mut schemas = std::collections::BTreeSet::new();
    for line in text.lines() {
        if let Some(h) = line.strip_prefix(';') {
            let h = h.trim();
            if let Some(v) = h.strip_prefix("dbname:") {
                toc.source_db = v.trim().to_string();
            } else if let Some(v) = h.strip_prefix("Dumped by pg_dump version:") {
                toc.dump_version = v.trim().to_string();
            } else if let Some(v) = h.strip_prefix("Dumped from database version:") {
                toc.server_version = v.trim().to_string();
            }
            continue;
        }
        // `<id>; <catalog oid> <oid> <TYPE> <schema or -> <name…> <owner>`
        let Some((_, rest)) = line.split_once("; ") else { continue };
        let Some(rest) = rest.splitn(3, ' ').nth(2) else { continue };
        let ty = MULTI_WORD.iter().find(|t| rest.starts_with(*t) && rest[t.len()..].starts_with(' ')).map(|t| t.to_string()).unwrap_or_else(|| rest.split(' ').next().unwrap_or("").to_string());
        let mut words = rest[ty.len()..].split_whitespace();
        let schema = words.next().unwrap_or("-");
        if ty == "SCHEMA" {
            if let Some(name) = words.next() {
                schemas.insert(name.to_string());
            }
        } else if schema != "-" {
            schemas.insert(schema.to_string());
        }
        *toc.counts.entry(ty).or_default() += 1;
    }
    toc.schemas = schemas.into_iter().collect();
    toc
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Content {
    All,
    SchemaOnly,
    DataOnly,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Schemas to restore; empty restores everything (extensions included).
    pub schemas: Vec<String>,
    pub content: Content,
    pub clean: bool,
    pub no_owner: bool,
    pub no_privileges: bool,
    pub single_transaction: bool,
    pub exit_on_error: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { schemas: Vec::new(), content: Content::All, clean: false, no_owner: true, no_privileges: true, single_transaction: true, exit_on_error: true }
    }
}

/// A libpq connection string holding only the database name, so a name with
/// `=` or spaces isn't read as connection options.
fn dbname_conninfo(db: &str) -> String {
    format!("dbname='{}'", db.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// Arguments for restoring into `db`, or with `None` for writing the SQL
/// script to stdout (for psql).
pub fn restore_args(o: &Options, db: Option<&str>, file: &Path) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = match db {
        Some(db) => vec!["--verbose".into(), "--dbname".into(), dbname_conninfo(db).into()],
        None => vec!["--verbose".into(), "--file".into(), "-".into()],
    };
    let mut flag = |on: bool, f: &str| {
        if on {
            a.push(f.into());
        }
    };
    flag(o.content == Content::SchemaOnly, "--schema-only");
    flag(o.content == Content::DataOnly, "--data-only");
    flag(o.clean, "--clean");
    flag(o.clean, "--if-exists");
    flag(o.no_owner, "--no-owner");
    flag(o.no_privileges, "--no-privileges");
    flag(o.single_transaction, "--single-transaction");
    flag(o.exit_on_error, "--exit-on-error");
    for s in &o.schemas {
        a.push("--schema".into());
        a.push(s.into());
    }
    a.push(file.as_os_str().to_owned());
    a
}

/// libpq environment for the connection, reached at `host:port` (the SSH
/// tunnel's local end when there is one).
pub fn restore_env(cfg: &ConnectionConfig, host: &str, port: u16, password: Option<&str>) -> Vec<(&'static str, String)> {
    let ssl = match cfg.ssl {
        SslMode::Disable => "disable",
        SslMode::Prefer => "prefer",
        SslMode::Require => "require",
    };
    let mut env = vec![("PGHOST", host.to_string()), ("PGPORT", port.to_string()), ("PGUSER", cfg.user.clone()), ("PGSSLMODE", ssl.into()), ("PGAPPNAME", "DataBug".into())];
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        env.push(("PGPASSWORD", pw.to_string()));
    }
    env
}

pub enum Msg {
    Line(String),
    Done(Result<(), String>),
}

/// Run `pg_restore -l` on the file.
pub fn list(exe: &Path, file: &Path) -> Result<Toc, String> {
    let out = Command::new(exe).arg("-l").arg(file).output().map_err(|e| format!("Couldn't run pg_restore: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(parse_toc(&String::from_utf8_lossy(&out.stdout)))
}

/// pg_restore 17 and later send this, which servers before 17 reject.
const TIMEOUT_SET: &[u8] = b"SET transaction_timeout = 0;";

/// The major version in `pg_restore (PostgreSQL) 19.0` or `160004` style output.
fn major(text: &str) -> Option<u32> {
    let v = text.split_whitespace().last()?;
    match v.parse::<u32>() {
        Ok(n) if n >= 10000 => Some(n / 10000),
        _ => v.split('.').next()?.parse().ok(),
    }
}

/// Run pg_restore on a thread: stderr lines (with `--verbose`, its progress)
/// arrive as they're written, then the outcome. Killing the processes in the
/// returned list cancels it.
#[allow(clippy::too_many_arguments)]
pub fn start(exe: PathBuf, cfg: ConnectionConfig, password: Option<String>, ssh_secret: Option<String>, opts: Options, file: PathBuf, rt: tokio::runtime::Handle, ctx: egui::Context) -> (Receiver<Msg>, Arc<Mutex<Vec<Child>>>) {
    let (tx, rx) = mpsc::channel();
    let children: Arc<Mutex<Vec<Child>>> = Arc::default();
    let slot = children.clone();
    std::thread::spawn(move || {
        let send = |m: Msg| {
            let _ = tx.send(m);
            ctx.request_repaint();
        };
        let run = || -> Result<(), String> {
            // sign-in from an AWS secret, when the connection uses one
            let (resolved, secret_pw) = rt.block_on(databug_drivers::resolve_login(&cfg)).map_err(|e| format!("{e:#}"))?;
            let password = secret_pw.or(password.clone());
            let cfg = resolved.unwrap_or_else(|| cfg.clone());
            // the guard keeps the tunnel open until pg_restore exits
            let tunnel = rt.block_on(databug_drivers::open_tunnel(&cfg, ssh_secret.as_deref())).map_err(|e| format!("SSH tunnel: {e:#}"))?;
            let (host, port) = match &tunnel {
                Some((_, port)) => ("127.0.0.1".to_string(), *port),
                None => (if cfg.host.trim().is_empty() { "localhost".into() } else { cfg.host.trim().to_string() }, cfg.port),
            };
            let env = restore_env(&cfg, &host, port, password.as_deref());
            let db = cfg.effective_database();
            let cmd = |exe: &Path| {
                let mut c = Command::new(exe);
                c.envs(env.iter().map(|(k, v)| (*k, v))).env_remove("PGSERVICE").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
                c
            };
            let psql = exe.with_file_name(if cfg!(windows) { "psql.exe" } else { "psql" });
            let tool = Command::new(&exe).arg("--version").output().ok().and_then(|o| major(&String::from_utf8_lossy(&o.stdout)));
            let server = || cmd(&psql).args(["-X", "-qAt", "-c", "SHOW server_version_num", "--dbname", &dbname_conninfo(&db)]).stdout(Stdio::piped()).output().ok().and_then(|o| major(&String::from_utf8_lossy(&o.stdout)));
            let filter = tool.is_some_and(|t| t >= 17) && psql.is_file() && server().is_some_and(|v| v < 17);
            let mut errs = Vec::new();
            {
                let mut kids = slot.lock().unwrap();
                if filter {
                    send(Msg::Line("pg_restore is newer than the server: restoring through psql, leaving out its SET transaction_timeout".into()));
                    let script = Options { single_transaction: false, exit_on_error: false, ..opts.clone() };
                    let mut r = cmd(&exe).args(restore_args(&script, None, &file)).stdout(Stdio::piped()).spawn().map_err(|e| format!("Couldn't run pg_restore: {e}"))?;
                    let mut q = cmd(&psql);
                    q.args(["-X", "-q", "-v", if opts.exit_on_error { "ON_ERROR_STOP=1" } else { "ON_ERROR_STOP=0" }]).args(opts.single_transaction.then_some("--single-transaction")).arg("--dbname").arg(dbname_conninfo(&db)).stdin(Stdio::piped());
                    let mut q = q.spawn().map_err(|e| format!("Couldn't run psql: {e}"))?;
                    let (mut out, mut inp) = (BufReader::new(r.stdout.take().unwrap()), q.stdin.take().unwrap());
                    // bytes, not text: a dump's data needn't be UTF-8
                    std::thread::spawn(move || {
                        let mut line = Vec::new();
                        while out.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
                            if line.trim_ascii() != TIMEOUT_SET && inp.write_all(&line).is_err() {
                                break;
                            }
                            line.clear();
                        }
                    });
                    errs.extend(r.stderr.take());
                    errs.extend(q.stderr.take());
                    kids.extend([r, q]);
                } else {
                    let mut c = cmd(&exe).args(restore_args(&opts, Some(&db), &file)).spawn().map_err(|e| format!("Couldn't run pg_restore: {e}"))?;
                    errs.extend(c.stderr.take());
                    kids.push(c);
                }
            }
            let readers: Vec<_> = errs
                .into_iter()
                .map(|e| {
                    let (tx, ctx) = (tx.clone(), ctx.clone());
                    std::thread::spawn(move || {
                        let mut tail = Vec::new();
                        for line in BufReader::new(e).lines().map_while(Result::ok) {
                            if line.contains("error:") || line.contains("ERROR") || line.contains("FATAL") {
                                tail.push(line.clone());
                            }
                            let _ = tx.send(Msg::Line(line));
                            ctx.request_repaint();
                        }
                        tail
                    })
                })
                .collect();
            let tail: Vec<String> = readers.into_iter().flat_map(|r| r.join().unwrap_or_default()).collect();
            let kids = std::mem::take(&mut *slot.lock().unwrap());
            let mut ok = !kids.is_empty();
            for mut c in kids {
                ok &= c.wait().is_ok_and(|s| s.success());
            }
            drop(tunnel);
            match (ok && tail.is_empty(), tail.is_empty()) {
                (true, _) => Ok(()),
                (false, true) => Err("pg_restore stopped before finishing (cancelled?)".into()),
                (false, false) => Err(tail.join("\n")),
            }
        };
        let r = run();
        send(Msg::Done(r));
    });
    (rx, children)
}

pub enum Phase {
    Setup,
    Running { rx: Receiver<Msg>, child: Arc<Mutex<Vec<Child>>> },
    Done(Result<(), String>),
}

pub struct RestoreDialog {
    pub conn_id: String,
    conn_name: String,
    db: String,
    production: bool,
    path: PathBuf,
    toc: Result<Toc, String>,
    /// Ticked schemas of the dump (all by default).
    picked: Vec<(String, bool)>,
    pub opts: Options,
    typed: String,
    log: Vec<String>,
    pub phase: Phase,
}

pub enum RestoreOutcome {
    Open,
    Close,
    Start,
    /// Finished successfully: reload the schema.
    Restored,
}

impl RestoreDialog {
    pub fn new(conn_id: String, conn_name: String, db: String, production: bool, path: PathBuf, toc: Result<Toc, String>) -> Self {
        let picked = toc.as_ref().map(|t| t.schemas.iter().map(|s| (s.clone(), true)).collect()).unwrap_or_default();
        RestoreDialog { conn_id, conn_name, db, production, path, toc, picked, opts: Options::default(), typed: String::new(), log: Vec::new(), phase: Phase::Setup }
    }

    /// Options with the schema choice applied: all ticked restores everything.
    pub fn options(&self) -> Options {
        let mut o = self.opts.clone();
        if self.picked.iter().any(|(_, on)| !on) {
            o.schemas = self.picked.iter().filter(|(_, on)| *on).map(|(s, _)| s.clone()).collect();
        }
        o
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn show(&mut self, ctx: &egui::Context, p: &Palette) -> RestoreOutcome {
        let mut outcome = RestoreOutcome::Open;
        if let Phase::Running { rx, .. } = &self.phase {
            let mut done = None;
            while let Ok(m) = rx.try_recv() {
                match m {
                    Msg::Line(l) => self.log.push(l),
                    Msg::Done(r) => done = Some(r),
                }
            }
            if let Some(r) = done {
                if r.is_ok() {
                    outcome = RestoreOutcome::Restored;
                }
                self.phase = Phase::Done(r);
            }
        }
        let running = matches!(self.phase, Phase::Running { .. });
        let file = self.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
        let mut open = true;
        egui::Window::new(RichText::new(format!("Restore {file}")).font(bold(15.0)))
            .id(egui::Id::new("pg-restore"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([560.0, 0.0])
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -40.0])
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(RichText::new("Into").color(p.muted));
                    ui.label(RichText::new(&self.db).strong());
                    ui.label(RichText::new(format!("on {}", self.conn_name)).color(p.muted));
                    if self.production {
                        ui.label(RichText::new(" PRODUCTION ").small().strong().color(Color32::WHITE).background_color(p.danger));
                    }
                });
                ui.add_space(6.0);
                let toc = match &self.toc {
                    Ok(t) => t,
                    Err(e) => {
                        crate::theme::error_text(ui, p, e, 13.0);
                        ui.add_space(8.0);
                        if ui.button("Close").clicked() {
                            outcome = RestoreOutcome::Close;
                        }
                        return;
                    }
                };
                let from = [(!toc.source_db.is_empty()).then(|| format!("from database {}", toc.source_db)), (!toc.dump_version.is_empty()).then(|| format!("pg_dump {}", toc.dump_version))];
                ui.label(RichText::new(from.into_iter().flatten().collect::<Vec<_>>().join(" · ")).color(p.muted));
                let counts: Vec<String> = toc.counts.iter().map(|(t, n)| format!("{n} {}", t.to_lowercase())).collect();
                ui.label(RichText::new(counts.join(", ")).size(12.0));
                ui.add_space(6.0);
                ui.add_enabled_ui(!running && !matches!(self.phase, Phase::Done(Ok(()))), |ui| {
                    if self.picked.len() > 1 {
                        ui.label(RichText::new("Schemas").color(p.muted));
                        ui.horizontal_wrapped(|ui| {
                            for (s, on) in &mut self.picked {
                                crate::theme::checkbox(ui, p, on, s.as_str());
                            }
                        });
                        ui.add_space(4.0);
                    }
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.opts.content, Content::All, "Schema and data");
                        ui.selectable_value(&mut self.opts.content, Content::SchemaOnly, "Schema only");
                        ui.selectable_value(&mut self.opts.content, Content::DataOnly, "Data only");
                    });
                    ui.horizontal_wrapped(|ui| {
                        crate::theme::checkbox(ui, p, &mut self.opts.clean, "Drop existing objects first (--clean)");
                        crate::theme::checkbox(ui, p, &mut self.opts.no_owner, "Skip ownership (--no-owner)");
                        crate::theme::checkbox(ui, p, &mut self.opts.no_privileges, "Skip grants (--no-privileges)");
                        crate::theme::checkbox(ui, p, &mut self.opts.single_transaction, "One transaction: all or nothing");
                        crate::theme::checkbox(ui, p, &mut self.opts.exit_on_error, "Stop at the first error");
                    });
                    if self.opts.clean {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("⚠").color(p.danger));
                            ui.label(RichText::new(format!("Drops the dump's tables, views and other objects that already exist in {}, data included, before recreating them.", self.db)).color(p.danger));
                        });
                    }
                });
                if !self.log.is_empty() {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical().max_height(180.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                        for l in &self.log {
                            ui.add(egui::Label::new(RichText::new(l).font(FontId::monospace(11.5)).color(p.muted)).selectable(true));
                        }
                    });
                }
                match &self.phase {
                    Phase::Done(Ok(())) => {
                        ui.label(RichText::new("✔ Restored").color(p.success));
                    }
                    Phase::Done(Err(e)) => crate::theme::error_text(ui, p, e, 13.0),
                    _ => {}
                }
                let confirm = (self.production && matches!(self.phase, Phase::Setup)).then(|| self.db.clone());
                if let Some(w) = &confirm {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label("Type");
                        ui.label(RichText::new(w).font(FontId::monospace(13.0)).strong());
                        ui.label("to confirm:");
                    });
                    crate::theme::text_field(ui, p, egui::TextEdit::singleline(&mut self.typed).hint_text(w.as_str()), f32::INFINITY, crate::theme::FIELD_H);
                }
                let ready = confirm.as_deref().is_none_or(|w| self.typed.trim() == w);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if running {
                        ui.spinner();
                        ui.label(RichText::new("Restoring…").color(p.muted));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        match &self.phase {
                            Phase::Setup => {
                                // Enter never starts it: only a click on the button does
                                if ui.add_enabled(ready, egui::Button::new(RichText::new("Restore").color(Color32::WHITE)).fill(if self.opts.clean || self.production { p.danger } else { p.accent })).clicked() {
                                    outcome = RestoreOutcome::Start;
                                }
                                if ui.button("Cancel").clicked() {
                                    outcome = RestoreOutcome::Close;
                                }
                            }
                            Phase::Running { child, .. } => {
                                if ui.button("Cancel").on_hover_text("Stop pg_restore; with one transaction nothing is kept").clicked() {
                                    for c in child.lock().unwrap().iter_mut() {
                                        let _ = c.kill();
                                    }
                                }
                            }
                            Phase::Done(_) => {
                                if ui.button("Close").clicked() {
                                    outcome = RestoreOutcome::Close;
                                }
                            }
                        }
                    });
                });
            });
        // closing the window while it runs leaves pg_restore running: only Cancel stops it
        if (!open || ctx.input(|i| i.key_pressed(egui::Key::Escape))) && !running {
            outcome = RestoreOutcome::Close;
        }
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = ";
; Archive created at 2026-12-11 10:00:00 UTC
;     dbname: shop
;     TOC Entries: 12
;     Format: CUSTOM
;     Dumped from database version: 16.4 (Debian 16.4-1.pgdg120+1)
;     Dumped by pg_dump version: 17.2
;
;
; Selected TOC Entries:
;
6; 2615 16385 SCHEMA - sales postgres
5; 2615 2200 SCHEMA - public pg_database_owner
217; 1259 16386 TABLE public customers postgres
218; 1259 16390 TABLE sales orders postgres
219; 1259 16395 SEQUENCE public customers_id_seq postgres
3360; 0 16386 TABLE DATA public customers postgres
3361; 0 16390 TABLE DATA sales orders postgres
3362; 0 0 SEQUENCE SET public customers_id_seq postgres
3201; 2606 16392 CONSTRAINT public customers customers_pkey postgres
3210; 2606 16399 FK CONSTRAINT sales orders orders_customer_fkey postgres
3202; 1259 16393 INDEX sales orders_customer_idx postgres
220; 1255 16400 FUNCTION public touch() postgres
";

    #[test]
    fn toc_counts_types_and_schemas() {
        let t = parse_toc(SAMPLE);
        assert_eq!(t.source_db, "shop");
        assert_eq!(t.dump_version, "17.2");
        assert_eq!(t.schemas, ["public", "sales"]);
        assert_eq!(t.counts["TABLE"], 2);
        assert_eq!(t.counts["TABLE DATA"], 2);
        assert_eq!(t.counts["SEQUENCE SET"], 1);
        assert_eq!(t.counts["FK CONSTRAINT"], 1);
        assert_eq!(t.counts["SCHEMA"], 2);
        assert_eq!(t.counts["FUNCTION"], 1);
    }

    #[test]
    fn magic_tells_custom_dumps_apart() {
        let dir = std::env::temp_dir();
        let (a, b) = (dir.join("databug-test.dump"), dir.join("databug-test.sql"));
        std::fs::write(&a, b"PGDMP\x01\x0f").unwrap();
        std::fs::write(&b, b"-- PostgreSQL database dump\n").unwrap();
        assert!(is_custom_dump(&a).unwrap());
        assert!(!is_custom_dump(&b).unwrap());
        let _ = (std::fs::remove_file(a), std::fs::remove_file(b));
    }

    #[test]
    fn password_only_in_the_environment() {
        let mut cfg = ConnectionConfig::new(databug_core::DbKind::Postgres);
        cfg.user = "app".into();
        let o = Options { schemas: vec!["sales".into()], clean: true, ..Default::default() };
        let args: Vec<String> = restore_args(&o, Some("it's=db"), Path::new("/tmp/x.dump")).into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!args.iter().any(|a| a.contains("s3cret")));
        assert_eq!(args[2], r"dbname='it\'s=db'");
        assert!(args.contains(&"--clean".into()) && args.contains(&"--if-exists".into()) && args.contains(&"--single-transaction".into()));
        assert_eq!(args[args.len() - 3..], ["--schema", "sales", "/tmp/x.dump"]);
        let env = restore_env(&cfg, "127.0.0.1", 5544, Some("s3cret"));
        assert!(env.contains(&("PGPASSWORD", "s3cret".into())) && env.contains(&("PGPORT", "5544".into())));
        assert!(!restore_env(&cfg, "h", 1, Some("")).iter().any(|(k, _)| *k == "PGPASSWORD"));
        let script: Vec<String> = restore_args(&Options::default(), None, Path::new("x")).into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(script[..3], ["--verbose", "--file", "-"]);
        assert_eq!((major("pg_restore (PostgreSQL) 19.0"), major("160004"), major("17.2")), (Some(19), Some(16), Some(17)));
    }

    /// `DATABUG_TEST_PG_RESTORE=host:port:user:password` (a scratch server):
    /// dumps a database with pg_dump -Fc and restores it into a new one.
    #[test]
    fn restores_a_real_dump() {
        let Ok(v) = std::env::var("DATABUG_TEST_PG_RESTORE") else { return };
        let p: Vec<&str> = v.split(':').collect();
        let (Some(restore), Some(dump)) = (pg_restore_path(), pg_restore_path().map(|r| r.with_file_name(if cfg!(windows) { "pg_dump.exe" } else { "pg_dump" }))) else { panic!("pg_restore not found") };
        let psql = restore.with_file_name("psql");
        let env = [("PGHOST", p[0]), ("PGPORT", p[1]), ("PGUSER", p[2]), ("PGPASSWORD", p[3])];
        let sql = |db: &str, s: &str| {
            let o = Command::new(&psql).envs(env).args(["-v", "ON_ERROR_STOP=1", "-qAt", "-d", db, "-c", s]).output().unwrap();
            assert!(o.status.success(), "{s}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_string()
        };
        sql("postgres", "DROP DATABASE IF EXISTS databug_src");
        sql("postgres", "DROP DATABASE IF EXISTS databug_dst");
        sql("postgres", "CREATE DATABASE databug_src");
        sql("postgres", "CREATE DATABASE databug_dst");
        sql("databug_src", "CREATE SCHEMA sales; CREATE TABLE customers(id serial PRIMARY KEY, name text); CREATE TABLE sales.orders(id int PRIMARY KEY, customer_id int REFERENCES customers); INSERT INTO customers(name) VALUES ('a'),('b'); INSERT INTO sales.orders VALUES (1, 1)");
        let file = std::env::temp_dir().join("databug-restore-test.dump");
        let o = Command::new(&dump).envs(env).args(["-Fc", "-d", "databug_src", "-f"]).arg(&file).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert!(is_custom_dump(&file).unwrap());
        let toc = list(&restore, &file).unwrap();
        assert_eq!(toc.source_db, "databug_src");
        assert!(toc.schemas.contains(&"sales".to_string()));

        let mut cfg = ConnectionConfig::new(databug_core::DbKind::Postgres);
        cfg.host = p[0].into();
        cfg.port = p[1].parse().unwrap();
        cfg.user = p[2].into();
        cfg.database = "databug_dst".into();
        cfg.ssl = SslMode::Disable;
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let (rx, _) = start(restore.clone(), cfg.clone(), Some(p[3].into()), None, Options::default(), file.clone(), rt.handle().clone(), egui::Context::default());
        let r = loop {
            if let Msg::Done(r) = rx.recv().unwrap() {
                break r;
            }
        };
        assert_eq!(r, Ok(()));
        assert_eq!(sql("databug_dst", "SELECT count(*) FROM customers"), "2");
        assert_eq!(sql("databug_dst", "SELECT count(*) FROM sales.orders"), "1");

        // only one schema, into a database that already has it: --clean replaces it
        let o = Options { schemas: vec!["sales".into()], clean: true, ..Default::default() };
        let (rx, _) = start(restore, cfg, Some(p[3].into()), None, o, file.clone(), rt.handle().clone(), egui::Context::default());
        let r = loop {
            if let Msg::Done(r) = rx.recv().unwrap() {
                break r;
            }
        };
        assert_eq!(r, Ok(()));
        assert_eq!(sql("databug_dst", "SELECT count(*) FROM sales.orders"), "1");
        let _ = std::fs::remove_file(file);
    }
}
